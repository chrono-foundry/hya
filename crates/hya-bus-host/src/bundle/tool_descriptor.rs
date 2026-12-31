//! Decode prepared tool metadata without opening a runtime or a shared library.

use crate::tool::ToolPermission;
use hya_domain::domain::{
    bundle::{Bundle, PreparedResource},
    effects::EffectSelector,
    tool_contract::ToolContract,
};
use serde::Deserialize;
use serde_json::Value;

/// Resolve a single tool or its named entry in a multi-tool descriptor.
pub fn tool_descriptor_value(resource: &PreparedResource) -> Result<Value, String> {
    let path = &resource.source_path;
    let mut value: Value = if path.ends_with(".json") {
        serde_json::from_slice(resource.content.as_bytes()).map_err(|e| format!("{path}: {e}"))?
    } else {
        serde_norway::from_str(&resource.content).map_err(|e| format!("{path}: {e}"))?
    };
    if let Some(tools) = value.get_mut("tools") {
        return tools
            .as_array_mut()
            .and_then(|t| {
                t.iter_mut()
                    .find(|v| v.get("name").and_then(Value::as_str) == Some(&resource.local_id))
            })
            .map(Value::take)
            .ok_or_else(|| format!("{path}: no entry for `{}`", resource.local_id));
    }
    Ok(value)
}

/// Decode the descriptor of every tool of `bundle`, in the order of `bundle.tools()`.
pub fn tool_descriptor_values(bundle: &Bundle) -> Result<Vec<Value>, String> {
    let id = &bundle.identity().id;
    bundle
        .tools()
        .iter()
        .map(|r| tool_descriptor_value(r).map_err(|e| format!("{id}: {e}")))
        .collect()
}

/// Read the alias names declared by a tool descriptor in a prepared bundle.
pub fn tool_descriptor_aliases(resource: &PreparedResource) -> Result<Vec<String>, String> {
    let path = resource.source_path.as_str();
    if !(path.ends_with(".json") || path.ends_with(".yaml") || path.ends_with(".yml")) {
        return Ok(Vec::new());
    }
    let val = tool_descriptor_value(resource)?;
    Ok(extract_descriptor_aliases(&val))
}

pub(crate) fn extract_descriptor_aliases(value: &Value) -> Vec<String> {
    let Some(arr) = value.get("aliases").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            item.as_str()
                .or_else(|| item.get("name").and_then(Value::as_str))
                .map(str::to_owned)
        })
        .collect()
}

/// What the descriptor of a process tool tells the kernel.
#[derive(Debug, Default, Deserialize, PartialEq)]
pub struct ToolDeclaration {
    pub effects: Option<EffectSelector>,
    pub contract: Option<ToolContract>,
    permission: Option<String>,
}

impl ToolDeclaration {
    /// A process tool asks as a plain tool, unless it runs shell commands.
    #[must_use]
    pub fn permission(&self) -> ToolPermission {
        match self.permission.as_deref() {
            Some("command") => ToolPermission::Command,
            _ => ToolPermission::Tool,
        }
    }
}

/// Read what a tool descriptor in a prepared bundle declares.
pub fn tool_declaration(resource: &PreparedResource) -> Result<ToolDeclaration, String> {
    let path = resource.source_path.as_str();
    if !(path.ends_with(".json") || path.ends_with(".yaml") || path.ends_with(".yml")) {
        return Ok(ToolDeclaration::default());
    }
    serde_json::from_value(tool_descriptor_value(resource)?).map_err(|e| format!("{path}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hya_domain::domain::{effects::EffectClass, tool_contract::TargetAction};

    fn resource(path: &str, content: &str) -> PreparedResource {
        PreparedResource {
            local_id: "read".into(),
            stable_id: "example/read".into(),
            source_path: path.into(),
            content: content.into(),
            digest: String::new(),
            binary_base64: None,
            aliases: Vec::new(),
            overrides: None,
        }
    }

    #[test]
    fn process_and_native_descriptors_declare_the_same() -> Result<(), String> {
        let json = resource(
            "read.json",
            r#"{"name":"read","permission":"command","effects":{"effect_class":"read_only"},
                "contract":{"target":{"source":{"fields":["path"]},"action":"read"}}}"#,
        );
        let yaml = resource(
            "tools.yaml",
            "tools:\n  - name: write\n  - name: read\n    permission: command\n    effects: {effect_class: read_only}\n    contract: {target: {source: {fields: [path]}, action: read}}\n",
        );
        let read = tool_declaration(&json)?;
        let effects = read.effects.as_ref().ok_or("missing read effects")?;
        assert_eq!(effects.effect_class, EffectClass::ReadOnly);
        let action = read.contract.as_ref().and_then(ToolContract::action);
        assert_eq!(action, Some(TargetAction::Read));
        assert_eq!(read.permission(), ToolPermission::Command);
        assert_eq!(tool_declaration(&yaml)?, read);
        assert_eq!(
            tool_declaration(&resource("tool.ts", "export default {}")),
            Ok(ToolDeclaration::default())
        );
        assert!(tool_declaration(&resource("tools.yml", "tools: []")).is_err());
        assert!(tool_declaration(&resource("bad.json", r#"{"effects":{}}"#)).is_err());
        let json_aliases = resource(
            "read.json",
            r#"{"name":"read","aliases":["r",{"name":"inspect","visibility":"hidden"}]}"#,
        );
        assert_eq!(
            tool_descriptor_aliases(&json_aliases)?,
            vec!["r".to_owned(), "inspect".to_owned()]
        );
        let yaml_aliases = resource(
            "tools.yaml",
            "tools:\n  - name: read\n    aliases:\n      - name: cat\n",
        );
        assert_eq!(
            tool_descriptor_aliases(&yaml_aliases)?,
            vec!["cat".to_owned()]
        );
        Ok(())
    }
}
