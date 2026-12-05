//! Conversions between the domain model and the generated v3 transport.

use super::{Attachment, domain as p};
use hya_native_v3_wire::ffi::{
    MEDIA_JSON, MEDIA_OPAQUE, MEDIA_TEXT, STATUS_INTERNAL, STATUS_INVALID_ARGUMENT,
};
use hya_native_v3_wire::rpc::{CallError, Packet};
use hya_native_v3_wire::wire::{self as w, host as h};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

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

fn err(code: u32, msg: impl Into<String>) -> CallError {
    CallError {
        code,
        message: msg.into(),
        detail: Vec::new(),
    }
}
/// An `INVALID_ARGUMENT` error.
pub fn invalid(msg: impl Into<String>) -> CallError {
    err(STATUS_INVALID_ARGUMENT, msg)
}
/// Require a present field.
pub fn required<T>(v: Option<T>, field: &str) -> Result<T> {
    v.ok_or_else(|| invalid(format!("missing {field}")))
}
/// Parse a string field such as an id.
pub fn parse<T: std::str::FromStr>(v: &str) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    v.parse().map_err(|e: T::Err| invalid(e.to_string()))
}
/// Resolve a reference to its media tag and bytes.
pub fn attachment<'a, M>(pkt: &'a Request<M>, r: &w::AttachmentRef) -> Result<(u32, &'a [u8])> {
    let d = pkt.attachment(r)?;
    Ok((d.media(), d.bytes()))
}
fn attach_json<M>(
    pkt: &mut Request<M>,
    v: &impl Serialize,
    borrowed: bool,
) -> Result<w::AttachmentRef> {
    let b = serde_json::to_vec(v).map_err(|e| err(STATUS_INTERNAL, e.to_string()))?;
    pkt.attach(if borrowed {
        Attachment::borrowed(MEDIA_JSON, b)
    } else {
        Attachment::owned(MEDIA_JSON, b)
    })
}
fn opt_json<M>(
    pkt: &mut Request<M>,
    v: &Option<impl Serialize>,
    borrowed: bool,
) -> Result<Option<w::AttachmentRef>> {
    v.as_ref()
        .map(|x| attach_json(pkt, x, borrowed))
        .transpose()
}
/// Attach a serializable value as an exact JSON payload.
pub fn json<M>(pkt: &mut Request<M>, v: &impl Serialize) -> Result<w::AttachmentRef> {
    attach_json(pkt, v, false)
}
/// Read a JSON attachment, checking its media tag and reference.
pub fn decode_body<M, T: DeserializeOwned>(
    pkt: &Request<M>,
    r: &Option<w::AttachmentRef>,
) -> Result<Option<T>> {
    r.as_ref()
        .map(|r| {
            let (media, bytes) = attachment(pkt, r)?;
            if media != MEDIA_JSON {
                return Err(invalid("expected a JSON attachment"));
            }
            serde_json::from_slice(bytes).map_err(|e| invalid(e.to_string()))
        })
        .transpose()
}
/// Read an optional JSON attachment, `null` when absent.
pub fn body<M>(pkt: &Request<M>, r: &Option<w::AttachmentRef>) -> Result<Value> {
    Ok(decode_body(pkt, r)?.unwrap_or(Value::Null))
}
/// Decode an event-log envelope in the enclosing packet's attachment scope.
pub fn decode_envelope<M>(pkt: &Request<M>, v: w::Envelope) -> Result<p::Envelope> {
    Ok(p::Envelope {
        seq: p::EventSeq(v.seq),
        ts_millis: v.timestamp_millis,
        event: decode_event(pkt, parse(&v.session)?, required(v.event, "event")?)?,
    })
}
/// Encode a log envelope and append any referenced attachments.
pub fn encode_envelope<M>(pkt: &mut Request<M>, v: &p::Envelope) -> Result<w::Envelope> {
    Ok(w::Envelope {
        session: v
            .event
            .session()
            .map(|id| id.to_string())
            .unwrap_or_default(),
        seq: v.seq.0,
        timestamp_millis: v.ts_millis,
        event: Some(encode_event(pkt, &v.event)?),
    })
}
/// Read the complete prepared asset model.
pub fn decode_bundle<M>(pkt: &Request<M>, b: &h::BundleDescriptor) -> Result<p::bundle::Bundle> {
    required(decode_body(pkt, &b.manifest)?, "prepared bundle manifest")
}
/// Convert a domain model reference to the native wire shape.
pub fn model(v: &p::ModelRef) -> w::ModelRef {
    let (provider, model) = v.as_str().split_once('/').unwrap_or(("", v.as_str()));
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
pub fn attached_event<M>(pkt: &mut Request<M>, kind: &str, v: &p::Event) -> Result<w::Event> {
    Ok(w::Event {
        payload: Some(w::event::Payload::AttachedEvent(w::AttachedEvent {
            kind: kind.to_owned(),
            json: Some(json(pkt, v)?),
        })),
    })
}

macro_rules! enum_codec {
    ($($vis:vis $enc:ident, $dec:ident, $wire:path, $dom:path => [$($v:ident),+]);* $(;)?) => {$(
        #[doc = concat!("Encode ", stringify!($dom), ".")]
        $vis fn $enc(value: $dom) -> i32 { use {$dom as D, $wire as W}; match value { $(D::$v => W::$v as i32),+ } }
        #[doc = concat!("Decode ", stringify!($wire), ".")]
        $vis fn $dec(value: i32) -> Result<$dom> {
            use {$dom as D, $wire as W};
            match W::try_from(value).ok() { $(Some(W::$v) => Ok(D::$v),)+ _ => Err(invalid(concat!("invalid ", stringify!($wire)))) }
        }
        impl WireField<i32> for $dom {
            fn to_wire<M>(&self, _: &mut Request<M>) -> Result<i32> { Ok($enc(*self)) }
            fn from_wire<M>(_: &Request<M>, w: i32) -> Result<Self> { $dec(w) }
        }
    )*};
}
enum_codec! {
    pub role, decode_role, w::MessageRole, p::Role => [System, User, Assistant];
    pub finish, decode_finish, w::FinishReason, p::FinishReason => [Stop, Length, ToolCalls, Cancelled, Error];
    pub cause, decode_cause, w::FinishCause, p::FinishCause => [UserCancel, Shutdown, LeaderFailed, Interrupted, ProviderError, Archived, Other];
    pub purpose, decode_purpose, w::UsagePurpose, p::UsagePurpose => [Turn, Title, Compaction, Other];
    pub session_kind, decode_session_kind, w::SessionKind, p::SessionKind => [Project, Temporary];
    pub todo_status, decode_todo_status, w::TodoStatus, p::TodoStatus => [Pending, InProgress, Blocked, Completed];
    pub compaction, decode_compaction, w::CompactionStrategy, p::event::CompactionStrategy => [Native, LocalSummarizer, SnapCompact, Handoff, Rewrite];
    agent_role, decode_agent_role, h::AgentRole, p::bundle::AgentRole => [Main, Child];
    handoff_policy, decode_handoff_policy, h::HandoffPolicy, p::bundle::HandoffPolicy => [Model, Deterministic];
}

macro_rules! bi_usage {
    ($($f:ident),+) => {
        /// Encode domain token counters.
        pub fn usage(v: p::TokenUsage) -> w::TokenUsage { w::TokenUsage { $($f: v.$f),+ } }
        /// Decode v3 token counters.
        pub fn decode_usage(v: w::TokenUsage) -> p::TokenUsage { p::TokenUsage { $($f: v.$f),+ } }
    };
}
bi_usage!(
    input,
    output,
    cache_read,
    cache_write,
    reasoning,
    reasoning_unknown
);

fn utf8(v: Vec<u8>) -> Result<String> {
    String::from_utf8(v).map_err(|e| invalid(e.to_string()))
}
fn nz<T>(raw: i32, f: fn(i32) -> Result<T>) -> Result<Option<T>> {
    (raw != 0).then(|| f(raw)).transpose()
}
fn decode_text<M>(pkt: &Request<M>, inline: &str, r: &Option<w::AttachmentRef>) -> Result<String> {
    let Some(r) = r else {
        return Ok(inline.to_owned());
    };
    let (media, data) = attachment(pkt, r)?;
    if !inline.is_empty() || media != MEDIA_TEXT {
        return Err(invalid("expected a single text body"));
    }
    utf8(data.to_vec())
}
fn borrowed_text<M>(pkt: &mut Request<M>, v: &str) -> Result<(String, Option<w::AttachmentRef>)> {
    if v.len() <= INLINE_TEXT_BYTES {
        Ok((v.to_owned(), None))
    } else {
        Ok((
            String::new(),
            Some(pkt.attach(Attachment::borrowed(MEDIA_TEXT, v.as_bytes().to_vec()))?),
        ))
    }
}

/// Encode a projected tool state with optional bodies.
pub fn tool_state<M>(
    pkt: &mut Request<M>,
    s: &p::ToolPartState,
    bodies: bool,
) -> Result<w::ToolPartState> {
    encode_tool_state(pkt, s, bodies, false)
}
fn encode_tool_state<M>(
    pkt: &mut Request<M>,
    state: &p::ToolPartState,
    bodies: bool,
    borrowed: bool,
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
        wire.input = Some(attach_json(pkt, input, borrowed)?);
        match state {
            S::Completed {
                output, time_ms, ..
            } => {
                wire.output = Some(attach_json(pkt, output, borrowed)?);
                wire.time_millis = Some(*time_ms);
            }
            S::Error { message, value, .. } => {
                wire.error_message = Some(message.clone());
                wire.error_value = opt_json(pkt, value, borrowed)?;
            }
            _ => {}
        }
    }
    Ok(wire)
}
fn decode_tool_state<M>(
    pkt: &Request<M>,
    state: &w::ToolPartState,
    empty_err: bool,
) -> Result<p::ToolPartState> {
    use {p::ToolPartState as S, w::ToolPartPhase as P};
    let input = body(pkt, &state.input)?;
    Ok(match P::try_from(state.phase).ok() {
        Some(P::Pending) => S::Pending { input },
        Some(P::Running) => S::Running { input },
        Some(P::Completed) => S::Completed {
            input,
            output: body(pkt, &state.output)?,
            time_ms: state.time_millis.unwrap_or_default(),
        },
        Some(P::Error) => S::Error {
            input,
            message: if empty_err {
                state.error_message.clone().unwrap_or_default()
            } else {
                required(state.error_message.clone(), "tool error message")?
            },
            value: decode_body(pkt, &state.error_value)?,
        },
        _ => return Err(invalid("invalid tool state")),
    })
}

