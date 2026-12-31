//! The tools that the kernel runs itself.
use crate::tool::{ToolError, tool::obj_schema};
use hya_domain::domain::ToolSchema;
pub use hya_domain::domain::context::TODO_TOOL as TODO;
use serde_json::{Value, json};

pub const REWRITE: &str = "rewrite";

/// Their schemas, in the order the model sees them.
pub fn kernel_tools() -> Vec<ToolSchema> {
    vec![rewrite_schema(), todo_schema()]
}
pub fn rewrite_schema() -> ToolSchema {
    obj_schema(
        REWRITE,
        "Fold earlier steps before this call behind a compaction marker while keeping prior user messages, your todo list, and your summary (as your own text, not an observation).",
        json!({"summary": {"type": "string", "description": "What a later step needs to resume"}}),
        &["summary"],
    )
}
pub fn todo_schema() -> ToolSchema {
    let id = json!({"type": "string", "description": "Item id from the todo list"});
    let content = json!({"type": "string", "pattern": r"\S"});
    let status =
        json!({"type": "string", "enum": ["pending", "in_progress", "blocked", "completed"]});
    let mut schema = obj_schema(
        TODO,
        "Record checkable completion criteria (observable end states, e.g. \"report.json exists and validates\") and verified facts needed after earlier context is folded. Survives rewrites verbatim. Update statuses as they change and leave accurate items as written. Add takes content and optional status (pending by default). Edit and status take id and content, status, or both. Remove takes id. Operations apply atomically in order and return the full list with ids; pass empty ops to read it. Examples: {\"ops\":[{\"op\":\"add\",\"content\":\"report.json exists and validates\"}]}, {\"ops\":[{\"op\":\"status\",\"id\":\"#1\",\"status\":\"completed\"}]}, {\"ops\":[{\"op\":\"remove\",\"id\":\"#1\"}]}.",
        json!({"ops": {"type": "array", "items": {"type": "object", "oneOf": [{"properties": {"op": {"const": "add"}, "content": content, "status": status}, "required": ["op", "content"], "additionalProperties": false}, {"properties": {"op": {"enum": ["edit", "status"]}, "id": id, "content": content, "status": status}, "required": ["op", "id"], "anyOf": [{"required": ["content"]}, {"required": ["status"]}], "additionalProperties": false}, {"properties": {"op": {"const": "remove"}, "id": id}, "required": ["op", "id"], "additionalProperties": false}]}}}),
        &["ops"],
    );
    schema.input_schema["additionalProperties"] = json!(false);
    schema
}

pub fn check_rewrite_input(input: &Value) -> Result<(), ToolError> {
    if !matches!(input.get("summary"), Some(Value::String(_))) {
        return Err(ToolError::Input(
            "`summary` is required and must be a string".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn rewrite_requires_a_summary() {
        assert!(check_rewrite_input(&json!({"summary": "done"})).is_ok());
        assert!(check_rewrite_input(&json!({})).is_err());
    }
}
