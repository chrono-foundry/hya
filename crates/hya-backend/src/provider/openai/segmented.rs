use bytes::Bytes;
use hya_native_v3_wire::domain::{Message, ModelRef};

use super::*;
use crate::provider::http::json_error;

#[derive(Default)]
pub(crate) struct ChatWireCache {
    key: Option<(ModelRef, ModelCompat, bool)>,
    messages: Vec<Segment>,
    tools: Option<Vec<u8>>,
    reasoning_field: Option<&'static str>,
    image_round: Option<usize>,
    assembled: Bytes,
    assembled_head_len: usize,
    assembled_messages: usize,
}

struct Segment {
    has_reasoning: bool,
    bytes: Vec<u8>,
}

impl ChatWireCache {
    pub(crate) fn invalidate_from(&mut self, unchanged: usize) {
        self.messages.truncate(unchanged);
        self.assembled_messages = self.assembled_messages.min(unchanged);
    }

    pub(crate) fn invalidate_tools(&mut self) {
        self.tools = None;
    }

    pub(crate) fn encode(
        &mut self,
        req: &CompletionRequest,
        send_images: bool,
        compat: &ModelCompat,
    ) -> Result<Bytes, ProviderError> {
        if !self.key.as_ref().is_some_and(|(model, cached, images)| {
            *model == req.model && cached == compat && *images == send_images
        }) {
            self.invalidate_from(0);
            self.key = Some((req.model.clone(), compat.clone(), send_images));
        }

        let result = self.encode_segments(req, send_images, compat);
        if result.is_err() {
            self.invalidate_from(0);
        }
        result
    }

    fn encode_segments(
        &mut self,
        req: &CompletionRequest,
        send_images: bool,
        compat: &ModelCompat,
    ) -> Result<Bytes, ProviderError> {
        let prefix = self.messages.len();
        let thinking = compat.require_reasoning_replay.unwrap_or(false)
            || self.messages.iter().any(|s| s.has_reasoning)
            || req.messages[prefix..].iter().any(message_replays_reasoning);
        let reasoning = replay_field(compat, thinking);
        let role = system_role(compat);

        // A newer assistant step can demote the old image round even when
        // both source messages are otherwise unchanged.
        let latest_assistant = send_images
            .then(|| {
                req.messages
                    .iter()
                    .rposition(|m| matches!(m, Message::Assistant { .. }))
            })
            .flatten();
        let images = ToolImages::new(
            latest_assistant.map_or(&[][..], |index| &req.messages[index..=index]),
            send_images,
        );
        let image_round = latest_assistant.filter(|_| images.has_attached());

        let mut rendered = Vec::new();
        for (index, message) in req.messages.iter().enumerate() {
            let segment = self.messages.get(index);
            let stale_reasoning =
                self.reasoning_field != reasoning && matches!(message, Message::Assistant { .. });
            let stale_images = self.image_round != image_round
                && (self.image_round == Some(index) || image_round == Some(index));
            if segment.is_some() && !stale_reasoning && !stale_images {
                continue;
            }
            self.assembled_messages = self.assembled_messages.min(index);
            emit_message(&mut rendered, message, req, role, reasoning, &images)?;
            let mut bytes = Vec::new();
            for item in rendered.drain(..) {
                if !bytes.is_empty() {
                    bytes.push(b',');
                }
                serde_json::to_writer(&mut bytes, &item).map_err(json_error)?;
            }
            let segment = Segment {
                has_reasoning: message_replays_reasoning(message),
                bytes,
            };
            if index < prefix {
                self.messages[index] = segment;
            } else {
                self.messages.push(segment);
            }
        }
        self.reasoning_field = reasoning;
        self.image_round = image_round;

        if self.tools.is_none() {
            self.tools = encode_tools(req)
                .map(|tools| serde_json::to_vec(&tools).map_err(json_error))
                .transpose()?;
        }
        self.assemble(req, compat, role)
    }