enum WirePart {
    Text(p::PartId, String),
    Reasoning(p::PartId, String, Option<String>, Option<Value>),
    Tool(
        p::PartId,
        p::ToolCallId,
        p::ToolName,
        p::ToolPartState,
        Option<String>,
        Option<Value>,
    ),
    Media(p::PartId, String, String, Option<String>),
}
fn decode_part<M>(pkt: &Request<M>, part: &w::MessagePart, empty_err: bool) -> Result<WirePart> {
    use w::message_part::Content;
    let id = parse(&part.part_id)?;
    Ok(match required(part.content.as_ref(), "message part")? {
        Content::Text(t) => WirePart::Text(id, t.clone()),
        Content::TextBody(r) => WirePart::Text(id, decode_text(pkt, "", &Some(*r))?),
        Content::Reasoning(r) => WirePart::Reasoning(
            id,
            decode_text(pkt, &r.text, &r.text_body)?,
            r.reason.clone(),
            decode_body(pkt, &r.provider_data)?,
        ),
        Content::Tool(t) => WirePart::Tool(
            id,
            parse(&t.call_id)?,
            t.name.clone().into(),
            decode_tool_state(pkt, required(t.state.as_ref(), "tool state")?, empty_err)?,
            t.eviction_notice.clone(),
            decode_body(pkt, &t.provider_data)?,
        ),
        Content::Media(m) => {
            let data = match &m.data {
                Some(r) => utf8(attachment(pkt, r)?.1.to_vec())?,
                None => required(m.uri.clone(), "media data or URI")?,
            };
            WirePart::Media(id, m.media_type.clone(), data, m.filename.clone())
        }
    })
}

