use hya_proto::context::{GOOGLE_TEXT_SIGNATURE_TYPE, GOOGLE_THOUGHT_TYPE, same_model_id};
use hya_proto::{
    Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, Role, SessionId, TokenUsage,
    ToolCallId, ToolName,
};
use serde_json::{Map, Value, json};

use hya_provider::catalog_discovery::{LABEL_KEYS, append_query, row_metadata};
use hya_provider::wire::{ToolImages, tool_input, tool_result};
use hya_provider::{
    CatalogFailure, CompletionRequest, Decoder, DiscoveredModel, Protocol, ProviderError,
    ReasoningEffort, RequestHeader, RequestPurpose, RouteCredential,
};

const GOOGLE_AUDIO_VIDEO_MIMES: &[&str] = &[
    "video/mp4",
    "video/webm",
    "video/quicktime",
    "audio/wav",
    "audio/mp3",
    "audio/aiff",
    "audio/aac",
    "audio/ogg",
    "audio/flac",
];
const MAX_GOOGLE_MEDIA_ENCODED_BYTES: usize = 28 * 1024 * 1024;
const MAX_GOOGLE_MEDIA_DECODED_BYTES: usize = 20 * 1024 * 1024;

/// `thinkingBudget` of `effort` when it is high enough; `Max` scales by model id.
#[must_use]
pub fn google_budget(effort: ReasoningEffort, model_id: &str) -> Option<u32> {
    match effort {
        ReasoningEffort::Off
        | ReasoningEffort::Minimal
        | ReasoningEffort::Low
        | ReasoningEffort::Medium => None,
        ReasoningEffort::High => Some(16000),
        ReasoningEffort::XHigh => Some(20000),
        ReasoningEffort::Max => {
            let id = model_id.to_ascii_lowercase();
            if id.contains("2.5") && id.contains("pro") {
                Some(32768)
            } else {
                Some(24576)
            }
        }
    }
}

/// Gemini 3+ `thinkingLevel` label of `effort`; `Off` omits.
#[must_use]
pub fn google_thinking_level(effort: ReasoningEffort, _model_id: &str) -> Option<&'static str> {
    match effort {
        ReasoningEffort::Off => None,
        ReasoningEffort::Minimal => Some("minimal"),
        ReasoningEffort::Low => Some("low"),
        ReasoningEffort::Medium => Some("medium"),
        ReasoningEffort::High | ReasoningEffort::XHigh | ReasoningEffort::Max => Some("high"),
    }
}

fn google_inline_data(media_type: &str, data: &str) -> Result<Value, ProviderError> {
    let mime = hya_provider::media::IMAGE_MIMES
        .iter()
        .chain(GOOGLE_AUDIO_VIDEO_MIMES)
        .copied()
        .find(|known| known.eq_ignore_ascii_case(media_type))
        .ok_or_else(|| {
            ProviderError::Incompatible(format!("Google does not support media type {media_type}"))
        })?;
    let payload = if let Some(url) = data.strip_prefix("data:") {
        let (header, payload) = url.split_once(',').ok_or_else(|| {
            ProviderError::Incompatible(
                "Google media data URL must contain valid base64".to_string(),
            )
        })?;
        if !header.split_once(';').is_some_and(|(declared, encoding)| {
            declared.eq_ignore_ascii_case(mime) && encoding.eq_ignore_ascii_case("base64")
        }) {
            return Err(ProviderError::Incompatible(format!(
                "Google media type {media_type} does not match data URL type {header}"
            )));
        }
        payload
    } else {
        data
    };
    if payload.len() > MAX_GOOGLE_MEDIA_ENCODED_BYTES {
        return Err(ProviderError::Incompatible(format!(
            "Google media exceeds the {MAX_GOOGLE_MEDIA_ENCODED_BYTES} byte encoded limit"
        )));
    }
    let decoded = hya_provider::media::base64_decoded_size(payload).ok_or_else(|| {
        ProviderError::Incompatible("Google media must contain valid base64".to_string())
    })?;
    if decoded > MAX_GOOGLE_MEDIA_DECODED_BYTES {
        return Err(ProviderError::Incompatible(format!(
            "Google media exceeds the {MAX_GOOGLE_MEDIA_DECODED_BYTES} byte decoded limit"
        )));
    }
    Ok(json!({"inlineData":{"mimeType":mime,"data":payload}}))
}

