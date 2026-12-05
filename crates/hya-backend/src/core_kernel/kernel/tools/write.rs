//! Standard `write` tool for `hya-core`.
//!
//! Creates or overwrites workspace files, `local://` scratch handles, or
//! writable custom URI schemes registered on [`crate::tool::handle::HandleRouter`].
//! Enforces [`crate::tool::PermissionPlane`], [`crate::tool::ProjectScope`], and
//! coding output caps with zero hashline, `channel://`, LSP, or formatter logic.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::PathBuf;

use crate::core_kernel::output_cap::cap_tool_output_with_policy;
use crate::tool::handle::{HandleError, HandleRef, SchemeRegistry, WriteHandleOutcome};
use crate::tool::path::display_path;
use crate::tool::{Action, Resource, Tool, ToolCtx, ToolError, ToolResultPolicy};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::ToolSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    assert_external_directory, check_cancel, closed_obj_schema, map_handle_error, relative_title,
};

pub(super) struct Write;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    content: String,
}

impl Tool for Write {
    fn name(&self) -> &str {
        "write"
    }

    fn schema(&self) -> ToolSchema {
        closed_obj_schema(
            "write",
            concat!(
                "Create or overwrite a file, creating parent directories.\n\n",
                "`path` also accepts `local://<name>` for agent scratch payloads or any registered ",
                "writable custom URI scheme. `artifact://` and `skill://` are read-only."
            ),
            json!({
                "path": {
                    "type": "string",
                    "description": "File path (relative to the working directory or absolute), `local://<name>`, or writable handle URI"
                },
                "content": {
                    "type": "string",
                    "description": "Full new file content"
                },
            }),
            &["path", "content"],
        )
    }

    fn result_policy(&self) -> ToolResultPolicy {
        ToolResultPolicy::Coding
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            check_cancel(ctx)?;
            let Args { path, content } = super::args(input)?;
            if path.is_empty() {
                return Err(ToolError::Input(
                    "write requires a non-empty `path` string".to_string(),
                ));
            }

            // Route URI handles (`local://`, read-only `artifact://`/`skill://`, and
            // dynamic `DynamicUriHandler` schemes) generically through `HandleRouter`.
            if let Some((scheme, _)) = path.split_once("://") {
                let router = ctx.handles();
                if SchemeRegistry::is_internal_scheme(scheme) {
                    let reference: HandleRef = path.parse().map_err(map_handle_error)?;
                    let target = router.write_target(&reference).map_err(map_handle_error)?;
                    check_cancel(ctx)?;
                    ctx.permission
                        .assert(Action::Edit, Resource::Path(display_path(&target)))
                        .await?;
                    check_cancel(ctx)?;
                    let bytes = content.len();
                    let (existed, _) = write_file(target.clone(), content).await?;
                    return Ok(cap_tool_output_with_policy(
                        json!({
                            "title": path,
                            "output": format!("Wrote {bytes} bytes to {path}."),
                            "ok": true,
                            "bytes": bytes,
                            "created": !existed,
                            "metadata": {
                                "path": display_path(&target),
                                "handle": path,
                                "bytes": bytes,
                                "existed": existed,
                                "created": !existed,
                            },
                        }),
                        ToolResultPolicy::Coding,
                    ));
                }

                let Some(handler) = router.uri_handler(scheme) else {
                    return Err(map_handle_error(HandleError::UnknownScheme(
                        scheme.to_string(),
                    )));
                };
                if !handler.writable() {
                    return Err(map_handle_error(HandleError::SchemeNotWritable(
                        scheme.to_string(),
                    )));
                }
                ctx.permission
                    .assert(Action::Edit, Resource::Path(path.clone()))
                    .await?;
                check_cancel(ctx)?;
                return match router.write_uri(ctx.session, &path, &content).await {
                    Ok(WriteHandleOutcome::Handled(reply)) => {
                        let output = reply
                            .get("output")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("Wrote {} bytes to {path}.", content.len()));
                        Ok(cap_tool_output_with_policy(
                            json!({
                                "title": path,
                                "output": output,
                                "ok": true,
                                "bytes": content.len(),
                                "metadata": {
                                    "path": path,
                                    "bytes": content.len(),
                                },
                            }),
                            ToolResultPolicy::Coding,
                        ))
                    }
                    Ok(WriteHandleOutcome::LocalPath(_)) => {
                        unreachable!("checked non-internal scheme")
                    }
                    Err(error) => Err(map_handle_error(error)),
                };
            }

            let resolved = super::resolve(&ctx.workdir, &path);
            assert_external_directory(ctx, &resolved, false).await?;
            check_cancel(ctx)?;
            ctx.permission
                .assert(Action::Edit, Resource::Path(display_path(&resolved)))
                .await?;
            check_cancel(ctx)?;

            let (existed, content) = write_file(resolved.clone(), content).await?;
            let mut final_bytes = content.len();
            let mut final_text: Option<String> = None;
            let mut post_write_warnings = Vec::new();
            let mut post_write_normalized = false;
            if let Some(plane) = &ctx.post_write
                && !plane.is_empty()
            {
                let outcome = crate::tool::tool_host::with_post_write_cancel(
                    &ctx.cancel,
                    plane.normalize(&ctx.workdir, &resolved),
                )
                .await;
                check_cancel(ctx)?;
                post_write_warnings = outcome.warnings;
                post_write_normalized = true;
                if let Ok(reloaded) = tokio::fs::read(&resolved).await {
                    final_bytes = reloaded.len();
                    if let Ok(text) = String::from_utf8(reloaded)
                        && text != content
                    {
                        final_text = Some(text);
                    }
                }
            }
            let title = relative_title(&resolved, &ctx.workdir);
            let mut output = format!("Wrote {final_bytes} bytes to {title}.");
            if let Some(ref on_disk) = final_text {
                output.push_str(
                    "\n\nThe file on disk differs from the content you sent:\n<content>\n",
                );
                output.push_str(on_disk);
                output.push_str("\n</content>");
            }
            for warning in &post_write_warnings {
                output.push_str("\n\nWarning: ");
                output.push_str(warning);
            }
            let mut metadata = json!({
                "path": display_path(&resolved),
                "bytes": final_bytes,
                "existed": existed,
                "created": !existed,
            });
            if let Some(map) = metadata.as_object_mut() {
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
                    "ok": true,
                    "bytes": final_bytes,
                    "created": !existed,
                    "metadata": metadata,
                }),
                ToolResultPolicy::Coding,
            ))
        })
    }
}

/// Return the previous existence flag and the original content for normalization.
async fn write_file(path: PathBuf, content: String) -> Result<(bool, String), ToolError> {
    super::blocking_mutation::spawn(move || {
        match OpenOptions::new().write(true).truncate(true).open(&path) {
            Ok(mut file) => {
                file.write_all(content.as_bytes())?;
                Ok((true, content))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(path, &content)?;
                Ok((false, content))
            }
            Err(error) => Err(error.into()),
        }
    })
    .await
    .map_err(std::io::Error::other)?
}
