//! Read session metadata and projected text without starting a session service.
use hya_domain::domain::ToolPartState;
use hya_domain::domain::projection::{MessageProjection, PartProjection};
use serde_json::Value;

use crate::engine::SHELL_NOTE;

pub(super) const TEMP_CHAT: &str = "tempChat";
pub fn is_temp_chat(meta: Option<&Value>) -> bool {
    meta.and_then(|m| m.get(TEMP_CHAT)) == Some(&Value::Bool(true))
}

pub fn message_text(parts: &[PartProjection]) -> String {
    parts
        .iter()
        .filter_map(|p| match p {
            PartProjection::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// What the user typed for the prompt that `messages` starts with: its text, or
/// `!` and the command. Empty for a `!` command that stopped before its call.
pub fn typed_prompt(messages: &[MessageProjection]) -> String {
    let text = messages
        .first()
        .map(|m| message_text(&m.parts))
        .unwrap_or_default();
    if text != SHELL_NOTE {
        return text;
    }
    let reply = messages.get(1).map_or(&[][..], |m| &m.parts);
    reply
        .iter()
        .find_map(|p| match p {
            PartProjection::Tool {
                state:
                    ToolPartState::Pending { input }
                    | ToolPartState::Running { input }
                    | ToolPartState::Completed { input, .. }
                    | ToolPartState::Error { input, .. },
                ..
            } => input.get("command")?.as_str(),
            _ => None,
        })
        .map(|command| format!("!{command}"))
        .unwrap_or_default()
}
