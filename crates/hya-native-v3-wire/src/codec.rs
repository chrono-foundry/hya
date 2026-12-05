//! Conversions between the domain model and the generated v3 transport.
//!
//! Compiled as `hya_native_v3_wire::conversion` for bundles and inside `hya_tool_loader`.

use super::Attachment;
use super::domain as p;
use hya_native_v3_wire::ffi::{MEDIA_JSON, MEDIA_TEXT, STATUS_INTERNAL, STATUS_INVALID_ARGUMENT};
use hya_native_v3_wire::rpc::{CallError, Packet};
use hya_native_v3_wire::wire as w;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

#[path = "codec/views.rs"]
mod views;
pub use views::{decode_agent, decode_projection};

type Request<M> = Packet<M, Attachment>;
type Result<T> = std::result::Result<T, CallError>;
const INLINE_TEXT_BYTES: usize = 1024;

/// Attachment storage the codec reads and fills.
pub trait CodecAttachment: Sized {
    /// Wrap bytes the receiver may keep beyond the call.
    fn owned(media: u32, bytes: Vec<u8>) -> Self;
    /// Wrap bytes the receiver only reads during the call.
    fn borrowed(media: u32, bytes: Vec<u8>) -> Self {
        Self::owned(media, bytes)
    }
    /// Wire media tag.
    fn media(&self) -> u32;
    /// Attached bytes.
    fn bytes(&self) -> &[u8];
}

fn err(code: u32, message: impl Into<String>) -> CallError {
    CallError {
        code,
        message: message.into(),
        detail: Vec::new(),
    }
}
/// An `INVALID_ARGUMENT` error.
pub fn invalid(message: impl Into<String>) -> CallError {
    err(STATUS_INVALID_ARGUMENT, message)
}
/// Require a present field.
pub fn required<T>(value: Option<T>, field: &str) -> Result<T> {
    value.ok_or_else(|| invalid(format!("missing {field}")))
}
/// Parse a string field such as an id.
pub fn parse<T: std::str::FromStr>(value: &str) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    value.parse().map_err(|e: T::Err| invalid(e.to_string()))
}
/// Resolve a reference to its media tag and bytes.
pub fn attachment<'a, M>(packet: &'a Request<M>, r: &w::AttachmentRef) -> Result<(u32, &'a [u8])> {
    let d = packet.attachment(r)?;
    Ok((d.media(), d.bytes()))
}
/// Attach a serializable value as an exact JSON payload.
pub fn json<M>(packet: &mut Request<M>, value: &impl Serialize) -> Result<w::AttachmentRef> {
    let bytes = serde_json::to_vec(value).map_err(|e| err(STATUS_INTERNAL, e.to_string()))?;
    packet.attach(Attachment::owned(MEDIA_JSON, bytes))
}
/// Read a JSON attachment, checking its media tag and reference.
pub fn decode_body<M, T: DeserializeOwned>(
    packet: &Request<M>,
    reference: &Option<w::AttachmentRef>,
) -> Result<Option<T>> {
    reference
        .as_ref()
        .map(|r| {
            let (media, bytes) = attachment(packet, r)?;
            if media != MEDIA_JSON {
                return Err(invalid("expected a JSON attachment"));
            }
            serde_json::from_slice(bytes).map_err(|e| invalid(e.to_string()))
        })
        .transpose()
}
/// Read an optional JSON attachment, `null` when absent.
pub fn body<M>(packet: &Request<M>, reference: &Option<w::AttachmentRef>) -> Result<Value> {
    Ok(decode_body(packet, reference)?.unwrap_or(Value::Null))
}
/// Decode an event-log envelope in the enclosing packet's attachment scope.
pub fn decode_envelope<M>(packet: &Request<M>, v: w::Envelope) -> Result<p::Envelope> {
    Ok(p::Envelope {
        seq: p::EventSeq(v.seq),
        ts_millis: v.timestamp_millis,
        event: decode_event(packet, parse(&v.session)?, required(v.event, "event")?)?,
    })
}
/// Encode a log envelope and append any referenced attachments.
pub fn encode_envelope<M>(packet: &mut Request<M>, v: &p::Envelope) -> Result<w::Envelope> {
    Ok(w::Envelope {
        session: v
            .event
            .session()
            .map(|id| id.to_string())
            .unwrap_or_default(),
        seq: v.seq.0,
        timestamp_millis: v.ts_millis,
        event: Some(encode_event(packet, &v.event)?),
    })
}
/// Read the complete prepared asset model.
pub fn decode_bundle<M>(
    packet: &Request<M>,
    bundle: &w::host::BundleDescriptor,
) -> Result<p::bundle::Bundle> {
    required(
        decode_body(packet, &bundle.manifest)?,
        "prepared bundle manifest",
    )
}
/// Convert a domain model reference to the native wire shape.
pub fn model(value: &p::ModelRef) -> w::ModelRef {
    let (provider, model) = value
        .as_str()
        .split_once('/')
        .unwrap_or(("", value.as_str()));
    w::ModelRef {
        provider: provider.into(),
        model: model.into(),
        reasoning: None,
    }
}
/// Convert a v3 provider/model pair to a domain model reference.
pub fn model_ref(v: &w::ModelRef) -> p::ModelRef {
    if v.provider.is_empty() {
        v.model.clone().into()
    } else {
        format!("{}/{}", v.provider, v.model).into()
    }
}
/// Encode an event as its JSON body tagged with the event kind.
pub fn attached_event<M>(packet: &mut Request<M>, kind: &str, v: &p::Event) -> Result<w::Event> {
    Ok(w::Event {
        payload: Some(w::event::Payload::AttachedEvent(w::AttachedEvent {
            kind: kind.to_owned(),
            json: Some(json(packet, v)?),
        })),
    })
}

