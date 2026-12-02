use std::{
    collections::BTreeMap,
    io::Write,
    sync::Arc,
    task::{Context, Poll, Waker},
};

use hya_native_v3_wire::{
    dispatch::*,
    ffi::*,
    wire::{self, bundle, host, provider, stream},
};
use hya_runtime_abi::{
    ExtensionEventContext, HostError, ProjectionReducer, hya_proto as v2, hya_provider, hya_tool,
};
use serde_json::{Value, json};

use super::transport::*;

pub const MODEL: (u32, u32) = (INTERFACE_PROTOCOL, PROTOCOL_ENCODE);
pub const UNARY: (u32, u32) = (INTERFACE_TOOL_HOST, TOOL_HOST_CALL_NESTED);
pub const EFFECTS: (u32, u32) = (INTERFACE_TOOL_HOST, TOOL_HOST_APPLY_EFFECTS);
pub const SUBMIT: (u32, u32) = (INTERFACE_TOOL, TOOL_SUBMIT_BATCH);
pub const INIT: (u32, u32) = (INTERFACE_REDUCER, REDUCER_INIT);
pub const APPLY: (u32, u32) = (INTERFACE_REDUCER, REDUCER_APPLY);
pub const READ: (u32, u32) = (INTERFACE_REDUCER, REDUCER_READ);
pub const RELEASE: (u32, u32) = (INTERFACE_REDUCER, REDUCER_RELEASE);
pub const OPEN_DECODER: (u32, u32) = (INTERFACE_PROTOCOL, PROTOCOL_OPEN_DECODER);
pub const DECODE_READ: (u32, u32) = (INTERFACE_PROTOCOL, PROTOCOL_DECODE_READ);
pub const RELEASE_DECODER: (u32, u32) = (INTERFACE_PROTOCOL, PROTOCOL_RELEASE_DECODER);

pub const SESSION: &str = "hysec_00000000000000000001";
pub const MESSAGE: &str = "00000000-0000-0000-0000-000000000002";
pub const PART: &str = "00000000-0000-0000-0000-000000000003";

pub struct State {
    encoder: Option<Segments>,
    pub completion_conduit: Handle,
    generations: BTreeMap<Handle, Arc<Fold>>,
    next_generation: Handle,
    decoders: BTreeMap<Handle, FrameDecoder>,
    next_decoder: Handle,
}

pub fn endpoint() -> std::rc::Rc<Endpoint> {
    Endpoint::new(State {
        encoder: None,
        completion_conduit: 0,
        generations: BTreeMap::new(),
        next_generation: 1,
        decoders: BTreeMap::new(),
        next_decoder: 1,
    })
}

fn input_at(
    input: &Incoming<'_>,
    reference: Option<wire::AttachmentRef>,
) -> Result<Attachment, StatusCode> {
    input
        .attachments
        .get(reference.ok_or(STATUS_INVALID_ARGUMENT)?.index as usize)
        .copied()
        .ok_or(STATUS_INVALID_ARGUMENT)
}

fn with_attachment<R>(
    endpoint: &Endpoint,
    att: Attachment,
    read: impl FnOnce(&[u8]) -> R,
) -> Result<R, StatusCode> {
    match att.kind {
        ATTACHMENT_BORROWED => Ok(read(unsafe { slice(att.bytes.ptr, att.bytes.len) })),
        ATTACHMENT_SLAB if endpoint.owns_slab(att) => {
            let result = endpoint.read_slab(att, read);
            endpoint.release_slab(att);
            Ok(result)
        }
        _ => Err(STATUS_INVALID_ARGUMENT),
    }
}

