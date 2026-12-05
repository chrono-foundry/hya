use hya_native_v3_wire::domain::{Message, MessageId, Part, SessionId};
use serde_json::{Value, json};

use crate::provider::media::image_url;
use crate::provider::wire::{ToolImages, tool_input, tool_result};
use crate::provider::{
    CompletionRequest, Decoder, MaxTokensField, ModelCompat, Protocol, ProviderError,
    ReasoningEffort, ReasoningField, ReasoningReplayPolicy,
};

mod decoder;
mod segmented;
pub(crate) use segmented::ChatWireCache;

pub use decoder::OpenAiChatDecoder;
pub(crate) use decoder::may_have_error_field;

/// OpenAI Chat Completions request encoder + SSE decoder factory (`kind: openai`).
pub struct OpenAiChatProtocol;

impl Protocol for OpenAiChatProtocol {
    fn kind(&self) -> &str {
        "openai"
    }

    fn aliases(&self) -> &[&str] {
        &["openai-compatible", "openai-completion"]
    }

    fn description(&self) -> &str {
        "OpenAI Chat Completions (<base>/chat/completions)"
    }

    fn endpoint_url(&self, base: &str, _model: &str) -> String {
        format!("{base}/chat/completions")
    }

    fn reasoning_replay_policy(&self) -> crate::provider::ReasoningReplayPolicy {
        crate::provider::ReasoningReplayPolicy::ReasoningContent
    }

    fn reasoning_variant_labels(&self) -> &'static [&'static str] {
        &["minimal", "low", "medium", "high", "xhigh"]
    }
    fn encode(&self, req: &CompletionRequest) -> Result<Value, ProviderError> {
        self.encode_for_model(req, None, false)
    }

    fn encode_for_model(
        &self,
        req: &CompletionRequest,
        output_limit: Option<u32>,
        images: bool,
    ) -> Result<Value, ProviderError> {
        self.encode_with_compat(req, output_limit, images, model_compat(req))
    }

    fn encode_with_compat(
        &self,
        req: &CompletionRequest,
        _output_limit: Option<u32>,
        images: bool,
        compat: &ModelCompat,
    ) -> Result<Value, ProviderError> {
        let images = ToolImages::new(&req.messages, images);
        let mut messages = Vec::new();
        let thinking = compat.require_reasoning_replay.unwrap_or(false)
            || req.messages.iter().any(message_replays_reasoning);
        let reasoning_field = replay_field(compat, thinking);
        let system_role = system_role(compat);
        if let Some(system) = &req.system {
            messages.push(json!({"role": system_role, "content": system}));
        }
        for message in &req.messages {
            emit_message(
                &mut messages,
                message,
                req,
                system_role,
                reasoning_field,
                &images,
            )?;
        }
        Ok(body_fields(
            req,
            compat,
            Value::Array(messages),
            encode_tools(req),
        ))
    }

    fn decoder(
        &self,
        session: SessionId,
        message: MessageId,
        _reasoning: Option<ReasoningEffort>,
    ) -> Box<dyn Decoder> {
        Box::new(OpenAiChatDecoder::new(session, message))
    }
}

pub(crate) fn model_compat(req: &CompletionRequest) -> &'static ModelCompat {
    static DEFAULT: std::sync::OnceLock<ModelCompat> = std::sync::OnceLock::new();
    crate::provider::registry::embedded_registry()
        .get("deepseek", req.model.as_str())
        .map_or_else(|| DEFAULT.get_or_init(ModelCompat::default), |m| &m.compat)
}

fn message_replays_reasoning(message: &Message) -> bool {
    matches!(message, Message::Assistant { parts, .. } if parts.iter().any(replays_reasoning))
}

