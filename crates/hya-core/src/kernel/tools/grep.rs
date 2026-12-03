//! Standard pure-Rust `grep` tool for `hya-core`.
//!
//! Performs regex or literal traversal with `.gitignore` / `.ignore` respect,
//! [`hya_tool::ProjectScope`] enforcement, [`hya_tool::Action::Grep`]
//! permission checks, cooperative cancellation, and coding output capping
//! (`grep_budget` via [`hya_tool::ToolResultPolicy::Coding`]). Contains zero
//! hashline logic and zero external process dependencies.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread;

use crate::output_cap::{cap_tool_output_with_policy, serialized_string_len};
use async_trait::async_trait;
use hya_proto::ToolSchema;
use hya_tool::path::{display_path, resolve_file};
use hya_tool::{Action, PermissionPlane, Resource, Tool, ToolCtx, ToolError, ToolResultPolicy};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use super::{
    MAX_CODING_OUTPUT_BYTES, assert_external_search_target, check_cancel, closed_obj_schema,
    truncate_utf8, workdir_normalized,
};

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const MAX_CONTEXT: usize = 5;
const MAX_DISPLAY_ROWS: usize = 2000;
const MAX_DISPLAY_GROUPS: usize = 100;
const MAX_WARNING_COUNT: usize = 16;
const MAX_WARNING_BYTES: usize = 4096;
const MAX_GLOB_BYTES: usize = 4096;
const SCAN_BUFFER_BYTES: usize = 64 * 1024;
const MAX_SCAN_WORKERS: usize = 8;
const SCAN_AHEAD_PER_WORKER: usize = 4;
const MAX_GREP_LOGICAL_LINE_BYTES: usize = 1024 * 1024;
const MAX_IGNORE_LINE_BYTES: usize = 4096;
const MAX_IGNORE_RULES: usize = 10_000;
const DISPLAY_TRUNCATION_NOTICE: &str =
    " Some matching context was omitted because it exceeded the display budget.";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
    #[serde(rename = "ignoreCase", default)]
    ignore_case: Option<bool>,
    #[serde(default)]
    literal: Option<bool>,
    #[serde(default)]
    context: Option<i64>,
    #[serde(default)]
    limit: Option<usize>,
}

pub(super) struct Grep;

#[async_trait]
impl Tool for Grep {
    fn name(&self) -> &str {
        "grep"
    }