pub(super) fn dispatch(
    endpoint: &Endpoint,
    interface: u32,
    method: u32,
    input: Incoming<'_>,
) -> Reply {
    let encoding = input.encoding;
    match (interface, method) {
        MODEL => model(endpoint, input),
        (INTERFACE_PROTOCOL, PROTOCOL_RELEASE_ENCODER) => {
            let request: provider::ReleaseEncoderRequest = input.decode()?;
            if request.encoder != 1 || endpoint.state.borrow_mut().encoder.take().is_none() {
                return Err(STATUS_NOT_FOUND);
            }
            Ok(Packet::encoded(encoding, &wire::Empty {}))
        }
        UNARY => {
            let request: wire::ToolInvocation = input.decode()?;
            let att = input_at(&input, request.arguments)?;
            // Raw JSON is already produced by the tool. Keep it opaque across the ABI.
            let output = if att.kind == ATTACHMENT_SLAB && endpoint.owns_slab(att) {
                att
            } else {
                with_attachment(endpoint, att, |raw| endpoint.copy_to_slab(raw, MEDIA_JSON))?
            };
            Ok(Packet {
                body: encoding.encode(&tool_result()),
                attachments: vec![output],
            })
        }
        EFFECTS => {
            let request: host::ApplyEffectsRequest = input.decode()?;
            let completions = request
                .effects
                .into_iter()
                .map(|effect| host::EffectCompletion {
                    effect_id: effect.effect_id,
                    outcome: Some(host::effect_completion::Outcome::Permission(
                        wire::PermissionOutcome {
                            decision: permission(effect.effect_id) as i32,
                            feedback: None,
                        },
                    )),
                })
                .collect();
            Ok(Packet::encoded(
                encoding,
                &host::ApplyEffectsResponse { completions },
            ))
        }
        SUBMIT => submit(endpoint, input),
        INIT => {
            let _: bundle::InitRequest = input.decode()?;
            let state = new_generation(&mut endpoint.state.borrow_mut(), Arc::new(Fold::default()));
            Ok(Packet::encoded(
                encoding,
                &bundle::InitResponse { state: Some(state) },
            ))
        }
        APPLY => apply(endpoint, input),
        READ => {
            let request: bundle::ReducerReadRequest = input.decode()?;
            let state = endpoint.state.borrow();
            let fold = state
                .generations
                .get(&request.state_id)
                .ok_or(STATUS_NOT_FOUND)?;
            let output = fold.sum.to_string();
            Ok(Packet {
                body: encoding.encode(&bundle::ReducerReadResponse {
                    view: Some(wire::AttachmentRef { index: 0 }),
                }),
                attachments: vec![endpoint.copy_to_slab(output.as_bytes(), MEDIA_JSON)],
            })
        }
        RELEASE => {
            let request: bundle::ReleaseRequest = input.decode()?;
            let mut state = endpoint.state.borrow_mut();
            for id in request.state_ids {
                state.generations.remove(&id).ok_or(STATUS_NOT_FOUND)?;
            }
            Ok(Packet::encoded(encoding, &wire::Empty {}))
        }
        OPEN_DECODER => {
            let request: provider::OpenDecoderRequest = input.decode()?;
            let mut state = endpoint.state.borrow_mut();
            let decoder = state.next_decoder;
            state.next_decoder += 1;
            state.decoders.insert(
                decoder,
                FrameDecoder::new(
                    request
                        .session
                        .parse()
                        .map_err(|_| STATUS_INVALID_ARGUMENT)?,
                    request
                        .message_id
                        .parse()
                        .map_err(|_| STATUS_INVALID_ARGUMENT)?,
                ),
            );
            Ok(Packet::encoded(
                encoding,
                &provider::OpenDecoderResponse {
                    decoder,
                    ..Default::default()
                },
            ))
        }
        DECODE_READ => decode_read(endpoint, input),
        RELEASE_DECODER => {
            let request: provider::ReleaseDecoderRequest = input.decode()?;
            endpoint
                .state
                .borrow_mut()
                .decoders
                .remove(&request.decoder)
                .ok_or(STATUS_NOT_FOUND)?;
            Ok(Packet::encoded(encoding, &wire::Empty {}))
        }
        _ => Err(STATUS_UNIMPLEMENTED),
    }
}

type Segments = BTreeMap<(i32, u64), Vec<u8>>;

const JSON_START: &[u8] = b"{\"messages\":[";
const JSON_END: &[u8] = b"]}";

