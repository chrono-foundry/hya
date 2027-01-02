//! Receive and compose an authorized model view without managing stream frames.
use super::DecisionStream;
use crate::{
    CallError, INVALID,
    engine::context::{
        build_request as req, build_request_tag as tag, build_response as resp,
        build_response_tag as out,
    },
};
use prost::Message;
use std::sync::Arc;

/// One call. References are valid only until its decision.
pub struct Input {
    /// Model, token budget and counts.
    pub begin: req::Begin,
    /// Complete prompt at build time.
    pub prompt: Arc<Prompt>,
    /// Indivisible groups in transcript order.
    pub units: Vec<Unit>,
}

/// System and tool definitions before chat.params.
pub struct Prompt {
    /// System text including project instructions.
    pub system: String,
    /// Visible tool schemas.
    pub tools: Vec<req::Tool>,
}

/// One group of messages that can only move together.
pub struct Unit {
    /// Reference, kind, requirement and estimated size.
    pub info: req::Unit,
    /// Original rendered batches.
    pub messages: Vec<Batch>,
}

/// A single rendered batch.
pub struct Batch {
    /// Origin, role, batch number and references in text-result order.
    pub layout: req::Layout,
    /// Authorized content, excluding provider-private state.
    pub parts: Arc<[Part]>,
}

/// A complete part. JSON fields retain their encoded representation.
pub enum Part {
    /// Ordinary UTF-8 text.
    Text(String),
    /// Replayable reasoning only.
    Reasoning(String),
    /// MIME type, optional name and original inline data or reference.
    Media(req::Media, String),
    /// Call and its corresponding result.
    Tool(req::Call, Outcome),
}

/// The result as presented on this turn.
pub enum Outcome {
    /// Pending or running.
    Pending,
    /// Eligible for a token limit.
    Text(String),
    /// Structured output.
    Json(Vec<u8>),
    /// Error message. Any structured details are in the call.
    Error(String),
}

/// A temporary context decision.
pub enum Plan {
    /// Keep the original request.
    Preserve,
    /// Reuse or insert material in this order.
    Compose(Vec<Item>),
}

/// One placement in an ordered plan.
pub enum Item {
    /// Keep the original group and optionally limit plain-text tool results.
    Use(resp::Use),
    /// Reference material attributed to this bundle.
    Inject(resp::Inject),
}

async fn expect(io: &mut DecisionStream<'_>, expected: u8) -> Result<Vec<u8>, CallError> {
    let (tag, data) = io.read().await?;
    if tag != expected {
        return Err(INVALID.into());
    }
    Ok(data.into_owned())
}

async fn read<T: Message + Default>(io: &mut DecisionStream<'_>, tag: u8) -> Result<T, CallError> {
    let (found, data) = io.read().await?;
    if found != tag {
        return Err(INVALID.into());
    }
    T::decode(data.as_ref()).map_err(|_| INVALID.into())
}

fn text(data: Vec<u8>) -> Result<String, CallError> {
    String::from_utf8(data).map_err(|_| INVALID.into())
}

async fn prompt(io: &mut DecisionStream<'_>, count: u32) -> Result<Arc<Prompt>, CallError> {
    let system = text(expect(io, tag::SYSTEM).await?)?;
    let mut tools = Vec::new();
    for _ in 0..count {
        tools.push(read(io, tag::TOOL).await?);
    }
    Ok(Arc::new(Prompt { system, tools }))
}

