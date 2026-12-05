use hya_native_v3_wire::domain::bench::phase::Timer as PhaseTimer;
use hya_native_v3_wire::domain::context::REASONING_DEADLINE_NOTICE_PREFIX;
use hya_native_v3_wire::domain::{
    Message, MessageProjection, ModelRef, Part, PartId, PartProjection, Projection, Role,
    ToolPartState,
};
use hya_provider::{COMPACT_CONTEXT_MARKER, CompletionRequest, ReasoningEffort};
use serde_json::Value;

use super::View;
use super::rewrite::{CRITERIA_CHECKPOINT, is_criteria_checkpoint};
use crate::core::CoreError;

mod cache;
mod canonical;
pub use super::rewrite::token_cache::RequestTokenEstimate;
pub use cache::RenderedTranscriptCache;
pub(crate) use cache::part_id;

/// Prompt image data by blob hash (`data:` URLs), loaded from the session's
/// blob table for the messages a request sends.
pub type AttachmentData = std::collections::HashMap<String, String>;

/// Build a model request from a view and resolved harness inputs.
///
/// Evicted tool outputs carry the notice recorded in the projection.
pub fn request(
    view: &View<'_>,
    system: &str,
    tools: Vec<hya_native_v3_wire::domain::ToolSchema>,
    model: &ModelRef,
    agent: &hya_native_v3_wire::domain::AgentName,
    attachments: &AttachmentData,
    reasoning: Option<ReasoningEffort>,
) -> CompletionRequest {
    request_with_messages(
        system,
        tools,
        model,
        projection_to_messages(agent, view.projection, model, attachments),
        reasoning,
    )
}

/// Build a model request using the rendered messages from context preflight.
pub fn request_with_messages(
    system: &str,
    tools: Vec<hya_native_v3_wire::domain::ToolSchema>,
    model: &ModelRef,
    messages: Vec<Message>,
    reasoning: Option<ReasoningEffort>,
) -> CompletionRequest {
    CompletionRequest {
        tools,
        model: model.clone(),
        system: Some(system.to_string()),
        messages,
        temperature: None,
        max_output_tokens: None,
        reasoning,
        headers: Default::default(),
    }
}

/// Lowercase hex SHA-256 of the compact JSON array `[system, tools, messages]`
/// with object keys sorted recursively and array order preserved.
pub fn request_sha256(request: &CompletionRequest) -> Result<String, CoreError> {
    let _t = PhaseTimer::new(hya_native_v3_wire::domain::bench::phase::REQUEST_HASH);
    canonical::hash(request)
        .map_err(|error| CoreError::Invalid(format!("request content: {error}")))
}

/// Render visible messages with the resolved agent, model, and image data.
pub fn projection_to_messages(
    agent: &hya_native_v3_wire::domain::AgentName,
    projection: &Projection,
    model: &ModelRef,
    attachments: &AttachmentData,
) -> Vec<Message> {
    let _t = PhaseTimer::new(hya_native_v3_wire::domain::bench::phase::MSGS_REBUILD);
    let messages = compacted_messages(projection);
    // The turn's message, also when a compaction folded it behind the marker.
    let latest_assistant = projection
        .session
        .messages
        .iter()
        .rfind(|row| row.role == Role::Assistant);
    let visible_assistant = messages.iter().rfind(|row| row.role == Role::Assistant);
    let marker = messages.first().filter(|row| is_marker(row));
    let bare = agent.as_str() == super::AGENT
        && latest_assistant.is_some_and(|row| row.config_generation.is_none());
    let deadline_stage = |row: &MessageProjection| {
        bare && row.role == Role::System && is_bare_transient_text(&collect_text(&row.parts))
    };
    messages
        .iter()
        // A partless round answered by an end continuation never moves past
        // the notice, so the continuation replaces it.
        .filter(|row| {
            !(is_kernel_notice_row(row)
                && messages
                    .iter()
                    .any(|later| later.id > row.id && is_end_continuation_notice(later)))
        })
        .filter(|row| {
            !(is_criteria_checkpoint(row) || deadline_stage(row) || is_kernel_notice_row(row))
                || (marker.is_none_or(|marker| marker.id < row.id)
                    && latest_assistant.is_some_and(|assistant| {
                        // The marker can move in the projection. These IDs are
                        // minted in creation order by the running turn.
                        assistant.id < row.id
                            && sent_parts(assistant)
                                .iter()
                                .all(|part| part.id().as_uuid() < row.id.as_uuid())
                    }))
        })
        .filter(|m| !(m.role == Role::Assistant && sent_parts(m).is_empty()))
        .map(|row| {
            render_message(
                row,
                agent,
                model,
                attachments,
                visible_assistant.is_some_and(|assistant| assistant.id == row.id),
                deadline_stage(row) || is_kernel_notice_row(row),
            )
        })
        .collect()
}

fn render_message(
    row: &MessageProjection,
    agent: &hya_native_v3_wire::domain::AgentName,
    model: &ModelRef,
    attachments: &AttachmentData,
    active: bool,
    notice_as_user: bool,
) -> Message {
    match row.role {
        Role::User => Message::User {
            id: row.id,
            parts: user_parts(row, attachments),
        },
        Role::Assistant => Message::Assistant {
            id: row.id,
            agent: agent.clone(),
            model: row.served_model().unwrap_or(model).clone(),
            parts: map_parts(sent_parts(row)),
            finish: row.finish,
            tokens: row.tokens,
            last_round: row.usage.as_ref().map(|usage| usage.last_round),
            last_step_start: last_step_start(row, active),
        },
        // Keep harness notices in the conversation on providers that
        // hoist system messages into the top-level instructions.
        Role::System if notice_as_user => Message::User {
            id: row.id,
            parts: map_parts(&row.parts),
        },
        Role::System => Message::System {
            id: row.id,
            content: collect_text(&row.parts),
        },
    }
}

