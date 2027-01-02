//! Receive and compose an authorized model view without managing stream frames.
mod cache;
mod view;
pub use cache::Cache;
pub use view::{Batch, Input, Item, Outcome, Part, Plan, Prompt, Unit};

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

async fn receive(
    io: &mut DecisionStream<'_>,
    cache: &Cache,
) -> Result<(Input, [u8; 16], u64), CallError> {
    let mut begin: req::Begin = read(io, tag::BEGIN).await?;
    let sync = begin.sync.take().ok_or(INVALID)?;
    let target: [u8; 16] = sync.target.try_into().map_err(|_| INVALID)?;
    let keep = sync.keep as usize;
    if sync.keep > begin.message_count
        || sync.base.is_some() != (keep != 0)
        || (keep == 0 && !sync.replace_prompt)
        || sync
            .base
            .as_ref()
            .is_some_and(|id| id.len() != 16 || *id == target)
    {
        return Err(INVALID.into());
    }
    let base = sync.base.as_ref().and_then(|id| cache.take(id));
    let mut group = if sync.replace_prompt {
        Some(prompt(io, begin.tool_count).await?)
    } else {
        None
    };
    let mut references = std::collections::HashSet::new();
    let mut units = Vec::new();
    let mut layouts = Vec::new();
    for _ in 0..begin.unit_count {
        let info: req::Unit = read(io, tag::UNIT).await?;
        if info.message_count == 0
            || info.unit_ref == 0
            || !references.insert(info.unit_ref)
            || info.kind() == req::Kind::Unspecified
        {
            return Err(INVALID.into());
        }
        for _ in 0..info.message_count {
            let layout: req::Layout = read(io, tag::LAYOUT).await?;
            if layout.origin() == req::Origin::Unspecified
                || layout.role() == req::Role::Unspecified
                || layout
                    .result_refs
                    .iter()
                    .any(|&id| id == 0 || !references.insert(id))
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
    let suffix = bodies(io, layouts.len() - keep, tag::INPUT_END).await?;
    let prefix = if let Some(mut base) = base {
        if keep > base.messages.len() {
            return Err(INVALID.into());
        }
        base.messages.truncate(keep);
        group = group.or(Some(base.prompt));
        base.messages
    } else if keep != 0 {
        io.message(
            out::NEED_BASE,
            &resp::NeedBase {
                target: target.to_vec(),
            },
        )
        .await?;
        io.flush().await?;
        if group.is_none() {
            group = Some(prompt(io, begin.tool_count).await?);
        }
        bodies(io, keep, tag::REPAIR_END).await?
    } else {
        Vec::new()
    };
    let prompt = group.ok_or(INVALID)?;
    if prompt.tools.len() != begin.tool_count as usize {
        return Err(INVALID.into());
    }
    let mut messages = layouts.into_iter().zip(prefix.into_iter().chain(suffix));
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
    Ok((
        Input {
            begin,
            prompt,
            units,
        },
        target,
        sync.cache_bytes,
    ))
}

/// Read the full authorized snapshot, call the builder once and end the reply.
/// A builder error reports an execution failure without the private diagnostic.
pub async fn serve(
    mut io: DecisionStream<'_>,
    cache: &Cache,
    build: impl FnOnce(&Input) -> Result<Plan, CallError>,
) -> Result<(), CallError> {
    let (input, target, limit) = receive(&mut io, cache).await?;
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
    let retained = cache.retain(target, input, limit);
    io.message(
        out::RESULT,
        &resp::Result {
            plan: plan.into(),
            target: target.to_vec(),
            retained,
        },
    )
    .await?;
    io.finish().await
}