fn model(endpoint: &Endpoint, input: Incoming<'_>) -> Reply {
    use provider::{SegmentKind, encode_segment::Content};
    let request: provider::EncodeRequest = input.decode()?;
    let mut updates = Vec::with_capacity(request.segments.len());
    for segment in request.segments {
        let kind = segment.kind;
        let Some(Content::Messages(content)) = segment.content else {
            return Err(STATUS_INVALID_ARGUMENT);
        };
        if kind != SegmentKind::History as i32 && kind != SegmentKind::Tail as i32 {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        let mut fragment = Vec::new();
        let mut first = true;
        for part in content
            .messages
            .into_iter()
            .flat_map(|message| message.parts)
        {
            let Some(wire::message_part::Content::Text(text)) = part.content else {
                return Err(STATUS_INVALID_ARGUMENT);
            };
            if !first {
                fragment.push(b',');
            }
            first = false;
            serde_json::to_writer(&mut fragment, &text).unwrap();
        }
        updates.push((kind, segment.revision, fragment));
    }
    let mut state = endpoint.state.borrow_mut();
    let mut segments = match request.encoder {
        None => Segments::new(),
        Some(1) => state.encoder.take().ok_or(STATUS_NOT_FOUND)?,
        _ => return Err(STATUS_NOT_FOUND),
    };
    for invalidation in request.invalidate {
        segments.retain(|&(kind, revision), _| {
            kind != invalidation.kind || revision < invalidation.from_revision
        });
    }
    for (kind, revision, fragment) in updates {
        if kind == SegmentKind::Tail as i32 {
            segments.retain(|&(existing, _), _| existing != kind);
        }
        if !fragment.is_empty() {
            segments.insert((kind, revision), fragment);
        } else {
            segments.remove(&(kind, revision));
        }
    }
    let len = JSON_START.len()
        + JSON_END.len()
        + segments.values().map(Vec::len).sum::<usize>()
        + segments.len().saturating_sub(1);
    let body = endpoint.slab(len, MEDIA_JSON, |mut output| {
        output.write_all(JSON_START).unwrap();
        for (index, segment) in segments.values().enumerate() {
            if index != 0 {
                output.write_all(b",").unwrap();
            }
            output.write_all(segment).unwrap();
        }
        output.write_all(JSON_END).unwrap();
    });
    // One assembly of the complete JSON body directly into its final slab.
    endpoint.count(|counts| counts.copies += 1);
    state.encoder = Some(segments);
    Ok(Packet {
        body: input.encoding.encode(&provider::EncodeResponse {
            request: Some(provider::EncodedRequest {
                json_body: Some(wire::AttachmentRef { index: 0 }),
                ..Default::default()
            }),
            encoder: 1,
        }),
        attachments: vec![body],
    })
}

pub fn permission(id: u64) -> wire::PermissionDecision {
    // The fixture has one deterministic effect per item and no external permission service.
    if id == 0 {
        wire::PermissionDecision::Reject
    } else {
        wire::PermissionDecision::AllowOnce
    }
}

fn tool_result() -> wire::ToolResult {
    wire::ToolResult {
        outcome: Some(wire::tool_result::Outcome::Output(wire::AttachmentRef {
            index: 0,
        })),
        ..Default::default()
    }
}

fn submit(endpoint: &Endpoint, input: Incoming<'_>) -> Reply {
    let batch: bundle::SubmitBatchRequest = input.decode()?;
    let completion_conduit = endpoint.state.borrow().completion_conduit;
    let validated = batch
        .calls
        .into_iter()
        .map(|item| {
            let call = item.call.ok_or(STATUS_INVALID_ARGUMENT)?;
            let att = input_at(&input, call.arguments)?;
            let valid_json = |raw: &[u8]| json_body(raw).is_ok();
            let valid = match att.kind {
                ATTACHMENT_BORROWED => valid_json(unsafe { slice(att.bytes.ptr, att.bytes.len) }),
                ATTACHMENT_SLAB if endpoint.owns_slab(att) => endpoint.read_slab(att, valid_json),
                _ => false,
            };
            if !valid {
                return Err(STATUS_INVALID_ARGUMENT);
            }
            Ok((item.operation_id, att))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut payloads = Vec::with_capacity(validated.len());
    let mut outputs = Vec::with_capacity(validated.len());
    for (operation_id, att) in validated {
        let output = if att.kind == ATTACHMENT_SLAB {
            att
        } else {
            endpoint.copy_to_slab(unsafe { slice(att.bytes.ptr, att.bytes.len) }, MEDIA_JSON)
        };
        outputs.push([output]);
        payloads.push(input.encoding.encode(&bundle::ToolCompletion {
            operation_id,
            result: Some(tool_result()),
        }));
    }
    let records: Vec<_> = payloads
        .iter()
        .zip(&outputs)
        .enumerate()
        .map(|(seq, (payload, local))| {
            record(seq as u64 + 1, borrowed(payload, MEDIA_OPAQUE), local)
        })
        .collect();
    let (status, result) = endpoint.push(completion_conduit, &records);
    for output in &outputs[result.accepted..] {
        endpoint.release_slab(output[0]);
    }
    if status != STATUS_OK {
        return Err(status);
    }
    Ok(Packet::encoded(
        input.encoding,
        &bundle::SubmitBatchResponse {
            completions: Vec::new(),
        },
    ))
}

#[derive(Clone, Default)]
struct Fold {
    seq: u64,
    sum: u64,
}

fn new_generation(state: &mut State, fold: Arc<Fold>) -> bundle::StateHandle {
    let id = state.next_generation;
    state.next_generation += 1;
    let watermark = fold.seq;
    state.generations.insert(id, fold);
    bundle::StateHandle {
        id,
        watermark,
        retained_bytes: size_of::<Fold>() as u64,
    }
}

fn apply(endpoint: &Endpoint, input: Incoming<'_>) -> Reply {
    let request: bundle::ApplyRequest = input.decode()?;
    let mut state = endpoint.state.borrow_mut();
    let mut next = state
        .generations
        .get(&request.state_id)
        .ok_or(STATUS_NOT_FOUND)?
        .clone();
    let fold = Arc::make_mut(&mut next);
    for envelope in request.events {
        let Some(wire::event::Payload::Extension(event)) =
            envelope.event.and_then(|event| event.payload)
        else {
            return Err(STATUS_INVALID_ARGUMENT);
        };
        let value = with_attachment(endpoint, input_at(&input, event.payload)?, |raw| {
            serde_json::from_slice::<u64>(raw)
        })?
        .map_err(|_| STATUS_INVALID_ARGUMENT)?;
        if envelope.seq <= fold.seq {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        fold.seq = envelope.seq;
        fold.sum += value;
    }
    if fold.seq != request.through_seq {
        return Err(STATUS_INVALID_ARGUMENT);
    }
    let next = new_generation(&mut state, next);
    Ok(Packet::encoded(
        input.encoding,
        &bundle::ApplyResponse {
            state: Some(next),
            tool_output_overrides: Vec::new(),
            dirty: true,
        },
    ))
}

pub struct DirectReducer;

impl ProjectionReducer for DirectReducer {
    fn bundle_id(&self) -> &str {
        "bench"
    }

    fn initial_state(&self) -> Value {
        json!(0)
    }

    #[inline(never)]
    fn apply(&self, state: &mut Value, event: &ExtensionEventContext) -> Result<(), HostError> {
        *state = json!(state.as_u64().unwrap() + event.payload.as_u64().unwrap());
        Ok(())
    }
}

pub struct DirectTool;

#[async_trait::async_trait]
impl hya_tool::Tool for DirectTool {
    fn name(&self) -> &str {
        "bench"
    }

    fn schema(&self) -> v2::ToolSchema {
        v2::ToolSchema {
            name: v2::ToolName::new("bench"),
            description: "Echo a JSON object".into(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
        }
    }

    #[inline(never)]
    async fn execute(
        &self,
        _: &hya_tool::ToolCtx,
        input: Value,
    ) -> Result<Value, hya_tool::ToolError> {
        Ok(input)
    }
}

pub fn direct_tool(tool: &dyn hya_tool::Tool, ctx: &hya_tool::ToolCtx, raw: &[u8]) -> Vec<u8> {
    let input = serde_json::from_slice(raw).unwrap();
    let mut future = tool.execute(ctx, input);
    let Poll::Ready(answer) = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    else {
        unreachable!("fixture tool completes on the first poll")
    };
    serde_json::to_vec(&answer.unwrap()).unwrap()
}

#[derive(serde::Deserialize)]
struct JsonBody<'a> {
    text: &'a str,
}

pub fn json_body(raw: &[u8]) -> serde_json::Result<&str> {
    serde_json::from_slice::<JsonBody<'_>>(raw).map(|body| body.text)
}

pub struct DirectProtocol;

impl hya_provider::Protocol for DirectProtocol {
    fn kind(&self) -> &str {
        "bench"
    }
    fn description(&self) -> &str {
        "ABI prototype fixture"
    }

    #[inline(never)]
    fn encode(
        &self,
        req: &hya_provider::CompletionRequest,
    ) -> Result<Value, hya_provider::ProviderError> {
        let texts: Vec<_> = req
            .messages
            .iter()
            .flat_map(|message| {
                let v2::Message::User { parts, .. } = message else {
                    unreachable!()
                };
                parts.iter().map(|part| {
                    let v2::Part::Text { text, .. } = part else {
                        unreachable!()
                    };
                    text
                })
            })
            .collect();
        Ok(json!({"messages": texts}))
    }

    fn decoder(
        &self,
        session: v2::SessionId,
        message: v2::MessageId,
        _: Option<hya_provider::ReasoningEffort>,
    ) -> Box<dyn hya_provider::Decoder> {
        Box::new(FrameDecoder::new(session, message))
    }
}

struct FrameDecoder {
    session: v2::SessionId,
    message: v2::MessageId,
    part: v2::PartId,
    seq: u64,
    finished: bool,
}

impl FrameDecoder {
    fn new(session: v2::SessionId, message: v2::MessageId) -> Self {
        Self {
            session,
            message,
            part: PART.parse().unwrap(),
            seq: 0,
            finished: false,
        }
    }

    fn decode<'a>(&mut self, raw: &'a [u8]) -> serde_json::Result<&'a str> {
        self.seq += 1;
        json_body(raw)
    }
}

impl hya_provider::Decoder for FrameDecoder {
    #[inline(never)]
    fn push(&mut self, data: &str) -> Result<Vec<v2::Event>, hya_provider::ProviderError> {
        let delta = self.decode(data.as_bytes()).unwrap().to_owned();
        Ok(vec![v2::Event::TextDelta {
            session: self.session,
            message: self.message,
            part: self.part,
            delta,
        }])
    }

    fn finish(&mut self) -> Result<Vec<v2::Event>, hya_provider::ProviderError> {
        self.finished = true;
        Ok(Vec::new())
    }
}

fn decode_read(endpoint: &Endpoint, input: Incoming<'_>) -> Reply {
    let request: provider::DecodeReadRequest = input.decode()?;
    let mut state = endpoint.state.borrow_mut();
    let decoder = state
        .decoders
        .get_mut(&request.decoder)
        .ok_or(STATUS_NOT_FOUND)?;
    if decoder.finished {
        return Err(STATUS_FAILED_PRECONDITION);
    }
    if request.eof {
        decoder.finished = true;
    }
    // UUID text is stable per stream. Format it once per read, not per upstream frame.
    let session = decoder.session.to_string();
    let message = decoder.message.to_string();
    let part = decoder.part.to_string();
    let mut encoded = Vec::with_capacity(request.frames.len());
    for frame in request.frames {
        let att = input_at(&input, frame.data)?;
        // A read borrows its input. Only decoded output is retained by the conduit.
        if att.kind != ATTACHMENT_BORROWED {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        let raw = unsafe { slice(att.bytes.ptr, att.bytes.len) };
        let delta = decoder
            .decode(raw)
            .map_err(|_| STATUS_INVALID_ARGUMENT)?
            .to_owned();
        let envelope = wire::Envelope {
            session: session.clone(),
            seq: decoder.seq,
            timestamp_millis: 0,
            event: Some(wire::Event {
                payload: Some(wire::event::Payload::TextDelta(wire::TextDelta {
                    message: message.clone(),
                    part: part.clone(),
                    delta,
                })),
            }),
        };
        encoded.push((
            decoder.seq,
            input.encoding.encode(&stream::ObserverEvent {
                envelope: Some(envelope),
            }),
        ));
    }
    if !encoded.is_empty() {
        let records: Vec<_> = encoded
            .iter()
            .map(|(seq, payload)| record(*seq, borrowed(payload, MEDIA_OPAQUE), &[]))
            .collect();
        let (status, _) = endpoint.push(request.durable_conduit, &records);
        if status != STATUS_OK {
            return Err(status);
        }
    }
    Ok(Packet::encoded(
        input.encoding,
        &provider::DecodeReadResponse {
            records_emitted: encoded.len() as u64,
        },
    ))
}