fn last_step_start(row: &MessageProjection, active: bool) -> Option<usize> {
    row.last_step_start
        .filter(|_| active)
        .map(|start| start.saturating_sub(row.folded_parts))
}

/// A bare-mode notice sent only until the model answers it: a run-deadline
/// stage or clock, or the completion check.
fn is_bare_transient_text(text: &str) -> bool {
    ["TIME: ", "FINAL ", "clock: "].iter().any(|kind| {
        text.strip_prefix("HEADLESS RUN — ")
            .is_some_and(|rest| rest.starts_with(kind))
    }) || super::is_completion_check(text)
}

/// The dropped-reasoning notice or the notice after a reasoning-only step
/// was cut at a deadline stage, transient in both modes.
fn is_kernel_notice_row(row: &MessageProjection) -> bool {
    row.role == Role::System && is_kernel_notice(&collect_text(&row.parts))
}

fn is_kernel_notice(text: &str) -> bool {
    super::is_empty_turn_notice(text)
        || super::is_reasoning_dropped_notice(text)
        || text.starts_with(REASONING_DEADLINE_NOTICE_PREFIX)
}

/// A notice that continues a run after a round without tool calls.
fn is_end_continuation_notice(row: &MessageProjection) -> bool {
    if row.role != Role::System {
        return false;
    }
    let text = collect_text(&row.parts);
    super::is_empty_turn_notice(&text) || super::is_completion_check(&text)
}

fn user_text(parts: &[Part]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            Part::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Whether the request ends with a notice that the next request leaves out
/// once the model has answered it.
pub(super) fn ends_with_transient_notice(messages: &[Message]) -> bool {
    match messages.last() {
        Some(Message::System { content, .. }) => content.starts_with(CRITERIA_CHECKPOINT),
        Some(Message::User { parts, .. }) => {
            let text = user_text(parts);
            is_bare_transient_text(&text) || is_kernel_notice(&text)
        }
        _ => false,
    }
}

pub(super) fn sent_parts(message: &MessageProjection) -> &[PartProjection] {
    &message.parts[message.folded_parts..]
}

/// Messages beginning at the latest context-compaction marker.
pub(crate) fn compacted_messages(projection: &Projection) -> &[MessageProjection] {
    let start = projection
        .session
        .messages
        .iter()
        .rposition(is_marker)
        .unwrap_or(0);
    &projection.session.messages[start..]
}

/// Whether `message` is a context-compaction marker.
pub(super) fn is_marker(message: &MessageProjection) -> bool {
    message.role == Role::System && collect_text(&message.parts).starts_with(COMPACT_CONTEXT_MARKER)
}

pub(super) fn collect_text(parts: &[PartProjection]) -> String {
    let mut s = String::new();
    for p in parts {
        if let PartProjection::Text { text, .. } = p {
            s.push_str(text);
        }
    }
    s
}

fn user_parts(message: &MessageProjection, attachments: &AttachmentData) -> Vec<Part> {
    let mut parts = map_parts(&message.parts);
    parts.extend(
        message
            .files
            .iter()
            .filter_map(|file| media_part(file, attachments)),
    );
    parts
}

fn media_part(file: &Value, attachments: &AttachmentData) -> Option<Part> {
    if let Some(attachment) = RecordedAttachment::from_entry(file) {
        // A prompt image: its bytes live in the session blob table.
        let Some(data) = attachments.get(&attachment.blob) else {
            tracing::warn!(
                blob = %attachment.blob,
                name = %attachment.name,
                "prompt image blob missing; the image is left out of the request"
            );
            return None;
        };
        return Some(Part::Media {
            id: attachment.part.parse().unwrap_or_else(|_| PartId::new()),
            media_type: attachment.mime,
            data: data.clone(),
            filename: Some(attachment.name),
        });
    }
    let media_type = file.get("mime").and_then(Value::as_str)?;
    let data = file
        .get("uri")
        .and_then(Value::as_str)
        .or_else(|| file.get("url").and_then(Value::as_str))?;
    if is_context_reference(file, media_type) {
        return None;
    }
    Some(Part::Media {
        id: PartId::new(),
        media_type: media_type.to_string(),
        data: data.to_string(),
        filename: file
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| file.get("filename").and_then(Value::as_str))
            .map(str::to_string),
    })
}

fn is_context_reference(file: &Value, media_type: &str) -> bool {
    media_type.starts_with("text/")
        || media_type == "application/x-directory"
        || file.pointer("/source/type").and_then(Value::as_str) == Some("resource")
}

/// Convert stored parts without changing their provider payloads.
pub(crate) fn map_parts(parts: &[PartProjection]) -> Vec<Part> {
    parts.iter().map(map_part).collect()
}