/// Gemini generateContent request encoder + stream decoder factory.
pub struct GoogleProtocol;

fn uses_google_thinking_level(model_id: &str) -> bool {
    let bare = hya_proto::context::bare_model_id(&ModelRef::new(model_id)).to_ascii_lowercase();
    let Some(rest) = bare.strip_prefix("gemini-") else {
        return false;
    };
    let major = rest.split(['.', '-']).next().unwrap_or_default();
    major.parse::<u32>().is_ok_and(|v| v >= 3)
}

fn is_google_reasoning_data(data: &Value) -> bool {
    matches!(
        data.get("type").and_then(Value::as_str),
        Some(t) if t == GOOGLE_THOUGHT_TYPE || t == GOOGLE_TEXT_SIGNATURE_TYPE
    )
}

fn tool_thought_signature(provider_data: Option<&Value>) -> Option<&str> {
    provider_data
        .and_then(|d| {
            d.get("thought_signature")
                .or_else(|| d.get("thoughtSignature"))
        })
        .and_then(Value::as_str)
        .filter(|sig| !sig.is_empty())
}

fn extract_thought_signature(part: &Value) -> Option<&str> {
    part.get("thoughtSignature")
        .or_else(|| part.get("thought_signature"))
        .and_then(Value::as_str)
        .filter(|sig| !sig.is_empty())
}

fn push_coalesced(out: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(existing) = last.get_mut("parts").and_then(Value::as_array_mut)
    {
        existing.extend(parts);
        return;
    }
    out.push(json!({ "role": role, "parts": parts }));
}

fn google_assistant_clusters(parts: &[Part], same_model: bool) -> Vec<&[Part]> {
    let mut clusters = Vec::new();
    let mut start = 0;
    let mut tools = false;
    for (index, part) in parts.iter().enumerate() {
        let boundary = match part {
            Part::Text { .. } => true,
            Part::Reasoning { provider_data, .. } => {
                same_model && provider_data.as_ref().is_some_and(is_google_reasoning_data)
            }
            Part::Tool { provider_data, .. } => {
                same_model && tool_thought_signature(provider_data.as_ref()).is_some()
            }
            Part::Media { .. } => false,
        };
        if tools && boundary {
            clusters.push(&parts[start..index]);
            start = index;
            tools = false;
        }
        if matches!(part, Part::Tool { .. }) {
            tools = true;
        }
    }
    clusters.push(&parts[start..]);
    clusters
}

fn attach_text_signature(model_parts: &mut Vec<Value>, sig: &str) {
    if let Some(last_text) = model_parts.iter_mut().rev().find(|part| {
        part.get("text").is_some()
            && part.get("thought").and_then(Value::as_bool) != Some(true)
            && part.get("thoughtSignature").is_none()
    }) {
        last_text["thoughtSignature"] = json!(sig);
    } else {
        model_parts.push(json!({ "text": "", "thoughtSignature": sig }));
    }
}

