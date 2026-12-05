//! Conversions between the domain model and the generated v3 transport.
//!
//! One source compiled twice: as `hya_native_v3_wire::conversion` for bundles and
//! inside the host's `hya_tool_loader`. Each includer names its concrete
//! `Attachment` type and its `domain` model in the parent module, so packet
//! types infer as before.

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

fn error(code: u32, message: impl Into<String>) -> CallError {
    CallError {
        code,
        message: message.into(),
        detail: Vec::new(),
    }
}

/// An `INVALID_ARGUMENT` error.
pub fn invalid(message: impl Into<String>) -> CallError {
    error(STATUS_INVALID_ARGUMENT, message)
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
    value
        .parse()
        .map_err(|err: T::Err| invalid(err.to_string()))
}

/// Resolve a reference to its media tag and bytes.
pub fn attachment<'a, M>(
    packet: &'a Request<M>,
    reference: &w::AttachmentRef,
) -> Result<(u32, &'a [u8])> {
    let data = packet.attachment(reference)?;
    Ok((data.media(), data.bytes()))
}

/// Attach a serializable value as an exact JSON payload.
pub fn json<M>(packet: &mut Request<M>, value: &impl Serialize) -> Result<w::AttachmentRef> {
    let bytes = serde_json::to_vec(value).map_err(|err| error(STATUS_INTERNAL, err.to_string()))?;
    packet.attach(Attachment::owned(MEDIA_JSON, bytes))
}

/// Read a JSON attachment, checking its media tag and reference.
pub fn decode_body<M, T: DeserializeOwned>(
    packet: &Request<M>,
    reference: &Option<w::AttachmentRef>,
) -> Result<Option<T>> {
    reference
        .as_ref()
        .map(|reference| {
            let (media, bytes) = attachment(packet, reference)?;
            if media != MEDIA_JSON {
                return Err(invalid("expected a JSON attachment"));
            }
            serde_json::from_slice(bytes).map_err(|err| invalid(err.to_string()))
        })
        .transpose()
}

/// Read an optional JSON attachment, `null` when absent.
pub fn body<M>(packet: &Request<M>, reference: &Option<w::AttachmentRef>) -> Result<Value> {
    Ok(decode_body(packet, reference)?.unwrap_or(Value::Null))
}

/// Decode an event-log envelope in the enclosing packet's attachment scope.
pub fn decode_envelope<M>(packet: &Request<M>, value: w::Envelope) -> Result<p::Envelope> {
    Ok(p::Envelope {
        seq: p::EventSeq(value.seq),
        ts_millis: value.timestamp_millis,
        event: decode_event(
            packet,
            parse(&value.session)?,
            required(value.event, "event")?,
        )?,
    })
}

/// Read the complete prepared asset model. Request the `manifest` field in GetBundle.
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
        .split_once("/")
        .unwrap_or(("", value.as_str()));
    w::ModelRef {
        provider: provider.into(),
        model: model.into(),
        reasoning: None,
    }
}

/// Convert a v3 provider/model pair to a domain model reference.
pub fn model_ref(value: &w::ModelRef) -> p::ModelRef {
    if value.provider.is_empty() {
        value.model.clone().into()
    } else {
        format!("{}/{}", value.provider, value.model).into()
    }
}

macro_rules! enum_codec {
    ($encode:ident, $decode:ident, $wire:path, $domain:path, $($name:ident),+ $(,)?) => {
        #[doc = concat!("Encode ", stringify!($domain), ".")]
        pub fn $encode(value: $domain) -> i32 {
            use $domain as Domain;
            use $wire as Wire;
            match value { $(Domain::$name => Wire::$name as i32),+ }
        }
        #[doc = concat!("Decode ", stringify!($wire), ".")]
        pub fn $decode(value: i32) -> Result<$domain> {
            use $domain as Domain;
            use $wire as Wire;
            match Wire::try_from(value).ok() {
                $(Some(Wire::$name) => Ok(Domain::$name),)+
                _ => Err(invalid(concat!("invalid ", stringify!($wire)))),
            }
        }
    };
}

enum_codec!(
    role,
    decode_role,
    w::MessageRole,
    p::Role,
    System,
    User,
    Assistant
);
enum_codec!(
    finish,
    decode_finish,
    w::FinishReason,
    p::FinishReason,
    Stop,
    Length,
    ToolCalls,
    Cancelled,
    Error
);
enum_codec!(
    cause,
    decode_cause,
    w::FinishCause,
    p::FinishCause,
    UserCancel,
    Shutdown,
    LeaderFailed,
    Interrupted,
    ProviderError,
    Archived,
    Other
);
enum_codec!(
    purpose,
    decode_purpose,
    w::UsagePurpose,
    p::UsagePurpose,
    Turn,
    Title,
    Compaction,
    Other
);
enum_codec!(
    session_kind,
    decode_session_kind,
    w::SessionKind,
    p::SessionKind,
    Project,
    Temporary
);
/// Encode domain token counters.
pub fn usage(value: p::TokenUsage) -> w::TokenUsage {
    let p::TokenUsage {
        input,
        output,
        cache_read,
        cache_write,
        reasoning,
        reasoning_unknown,
    } = value;
    w::TokenUsage {
        input,
        output,
        cache_read,
        cache_write,
        reasoning,
        reasoning_unknown,
    }
}

