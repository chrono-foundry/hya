//! Scope metadata stored in the existing prepared chat.params hook descriptor.

use hya_proto::{Message, ToolSchema};

use crate::{Bundle, BundleError};

/// History exposed to a chat-params hook.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatParamsScope {
    /// Parameters without conversation messages or tool schemas.
    #[default]
    ParamsOnly,
    /// Parameters and at most the last conversation message.
    LastMessage,
    /// Parameters, all messages, and all tool schemas.
    FullHistory,
}

impl ChatParamsScope {
    /// Borrow only the messages visible to this scope.
    pub fn messages(self, messages: &[Message]) -> Option<&[Message]> {
        match self {
            Self::ParamsOnly => None,
            Self::LastMessage => Some(messages.last().map_or(&[], std::slice::from_ref)),
            Self::FullHistory => Some(messages),
        }
    }

    /// Borrow the tool schemas for a full-history hook.
    pub fn tools(self, tools: &[ToolSchema]) -> Option<&[ToolSchema]> {
        (self == Self::FullHistory).then_some(tools)
    }

    /// Replace the messages visible to the hook. The caller validates scope and length.
    pub fn replace_messages(self, messages: &mut Vec<Message>, replacement: Vec<Message>) {
        match self {
            Self::ParamsOnly => {}
            Self::LastMessage => {
                let start = messages.len().saturating_sub(1);
                messages.splice(start.., replacement);
            }
            Self::FullHistory => *messages = replacement,
        }
    }
}

#[derive(serde::Deserialize)]
struct HookDescriptor {
    #[serde(default)]
    chat_params_scope: Option<ChatParamsScope>,
}

/// Read scope metadata from a prepared native bundle's `chat.params` descriptor.
///
/// # Errors
/// Returns a manifest error if the declared scope or descriptor is malformed.
pub fn native_chat_params_scope(bundle: &Bundle) -> Result<ChatParamsScope, BundleError> {
    let Some(hook) = bundle
        .hooks()
        .iter()
        .find(|hook| hook.local_id == "chat.params")
    else {
        return Ok(ChatParamsScope::default());
    };
    let descriptor: HookDescriptor = if hook.source_path.ends_with(".json") {
        serde_json::from_str(&hook.content).map_err(|error| error.to_string())
    } else if hook.source_path.ends_with(".yaml") || hook.source_path.ends_with(".yml") {
        serde_norway::from_str(&hook.content).map_err(|error| error.to_string())
    } else {
        return Ok(ChatParamsScope::default());
    }
    .map_err(|error| BundleError::InvalidManifest {
        source_name: bundle.identity().id.clone(),
        detail: format!("hook descriptor `{}`: {error}", hook.source_path),
    })?;
    Ok(descriptor.chat_params_scope.unwrap_or_default())
}