macro_rules! enum_codec {
    ($($enc:ident, $dec:ident, $wire:path, $dom:path => [$($v:ident),+]);* $(;)?) => {$(
        #[doc = concat!("Encode ", stringify!($dom), ".")]
        pub fn $enc(value: $dom) -> i32 {
            use {$dom as D, $wire as W};
            match value { $(D::$v => W::$v as i32),+ }
        }
        #[doc = concat!("Decode ", stringify!($wire), ".")]
        pub fn $dec(value: i32) -> Result<$dom> {
            use {$dom as D, $wire as W};
            match W::try_from(value).ok() {
                $(Some(W::$v) => Ok(D::$v),)+
                _ => Err(invalid(concat!("invalid ", stringify!($wire)))),
            }
        }
        impl WireField<i32> for $dom {
            fn to_wire<M>(&self, _: &mut Request<M>) -> Result<i32> { Ok($enc(*self)) }
            fn from_wire<M>(_: &Request<M>, w: i32) -> Result<Self> { $dec(w) }
        }
    )*};
}

enum_codec! {
    role, decode_role, w::MessageRole, p::Role => [System, User, Assistant];
    finish, decode_finish, w::FinishReason, p::FinishReason => [Stop, Length, ToolCalls, Cancelled, Error];
    cause, decode_cause, w::FinishCause, p::FinishCause => [UserCancel, Shutdown, LeaderFailed, Interrupted, ProviderError, Archived, Other];
    purpose, decode_purpose, w::UsagePurpose, p::UsagePurpose => [Turn, Title, Compaction, Other];
    session_kind, decode_session_kind, w::SessionKind, p::SessionKind => [Project, Temporary];
    todo_status, decode_todo_status, w::TodoStatus, p::TodoStatus => [Pending, InProgress, Blocked, Completed];
    compaction, decode_compaction, w::CompactionStrategy, p::event::CompactionStrategy => [Native, LocalSummarizer, SnapCompact, Handoff, Rewrite];
}

