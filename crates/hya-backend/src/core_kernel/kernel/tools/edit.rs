//! Standard `edit` tool for `hya-core`.
//!
//! Performs exact unique literal-text replacement with
//! [`crate::tool::PermissionPlane`], [`crate::tool::ProjectScope`], `local://`
//! handle support, and coding diff output capping (`CodingWithDiff`). Contains
//! zero hashline, `channel://`, LSP, or formatter logic.

use std::path::PathBuf;

use super::literal_span::{UniqueSpanError, find_unique_span};
use crate::core_kernel::output_cap::cap_tool_output_with_policy;
use crate::tool::handle::{HandleError, HandleRef, SchemeRegistry};
use crate::tool::path::display_path;
use crate::tool::{Action, Resource, Tool, ToolCtx, ToolError, ToolResultPolicy};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::ToolSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    assert_external_directory, check_cancel, closed_obj_schema, map_handle_error, relative_title,
};

pub(super) struct Edit;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    old: String,
    new: String,
}

impl Tool for Edit {
    fn name(&self) -> &str {
        "edit"
    }

    fn schema(&self) -> ToolSchema {
        closed_obj_schema(
            "edit",
            "Replace the one exact occurrence of `old` in a file (or `local://` handle) with `new`.",
            json!({
                "path": {"type": "string", "description": "File path (relative to the working directory or absolute) or `local://<name>` handle"},
                "old": {"type": "string", "description": "Exact text to replace; must occur exactly once (include enough surrounding lines to make it unique)"},
                "new": {"type": "string", "description": "Replacement text"},
            }),
            &["path", "old", "new"],
        )
    }

    fn result_policy(&self) -> ToolResultPolicy {
        ToolResultPolicy::CodingWithDiff
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            check_cancel(ctx)?;
            let Args { path, old, new } = super::args(input)?;
            if path.is_empty() {
                return Err(ToolError::Input(
                    "edit requires a non-empty `path` string".to_string(),
                ));
            }
            if old == new {
                return Err(ToolError::Input(
                    "`old` and `new` are identical. The file was not changed".into(),
                ));
            }
            if old.is_empty() {
                return Err(ToolError::Input("`old` must be non-empty".into()));
            }

            let (file, is_handle) = resolve_edit_target(ctx, &path)?;
            if !is_handle {
                assert_external_directory(ctx, &file, false).await?;
            }
            check_cancel(ctx)?;
            ctx.permission
                .assert(Action::Edit, Resource::Path(display_path(&file)))
                .await?;
            check_cancel(ctx)?;

            let edit_file = file.clone();
            let edit_path = path.clone();
            let cancel = ctx.cancel.clone();
            let (mut bytes, start_line, old, new) = super::blocking_mutation::spawn(move || {
            let mut text = std::fs::read_to_string(&edit_file)?;
            let span = find_unique_span(&text, &old).map_err(|error| {
                let count = match error {
                    UniqueSpanError::Empty => {
                        return ToolError::Input("`old` must be non-empty".into());
                    }
                    UniqueSpanError::Missing => 0,
                    UniqueSpanError::Multiple { .. } => {
                        let count = text.matches(old.as_str()).count();
                        if count == 1 {
                            return ToolError::Input(format!(
                                "`old` has overlapping matches in {edit_path}; it must occur exactly once"
                            ));
                        }
                        count
                    }
                };
                ToolError::Input(format!(
                    "`old` occurs {count} times in {edit_path}; it must occur exactly once"
                ))
            })?;

            let start_line = text[..span.start].bytes().filter(|&b| b == b'\n').count() + 1;
            text.replace_range(span, &new);
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            std::fs::write(edit_file, &text)?;
            Ok((text.len(), start_line, old, new))
        })
        .await
        .map_err(std::io::Error::other)??;

            let mut post_write_warnings = Vec::new();
            let mut post_write_normalized = false;
            if !is_handle
                && let Some(plane) = &ctx.post_write
                && !plane.is_empty()
            {
                let outcome = crate::tool::tool_host::with_post_write_cancel(
                    &ctx.cancel,
                    plane.normalize(&ctx.workdir, &file),
                )
                .await;
                check_cancel(ctx)?;
                post_write_warnings = outcome.warnings;
                post_write_normalized = true;
                if let Ok(reloaded) = tokio::fs::read_to_string(&file).await {
                    bytes = reloaded.len();
                }
            }

            let title = if is_handle {
                path
            } else {
                relative_title(&file, &ctx.workdir)
            };
            let (patch, additions, deletions) = build_simple_diff(&title, start_line, &old, &new);
            let mut output = format!("Replaced 1 occurrence in {title}.");
            for warning in &post_write_warnings {
                output.push_str("\n\nWarning: ");
                output.push_str(warning);
            }
            let mut metadata = json!({
                "path": display_path(&file),
                "bytes": bytes,
                "diff": patch,
                "filediff": {
                    "file": display_path(&file),
                    "patch": patch,
                    "additions": additions,
                    "deletions": deletions,
                },
            });
            if let Some(map) = metadata.as_object_mut() {
                if is_handle {
                    map.insert("handle".to_string(), Value::String(title.clone()));
                }
                if post_write_normalized {
                    map.insert("postWriteNormalized".to_string(), Value::Bool(true));
                }
                if !post_write_warnings.is_empty() {
                    map.insert("warnings".to_string(), json!(post_write_warnings));
                }
            }
            Ok(cap_tool_output_with_policy(
                json!({
                    "title": title,
                    "output": output,
                    "replaced": 1,
                    "created": false,
                    "metadata": metadata,
                }),
                ToolResultPolicy::CodingWithDiff,
            ))
        })
    }
}

fn resolve_edit_target(ctx: &ToolCtx, requested: &str) -> Result<(PathBuf, bool), ToolError> {
    let Some((scheme, _)) = requested.split_once("://") else {
        return Ok((super::resolve(&ctx.workdir, requested), false));
    };
    if SchemeRegistry::is_internal_scheme(scheme) {
        let reference: HandleRef = requested.parse().map_err(map_handle_error)?;
        let target = ctx
            .handles()
            .write_target(&reference)
            .map_err(map_handle_error)?;
        return Ok((target, true));
    }
    if ctx.handles().has_uri_handler(scheme) {
        return Err(ToolError::Input(format!(
            "{scheme}:// does not support in-place `edit`; use `write` instead"
        )));
    }
    Err(map_handle_error(HandleError::UnknownScheme(
        scheme.to_string(),
    )))
}

fn build_simple_diff(
    title: &str,
    start_line: usize,
    old: &str,
    new: &str,
) -> (String, usize, usize) {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let deletions = old_lines.len().max(usize::from(!old.is_empty()));
    let additions = new_lines.len().max(usize::from(!new.is_empty()));
    let mut patch = format!(
        "--- a/{title}\n+++ b/{title}\n@@ -{start_line},{deletions} +{start_line},{additions} @@\n"
    );
    for line in &old_lines {
        patch.push('-');
        patch.push_str(line);
        patch.push('\n');
    }
    for line in &new_lines {
        patch.push('+');
        patch.push_str(line);
        patch.push('\n');
    }
    (patch, additions, deletions)
}