fn emit_assistant(
    out: &mut Vec<Value>,
    parts: &[Part],
    same_model: bool,
) -> Result<(), ProviderError> {
    for cluster in google_assistant_clusters(parts, same_model) {
        let mut model_parts: Vec<Value> = Vec::new();
        let mut responses: Vec<Value> = Vec::new();
        for part in cluster {
            match part {
                Part::Text { text, .. } => {
                    if !text.is_empty() {
                        model_parts.push(json!({ "text": text }));
                    }
                }
                Part::Tool {
                    id,
                    name,
                    state,
                    provider_data,
                    ..
                } => {
                    let input = tool_input(state);
                    let args = if input.is_null() {
                        json!({})
                    } else {
                        input.clone()
                    };
                    let mut fc = json!({ "name": name.as_str(), "args": args });
                    let upstream_id = if same_model {
                        provider_data
                            .as_ref()
                            .and_then(|d| d.get("call_id"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    } else {
                        None
                    };
                    if let Some(uid) = upstream_id {
                        fc["id"] = json!(uid);
                    }
                    let mut call_part = json!({ "functionCall": fc });
                    if same_model && let Some(sig) = tool_thought_signature(provider_data.as_ref())
                    {
                        call_part["thoughtSignature"] = json!(sig);
                    }
                    model_parts.push(call_part);

                    // This route sends no tool-result image; the text says so.
                    let result = tool_result(id, state, &ToolImages::new(&[], false)).text;
                    let mut fr = json!({ "name": name.as_str(), "response": { "result": result } });
                    if let Some(uid) = upstream_id {
                        fr["id"] = json!(uid);
                    }
                    responses.push(json!({ "functionResponse": fr }));
                }
                Part::Reasoning {
                    text,
                    provider_data,
                    ..
                } => {
                    if !same_model {
                        continue;
                    }
                    let Some(data) = provider_data else {
                        continue;
                    };
                    let sig = data
                        .get("thought_signature")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    match data.get("type").and_then(Value::as_str) {
                        Some(t) if t == GOOGLE_THOUGHT_TYPE => {
                            if !text.is_empty() || sig.is_some() {
                                let mut entry = json!({ "thought": true, "text": text });
                                if let Some(sig) = sig {
                                    entry["thoughtSignature"] = json!(sig);
                                }
                                model_parts.push(entry);
                            }
                        }
                        Some(t) if t == GOOGLE_TEXT_SIGNATURE_TYPE => {
                            if let Some(sig) = sig {
                                attach_text_signature(&mut model_parts, sig);
                            }
                        }
                        _ => {}
                    }
                }
                Part::Media { media_type, .. } => {
                    return Err(ProviderError::Incompatible(format!(
                        "Google does not support assistant media type {media_type}"
                    )));
                }
            }
        }
        push_coalesced(out, "model", model_parts);
        push_coalesced(out, "user", responses);
    }
    Ok(())
}

fn user_parts(parts: &[Part]) -> Result<Vec<Value>, ProviderError> {
    let (_, blocks, _) =
        hya_provider::wire::user_content(parts, |text| json!({"text":text}), google_inline_data)?;
    Ok(blocks)
}

impl Protocol for GoogleProtocol {
    fn kind(&self) -> &str {
        "google"
    }

    fn description(&self) -> &str {
        "Google Gemini generateContent (<base>/v1beta/models)"
    }

    fn endpoint_url(&self, base: &str, model: &str) -> String {
        format!("{base}/v1beta/models/{model}:streamGenerateContent?alt=sse")
    }

    fn auth_headers(
        &self,
        credential: Option<&RouteCredential>,
        _purpose: RequestPurpose,
        _model: Option<&str>,
    ) -> Vec<RequestHeader> {
        credential
            .map(|credential| RequestHeader::new("x-goog-api-key", credential.token(), true))
            .into_iter()
            .collect()
    }

    fn models_page_url(
        &self,
        endpoint: &str,
        cursor: Option<&str>,
    ) -> Result<String, CatalogFailure> {
        match cursor {
            Some(cursor) => append_query(endpoint, "pageToken", cursor),
            None => Ok(endpoint.to_owned()),
        }
    }

    fn models_next_cursor(&self, payload: &Value) -> Result<Option<String>, CatalogFailure> {
        payload
            .get("nextPageToken")
            .map(|token| {
                token
                    .as_str()
                    .filter(|cursor| !cursor.is_empty())
                    .map(str::to_owned)
                    .ok_or(CatalogFailure::PaginationLimit)
            })
            .transpose()
    }

    fn parse_models(&self, payload: &Value) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
        let array = payload
            .get("models")
            .and_then(Value::as_array)
            .ok_or(CatalogFailure::Schema)?;
        let mut models = Vec::new();
        for row in array {
            let object = row.as_object().ok_or(CatalogFailure::Schema)?;
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .ok_or(CatalogFailure::Schema)?;
            let Some(id) = name.strip_prefix("models/") else {
                return Err(CatalogFailure::Schema);
            };
            let methods = object
                .get("supportedGenerationMethods")
                .and_then(Value::as_array)
                .ok_or(CatalogFailure::Schema)?;
            if methods
                .iter()
                .any(|method| method.as_str() == Some("generateContent"))
            {
                // `name` is the `models/<id>` resource name, not a label.
                let (display_name, context_limit, output_limit) = row_metadata(object, LABEL_KEYS);
                models.push(DiscoveredModel {
                    id: id.to_string(),
                    display_name: display_name.filter(|name| name != id),
                    context_limit,
                    output_limit,
                    ..DiscoveredModel::default()
                });
            }
        }
        Ok(models)
    }

    fn reasoning_replay_policy(&self) -> hya_provider::ReasoningReplayPolicy {
        hya_provider::ReasoningReplayPolicy::GoogleThought
    }

    fn reasoning_variant_labels(&self) -> &'static [&'static str] {
        &["minimal", "low", "medium", "high", "max"]
    }

    fn supports_tool_images(&self) -> bool {
        false
    }
    fn encode(&self, req: &CompletionRequest) -> Result<Value, ProviderError> {
        let mut contents: Vec<Value> = Vec::new();
        for m in &req.messages {
            match m {
                Message::System { content, .. } => {
                    if !content.is_empty() {
                        push_coalesced(&mut contents, "user", vec![json!({ "text": content })]);
                    }
                }
                Message::User { parts, .. } => {
                    push_coalesced(&mut contents, "user", user_parts(parts)?);
                }
                Message::Assistant { model, parts, .. } => {
                    emit_assistant(&mut contents, parts, same_model_id(model, &req.model))?;
                }
            }
        }
        let mut body = json!({ "contents": contents });
        if let Some(system) = req.system.as_deref().filter(|s| !s.is_empty()) {
            body["systemInstruction"] = json!({"parts":[{"text": system}]});
        }
        let decls: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name.as_str(),
                    "description": t.description,
                    "parameters": t.input_schema,
                })
            })
            .collect();
        if !decls.is_empty() {
            body["tools"] = json!([{ "functionDeclarations": decls }]);
        }
        let mut gen_config = Map::new();
        if let Some(t) = req.temperature {
            gen_config.insert("temperature".to_string(), json!(t));
        }
        if let Some(m) = req.max_output_tokens {
            gen_config.insert("maxOutputTokens".to_string(), json!(m));
        }
        if uses_google_thinking_level(req.model.as_str()) {
            if let Some(level) = req
                .reasoning
                .and_then(|e| google_thinking_level(e, req.model.as_str()))
            {
                gen_config.insert(
                    "thinkingConfig".to_string(),
                    json!({ "thinkingLevel": level, "includeThoughts": true }),
                );
            }
        } else if let Some(budget) = req
            .reasoning
            .and_then(|e| google_budget(e, req.model.as_str()))
        {
            gen_config.insert(
                "thinkingConfig".to_string(),
                json!({ "thinkingBudget": budget, "includeThoughts": true }),
            );
        }
        if !gen_config.is_empty() {
            body["generationConfig"] = Value::Object(gen_config);
        }
        Ok(body)
    }

    fn decoder(
        &self,
        session: SessionId,
        message: MessageId,
        reasoning: Option<ReasoningEffort>,
    ) -> Box<dyn Decoder> {
        Box::new(GoogleDecoder::new(session, message).with_reasoning(reasoning))
    }
}