/// Encode domain token counters.
pub fn usage(v: p::TokenUsage) -> w::TokenUsage {
    w::TokenUsage {
        input: v.input,
        output: v.output,
        cache_read: v.cache_read,
        cache_write: v.cache_write,
        reasoning: v.reasoning,
        reasoning_unknown: v.reasoning_unknown,
    }
}
/// Decode v3 token counters.
pub fn decode_usage(v: w::TokenUsage) -> p::TokenUsage {
    p::TokenUsage {
        input: v.input,
        output: v.output,
        cache_read: v.cache_read,
        cache_write: v.cache_write,
        reasoning: v.reasoning,
        reasoning_unknown: v.reasoning_unknown,
    }
}

fn utf8(v: Vec<u8>) -> Result<String> {
    String::from_utf8(v).map_err(|e| invalid(e.to_string()))
}
fn decode_text<M>(
    packet: &Request<M>,
    inline: &str,
    r: &Option<w::AttachmentRef>,
) -> Result<String> {
    let Some(r) = r else {
        return Ok(inline.to_owned());
    };
    let (media, data) = attachment(packet, r)?;
    if !inline.is_empty() || media != MEDIA_TEXT {
        return Err(invalid("expected a single text body"));
    }
    utf8(data.to_vec())
}
fn borrowed_json<M>(packet: &mut Request<M>, v: &Value) -> Result<w::AttachmentRef> {
    let d = serde_json::to_vec(v).map_err(|e| err(STATUS_INTERNAL, e.to_string()))?;
    packet.attach(Attachment::borrowed(MEDIA_JSON, d))
}
fn borrowed_text<M>(
    packet: &mut Request<M>,
    v: &str,
) -> Result<(String, Option<w::AttachmentRef>)> {
    if v.len() <= INLINE_TEXT_BYTES {
        return Ok((v.to_owned(), None));
    }
    Ok((
        String::new(),
        Some(packet.attach(Attachment::borrowed(MEDIA_TEXT, v.as_bytes().to_vec()))?),
    ))
}

/// Encode a projected tool state with optional bodies.
pub fn tool_state<M>(
    packet: &mut Request<M>,
    s: &p::ToolPartState,
    bodies: bool,
) -> Result<w::ToolPartState> {
    encode_tool_state(packet, s, bodies, json)
}
fn encode_tool_state<M>(
    packet: &mut Request<M>,
    state: &p::ToolPartState,
    bodies: bool,
    attach: impl Fn(&mut Request<M>, &Value) -> Result<w::AttachmentRef>,
) -> Result<w::ToolPartState> {
    use {p::ToolPartState as S, w::ToolPartPhase as P};
    let (phase, input) = match state {
        S::Pending { input } => (P::Pending, input),
        S::Running { input } => (P::Running, input),
        S::Completed { input, .. } => (P::Completed, input),
        S::Error { input, .. } => (P::Error, input),
    };
    let mut wire = w::ToolPartState {
        phase: phase as i32,
        ..Default::default()
    };
    if bodies {
        wire.input = Some(attach(packet, input)?);
        match state {
            S::Completed {
                output, time_ms, ..
            } => {
                wire.output = Some(attach(packet, output)?);
                wire.time_millis = Some(*time_ms);
            }
            S::Error { message, value, .. } => {
                wire.error_message = Some(message.clone());
                wire.error_value = value.as_ref().map(|v| attach(packet, v)).transpose()?;
            }
            _ => {}
        }
    }
    Ok(wire)
}
fn decode_tool_state<M>(packet: &Request<M>, state: &w::ToolPartState) -> Result<p::ToolPartState> {
    use {p::ToolPartState as S, w::ToolPartPhase as P};
    let input = body(packet, &state.input)?;
    Ok(match P::try_from(state.phase).ok() {
        Some(P::Pending) => S::Pending { input },
        Some(P::Running) => S::Running { input },
        Some(P::Completed) => S::Completed {
            input,
            output: body(packet, &state.output)?,
            time_ms: state.time_millis.unwrap_or_default(),
        },
        Some(P::Error) => S::Error {
            input,
            message: required(state.error_message.clone(), "tool error message")?,
            value: decode_body(packet, &state.error_value)?,
        },
        _ => return Err(invalid("invalid tool state")),
    })
}

