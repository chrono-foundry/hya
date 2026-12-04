//! Shared helpers for encoding stored tool parts into provider wire formats.

pub use crate::media::image_url;
/// Which stored tool-result images a request may carry.
pub use hya_native_v3_wire::domain::context::ToolImageReplay as ToolImages;
use hya_native_v3_wire::domain::context::{tool_attachment_limit_notice, tool_result_text};
use hya_native_v3_wire::domain::{
    Event, MessageId, PartId, SessionId, ToolCallId, ToolName, ToolPartState,
};
use serde_json::Value;

#[cfg(feature = "http-client")]
use crate::Decoder;
use crate::ProviderError;

/// Host-only decoder interface for writing directly into the current batch.
pub(crate) trait ChunkDecoder: Send {
    fn push_chunk(&mut self, data: &str, out: &mut BatchCoalescer<'_>)
    -> Result<(), ProviderError>;
    fn finish_chunk(&mut self, out: &mut BatchCoalescer<'_>) -> Result<(), ProviderError>;
}

#[cfg(feature = "http-client")]
impl ChunkDecoder for Box<dyn Decoder> {
    fn push_chunk(
        &mut self,
        data: &str,
        out: &mut BatchCoalescer<'_>,
    ) -> Result<(), ProviderError> {
        out.extend(self.push(data)?);
        Ok(())
    }

    fn finish_chunk(&mut self, out: &mut BatchCoalescer<'_>) -> Result<(), ProviderError> {
        *out.events = self.finish()?;
        Ok(())
    }
}

pub(crate) enum DeltaKind<'a> {
    Text,
    Reasoning,
    Tool { call: ToolCallId, name: &'a str },
}

pub(crate) struct BatchCoalescer<'a> {
    pub(crate) events: &'a mut Vec<Event>,
    pub(crate) merge: bool,
}

impl BatchCoalescer<'_> {
    pub(crate) fn delta(
        &mut self,
        kind: DeltaKind<'_>,
        session: SessionId,
        message: MessageId,
        part: PartId,
        suffix: &str,
    ) {
        if self.merge
            && let Some(delta) = Self::open_delta(self.events.last_mut(), &kind, part)
        {
            // A second fragment confirms this is a coalesced run. Grow past
            // the early doublings for short tokens without padding singletons.
            if delta.capacity() < 64 && suffix.len() > delta.capacity() - delta.len() {
                delta.reserve((64 - delta.len()).max(suffix.len()));
            }
            delta.push_str(suffix);
            return;
        }
        let delta = suffix.to_owned();
        self.events.push(match kind {
            DeltaKind::Text => Event::TextDelta {
                session,
                message,
                part,
                delta,
            },
            DeltaKind::Reasoning => Event::ReasoningDelta {
                session,
                message,
                part,
                delta,
            },
            DeltaKind::Tool { call, name } => Event::ToolInputDelta {
                session,
                message,
                part,
                call,
                name: ToolName::new(name),
                delta,
            },
        });
    }

    fn open_delta<'a>(
        last: Option<&'a mut Event>,
        kind: &DeltaKind<'_>,
        part: PartId,
    ) -> Option<&'a mut String> {
        let (id, delta) = match (kind, last?) {
            (DeltaKind::Text, Event::TextDelta { part, delta, .. })
            | (DeltaKind::Reasoning, Event::ReasoningDelta { part, delta, .. })
            | (DeltaKind::Tool { .. }, Event::ToolInputDelta { part, delta, .. }) => (part, delta),
            _ => return None,
        };
        (*id == part).then_some(delta)
    }

    #[cfg(feature = "http-client")]
    pub(crate) fn extend(&mut self, events: Vec<Event>) {
        let merge = |previous: &mut Event, next: &Event| {
            let (kind, part, suffix) = match next {
                Event::TextDelta { part, delta, .. } => (DeltaKind::Text, part, delta),
                Event::ReasoningDelta { part, delta, .. } => (DeltaKind::Reasoning, part, delta),
                Event::ToolInputDelta {
                    part,
                    delta,
                    call,
                    name,
                    ..
                } => (
                    DeltaKind::Tool {
                        call: *call,
                        name: name.as_str(),
                    },
                    part,
                    delta,
                ),
                _ => return false,
            };
            if let Some(delta) = Self::open_delta(Some(previous), &kind, *part) {
                delta.push_str(suffix);
                true
            } else {
                false
            }
        };
        // Preserve the ABI decoder's allocation when it supplies the first events.
        if self.events.is_empty() {
            let mut events = events;
            events.dedup_by(|next, previous| merge(previous, next));
            *self.events = events;
        } else {
            for next in events {
                if !self
                    .events
                    .last_mut()
                    .is_some_and(|previous| merge(previous, &next))
                {
                    self.events.push(next);
                }
            }
        }
    }
}