/// Stateful decoder for Gemini stream generateContent JSON fragments.
pub struct GoogleDecoder {
    session: SessionId,
    message: MessageId,
    reasoning_effort: Option<ReasoningEffort>,
    reasoning_part: Option<PartId>,
    reasoning_signature: Option<String>,
    text_part: Option<PartId>,
    saw_tool: bool,
    usage: TokenUsage,
    finished: bool,
}

impl GoogleDecoder {
    /// Bind a new decoder to the turn's session and assistant message ids.
    #[must_use]
    pub fn new(session: SessionId, message: MessageId) -> Self {
        Self {
            session,
            message,
            reasoning_effort: None,
            reasoning_part: None,
            reasoning_signature: None,
            text_part: None,
            saw_tool: false,
            usage: TokenUsage::default(),
            finished: false,
        }
    }

    /// Attach the request's reasoning effort so decoded thought parts record `reason`.
    #[must_use]
    pub fn with_reasoning(mut self, reasoning: Option<ReasoningEffort>) -> Self {
        self.reasoning_effort = reasoning;
        self
    }

    fn end_reasoning(&mut self, out: &mut Vec<Event>) {
        if let Some(part) = self.reasoning_part.take() {
            let mut data = json!({ "type": GOOGLE_THOUGHT_TYPE });
            if let Some(sig) = self.reasoning_signature.take() {
                data["thought_signature"] = Value::String(sig);
            }
            out.push(Event::ReasoningEnd {
                session: self.session,
                message: self.message,
                part,
                provider_data: Some(data),
            });
        } else {
            self.reasoning_signature = None;
        }
    }

