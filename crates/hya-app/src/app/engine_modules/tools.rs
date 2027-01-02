//! One logical selection. Unary is required. Only a pre-dispatch size
//! check may select the optional stream on this same pinned instance.
use super::{Error, Items, Selector, failure, monotonic_ns, wire::tools as wire};
use crate::engine::hya_bus::UnaryPayload;
use futures::future::BoxFuture;
use hya_engine::modules::{
    ModuleBinding, ModuleError, ToolCodeMode, ToolRef, ToolSelection, ToolSelectionInput,
    ToolSelector,
};
use prost::{
    Message,
    encoding::{WireType, encode_key, encode_varint, encoded_len_varint},
};
use tokio::time::Instant;

// Keep the potentially large descriptions borrowed. The small field
// headers and names share one allocation, irrespective of candidate count.
struct Request<'a> {
    fields: Vec<u8>,
    descriptions: Vec<(usize, &'a [u8])>,
    size: usize,
    reply: usize,
}

// All length-delimited tags in this contract have one-byte keys.
fn framed(len: usize) -> usize {
    1 + encoded_len_varint(len as u64) + len
}

impl<'a> Request<'a> {
    fn new(i: &ToolSelectionInput<'a>) -> Self {
        use wire::tool_selection_input::CodeMode;
        let code = match i.code_mode {
            ToolCodeMode::Disabled => CodeMode::Disabled,
            ToolCodeMode::Shared => CodeMode::Shared,
            ToolCodeMode::Exclusive => CodeMode::Exclusive,
        };
        let header = wire::ToolSelectionInput {
            provider: i.provider.into(),
            model: i.model.into(),
            agent: i.agent.into(),
            depth: i.depth,
            interactive: i.interactive,
            actions: i.actions,
            code_mode: code.into(),
            window_tokens: i.window_tokens,
            candidates: Vec::new(),
        };
        let mut fields = header.encode_to_vec();
        let mut descriptions = Vec::with_capacity(i.candidates.len());
        let mut bytes = 0;
        let mut refs = 0;
        let mut candidate = wire::ToolCandidate::default();
        for c in i.candidates {
            candidate.tool_ref = c.tool_ref.0;
            candidate.estimated_tokens = c.estimated_tokens;
            candidate.name.clear();
            candidate.name.push_str(c.name);
            let len = candidate.encoded_len()
                + if c.description.is_empty() {
                    0
                } else {
                    framed(c.description.len())
                };
            encode_key(9, WireType::LengthDelimited, &mut fields);
            encode_varint(len as u64, &mut fields);
            candidate.encode_raw(&mut fields);
            if !c.description.is_empty() {
                encode_key(3, WireType::LengthDelimited, &mut fields);
                encode_varint(c.description.len() as u64, &mut fields);
                descriptions.push((fields.len(), c.description.as_bytes()));
                bytes += c.description.len();
            }
            refs += encoded_len_varint(c.tool_ref.0.into());
        }
        // A legal complete set may use packed or unpacked repeated uint32.
        let reply = framed(framed(refs).max(refs + i.candidates.len()));
        Self {
            size: fields.len() + bytes,
            fields,
            descriptions,
            reply,
        }
    }

    fn segments(&self) -> impl Iterator<Item = &[u8]> {
        let mut start = 0;
        self.descriptions
            .iter()
            .copied()
            .chain(std::iter::once((self.fields.len(), &[][..])))
            .flat_map(move |(end, description)| {
                let prefix = &self.fields[start..end];
                start = end;
                [prefix, description]
            })
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.size);
        for slice in self.segments() {
            bytes.extend_from_slice(slice);
        }
        bytes
    }
}

fn decode(bytes: &[u8]) -> Result<ToolSelection, ModuleError> {
    use wire::tool_selection::Decision;
    let msg = wire::ToolSelection::decode(bytes).map_err(|_| ModuleError::InvalidDecision)?;
    match msg.decision {
        Some(Decision::Preserve(_)) => Ok(ToolSelection::Preserve),
        Some(Decision::Select(p)) => Ok(ToolSelection::Select(
            p.tool_refs.into_iter().map(ToolRef).collect(),
        )),
        None => Err(ModuleError::InvalidDecision),
    }
}

impl Selector {
    async fn decide(&self, input: &ToolSelectionInput<'_>) -> Result<ToolSelection, ModuleError> {
        let policy = &self.policy;
        let binding = &policy.binding;
        let deadline = binding.deadline(None);
        policy.check(deadline)?;
        let request = Request::new(input);
        let budget = deadline.saturating_duration_since(Instant::now());
        let mono =
            monotonic_ns().saturating_add(u64::try_from(budget.as_nanos()).unwrap_or(u64::MAX));
        let encode = || request.encode();
        let body = UnaryPayload {
            input_bytes: request.size,
            reply_bytes: request.reply,
            encode: &encode,
        };
        let attempt =
            policy
                .operation
                .invoke_if_fits(policy.root, binding.revoked.clone(), mono, body);
        let result = tokio::time::timeout_at(deadline, attempt)
            .await
            .map_err(|_| ModuleError::Timeout)?
            .map_err(failure)?;
        if let Some(reply) = result {
            if reply.len() > binding.max_output_bytes {
                return Err(ModuleError::InvalidDecision);
            }
            let decision = decode(&reply)?;
            policy.check(deadline)?;
            return Ok(decision);
        }
        let stream = self.stream.as_ref().ok_or(ModuleError::StreamRequired)?;
        let mut io = Items::new(
            stream
                .open(
                    policy.root,
                    &binding.revoked,
                    deadline,
                    binding.max_output_bytes,
                )
                .await
                .map_err(failure)?,
        );
        io.segments(
            wire::select_request_tag::INPUT,
            request.size,
            request.segments(),
        )
        .await
        .map_err(failure)?;
        io.flush().await.map_err(failure)?;
        let (tag, body) = io.read().await.map_err(failure)?;
        if tag != wire::select_response_tag::DECISION {
            return Err(failure(Error::BadReply));
        }
        let decision = decode(body)?;
        io.finish().await.map_err(failure)?;
        policy.check(deadline)?;
        Ok(decision)
    }
}

impl ToolSelector for Selector {
    fn binding(&self) -> Option<&ModuleBinding> {
        Some(&self.policy.binding)
    }
    fn select<'a>(
        &'a self,
        input: &'a ToolSelectionInput<'_>,
    ) -> BoxFuture<'a, Result<ToolSelection, ModuleError>> {
        Box::pin(self.decide(input))
    }
}