    fn schema(&self) -> ToolSchema {
        closed_obj_schema(
            "grep",
            "Search permitted file contents with a regex or literal pattern, respecting .gitignore and .ignore files.",
            json!({
                "pattern": {
                    "type": "string",
                    "description": "Search pattern (regex unless literal is true). Uses Rust `regex` crate syntax: no look-around ((?=...), (?!...), (?<=...), (?<!...)) and no backreferences (\\1) are supported. Escape literal ( ) [ ] { } . + * ? | ^ $ with a backslash, or set literal: true to search for exact text."
                },
                "path": {
                    "type": "string",
                    "description": "File or directory to search; defaults to the working directory"
                },
                "glob": {
                    "type": "string",
                    "maxLength": MAX_GLOB_BYTES,
                    "description": "File path filter, for example **/*.rs; prefix with ! to exclude; a directory name matches files under that directory"
                },
                "ignoreCase": {
                    "type": "boolean",
                    "description": "Match without regard to letter case"
                },
                "literal": {
                    "type": "boolean",
                    "description": "Treat the pattern as literal text instead of a regular expression"
                },
                "context": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_CONTEXT,
                    "description": "Number of context lines around each match (0–5, default 0); values outside the range are clamped"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_LIMIT,
                    "description": "Maximum matched lines to return (1–200, default 50)"
                }
            }),
            &["pattern"],
        )
    }

    fn result_policy(&self) -> ToolResultPolicy {
        ToolResultPolicy::Coding
    }

    async fn execute(&self, ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
        check_cancel(ctx)?;
        reject_null_fields(&input)?;
        let input: GrepArgs = super::args(input)?;
        let (context, context_note) = clamp_context(input.context);
        let limit = validate_limit(input.limit)?;
        validate_glob_pattern(input.glob.as_deref())?;
        let ignore_case = input.ignore_case.unwrap_or(false);
        let literal = input.literal.unwrap_or(false);
        let expression = if literal {
            regex::escape(&input.pattern)
        } else {
            input.pattern.clone()
        };
        let matcher = RegexBuilder::new(&expression)
            .case_insensitive(ignore_case)
            .build()
            .map_err(|error| regex_input_error(literal, &error))?;

        // A match on a logical line also matches the enclosing block if the
        // regex has no anchors or look assertions. ASCII literals also survive
        // lossy decoding unchanged.
        let ascii_literal = !ignore_case
            && expression.is_ascii()
            && (literal
                || !expression.contains(['^', '$', '\\', '.', '[', '(', '*', '+', '?', '{', '|']));
        let block_matcher = (context == 0 && (literal || !expression.contains(['^', '$', '\\'])))
            .then(|| {
                regex::bytes::RegexBuilder::new(&expression)
                    .case_insensitive(ignore_case)
                    .build()
                    .ok()
            })
            .flatten();

        let workdir = workdir_normalized(&ctx.workdir);
        let root = input
            .path
            .as_deref()
            .map_or_else(|| workdir.clone(), |path| resolve_file(&workdir, path));

        let permission = ctx.permission.with_permission_workdir(workdir.clone());
        assert_external_search_target(ctx, &root).await?;
        check_cancel(ctx)?;

        let metadata = tokio::fs::metadata(&root).await.map_err(ToolError::Io)?;
        check_cancel(ctx)?;
        let (search_root, explicit_file) = if metadata.is_dir() {
            permission
                .assert(Action::Grep, Resource::Glob(input.pattern.clone()))
                .await?;
            (root.clone(), None)
        } else if metadata.is_file() {
            permission
                .assert(Action::Grep, file_resource(&root))
                .await?;
            let parent = root
                .parent()
                .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
            (parent, Some(root))
        } else {
            return Err(ToolError::Input(format!(
                "grep path is not a file or directory: {}",
                display_path(&root)
            )));
        };
        let ignore_base = if search_root.starts_with(&workdir) {
            workdir.clone()
        } else {
            search_root.clone()
        };

        let recursive = explicit_file.is_none();
        let mut search = run_native_search(SearchRequest {
            permission: permission.clone(),
            search_root,
            explicit_file,
            ignore_base,
            glob: input.glob,
            matcher,
            block_matcher,
            ascii_literal,
            limit,
            context,
            cancel: ctx.cancel.clone(),
            runtime: Handle::current(),
        })
        .await?;
        check_cancel(ctx)?;

        if let Some(note) = &context_note {
            search.warnings.insert(0, note.clone());
        }
        if search.total == 0 {
            return Ok(cap_tool_output_with_policy(
                no_matches(&input.pattern, search.warnings, context_note.as_deref()),
                ToolResultPolicy::Coding,
            ));
        }

        let mut output_parts = Vec::new();
        let mut output_bytes = 0usize;
        let mut display_bytes = 0usize;
        let mut total_rows = 0usize;
        let mut groups = Vec::new();
        let mut rendered_files = 0usize;
        let mut rendered_matches = Vec::new();
        let warnings = search.warnings;
        let mut display_truncated = false;

        for (path, file) in search.matches {
            check_cancel(ctx)?;
            if groups.len() >= MAX_DISPLAY_GROUPS || total_rows >= MAX_DISPLAY_ROWS {
                display_truncated = true;
                break;
            }
            if recursive
                && !permission
                    .is_resource_allowed(Action::Grep, &file_resource(&path))
                    .await
            {
                continue;
            }
            if file.first_omitted.is_some() {
                display_truncated = true;
                continue;
            }

            let display = display_path_for(&path, &workdir);
            let formatted_body = format_standard_rows(&file.rows, &file.matches);
            let group_text = format!("{display}:\n{formatted_body}\n---");
            let group_serialized = serialized_string_len(&group_text).saturating_sub(2);
            let group_separator = if output_parts.is_empty() { 0 } else { 2 };
            let mut summary_with_file = summary_text(
                search.total,
                rendered_files.saturating_add(1),
                search.truncated,
                limit,
            );
            summary_with_file.push_str(DISPLAY_TRUNCATION_NOTICE);
            if let Some(note) = &context_note {
                summary_with_file.push_str(&format!(" ({note})"));
            }
            let summary_serialized = serialized_string_len(&summary_with_file).saturating_sub(2);
            if 2usize
                .saturating_add(output_bytes)
                .saturating_add(group_separator)
                .saturating_add(group_serialized)
                .saturating_add(2)
                .saturating_add(summary_serialized)
                > MAX_CODING_OUTPUT_BYTES
            {
                display_truncated = true;
                continue;
            }

            let row_budget = MAX_DISPLAY_ROWS.saturating_sub(total_rows);
            let (rows, rows_truncated) =
                display_rows(&file.rows, &file.matches, row_budget, &ctx.cancel)?;
            if rows_truncated {
                display_truncated = true;
            }
            let group_matches = rows
                .iter()
                .filter(|row| row["isMatch"].as_bool() == Some(true))
                .filter_map(|row| {
                    Some(json!({
                        "file": display.clone(),
                        "line": row["line"].as_u64()?,
                        "text": row["text"].as_str()?,
                    }))
                })
                .collect::<Vec<_>>();
            let row_count = rows.len();
            let group = json!({
                "path": display,
                "rows": rows,
            });
            let group_bytes = serde_json::to_vec(&group).map_err(ToolError::Json)?;
            if display_bytes.saturating_add(group_bytes.len()) > MAX_CODING_OUTPUT_BYTES {
                display_truncated = true;
                continue;
            }
            display_bytes = display_bytes.saturating_add(group_bytes.len());
            total_rows = total_rows.saturating_add(row_count);
            groups.push(group);
            output_bytes = output_bytes
                .saturating_add(group_separator)
                .saturating_add(group_serialized);
            output_parts.push(group_text);
            rendered_files += 1;
            rendered_matches.extend(group_matches);
        }
        check_cancel(ctx)?;

        let mut summary = summary_text(search.total, rendered_files, search.truncated, limit);
        if display_truncated {
            summary.push_str(DISPLAY_TRUNCATION_NOTICE);
        }
        if let Some(note) = &context_note {
            summary.push_str(&format!(" ({note})"));
        }
        let output = if output_parts.is_empty() {
            summary
        } else {
            output_parts.push(summary);
            output_parts.join("\n")
        };
        let mut metadata = json!({
            "matches": search.total,
            "files": rendered_files,
            "truncated": search.truncated || display_truncated,
            "display": {
                "groups": groups,
            },
        });
        if display_truncated {
            metadata["displayTruncated"] = json!(true);
        }
        let warnings = bound_warnings(warnings);
        if !warnings.is_empty() {
            metadata["warnings"] = json!(warnings);
        }

        let raw = json!({
            "title": input.pattern,
            "output": output,
            "metadata": metadata,
            "matches": rendered_matches,
            "total": search.total,
        });
        Ok(cap_tool_output_with_policy(raw, ToolResultPolicy::Coding))
    }
}

/// Format matches and context, separating non-contiguous rows with `--`.
fn format_standard_rows(rows: &[(usize, String)], matches: &[usize]) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let mut previous = None;
    for (line, text) in rows {
        if let Some(previous) = previous {
            out.push_str(if previous + 1 == *line {
                "\n"
            } else {
                "\n--\n"
            });
        }
        let sep = if matches.binary_search(line).is_ok() {
            ':'
        } else {
            '-'
        };
        let _ = write!(out, "{line}{sep}{text}");
        previous = Some(*line);
    }
    out
}

fn reject_null_fields(input: &Value) -> Result<(), ToolError> {
    let Some(object) = input.as_object() else {
        return Ok(());
    };
    for field in ["path", "glob", "ignoreCase", "literal", "context", "limit"] {
        if object.get(field).is_some_and(Value::is_null) {
            return Err(ToolError::Input(format!("{field} must not be null")));
        }
    }
    Ok(())
}

fn clamp_context(context: Option<i64>) -> (usize, Option<String>) {
    let requested = context.unwrap_or(0);
    let used =
        usize::try_from(requested.max(0)).map_or(MAX_CONTEXT, |value| value.min(MAX_CONTEXT));
    let in_range = usize::try_from(requested).is_ok_and(|value| value == used);
    let note = (!in_range).then(|| {
        format!("context clamped to {used}: requested {requested}, allowed 0–{MAX_CONTEXT}")
    });
    (used, note)
}

