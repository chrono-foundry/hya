//! TypeScript declarations of tools, as Code Mode scripts call them:
//! `tools.<identifier>(args)` with the argument object typed from the tool's
//! JSON Schema. The declarations document; nothing type-checks against them.

use std::fmt::Write as _;

use hya_native_v3_wire::domain::ToolSchema;
use serde_json::{Map, Value};

/// Nested `$ref`s resolved before a type collapses to `any`.
const MAX_REF_DEPTH: usize = 4;

/// The JavaScript identifier of a tool on the `tools` object: tool names use
/// `[A-Za-z0-9_-]`, so `-` and a leading digit become `_`.
#[must_use]
pub fn identifier(name: &str) -> String {
    name.char_indices()
        .map(|(index, ch)| {
            let valid = ch.is_ascii_alphabetic()
                || ch == '_'
                || ch == '$'
                || (index > 0 && ch.is_ascii_digit());
            if valid { ch } else { '_' }
        })
        .collect()
}

/// `identifier(args: {...}): Promise<...>;`, property descriptions as JSDoc.
#[must_use]
pub fn signature(schema: &ToolSchema) -> String {
    let render = Render {
        root: &schema.input_schema,
    };
    let args = render.ty(&schema.input_schema, 0, 0);
    let output = schema.output_schema.as_ref().map_or_else(
        || "any".to_owned(),
        |output| Render { root: output }.ty(output, 0, 0),
    );
    format!(
        "{}(args: {args}): Promise<{output}>;",
        identifier(schema.name.as_str())
    )
}

/// [`signature`] behind the tool description as a JSDoc block.
#[must_use]
pub fn declaration(schema: &ToolSchema) -> String {
    format!("{}{}", doc(&schema.description, ""), signature(schema))
}

fn doc(text: &str, indent: &str) -> String {
    let text = text.trim().replace("*/", "*\\/");
    if text.is_empty() {
        String::new()
    } else if !text.contains('\n') {
        format!("{indent}/** {text} */\n")
    } else {
        let mut out = format!("{indent}/**\n");
        for line in text.lines() {
            let _ = writeln!(
                out,
                "{indent} *{}{line}",
                if line.is_empty() { "" } else { " " }
            );
        }
        let _ = writeln!(out, "{indent} */");
        out
    }
}

struct Render<'a> {
    root: &'a Value,
}