fn map_part(part: &PartProjection) -> Part {
    match part {
        PartProjection::Text { id, text } => Part::Text {
            id: *id,
            text: text.clone(),
        },
        PartProjection::Reasoning {
            id,
            text,
            provider_data,
            ..
        } => Part::Reasoning {
            id: *id,
            text: text.clone(),
            provider_data: provider_data.clone(),
        },
        PartProjection::Tool {
            id,
            call,
            name,
            state,
            eviction_notice,
            provider_data,
        } => Part::Tool {
            id: *id,
            call_id: *call,
            name: name.clone(),
            state: match (state, eviction_notice) {
                (ToolPartState::Completed { input, time_ms, .. }, Some(notice)) => {
                    ToolPartState::Completed {
                        input: input.clone(),
                        output: Value::String(notice.clone()),
                        time_ms: *time_ms,
                    }
                }
                _ => state.clone(),
            },
            provider_data: provider_data.clone(),
        },
    }
}

/// A prompt image as recorded on a user message (no bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecordedAttachment {
    /// Transcript part id.
    pub part: String,
    /// File name.
    pub name: String,
    /// Image type.
    pub mime: String,
    /// Size in bytes.
    pub size: u64,
    /// sha256 of the bytes (the session blob key).
    pub blob: String,
    /// Client-side path, when sent.
    pub path: Option<String>,
}