fn validate_limit(limit: Option<usize>) -> Result<usize, ToolError> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(ToolError::Input(format!(
            "limit must be between 1 and {MAX_LIMIT}"
        )));
    }
    Ok(limit)
}

fn regex_input_error(literal: bool, error: &regex::Error) -> ToolError {
    if literal {
        return ToolError::Input(error.to_string());
    }
    ToolError::Input(format!(
        "{error}\nhya's grep uses Rust `regex` crate syntax: look-around ((?=...), (?!...), \
(?<=...), (?<!...)) and backreferences (\\1) are not supported. Escape literal ( ) [ ] {{ }} . \
+ * ? | ^ $ with a backslash, or set \"literal\": true to search for the exact text instead."
    ))
}

fn validate_glob_pattern(pattern: Option<&str>) -> Result<(), ToolError> {
    if pattern.is_some_and(|pattern| pattern.len() > MAX_GLOB_BYTES) {
        return Err(ToolError::Input(format!(
            "grep glob pattern exceeds {MAX_GLOB_BYTES} bytes"
        )));
    }
    Ok(())
}

fn no_matches(pattern: &str, warnings: Vec<String>, context_note: Option<&str>) -> Value {
    let mut metadata = json!({
        "matches": 0,
        "files": 0,
        "truncated": false,
        "display": { "groups": [] },
    });
    let warnings = bound_warnings(warnings);
    if !warnings.is_empty() {
        metadata["warnings"] = json!(warnings);
    }
    json!({
        "title": pattern,
        "output": match context_note {
            Some(note) => format!("No matches found for {pattern}. ({note})"),
            None => format!("No matches found for {pattern}."),
        },
        "metadata": metadata,
        "matches": [],
        "total": 0,
    })
}

fn summary_text(matches: usize, files: usize, truncated: bool, limit: usize) -> String {
    let match_word = if matches == 1 { "match" } else { "matches" };
    let file_word = if files == 1 { "file" } else { "files" };
    let suffix = if truncated {
        format!(" (truncated at {limit})")
    } else {
        String::new()
    };
    format!("{matches} {match_word} in {files} {file_word}.{suffix}")
}

fn file_resource(path: &Path) -> Resource {
    Resource::Path(path.to_string_lossy().into_owned())
}

struct SearchRequest {
    permission: PermissionPlane,
    search_root: PathBuf,
    explicit_file: Option<PathBuf>,
    ignore_base: PathBuf,
    glob: Option<String>,
    matcher: Regex,
    block_matcher: Option<regex::bytes::Regex>,
    ascii_literal: bool,
    limit: usize,
    context: usize,
    cancel: CancellationToken,
    runtime: Handle,
}

impl SearchRequest {
    fn allows_file(&self, path: &Path) -> bool {
        self.runtime.block_on(
            self.permission
                .is_resource_allowed(Action::Grep, &file_resource(path)),
        )
    }

    fn check_cancel(&self) -> Result<(), SearchError> {
        if self.cancel.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        Ok(())
    }
}

#[derive(Default)]
struct SearchResult {
    matches: Vec<(PathBuf, FileMatches)>,
    total: usize,
    truncated: bool,
    warnings: Vec<String>,
}

impl SearchResult {
    fn retain(&mut self, path: PathBuf, mut file: FileMatches, request: &SearchRequest) {
        if file.oversized {
            push_bounded_warning(
                &mut self.warnings,
                format!(
                    "Skipping oversized logical line in {} (limit {} bytes)",
                    display_path(&path),
                    MAX_GREP_LOGICAL_LINE_BYTES
                ),
            );
        }
        let remaining = request.limit - self.total;
        self.truncated = file.extra_match || file.matches.len() > remaining;
        file.matches.truncate(remaining);
        self.total += file.matches.len();
        file.matches.retain(|line| *line <= file.display_lines);
        if let Some(last) = file.matches.last() {
            let end = last.saturating_add(request.context);
            file.rows.retain(|(line, _)| *line <= end);
            file.first_omitted = file.first_omitted.filter(|line| *line <= end);
            self.matches.push((path, file));
        }
    }
}

enum SearchError {
    Cancelled,
    Io,
    Worker(String),
}

async fn run_native_search(mut request: SearchRequest) -> Result<SearchResult, ToolError> {
    let cancel = request.cancel.clone();
    request.cancel = cancel.child_token();
    let worker = tokio::task::spawn_blocking(move || search_blocking(request));
    let joined = tokio::select! {
        result = worker => result.map_err(|error| SearchError::Worker(error.to_string())),
        _ = cancel.cancelled() => return Err(ToolError::Cancelled),
    };
    match joined {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(SearchError::Cancelled)) | Err(SearchError::Cancelled) => Err(ToolError::Cancelled),
        Ok(Err(SearchError::Io)) | Err(SearchError::Io) => Err(ToolError::Other(
            "grep worker failed while reading".to_string(),
        )),
        Ok(Err(SearchError::Worker(error))) | Err(SearchError::Worker(error)) => {
            Err(ToolError::Other(format!("grep worker failed: {error}")))
        }
    }
}

fn search_blocking(request: SearchRequest) -> Result<SearchResult, SearchError> {
    request.check_cancel()?;
    let mut result = SearchResult::default();
    let mut rules = IgnoreRules::from_ancestor(
        &request.ignore_base,
        &request.search_root,
        &request,
        &mut result.warnings,
    )?;
    let glob = request
        .glob
        .as_deref()
        .map(|pattern| Glob::new(pattern, &request));
    if let Some(path) = request.explicit_file.as_ref() {
        rules.load_directory(&request.search_root, &request, &mut result.warnings)?;
        if !rules.matches(path, false, &request)?
            && glob
                .as_ref()
                .is_none_or(|glob| glob.allows(path, &request.search_root))
        {
            let file = scan_file(
                path,
                &request,
                &request.matcher,
                request.block_matcher.as_ref(),
            )?;
            result.retain(path.clone(), file, &request);
        }
    } else {
        thread::scope(|scope| {
            let mut scans = ScanQueue::new(scope, &request);
            let walked = visit_directory(
                &request.search_root,
                &mut rules,
                glob.as_ref(),
                &request,
                &mut result,
                &mut scans,
            );
            let completed = walked.and_then(|()| {
                while scans.pending > 0 && !result.truncated {
                    scans.retain_next(&request, &mut result)?;
                }
                Ok(())
            });
            // Cancel speculative reads before joining the workers. The caller's
            // token is the parent and stays active for result rendering.
            drop(scans);
            request.cancel.cancel();
            completed
        })?;
    }
    Ok(result)
}