fn replay_field(compat: &ModelCompat, thinking: bool) -> Option<&'static str> {
    match compat
        .reasoning_field
        .unwrap_or(ReasoningField::ReasoningContent)
    {
        ReasoningField::ReasoningContent => thinking.then_some("reasoning_content"),
        ReasoningField::Reasoning => thinking.then_some("reasoning"),
        ReasoningField::None => None,
    }
}

fn system_role(compat: &ModelCompat) -> &'static str {
    if compat.supports_developer_role == Some(true) {
        "developer"
    } else {
        "system"
    }
}

fn emit_message(
    out: &mut Vec<Value>,
    message: &Message,
    req: &CompletionRequest,
    system_role: &str,
    reasoning_field: Option<&str>,
    images: &ToolImages<'_>,
) -> Result<(), ProviderError> {
    match message {
        Message::System { content, .. } => {
            out.push(json!({"role": system_role, "content": content}));
        }
        Message::User { parts, .. } => {
            out.push(json!({"role": "user", "content": user_content(parts)?}));
        }
        Message::Assistant { model, parts, .. } => {
            let same_model = hya_native_v3_wire::domain::context::same_model_id(model, &req.model);
            emit_assistant(out, parts, reasoning_field, same_model, images)?;
        }
    }
    Ok(())
}

fn encode_tools(req: &CompletionRequest) -> Option<Value> {
    (!req.tools.is_empty()).then(|| {
        Value::Array(
            req.tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name.as_str(),
                            "description": t.description,
                            "parameters": t.input_schema,
                        }
                    })
                })
                .collect(),
        )
    })
}

fn body_fields(
    req: &CompletionRequest,
    compat: &ModelCompat,
    messages: Value,
    tools: Option<Value>,
) -> Value {
    let mut body = json!({
        "model": req.model.as_str(),
        "messages": messages,
        "stream": true,
    });
    if compat.supports_stream_options != Some(false) {
        body["stream_options"] = json!({"include_usage": true});
    }
    if let Some(tools) = tools {
        body["tools"] = tools;
    }
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    if let Some(m) = req.max_output_tokens {
        let field = match compat.max_tokens_field.unwrap_or(MaxTokensField::MaxTokens) {
            MaxTokensField::MaxTokens => "max_tokens",
            MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
        };
        body[field] = json!(m);
    }
    if let Some(label) = req
        .reasoning
        .and_then(|e| e.openai_label(req.model.as_str()))
    {
        let model_name = req.model.as_str().rsplit('/').next();
        let label = if label == "xhigh"
            && model_name.is_some_and(|name| name.eq_ignore_ascii_case("kimi-k3"))
        {
            "max"
        } else {
            label
        };
        body["reasoning_effort"] = json!(label);
    }
    body
}

fn user_content(parts: &[Part]) -> Result<Value, ProviderError> {
    let (text, content, has_media) = crate::provider::wire::user_content(
        parts,
        |text| json!({"type":"text","text":text}),
        |mime, data| Ok(json!({"type":"image_url","image_url":{"url":image_url(mime, data)?}})),
    )?;
    if has_media {
        Ok(Value::Array(content))
    } else {
        Ok(Value::String(text))
    }
}

fn replays_reasoning(part: &Part) -> bool {
    ReasoningReplayPolicy::ReasoningContent.replays(None, 0, part)
}

/// One wire assistant message: `reasoning_content` + `content` + `tool_calls`.
#[derive(Default)]
struct Cluster<'a> {
    reasoning: String,
    text: String,
    tools: Vec<&'a Part>,
}