/// The recorded input of a tool part in any state.
pub fn tool_input(state: &ToolPartState) -> &Value {
    match state {
        ToolPartState::Pending { input }
        | ToolPartState::Running { input }
        | ToolPartState::Completed { input, .. }
        | ToolPartState::Error { input, .. } => input,
    }
}

/// A tool's result as the model of one request receives it.
pub struct ToolResult<'a> {
    /// Result text, with notices for attachments that are not sent.
    pub text: String,
    /// Whether the tool failed.
    pub is_error: bool,
    /// Images to send with the result as `(media type, data)`, already
    /// accepted by [`image_url`].
    pub images: Vec<(&'a str, &'a str)>,
}

/// Render the stored tool result of tool part `part` for one request.
///
/// The stored result is model-independent: an image attachment either goes
/// with the result or the text says it is not shown, so a session replayed
/// with another model is told the truth. A pending or running state should not
/// reach the encoder, but is handled so request pairing (every call needs a
/// result) never breaks.
pub fn tool_result<'a>(
    part: &PartId,
    state: &'a ToolPartState,
    images: &ToolImages<'_>,
) -> ToolResult<'a> {
    let (text, is_error) = match state {
        ToolPartState::Completed { output, .. } => {
            let mut text = tool_result_text(output).into_owned();
            let mut sent = Vec::new();
            for (mime, data, notice) in images.attachments(part, output, |mime, data| {
                crate::media::image_url(mime, data).is_ok()
            }) {
                if let Some(notice) = notice {
                    text.push_str(&notice);
                } else {
                    sent.push((mime, data));
                }
            }
            if let Some(notice) = tool_attachment_limit_notice(output) {
                text.push_str(notice);
            }
            return ToolResult {
                text,
                is_error: false,
                images: sent,
            };
        }
        ToolPartState::Error { message, value, .. } => {
            (error_value_to_text(message, value.as_ref()), true)
        }
        ToolPartState::Running { .. } | ToolPartState::Pending { .. } => {
            ("(no result)".to_string(), true)
        }
    };
    ToolResult {
        text,
        is_error,
        images: Vec::new(),
    }
}

fn error_value_to_text(message: &str, value: Option<&Value>) -> String {
    match value {
        Some(Value::Array(_) | Value::Object(_)) => value
            .and_then(|v| serde_json::to_string(v).ok())
            .unwrap_or_else(|| message.to_string()),
        Some(Value::String(s)) => s.clone(),
        Some(value) => value.to_string(),
        None => message.to_string(),
    }
}

/// Key of the input a decoder records for a tool call whose argument text is
/// not valid JSON: `{"invalid_json_arguments": {"text": <raw>, "error": <parser error>}}`.
const INVALID_ARGUMENTS: &str = "invalid_json_arguments";

/// The parser error of a tool call whose recorded input is the marker for
/// argument text that was not valid JSON; `None` for any other input. A model
/// that sends the marker shape itself as its arguments is rejected the same way.
#[must_use]
pub fn invalid_tool_arguments(input: &Value) -> Option<&str> {
    input.get(INVALID_ARGUMENTS)?.get("error")?.as_str()
}

/// One streamed tool call being assembled by a decoder.
pub struct ToolAsm {
    /// Part id of the call.
    pub part: PartId,
    /// Canonical call id.
    pub call: ToolCallId,
    /// Tool name.
    pub name: String,
    /// Argument text received so far.
    pub args: String,
    /// Whether `ToolInputStart` was emitted.
    pub started: bool,
    /// Whether `ToolCallRequested` was emitted.
    pub requested: bool,
    /// Upstream state replayed with the call.
    pub provider_data: Option<Value>,
}