type ScannedFile = Result<(PathBuf, FileMatches), SearchError>;

struct ScanWorker {
    paths: SyncSender<PathBuf>,
    files: Receiver<ScannedFile>,
}

struct ScanQueue {
    workers: Vec<ScanWorker>,
    next: usize,
    pending: usize,
}

impl ScanQueue {
    fn new<'scope, 'env>(
        scope: &'scope thread::Scope<'scope, 'env>,
        request: &'scope SearchRequest,
    ) -> Self {
        let count = thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MAX_SCAN_WORKERS);
        let workers = (0..count)
            .map(|_| {
                let (paths, jobs) = sync_channel::<PathBuf>(SCAN_AHEAD_PER_WORKER);
                let (results, files) = sync_channel(SCAN_AHEAD_PER_WORKER);
                scope.spawn(move || {
                    // Each regex clone has its own search cache.
                    let matcher = request.matcher.clone();
                    let block_matcher = request.block_matcher.clone();
                    for path in jobs {
                        if request.cancel.is_cancelled() {
                            break;
                        }
                        let file = if request.allows_file(&path) {
                            scan_file(&path, request, &matcher, block_matcher.as_ref())
                        } else {
                            Ok(FileMatches::default())
                        };
                        if results.send(file.map(|file| (path, file))).is_err() {
                            break;
                        }
                    }
                });
                ScanWorker { paths, files }
            })
            .collect();
        Self {
            workers,
            next: 0,
            pending: 0,
        }
    }

    fn submit(
        &mut self,
        path: PathBuf,
        request: &SearchRequest,
        result: &mut SearchResult,
    ) -> Result<(), SearchError> {
        if self.pending == self.workers.len() * SCAN_AHEAD_PER_WORKER {
            self.retain_next(request, result)?;
        }
        if !result.truncated {
            let worker = (self.next + self.pending) % self.workers.len();
            self.workers[worker]
                .paths
                .send(path)
                .map_err(|_| self.disconnected(request))?;
            self.pending += 1;
        }
        Ok(())
    }

    fn retain_next(
        &mut self,
        request: &SearchRequest,
        result: &mut SearchResult,
    ) -> Result<(), SearchError> {
        request.check_cancel()?;
        let (path, file) = self.workers[self.next]
            .files
            .recv()
            .map_err(|_| self.disconnected(request))??;
        self.next = (self.next + 1) % self.workers.len();
        self.pending -= 1;
        result.retain(path, file, request);
        Ok(())
    }

    fn disconnected(&self, request: &SearchRequest) -> SearchError {
        if request.cancel.is_cancelled() {
            SearchError::Cancelled
        } else {
            SearchError::Worker("scan channel disconnected".into())
        }
    }
}

fn visit_directory(
    directory: &Path,
    rules: &mut IgnoreRules,
    glob: Option<&Glob>,
    request: &SearchRequest,
    result: &mut SearchResult,
    scans: &mut ScanQueue,
) -> Result<(), SearchError> {
    request.check_cancel()?;
    let inherited_rule_count = rules.rules.len();
    rules.load_directory(directory, request, &mut result.warnings)?;
    let mut sorted = Vec::new();
    if let Ok(entries) = fs::read_dir(directory) {
        for entry in entries.flatten() {
            request.check_cancel()?;
            let name = entry.file_name();
            if !name.as_encoded_bytes().starts_with(b".") {
                sorted.push((name, entry));
            }
        }
    }
    sorted.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    for (_, entry) in sorted {
        request.check_cancel()?;
        if result.truncated {
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            if !rules.matches(&path, true, request)? {
                visit_directory(&path, rules, glob, request, result, scans)?;
            }
        } else if file_type.is_file()
            && !rules.matches(&path, false, request)?
            && glob.is_none_or(|glob| glob.allows(&path, &request.search_root))
        {
            scans.submit(path, request, result)?;
        }
    }
    rules.rules.truncate(inherited_rule_count);
    Ok(())
}

#[derive(Default)]
struct FileMatches {
    matches: Vec<usize>,
    rows: Vec<(usize, String)>,
    first_omitted: Option<usize>,
    display_lines: usize,
    extra_match: bool,
    oversized: bool,
}

impl FileMatches {
    fn add_row(&mut self, line: usize, text: Option<String>, bytes: &mut usize) {
        if self.first_omitted.is_some() {
            return;
        }
        if let Some(text) = text
            && *bytes + text.len() <= MAX_CODING_OUTPUT_BYTES
        {
            *bytes += text.len();
            self.rows.push((line, text));
        } else {
            self.first_omitted = Some(line);
        }
    }
}

struct LineScan<'a> {
    request: &'a SearchRequest,
    matcher: &'a Regex,
    file: FileMatches,
    before: VecDeque<(usize, Option<String>)>,
    // The matcher splits at lone CRs. Display retains embedded CRs in an
    // LF-delimited row, as in the original tool.
    partial_row: Option<Option<Vec<u8>>>,
    line: usize,
    row_bytes: usize,
}