    fn end_text(&mut self, out: &mut Vec<Event>) {
        if let Some(part) = self.text_part.take() {
            out.push(Event::TextEnd {
                session: self.session,
                message: self.message,
                part,
            });
        }
    }

    fn close(&mut self, reason: &str) -> Vec<Event> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        let (session, message) = (self.session, self.message);
        let mut out = Vec::new();
        self.end_reasoning(&mut out);
        self.end_text(&mut out);
        let finish = if self.saw_tool {
            FinishReason::ToolCalls
        } else {
            match reason {
                "MAX_TOKENS" => FinishReason::Length,
                "SAFETY" | "RECITATION" => FinishReason::Error,
                _ => FinishReason::Stop,
            }
        };
        out.push(Event::MessageFinished {
            session,
            message,
            role: Role::Assistant,
            finish,
            tokens: (!self.usage.is_zero()).then_some(self.usage),
            cause: None,
        });
        out
    }

    fn record_usage(&mut self, chunk: &Value) {
        if let Some(usage) = google_usage(chunk) {
            self.usage.merge(usage);
        }
    }
}

impl Decoder for GoogleDecoder {
    fn push(&mut self, data: &str) -> Result<Vec<Event>, ProviderError> {
        let data = data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let chunk: Value = serde_json::from_str(data)?;
        self.record_usage(&chunk);
        let (session, message) = (self.session, self.message);
        let mut out = Vec::new();
        let Some(cand) = chunk
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            return Ok(out);
        };
        if let Some(parts) = cand.pointer("/content/parts").and_then(Value::as_array) {
            for part in parts {
                let thought = part.get("thought").and_then(Value::as_bool) == Some(true);
                let sig = extract_thought_signature(part);
                if thought {
                    self.end_text(&mut out);
                    let text = part.get("text").and_then(Value::as_str).unwrap_or_default();
                    if !text.is_empty() || sig.is_some() {
                        let reason = self
                            .reasoning_effort
                            .map(|effort| effort.as_str().to_string());
                        let p = match self.reasoning_part {
                            Some(p) => p,
                            None => {
                                let p = PartId::new();
                                self.reasoning_part = Some(p);
                                out.push(Event::ReasoningStart {
                                    session,
                                    message,
                                    part: p,
                                    reason,
                                });
                                p
                            }
                        };
                        if !text.is_empty() {
                            out.push(Event::ReasoningDelta {
                                session,
                                message,
                                part: p,
                                delta: text.to_string(),
                            });
                        }
                        if let Some(sig) = sig {
                            self.reasoning_signature = Some(sig.to_string());
                        }
                    }
                } else if let Some(fc) = part.get("functionCall") {
                    self.end_reasoning(&mut out);
                    self.end_text(&mut out);
                    self.saw_tool = true;
                    let name = fc.get("name").and_then(Value::as_str).unwrap_or_default();
                    let args = fc.get("args").cloned().unwrap_or(Value::Null);
                    let upstream_id = fc
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty());
                    let mut meta = Map::new();
                    if let Some(id) = upstream_id {
                        meta.insert("call_id".to_string(), Value::String(id.to_string()));
                    }
                    if let Some(sig) = sig {
                        meta.insert(
                            "thought_signature".to_string(),
                            Value::String(sig.to_string()),
                        );
                    }
                    let provider_data = (!meta.is_empty()).then_some(Value::Object(meta));
                    let part_id = PartId::new();
                    let call = ToolCallId::new();
                    out.push(Event::ToolInputStart {
                        session,
                        message,
                        part: part_id,
                        call,
                        name: ToolName::new(name),
                    });
                    out.push(Event::ToolCallRequested {
                        session,
                        message,
                        part: part_id,
                        call,
                        name: ToolName::new(name),
                        input: args,
                        provider_data,
                    });
                } else if part.get("text").is_some() || sig.is_some() {
                    self.end_reasoning(&mut out);
                    if let Some(text) = part.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        let p = match self.text_part {
                            Some(p) => p,
                            None => {
                                let p = PartId::new();
                                self.text_part = Some(p);
                                out.push(Event::TextStart {
                                    session,
                                    message,
                                    part: p,
                                });
                                p
                            }
                        };
                        out.push(Event::TextDelta {
                            session,
                            message,
                            part: p,
                            delta: text.to_string(),
                        });
                    }
                    if let Some(sig) = sig {
                        self.end_text(&mut out);
                        let p = PartId::new();
                        let reason = self
                            .reasoning_effort
                            .map(|effort| effort.as_str().to_string());
                        out.push(Event::ReasoningStart {
                            session,
                            message,
                            part: p,
                            reason,
                        });
                        out.push(Event::ReasoningEnd {
                            session,
                            message,
                            part: p,
                            provider_data: Some(json!({
                                "type": GOOGLE_TEXT_SIGNATURE_TYPE,
                                "thought_signature": sig,
                            })),
                        });
                    }
                }
            }
        }
        if let Some(reason) = cand.get("finishReason").and_then(Value::as_str) {
            out.extend(self.close(reason));
        }
        Ok(out)
    }

    fn finish(&mut self) -> Result<Vec<Event>, ProviderError> {
        Ok(self.close("STOP"))
    }
}