impl RecordedAttachment {
    /// Parse one `UserPromptContextRecorded.files` entry; `None` for entries
    /// that are not prompt images (for example `@file` context).
    #[must_use]
    pub(crate) fn from_entry(entry: &Value) -> Option<Self> {
        if entry.get("type").and_then(Value::as_str) != Some("image_attachment") {
            return None;
        }
        let text = |key: &str| entry.get(key).and_then(Value::as_str).map(str::to_string);
        Some(Self {
            part: text("part")?,
            name: text("name")?,
            mime: text("mime")?,
            size: entry.get("size").and_then(Value::as_u64).unwrap_or(0),
            blob: text("blob")?,
            path: text("path"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_request_digest_matches_legacy_canonical_json()
    -> Result<(), Box<dyn std::error::Error>> {
        use hya_native_v3_wire::domain::{
            FinishReason, MessageId, TokenUsage, ToolCallId, ToolSchema,
        };
        use serde_json::json;
        use sha2::{Digest, Sha256};

        let mut wide = serde_json::Map::new();
        for index in (0..40).rev() {
            wide.insert(
                format!("key{index:02}"),
                json!([index, {"z": 0.0, "a": -0.0}]),
            );
        }
        let args = json!({
            "é": ["💬", "\"\\", null, true, false, -1, u64::MAX, -0.0, 1e-300, 1e100],
            "\u{0000}": {"z": {}, "m": [3, 2, 1], "a": {"\\": [], "\"": 1.5}},
            "wide": wide,
        });
        let controls: String = (0u8..32).map(char::from).collect();
        let data = format!("{controls} Hello 世界🙂 \" \\ \u{007f} \u{2028}");
        let tool_part = |state, provider_data| Part::Tool {
            id: PartId::new(),
            call_id: ToolCallId::new(),
            name: "étool".into(),
            state,
            provider_data,
        };
        let messages = vec![
            Message::System {
                id: MessageId::new(),
                content: data.clone(),
            },
            Message::User {
                id: MessageId::new(),
                parts: vec![
                    Part::Text {
                        id: PartId::new(),
                        text: data.clone(),
                    },
                    Part::Media {
                        id: PartId::new(),
                        media_type: "image/png".into(),
                        data: "data:image/png;base64,AAAA".into(),
                        filename: Some("图.png".into()),
                    },
                    Part::Media {
                        id: PartId::new(),
                        media_type: "audio/wav".into(),
                        data: "audio".into(),
                        filename: None,
                    },
                ],
            },
            Message::Assistant {
                id: MessageId::new(),
                agent: "agent".into(),
                model: "provider/model".into(),
                parts: vec![
                    Part::Reasoning {
                        id: PartId::new(),
                        text: data.clone(),
                        provider_data: None,
                    },
                    Part::Reasoning {
                        id: PartId::new(),
                        text: String::new(),
                        provider_data: Some(args.clone()),
                    },
                    tool_part(ToolPartState::Pending { input: Value::Null }, None),
                    tool_part(
                        ToolPartState::Running {
                            input: args.clone(),
                        },
                        Some(Value::Null),
                    ),
                    tool_part(
                        ToolPartState::Completed {
                            input: args.clone(),
                            output: args.clone(),
                            time_ms: u64::MAX,
                        },
                        None,
                    ),
                    tool_part(
                        ToolPartState::Error {
                            input: Value::Null,
                            message: data.clone(),
                            value: None,
                        },
                        None,
                    ),
                    tool_part(
                        ToolPartState::Error {
                            input: args.clone(),
                            message: String::new(),
                            value: Some(args.clone()),
                        },
                        None,
                    ),
                ],
                last_step_start: Some(0),
                last_round: Some(TokenUsage {
                    input: 12,
                    reasoning_unknown: true,
                    ..TokenUsage::default()
                }),
                finish: Some(FinishReason::ToolCalls),
                tokens: Some(TokenUsage {
                    cache_read: 100,
                    cache_write: 25,
                    output: 20,
                    reasoning: 5,
                    ..TokenUsage::default()
                }),
            },
            Message::Assistant {
                id: MessageId::new(),
                agent: "agent".into(),
                model: "provider/model".into(),
                parts: Vec::new(),
                last_step_start: None,
                last_round: None,
                finish: None,
                tokens: None,
            },
        ];
        let tools = vec![
            ToolSchema {
                name: "tool".into(),
                description: data.clone(),
                input_schema: args.clone(),
                output_schema: Some(args),
            },
            ToolSchema {
                name: "plain".into(),
                description: String::new(),
                input_schema: json!({}),
                output_schema: None,
            },
        ];

        // Move escapes through every offset of the word-at-a-time scanner.
        for system in std::iter::once(None).chain((0..16).map(|offset| {
            Some(format!(
                "{}{}{}",
                "x".repeat(offset),
                data,
                "y".repeat(2049)
            ))
        })) {
            let request = CompletionRequest {
                model: "not_in_the_digest".into(),
                system,
                tools: tools.clone(),
                messages: messages.clone(),
                temperature: Some(0.2),
                max_output_tokens: Some(42),
                reasoning: Some(ReasoningEffort::High),
                headers: Default::default(),
            };
            let mut legacy =
                serde_json::to_value((&request.system, &request.tools, &request.messages))?;
            legacy.sort_all_objects();
            assert_eq!(
                request_sha256(&request)?,
                format!("{:x}", Sha256::digest(legacy.to_string()))
            );
        }
        Ok(())
    }

    #[test]
    fn request_keeps_in_flight_message_after_compaction_marker() {
        use hya_native_v3_wire::domain::{
            AgentName, CompactionStrategy, Envelope, Event, EventSeq, SessionKind,
        };
        let session = hya_native_v3_wire::domain::SessionId::new();
        let user = hya_native_v3_wire::domain::MessageId::new();
        let assistant = hya_native_v3_wire::domain::MessageId::new();
        let marker = hya_native_v3_wire::domain::MessageId::new();
        let marker_part = hya_native_v3_wire::domain::PartId::new();
        let assistant_part = hya_native_v3_wire::domain::PartId::new();
        let env = |seq, event| Envelope {
            seq: EventSeq(seq),
            ts_millis: 0,
            event,
        };
        let projection = Projection::from_events(&[
            env(
                1,
                Event::SessionCreated {
                    session,
                    parent: None,
                    agent: AgentName::new("build"),
                    model: ModelRef::new("fake"),
                    workdir: "/tmp".to_string(),
                    project: None,
                    kind: SessionKind::Project,
                },
            ),
            env(
                2,
                Event::MessageStarted {
                    session,
                    message: user,
                    role: Role::User,
                    agent: None,
                    model: None,
                },
            ),
            env(
                3,
                Event::MessageStarted {
                    session,
                    message: assistant,
                    role: Role::Assistant,
                    agent: Some(AgentName::new("build")),
                    model: Some(ModelRef::new("fake")),
                },
            ),
            env(
                4,
                Event::MessageStarted {
                    session,
                    message: marker,
                    role: Role::System,
                    agent: None,
                    model: None,
                },
            ),
            env(
                5,
                Event::TextStart {
                    session,
                    message: marker,
                    part: marker_part,
                },
            ),
            env(
                6,
                Event::TextDelta {
                    session,
                    message: marker,
                    part: marker_part,
                    delta: "HYA_COMPACTED_CONTEXT\nsummary".to_string(),
                },
            ),
            env(
                7,
                Event::ContextCompacted {
                    session,
                    message: marker,
                    strategy: CompactionStrategy::LocalSummarizer,
                    from_message: user,
                    to_message: user,
                    folded_count: 1,
                    input_tokens_est: 100,
                    threshold: 75,
                    step_cut: None,
                },
            ),
            env(
                8,
                Event::TextStart {
                    session,
                    message: assistant,
                    part: assistant_part,
                },
            ),
            env(
                9,
                Event::TextDelta {
                    session,
                    message: assistant,
                    part: assistant_part,
                    delta: "retained in-flight work".to_string(),
                },
            ),
        ]);
        let agent = AgentName::new("build");

        let messages = projection_to_messages(
            &agent,
            &projection,
            &ModelRef::new("fake"),
            &AttachmentData::new(),
        );
        assert_eq!(messages.len(), 2);
        assert!(matches!(
            &messages[1],
            Message::Assistant { parts, .. }
                if parts.iter().any(|part| matches!(
                    part,
                    Part::Text { text, .. } if text == "retained in-flight work"
                ))
        ));
    }

    /// After a step cut the request is `[marker, prompt, kept steps]`: folded
    /// parts are left out whole, and every kept reasoning part goes out exactly
    /// as stored, `provider_data` included. The last step's start counts in the
    /// sent parts, and only on the message the request continues.
    #[test]
    fn request_skips_step_folded_parts_and_replays_kept_reasoning() {
        use hya_native_v3_wire::domain::{
            AgentName, CompactionStrategy, Envelope, Event, EventSeq, MessageId, PartId,
            SessionKind, StepCut,
        };
        let session = hya_native_v3_wire::domain::SessionId::new();
        let (user, assistant, marker) = (MessageId::new(), MessageId::new(), MessageId::new());
        let user_part = PartId::new();
        let marker_part = PartId::new();
        let steps: Vec<PartId> = (0..3).map(|_| PartId::new()).collect();
        let started = |message, role| Event::MessageStarted {
            session,
            message,
            role,
            agent: None,
            model: None,
        };
        let text = |message, part, delta: &str| {
            [
                Event::TextStart {
                    session,
                    message,
                    part,
                },
                Event::TextDelta {
                    session,
                    message,
                    part,
                    delta: delta.to_string(),
                },
            ]
        };
        let mut events = vec![Event::SessionCreated {
            session,
            parent: None,
            agent: AgentName::new("build"),
            model: ModelRef::new("fake"),
            workdir: "/tmp".to_string(),
            project: None,
            kind: SessionKind::Project,
        }];
        events.push(started(user, Role::User));
        events.extend(text(user, user_part, "do the task"));
        events.push(started(assistant, Role::Assistant));
        for (step, part) in (0u32..).zip(&steps) {
            events.extend([
                Event::StepStarted {
                    session,
                    message: assistant,
                    step,
                    view: None,
                },
                Event::ReasoningStart {
                    session,
                    message: assistant,
                    part: *part,
                    reason: None,
                },
                Event::ReasoningDelta {
                    session,
                    message: assistant,
                    part: *part,
                    delta: format!("thinking {step}"),
                },
                Event::ReasoningEnd {
                    session,
                    message: assistant,
                    part: *part,
                    provider_data: Some(serde_json::json!({
                        "type": "reasoning",
                        "encrypted_content": format!("opaque {step}"),
                    })),
                },
            ]);
        }
        events.push(started(marker, Role::System));
        events.extend(text(marker, marker_part, "HYA_COMPACTED_CONTEXT\nsummary"));
        events.push(Event::ContextCompacted {
            session,
            message: marker,
            strategy: CompactionStrategy::LocalSummarizer,
            from_message: assistant,
            to_message: assistant,
            folded_count: 1,
            input_tokens_est: 100,
            threshold: 75,
            step_cut: Some(StepCut {
                through_part: steps[0],
                kept_head: user,
            }),
        });
        let project = |events: &[Event]| {
            let envelopes: Vec<_> = events
                .iter()
                .enumerate()
                .map(|(seq, event)| Envelope {
                    seq: EventSeq(seq as u64 + 1),
                    ts_millis: 0,
                    event: event.clone(),
                })
                .collect();
            Projection::from_events(&envelopes)
        };
        let projection = project(&events);
        let agent = AgentName::new("build");
        let messages = |projection: &Projection| {
            projection_to_messages(
                &agent,
                projection,
                &ModelRef::new("fake"),
                &AttachmentData::new(),
            )
        };

        let sent = messages(&projection);
        let ids: Vec<_> = sent.iter().map(Message::id).collect();
        assert_eq!(ids, vec![marker, user, assistant]);
        let Message::Assistant {
            parts,
            last_step_start,
            ..
        } = &sent[2]
        else {
            panic!("expected the in-flight assistant");
        };
        assert_eq!(*last_step_start, Some(1));
        let stored = &projection.session.messages[2].parts;
        assert_eq!(stored.len(), 3, "the projection keeps the folded step");
        assert_eq!(parts, &map_parts(&stored[1..]));
        assert!(parts.iter().all(|part| matches!(
            part,
            Part::Reasoning { provider_data: Some(data), .. } if data["encrypted_content"] != "opaque 0"
        )));

        // A new turn: its message is created before its first request, so the
        // earlier message's last step no longer counts.
        events.push(started(MessageId::new(), Role::User));
        events.push(started(MessageId::new(), Role::Assistant));
        let next = messages(&project(&events));
        assert!(matches!(
            &next[2],
            Message::Assistant { id, last_step_start: None, .. } if *id == assistant
        ));
    }

    /// The dropped-reasoning notice and the deadline-cut notice are each the
    /// request's last user message in bare and full mode alike, and leave
    /// the request once the assistant records a newer part.
    #[test]
    fn kernel_notices_are_one_user_message_in_both_modes() {
        use hya_native_v3_wire::domain::{
            AgentName, ConfigGeneration, Envelope, Event, EventSeq, MessageId, PartId, SessionId,
            SessionKind,
        };
        let session = SessionId::new();
        let (user, assistant) = (MessageId::new(), MessageId::new());
        let started = |message, role| Event::MessageStarted {
            session,
            message,
            role,
            agent: None,
            model: None,
        };
        let text = |message, delta: &str| {
            let part = PartId::new();
            [
                Event::TextStart {
                    session,
                    message,
                    part,
                },
                Event::TextDelta {
                    session,
                    message,
                    part,
                    delta: delta.to_string(),
                },
            ]
        };
        let project = |events: &[Event]| {
            let envelopes: Vec<_> = (1..)
                .zip(events)
                .map(|(seq, event)| Envelope {
                    seq: EventSeq(seq),
                    ts_millis: 0,
                    event: event.clone(),
                })
                .collect();
            Projection::from_events(&envelopes)
        };
        let cut = super::super::deadline_cut_notice(
            &super::super::DeadlineCut {
                stage: hya_tool::deadline::Stage::WrapUp,
                reasoning: "so the parser needs one more case".to_string(),
            },
            Some("HEADLESS RUN — TIME: 1s of 2s used, 1s left.".to_string()),
        );
        let notices = [
            super::super::REASONING_DROPPED_NOTICE.to_string(),
            cut,
            super::super::empty_turn_notice(Some(23)),
        ];
        for ((agent, full), notice_text) in [(super::super::AGENT, false), ("build", true)]
            .into_iter()
            .flat_map(|mode| notices.iter().map(move |text| (mode, text)))
        {
            let mut events = vec![Event::SessionCreated {
                session,
                parent: None,
                agent: AgentName::new(agent),
                model: ModelRef::new("fake"),
                workdir: "/tmp".to_string(),
                project: None,
                kind: SessionKind::Project,
            }];
            events.push(started(user, Role::User));
            events.extend(text(user, "do the task"));
            events.push(started(assistant, Role::Assistant));
            if full {
                events.push(Event::TurnBindingRecorded {
                    session,
                    message: assistant,
                    generation: ConfigGeneration::INITIAL,
                    system_sha256: "a".repeat(64),
                    tools_sha256: "b".repeat(64),
                });
            }
            events.extend(text(assistant, "step one"));
            // Minted after the step's parts, as the kernel does.
            let notice = MessageId::new();
            events.extend(super::super::round::system_message_events(
                session,
                notice,
                notice_text.clone(),
            ));
            let messages = |events: &[Event]| {
                projection_to_messages(
                    &AgentName::new(agent),
                    &project(events),
                    &ModelRef::new("fake"),
                    &AttachmentData::new(),
                )
            };

            let sent = messages(&events);
            assert!(
                matches!(
                    sent.last(),
                    Some(Message::User { id, parts }) if *id == notice && matches!(
                        parts.as_slice(),
                        [Part::Text { text, .. }] if text == notice_text
                    )
                ),
                "{agent}: {sent:?}"
            );
            assert!(ends_with_transient_notice(&sent), "{agent}");

            events.extend(text(assistant, "step two"));
            let later = messages(&events);
            assert!(
                later.iter().all(|message| message.id() != notice),
                "{agent}"
            );
            assert!(!ends_with_transient_notice(&later), "{agent}");
        }
    }

    /// The deadline-cut notice reaches the request after a compaction that
    /// cut through the stopped step only when it was minted after the
    /// marker, as `drive` does; minted before, the marker hides it.
    #[test]
    fn deadline_cut_notice_after_a_compaction_reaches_the_request() {
        use hya_native_v3_wire::domain::{
            AgentName, CompactionStrategy, ConfigGeneration, Envelope, Event, EventSeq, MessageId,
            PartId, SessionId, SessionKind, StepCut,
        };
        let session = SessionId::new();
        let started = |message, role| Event::MessageStarted {
            session,
            message,
            role,
            agent: None,
            model: None,
        };
        let text = |message, delta: &str| {
            let part = PartId::new();
            [
                Event::TextStart {
                    session,
                    message,
                    part,
                },
                Event::TextDelta {
                    session,
                    message,
                    part,
                    delta: delta.to_string(),
                },
            ]
        };
        let notice_text = super::super::deadline_cut_notice(
            &super::super::DeadlineCut {
                stage: hya_tool::deadline::Stage::WrapUp,
                reasoning: "half a plan".to_string(),
            },
            None,
        );
        for (agent, full) in [(super::super::AGENT, false), ("build", true)] {
            for notice_first in [false, true] {
                let (user, assistant, thought) =
                    (MessageId::new(), MessageId::new(), PartId::new());
                let mut events = vec![Event::SessionCreated {
                    session,
                    parent: None,
                    agent: AgentName::new(agent),
                    model: ModelRef::new("fake"),
                    workdir: "/tmp".to_string(),
                    project: None,
                    kind: SessionKind::Project,
                }];
                events.push(started(user, Role::User));
                events.extend(text(user, "do the task"));
                events.push(started(assistant, Role::Assistant));
                if full {
                    events.push(Event::TurnBindingRecorded {
                        session,
                        message: assistant,
                        generation: ConfigGeneration::INITIAL,
                        system_sha256: "a".repeat(64),
                        tools_sha256: "b".repeat(64),
                    });
                }
                events.extend([
                    Event::ReasoningStart {
                        session,
                        message: assistant,
                        part: thought,
                        reason: None,
                    },
                    Event::ReasoningReplace {
                        session,
                        message: assistant,
                        part: thought,
                        text: "half a plan".to_string(),
                    },
                    Event::ReasoningEnd {
                        session,
                        message: assistant,
                        part: thought,
                        provider_data: None,
                    },
                ]);
                let notice_events = |notice| {
                    super::super::round::system_message_events(session, notice, notice_text.clone())
                };
                let early = notice_first.then(MessageId::new);
                if let Some(notice) = early {
                    events.extend(notice_events(notice));
                }
                let marker = MessageId::new();
                events.push(started(marker, Role::System));
                events.extend(text(marker, "HYA_COMPACTED_CONTEXT\nsummary"));
                events.push(Event::ContextCompacted {
                    session,
                    message: marker,
                    strategy: CompactionStrategy::Rewrite,
                    from_message: assistant,
                    to_message: assistant,
                    folded_count: 1,
                    input_tokens_est: 100,
                    threshold: 75,
                    step_cut: Some(StepCut {
                        through_part: thought,
                        kept_head: user,
                    }),
                });
                let notice = early.unwrap_or_else(MessageId::new);
                if !notice_first {
                    events.extend(notice_events(notice));
                }
                let envelopes: Vec<_> = (1..)
                    .zip(events)
                    .map(|(seq, event)| Envelope {
                        seq: EventSeq(seq),
                        ts_millis: 0,
                        event,
                    })
                    .collect();
                let sent = projection_to_messages(
                    &AgentName::new(agent),
                    &Projection::from_events(&envelopes),
                    &ModelRef::new("fake"),
                    &AttachmentData::new(),
                );
                let delivered = matches!(
                    sent.last(),
                    Some(Message::User { id, parts }) if *id == notice && matches!(
                        parts.as_slice(),
                        [Part::Text { text, .. }] if *text == notice_text
                    )
                );
                assert_eq!(
                    delivered, !notice_first,
                    "{agent}, notice first: {notice_first}: {sent:?}"
                );
            }
        }
    }

    /// A native compaction (no step cut) that folds the turn's assistant
    /// behind its marker keeps the cut notice minted after it, until the
    /// assistant records a newer part; a notice minted before it stays out.
    #[test]
    fn deadline_cut_notice_survives_a_native_compaction_of_the_turn() {
        use hya_native_v3_wire::domain::{
            AgentName, CompactionStrategy, ConfigGeneration, Envelope, Event, EventSeq, MessageId,
            PartId, SessionId, SessionKind,
        };
        let session = SessionId::new();
        let started = |message, role| Event::MessageStarted {
            session,
            message,
            role,
            agent: None,
            model: None,
        };
        let text = |message, delta: &str| {
            let part = PartId::new();
            [
                Event::TextStart {
                    session,
                    message,
                    part,
                },
                Event::TextDelta {
                    session,
                    message,
                    part,
                    delta: delta.to_string(),
                },
            ]
        };
        let notice_text = super::super::deadline_cut_notice(
            &super::super::DeadlineCut {
                stage: hya_tool::deadline::Stage::WrapUp,
                reasoning: "half a plan".to_string(),
            },
            None,
        );
        let user_texts = |messages: &[Message]| -> Vec<String> {
            messages
                .iter()
                .filter_map(|message| match message {
                    Message::User { parts, .. } => Some(user_text(parts)),
                    _ => None,
                })
                .collect()
        };
        for (agent, full) in [(super::super::AGENT, false), ("build", true)] {
            let (user, assistant, thought) = (MessageId::new(), MessageId::new(), PartId::new());
            let mut events = vec![Event::SessionCreated {
                session,
                parent: None,
                agent: AgentName::new(agent),
                model: ModelRef::new("fake"),
                workdir: "/tmp".to_string(),
                project: None,
                kind: SessionKind::Project,
            }];
            events.push(started(user, Role::User));
            events.extend(text(user, "do the task"));
            events.push(started(assistant, Role::Assistant));
            if full {
                events.push(Event::TurnBindingRecorded {
                    session,
                    message: assistant,
                    generation: ConfigGeneration::INITIAL,
                    system_sha256: "a".repeat(64),
                    tools_sha256: "b".repeat(64),
                });
            }
            events.extend([
                Event::ReasoningStart {
                    session,
                    message: assistant,
                    part: thought,
                    reason: None,
                },
                Event::ReasoningReplace {
                    session,
                    message: assistant,
                    part: thought,
                    text: "half a plan".to_string(),
                },
                Event::ReasoningEnd {
                    session,
                    message: assistant,
                    part: thought,
                    provider_data: None,
                },
            ]);
            let early = "[hya] Reasoning interrupted at budget checkpoint: an older one";
            events.extend(super::super::round::system_message_events(
                session,
                MessageId::new(),
                early.to_string(),
            ));
            let marker = MessageId::new();
            events.push(started(marker, Role::System));
            events.extend(text(marker, "HYA_COMPACTED_CONTEXT\nsummary"));
            events.push(Event::ContextCompacted {
                session,
                message: marker,
                strategy: CompactionStrategy::Native,
                from_message: user,
                to_message: assistant,
                folded_count: 2,
                input_tokens_est: 100,
                threshold: 75,
                step_cut: None,
            });
            events.extend(super::super::round::system_message_events(
                session,
                MessageId::new(),
                notice_text.clone(),
            ));
            let messages = |events: &[Event]| {
                let envelopes: Vec<_> = (1..)
                    .zip(events.iter().cloned())
                    .map(|(seq, event)| Envelope {
                        seq: EventSeq(seq),
                        ts_millis: 0,
                        event,
                    })
                    .collect();
                projection_to_messages(
                    &AgentName::new(agent),
                    &Projection::from_events(&envelopes),
                    &ModelRef::new("fake"),
                    &AttachmentData::new(),
                )
            };
            let sent = messages(&events);
            assert_eq!(
                user_texts(&sent),
                vec![notice_text.clone()],
                "{agent}: {sent:?}"
            );
            assert!(matches!(sent.last(), Some(Message::User { .. })), "{agent}");
            events.extend(text(assistant, "acting on it"));
            let later = messages(&events);
            assert!(user_texts(&later).is_empty(), "{agent}: {later:?}");
        }
    }

    #[test]
    fn deadline_cut_notice_quotes_the_end_of_long_reasoning() {
        let cut = |reasoning: String| {
            super::super::deadline_cut_notice(
                &super::super::DeadlineCut {
                    stage: hya_tool::deadline::Stage::Final,
                    reasoning,
                },
                None,
            )
        };
        let long = cut(format!("{}middle{}", "é".repeat(2_400), "終".repeat(4_000)));
        assert!(long.ends_with(&format!(
            "{}\n… [6 chars omitted] …\n{}",
            "é".repeat(2_400),
            "終".repeat(4_000)
        )));
        let short = cut("  check the header  ".to_string());
        assert!(short.ends_with("Where your thinking stopped:\ncheck the header"));
        assert!(!cut(" \n".to_string()).contains("Where your thinking stopped"));
    }

    /// A partless round that ends with an end continuation sends the
    /// continuation instead of the dropped-reasoning notice again.
    #[test]
    fn end_continuation_replaces_an_unanswered_reasoning_notice() {
        use hya_native_v3_wire::domain::{
            AgentName, Envelope, Event, EventSeq, MessageId, PartId, SessionId, SessionKind,
        };
        let session = SessionId::new();
        let (user, assistant) = (MessageId::new(), MessageId::new());
        let part = PartId::new();
        let mut events = vec![
            Event::SessionCreated {
                session,
                parent: None,
                agent: AgentName::new(super::super::AGENT),
                model: ModelRef::new("fake"),
                workdir: "/tmp".to_string(),
                project: None,
                kind: SessionKind::Project,
            },
            Event::MessageStarted {
                session,
                message: user,
                role: Role::User,
                agent: None,
                model: None,
            },
            Event::TextStart {
                session,
                message: user,
                part,
            },
            Event::TextDelta {
                session,
                message: user,
                part,
                delta: "do the task".to_string(),
            },
            Event::MessageStarted {
                session,
                message: assistant,
                role: Role::Assistant,
                agent: None,
                model: None,
            },
        ];
        let notice = MessageId::new();
        events.extend(super::super::round::system_message_events(
            session,
            notice,
            super::super::REASONING_DROPPED_NOTICE.to_string(),
        ));
        for continuation in [super::super::EMPTY_TURN, super::super::COMPLETION_CHECK] {
            let mut events = events.clone();
            let next = MessageId::new();
            events.extend(super::super::round::system_message_events(
                session,
                next,
                continuation.to_string(),
            ));
            let envelopes: Vec<_> = (1..)
                .zip(events)
                .map(|(seq, event)| Envelope {
                    seq: EventSeq(seq),
                    ts_millis: 0,
                    event,
                })
                .collect();
            let sent = projection_to_messages(
                &AgentName::new(super::super::AGENT),
                &Projection::from_events(&envelopes),
                &ModelRef::new("fake"),
                &AttachmentData::new(),
            );
            let ids: Vec<_> = sent.iter().map(Message::id).collect();
            assert_eq!(ids, vec![user, next]);
        }
    }

    #[test]
    fn projection_to_messages_preserves_served_model_and_tool_provider_data() {
        use hya_native_v3_wire::domain::{
            AgentName, Envelope, Event, EventSeq, Role, SessionKind, TokenUsage, ToolCallId,
            ToolName, UsagePurpose,
        };
        let session = hya_native_v3_wire::domain::SessionId::new();
        let user = hya_native_v3_wire::domain::MessageId::new();
        let assistant1 = hya_native_v3_wire::domain::MessageId::new();
        let assistant2 = hya_native_v3_wire::domain::MessageId::new();
        let part1 = hya_native_v3_wire::domain::PartId::new();
        let call1 = ToolCallId::new();
        let part2 = hya_native_v3_wire::domain::PartId::new();
        let provider_meta = serde_json::json!({"call_id": "toolu_01ABC"});
        let env = |seq, event| Envelope {
            seq: EventSeq(seq),
            ts_millis: 0,
            event,
        };
        let projection = Projection::from_events(&[
            env(
                1,
                Event::SessionCreated {
                    session,
                    parent: None,
                    agent: AgentName::new("build"),
                    model: ModelRef::new("model-a"),
                    workdir: "/tmp".into(),
                    project: None,
                    kind: SessionKind::Project,
                },
            ),
            env(
                2,
                Event::MessageStarted {
                    session,
                    message: user,
                    role: Role::User,
                    agent: None,
                    model: None,
                },
            ),
            env(
                3,
                Event::TextDelta {
                    session,
                    message: user,
                    part: hya_native_v3_wire::domain::PartId::new(),
                    delta: "hi".into(),
                },
            ),
            env(
                4,
                Event::MessageStarted {
                    session,
                    message: assistant1,
                    role: Role::Assistant,
                    agent: Some(AgentName::new("build")),
                    model: Some(ModelRef::new("model-a")),
                },
            ),
            env(
                5,
                Event::ToolCallRequested {
                    session,
                    message: assistant1,
                    part: part1,
                    call: call1,
                    name: ToolName::new("read"),
                    input: serde_json::json!({"path": "a"}),
                    provider_data: Some(provider_meta.clone()),
                },
            ),
            env(
                6,
                Event::ToolResult {
                    session,
                    message: assistant1,
                    part: part1,
                    call: call1,
                    output: serde_json::json!({"output": "ok"}),
                    time_ms: 1,
                    authorization: None,
                },
            ),
            env(
                7,
                Event::UsageRecorded {
                    session,
                    message: Some(assistant1),
                    step: Some(0),
                    model: ModelRef::new("fallback/model-a-served"),
                    purpose: UsagePurpose::Turn,
                    tokens: TokenUsage {
                        input: 10,
                        output: 5,
                        ..Default::default()
                    },
                },
            ),
            env(
                8,
                Event::MessageStarted {
                    session,
                    message: assistant2,
                    role: Role::Assistant,
                    agent: None,
                    model: None,
                },
            ),
            env(
                9,
                Event::TextStart {
                    session,
                    message: assistant2,
                    part: part2,
                },
            ),
            env(
                10,
                Event::TextReplace {
                    session,
                    message: assistant2,
                    part: part2,
                    text: "legacy".into(),
                },
            ),
        ]);

        let sent = projection_to_messages(
            &AgentName::new("build"),
            &projection,
            &ModelRef::new("model-b"),
            &AttachmentData::new(),
        );
        let Message::Assistant { model, parts, .. } = &sent[1] else {
            panic!("expected assistant1");
        };
        assert_eq!(model, &ModelRef::new("fallback/model-a-served"));
        assert!(matches!(
            &parts[0],
            Part::Tool { provider_data, .. } if provider_data.as_ref() == Some(&provider_meta)
        ));

        let Message::Assistant {
            model: fallback_model,
            ..
        } = &sent[2]
        else {
            panic!("expected assistant2");
        };
        assert_eq!(fallback_model, &ModelRef::new("model-b"));
    }
}