impl LineScan<'_> {
    fn visit(&mut self, bytes: Option<&[u8]>, end: LineEnd) {
        self.line += 1;
        self.file.oversized |= bytes.is_none();
        let text = bytes.map(String::from_utf8_lossy);
        if !self.file.extra_match
            && text
                .as_deref()
                .is_some_and(|text| self.matcher.is_match(text))
        {
            if self.file.matches.len() < self.request.limit {
                self.file.matches.push(self.line);
                for (line, text) in self.before.drain(..) {
                    if line + self.request.context >= self.line {
                        self.file.add_row(line, text, &mut self.row_bytes);
                    }
                }
            } else {
                self.file.extra_match = true;
            }
        }

        if end == LineEnd::Cr || self.partial_row.is_some() {
            let partial = self.partial_row.get_or_insert_with(|| Some(Vec::new()));
            *partial = partial.take().and_then(|mut row| {
                let bytes = bytes?;
                let cr = usize::from(end == LineEnd::Cr);
                if row.len() + bytes.len() + cr > MAX_CODING_OUTPUT_BYTES {
                    return None;
                }
                row.extend_from_slice(bytes);
                if cr != 0 {
                    row.push(b'\r');
                }
                Some(row)
            });
            if end == LineEnd::Cr {
                return;
            }
            self.finish_partial(end == LineEnd::Eof);
        } else {
            self.display_line(text);
        }
    }

    fn finish_partial(&mut self, eof: bool) {
        if let Some(row) = self.partial_row.take() {
            self.display_line(row.as_deref().map(|row| {
                let row = if eof {
                    row.strip_suffix(b"\r").unwrap_or(row)
                } else {
                    row
                };
                String::from_utf8_lossy(row)
            }));
        }
    }

    fn display_line(&mut self, text: Option<Cow<'_, str>>) {
        self.file.display_lines += 1;
        let line = self.file.display_lines;
        let context = self.request.context;
        let matches = &self.file.matches;
        let include = if line == self.line {
            matches.last().is_some_and(|last| line <= last + context)
        } else {
            // A lone CR can leave display behind the logical match cursor.
            let index = matches.partition_point(|matched| matched + context < line);
            matches
                .get(index)
                .is_some_and(|matched| *matched <= line + context)
        };
        let text = || {
            text.filter(|text| text.len() <= MAX_CODING_OUTPUT_BYTES)
                .map(Cow::into_owned)
        };
        if include {
            self.file.add_row(line, text(), &mut self.row_bytes);
        } else if !self.file.extra_match && line + context > self.line {
            if self.before.len() == context {
                self.before.pop_front();
            }
            self.before.push_back((line, text()));
        }
    }

    fn display_complete(&self) -> bool {
        self.file.extra_match
            && self
                .file
                .matches
                .last()
                .is_some_and(|last| self.file.display_lines >= last + self.request.context)
    }
}

