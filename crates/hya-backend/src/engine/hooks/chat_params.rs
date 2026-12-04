//! Scope-selective native chat-params payloads and host-side dispatch.

use std::collections::BTreeMap;

use hya_native_v3_wire::domain::{AgentName, Message, MessageId, ModelRef, SessionId, ToolSchema};
use hya_provider::{CompletionRequest, ReasoningEffort};
use hya_tool::host_runtime::HostError;
use serde::Serialize;
use serde_json::{Map, Value, json};

pub use hya_bundle::ChatParamsScope;

/// Lineage for a completion round.
pub struct ChatParamsContext {
    /// Session making the completion.
    pub session: SessionId,
    /// Root of the request chain.
    pub root_session: SessionId,
    /// Agent bound to the session.
    pub agent: Option<AgentName>,
    /// Assistant message being prepared.
    pub message: MessageId,
}

/// Request state shared by all chat-params hooks for one round.
pub struct ChatParamsState<'a> {
    request: &'a mut CompletionRequest,
    /// Hook-local nucleus sampling parameter. ABI v2 has no provider field for it.
    pub top_p: Option<f32>,
    edits: ChatParamsEdits,
}

/// Scalar-only chat-params edits. An outer `None` leaves the field as it is.
#[derive(Default)]
pub struct ChatParamsScalarPatch {
    /// Selected model.
    pub model: Option<ModelRef>,
    /// System instructions, with `Some(None)` clearing the instructions.
    pub system: Option<Option<String>>,
    /// Sampling temperature.
    pub temperature: Option<Option<f32>>,
    /// Hook-local nucleus sampling parameter.
    pub top_p: Option<Option<f32>>,
    /// Requested generation limit.
    pub max_output_tokens: Option<Option<u32>>,
    /// Reasoning effort.
    pub reasoning: Option<Option<ReasoningEffort>>,
    /// Provider headers.
    pub headers: Option<BTreeMap<String, String>>,
}

/// Buffers displaced by history or tool patches, kept for the turn cache.
#[derive(Default)]
pub(crate) struct ChatParamsEdits {
    history: Option<Vec<Message>>,
    last: Vec<(usize, Option<Message>)>,
    pub(crate) tools: Option<Vec<ToolSchema>>,
    pub(crate) untracked: bool,
}

impl ChatParamsEdits {
    pub(crate) fn unchanged_messages(&self, len: usize) -> Option<usize> {
        if self.untracked || self.history.is_some() {
            None
        } else {
            Some(
                self.last
                    .iter()
                    .map(|(prefix, _)| *prefix)
                    .min()
                    .unwrap_or(len),
            )
        }
    }

    pub(crate) fn restore_messages(self, patched: Vec<Message>) -> Vec<Message> {
        let mut messages = self.history.unwrap_or(patched);
        for (prefix, last) in self.last.into_iter().rev() {
            messages.truncate(prefix);
            messages.extend(last);
        }
        messages
    }
}

/// Host-only dispatcher for process hooks. This is outside the native ABI.
#[async_trait::async_trait]
pub trait ChatParamsHook: Send + Sync {
    /// Apply process hooks to the current request.
    async fn patch_chat_params(&self, context: &ChatParamsContext, state: &mut ChatParamsState<'_>);
}

impl<'a> ChatParamsState<'a> {
    /// Initialize a hook dispatch over a round request.
    pub fn new(request: &'a mut CompletionRequest) -> Self {
        Self {
            request,
            top_p: None,
            edits: ChatParamsEdits::default(),
        }
    }

    /// Replace history in the declared scope, retaining any displaced buffers
    /// so the next round can reuse them.
    pub(crate) fn replace_messages(&mut self, scope: ChatParamsScope, replacement: Vec<Message>) {
        let messages = &mut self.request.messages;
        match scope {
            ChatParamsScope::ParamsOnly => {}
            ChatParamsScope::LastMessage => {
                let last = messages.pop();
                if self.edits.history.is_none() {
                    self.edits.last.push((messages.len(), last));
                }
                messages.extend(replacement);
            }
            ChatParamsScope::FullHistory => {
                let previous = std::mem::replace(messages, replacement);
                if self.edits.history.is_none() {
                    self.edits.history = Some(previous);
                }
            }
        }
    }

