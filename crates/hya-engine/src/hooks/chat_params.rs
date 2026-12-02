//! Scope-selective native chat-params payloads and host-side dispatch.

use hya_proto::{AgentName, Message, MessageId, SessionId};
use hya_provider::{CompletionRequest, ReasoningEffort};
use hya_runtime_abi::HostError;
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
    /// Provider request being prepared.
    pub request: &'a mut CompletionRequest,
    /// Hook-local nucleus sampling parameter. ABI v2 has no provider field for it.
    pub top_p: Option<f32>,
}

/// Host-only dispatcher for process hooks. This is outside the native ABI.
#[async_trait::async_trait]
pub trait ChatParamsHook: Send + Sync {
    /// Apply process hooks to the current request.
    async fn patch_chat_params(&self, context: &ChatParamsContext, state: &mut ChatParamsState<'_>);
}

impl ChatParamsState<'_> {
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

        let request = &mut self.request;
        if let Some(model) = model {
            request.model = model;
        }
        if let Some(system) = system {
            request.system = system;
        }
        request.temperature = temperature.unwrap_or(request.temperature);
        self.top_p = top_p.unwrap_or(self.top_p);
        request.max_output_tokens = max_output_tokens.unwrap_or(request.max_output_tokens);
        request.reasoning = reasoning_effort.unwrap_or(request.reasoning);
        if let Some(extra) = extra {
            request.headers = extra;
        }
        if let Some(messages) = messages {
            scope.replace_messages(&mut request.messages, messages);
        }
        if let Some(tools) = tools {
            request.tools = tools;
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