impl Render<'_> {
    fn ty(&self, schema: &Value, indent: usize, refs: usize) -> String {
        let Value::Object(schema) = schema else {
            return if schema == &Value::Bool(false) {
                "never".into()
            } else {
                "any".into()
            };
        };
        if let Some(target) = schema.get("$ref").and_then(Value::as_str) {
            return match self.resolve(target) {
                Some(target) if refs < MAX_REF_DEPTH => self.ty(target, indent, refs + 1),
                _ => "any".into(),
            };
        }
        if let Some(constant) = schema.get("const") {
            return constant.to_string();
        }
        if let Some(Value::Array(values)) = schema.get("enum") {
            return union(values.iter().map(Value::to_string));
        }
        for (key, join) in [("oneOf", " | "), ("anyOf", " | "), ("allOf", " & ")] {
            if let Some(Value::Array(variants)) = schema.get(key) {
                let parts = variants
                    .iter()
                    .map(|variant| self.ty(variant, indent, refs))
                    .collect::<Vec<_>>();
                return dedup_join(parts, join);
            }
        }
        match schema.get("type") {
            Some(Value::String(kind)) => self.typed(kind, schema, indent, refs),
            Some(Value::Array(kinds)) => union(
                kinds
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|kind| self.typed(kind, schema, indent, refs)),
            ),
            _ if schema.contains_key("properties") => self.object(schema, indent, refs),
            _ => "any".into(),
        }
    }

    fn typed(&self, kind: &str, schema: &Map<String, Value>, indent: usize, refs: usize) -> String {
        match kind {
            "string" => "string".into(),
            "number" | "integer" => "number".into(),
            "boolean" => "boolean".into(),
            "null" => "null".into(),
            "array" => match schema.get("items") {
                Some(Value::Array(items)) => format!(
                    "[{}]",
                    items
                        .iter()
                        .map(|item| self.ty(item, indent, refs))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                Some(items) => {
                    let item = self.ty(items, indent, refs);
                    if item.contains(['|', '&']) && !item.starts_with('{') {
                        format!("({item})[]")
                    } else {
                        format!("{item}[]")
                    }
                }
                None => "any[]".into(),
            },
            "object" => self.object(schema, indent, refs),
            _ => "any".into(),
        }
    }

    fn object(&self, schema: &Map<String, Value>, indent: usize, refs: usize) -> String {
        let properties = schema.get("properties").and_then(Value::as_object);
        let extra = schema.get("additionalProperties");
        let Some(properties) = properties.filter(|properties| !properties.is_empty()) else {
            return match extra {
                Some(Value::Bool(false)) => "{}".into(),
                Some(extra @ Value::Object(_)) => {
                    format!("Record<string, {}>", self.ty(extra, indent, refs))
                }
                _ => "Record<string, any>".into(),
            };
        };
        let required = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|required| {
                required
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let inner = "  ".repeat(indent + 1);
        let mut out = String::from("{\n");
        for (name, property) in properties {
            if let Some(description) = property.get("description").and_then(Value::as_str) {
                out.push_str(&doc(description, &inner));
            }
            let key = if identifier(name) == *name {
                name.clone()
            } else {
                Value::String(name.clone()).to_string()
            };
            let optional = if required.contains(&name.as_str()) {
                ""
            } else {
                "?"
            };
            let _ = writeln!(
                out,
                "{inner}{key}{optional}: {};",
                self.ty(property, indent + 1, refs)
            );
        }
        if let Some(extra @ Value::Object(_)) = extra {
            let _ = writeln!(
                out,
                "{inner}[key: string]: {};",
                self.ty(extra, indent + 1, refs)
            );
        }
        out.push_str(&"  ".repeat(indent));
        out.push('}');
        out
    }

    fn resolve(&self, target: &str) -> Option<&Value> {
        let path = target.strip_prefix("#/")?;
        path.split('/').try_fold(self.root, |value, segment| {
            value.get(segment.replace("~1", "/").replace("~0", "~"))
        })
    }
}

fn union(parts: impl Iterator<Item = String>) -> String {
    dedup_join(parts.collect(), " | ")
}

fn dedup_join(mut parts: Vec<String>, join: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    parts.retain(|part| seen.insert(part.clone()));
    match parts.len() {
        0 => "never".into(),
        _ => parts.join(join),
    }
}

#[cfg(test)]
mod tests {
    use hya_native_v3_wire::domain::ToolName;
    use serde_json::json;

    use super::*;

    fn tool(name: &str, description: &str, input_schema: Value) -> ToolSchema {
        ToolSchema {
            name: ToolName::new(name),
            description: description.into(),
            input_schema,
            output_schema: None,
        }
    }

    #[test]
    fn identifiers_replace_characters_javascript_rejects() {
        assert_eq!(
            identifier("mcp__dev-radius__get_x"),
            "mcp__dev_radius__get_x"
        );
        assert_eq!(identifier("9lives"), "_lives");
    }

    #[test]
    fn renders_schemas_as_typescript() {
        let schema = tool(
            "mcp__srv__find-items",
            "Find items.\n\nSecond paragraph with */ inside.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search text"},
                    "mode": {"enum": ["fast", "deep"]},
                    "limit": {"type": ["integer", "null"]},
                    "tags": {"type": "array", "items": {"anyOf": [{"type": "string"}, {"type": "number"}]}},
                    "filter": {"$ref": "#/$defs/filter"},
                    "pair": {"type": "array", "items": [{"type": "string"}, {"const": 1}]},
                    "meta": {"type": "object", "additionalProperties": {"type": "boolean"}},
                    "content-type": {"type": "string"}
                },
                "required": ["query"],
                "$defs": {"filter": {"type": "object", "properties": {"field": {"type": "string"}}, "required": ["field"]}}
            }),
        );
        assert_eq!(
            declaration(&schema),
            r#"/**
 * Find items.
 *
 * Second paragraph with *\/ inside.
 */
mcp__srv__find_items(args: {
  /** Search text */
  query: string;
  mode?: "fast" | "deep";
  limit?: number | null;
  tags?: (string | number)[];
  filter?: {
    field: string;
  };
  pair?: [string, 1];
  meta?: Record<string, boolean>;
  "content-type"?: string;
}): Promise<any>;"#
        );
    }

    #[test]
    fn empty_arguments_and_recursive_refs_stay_finite() {
        assert_eq!(
            signature(&tool(
                "ping",
                "",
                json!({"type": "object", "properties": {}, "additionalProperties": false})
            )),
            "ping(args: {}): Promise<any>;"
        );
        let recursive = tool(
            "tree",
            "",
            json!({"type": "object", "properties": {"node": {"$ref": "#"}}}),
        );
        let rendered = signature(&recursive);
        assert!(rendered.contains("node?: any;"), "{rendered}");
    }
}