    /// Replace the offered tools and retain the original schemas for reuse.
    pub(crate) fn replace_tools(&mut self, replacement: Vec<ToolSchema>) {
        let previous = std::mem::replace(&mut self.request.tools, replacement);
        if self.edits.tools.is_none() {
            self.edits.tools = Some(previous);
        }
    }

    /// Borrow the request for inspection or scoped serialization.
    pub(crate) fn request(&self) -> &CompletionRequest {
        self.request
    }

    /// Mutate scalar fields without displacing the rendered history or schemas.
    pub(crate) fn patch_scalars(&mut self, patch: ChatParamsScalarPatch) {
        let request = &mut self.request;
        if let Some(model) = patch.model {
            request.model = model;
        }
        if let Some(system) = patch.system {
            request.system = system;
        }
        request.temperature = patch.temperature.unwrap_or(request.temperature);
        self.top_p = patch.top_p.unwrap_or(self.top_p);
        request.max_output_tokens = patch.max_output_tokens.unwrap_or(request.max_output_tokens);
        request.reasoning = patch.reasoning.unwrap_or(request.reasoning);
        if let Some(headers) = patch.headers {
            request.headers = headers;
        }
    }

    /// Borrow the whole request mutably and invalidate transcript reuse.
    pub(crate) fn request_mut(&mut self) -> &mut CompletionRequest {
        self.edits.untracked = true;
        self.request
    }

    /// Project the allowed fields without serializing unrequested history.
    pub(crate) fn project(&self, scope: ChatParamsScope, fields: &[String]) -> Value {
        let mut params = self.scalar_params();
        if (fields.is_empty() || fields.iter().any(|field| field == "messages"))
            && let Some(messages) = scope.messages(&self.request.messages)
        {
            params.insert("messages".into(), json!(messages));
        }
        if (fields.is_empty() || fields.iter().any(|field| field == "tools"))
            && let Some(tools) = scope.tools(&self.request.tools)
        {
            params.insert("tools".into(), json!(tools));
        }
        params.retain(|field, _| fields.is_empty() || fields.contains(field));
        Value::Object(params)
    }

    /// Apply a compact patch through the engine's tracked request state.
    pub(crate) fn apply_patch(
        &mut self,
        scope: ChatParamsScope,
        patch: Value,
    ) -> Result<(), HostError> {
        self.apply_native_patch(scope, &Map::new(), patch)
    }

    pub(super) fn finish(self) -> ChatParamsEdits {
        self.edits
    }

    pub(super) fn scalar_params(&self) -> Map<String, Value> {
        let request = &self.request;
        let Value::Object(params) = json!({
            "model": request.model,
            "system": request.system,
            "temperature": request.temperature,
            "top_p": self.top_p,
            "max_output_tokens": request.max_output_tokens,
            "reasoning_effort": request.reasoning.map(ReasoningEffort::as_str),
            "extra": request.headers,
        }) else {
            unreachable!()
        };
        params
    }

    pub(super) fn add_history(&self, scope: ChatParamsScope, params: &mut Map<String, Value>) {
        if let Some(messages) = scope.messages(&self.request.messages) {
            params.insert("messages".into(), json!(messages));
        }
        if let Some(tools) = scope.tools(&self.request.tools) {
            params.insert("tools".into(), json!(tools));
        }
    }

