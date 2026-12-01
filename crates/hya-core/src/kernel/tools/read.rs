//! Standard `read` tool for `hya-core`.
//!
//! Reads UTF-8 text files, directories, images (PNG, JPEG, GIF, WebP), internal
//! handles (`artifact://`, `skill://`, `local://`), and dynamic custom URI
//! schemes registered on [`hya_tool::handle::HandleRouter`]. Enforces
//! [`hya_tool::PermissionPlane`], [`hya_tool::ProjectScope`], and coding output
//! capping with zero hashline or `channel://` coupling.

use std::fs;
use std::io::Cursor;
use std::path::Path;

use super::media::{max_image_attachment_bytes, sniff_image_mime};
use crate::output_cap::{
    cap_tool_output_with_policy, json_char_len, serialized_string_len,
    serialized_string_len_bounded, serialized_string_len_within,
};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hya_proto::ToolSchema;
use hya_tool::handle::HandleError;
use hya_tool::path::display_path;
use hya_tool::{Action, Resource, Tool, ToolCtx, ToolError, ToolResultPolicy};
use image::{ImageFormat, ImageReader};
use memchr::memchr_iter;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{
    MAX_CODING_OUTPUT_BYTES, assert_external_directory, check_cancel, closed_obj_schema,
    map_handle_error, relative_title,
};

const DEFAULT_DIRECTORY_LIMIT: usize = 200;

pub(super) struct Read;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for Read {
    fn name(&self) -> &str {
        "read"
    }

    fn schema(&self) -> ToolSchema {
        closed_obj_schema(
            "read",
            concat!(
                "Read a UTF-8 text file, directory listing, or image (PNG, JPEG, GIF, WebP). ",
                "An image, when it is attached, is shown to you in the next step only; read it again to see it again.\n\n",
                "`path` also accepts a handle URI: `artifact://<id>`, `skill://<name>`, `local://<path>`, ",
                "or any registered custom URI scheme. Internal handles accept one projection: ",
                "`?lines=N`, `?lines=N-M`, `?head=N`, `?tail=N`, `?grep=<pattern>`, or `?q=<.dotted.path>`."
            ),
            json!({
                "path": {
                    "type": "string",
                    "description": "File or directory path (relative to the working directory or absolute) or handle URI"
                },
                "offset": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional 1-based starting line number (or entry number for directories)"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional maximum number of lines (or directory entries) to return"
                }
            }),
            &["path"],
        )
    }

    fn result_policy(&self) -> ToolResultPolicy {
        ToolResultPolicy::Coding
    }

    async fn execute(&self, ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
        check_cancel(ctx)?;
        reject_null_fields(&input)?;
        let Args {
            path,
            offset,
            limit,
        } = super::args(input)?;
        if path.is_empty() {
            return Err(ToolError::Input(
                "read requires a non-empty `path` string".to_string(),
            ));
        }
        if offset == Some(0) {
            return Err(ToolError::Input(
                "offset must be a positive 1-based integer".to_string(),
            ));
        }
        if limit == Some(0) {
            return Err(ToolError::Input(
                "limit must be a positive integer".to_string(),
            ));
        }

        // Route internal (`artifact://`, `skill://`, `local://`) and dynamic
        // `UriSchemaHandler` URIs generically through `HandleRouter`.
        match ctx.handles().resolve_uri(ctx.session, &path).await {
            Ok(resolved) => {
                check_cancel(ctx)?;
                ctx.permission
                    .assert(Action::Read, Resource::Path(path.clone()))
                    .await?;
                check_cancel(ctx)?;
                return format_text_result(&path, &path, &resolved.body, offset, limit);
            }
            Err(HandleError::NotAHandle(_)) => {}
            Err(error) => return Err(map_handle_error(error)),
        }

        let resolved = super::resolve(&ctx.workdir, &path);
        assert_external_directory(ctx, &resolved, false).await?;
        check_cancel(ctx)?;
        ctx.permission
            .assert(Action::Read, Resource::Path(display_path(&resolved)))
            .await?;
        check_cancel(ctx)?;

        let title = relative_title(&resolved, &ctx.workdir);
        let cancel = ctx.cancel.clone();
        let result = tokio::task::spawn_blocking(move || {
            read_path(&resolved, &title, offset, limit, &cancel)
        })
        .await
        .map_err(std::io::Error::other)?;
        check_cancel(ctx)?;
        result
    }
}

