//! MCP tools wire shapes; the JSON-RPC frames are [`crate::plugin::protocol`]'s.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One tool advertised by `tools/list` (MCP camelCase on the wire).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInfo {
    /// Server-local tool name (not yet namespaced for the model).
    pub name: String,
    /// Model-facing description; may be empty.
    #[serde(default)]
    pub description: String,
    /// JSON Schema for arguments; must be `type: "object"` to register as a tool.
    pub input_schema: Value,
    /// Behavior hints advertised by the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
}

/// MCP hints for a tool's behavior. Missing hints grant no concurrency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    /// Whether the server promises the tool leaves its environment unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
}

impl ToolInfo {
    pub(crate) fn effect_selector(&self) -> Option<crate::tool::effects::EffectSelector> {
        use crate::tool::effects::{EffectClass, EffectSelector};

        (self.annotations.as_ref()?.read_only_hint == Some(true)).then(|| EffectSelector {
            effect_class: EffectClass::ReadOnly,
            exclusivity: None,
            read_set: Vec::new(),
            write_set: Vec::new(),
        })
    }
}

/// Result body of `tools/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolsListResult {
    /// Tools published by the server.
    pub tools: Vec<ToolInfo>,
}

/// Result body of `tools/call` (MCP camelCase `isError`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallResult {
    /// Content array or other MCP content value returned by the tool.
    pub content: Value,
    /// When true, the bridge surfaces a tool error instead of success output.
    #[serde(default)]
    pub is_error: bool,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_true_read_only_hint_declares_read_only_effects() {
        for (hint, read_only) in [
            (serde_json::json!(true), true),
            (serde_json::json!(false), false),
            (Value::Null, false),
        ] {
            let tool: ToolInfo = serde_json::from_value(serde_json::json!({
                "name": "inspect",
                "inputSchema": {"type": "object"},
                "annotations": {"readOnlyHint": hint, "openWorldHint": true},
            }))
            .unwrap();
            assert_eq!(tool.effect_selector().is_some(), read_only);
        }
    }

    #[test]
    fn tools_list_round_trips_mcp_shape() {
        let result = ToolsListResult {
            tools: vec![ToolInfo {
                annotations: None,
                name: "ping".to_string(),
                description: "Ping".to_string(),
                input_schema: json!({ "type": "object", "properties": {} }),
            }],
        };

        let encoded = serde_json::to_string(&result).expect("serialize tools list");
        assert!(encoded.contains("inputSchema"));
        let decoded: ToolsListResult = serde_json::from_str(&encoded).expect("decode tools list");
        assert_eq!(decoded, result);
    }
}
