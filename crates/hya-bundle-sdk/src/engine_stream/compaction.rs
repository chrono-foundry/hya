//! Receive one authorized prefix table, including the visible parts of
//! history. The worker retains this input only for the duration of the fold.
use super::{DecisionStream, expect, read, text};
pub use crate::engine::compaction::plan_response::Item as Decision;
use crate::{
    CallError, INVALID,
    engine::compaction::{plan_request as req, plan_request_tag as tag, plan_response_tag as out},
};
use prost::Message;

/// The entire logical input of one planner call.
pub struct Input {
    /// Trigger, window, model, counts, current assistant and algorithm options.
    pub begin: req::Begin,
    /// Visible history in transcript order.
    pub history: Vec<Row>,
    /// Valid prefix removals, ordered from smallest to largest.
    pub cuts: Vec<req::Cut>,
    /// Prior handoff without marker formatting.
    pub previous_summary: Option<String>,
    /// Active checklist.
    pub todos: Vec<req::Todo>,
    /// Host-resolved file references.
    pub file_facts: Vec<req::File>,
    /// One entry per completed request, including attempts without text.
    pub attempts: Vec<Attempt>,
}

/// One message and its visible parts.
pub struct Row {
    /// Role and snapshot-local reference.
    pub info: req::Row,
    /// Reference, step and contents in original order.
    pub parts: Vec<(req::Part, Content)>,
}

/// A visible message part.
pub enum Content {
    /// User, assistant or notice text.
    Text(String),
    /// Tool header, JSON arguments and optional result bytes. The header
    /// distinguishes plain text, JSON, eviction notices, errors and open calls.
    Tool(req::Tool, Vec<u8>, Option<Vec<u8>>),
}

/// One summary received from the host.
pub struct Attempt {
    /// The requested boundary.
    pub cut_ref: u64,
    /// Accepted text, if any.
    pub text: Option<String>,
}

fn decode<T: Message + Default>(body: &[u8]) -> Result<T, CallError> {
    T::decode(body).map_err(|_| INVALID.into())
}

async fn content(io: &mut DecisionStream<'_>) -> Result<Content, CallError> {
    let (tag, bytes) = io.read().await?;
    match tag {
        tag::TEXT => Ok(Content::Text(text(bytes.into_owned())?)),
        tag::TOOL => {
            let tool: req::Tool = decode(&bytes)?;
            let input = expect(io, tag::INPUT_JSON).await?;
            let output = match tool.result() {
                req::Result::Pending | req::Result::Running => None,
                req::Result::Unspecified => return Err(INVALID.into()),
                _ => Some(expect(io, tag::OUTPUT).await?),
            };
            Ok(Content::Tool(tool, input, output))
        }
        _ => Err(INVALID.into()),
    }
}

async fn receive(io: &mut DecisionStream<'_>) -> Result<Input, CallError> {
    let mut input = Input {
        begin: read(io, tag::BEGIN).await?,
        history: Vec::new(),
        cuts: Vec::new(),
        previous_summary: None,
        todos: Vec::new(),
        file_facts: Vec::new(),
        attempts: Vec::new(),
    };
    loop {
        let (field, bytes) = io.read().await?;
        match field {
            tag::ROW if input.cuts.is_empty() => input.history.push(Row {
                info: decode(&bytes)?,
                parts: Vec::new(),
            }),
            tag::PART if input.cuts.is_empty() => {
                let info = decode(&bytes)?;
                let row = input.history.last_mut().ok_or(INVALID)?;
                row.parts.push((info, content(io).await?));
            }
            tag::CUT => input.cuts.push(decode(&bytes)?),
            tag::PREVIOUS_SUMMARY if input.previous_summary.is_none() => {
                input.previous_summary = Some(text(bytes.into_owned())?)
            }
            tag::TODO => input.todos.push(decode(&bytes)?),
            tag::FILE => input.file_facts.push(decode(&bytes)?),
            tag::INPUT_END if bytes.is_empty() && !input.cuts.is_empty() => return Ok(input),
            _ => return Err(INVALID.into()),
        }
    }
}

/// Run one planner on one stream. Each NeedSummary receives a new attempt
/// before the next invocation. An error reports failure without diagnostics.
pub async fn serve(
    mut io: DecisionStream<'_>,
    mut plan: impl FnMut(&Input) -> Result<Decision, CallError>,
) -> Result<(), CallError> {
    let mut input = receive(&mut io).await?;
    loop {
        match plan(&input) {
            Ok(Decision::NeedSummary(request)) => {
                io.message(out::NEED_SUMMARY, &request).await?;
                io.flush().await?;
                let r: req::Attempt = read(&mut io, tag::ATTEMPT).await?;
                if r.cut_ref != request.cut_ref || input.attempts.len() >= 2 {
                    return Err(INVALID.into());
                }
                let text = if r.has_text {
                    Some(text(expect(&mut io, tag::SUMMARY_TEXT).await?)?)
                } else {
                    None
                };
                input.attempts.push(Attempt {
                    cut_ref: r.cut_ref,
                    text,
                });
                continue;
            }
            Ok(Decision::NoChange(_)) => io.bytes(out::NO_CHANGE, &[]).await?,
            Ok(Decision::Fold(fold)) => io.message(out::FOLD, &fold).await?,
            Ok(Decision::Failed(_)) | Err(_) => io.bytes(out::FAILED, &[]).await?,
        }
        return io.finish().await;
    }
}