fn read_path(
    path: &Path,
    title: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    cancel: &CancellationToken,
) -> Result<Value, ToolError> {
    if fs::metadata(path)?.is_dir() {
        return read_directory(path, title, offset, limit, cancel);
    }

    let bytes = fs::read(path)?;
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    if let Some(mime) = sniff_image_mime(&bytes)
        && let Some(format) = ImageFormat::from_mime_type(mime)
    {
        let limit = max_image_attachment_bytes(mime);
        let size = bytes.len();
        if size > limit {
            return Ok(cap_tool_output_with_policy(
                json!({
                    "title": title,
                    "output": format!(
                        "Image file ({mime}, {size} bytes). It is larger than the limit of {limit} \
                         bytes for an image in a tool result, so it is not attached. Downscale or \
                         crop it with a program and read the smaller file."
                    ),
                    "metadata": {
                        "path": display_path(path),
                        "truncated": false,
                    },
                }),
                ToolResultPolicy::Coding,
            ));
        }
        if let Err(err) = ImageReader::with_format(Cursor::new(&bytes), format).decode() {
            return Ok(cap_tool_output_with_policy(
                json!({
                    "title": title,
                    "output": format!(
                        "Image file ({mime}, {size} bytes). It does not decode as {mime} ({err}), \
                         so it is not attached. The file may be malformed or incomplete. \
                         Check the program that wrote it."
                    ),
                    "metadata": {
                        "path": display_path(path),
                        "truncated": false,
                    },
                }),
                ToolResultPolicy::Coding,
            ));
        }
        return Ok(cap_tool_output_with_policy(
            json!({
                "title": title,
                "output": format!("Image file ({mime}, {size} bytes)."),
                "metadata": {
                    "path": display_path(path),
                    "truncated": false,
                },
                "attachments": [{
                    "type": "file",
                    "mime": mime,
                    "url": format!("data:{mime};base64,{}", STANDARD.encode(&bytes)),
                }],
            }),
            ToolResultPolicy::Coding,
        ));
    }

    let content = std::str::from_utf8(&bytes).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )
    })?;
    format_text_result(title, &display_path(path), content, offset, limit)
}

fn reject_null_fields(input: &Value) -> Result<(), ToolError> {
    let Some(object) = input.as_object() else {
        return Ok(());
    };
    for field in ["offset", "limit"] {
        if object.get(field).is_some_and(Value::is_null) {
            return Err(ToolError::Input(format!("{field} must not be null")));
        }
    }
    Ok(())
}

fn read_directory(
    dir: &Path,
    title: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    cancel: &CancellationToken,
) -> Result<Value, ToolError> {
    let mut entries = Vec::new();
    for (i, entry) in fs::read_dir(dir)?.enumerate() {
        if i % 256 == 0 && cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let entry = entry?;
        let mut name = entry
            .file_name()
            .into_string()
            .unwrap_or_else(|name| name.to_string_lossy().into_owned());
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            name.push('/');
        }
        entries.push(name);
    }
    entries.sort_unstable();
    let total = entries.len();
    let start = offset.unwrap_or(1);
    if total > 0 && start > total {
        return Err(ToolError::Input(format!(
            "offset {start} is out of range for directory ({total} entries)"
        )));
    }
    let page_limit = limit.unwrap_or(DEFAULT_DIRECTORY_LIMIT);
    let selected: Vec<String> = entries
        .into_iter()
        .skip(start.saturating_sub(1))
        .take(page_limit)
        .collect();
    let shown = selected.len();
    let end = if shown == 0 {
        0
    } else {
        start.saturating_add(shown).saturating_sub(1)
    };
    let truncated = end < total;
    let next_offset = truncated.then(|| end.saturating_add(1));
    let mut output = selected.join("\n");
    if truncated {
        if !output.is_empty() {
            output.push_str("\n\n");
        }
        output.push_str(&format!(
            "[Showing entries {start}-{end} of {total}. Use offset={} to continue.]",
            end.saturating_add(1)
        ));
    }
    Ok(cap_tool_output_with_policy(
        json!({
            "title": title,
            "output": output,
            "metadata": {
                "path": display_path(dir),
                "type": "directory",
                "entries": selected,
                "totalEntries": total,
                "offset": start,
                "truncated": truncated,
                "nextOffset": next_offset,
            },
        }),
        ToolResultPolicy::Coding,
    ))
}