impl ToolAsm {
    /// A call with fresh ids and no arguments.
    #[must_use]
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            part: PartId::new(),
            call: ToolCallId::new(),
            name: String::new(),
            args: String::new(),
            started: false,
            requested: false,
            provider_data: None,
        }
    }

    /// Set one field of the call's upstream state.
    pub fn set_provider_field(&mut self, key: &str, value: Value) {
        let map = self
            .provider_data
            .get_or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(obj) = map.as_object_mut() {
            obj.insert(key.to_string(), value);
        }
    }
    /// The call's input. Argument text that is not valid JSON becomes the
    /// [`invalid_tool_arguments`] marker, so the call is recorded and fails at
    /// dispatch instead of failing the round; empty text stays a decode error.
    ///
    /// # Errors
    /// [`crate::ProviderError::Decode`] when no argument text arrived.
    pub fn input(&self) -> Result<Value, crate::ProviderError> {
        match serde_json::from_str(&self.args) {
            Ok(input) => Ok(input),
            Err(error) if self.args.is_empty() => Err(crate::ProviderError::Decode(format!(
                "tool {} arguments: {error}",
                self.name
            ))),
            Err(error) => Ok(serde_json::json!({
                INVALID_ARGUMENTS: {"text": self.args, "error": error.to_string()}
            })),
        }
    }

    pub(crate) fn delta_into(
        &mut self,
        session: SessionId,
        message: MessageId,
        delta: &str,
        out: &mut BatchCoalescer<'_>,
    ) {
        self.args.push_str(delta);
        out.delta(
            DeltaKind::Tool {
                call: self.call,
                name: &self.name,
            },
            session,
            message,
            self.part,
            delta,
        );
    }

    /// Append argument text and return its `ToolInputDelta` event.
    pub fn delta(
        &mut self,
        session: hya_native_v3_wire::domain::SessionId,
        message: hya_native_v3_wire::domain::MessageId,
        delta: &str,
    ) -> hya_native_v3_wire::domain::Event {
        self.args.push_str(delta);
        hya_native_v3_wire::domain::Event::ToolInputDelta {
            session,
            message,
            part: self.part,
            call: self.call,
            name: hya_native_v3_wire::domain::ToolName::new(&self.name),
            delta: delta.to_string(),
        }
    }
}