    pub(super) fn apply_native_patch(
        &mut self,
        scope: ChatParamsScope,
        previous: &Map<String, Value>,
        outcome: Value,
    ) -> Result<(), HostError> {
        let Value::Object(mut patch) = outcome else {
            return Err(HostError::InvalidInput(
                "chat.params outcome must be an object".into(),
            ));
        };
        patch.retain(|key, value| previous.get(key) != Some(value));
        if scope
            .messages(&self.request.messages)
            .is_none_or(|messages| same_history(patch.get("messages"), messages))
        {
            patch.remove("messages");
        }
        if scope
            .tools(&self.request.tools)
            .is_none_or(|tools| same_history(patch.get("tools"), tools))
        {
            patch.remove("tools");
        }

        // Decode the whole patch before applying any fields.
        let model = take(&mut patch, "model")?;
        let system = take(&mut patch, "system")?;
        let temperature = take(&mut patch, "temperature")?;
        let top_p = take(&mut patch, "top_p")?;
        let max_output_tokens = take(&mut patch, "max_output_tokens")?;
        let extra = take(&mut patch, "extra")?;
        let reasoning_effort = take::<Option<String>>(&mut patch, "reasoning_effort")?
            .map(|effort| {
                effort
                    .map(|label| {
                        ReasoningEffort::parse(&label).ok_or_else(|| {
                            HostError::InvalidInput(format!(
                                "invalid chat.params reasoning_effort: {label}"
                            ))
                        })
                    })
                    .transpose()
            })
            .transpose()?;
        let messages = take::<Vec<Message>>(&mut patch, "messages")?;
        let tools = take(&mut patch, "tools")?;
        if scope == ChatParamsScope::LastMessage && messages.as_ref().is_some_and(|m| m.len() > 1) {
            return Err(HostError::InvalidInput(
                "last_message patch exceeds one message".into(),
            ));
        }

        self.patch_scalars(ChatParamsScalarPatch {
            model,
            system,
            temperature,
            top_p,
            max_output_tokens,
            reasoning: reasoning_effort,
            headers: extra,
        });
        if let Some(messages) = messages {
            self.replace_messages(scope, messages);
        }
        if let Some(tools) = tools {
            self.replace_tools(tools);
        }
        Ok(())
    }
}

// Native hooks own the JSON view they receive. Compare an echoed array one
// item at a time so dispatch never has to retain a second copy of that view.
fn same_history<T: Serialize>(returned: Option<&Value>, original: &[T]) -> bool {
    returned.and_then(Value::as_array).is_some_and(|items| {
        items.len() == original.len()
            && items
                .iter()
                .zip(original)
                .all(|(value, item)| *value == json!(item))
    })
}

fn take<T: serde::de::DeserializeOwned>(
    patch: &mut Map<String, Value>,
    key: &str,
) -> Result<Option<T>, HostError> {
    patch
        .remove(key)
        .map(|value| {
            T::deserialize(value)
                .map_err(|error| HostError::InvalidInput(format!("chat.params {key}: {error}")))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_history_and_tool_patches_preserve_the_next_rounds_base_buffers() {
        let message = |content: &str| Message::System {
            id: MessageId::new(),
            content: content.to_owned(),
        };
        let original = vec![message("prefix"), message("last")];
        let tools = vec![ToolSchema {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
        }];
        let mut request = crate::core::kernel::request::request_with_messages(
            "system",
            tools,
            &hya_native_v3_wire::domain::ModelRef::new("test/model"),
            original.clone(),
            None,
        );
        let tools_ptr = request.tools.as_ptr();
        let messages_ptr = request.messages.as_ptr();
        let mut state = ChatParamsState::new(&mut request);
        state.replace_messages(ChatParamsScope::LastMessage, vec![]);
        state.replace_messages(ChatParamsScope::LastMessage, vec![message("tail patch")]);
        state.replace_messages(ChatParamsScope::FullHistory, vec![message("full patch")]);
        state.replace_messages(ChatParamsScope::LastMessage, vec![message("final patch")]);
        state.replace_tools(vec![]);
        state.replace_tools(vec![]);
        let mut edits = state.finish();
        assert_eq!(request.messages.len(), 1);
        assert!(
            matches!(&request.messages[0], Message::System { content, .. } if content == "final patch")
        );
        assert!(request.tools.is_empty());
        assert_eq!(
            edits.tools.take().as_ref().map(|tools| tools.as_ptr()),
            Some(tools_ptr)
        );
        let restored = edits.restore_messages(request.messages);
        assert_eq!(json!(restored), json!(original));
        assert_eq!(restored.as_ptr(), messages_ptr);
    }
}