fn format_text_result(
    title: &str,
    display_target: &str,
    content: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<Value, ToolError> {
    let mut newlines = memchr_iter(b'\n', content.as_bytes());
    let total_lines =
        newlines.clone().count() + usize::from(!content.is_empty() && !content.ends_with('\n'));
    let line_start = offset.unwrap_or(1);
    if total_lines > 0 && line_start > total_lines {
        return Err(ToolError::Input(format!(
            "offset {line_start} is out of range for this file ({total_lines} lines)"
        )));
    }

    // Fast path: full verbatim read within the serialized coding output budget.
    let is_unpaged = offset.is_none() && limit.is_none();
    if is_unpaged && serialized_string_len_within(content, MAX_CODING_OUTPUT_BYTES) {
        let line_end = total_lines;
        return Ok(cap_tool_output_with_policy(
            json!({
                "title": title,
                "output": content,
                "metadata": {
                    "path": display_target,
                    "lineStart": if total_lines == 0 { 0 } else { 1 },
                    "lineEnd": line_end,
                    "totalLines": total_lines,
                    "truncated": false,
                    "nextOffset": Value::Null,
                },
            }),
            ToolResultPolicy::Coding,
        ));
    }

    if total_lines == 0 {
        return Ok(cap_tool_output_with_policy(
            json!({
                "title": title,
                "output": "",
                "metadata": {
                    "path": display_target,
                    "lineStart": 0,
                    "lineEnd": 0,
                    "totalLines": 0,
                    "truncated": false,
                    "nextOffset": Value::Null,
                },
            }),
            ToolResultPolicy::Coding,
        ));
    }

    let start_byte = if line_start == 1 {
        0
    } else {
        // The range check above guarantees a separator before this line.
        newlines
            .nth(line_start - 2)
            .map_or(content.len(), |end| end + 1)
    };
    let lines = content[start_byte..].split_terminator('\n');

    // Reserve room for outer JSON quotes and the worst-case serialized footer so
    // `cap_tool_output_with_policy` preserves the continuation notice intact.
    let worst_footer = format!(
        "\n\n[Showing lines {line_start}-{total_lines} of {total_lines} ({MAX_CODING_OUTPUT_BYTES} byte limit). Use offset={} to continue.]",
        total_lines.saturating_add(1)
    );
    let worst_footer_bytes = serialized_string_len(&worst_footer).saturating_sub(2);
    let body_budget = MAX_CODING_OUTPUT_BYTES
        .saturating_sub(2)
        .saturating_sub(worst_footer_bytes);

    let mut kept_count = 0usize;
    let mut used_bytes = 0usize;
    let mut byte_limited = false;
    let mut output = String::new();
    for line in lines.take(limit.unwrap_or(total_lines)) {
        let sep = if kept_count > 0 { 2 } else { 0 };
        let remaining = body_budget - used_bytes;
        let Some(line_bytes) = remaining
            .checked_sub(sep)
            .and_then(|budget| serialized_string_len_bounded(line, budget + 2))
        else {
            byte_limited = true;
            if kept_count == 0 {
                // Keep the longest UTF-8 prefix that fits the serialized body.
                let mut bytes = 0;
                let mut end = 0;
                for ch in line.chars() {
                    bytes += json_char_len(ch);
                    if bytes > body_budget {
                        break;
                    }
                    end += ch.len_utf8();
                }
                output.push_str(&line[..end]);
                kept_count = 1;
            }
            break;
        };
        if sep > 0 {
            output.push('\n');
        }
        output.push_str(line);
        used_bytes += sep + line_bytes - 2;
        kept_count += 1;
    }

    let line_end = line_start + kept_count - 1;
    let truncated = byte_limited || line_end < total_lines;
    let next_offset = (line_end < total_lines).then(|| line_end.saturating_add(1));
    if truncated {
        let reason = if byte_limited {
            format!(" ({MAX_CODING_OUTPUT_BYTES} byte limit)")
        } else {
            String::new()
        };
        let continuation = match next_offset {
            Some(next) => format!(
                "[Showing lines {line_start}-{line_end} of {total_lines}{reason}. Use offset={next} to continue.]"
            ),
            None => format!("[Showing lines {line_start}-{line_end} of {total_lines}{reason}.]"),
        };
        if !output.is_empty() {
            output.push_str("\n\n");
        }
        output.push_str(&continuation);
    }

    Ok(cap_tool_output_with_policy(
        json!({
            "title": title,
            "output": output,
            "metadata": {
                "path": display_target,
                "lineStart": line_start,
                "lineEnd": line_end,
                "totalLines": total_lines,
                "truncated": truncated,
                "nextOffset": next_offset,
            },
        }),
        ToolResultPolicy::Coding,
    ))
}