    fn assemble(
        &mut self,
        req: &CompletionRequest,
        compat: &ModelCompat,
        role: &str,
    ) -> Result<Bytes, ProviderError> {
        let fields = body_fields(
            req,
            compat,
            Value::Null,
            self.tools.as_ref().map(|_| Value::Null),
        );
        let Value::Object(fields) = fields else {
            unreachable!("Chat body is an object")
        };
        let mut fields = fields.iter();
        let mut head = vec![b'{'];
        for (key, value) in fields.by_ref() {
            if head.len() > 1 {
                head.push(b',');
            }
            write_key(&mut head, key)?;
            if key == "messages" {
                break;
            }
            self.write_field(&mut head, key, value)?;
        }
        head.push(b'[');
        if let Some(system) = &req.system {
            let system = json!({"role": role, "content": system});
            serde_json::to_writer(&mut head, &system).map_err(json_error)?;
        }

        // A completed request usually leaves us with the only reference to its
        // allocation. Keep its unchanged prefix in place and write the new tail.
        let messages_start = head.len();
        let old = std::mem::take(&mut self.assembled);
        let retained = if old.is_unique()
            && self.assembled_head_len == messages_start
            && old.starts_with(&head)
        {
            self.assembled_messages
        } else {
            0
        };
        let capacity = messages_start
            + self
                .messages
                .iter()
                .map(|s| s.bytes.len() + 1)
                .sum::<usize>()
            + self.tools.as_ref().map_or(0, Vec::len)
            + 256;
        let mut has_item = req.system.is_some();
        let mut body = if retained == 0 {
            head.reserve(capacity - messages_start);
            head
        } else {
            let mut end = messages_start;
            for segment in self.messages[..retained]
                .iter()
                .filter(|s| !s.bytes.is_empty())
            {
                end += usize::from(has_item) + segment.bytes.len();
                has_item = true;
            }
            let mut body = Vec::from(old);
            body.truncate(end);
            body
        };

        for segment in self.messages[retained..]
            .iter()
            .filter(|s| !s.bytes.is_empty())
        {
            if has_item {
                body.push(b',');
            }
            body.extend_from_slice(&segment.bytes);
            has_item = true;
        }
        body.push(b']');
        for (key, value) in fields {
            body.push(b',');
            write_key(&mut body, key)?;
            self.write_field(&mut body, key, value)?;
        }
        body.push(b'}');
        self.assembled = body.into();
        self.assembled_head_len = messages_start;
        self.assembled_messages = self.messages.len();
        Ok(self.assembled.clone())
    }

    fn write_field(
        &self,
        out: &mut Vec<u8>,
        key: &str,
        value: &Value,
    ) -> Result<(), ProviderError> {
        if let Some(tools) = self.tools.as_ref().filter(|_| key == "tools") {
            out.extend_from_slice(tools);
        } else {
            serde_json::to_writer(out, value).map_err(json_error)?;
        }
        Ok(())
    }
}