/// Decode v3 token counters.
pub fn decode_usage(value: w::TokenUsage) -> p::TokenUsage {
    let w::TokenUsage {
        input,
        output,
        cache_read,
        cache_write,
        reasoning,
        reasoning_unknown,
    } = value;
    p::TokenUsage {
        input,
        output,
        cache_read,
        cache_write,
        reasoning,
        reasoning_unknown,
    }
}

fn decode_text<M>(
    packet: &Request<M>,
    inline: &str,
    reference: &Option<w::AttachmentRef>,
) -> Result<String> {
    let Some(reference) = reference else {
        return Ok(inline.to_owned());
    };
    let (media, data) = attachment(packet, reference)?;
    if !inline.is_empty() || media != MEDIA_TEXT {
        return Err(invalid("expected a single text body"));
    }
    String::from_utf8(data.to_vec()).map_err(|err| invalid(err.to_string()))
}

/// Encode a projected tool state with optional bodies.
pub fn tool_state<M>(
    packet: &mut Request<M>,
    state: &p::ToolPartState,
    bodies: bool,
) -> Result<w::ToolPartState> {
    encode_tool_state(packet, state, bodies, json)
}

fn encode_tool_state<M>(
    packet: &mut Request<M>,
    state: &p::ToolPartState,
    bodies: bool,
    attach_json: impl Fn(&mut Request<M>, &serde_json::Value) -> Result<w::AttachmentRef>,
) -> Result<w::ToolPartState> {
    use p::ToolPartState::*;
    use w::ToolPartPhase as Phase;
    let (phase, input) = match state {
        Pending { input } => (Phase::Pending, input),
        Running { input } => (Phase::Running, input),
        Completed { input, .. } => (Phase::Completed, input),
        Error { input, .. } => (Phase::Error, input),
    };
    let mut wire = w::ToolPartState {
        phase: phase as i32,
        ..Default::default()
    };
    if bodies {
        wire.input = Some(attach_json(packet, input)?);
        match state {
            Completed {
                output, time_ms, ..
            } => {
                wire.output = Some(attach_json(packet, output)?);
                wire.time_millis = Some(*time_ms);
            }
            Error { message, value, .. } => {
                wire.error_message = Some(message.clone());
                wire.error_value = value
                    .as_ref()
                    .map(|value| attach_json(packet, value))
                    .transpose()?;
            }
            _ => {}
        }
    }
    Ok(wire)
}

fn decode_tool_state<M>(packet: &Request<M>, state: &w::ToolPartState) -> Result<p::ToolPartState> {
    use p::ToolPartState::*;
    use w::ToolPartPhase as Phase;
    let input = body(packet, &state.input)?;
    Ok(match Phase::try_from(state.phase).ok() {
        Some(Phase::Pending) => Pending { input },
        Some(Phase::Running) => Running { input },
        Some(Phase::Completed) => Completed {
            input,
            output: body(packet, &state.output)?,
            time_ms: state.time_millis.unwrap_or_default(),
        },
        Some(Phase::Error) => Error {
            input,
            message: required(state.error_message.clone(), "tool error message")?,
            value: decode_body(packet, &state.error_value)?,
        },
        _ => return Err(invalid("invalid tool state")),
    })
}

fn borrowed_json<M>(
    packet: &mut Request<M>,
    value: &serde_json::Value,
) -> Result<w::AttachmentRef> {
    let data = serde_json::to_vec(value).map_err(|err| error(STATUS_INTERNAL, err.to_string()))?;
    packet.attach(Attachment::borrowed(MEDIA_JSON, data))
}