/// Normalize Gemini usage metadata to the [`TokenUsage`] invariant.
///
/// `promptTokenCount` includes cached content, which is subtracted
/// (saturating). `candidatesTokenCount` excludes thoughts, so thinking
/// (`thoughtsTokenCount`, 0 when absent) is added back into `output`. Gemini
/// reports the split exactly, so it is never unknown.
fn google_usage(chunk: &Value) -> Option<TokenUsage> {
    let usage = chunk.get("usageMetadata")?;
    let cache_read = usage
        .get("cachedContentTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let thoughts = usage
        .get("thoughtsTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(TokenUsage {
        input: usage
            .get("promptTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .saturating_sub(cache_read),
        output: usage
            .get("candidatesTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .saturating_add(thoughts),
        reasoning: thoughts,
        cache_read,
        cache_write: 0,
        reasoning_unknown: false,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use ReasoningEffort as R;

    #[test]
    fn google_media_preserves_canonical_payload_and_enforces_limits() {
        let payload = format!("{}Zg==", "A".repeat(1_024));
        let data_url = format!("data:Audio/WAV;BASE64,{payload}");
        assert_eq!(
            google_inline_data("audio/wav", &data_url).unwrap(),
            json!({"inlineData":{"mimeType":"audio/wav","data":payload}})
        );
        assert!(google_inline_data("audio/wav", "data:audio/wav;foo;base64,Zg==").is_err());
        assert!(google_inline_data("audio/wav", "Zg").is_err());
        assert!(google_inline_data("audio/wav", "Zh==").is_err());
        assert!(google_inline_data("audio/wav", "Zg==AAAA").is_err());

        let size = MAX_GOOGLE_MEDIA_DECODED_BYTES.div_ceil(3) * 4;
        let mut boundary = "A".repeat(size);
        assert!(
            google_inline_data("image/png", &boundary)
                .unwrap_err()
                .to_string()
                .contains("decoded limit")
        );
        boundary.pop();
        boundary.push('=');
        assert!(google_inline_data("image/png", &boundary).is_ok());
        let oversized = "A".repeat(MAX_GOOGLE_MEDIA_ENCODED_BYTES + 1);
        assert!(
            google_inline_data("image/png", &oversized)
                .unwrap_err()
                .to_string()
                .contains("encoded limit")
        );
    }

    #[test]
    fn google_budgets_by_model() {
        assert_eq!(google_budget(R::Max, "gemini-2.5-pro"), Some(32768));
        assert_eq!(google_budget(R::Max, "gemini-2.5-flash"), Some(24576));
        assert_eq!(google_budget(R::High, "gemini-2.5-flash"), Some(16000));
        assert_eq!(google_budget(R::Low, "gemini-2.5-flash"), None);
    }

    #[test]
    fn google_thinking_levels_map_all_efforts() {
        let level = |effort| google_thinking_level(effort, "gemini-3-pro");
        assert_eq!(level(R::Off), None);
        assert_eq!(level(R::Minimal), Some("minimal"));
        assert_eq!(level(R::Low), Some("low"));
        assert_eq!(level(R::Medium), Some("medium"));
        assert_eq!(level(R::High), Some("high"));
        assert_eq!(level(R::XHigh), Some("high"));
        assert_eq!(level(R::Max), Some("high"));
    }
}