/// Encode a normalized message, putting large bodies in call attachments.
pub fn encode_message<M>(packet: &mut Request<M>, value: &p::Message) -> Result<w::Message> {
    use w::message_part::Content;
    let mut wire = w::Message {
        message_id: value.id().to_string(),
        ..Default::default()
    };
    let parts = match value {
        p::Message::System { content, .. } => {
            wire.role = w::MessageRole::System as i32;
            let (inline, att) = borrowed_text(packet, content)?;
            wire.system_content = att.is_none().then_some(inline);
            wire.system_body = att;
            return Ok(wire);
        }
        p::Message::User { parts, .. } => {
            wire.role = w::MessageRole::User as i32;
            parts
        }
        p::Message::Assistant {
            parts,
            agent,
            model: m,
            last_step_start,
            last_round,
            finish: f,
            tokens,
            ..
        } => {
            wire.role = w::MessageRole::Assistant as i32;
            wire.agent = Some(agent.to_string());
            wire.model = Some(model(m));
            wire.last_step_start = last_step_start.map(|o| o as u64);
            wire.last_round = last_round.map(usage);
            wire.finish = f.map_or(0, finish);
            wire.tokens = tokens.map(usage);
            parts
        }
    };
    for part in parts {
        let (id, content) = match part {
            p::Part::Text { id, text } => {
                let (i, a) = borrowed_text(packet, text)?;
                (id, a.map_or(Content::Text(i), Content::TextBody))
            }
            p::Part::Reasoning {
                id,
                text,
                provider_data,
            } => {
                let (text, text_body) = borrowed_text(packet, text)?;
                (
                    id,
                    Content::Reasoning(w::ReasoningPart {
                        text,
                        text_body,
                        reason: None,
                        provider_data: provider_data
                            .as_ref()
                            .map(|v| borrowed_json(packet, v))
                            .transpose()?,
                    }),
                )
            }
            p::Part::Media {
                id,
                media_type,
                data,
                filename,
            } => (
                id,
                Content::Media(w::MediaPart {
                    media_type: media_type.clone(),
                    filename: filename.clone(),
                    data: Some(
                        packet
                            .attach(Attachment::borrowed(MEDIA_TEXT, data.as_bytes().to_vec()))?,
                    ),
                    ..Default::default()
                }),
            ),
            p::Part::Tool {
                id,
                call_id,
                name,
                state,
                provider_data,
            } => (
                id,
                Content::Tool(w::ToolPart {
                    call_id: call_id.to_string(),
                    name: name.to_string(),
                    state: Some(encode_tool_state(packet, state, true, borrowed_json)?),
                    provider_data: provider_data
                        .as_ref()
                        .map(|v| borrowed_json(packet, v))
                        .transpose()?,
                    eviction_notice: None,
                }),
            ),
        };
        wire.parts.push(w::MessagePart {
            part_id: id.to_string(),
            content: Some(content),
        });
    }
    Ok(wire)
}