fn borrowed_text<M>(
    packet: &mut Request<M>,
    value: &str,
) -> Result<(String, Option<w::AttachmentRef>)> {
    if value.len() <= INLINE_TEXT_BYTES {
        return Ok((value.to_owned(), None));
    }
    let attachment = packet.attach(Attachment::borrowed(MEDIA_TEXT, value.as_bytes().to_vec()))?;
    Ok((String::new(), Some(attachment)))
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
            let (inline, attachment) = borrowed_text(packet, content)?;
            wire.system_content = attachment.is_none().then_some(inline);
            wire.system_body = attachment;
            return Ok(wire);
        }
        p::Message::User { parts, .. } => {
            wire.role = w::MessageRole::User as i32;
            parts
        }
        p::Message::Assistant {
            parts,
            agent,
            model: model_ref,
            last_step_start,
            last_round,
            finish: finish_reason,
            tokens,
            ..
        } => {
            wire.role = w::MessageRole::Assistant as i32;
            wire.agent = Some(agent.to_string());
            wire.model = Some(model(model_ref));
            wire.last_step_start = last_step_start.map(|offset| offset as u64);
            wire.last_round = last_round.map(usage);
            wire.finish = finish_reason.map_or(0, finish);
            wire.tokens = tokens.map(usage);
            parts
        }
    };
    for part in parts {
        let (id, content) = match part {
            p::Part::Text { id, text: value } => {
                let (inline, attachment) = borrowed_text(packet, value)?;
                (
                    id,
                    attachment.map_or(Content::Text(inline), Content::TextBody),
                )
            }
            p::Part::Reasoning {
                id,
                text: value,
                provider_data,
            } => {
                let (text, text_body) = borrowed_text(packet, value)?;
                (
                    id,
                    Content::Reasoning(w::ReasoningPart {
                        text,
                        text_body,
                        reason: None,
                        provider_data: provider_data
                            .as_ref()
                            .map(|value| borrowed_json(packet, value))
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
                        .map(|value| borrowed_json(packet, value))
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
                Content::Text(text) => p::Part::Text {
                    id,
                    text: text.clone(),
                },
                Content::TextBody(reference) => p::Part::Text {
                    id,
                    text: decode_text(packet, "", &Some(*reference))?,
                },
                Content::Reasoning(reasoning) => p::Part::Reasoning {
                    id,
                    text: decode_text(packet, &reasoning.text, &reasoning.text_body)?,
                    provider_data: decode_body(packet, &reasoning.provider_data)?,
                },
                Content::Tool(tool) => p::Part::Tool {
                    id,
                    call_id: parse(&tool.call_id)?,
                    name: tool.name.clone().into(),
                    state: decode_tool_state(packet, required(tool.state.as_ref(), "tool state")?)?,
                    provider_data: decode_body(packet, &tool.provider_data)?,
                },
                Content::Media(media) => p::Part::Media {
                    id,
                    media_type: media.media_type.clone(),
                    data: match &media.data {
                        Some(reference) => {
                            let (_, data) = attachment(packet, reference)?;
                            std::str::from_utf8(data)
                                .map_err(|err| invalid(err.to_string()))?
                                .to_owned()
                        }
                        None => required(media.uri.clone(), "media data or URI")?,
                    },
                    filename: media.filename.clone(),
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
            last_step_start: value.last_step_start.map(|value| value as usize),
            last_round: value.last_round.map(decode_usage),
            finish: (value.finish != 0)
                .then(|| decode_finish(value.finish))
                .transpose()?,
            tokens: value.tokens.map(decode_usage),
        },
    })
}

/// Encode a log envelope and append any referenced attachments.
pub fn encode_envelope<M>(packet: &mut Request<M>, value: &p::Envelope) -> Result<w::Envelope> {
    Ok(w::Envelope {
        session: value
            .event
            .session()
            .map(|id| id.to_string())
            .unwrap_or_default(),
        seq: value.seq.0,
        timestamp_millis: value.ts_millis,
        event: Some(encode_event(packet, &value.event)?),
    })
}

/// Encode an event and append any referenced attachments.
pub fn encode_event<M>(packet: &mut Request<M>, value: &p::Event) -> Result<w::Event> {
    use w::event::Payload;
    let payload = match value {
        p::Event::SessionCreated {
            parent,
            agent,
            model,
            workdir,
            project,
            kind,
            ..
        } => Payload::SessionCreated(w::SessionCreated {
            parent: parent.map(|id| id.to_string()),
            agent: agent.0.clone(),
            model: Some(self::model(model)),
            workdir: workdir.as_bytes().to_vec(),
            project: project.map(|id| id.to_string()),
            kind: session_kind(*kind),
        }),
        p::Event::InitialContextRecorded { text, .. } => {
            Payload::InitialContextRecorded(w::InitialContextRecorded {
                text: text.to_owned(),
            })
        }
        p::Event::InitialContextInvalidated { .. } => {
            Payload::InitialContextInvalidated(w::Empty {})
        }
        p::Event::SessionAgentModelOverrideSet { agent, model, .. } => {
            Payload::SessionAgentModelOverrideSet(w::SessionAgentModelOverrideSet {
                agent: agent.0.clone(),
                model: model.as_ref().map(self::model),
            })
        }
        p::Event::SessionPermissionModeSet { mode, .. } => {
            Payload::SessionPermissionModeSet(w::SessionPermissionModeSet {
                mode: mode.to_owned(),
            })
        }
        p::Event::SessionTitled { title, .. } => Payload::SessionTitled(w::SessionTitled {
            title: title.to_owned(),
        }),
        p::Event::SessionMetadataSet { metadata, .. } => {
            Payload::SessionMetadataSet(w::SessionMetadataSet {
                metadata: Some(json(packet, metadata)?),
            })
        }
        p::Event::SessionArchived { archived, .. } => {
            Payload::SessionArchived(w::SessionArchived {
                archived_number: archived.to_string(),
            })
        }
        p::Event::SessionUnarchived { .. } => Payload::SessionUnarchived(w::Empty {}),
        p::Event::SessionEphemeralSet { ephemeral, .. } => {
            Payload::SessionEphemeralSet(w::SessionEphemeralSet {
                ephemeral: *ephemeral,
            })
        }
        p::Event::AgentSwitched { agent, .. } => Payload::AgentSwitched(w::AgentSwitched {
            agent: agent.0.clone(),
        }),
        p::Event::ModelSwitched { model, .. } => Payload::ModelSwitched(w::ModelSwitched {
            model: Some(self::model(model)),
        }),
        p::Event::CommandExecuted {
            command,
            arguments,
            message,
            ..
        } => Payload::CommandExecuted(w::CommandExecuted {
            command: command.to_owned(),
            arguments: arguments.to_owned(),
            message: message.to_string(),
        }),
        p::Event::MessageStarted {
            message,
            role,
            agent,
            model,
            ..
        } => Payload::MessageStarted(w::MessageStarted {
            message: message.to_string(),
            role: self::role(*role),
            agent: agent.as_ref().map(|value| value.0.clone()),
            model: model.as_ref().map(self::model),
        }),
        p::Event::TurnBindingRecorded {
            message,
            generation,
            system_sha256,
            tools_sha256,
            ..
        } => Payload::TurnBindingRecorded(w::TurnBindingRecorded {
            message: message.to_string(),
            generation: generation.get(),
            system_sha256: system_sha256.clone(),
            tools_sha256: tools_sha256.clone(),
        }),
        p::Event::UserPromptContextRecorded {
            message,
            files,
            agents,
            ..
        } => Payload::UserPromptContextRecorded(w::UserPromptContextRecorded {
            message: message.to_string(),
            files: files
                .iter()
                .map(|value| json(packet, value))
                .collect::<Result<_>>()?,
            agents: agents
                .iter()
                .map(|value| json(packet, value))
                .collect::<Result<_>>()?,
        }),
        p::Event::MessageFinished {
            message,
            role,
            finish,
            tokens,
            cause,
            ..
        } => Payload::MessageFinished(w::MessageFinished {
            message: message.to_string(),
            role: self::role(*role),
            finish: self::finish(*finish),
            tokens: tokens.map(usage),
            cause: cause.map(self::cause),
        }),
        p::Event::PartDeleted { message, part, .. } => Payload::PartDeleted(w::PartDeleted {
            message: message.to_string(),
            part: part.to_string(),
        }),
        p::Event::StepStarted {
            message,
            step,
            view,
            ..
        } => Payload::StepStarted(w::StepStarted {
            message: message.to_string(),
            step: *step,
            view: view.as_ref().map(|value| w::ViewRef {
                cut: value.cut.0,
                request_sha256: value.request_sha256.clone(),
            }),
        }),
        p::Event::StepFinished {
            message,
            step,
            finish,
            error,
            ..
        } => Payload::StepFinished(w::StepFinished {
            message: message.to_string(),
            step: *step,
            finish: self::finish(*finish),
            error: error.to_owned(),
        }),
        p::Event::TextStart { message, part, .. } => Payload::TextStart(w::TextStart {
            message: message.to_string(),
            part: part.to_string(),
        }),
        p::Event::TextDelta {
            message,
            part,
            delta,
            ..
        } => Payload::TextDelta(w::TextDelta {
            message: message.to_string(),
            part: part.to_string(),
            delta: delta.to_owned(),
        }),
        p::Event::TextReplace {
            message,
            part,
            text,
            ..
        } => Payload::TextReplace(w::TextReplace {
            message: message.to_string(),
            part: part.to_string(),
            text: text.to_owned(),
        }),
        p::Event::TextEnd { message, part, .. } => Payload::TextEnd(w::TextEnd {
            message: message.to_string(),
            part: part.to_string(),
        }),
        p::Event::ReasoningStart {
            message,
            part,
            reason,
            ..
        } => Payload::ReasoningStart(w::ReasoningStart {
            message: message.to_string(),
            part: part.to_string(),
            reason: reason.to_owned(),
        }),
        p::Event::ReasoningDelta {
            message,
            part,
            delta,
            ..
        } => Payload::ReasoningDelta(w::ReasoningDelta {
            message: message.to_string(),
            part: part.to_string(),
            delta: delta.to_owned(),
        }),
        p::Event::ReasoningEnd {
            message,
            part,
            provider_data,
            ..
        } => Payload::ReasoningEnd(w::ReasoningEnd {
            message: message.to_string(),
            part: part.to_string(),
            provider_data: provider_data
                .as_ref()
                .map(|value| json(packet, value))
                .transpose()?,
        }),
        p::Event::ReasoningReplace {
            message,
            part,
            text,
            ..
        } => Payload::ReasoningReplace(w::ReasoningReplace {
            message: message.to_string(),
            part: part.to_string(),
            text: text.to_owned(),
        }),
        p::Event::ToolInputStart {
            message,
            part,
            call,
            name,
            ..
        } => Payload::ToolInputStart(w::ToolInputStart {
            message: message.to_string(),
            part: part.to_string(),
            call: call.to_string(),
            name: name.0.clone(),
        }),
        p::Event::ToolInputDelta {
            message,
            part,
            call,
            name,
            delta,
            ..
        } => Payload::ToolInputDelta(w::ToolInputDelta {
            message: message.to_string(),
            part: part.to_string(),
            call: call.to_string(),
            name: name.0.clone(),
            delta: delta.to_owned(),
        }),
        p::Event::ToolCallRequested {
            message,
            part,
            call,
            name,
            input,
            provider_data,
            ..
        } => Payload::ToolCallRequested(w::ToolCallRequested {
            message: message.to_string(),
            part: part.to_string(),
            call: call.to_string(),
            name: name.0.clone(),
            input: Some(json(packet, input)?),
            provider_data: provider_data
                .as_ref()
                .map(|value| json(packet, value))
                .transpose()?,
        }),
        p::Event::ToolResult {
            message,
            part,
            call,
            output,
            time_ms,
            authorization,
            ..
        } => Payload::ToolResult(w::EventToolResult {
            message: message.to_string(),
            part: part.to_string(),
            call: call.to_string(),
            output: Some(json(packet, output)?),
            time_ms: *time_ms,
            authorization: authorization
                .as_ref()
                .map(|value| json(packet, value))
                .transpose()?,
        }),
        p::Event::ToolError {
            message,
            part,
            call,
            message_text,
            value,
            authorization,
            ..
        } => Payload::ToolError(w::EventToolError {
            message: message.to_string(),
            part: part.to_string(),
            call: call.to_string(),
            message_text: message_text.to_owned(),
            value: value
                .as_ref()
                .map(|value| json(packet, value))
                .transpose()?,
            authorization: authorization
                .as_ref()
                .map(|value| json(packet, value))
                .transpose()?,
        }),
        p::Event::ToolPartUpdated {
            message,
            part,
            state,
            ..
        } => Payload::ToolPartUpdated(w::ToolPartUpdated {
            message: message.to_string(),
            part: part.to_string(),
            state: Some(tool_state(packet, state, true)?),
        }),
        p::Event::SessionForked {
            source,
            before_message,
            ..
        } => Payload::SessionForked(w::SessionForked {
            source: source.to_string(),
            before_message: before_message.map(|id| id.to_string()),
        }),
        p::Event::UsageRecorded {
            message,
            step,
            model,
            purpose,
            tokens,
            ..
        } => Payload::UsageRecorded(w::UsageRecorded {
            message: message.map(|id| id.to_string()),
            step: *step,
            model: Some(self::model(model)),
            purpose: self::purpose(*purpose),
            tokens: Some(usage(*tokens)),
        }),
        p::Event::Error {
            code,
            message,
            failed_message,
            ..
        } => Payload::Error(w::EventError {
            code: code.to_owned(),
            message: message.to_owned(),
            failed_message: failed_message.map(|id| id.to_string()),
        }),
        p::Event::Extension {
            bundle,
            kind,
            payload,
            ..
        } => Payload::Extension(w::EventExtension {
            bundle: bundle.to_owned(),
            kind: kind.to_owned(),
            payload: Some(json(packet, payload)?),
        }),
        p::Event::ContextCompacted {
            message,
            strategy,
            from_message,
            to_message,
            folded_count,
            input_tokens_est,
            threshold,
            step_cut,
            ..
        } => Payload::ContextCompacted(w::ContextCompacted {
            message: message.to_string(),
            strategy: compaction(*strategy),
            from_message: from_message.to_string(),
            to_message: to_message.to_string(),
            folded_count: *folded_count,
            input_tokens_est: *input_tokens_est,
            threshold: *threshold,
            step_cut: step_cut.map(|cut| w::StepCut {
                through_part: cut.through_part.to_string(),
                kept_head: cut.kept_head.to_string(),
            }),
        }),
        p::Event::TodosUpdated { todos, .. } => Payload::TodosUpdated(w::TodosUpdated {
            todos: todos
                .iter()
                .map(|todo| w::TodoItem {
                    id: todo.id.clone(),
                    content: todo.content.clone(),
                    status: todo_status(todo.status),
                })
                .collect(),
        }),
        p::Event::FilesChanged {
            message,
            call,
            files,
            ..
        } => Payload::FilesChanged(w::FilesChanged {
            message: message.to_string(),
            call: call.map(|id| id.to_string()),
            files: files
                .iter()
                .map(|file| w::FileChange {
                    path: file.path.as_bytes().to_vec(),
                    before: Some(encode_file_state(&file.before)),
                    observed: file.observed,
                })
                .collect(),
        }),
        p::Event::FilesObserved {
            external, files, ..
        } => Payload::FilesObserved(w::FilesObserved {
            external: *external,
            files: files
                .iter()
                .map(|file| w::FileStamp {
                    path: file.path.as_bytes().to_vec(),
                    mtime_ns: file.mtime_ns,
                    size: file.size,
                })
                .collect(),
        }),
        p::Event::SessionReverted { message, files, .. } => {
            Payload::SessionReverted(w::SessionReverted {
                message: message.to_string(),
                files: files.iter().map(encode_restore).collect(),
            })
        }
        p::Event::SessionUnreverted { files, .. } => {
            Payload::SessionUnreverted(w::SessionUnreverted {
                files: files.iter().map(encode_restore).collect(),
            })
        }
        p::Event::PermissionBatchDecided { .. } => {
            return attached_event(packet, "permission_batch_decided", value);
        }
        p::Event::PermissionGrantIssued { .. } => {
            return attached_event(packet, "permission_grant_issued", value);
        }
        p::Event::PermissionGrantBudgetChanged { .. } => {
            return attached_event(packet, "permission_grant_budget_changed", value);
        }
        p::Event::PermissionGrantRevoked { .. } => {
            return attached_event(packet, "permission_grant_revoked", value);
        }
    };
    Ok(w::Event {
        payload: Some(payload),
    })
}

/// Encode an event as its JSON body tagged with the event kind.
pub fn attached_event<M>(
    packet: &mut Request<M>,
    kind: &str,
    value: &p::Event,
) -> Result<w::Event> {
    Ok(w::Event {
        payload: Some(w::event::Payload::AttachedEvent(w::AttachedEvent {
            kind: kind.to_owned(),
            json: Some(json(packet, value)?),
        })),
    })
}

/// Decode a native event in the supplied session scope.
pub fn decode_event<M>(
    packet: &Request<M>,
    session: p::SessionId,
    value: w::Event,
) -> Result<p::Event> {
    use w::event::Payload;
    Ok(match required(value.payload, "event payload")? {
        Payload::SessionCreated(item) => p::Event::SessionCreated {
            session,
            parent: item.parent.as_deref().map(parse).transpose()?,
            agent: item.agent.into(),
            model: model_ref(required(item.model.as_ref(), "model")?),
            workdir: String::from_utf8(item.workdir).map_err(|err| invalid(err.to_string()))?,
            project: item.project.as_deref().map(parse).transpose()?,
            kind: decode_session_kind(item.kind)?,
        },
        Payload::InitialContextRecorded(item) => p::Event::InitialContextRecorded {
            session,
            text: item.text,
        },
        Payload::InitialContextInvalidated(_) => p::Event::InitialContextInvalidated { session },
        Payload::SessionAgentModelOverrideSet(item) => p::Event::SessionAgentModelOverrideSet {
            session,
            agent: item.agent.into(),
            model: item.model.as_ref().map(model_ref),
        },
        Payload::SessionPermissionModeSet(item) => p::Event::SessionPermissionModeSet {
            session,
            mode: item.mode,
        },
        Payload::SessionTitled(item) => p::Event::SessionTitled {
            session,
            title: item.title,
        },
        Payload::SessionMetadataSet(item) => p::Event::SessionMetadataSet {
            session,
            metadata: body(packet, &item.metadata)?,
        },
        Payload::SessionArchived(item) => p::Event::SessionArchived {
            session,
            archived: parse(&item.archived_number)?,
        },
        Payload::SessionUnarchived(_) => p::Event::SessionUnarchived { session },
        Payload::SessionEphemeralSet(item) => p::Event::SessionEphemeralSet {
            session,
            ephemeral: item.ephemeral,
        },
        Payload::AgentSwitched(item) => p::Event::AgentSwitched {
            session,
            agent: item.agent.into(),
        },
        Payload::ModelSwitched(item) => p::Event::ModelSwitched {
            session,
            model: model_ref(required(item.model.as_ref(), "model")?),
        },
        Payload::CommandExecuted(item) => p::Event::CommandExecuted {
            session,
            command: item.command,
            arguments: item.arguments,
            message: parse(&item.message)?,
        },
        Payload::MessageStarted(item) => p::Event::MessageStarted {
            session,
            message: parse(&item.message)?,
            role: decode_role(item.role)?,
            agent: item.agent.map(Into::into),
            model: item.model.as_ref().map(model_ref),
        },
        Payload::TurnBindingRecorded(item) => p::Event::TurnBindingRecorded {
            session,
            message: parse(&item.message)?,
            generation: serde_json::from_value(Value::from(item.generation))
                .map_err(|err| invalid(err.to_string()))?,
            system_sha256: item.system_sha256,
            tools_sha256: item.tools_sha256,
        },
        Payload::UserPromptContextRecorded(item) => p::Event::UserPromptContextRecorded {
            session,
            message: parse(&item.message)?,
            files: item
                .files
                .into_iter()
                .map(|reference| body(packet, &Some(reference)))
                .collect::<Result<_>>()?,
            agents: item
                .agents
                .into_iter()
                .map(|reference| body(packet, &Some(reference)))
                .collect::<Result<_>>()?,
        },
        Payload::MessageFinished(item) => p::Event::MessageFinished {
            session,
            message: parse(&item.message)?,
            role: decode_role(item.role)?,
            finish: decode_finish(item.finish)?,
            tokens: item.tokens.map(decode_usage),
            cause: item.cause.map(decode_cause).transpose()?,
        },
        Payload::PartDeleted(item) => p::Event::PartDeleted {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
        },
        Payload::StepStarted(item) => p::Event::StepStarted {
            session,
            message: parse(&item.message)?,
            step: item.step,
            view: item.view.map(|value| p::event::ViewRef {
                cut: p::EventSeq(value.cut),
                request_sha256: value.request_sha256,
            }),
        },
        Payload::StepFinished(item) => p::Event::StepFinished {
            session,
            message: parse(&item.message)?,
            step: item.step,
            finish: decode_finish(item.finish)?,
            error: item.error,
        },
        Payload::TextStart(item) => p::Event::TextStart {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
        },
        Payload::TextDelta(item) => p::Event::TextDelta {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
            delta: item.delta,
        },
        Payload::TextReplace(item) => p::Event::TextReplace {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
            text: item.text,
        },
        Payload::TextEnd(item) => p::Event::TextEnd {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
        },
        Payload::ReasoningStart(item) => p::Event::ReasoningStart {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
            reason: item.reason,
        },
        Payload::ReasoningDelta(item) => p::Event::ReasoningDelta {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
            delta: item.delta,
        },
        Payload::ReasoningEnd(item) => p::Event::ReasoningEnd {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
            provider_data: decode_body(packet, &item.provider_data)?,
        },
        Payload::ReasoningReplace(item) => p::Event::ReasoningReplace {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
            text: item.text,
        },
        Payload::ToolInputStart(item) => p::Event::ToolInputStart {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
            call: parse(&item.call)?,
            name: item.name.into(),
        },
        Payload::ToolInputDelta(item) => p::Event::ToolInputDelta {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
            call: parse(&item.call)?,
            name: item.name.into(),
            delta: item.delta,
        },
        Payload::ToolCallRequested(item) => p::Event::ToolCallRequested {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
            call: parse(&item.call)?,
            name: item.name.into(),
            input: body(packet, &item.input)?,
            provider_data: decode_body(packet, &item.provider_data)?,
        },
        Payload::ToolResult(item) => p::Event::ToolResult {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
            call: parse(&item.call)?,
            output: body(packet, &item.output)?,
            time_ms: item.time_ms,
            authorization: decode_body(packet, &item.authorization)?,
        },
        Payload::ToolError(item) => p::Event::ToolError {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
            call: parse(&item.call)?,
            message_text: item.message_text,
            value: decode_body(packet, &item.value)?,
            authorization: decode_body(packet, &item.authorization)?,
        },
        Payload::ToolPartUpdated(item) => p::Event::ToolPartUpdated {
            session,
            message: parse(&item.message)?,
            part: parse(&item.part)?,
            state: decode_tool_state(packet, required(item.state.as_ref(), "tool state")?)?,
        },
        Payload::SessionForked(item) => p::Event::SessionForked {
            session,
            source: parse(&item.source)?,
            before_message: item.before_message.as_deref().map(parse).transpose()?,
        },
        Payload::UsageRecorded(item) => p::Event::UsageRecorded {
            session,
            message: item.message.as_deref().map(parse).transpose()?,
            step: item.step,
            model: model_ref(required(item.model.as_ref(), "model")?),
            purpose: decode_purpose(item.purpose)?,
            tokens: decode_usage(required(item.tokens, "tokens")?),
        },
        Payload::Error(item) => p::Event::Error {
            session: Some(session),
            code: item.code,
            message: item.message,
            failed_message: item.failed_message.as_deref().map(parse).transpose()?,
        },
        Payload::Extension(item) => p::Event::Extension {
            session,
            bundle: item.bundle,
            kind: item.kind,
            payload: body(packet, &item.payload)?,
        },
        Payload::ContextCompacted(item) => p::Event::ContextCompacted {
            session,
            message: parse(&item.message)?,
            strategy: decode_compaction(item.strategy)?,
            from_message: parse(&item.from_message)?,
            to_message: parse(&item.to_message)?,
            folded_count: item.folded_count,
            input_tokens_est: item.input_tokens_est,
            threshold: item.threshold,
            step_cut: item
                .step_cut
                .map(|cut| {
                    Ok::<_, CallError>(p::event::StepCut {
                        through_part: parse(&cut.through_part)?,
                        kept_head: parse(&cut.kept_head)?,
                    })
                })
                .transpose()?,
        },
        Payload::TodosUpdated(item) => p::Event::TodosUpdated {
            session,
            todos: item
                .todos
                .into_iter()
                .map(|todo| {
                    Ok(p::TodoItem {
                        id: todo.id,
                        content: todo.content,
                        status: decode_todo_status(todo.status)?,
                    })
                })
                .collect::<Result<_>>()?,
        },
        Payload::FilesChanged(item) => p::Event::FilesChanged {
            session,
            message: parse(&item.message)?,
            call: item.call.as_deref().map(parse).transpose()?,
            files: item
                .files
                .into_iter()
                .map(|file| {
                    Ok(p::revert::FileChange {
                        path: decode_path_text(file.path)?,
                        before: decode_file_state(file.before)?,
                        observed: file.observed,
                    })
                })
                .collect::<Result<_>>()?,
        },
        Payload::FilesObserved(item) => p::Event::FilesObserved {
            session,
            external: item.external,
            files: item
                .files
                .into_iter()
                .map(|file| {
                    Ok(p::event::FileStamp {
                        path: decode_path_text(file.path)?,
                        mtime_ns: file.mtime_ns,
                        size: file.size,
                    })
                })
                .collect::<Result<_>>()?,
        },
        Payload::SessionReverted(item) => p::Event::SessionReverted {
            session,
            message: parse(&item.message)?,
            files: item
                .files
                .into_iter()
                .map(decode_restore)
                .collect::<Result<_>>()?,
        },
        Payload::SessionUnreverted(item) => p::Event::SessionUnreverted {
            session,
            files: item
                .files
                .into_iter()
                .map(decode_restore)
                .collect::<Result<_>>()?,
        },
        Payload::AttachedEvent(item) => {
            let event: p::Event =
                required(decode_body(packet, &item.json)?, "attached event body")?;
            let encoded_kind =
                serde_json::to_value(&event).map_err(|err| invalid(err.to_string()))?;
            if encoded_kind.get("type").and_then(Value::as_str) != Some(item.kind.as_str())
                || event.session() != Some(session)
            {
                return Err(invalid("attached event does not match its envelope"));
            }
            event
        }
    })
}

enum_codec!(
    todo_status,
    decode_todo_status,
    w::TodoStatus,
    p::TodoStatus,
    Pending,
    InProgress,
    Blocked,
    Completed
);
enum_codec!(
    compaction,
    decode_compaction,
    w::CompactionStrategy,
    p::event::CompactionStrategy,
    Native,
    LocalSummarizer,
    SnapCompact,
    Handoff,
    Rewrite
);

fn encode_file_state(value: &p::revert::FileState) -> w::FileState {
    use p::revert::FileState::*;
    use w::FileStateKind as Kind;
    match value {
        Absent => w::FileState {
            kind: Kind::Absent as i32,
            ..Default::default()
        },
        Stored { hash, size } => w::FileState {
            kind: Kind::Stored as i32,
            hash: Some(hash.clone()),
            size: Some(*size),
            reason: None,
        },
        Omitted { size, reason } => w::FileState {
            kind: Kind::Omitted as i32,
            hash: None,
            size: Some(*size),
            reason: Some(reason.clone()),
        },
    }
}

fn decode_file_state(value: Option<w::FileState>) -> Result<p::revert::FileState> {
    use p::revert::FileState::*;
    use w::FileStateKind as Kind;
    let value = required(value, "file state")?;
    Ok(match Kind::try_from(value.kind) {
        Ok(Kind::Absent) => Absent,
        Ok(Kind::Stored) => Stored {
            hash: required(value.hash, "file hash")?,
            size: required(value.size, "file size")?,
        },
        Ok(Kind::Omitted) => Omitted {
            size: value.size.unwrap_or_default(),
            reason: required(value.reason, "file omission reason")?,
        },
        _ => return Err(invalid("invalid file state kind")),
    })
}

fn decode_path_text(value: Vec<u8>) -> Result<String> {
    String::from_utf8(value).map_err(|err| invalid(err.to_string()))
}

fn encode_restore(value: &p::revert::FileRestore) -> w::FileRestore {
    w::FileRestore {
        path: value.path.as_bytes().to_vec(),
        restored: Some(encode_file_state(&value.restored)),
        saved: Some(encode_file_state(&value.saved)),
        observed: value.observed,
        error: value.error.clone(),
    }
}

fn decode_restore(value: w::FileRestore) -> Result<p::revert::FileRestore> {
    Ok(p::revert::FileRestore {
        path: decode_path_text(value.path)?,
        restored: decode_file_state(value.restored)?,
        saved: decode_file_state(value.saved)?,
        observed: value.observed,
        error: value.error,
    })
}
