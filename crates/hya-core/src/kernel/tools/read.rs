//! Standard `read` tool for `hya-core`.
//!
//! Reads UTF-8 text files, directories, images (PNG, JPEG, GIF, WebP), internal
//! handles (`artifact://`, `skill://`, `local://`), and dynamic custom URI
//! schemes registered on [`hya_tool::handle::HandleRouter`]. Enforces
//! [`hya_tool::PermissionPlane`], [`hya_tool::ProjectScope`], and coding output
//! capping with zero hashline or `channel://` coupling.

use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Cursor, Read as _};
use std::path::Path;

use super::media::{max_image_attachment_bytes, sniff_image_mime};
use crate::line_window::{BUFFER_BYTES, read_line_window};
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
    let metadata = fs::metadata(path)?;
    if metadata.is_dir() {
        return read_directory(path, title, offset, limit, cancel);
    }

    let mut reader = BufReader::with_capacity(BUFFER_BYTES, File::open(path)?);
    let sample = reader.fill_buf()?;
    let sample = &sample[..sample.len().min(8 * 1024)];
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    if let Some(mime) = sniff_image_mime(sample)
        && let Some(format) = ImageFormat::from_mime_type(mime)
    {
        let limit = max_image_attachment_bytes(mime);
        let mut size = metadata.len();
        let mut bytes = Vec::new();
        if size <= limit as u64 {
            reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
            size = bytes.len() as u64;
        }
        if size > limit as u64 {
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

    let start = offset.unwrap_or(1) - 1;
    let end = start.saturating_add(limit.unwrap_or(usize::MAX));
    // The extra bytes leave a valid UTF-8 prefix larger than the output budget
    // even when the capture ends in the middle of a multibyte character.
    let window = read_line_window(&mut reader, start..end, MAX_CODING_OUTPUT_BYTES + 4, cancel)
        .map_err(|error| {
            if cancel.is_cancelled() {
                ToolError::Cancelled
            } else {
                ToolError::Io(error)
            }
        })?;
    format_text_page(
        title,
        &display_path(path),
        &window.text,
        window.total_lines,
        offset,
        limit,
    )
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
    let start = offset.unwrap_or(1);
    let page_limit = limit.unwrap_or(DEFAULT_DIRECTORY_LIMIT);
    let keep = (start - 1).saturating_add(page_limit);
    let mut entries = BinaryHeap::new();
    let mut total = 0;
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
        total += 1;
        if entries.len() < keep {
            entries.push(name);
        } else if let Some(mut largest) = entries.peek_mut()
            && name < *largest
        {
            *largest = name;
        }
    }
    if total > 0 && start > total {
        return Err(ToolError::Input(format!(
            "offset {start} is out of range for directory ({total} entries)"
        )));
    }
    let selected: Vec<String> = entries
        .into_sorted_vec()
        .into_iter()
        .skip(start - 1)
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
    let total_lines = memchr_iter(b'\n', content.as_bytes()).count()
        + usize::from(!content.is_empty() && !content.ends_with('\n'));
    let start_byte = offset.filter(|offset| *offset > 1).map_or(0, |offset| {
        memchr_iter(b'\n', content.as_bytes())
            .nth(offset - 2)
            .map_or(content.len(), |end| end + 1)
    });
    format_text_page(
        title,
        display_target,
        &content[start_byte..],
        total_lines,
        offset,
        limit,
    )
}

fn format_text_page(
    title: &str,
    display_target: &str,
    content: &str,
    total_lines: usize,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<Value, ToolError> {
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

    let lines = content.split_terminator('\n');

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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::io::{BufWriter, Write as _};

    use super::*;

    struct CountingAllocator;

    thread_local! {
        static ALLOCATIONS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    }

    fn allocation_change(allocated: usize, freed: usize) {
        let _ = ALLOCATIONS.try_with(|state| {
            if let Some((live, peak)) = state.get() {
                let live = live.saturating_sub(freed) + allocated;
                state.set(Some((live, peak.max(live))));
            }
        });
    }

    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                allocation_change(layout.size(), 0);
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            allocation_change(0, layout.size());
            unsafe { System.dealloc(ptr, layout) };
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            let ptr = unsafe { System.realloc(ptr, layout, size) };
            if !ptr.is_null() {
                allocation_change(size, layout.size());
            }
            ptr
        }
    }

    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;

    #[test]
    fn paged_read_of_100_mib_keeps_less_than_512_kib_live() {
        const FILE_BYTES: usize = 100 * 1024 * 1024;
        const LINE_BYTES: usize = 128;
        const TOTAL: usize = FILE_BYTES / LINE_BYTES;
        const START: usize = TOTAL / 2 + 1;
        const LIMIT: usize = 100;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.txt");
        let mut line = [b'x'; LINE_BYTES];
        line[LINE_BYTES - 1] = b'\n';
        let mut file = BufWriter::new(File::create(&path).unwrap());
        let mut expected = String::new();
        for number in 1..=TOTAL {
            if (START..START + LIMIT).contains(&number) {
                line[..8].copy_from_slice(format!("{number:08}").as_bytes());
                expected.push_str(std::str::from_utf8(&line).unwrap());
            } else {
                line[..8].fill(b'x');
            }
            file.write_all(&line).unwrap();
        }
        file.flush().unwrap();
        drop(file);
        let cancel = CancellationToken::new();

        ALLOCATIONS.set(Some((0, 0)));
        let result = read_path(&path, "large.txt", Some(START), Some(LIMIT), &cancel);
        let (_, peak) = ALLOCATIONS.replace(None).unwrap();
        let result = result.unwrap();

        assert!(peak < 512 * 1024, "peak live allocation: {peak} bytes");
        println!("peak live allocation: {peak} bytes");
        let end = START + LIMIT - 1;
        assert_eq!(result["metadata"]["totalLines"], TOTAL);
        assert_eq!(result["metadata"]["lineStart"], START);
        assert_eq!(result["metadata"]["lineEnd"], end);
        assert_eq!(result["metadata"]["nextOffset"], end + 1);
        assert_eq!(
            result["output"],
            format!(
                "{}\n\n[Showing lines {START}-{end} of {TOTAL}. Use offset={} to continue.]",
                expected.trim_end_matches('\n'),
                end + 1
            )
        );
    }
}