async fn bodies(
    io: &mut DecisionStream<'_>,
    count: usize,
    end: u8,
) -> Result<Vec<Arc<[Part]>>, CallError> {
    let mut bodies = Vec::new();
    let mut parts = Vec::new();
    let mut started = false;
    loop {
        let (field, data) = io.read().await?;
        if field == end || field == tag::MESSAGE {
            if !data.is_empty() {
                return Err(INVALID.into());
            }
            if started {
                bodies.push(Arc::from(std::mem::take(&mut parts)));
            }
            if field == end {
                if bodies.len() != count {
                    return Err(INVALID.into());
                }
                return Ok(bodies);
            }
            if bodies.len() >= count {
                return Err(INVALID.into());
            }
            started = true;
            continue;
        }
        if !started {
            return Err(INVALID.into());
        }
        parts.push(match field {
            tag::TEXT => Part::Text(text(data.into_owned())?),
            tag::REASONING => Part::Reasoning(text(data.into_owned())?),
            tag::MEDIA => {
                let media = req::Media::decode(data.as_ref()).map_err(|_| INVALID)?;
                Part::Media(media, text(expect(io, tag::DATA).await?)?)
            }
            tag::CALL => {
                let call = req::Call::decode(data.as_ref()).map_err(|_| INVALID)?;
                let outcome = match call.state() {
                    req::State::Pending | req::State::Running => Outcome::Pending,
                    req::State::Completed => {
                        let (kind, data) = io.read().await?;
                        match kind {
                            tag::OUTPUT_TEXT => Outcome::Text(text(data.into_owned())?),
                            tag::OUTPUT_JSON => Outcome::Json(data.into_owned()),
                            _ => return Err(INVALID.into()),
                        }
                    }
                    req::State::Error => Outcome::Error(text(expect(io, tag::ERROR).await?)?),
                    req::State::Unspecified => return Err(INVALID.into()),
                };
                Part::Tool(call, outcome)
            }
            _ => return Err(INVALID.into()),
        });
    }
}

async fn receive(io: &mut DecisionStream<'_>) -> Result<Input, CallError> {
    let begin: req::Begin = read(io, tag::BEGIN).await?;
    let prompt = prompt(io, begin.tool_count).await?;
    let mut units = Vec::new();
    let mut layouts = Vec::new();
    for _ in 0..begin.unit_count {
        let info: req::Unit = read(io, tag::UNIT).await?;
        if info.message_count == 0 || info.unit_ref == 0 || info.kind() == req::Kind::Unspecified {
            return Err(INVALID.into());
        }
        for _ in 0..info.message_count {
            let layout: req::Layout = read(io, tag::LAYOUT).await?;
            if layout.origin() == req::Origin::Unspecified
                || layout.role() == req::Role::Unspecified
            {
                return Err(INVALID.into());
            }
            layouts.push(layout);
        }
        units.push(Unit {
            info,
            messages: Vec::new(),
        });
    }
    if layouts.len() != begin.message_count as usize {
        return Err(INVALID.into());
    }
    let bodies = bodies(io, layouts.len(), tag::INPUT_END).await?;
    let mut messages = layouts.into_iter().zip(bodies);
    for unit in &mut units {
        for (layout, parts) in messages.by_ref().take(unit.info.message_count as usize) {
            if parts
                .iter()
                .filter(|p| matches!(p, Part::Tool(_, Outcome::Text(_))))
                .count()
                != layout.result_refs.len()
            {
                return Err(INVALID.into());
            }
            unit.messages.push(Batch { layout, parts });
        }
    }
    Ok(Input {
        begin,
        prompt,
        units,
    })
}

/// Read the full authorized snapshot, call the builder once and end the reply.
/// A builder error reports an execution failure without the private diagnostic.
pub async fn serve(
    mut io: DecisionStream<'_>,
    build: impl FnOnce(&Input) -> Result<Plan, CallError>,
) -> Result<(), CallError> {
    let input = receive(&mut io).await?;
    let plan = match build(&input) {
        Ok(Plan::Preserve) => resp::Plan::Preserve,
        Ok(Plan::Compose(items)) => {
            for item in items {
                match item {
                    Item::Use(value) => io.message(out::USE, &value).await?,
                    Item::Inject(value) => io.message(out::INJECT, &value).await?,
                }
            }
            resp::Plan::Compose
        }
        Err(_) => {
            io.bytes(out::FAILED, &[]).await?;
            return io.finish().await;
        }
    };
    io.message(out::RESULT, &resp::Result { plan: plan.into() })
        .await?;
    io.finish().await
}