fn scan_file(
    path: &Path,
    request: &SearchRequest,
    matcher: &Regex,
    block_matcher: Option<&regex::bytes::Regex>,
) -> Result<FileMatches, SearchError> {
    request.check_cancel()?;
    let mut scan = LineScan {
        request,
        matcher,
        file: FileMatches::default(),
        before: VecDeque::new(),
        partial_row: None,
        line: 0,
        row_bytes: 0,
    };
    if binary_extension(path) {
        return Ok(scan.file);
    }
    let Ok(file) = File::open(path) else {
        return Ok(scan.file);
    };
    let mut reader = BufReader::with_capacity(SCAN_BUFFER_BYTES, file);
    let Ok(sample) = reader.fill_buf() else {
        return Ok(scan.file);
    };
    if is_binary(&sample[..sample.len().min(4096)]) {
        return Ok(scan.file);
    }

    let mut line = Vec::new();
    loop {
        request.check_cancel()?;
        let Ok(buffer) = reader.fill_buf() else {
            break;
        };
        if buffer.is_empty() {
            break;
        }
        // A CR at the end of a fill needs lookahead to consume a possible LF.
        let safe = buffer.strip_suffix(b"\r").unwrap_or(buffer);
        if let Some(end) = safe.iter().rposition(|byte| matches!(*byte, b'\n' | b'\r')) {
            let block = &buffer[..=end];
            if !scan.display_complete() {
                let fast_negative = scan.line == scan.file.display_lines
                    && block_matcher.is_some_and(|matcher| {
                        (request.ascii_literal || std::str::from_utf8(block).is_ok())
                            && !matcher.is_match(block)
                    })
                    && (!block.contains(&b'\r')
                        || (block.last() != Some(&b'\r')
                            && !block
                                .windows(2)
                                .any(|pair| pair[0] == b'\r' && pair[1] != b'\n')));
                if fast_negative {
                    let lines = block.iter().filter(|&&byte| byte == b'\n').count();
                    scan.line += lines;
                    scan.file.display_lines += lines;
                } else {
                    let mut remaining = block;
                    while let Some(index) = remaining
                        .iter()
                        .position(|byte| matches!(*byte, b'\n' | b'\r'))
                    {
                        let crlf = remaining[index..].starts_with(b"\r\n");
                        let end = if remaining[index] == b'\n' || crlf {
                            LineEnd::Lf
                        } else {
                            LineEnd::Cr
                        };
                        scan.visit(Some(&remaining[..index]), end);
                        remaining = &remaining[index + 1 + usize::from(crlf)..];
                        if scan.display_complete() {
                            break;
                        }
                    }
                }
            }
            reader.consume(end + 1);
        } else {
            match read_bounded_line(
                &mut reader,
                &mut line,
                MAX_GREP_LOGICAL_LINE_BYTES,
                &request.cancel,
            ) {
                Ok(StreamLine::Retained(end)) if !scan.display_complete() => {
                    scan.visit(Some(&line), end)
                }
                Ok(StreamLine::Retained(_)) => {}
                Ok(StreamLine::Oversized(end)) if !scan.display_complete() => scan.visit(None, end),
                Ok(StreamLine::Oversized(_)) => scan.file.oversized = true,
                Ok(StreamLine::Eof) | Err(SearchError::Io) => break,
                Err(error) => return Err(error),
            }
        }
    }
    scan.finish_partial(true);
    Ok(scan.file)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineEnd {
    Lf,
    Cr,
    Eof,
}

enum StreamLine {
    Eof,
    Retained(LineEnd),
    Oversized(LineEnd),
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    retained: &mut Vec<u8>,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> Result<StreamLine, SearchError> {
    retained.clear();
    let mut saw_bytes = false;
    let mut oversized = false;
    loop {
        if cancel.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        let buffer = reader.fill_buf().map_err(|_| SearchError::Io)?;
        if buffer.is_empty() {
            if !saw_bytes {
                return Ok(StreamLine::Eof);
            }
            return Ok(if oversized {
                StreamLine::Oversized(LineEnd::Eof)
            } else {
                StreamLine::Retained(LineEnd::Eof)
            });
        }

        let delimiter = buffer
            .iter()
            .position(|byte| matches!(*byte, b'\n' | b'\r'));
        let content_end = delimiter.unwrap_or(buffer.len());
        if delimiter.is_some() || content_end > 0 {
            saw_bytes = true;
        }
        if !oversized {
            if retained.len().saturating_add(content_end) <= max_bytes {
                retained.extend_from_slice(&buffer[..content_end]);
            } else {
                oversized = true;
                retained.clear();
            }
        }

        let Some(delimiter) = delimiter else {
            let consumed = buffer.len();
            reader.consume(consumed);
            continue;
        };
        let delimiter_is_cr = buffer[delimiter] == b'\r';
        reader.consume(delimiter + 1);
        let mut end = LineEnd::Lf;
        if delimiter_is_cr {
            if cancel.is_cancelled() {
                return Err(SearchError::Cancelled);
            }
            let next = reader.fill_buf().map_err(|_| SearchError::Io)?;
            if next.first() == Some(&b'\n') {
                reader.consume(1);
            } else {
                end = LineEnd::Cr;
            }
        }
        return Ok(if oversized {
            StreamLine::Oversized(end)
        } else {
            StreamLine::Retained(end)
        });
    }
}

fn binary_extension(path: &Path) -> bool {
    const EXTENSIONS: &[&str] = &[
        "zip", "tar", "gz", "exe", "dll", "so", "class", "jar", "war", "7z", "doc", "docx", "xls",
        "xlsx", "ppt", "pptx", "odt", "ods", "odp", "bin", "dat", "obj", "o", "a", "lib", "wasm",
        "pyc", "pyo", "png", "jpg", "jpeg", "gif", "webp", "pdf",
    ];
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

fn is_binary(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if bytes.contains(&0) {
        return true;
    }
    let non_printable = bytes
        .iter()
        .filter(|byte| **byte < 9 || (**byte > 13 && **byte < 32))
        .count();
    non_printable.saturating_mul(10) > bytes.len().saturating_mul(3)
}

struct Glob {
    pattern: Wildcard,
    excluded: bool,
    basename: bool,
}

impl Glob {
    fn new(pattern: &str, request: &SearchRequest) -> Self {
        let pattern = pattern.replace('\\', "/");
        let exclude = pattern.strip_prefix('!');
        let mut glob = exclude.unwrap_or(&pattern).to_owned();
        let directory = glob.trim_end_matches('/');
        if !directory.is_empty()
            && !directory.contains(['*', '?', '['])
            && request.search_root.join(directory).is_dir()
        {
            glob = format!("{directory}/**");
        }
        Self {
            basename: !glob.contains('/'),
            pattern: Wildcard::new(glob, true),
            excluded: exclude.is_some(),
        }
    }

    fn allows(&self, path: &Path, base: &Path) -> bool {
        let relative = normalized_relative(path, base);
        let candidate = if self.basename {
            basename(&relative)
        } else {
            &relative
        };
        self.pattern.matches(candidate) != self.excluded
    }
}

fn normalized_relative<'a>(path: &'a Path, base: &Path) -> Cow<'a, str> {
    let text = path.strip_prefix(base).unwrap_or(path).to_string_lossy();
    if text.contains('\\') {
        Cow::Owned(text.replace('\\', "/"))
    } else {
        text
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn display_rows(
    lines: &[(usize, String)],
    matches: &[usize],
    max_rows: usize,
    cancel: &CancellationToken,
) -> Result<(Vec<Value>, bool), ToolError> {
    let mut rows = Vec::new();
    for (line, text) in lines.iter().take(max_rows) {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        rows.push(json!({
            "line": line,
            "text": text,
            "isMatch": matches.binary_search(line).is_ok(),
        }));
    }
    Ok((rows, lines.len() > max_rows))
}

fn display_path_for(path: &Path, workdir: &Path) -> String {
    path.strip_prefix(workdir)
        .map_or_else(|_| display_path(path), display_path)
}

fn bound_warnings(warnings: Vec<String>) -> Vec<String> {
    let mut bounded = Vec::new();
    let mut bytes = 0usize;
    for warning in warnings {
        if bounded.len() >= MAX_WARNING_COUNT {
            break;
        }
        let remaining = MAX_WARNING_BYTES.saturating_sub(bytes);
        if remaining == 0 {
            break;
        }
        let warning = truncate_utf8(&warning, remaining);
        bytes = bytes.saturating_add(warning.len());
        bounded.push(warning);
    }
    bounded
}

fn push_bounded_warning(warnings: &mut Vec<String>, warning: String) {
    if warnings.len() >= MAX_WARNING_COUNT {
        return;
    }
    let used = warnings.iter().map(String::len).sum::<usize>();
    let remaining = MAX_WARNING_BYTES.saturating_sub(used);
    if remaining > 0 {
        warnings.push(truncate_utf8(&warning, remaining));
    }
}

struct IgnoreRule {
    relative_start: usize,
    pattern: Wildcard,
    directory: bool,
    negated: bool,
    path_pattern: bool,
}

#[derive(Default)]
struct IgnoreRules {
    rules: Vec<IgnoreRule>,
}

impl IgnoreRules {
    fn from_ancestor(
        ancestor: &Path,
        target: &Path,
        request: &SearchRequest,
        warnings: &mut Vec<String>,
    ) -> Result<Self, SearchError> {
        let mut rules = Self::default();
        if target.starts_with(ancestor) {
            let relative = target.strip_prefix(ancestor).unwrap_or(target);
            let mut components = relative.components().peekable();
            if components.peek().is_some() {
                rules.load_directory(ancestor, request, warnings)?;
                let mut directory = ancestor.to_path_buf();
                while let Some(component) = components.next() {
                    if request.cancel.is_cancelled() {
                        return Err(SearchError::Cancelled);
                    }
                    directory.push(component.as_os_str());
                    if components.peek().is_some() {
                        rules.load_directory(&directory, request, warnings)?;
                    }
                }
            }
        }
        Ok(rules)
    }

    fn load_directory(
        &mut self,
        directory: &Path,
        request: &SearchRequest,
        warnings: &mut Vec<String>,
    ) -> Result<(), SearchError> {
        let cancel = &request.cancel;
        let relative = normalized_relative(directory, &request.ignore_base);
        let relative_start = relative.len() + usize::from(!relative.is_empty());
        for name in [".gitignore", ".ignore"] {
            if cancel.is_cancelled() {
                return Err(SearchError::Cancelled);
            }
            let path = directory.join(name);
            // Probe the entry without following symlinks. Only authorized
            // ignore sources may be opened or read.
            if fs::symlink_metadata(&path).is_err() || !request.allows_file(&path) {
                continue;
            }
            let Ok(file) = File::open(&path) else {
                continue;
            };
            let mut reader = BufReader::new(file);
            let mut line_bytes = Vec::new();
            let mut parsed = Vec::new();
            let mut skip_source = false;
            loop {
                if cancel.is_cancelled() {
                    return Err(SearchError::Cancelled);
                }
                let line_kind = match read_bounded_line(
                    &mut reader,
                    &mut line_bytes,
                    MAX_IGNORE_LINE_BYTES,
                    cancel,
                ) {
                    Ok(line) => line,
                    Err(SearchError::Cancelled) => return Err(SearchError::Cancelled),
                    Err(SearchError::Io) => {
                        skip_source = true;
                        break;
                    }
                    Err(error) => return Err(error),
                };
                match line_kind {
                    StreamLine::Eof => break,
                    StreamLine::Oversized(_) => {
                        push_bounded_warning(
                            warnings,
                            format!(
                                "Skipping oversized ignore file {} (limit {} bytes per rule)",
                                display_path(&path),
                                MAX_IGNORE_LINE_BYTES
                            ),
                        );
                        skip_source = true;
                        break;
                    }
                    StreamLine::Retained(_) => {
                        let Ok(line) = std::str::from_utf8(&line_bytes) else {
                            skip_source = true;
                            break;
                        };
                        if let Some(rule) = parse_ignore_rule(line, relative_start) {
                            if parsed.len() >= MAX_IGNORE_RULES {
                                push_bounded_warning(
                                    warnings,
                                    format!(
                                        "Skipping oversized ignore file {} (more than {} rules)",
                                        display_path(&path),
                                        MAX_IGNORE_RULES
                                    ),
                                );
                                skip_source = true;
                                break;
                            }
                            parsed.push(rule);
                        }
                    }
                }
            }
            if !skip_source {
                if self.rules.len().saturating_add(parsed.len()) > MAX_IGNORE_RULES {
                    push_bounded_warning(
                        warnings,
                        format!(
                            "Skipping oversized ignore file {} (more than {} inherited rules)",
                            display_path(&path),
                            MAX_IGNORE_RULES
                        ),
                    );
                } else {
                    self.rules.extend(parsed);
                }
            }
        }
        Ok(())
    }

    fn matches(
        &self,
        path: &Path,
        is_directory: bool,
        request: &SearchRequest,
    ) -> Result<bool, SearchError> {
        if self.rules.is_empty() {
            return Ok(false);
        }
        let relative = normalized_relative(path, &request.ignore_base);
        for batch in self.rules.rchunks(32) {
            request.check_cancel()?;
            if let Some(rule) = batch
                .iter()
                .rev()
                .find(|rule| rule.matches(&relative[rule.relative_start..], is_directory))
            {
                return Ok(!rule.negated);
            }
        }
        Ok(false)
    }
}

impl IgnoreRule {
    fn matches(&self, relative: &str, is_directory: bool) -> bool {
        if self.directory {
            let directories = if is_directory {
                relative
            } else if let Some((parent, _)) = relative.rsplit_once('/') {
                parent
            } else {
                return false;
            };
            if self.path_pattern {
                return self.pattern.matches(directories)
                    || directories
                        .match_indices('/')
                        .any(|(end, _)| self.pattern.matches(&directories[..end]));
            }
            return directories
                .split('/')
                .any(|name| self.pattern.matches(name));
        }
        self.pattern.matches(if self.path_pattern {
            relative
        } else {
            basename(relative)
        })
    }
}

fn parse_ignore_rule(line: &str, relative_start: usize) -> Option<IgnoreRule> {
    let line = trim_ignore_whitespace(line);
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (negated, line) = if let Some(stripped) = line.strip_prefix('!') {
        (true, stripped)
    } else {
        (false, line)
    };
    let pattern = line.trim_matches('/');
    (!pattern.is_empty()).then(|| IgnoreRule {
        relative_start,
        directory: line.ends_with('/'),
        negated,
        path_pattern: line.starts_with('/') || pattern.contains('/'),
        pattern: Wildcard::new(pattern.to_owned(), false),
    })
}

fn trim_ignore_whitespace(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b' ' | b'\t') {
        let mut backslashes = 0usize;
        let mut index = end - 1;
        while index > 0 && bytes[index - 1] == b'\\' {
            backslashes += 1;
            index -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &line[..end]
}

struct Wildcard {
    pattern: String,
    prefix_len: usize,
    basename: bool,
    suffix_only: bool,
    compiled: Option<Vec<WildcardStep>>,
}

impl Wildcard {
    fn new(mut pattern: String, compile: bool) -> Self {
        let basename = pattern
            .strip_prefix("**/")
            .is_some_and(|rest| !rest.contains(['/', '\\', '[']) && !rest.contains("**"));
        if basename {
            pattern.drain(..3);
        }
        let prefix_len = pattern.find(['*', '?', '[', '\\']).unwrap_or(pattern.len());
        let suffix_only = pattern
            .strip_prefix('*')
            .is_some_and(|rest| !rest.contains(['*', '?', '[', '\\', '/']));
        let compiled = (compile && prefix_len < pattern.len() && !suffix_only)
            .then(|| wildcard_steps(&pattern.as_bytes()[prefix_len..]).collect());
        Self {
            pattern,
            prefix_len,
            basename,
            suffix_only,
            compiled,
        }
    }

    fn matches(&self, value: &str) -> bool {
        let value = if self.basename {
            basename(value)
        } else {
            value
        };
        if self.suffix_only {
            return !value.contains('/') && value.ends_with(&self.pattern[1..]);
        }
        let Some(suffix) = value.strip_prefix(&self.pattern[..self.prefix_len]) else {
            return false;
        };
        let pattern = &self.pattern.as_bytes()[self.prefix_len..];
        if pattern.is_empty() {
            return suffix.is_empty();
        }
        if let Some(steps) = &self.compiled {
            wildcard_match(pattern, suffix.as_bytes(), steps.iter().copied())
        } else {
            wildcard_match(pattern, suffix.as_bytes(), wildcard_steps(pattern))
        }
    }
}

#[derive(Clone, Copy)]
enum WildcardStep {
    Directories,
    Path,
    Component,
    Byte,
    Literal(u8),
    Class(usize),
}

fn wildcard_steps(pattern: &[u8]) -> impl Iterator<Item = WildcardStep> + '_ {
    let mut index = 0;
    std::iter::from_fn(move || {
        let rest = pattern.get(index..)?;
        let &first = rest.first()?;
        let (step, size) = if rest.starts_with(b"**/") {
            (WildcardStep::Directories, 3)
        } else if rest.starts_with(b"**") {
            (WildcardStep::Path, 2)
        } else if first == b'*' {
            (WildcardStep::Component, 1)
        } else if let Some(literal) = escaped_literal(pattern, index) {
            (WildcardStep::Literal(literal), 2)
        } else if first == b'?' {
            (WildcardStep::Byte, 1)
        } else if let Some((_, end)) = bracket_class_matches(pattern, index, 0) {
            (WildcardStep::Class(index), end - index)
        } else {
            (WildcardStep::Literal(first), 1)
        };
        index += size;
        Some(step)
    })
}

fn wildcard_match(pattern: &[u8], value: &[u8], steps: impl Iterator<Item = WildcardStep>) -> bool {
    let mut states = vec![false; value.len() + 1];
    let mut next = vec![false; value.len() + 1];
    states[0] = true;
    for step in steps {
        next.fill(false);
        match step {
            WildcardStep::Directories => {
                let mut reachable = false;
                for index in 0..=value.len() {
                    reachable |= states[index];
                    next[index] |= states[index];
                    if reachable && value.get(index) == Some(&b'/') {
                        next[index + 1] = true;
                    }
                }
            }
            WildcardStep::Path | WildcardStep::Component => {
                let mut reachable = false;
                for index in 0..=value.len() {
                    reachable |= states[index];
                    next[index] = reachable;
                    if matches!(step, WildcardStep::Component) && value.get(index) == Some(&b'/') {
                        reachable = false;
                    }
                }
            }
            WildcardStep::Byte => {
                for (index, &byte) in value.iter().enumerate() {
                    next[index + 1] = states[index] && byte != b'/';
                }
            }
            WildcardStep::Literal(literal) => {
                for (index, &byte) in value.iter().enumerate() {
                    next[index + 1] = states[index] && byte == literal;
                }
            }
            WildcardStep::Class(start) => {
                for (index, &byte) in value.iter().enumerate() {
                    if states[index] && byte != b'/' {
                        next[index + 1] = bracket_class_matches(pattern, start, byte)
                            .is_some_and(|(matched, _)| matched);
                    }
                }
            }
        }
        std::mem::swap(&mut states, &mut next);
    }
    states[value.len()]
}

fn escaped_literal(pattern: &[u8], start: usize) -> Option<u8> {
    (pattern.get(start) == Some(&b'\\')).then(|| pattern.get(start + 1).copied())?
}

fn bracket_class_matches(pattern: &[u8], start: usize, value: u8) -> Option<(bool, usize)> {
    if pattern.get(start) != Some(&b'[') || pattern.get(start + 1) == Some(&b']') {
        return None;
    }
    let mut index = start + 1;
    let negated = matches!(pattern.get(index), Some(b'!' | b'^'));
    if negated {
        index += 1;
    }
    let mut matched = false;
    while index < pattern.len() {
        if pattern[index] == b']' {
            return Some((if negated { !matched } else { matched }, index + 1));
        }
        if index + 2 < pattern.len() && pattern[index + 1] == b'-' && pattern[index + 2] != b']' {
            let (lower, upper) = if pattern[index] <= pattern[index + 2] {
                (pattern[index], pattern[index + 2])
            } else {
                (pattern[index + 2], pattern[index])
            };
            matched |= lower <= value && value <= upper;
            index += 3;
        } else {
            matched |= pattern[index] == value;
            index += 1;
        }
    }
    None
}

#[cfg(test)]
mod read_in_code_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::{hint::black_box, time::Instant};

    fn request(dir: &Path) -> SearchRequest {
        SearchRequest {
            permission: PermissionPlane::new(hya_tool::PermissionRules::new(vec![
                hya_tool::Rule::new(Action::Grep, "*", hya_tool::Mode::Allow),
            ]))
            .0,
            search_root: dir.to_path_buf(),
            explicit_file: None,
            ignore_base: dir.to_path_buf(),
            glob: None,
            matcher: Regex::new("needle").unwrap(),
            block_matcher: None,
            ascii_literal: true,
            limit: 500,
            context: 0,
            cancel: CancellationToken::new(),
            runtime: Handle::current(),
        }
    }

    #[tokio::test]
    #[ignore = "serial release baseline"]
    async fn read_in_code_grep_workers() {
        let empty = tempfile::tempdir().unwrap();
        let small = tempfile::tempdir().unwrap();
        for i in 0..32 {
            std::fs::write(small.path().join(format!("{i}.txt")), "haystack\nneedle\n").unwrap();
        }
        let workers = thread::available_parallelism()
            .unwrap()
            .get()
            .min(MAX_SCAN_WORKERS);
        for sample in 0..5 {
            let mut queue = 0.;
            let mut dispatch = 0.;
            let mut empty_walk = 0.;
            let mut small_walk = 0.;
            for _ in 0..100 {
                let input = request(empty.path());
                let t = Instant::now();
                thread::scope(|scope| drop(black_box(ScanQueue::new(scope, &input))));
                queue += t.elapsed().as_secs_f64();

                let t = Instant::now();
                tokio::task::spawn_blocking(|| black_box(())).await.unwrap();
                dispatch += t.elapsed().as_secs_f64();

                let input = request(empty.path());
                let t = Instant::now();
                let result = run_native_search(input).await.unwrap();
                empty_walk += t.elapsed().as_secs_f64();
                assert!(result.matches.is_empty());

                let input = request(small.path());
                let t = Instant::now();
                let result = run_native_search(input).await.unwrap();
                small_walk += t.elapsed().as_secs_f64();
                assert_eq!(result.matches.len(), 32);
            }
            println!(
                "grep sample={sample} workers={workers} queue_us={:.3} dispatch_us={:.3} empty_us={:.3} small_us={:.3}",
                queue * 1e4,
                dispatch * 1e4,
                empty_walk * 1e4,
                small_walk * 1e4
            );
        }
    }
}