/// The call id to send upstream: the upstream id recorded in
/// `provider_data` when replaying to the same model, else the canonical id.
#[must_use]
pub fn wire_tool_call_id<'a>(
    call_id: &ToolCallId,
    provider_data: Option<&'a Value>,
    same_model: bool,
) -> std::borrow::Cow<'a, str> {
    if same_model
        && let Some(upstream) = provider_data
            .and_then(|data| data.get("call_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
    {
        return std::borrow::Cow::Borrowed(upstream);
    }
    std::borrow::Cow::Owned(call_id.to_string())
}

/// Walk user text and media in order; each protocol supplies its wire blocks.
/// Returns the joined text, the blocks, and whether media was present.
///
/// # Errors
/// The first error of `media_block`.
pub fn user_content(
    parts: &[hya_native_v3_wire::domain::Part],
    text_block: impl Fn(&str) -> Value,
    media_block: impl Fn(&str, &str) -> Result<Value, crate::ProviderError>,
) -> Result<(String, Vec<Value>, bool), crate::ProviderError> {
    let mut text = String::new();
    let mut blocks = Vec::new();
    let mut has_media = false;
    for part in parts {
        match part {
            hya_native_v3_wire::domain::Part::Text { text: value, .. } => {
                text.push_str(value);
                if !value.is_empty() {
                    blocks.push(text_block(value));
                }
            }
            hya_native_v3_wire::domain::Part::Media {
                media_type, data, ..
            } => {
                has_media = true;
                blocks.push(media_block(media_type, data)?);
            }
            _ => {}
        }
    }
    Ok((text, blocks, has_media))
}

/// Split after a run of tools when the next replayed text/reasoning part begins.
/// Protocol-specific reasoning admission determines whether it is a boundary.
#[must_use]
pub fn assistant_clusters(
    parts: &[hya_native_v3_wire::domain::Part],
    reasoning_boundary: impl Fn(&hya_native_v3_wire::domain::Part) -> bool,
) -> Vec<&[hya_native_v3_wire::domain::Part]> {
    let mut clusters = Vec::new();
    let mut start = 0;
    let mut tools = false;
    for (index, part) in parts.iter().enumerate() {
        let boundary = matches!(part, hya_native_v3_wire::domain::Part::Text { .. })
            || (matches!(part, hya_native_v3_wire::domain::Part::Reasoning { .. })
                && reasoning_boundary(part));
        if tools && boundary {
            clusters.push(&parts[start..index]);
            start = index;
            tools = false;
        }
        if matches!(part, hya_native_v3_wire::domain::Part::Tool { .. }) {
            tools = true;
        }
    }
    clusters.push(&parts[start..]);
    clusters
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plain(state: &ToolPartState) -> (String, bool) {
        let result = tool_result(&PartId::new(), state, &ToolImages::new(&[], false));
        (result.text, result.is_error)
    }

    fn image_result(url: &str, metadata: Value) -> ToolPartState {
        ToolPartState::Completed {
            input: json!({"path": "board.png"}),
            output: json!({
                "title": "board.png",
                "output": "Image file (image/png, 5 bytes).",
                "metadata": metadata,
                "attachments": [{"type": "file", "mime": "image/png", "url": url}],
            }),
            time_ms: 1,
        }
    }

    /// Render `state` as the newest round's only result.
    fn newest(state: &ToolPartState, send: bool) -> ToolResult<'_> {
        let id = PartId::new();
        let messages = [hya_native_v3_wire::domain::Message::Assistant {
            id: hya_native_v3_wire::domain::MessageId::new(),
            agent: "agent".into(),
            model: "model".into(),
            parts: vec![hya_native_v3_wire::domain::Part::Tool {
                id,
                call_id: ToolCallId::new(),
                name: "read".into(),
                state: state.clone(),
                provider_data: None,
            }],
            finish: None,
            tokens: None,
            last_round: None,
            last_step_start: Some(0),
        }];
        tool_result(&id, state, &ToolImages::new(&messages, send))
    }

    fn asm(args: &str) -> ToolAsm {
        let mut tool = ToolAsm::new();
        tool.name = "read".into();
        tool.args = args.into();
        tool
    }

    #[test]
    fn argument_text_that_is_not_json_becomes_the_marker() {
        for (args, error) in [
            (
                "{\"path\":\"a",
                "EOF while parsing a string at line 1 column 10",
            ),
            (
                "{\"path\":\"a\"}}",
                "trailing characters at line 1 column 13",
            ),
        ] {
            let input = asm(args).input().unwrap();
            assert_eq!(invalid_tool_arguments(&input), Some(error), "{input}");
            assert_eq!(input[INVALID_ARGUMENTS]["text"], args);
        }
    }

    #[test]
    fn valid_and_empty_argument_text_keep_their_decoding() {
        for (args, input) in [
            ("{\"path\":\"a\"}", json!({"path": "a"})),
            ("[1]", json!([1])),
            ("null", Value::Null),
        ] {
            let decoded = asm(args).input().unwrap();
            assert_eq!(decoded, input);
            assert_eq!(invalid_tool_arguments(&decoded), None);
        }
        assert!(asm("").input().is_err());
    }

    #[test]
    fn completed_object_prefers_string_output() {
        let output = json!({
            "title": "src/main.rs",
            "output": "plain replay text",
            "metadata": {"diff": "presentation-only"},
        });
        let state = ToolPartState::Completed {
            input: json!({"path": "src/main.rs"}),
            output,
            time_ms: 1,
        };
        assert_eq!(plain(&state), ("plain replay text".to_string(), false));
    }

    #[test]
    fn completed_object_without_output_falls_back_to_json() {
        let output = json!({"title": "src/main.rs", "metadata": {"ok": true}});
        let expected = serde_json::to_string(&output).unwrap();
        let state = ToolPartState::Completed {
            input: Value::Null,
            output,
            time_ms: 1,
        };
        assert_eq!(plain(&state), (expected, false));
    }

    #[test]
    fn errors_keep_structured_json_behavior() {
        let value = json!({"output": "do not prefer errors", "type": "input"});
        let expected = serde_json::to_string(&value).unwrap();
        let state = ToolPartState::Error {
            input: Value::Null,
            message: "input: bad value".to_string(),
            value: Some(value),
        };
        assert_eq!(plain(&state), (expected, true));
    }

    #[test]
    fn an_image_goes_with_the_result_only_to_a_model_that_takes_images() {
        let state = image_result("data:image/png;base64,aGVsbG8=", json!({}));

        let shown = newest(&state, true);
        assert_eq!(shown.text, "Image file (image/png, 5 bytes).");
        assert_eq!(
            shown.images,
            vec![("image/png", "data:image/png;base64,aGVsbG8=")]
        );

        let hidden = newest(&state, false);
        assert!(hidden.images.is_empty());
        assert!(
            hidden.text.starts_with("Image file (image/png, 5 bytes).")
                && hidden.text.contains("(image/png) is not shown to you"),
            "{}",
            hidden.text
        );
    }

    #[test]
    fn an_image_the_media_check_rejects_is_described_as_not_shown() {
        let state = image_result("data:image/jpeg;base64,aGVsbG8=", json!({}));
        let result = newest(&state, true);
        assert!(result.images.is_empty());
        assert!(
            result.text.contains("is not shown to you"),
            "{}",
            result.text
        );
    }

    #[test]
    fn a_dropped_attachment_is_described_as_not_shown() {
        let state = ToolPartState::Completed {
            input: json!({"path": "big.png"}),
            output: json!({
                "title": "big.png",
                "output": "Image file (image/png, 900000 bytes).",
                "metadata": {"truncated": true, "attachmentsTruncated": true},
            }),
            time_ms: 1,
        };
        let result = tool_result(&PartId::new(), &state, &ToolImages::new(&[], true));
        assert!(result.images.is_empty());
        assert!(
            result
                .text
                .contains("dropped by the size limit and is not shown to you"),
            "{}",
            result.text
        );
    }
}