/// Decode a native message with its local attachment table.
pub fn decode_message<M>(packet: &Request<M>, value: &w::Message) -> Result<p::Message> {
    use w::message_part::Content;
    let id = parse(&value.message_id)?;
    let parts = value
        .parts
        .iter()
        .map(|part| {
            let id = parse(&part.part_id)?;
            Ok(match required(part.content.as_ref(), "message part")? {
                Content::Text(t) => p::Part::Text {
                    id,
                    text: t.clone(),
                },
                Content::TextBody(r) => p::Part::Text {
                    id,
                    text: decode_text(packet, "", &Some(*r))?,
                },
                Content::Reasoning(r) => p::Part::Reasoning {
                    id,
                    text: decode_text(packet, &r.text, &r.text_body)?,
                    provider_data: decode_body(packet, &r.provider_data)?,
                },
                Content::Tool(t) => p::Part::Tool {
                    id,
                    call_id: parse(&t.call_id)?,
                    name: t.name.clone().into(),
                    state: decode_tool_state(packet, required(t.state.as_ref(), "tool state")?)?,
                    provider_data: decode_body(packet, &t.provider_data)?,
                },
                Content::Media(m) => p::Part::Media {
                    id,
                    media_type: m.media_type.clone(),
                    data: match &m.data {
                        Some(r) => utf8(attachment(packet, r)?.1.to_vec())?,
                        None => required(m.uri.clone(), "media data or URI")?,
                    },
                    filename: m.filename.clone(),
                },
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(match decode_role(value.role)? {
        p::Role::User => p::Message::User { id, parts },
        p::Role::System => p::Message::System {
            id,
            content: if value.system_body.is_some() {
                decode_text(
                    packet,
                    value.system_content.as_deref().unwrap_or(""),
                    &value.system_body,
                )?
            } else {
                required(value.system_content.clone(), "system content")?
            },
        },
        p::Role::Assistant => p::Message::Assistant {
            id,
            parts,
            agent: required(value.agent.clone(), "agent")?.into(),
            model: model_ref(required(value.model.as_ref(), "model")?),
            last_step_start: value.last_step_start.map(|v| v as usize),
            last_round: value.last_round.map(decode_usage),
            finish: (value.finish != 0)
                .then(|| decode_finish(value.finish))
                .transpose()?,
            tokens: value.tokens.map(decode_usage),
        },
    })
}

trait WireField<W>: Sized {
    fn to_wire<M>(&self, pkt: &mut Request<M>) -> Result<W>;
    fn from_wire<M>(pkt: &Request<M>, w: W) -> Result<Self>;
}

macro_rules! wire_fields {
    (clone: [$($t:ty),*]; id: [$($id:ty),*]; opt_id: [$($oid:ty),*]; nt: [$($nt:ty),*];) => {
        $(impl WireField<$t> for $t {
            fn to_wire<M>(&self, _: &mut Request<M>) -> Result<$t> { Ok(self.clone()) }
            fn from_wire<M>(_: &Request<M>, w: $t) -> Result<Self> { Ok(w) }
        })*
        $(impl WireField<String> for $id {
            fn to_wire<M>(&self, _: &mut Request<M>) -> Result<String> { Ok(self.to_string()) }
            fn from_wire<M>(_: &Request<M>, w: String) -> Result<Self> { parse(&w) }
        })*
        $(impl WireField<Option<String>> for Option<$oid> {
            fn to_wire<M>(&self, _: &mut Request<M>) -> Result<Option<String>> { Ok(self.map(|x| x.to_string())) }
            fn from_wire<M>(_: &Request<M>, w: Option<String>) -> Result<Self> { w.as_deref().map(parse).transpose() }
        })*
        $(impl WireField<String> for $nt {
            fn to_wire<M>(&self, _: &mut Request<M>) -> Result<String> { Ok(self.0.clone()) }
            fn from_wire<M>(_: &Request<M>, w: String) -> Result<Self> { Ok(w.into()) }
        })*
    };
}

wire_fields! {
    clone: [bool, u32, u64, Option<u32>, String, Option<String>];
    id: [p::SessionId, p::MessageId, p::PartId, p::ToolCallId, serde_json::Number];
    opt_id: [p::SessionId, p::ProjectId, p::MessageId, p::ToolCallId];
    nt: [p::AgentName, p::ToolName];
}

macro_rules! wire_impl {
    ($($dom:ty => $wire:ty { |$s:ident, $ep:ident| $enc:expr; |$dp:ident, $w:ident| $dec:expr })*) => {$(
        impl WireField<$wire> for $dom {
            fn to_wire<M>(&self, $ep: &mut Request<M>) -> Result<$wire> { let $s = self; $enc }
            fn from_wire<M>($dp: &Request<M>, $w: $wire) -> Result<Self> { $dec }
        }
    )*};
}

wire_impl! {
    String => Vec<u8> { |s, _p| Ok(s.as_bytes().to_vec()); |_p, w| utf8(w) }
    Option<p::AgentName> => Option<String> { |s, _p| Ok(s.as_ref().map(|x| x.0.clone())); |_p, w| Ok(w.map(Into::into)) }
    p::ModelRef => Option<w::ModelRef> { |s, _p| Ok(Some(model(s))); |_p, w| Ok(model_ref(required(w.as_ref(), "model")?)) }
    Option<p::ModelRef> => Option<w::ModelRef> { |s, _p| Ok(s.as_ref().map(model)); |_p, w| Ok(w.as_ref().map(model_ref)) }
    Option<p::FinishCause> => Option<i32> { |s, _p| Ok(s.map(cause)); |_p, w| w.map(decode_cause).transpose() }
    Value => Option<w::AttachmentRef> { |s, p| Ok(Some(json(p, s)?)); |p, w| body(p, &w) }
    Option<Value> => Option<w::AttachmentRef> { |s, p| s.as_ref().map(|v| json(p, v)).transpose(); |p, w| decode_body(p, &w) }
    Option<Box<p::permission::ToolAuthorization>> => Option<w::AttachmentRef> { |s, p| s.as_ref().map(|v| json(p, v)).transpose(); |p, w| decode_body(p, &w) }
    Vec<Value> => Vec<w::AttachmentRef> { |s, p| s.iter().map(|v| json(p, v)).collect(); |p, w| w.into_iter().map(|r| body(p, &Some(r))).collect() }
    p::ConfigGeneration => u64 { |s, _p| Ok(s.get()); |_p, w| serde_json::from_value(Value::from(w)).map_err(|e| invalid(e.to_string())) }
    p::TokenUsage => Option<w::TokenUsage> { |s, _p| Ok(Some(usage(*s))); |_p, w| Ok(decode_usage(required(w, "tokens")?)) }
    Option<p::TokenUsage> => Option<w::TokenUsage> { |s, _p| Ok(s.map(usage)); |_p, w| Ok(w.map(decode_usage)) }
    Option<p::event::ViewRef> => Option<w::ViewRef> {
        |s, _p| Ok(s.as_ref().map(|v| w::ViewRef { cut: v.cut.0, request_sha256: v.request_sha256.clone() }));
        |_p, w| Ok(w.map(|v| p::event::ViewRef { cut: p::EventSeq(v.cut), request_sha256: v.request_sha256 }))
    }
    p::ToolPartState => Option<w::ToolPartState> { |s, p| Ok(Some(tool_state(p, s, true)?)); |p, w| decode_tool_state(p, required(w.as_ref(), "tool state")?) }
    Option<p::event::StepCut> => Option<w::StepCut> {
        |s, _p| Ok(s.map(|c| w::StepCut { through_part: c.through_part.to_string(), kept_head: c.kept_head.to_string() }));
        |_p, w| w.map(|c| Ok(p::event::StepCut { through_part: parse(&c.through_part)?, kept_head: parse(&c.kept_head)? })).transpose()
    }
    p::revert::FileState => Option<w::FileState> {
        |s, _p| {
            use {p::revert::FileState as S, w::FileStateKind as K};
            Ok(Some(match s {
                S::Absent => w::FileState { kind: K::Absent as i32, ..Default::default() },
                S::Stored { hash, size } => w::FileState { kind: K::Stored as i32, hash: Some(hash.clone()), size: Some(*size), reason: None },
                S::Omitted { size, reason } => w::FileState { kind: K::Omitted as i32, hash: None, size: Some(*size), reason: Some(reason.clone()) },
            }))
        };
        |_p, w| {
            use {p::revert::FileState as S, w::FileStateKind as K};
            let v = required(w, "file state")?;
            match K::try_from(v.kind) {
                Ok(K::Absent) => Ok(S::Absent),
                Ok(K::Stored) => Ok(S::Stored { hash: required(v.hash, "file hash")?, size: required(v.size, "file size")? }),
                Ok(K::Omitted) => Ok(S::Omitted { size: v.size.unwrap_or_default(), reason: required(v.reason, "file omission reason")? }),
                _ => Err(invalid("invalid file state kind")),
            }
        }
    }
    Vec<p::TodoItem> => Vec<w::TodoItem> {
        |s, _p| Ok(s.iter().map(|x| w::TodoItem { id: x.id.clone(), content: x.content.clone(), status: todo_status(x.status) }).collect());
        |_p, w| w.into_iter().map(|x| Ok(p::TodoItem { id: x.id, content: x.content, status: decode_todo_status(x.status)? })).collect()
    }
    Vec<p::revert::FileChange> => Vec<w::FileChange> {
        |s, p| s.iter().map(|x| Ok(w::FileChange { path: x.path.to_wire(p)?, before: x.before.to_wire(p)?, observed: x.observed })).collect();
        |p, w| w.into_iter().map(|x| Ok(p::revert::FileChange { path: utf8(x.path)?, before: WireField::from_wire(p, x.before)?, observed: x.observed })).collect()
    }
    Vec<p::event::FileStamp> => Vec<w::FileStamp> {
        |s, _p| Ok(s.iter().map(|x| w::FileStamp { path: x.path.as_bytes().to_vec(), mtime_ns: x.mtime_ns, size: x.size }).collect());
        |_p, w| w.into_iter().map(|x| Ok(p::event::FileStamp { path: utf8(x.path)?, mtime_ns: x.mtime_ns, size: x.size })).collect()
    }
    Vec<p::revert::FileRestore> => Vec<w::FileRestore> {
        |s, p| s.iter().map(|x| Ok(w::FileRestore { path: x.path.to_wire(p)?, restored: x.restored.to_wire(p)?, saved: x.saved.to_wire(p)?, observed: x.observed, error: x.error.clone() })).collect();
        |p, w| w.into_iter().map(|x| Ok(p::revert::FileRestore { path: utf8(x.path)?, restored: WireField::from_wire(p, x.restored)?, saved: WireField::from_wire(p, x.saved)?, observed: x.observed, error: x.error })).collect()
    }
}

macro_rules! event_codec {
    (empty: [$($ev:ident),*]; attached: [$($av:ident => $ak:literal),*]; structs: [$($dv:ident($wt:ident): [$($f:ident),*]),* $(,)?];) => {
        /// Encode an event and append any referenced attachments.
        pub fn encode_event<M>(packet: &mut Request<M>, value: &p::Event) -> Result<w::Event> {
            use w::event::Payload;
            let payload = match value {
                $(p::Event::$ev { .. } => Payload::$ev(w::Empty {}),)*
                $(p::Event::$av { .. } => return attached_event(packet, $ak, value),)*
                $(p::Event::$dv { $($f,)* .. } => Payload::$dv(w::$wt { $($f: $f.to_wire(packet)?,)* }),)*
                p::Event::SessionArchived { archived, .. } => Payload::SessionArchived(w::SessionArchived { archived_number: archived.to_string() }),
                p::Event::Error { code, message, failed_message, .. } => Payload::Error(w::EventError { code: code.clone(), message: message.clone(), failed_message: failed_message.to_wire(packet)? }),
            };
            Ok(w::Event { payload: Some(payload) })
        }
        /// Decode a native event in the supplied session scope.
        pub fn decode_event<M>(packet: &Request<M>, session: p::SessionId, value: w::Event) -> Result<p::Event> {
            use w::event::Payload;
            Ok(match required(value.payload, "event payload")? {
                $(Payload::$ev(_) => p::Event::$ev { session },)*
                $(Payload::$dv(i) => p::Event::$dv { session, $($f: WireField::from_wire(packet, i.$f)?,)* },)*
                Payload::SessionArchived(i) => p::Event::SessionArchived { session, archived: parse(&i.archived_number)? },
                Payload::Error(i) => p::Event::Error { session: Some(session), code: i.code, message: i.message, failed_message: WireField::from_wire(packet, i.failed_message)? },
                Payload::AttachedEvent(i) => {
                    let event: p::Event = required(decode_body(packet, &i.json)?, "attached event body")?;
                    let enc = serde_json::to_value(&event).map_err(|e| invalid(e.to_string()))?;
                    if enc.get("type").and_then(Value::as_str) != Some(i.kind.as_str()) || event.session() != Some(session) {
                        return Err(invalid("attached event does not match its envelope"));
                    }
                    event
                }
            })
        }
    };
}

event_codec! {
    empty: [InitialContextInvalidated, SessionUnarchived];
    attached: [
        PermissionBatchDecided => "permission_batch_decided",
        PermissionGrantIssued => "permission_grant_issued",
        PermissionGrantBudgetChanged => "permission_grant_budget_changed",
        PermissionGrantRevoked => "permission_grant_revoked"
    ];
    structs: [
        SessionCreated(SessionCreated): [parent, agent, model, workdir, project, kind],
        InitialContextRecorded(InitialContextRecorded): [text],
        SessionAgentModelOverrideSet(SessionAgentModelOverrideSet): [agent, model],
        SessionPermissionModeSet(SessionPermissionModeSet): [mode],
        SessionTitled(SessionTitled): [title],
        SessionMetadataSet(SessionMetadataSet): [metadata],
        SessionEphemeralSet(SessionEphemeralSet): [ephemeral],
        AgentSwitched(AgentSwitched): [agent],
        ModelSwitched(ModelSwitched): [model],
        CommandExecuted(CommandExecuted): [command, arguments, message],
        MessageStarted(MessageStarted): [message, role, agent, model],
        TurnBindingRecorded(TurnBindingRecorded): [message, generation, system_sha256, tools_sha256],
        UserPromptContextRecorded(UserPromptContextRecorded): [message, files, agents],
        MessageFinished(MessageFinished): [message, role, finish, tokens, cause],
        PartDeleted(PartDeleted): [message, part],
        StepStarted(StepStarted): [message, step, view],
        StepFinished(StepFinished): [message, step, finish, error],
        TextStart(TextStart): [message, part],
        TextDelta(TextDelta): [message, part, delta],
        TextReplace(TextReplace): [message, part, text],
        TextEnd(TextEnd): [message, part],
        ReasoningStart(ReasoningStart): [message, part, reason],
        ReasoningDelta(ReasoningDelta): [message, part, delta],
        ReasoningEnd(ReasoningEnd): [message, part, provider_data],
        ReasoningReplace(ReasoningReplace): [message, part, text],
        ToolInputStart(ToolInputStart): [message, part, call, name],
        ToolInputDelta(ToolInputDelta): [message, part, call, name, delta],
        ToolCallRequested(ToolCallRequested): [message, part, call, name, input, provider_data],
        ToolResult(EventToolResult): [message, part, call, output, time_ms, authorization],
        ToolError(EventToolError): [message, part, call, message_text, value, authorization],
        ToolPartUpdated(ToolPartUpdated): [message, part, state],
        SessionForked(SessionForked): [source, before_message],
        UsageRecorded(UsageRecorded): [message, step, model, purpose, tokens],
        Extension(EventExtension): [bundle, kind, payload],
        ContextCompacted(ContextCompacted): [message, strategy, from_message, to_message, folded_count, input_tokens_est, threshold, step_cut],
        TodosUpdated(TodosUpdated): [todos],
        FilesChanged(FilesChanged): [message, call, files],
        FilesObserved(FilesObserved): [external, files],
        SessionReverted(SessionReverted): [message, files],
        SessionUnreverted(SessionUnreverted): [files],
    ];
}
