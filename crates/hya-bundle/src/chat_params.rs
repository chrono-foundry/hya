//! History scope of a chat-params hook.

use hya_native_v3_wire::domain::{Message, ToolSchema};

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