// Split an assistant message into wire messages: each `[reasoning?, text?,
// tool_call+]` cluster becomes `assistant(reasoning_content, content,
// tool_calls)` followed by its `role:tool` results, and any trailing text
// becomes a final tool-free assistant message. This keeps tool results paired
// with their calls (OpenAI requires it) without scrambling order.
fn emit_assistant(
    out: &mut Vec<Value>,
    parts: &[Part],
    reasoning_field: Option<&str>,
    same_model: bool,
    images: &ToolImages<'_>,
) -> Result<(), ProviderError> {
    for parts in crate::provider::wire::assistant_clusters(parts, replays_reasoning) {
        let mut cluster = Cluster::default();
        for part in parts {
            match part {
                Part::Text { text, .. } => {
                    cluster.text.push_str(text);
                }
                Part::Tool { .. } => cluster.tools.push(part),
                Part::Reasoning { text, .. }
                    if reasoning_field.is_some() && replays_reasoning(part) =>
                {
                    if !cluster.reasoning.is_empty() && !text.is_empty() {
                        cluster.reasoning.push_str("\n\n");
                    }
                    cluster.reasoning.push_str(text);
                }
                Part::Reasoning { .. } => {}
                Part::Media { media_type, .. } => {
                    return Err(ProviderError::Incompatible(format!(
                        "OpenAI chat does not support assistant media type {media_type}"
                    )));
                }
            }
        }
        if !cluster.tools.is_empty() || !cluster.text.is_empty() || !cluster.reasoning.is_empty() {
            flush_cluster(out, &cluster, reasoning_field, same_model, images)?;
        }
    }
    Ok(())
}

fn flush_cluster(
    out: &mut Vec<Value>,
    cluster: &Cluster<'_>,
    reasoning_field: Option<&str>,
    same_model: bool,
    images: &ToolImages<'_>,
) -> Result<(), ProviderError> {
    let content = if cluster.text.is_empty() && reasoning_field.is_none() {
        Value::Null
    } else {
        json!(cluster.text)
    };
    let mut message = json!({"role": "assistant", "content": content});
    if let Some(field) = reasoning_field {
        message[field] = json!(cluster.reasoning);
    }
    if cluster.tools.is_empty() {
        out.push(message);
        return Ok(());
    }
    let tool_calls: Vec<Value> = cluster
        .tools
        .iter()
        .filter_map(|&p| {
            let Part::Tool {
                call_id,
                name,
                state,
                provider_data,
                ..
            } = p
            else {
                return None;
            };
            let input = tool_input(state);
            let arguments = if input.is_null() {
                "{}".to_string()
            } else {
                serde_json::to_string(input).unwrap_or_else(|_| "{}".to_string())
            };
            let wire_id = crate::provider::wire::wire_tool_call_id(
                call_id,
                provider_data.as_ref(),
                same_model,
            );
            let mut tc = json!({
                "id": wire_id.as_ref(),
                "type": "function",
                "function": { "name": name.as_str(), "arguments": arguments },
            });
            if same_model
                && let Some(sig) = provider_data
                    .as_ref()
                    .and_then(|d| d.get("google_thought_signature"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            {
                tc["extra_content"] = json!({ "google": { "thought_signature": sig } });
            }
            Some(tc)
        })
        .collect();
    message["tool_calls"] = Value::Array(tool_calls);
    out.push(message);
    // A tool message carries text only, so the step's images follow its
    // tool messages as one user message, each labelled with its call.
    let mut shown = Vec::new();
    for &p in &cluster.tools {
        if let Part::Tool {
            id,
            call_id,
            state,
            provider_data,
            ..
        } = p
        {
            let wire_id = crate::provider::wire::wire_tool_call_id(
                call_id,
                provider_data.as_ref(),
                same_model,
            );
            let result = tool_result(id, state, images);
            out.push(
                json!({"role": "tool", "tool_call_id": wire_id.as_ref(), "content": result.text}),
            );
            if !result.images.is_empty() {
                shown.push(json!({
                    "type": "text",
                    "text": format!("Image from the result of tool call {wire_id}:"),
                }));
            }
            for (mime, data) in result.images {
                shown.push(
                    json!({"type": "image_url", "image_url": {"url": image_url(mime, data)?}}),
                );
            }
        }
    }
    if !shown.is_empty() {
        out.push(json!({"role": "user", "content": shown}));
    }
    Ok(())
}