fn encode_part<M>(pkt: &mut Request<M>, part: &p::Part) -> Result<w::MessagePart> {
    use w::message_part::Content;
    let (id, content) = match part {
        p::Part::Text { id, text } => {
            let (i, a) = borrowed_text(pkt, text)?;
            (id, a.map_or(Content::Text(i), Content::TextBody))
        }
        p::Part::Reasoning {
            id,
            text,
            provider_data,
        } => {
            let (text, text_body) = borrowed_text(pkt, text)?;
            (
                id,
                Content::Reasoning(w::ReasoningPart {
                    text,
                    text_body,
                    reason: None,
                    provider_data: opt_json(pkt, provider_data, true)?,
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
                data: Some(pkt.attach(Attachment::borrowed(MEDIA_TEXT, data.as_bytes().to_vec()))?),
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
                state: Some(encode_tool_state(pkt, state, true, true)?),
                provider_data: opt_json(pkt, provider_data, true)?,
                eviction_notice: None,
            }),
        ),
    };
    Ok(w::MessagePart {
        part_id: id.to_string(),
        content: Some(content),
    })
}

struct MsgHead {
    id: p::MessageId,
    role: p::Role,
    agent: Option<p::AgentName>,
    model: Option<p::ModelRef>,
    last_step_start: Option<usize>,
    finish: Option<p::FinishReason>,
    tokens: Option<p::TokenUsage>,
}
fn decode_head(v: &w::Message) -> Result<MsgHead> {
    Ok(MsgHead {
        id: parse(&v.message_id)?,
        role: decode_role(v.role)?,
        agent: v.agent.clone().map(Into::into),
        model: v.model.as_ref().map(model_ref),
        last_step_start: v.last_step_start.map(|x| x as usize),
        finish: nz(v.finish, decode_finish)?,
        tokens: v.tokens.map(decode_usage),
    })
}

/// Encode a normalized message, putting large bodies in call attachments.
pub fn encode_message<M>(pkt: &mut Request<M>, value: &p::Message) -> Result<w::Message> {
    let mut wire = w::Message {
        message_id: value.id().to_string(),
        ..Default::default()
    };
    let parts = match value {
        p::Message::System { content, .. } => {
            wire.role = w::MessageRole::System as i32;
            let (inline, att) = borrowed_text(pkt, content)?;
            (wire.system_content, wire.system_body) = (att.is_none().then_some(inline), att);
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
            (
                wire.agent,
                wire.model,
                wire.last_step_start,
                wire.last_round,
                wire.finish,
                wire.tokens,
            ) = (
                Some(agent.to_string()),
                Some(model(m)),
                last_step_start.map(|o| o as u64),
                last_round.map(usage),
                f.map_or(0, finish),
                tokens.map(usage),
            );
            parts
        }
    };
    wire.parts = parts
        .iter()
        .map(|pt| encode_part(pkt, pt))
        .collect::<Result<_>>()?;
    Ok(wire)
}

/// Decode a native message with its local attachment table.
pub fn decode_message<M>(pkt: &Request<M>, v: &w::Message) -> Result<p::Message> {
    let h = decode_head(v)?;
    let parts = v
        .parts
        .iter()
        .map(|pt| {
            Ok(match decode_part(pkt, pt, false)? {
                WirePart::Text(id, text) => p::Part::Text { id, text },
                WirePart::Reasoning(id, text, _, provider_data) => p::Part::Reasoning {
                    id,
                    text,
                    provider_data,
                },
                WirePart::Tool(id, call_id, name, state, _, provider_data) => p::Part::Tool {
                    id,
                    call_id,
                    name,
                    state,
                    provider_data,
                },
                WirePart::Media(id, media_type, data, filename) => p::Part::Media {
                    id,
                    media_type,
                    data,
                    filename,
                },
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(match h.role {
        p::Role::User => p::Message::User { id: h.id, parts },
        p::Role::System => p::Message::System {
            id: h.id,
            content: if v.system_body.is_some() {
                decode_text(
                    pkt,
                    v.system_content.as_deref().unwrap_or(""),
                    &v.system_body,
                )?
            } else {
                required(v.system_content.clone(), "system content")?
            },
        },
        p::Role::Assistant => p::Message::Assistant {
            id: h.id,
            parts,
            agent: required(h.agent, "agent")?,
            model: required(h.model, "model")?,
            last_step_start: h.last_step_start,
            last_round: v.last_round.map(decode_usage),
            finish: h.finish,
            tokens: h.tokens,
        },
    })
}

pub use views::{decode_agent, decode_projection};

mod views {
    use super::*;

    /// Decode a complete agent descriptor.
    pub fn decode_agent(a: h::AgentDescriptor) -> Result<p::bundle::PreparedAgent> {
        let (pol, res) = (
            required(a.model_policy, "agent model policy")?,
            required(a.resources, "agent resources")?,
        );
        Ok(p::bundle::PreparedAgent {
            id: a.name.into(),
            description: a.description,
            role: decode_agent_role(a.role)?,
            handoff: decode_handoff_policy(a.handoff)?,
            color: a.color,
            prompt: a.system,
            prompt_source: a.prompt_source.map(utf8).transpose()?,
            prompt_digest: a.prompt_digest,
            model_policy: p::bundle::ModelPolicy {
                model: pol.model,
                category: pol.category,
                reasoning: pol.reasoning,
            },
            workdir: a.workdir.map(utf8).transpose()?,
            resource_view: p::bundle::ResourceView {
                allow: res.allow,
                deny: res.deny,
                aliases: res.aliases.into_iter().collect(),
                namespace: res.namespace,
            },
            can_spawn: a.can_spawn.into_iter().map(Into::into).collect(),
            private: a.private,
            advertise: a.advertise,
            hook_refs: a.hook_refs,
        })
    }

    /// Decode a bounded projection view.
    pub fn decode_projection<M>(
        pkt: &Request<M>,
        view: h::ProjectionView,
        enc: w::Encoding,
    ) -> Result<p::Projection> {
        let mut s = p::SessionProjection {
            kind: nz(view.session_kind, decode_session_kind)?.unwrap_or_default(),
            permission_mode: view.permission_mode,
            initial_context: view.initial_context,
            ephemeral: view.ephemeral,
            forked_from: WireField::from_wire(pkt, view.forked_from)?,
            forked_before: WireField::from_wire(pkt, view.forked_before)?,
            file_revision: view.file_revision,
            agent_model_overrides: view
                .agent_model_overrides
                .into_iter()
                .map(|(k, v)| (k, model_ref(&v)))
                .collect(),
            ..Default::default()
        };
        if let Some(m) = view.session {
            s.id = Some(parse(&m.session)?);
            s.parent = WireField::from_wire(pkt, m.parent)?;
            s.agent = m.agent.map(Into::into);
            s.model = m.model.as_ref().map(model_ref);
            s.workdir = m.workdir.map(utf8).transpose()?;
            s.project = WireField::from_wire(pkt, m.project)?;
            (s.title, s.metadata, s.archived) = (
                m.title,
                decode_body(pkt, &m.metadata)?,
                m.archived.then(|| 0.into()),
            );
        }
        for f in Vec::<p::event::FileStamp>::from_wire(pkt, view.files)? {
            s.files.insert(f.path.clone(), f);
        }
        if let Some(t) = view.todos {
            (s.todo_last_id, s.todos) = (t.last_id, Some(WireField::from_wire(pkt, t.items)?));
        }
        for row in view.usage {
            let (m, purp, u) = (
                model_ref(&required(row.model, "serving model")?),
                decode_purpose(row.purpose)?,
                required(row.usage, "usage totals")?,
            );
            let t = p::UsageTotals {
                input: u.input,
                output: u.output,
                cache_read: u.cache_read,
                cache_write: u.cache_write,
                reasoning: u.reasoning,
                reasoning_unknown_output: u.reasoning_unknown_output,
                rounds: u.calls,
            };
            s.usage.by_model.entry(m).or_default().merge(&t);
            s.usage.by_purpose.entry(purp).or_default().merge(&t);
        }
        s.messages = view
            .messages
            .into_iter()
            .map(|r| projected_message(pkt, r, enc))
            .collect::<Result<_>>()?;
        let extensions = view
            .extensions
            .into_iter()
            .map(|r| Ok((r.bundle, body(pkt, &r.value)?)))
            .collect::<Result<_>>()?;
        Ok(p::Projection {
            session: s,
            extensions,
            last_seq: view.through_seq,
        })
    }

    fn projected_message<M>(
        pkt: &Request<M>,
        row: h::ProjectedMessage,
        enc: w::Encoding,
    ) -> Result<p::MessageProjection> {
        let msg = match (row.message, row.message_body) {
            (Some(m), None) => m,
            (None, Some(r)) => {
                let (media, bytes) = attachment(pkt, &r)?;
                if media
                    != if enc == w::Encoding::Protojson {
                        MEDIA_JSON
                    } else {
                        MEDIA_OPAQUE
                    }
                {
                    return Err(invalid(
                        "projected message media does not match call encoding",
                    ));
                }
                hya_native_v3_wire::rpc::decode_message(bytes, enc as u32)?
            }
            _ => return Err(invalid("expected one projected message body")),
        };
        let h = decode_head(&msg)?;
        let mut parts = Vec::with_capacity(msg.parts.len());
        for pt in &msg.parts {
            match decode_part(pkt, pt, true)? {
                WirePart::Text(id, text) => parts.push(p::PartProjection::Text { id, text }),
                WirePart::Reasoning(id, text, reason, provider_data) => {
                    parts.push(p::PartProjection::Reasoning {
                        id,
                        text,
                        reason,
                        provider_data,
                    })
                }
                WirePart::Tool(id, call, name, state, eviction_notice, provider_data) => parts
                    .push(p::PartProjection::Tool {
                        id,
                        call,
                        name,
                        state,
                        eviction_notice,
                        provider_data,
                    }),
                WirePart::Media(..) => {}
            }
        }
        Ok(p::MessageProjection {
            id: h.id,
            role: h.role,
            agent: h.agent,
            model: h.model,
            finish: h.finish,
            tokens: h.tokens,
            last_step_start: h.last_step_start,
            time_created: row.created_millis,
            time_updated: row.updated_millis,
            config_generation: row.config_generation.map(p::ConfigGeneration::from_raw),
            cause: nz(row.finish_cause, decode_cause)?,
            usage: None,
            files: WireField::from_wire(pkt, row.files)?,
            agents: WireField::from_wire(pkt, row.agents)?,
            parts,
            folded_parts: row.folded_parts as usize,
            file_changes: row
                .file_changes
                .into_iter()
                .map(|r| {
                    let f = required(r.file, "file change")?;
                    Ok(p::FileChangeRecord {
                        call: WireField::from_wire(pkt, r.call_id)?,
                        path: utf8(f.path)?,
                        before: WireField::from_wire(pkt, f.before)?,
                        observed: f.observed,
                    })
                })
                .collect::<Result<_>>()?,
            error: row.error.map(|e| p::MessageError {
                code: e.detail.map_or_else(|| e.code.to_string(), |d| d.reason),
                message: e.message,
            }),
        })
    }
}

trait WireField<W>: Sized {
    fn to_wire<M>(&self, pkt: &mut Request<M>) -> Result<W>;
    fn from_wire<M>(pkt: &Request<M>, w: W) -> Result<Self>;
}
impl<T: WireField<W>, W> WireField<Vec<W>> for Vec<T> {
    fn to_wire<M>(&self, p: &mut Request<M>) -> Result<Vec<W>> {
        self.iter().map(|x| x.to_wire(p)).collect()
    }
    fn from_wire<M>(p: &Request<M>, w: Vec<W>) -> Result<Self> {
        w.into_iter().map(|x| T::from_wire(p, x)).collect()
    }
}
impl<T: WireField<W>, W> WireField<Option<W>> for Option<T> {
    fn to_wire<M>(&self, p: &mut Request<M>) -> Result<Option<W>> {
        self.as_ref().map(|x| x.to_wire(p)).transpose()
    }
    fn from_wire<M>(p: &Request<M>, w: Option<W>) -> Result<Self> {
        w.map(|x| T::from_wire(p, x)).transpose()
    }
}
impl<T: WireField<W>, W> WireField<W> for Box<T> {
    fn to_wire<M>(&self, p: &mut Request<M>) -> Result<W> {
        (**self).to_wire(p)
    }
    fn from_wire<M>(p: &Request<M>, w: W) -> Result<Self> {
        T::from_wire(p, w).map(Box::new)
    }
}

macro_rules! wire_fields {
    (clone: [$($t:ty),*]; id: [$($id:ty),*]; nt: [$($nt:ty),*]; structs: [$($ds:path => $ws:ident { $($f:ident),+ }),* $(,)?];) => {
        $(impl WireField<$t> for $t { fn to_wire<M>(&self, _: &mut Request<M>) -> Result<$t> { Ok(self.clone()) } fn from_wire<M>(_: &Request<M>, w: $t) -> Result<Self> { Ok(w) } })*
        $(impl WireField<String> for $id { fn to_wire<M>(&self, _: &mut Request<M>) -> Result<String> { Ok(self.to_string()) } fn from_wire<M>(_: &Request<M>, w: String) -> Result<Self> { parse(&w) } })*
        $(impl WireField<String> for $nt { fn to_wire<M>(&self, _: &mut Request<M>) -> Result<String> { Ok(self.0.clone()) } fn from_wire<M>(_: &Request<M>, w: String) -> Result<Self> { Ok(w.into()) } })*
        $(impl WireField<w::$ws> for $ds {
            fn to_wire<M>(&self, p: &mut Request<M>) -> Result<w::$ws> { Ok(w::$ws { $($f: self.$f.to_wire(p)?),+ }) }
            fn from_wire<M>(p: &Request<M>, w: w::$ws) -> Result<Self> { Ok(Self { $($f: WireField::from_wire(p, w.$f)?),+ }) }
        })*
    };
}
wire_fields! {
    clone: [bool, u32, u64, i64, String];
    id: [p::SessionId, p::ProjectId, p::MessageId, p::PartId, p::ToolCallId, serde_json::Number];
    nt: [p::AgentName, p::ToolName];
    structs: [
        p::event::ViewRef => ViewRef { cut, request_sha256 },
        p::event::StepCut => StepCut { through_part, kept_head },
        p::TodoItem => TodoItem { id, content, status },
        p::revert::FileChange => FileChange { path, before, observed },
        p::event::FileStamp => FileStamp { path, mtime_ns, size },
        p::revert::FileRestore => FileRestore { path, restored, saved, observed, error },
    ];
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
    p::EventSeq => u64 { |s, _p| Ok(s.0); |_p, w| Ok(p::EventSeq(w)) }
    p::ModelRef => w::ModelRef { |s, _p| Ok(model(s)); |_p, w| Ok(model_ref(&w)) }
    p::ModelRef => Option<w::ModelRef> { |s, _p| Ok(Some(model(s))); |_p, w| Ok(model_ref(required(w.as_ref(), "model")?)) }
    Value => w::AttachmentRef { |s, p| json(p, s); |p, w| body(p, &Some(w)) }
    Value => Option<w::AttachmentRef> { |s, p| Ok(Some(json(p, s)?)); |p, w| body(p, &w) }
    p::permission::ToolAuthorization => w::AttachmentRef { |s, p| json(p, s); |p, w| required(decode_body(p, &Some(w))?, "tool authorization") }
    p::ConfigGeneration => u64 { |s, _p| Ok(s.get()); |_p, w| serde_json::from_value(Value::from(w)).map_err(|e| invalid(e.to_string())) }
    p::TokenUsage => w::TokenUsage { |s, _p| Ok(usage(*s)); |_p, w| Ok(decode_usage(w)) }
    p::TokenUsage => Option<w::TokenUsage> { |s, _p| Ok(Some(usage(*s))); |_p, w| Ok(decode_usage(required(w, "tokens")?)) }
    p::ToolPartState => Option<w::ToolPartState> { |s, p| Ok(Some(tool_state(p, s, true)?)); |p, w| decode_tool_state(p, required(w.as_ref(), "tool state")?, false) }
    p::revert::FileState => Option<w::FileState> {
        |s, _p| Ok(Some(match s {
            p::revert::FileState::Absent => w::FileState { kind: w::FileStateKind::Absent as i32, ..Default::default() },
            p::revert::FileState::Stored { hash, size } => w::FileState { kind: w::FileStateKind::Stored as i32, hash: Some(hash.clone()), size: Some(*size), reason: None },
            p::revert::FileState::Omitted { size, reason } => w::FileState { kind: w::FileStateKind::Omitted as i32, hash: None, size: Some(*size), reason: Some(reason.clone()) },
        }));
        |_p, w| {
            let v = required(w, "file state")?;
            match w::FileStateKind::try_from(v.kind) {
                Ok(w::FileStateKind::Absent) => Ok(p::revert::FileState::Absent),
                Ok(w::FileStateKind::Stored) => Ok(p::revert::FileState::Stored { hash: required(v.hash, "file hash")?, size: required(v.size, "file size")? }),
                Ok(w::FileStateKind::Omitted) => Ok(p::revert::FileState::Omitted { size: v.size.unwrap_or_default(), reason: required(v.reason, "file omission reason")? }),
                _ => Err(invalid("invalid file state kind")),
            }
        }
    }
}

macro_rules! event_codec {
    (@mk $pkt:ident, $wt:ident; $($f:ident),*) => { w::$wt { $($f: $f.to_wire($pkt)?,)* } };
    (@mk $pkt:ident, $_dv:ident $wt:ident; $($f:ident),*) => { w::$wt { $($f: $f.to_wire($pkt)?,)* } };
    (empty: [$($ev:ident),*]; attached: [$($av:ident => $ak:literal),*]; structs: [$($dv:ident $(($wt:ident))?: [$($f:ident),*]),* $(,)?];) => {
        /// Encode an event and append any referenced attachments.
        pub fn encode_event<M>(pkt: &mut Request<M>, value: &p::Event) -> Result<w::Event> {
            use w::event::Payload;
            let payload = match value {
                $(p::Event::$ev { .. } => Payload::$ev(w::Empty {}),)*
                $(p::Event::$av { .. } => return attached_event(pkt, $ak, value),)*
                $(p::Event::$dv { $($f,)* .. } => Payload::$dv(event_codec!(@mk pkt, $dv $($wt)?; $($f),*)),)*
                p::Event::SessionArchived { archived, .. } => Payload::SessionArchived(w::SessionArchived { archived_number: archived.to_string() }),
                p::Event::Error { code, message, failed_message, .. } => Payload::Error(w::EventError { code: code.clone(), message: message.clone(), failed_message: failed_message.to_wire(pkt)? }),
            };
            Ok(w::Event { payload: Some(payload) })
        }
        /// Decode a native event in the supplied session scope.
        pub fn decode_event<M>(pkt: &Request<M>, session: p::SessionId, value: w::Event) -> Result<p::Event> {
            use w::event::Payload;
            Ok(match required(value.payload, "event payload")? {
                $(Payload::$ev(_) => p::Event::$ev { session },)*
                $(Payload::$dv(i) => p::Event::$dv { session, $($f: WireField::from_wire(pkt, i.$f)?,)* },)*
                Payload::SessionArchived(i) => p::Event::SessionArchived { session, archived: parse(&i.archived_number)? },
                Payload::Error(i) => p::Event::Error { session: Some(session), code: i.code, message: i.message, failed_message: WireField::from_wire(pkt, i.failed_message)? },
                Payload::AttachedEvent(i) => {
                    let event: p::Event = required(decode_body(pkt, &i.json)?, "attached event body")?;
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
    attached: [PermissionBatchDecided => "permission_batch_decided", PermissionGrantIssued => "permission_grant_issued", PermissionGrantBudgetChanged => "permission_grant_budget_changed", PermissionGrantRevoked => "permission_grant_revoked"];
    structs: [
        SessionCreated: [parent, agent, model, workdir, project, kind],
        InitialContextRecorded: [text],
        SessionAgentModelOverrideSet: [agent, model],
        SessionPermissionModeSet: [mode],
        SessionTitled: [title],
        SessionMetadataSet: [metadata],
        SessionEphemeralSet: [ephemeral],
        AgentSwitched: [agent],
        ModelSwitched: [model],
        CommandExecuted: [command, arguments, message],
        MessageStarted: [message, role, agent, model],
        TurnBindingRecorded: [message, generation, system_sha256, tools_sha256],
        UserPromptContextRecorded: [message, files, agents],
        MessageFinished: [message, role, finish, tokens, cause],
        PartDeleted: [message, part],
        StepStarted: [message, step, view],
        StepFinished: [message, step, finish, error],
        TextStart: [message, part],
        TextDelta: [message, part, delta],
        TextReplace: [message, part, text],
        TextEnd: [message, part],
        ReasoningStart: [message, part, reason],
        ReasoningDelta: [message, part, delta],
        ReasoningEnd: [message, part, provider_data],
        ReasoningReplace: [message, part, text],
        ToolInputStart: [message, part, call, name],
        ToolInputDelta: [message, part, call, name, delta],
        ToolCallRequested: [message, part, call, name, input, provider_data],
        ToolResult(EventToolResult): [message, part, call, output, time_ms, authorization],
        ToolError(EventToolError): [message, part, call, message_text, value, authorization],
        ToolPartUpdated: [message, part, state],
        SessionForked: [source, before_message],
        UsageRecorded: [message, step, model, purpose, tokens],
        Extension(EventExtension): [bundle, kind, payload],
        ContextCompacted: [message, strategy, from_message, to_message, folded_count, input_tokens_est, threshold, step_cut],
        TodosUpdated: [todos],
        FilesChanged: [message, call, files],
        FilesObserved: [external, files],
        SessionReverted: [message, files],
        SessionUnreverted: [files],
    ];
}
