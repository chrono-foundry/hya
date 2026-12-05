use crate::tool::tool::obj_schema;
use crate::tool::{Tool, ToolCtx, ToolError};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::ToolSchema;
use serde_json::{Value, json};

/// Removes everything before its own call from the Context. The kernel loop
/// intercepts calls by name; this type only advertises the schema.
pub(super) struct Rewrite;

/// Check a `rewrite` call's input: `summary` must be a string.
pub(in crate::core_kernel::kernel) fn check(input: &Value) -> Result<(), ToolError> {
    match input.get("summary") {
        Some(Value::String(_)) => Ok(()),
        _ => Err(ToolError::Input(
            "`summary` is required and must be a string".to_string(),
        )),
    }
}

impl Tool for Rewrite {
    fn name(&self) -> &str {
        super::REWRITE
    }

    fn schema(&self) -> ToolSchema {
        obj_schema(
            super::REWRITE,
            "Fold earlier steps before this call behind a compaction marker while keeping prior user messages, your todo list, and your summary (as your own text, not an observation).",
            json!({"summary": {"type": "string", "description": "What a later step needs to resume: what changed, what was verified and how, what failed and any established cause, and what remains open"}}),
            &["summary"],
        )
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCtx,
        _input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            Err(ToolError::Other(
                "rewrite runs only inside the kernel loop".to_string(),
            ))
        })
    }
}