fn write_key(out: &mut Vec<u8>, key: &str) -> Result<(), ProviderError> {
    serde_json::to_writer(&mut *out, key).map_err(json_error)?;
    out.push(b':');
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use crate::provider_test_support::tool_images::{continuing, read_image, text};
    use hya_native_v3_wire::domain::{MessageId, PartId, ToolName, ToolSchema};

    use super::*;

    fn image_request() -> CompletionRequest {
        let fixture = continuing(vec![vec![read_image()]]);
        CompletionRequest {
            messages: fixture.messages,
            model: fixture.model,
            system: None,
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
            reasoning: None,
            headers: Default::default(),
        }
    }

    fn parity(
        cache: &mut ChatWireCache,
        req: &CompletionRequest,
        compat: &ModelCompat,
        images: bool,
    ) -> Bytes {
        let golden = OpenAiChatProtocol
            .encode_with_compat(req, None, images, compat)
            .unwrap();
        let encoded = cache.encode(req, images, compat).unwrap();
        assert_eq!(encoded.as_ref(), serde_json::to_vec(&golden).unwrap());
        encoded
    }

    #[test]
    fn golden_system_prompt_removal_and_restoration() {
        use crate::provider::http::{HttpProvider, RequestBodyCache};
        use crate::provider::router::CompletionRequestView;

        let mut req = image_request();
        let model = req.model.clone();
        let route =
            HttpProvider::new_openai_chat("test", "http://localhost", None, [model.to_string()])
                .unwrap();
        let mut cache = RequestBodyCache::default();
        for system in [
            Some("Follow these instructions."),
            None,
            Some("New instructions."),
        ] {
            req.system = system.map(str::to_owned);
            cache.begin_request(req.messages.len(), Some(0));
            let golden = serde_json::to_vec(&route.encoded_body(req.clone()).unwrap()).unwrap();
            let encoded = route
                .encoded_body_bytes(
                    CompletionRequestView::new(&mut req, &model, None).with_body_cache(&mut cache),
                )
                .unwrap();
            assert_eq!(encoded.as_ref(), golden, "system prompt {system:?}");
        }
    }

    #[test]
    fn golden_reasoning_flip_and_image_demotion() {
        let mut req = image_request();
        let mut cache = ChatWireCache::default();
        let compat = ModelCompat::default();
        let first = parity(&mut cache, &req, &compat, true);
        let first: Value = serde_json::from_slice(&first).unwrap();
        assert!(first["messages"][1]["content"].is_null());
        assert!(first["messages"][1].get("reasoning_content").is_none());
        let reasoning = Part::Reasoning {
            id: PartId::new(),
            text: "Observed the first image.".into(),
            provider_data: Some(
                json!({"type": hya_native_v3_wire::domain::context::REASONING_CONTENT_TYPE}),
            ),
        };
        req.messages
            .extend(continuing(vec![vec![reasoning, read_image()]]).messages);
        let flipped = parity(&mut cache, &req, &compat, true);
        let flipped: Value = serde_json::from_slice(&flipped).unwrap();
        assert_eq!(flipped["messages"][1]["content"], "");
        assert_eq!(flipped["messages"][1]["reasoning_content"], "");
        assert!(
            flipped["messages"][2]["content"]
                .as_str()
                .unwrap()
                .contains("only in the request")
        );

        // Removing the new round restores both the old image and the original
        // null assistant content.
        req.messages.truncate(2);
        cache.invalidate_from(2);
        parity(&mut cache, &req, &compat, true);

        // An image-free step in the same assistant message demotes the image.
        if let Message::Assistant {
            parts,
            last_step_start,
            ..
        } = &mut req.messages[1]
        {
            *last_step_start = Some(parts.len());
            parts.push(text("Done."));
        }
        cache.invalidate_from(1);
        parity(&mut cache, &req, &compat, true);
        parity(&mut cache, &req, &compat, false);
    }

    #[test]
    fn golden_compat_tools_and_same_model_replay() {
        let mut req = image_request();
        if let Message::Assistant { parts, .. } = &mut req.messages[1]
            && let Part::Tool {
                state,
                provider_data,
                ..
            } = &mut parts[0]
            && let hya_native_v3_wire::domain::ToolPartState::Completed { input, .. } = state
        {
            *input = json!({"z": ["line\n", "\u{1f331}"], "n": 1.25, "null": null});
            *provider_data = Some(json!({"google_thought_signature": "signed"}));
        }
        req.messages.insert(
            0,
            Message::System {
                id: MessageId::new(),
                content: "system\nmessage".into(),
            },
        );
        req.system = Some("top-level".into());
        req.tools.push(ToolSchema {
            name: ToolName::new("read"),
            description: "Read an image.".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            output_schema: None,
        });
        req.temperature = Some(0.7);
        req.max_output_tokens = Some(42);
        req.reasoning = Some(ReasoningEffort::High);
        let mut cache = ChatWireCache::default();

        for reasoning_field in [
            ReasoningField::Reasoning,
            ReasoningField::None,
            ReasoningField::ReasoningContent,
        ] {
            let compat = ModelCompat {
                supports_developer_role: Some(true),
                supports_stream_options: Some(false),
                max_tokens_field: Some(MaxTokensField::MaxCompletionTokens),
                reasoning_field: Some(reasoning_field),
                require_reasoning_replay: Some(true),
                ..ModelCompat::default()
            };
            req.model = "m".into();
            parity(&mut cache, &req, &compat, true);
            req.model = "o3".into();
            parity(&mut cache, &req, &compat, true);
        }
        req.tools.clear();
        cache.invalidate_tools();
        parity(&mut cache, &req, &ModelCompat::default(), true);
    }
}
