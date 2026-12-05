//! The `read` a view without file reading gets while native URI schemes are
//! registered: it forwards only those schemes' URIs to the harness `read`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use crate::tool::{Tool, ToolCtx, ToolError, ToolResultPolicy};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{ToolName, ToolSchema};
use serde_json::{Value, json};

pub(super) struct UriReadTool {
    inner: Arc<dyn Tool>,
    /// Scheme → model-facing description, from the registered handlers.
    schemes: Arc<BTreeMap<String, String>>,
}

impl UriReadTool {
    pub(super) fn new(inner: Arc<dyn Tool>, schemes: Arc<BTreeMap<String, String>>) -> Self {
        Self { inner, schemes }
    }

    fn scheme_list(&self) -> String {
        self.schemes
            .keys()
            .map(|scheme| format!("`{scheme}://`"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl Tool for UriReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn schema(&self) -> ToolSchema {
        let mut description = String::from(
            "Read a URI resource. This agent has no file access: `path` must use one of these schemes.",
        );
        for (scheme, about) in self.schemes.iter() {
            let _ = write!(description, "\n- `{scheme}://`: {about}");
        }
        ToolSchema {
            name: ToolName::new("read"),
            description,
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "path": {
                        "type": "string",
                        "description": format!("A URI with one of {}", self.scheme_list()),
                    }
                },
                "required": ["path"]
            }),
            output_schema: None,
        }
    }

    fn result_policy(&self) -> ToolResultPolicy {
        self.inner.result_policy()
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let path = input
                .get("path")
                .or_else(|| input.get("filePath"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            let registered = path
                .split_once("://")
                .is_some_and(|(scheme, _)| self.schemes.contains_key(scheme));
            if !registered {
                return Err(ToolError::Input(format!(
                    "`{path}` is not a URI this agent can read: its `read` serves only {} and has no \
                 file access",
                    self.scheme_list()
                )));
            }
            self.inner.execute(ctx, json!({ "path": path })).await
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// Returns the path it was asked to read.
    struct Echo;

    impl Tool for Echo {
        fn name(&self) -> &str {
            "read"
        }
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: ToolName::new("read"),
                description: String::new(),
                input_schema: json!({}),
                output_schema: None,
            }
        }
        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolCtx,
            input: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move { Ok(input["path"].clone()) })
        }
    }

    #[tokio::test]
    async fn reads_only_registered_schemes_and_lists_their_descriptions() {
        let tool = UriReadTool::new(
            Arc::new(Echo),
            Arc::new(BTreeMap::from([(
                "channel".into(),
                "team mail history.".into(),
            )])),
        );
        let description = tool.schema().description;
        assert!(description.contains("no file access"), "{description}");
        assert!(
            description.contains("- `channel://`: team mail history."),
            "{description}"
        );
        let ctx = ToolCtx::new(
            std::env::temp_dir(),
            crate::tool::PermissionPlane::new(crate::tool::PermissionRules::default()).0,
            tokio_util::sync::CancellationToken::new(),
        );
        assert_eq!(
            tool.execute(&ctx, json!({"path": " channel://main?last=2 "}))
                .await
                .unwrap(),
            "channel://main?last=2"
        );
        for refused in ["src/lib.rs", "/etc/passwd", "artifact://x", "#DM-1"] {
            let error = tool
                .execute(&ctx, json!({ "path": refused }))
                .await
                .unwrap_err();
            assert!(
                matches!(&error, ToolError::Input(message) if message.contains("`channel://`")),
                "{refused}: {error:?}"
            );
        }
    }
}
