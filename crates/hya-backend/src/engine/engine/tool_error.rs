use crate::tool::ToolError;
use serde_json::{Value, json};

pub(super) fn tool_error_value(e: &ToolError) -> Value {
    let kind = match e {
        ToolError::Coded { code, message } => return tool_error_message_value(code, message),
        ToolError::Input(_) => "input",
        ToolError::Permission(_) => "permission",
        ToolError::Io(_) => "io",
        ToolError::Json(_) => "json",
        ToolError::Cancelled => "cancelled",
        ToolError::Overloaded(_) => "overloaded",
        ToolError::UnknownAgentId { .. } => "unknown_agent_id",
        ToolError::AgentSpawnNotAllowed { .. } => "agent_spawn_not_allowed",
        ToolError::UnsupportedInlineAgentField { .. } => "unsupported_inline_agent_field",
        ToolError::Other(_) => "unknown",
    };
    tool_error_message_value(kind, &e.to_string())
}

pub(super) fn tool_error_message_value(kind: &str, message: &str) -> Value {
    json!({ "error": { "type": kind, "message": message } })
}
