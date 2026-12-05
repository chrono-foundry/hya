//! Standard pure-Rust `grep` tool for `hya-core`.
//!
//! Performs regex or literal traversal with `.gitignore` / `.ignore` respect,
//! [`crate::tool::ProjectScope`] enforcement, [`crate::tool::Action::Grep`]
//! permission checks, cooperative cancellation, and coding output capping
//! (`grep_budget` via [`crate::tool::ToolResultPolicy::Coding`]). Contains zero
//! hashline logic and zero external process dependencies.

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::Poll;

use crate::core_kernel::output_cap::{cap_tool_output_with_policy, serialized_string_len};
use crate::core_kernel::{line_window::BUFFER_BYTES, scan_pool};
use crate::tool::path::{display_path, resolve_file};
use crate::tool::permission_batch::BatchSnapshot;
use crate::tool::{
    Action, Mode, PermissionPolicy, ProjectScope, Resource, Tool, ToolCtx, ToolError,
    ToolResultPolicy,
};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::ToolSchema;
use memchr::{memchr2, memrchr2};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{
    MAX_CODING_OUTPUT_BYTES, check_cancel, closed_obj_schema, truncate_utf8, workdir_normalized,
};

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const MAX_CONTEXT: usize = 5;
const MAX_DISPLAY_ROWS: usize = 2000;
const MAX_DISPLAY_GROUPS: usize = 100;
const MAX_WARNING_COUNT: usize = 16;
const MAX_WARNING_BYTES: usize = 4096;
const MAX_GLOB_BYTES: usize = 4096;
const SCAN_STEPS_PER_TURN: usize = 32;
const MAX_GREP_LOGICAL_LINE_BYTES: usize = 1024 * 1024;
const MAX_IGNORE_BYTES: u64 = 1024 * 1024;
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
                    "description": "Literal text when literal: true; otherwise Rust regex (no look-around or backreferences). Escape literal ( ) [ ] { } . + * ? | ^ $ in regex mode."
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
                    "description": "Maximum matched lines to return (1–200, default 50); values above 200 are clamped"
                }
            }),
            &["pattern"],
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
            reject_null_fields(&input)?;
            let input: GrepArgs = super::args(input)?;
            let (context, context_note) = clamp_context(input.context);
            let (limit, limit_note) = clamp_limit(input.limit)?;
            let clamp_note = join_clamp_notes(context_note.as_deref(), limit_note.as_deref());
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
                    || !expression
                        .contains(['^', '$', '\\', '.', '[', '(', '*', '+', '?', '{', '|']));
            let block_matcher = (context == 0
                && (literal || !expression.contains(['^', '$', '\\'])))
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
            let target =
                PermissionPolicy::resolve_subject_path(&root).unwrap_or_else(|| root.clone());
            let mut scope = ProjectScope::for_ctx(ctx).roots().to_vec();
            // Authorize the pinned target before probing its type, with the same
            // kind-blind parent pattern used for all search targets.
            let external =
                (!scope.iter().any(|base| target.starts_with(base))).then(|| ExternalScan {
                    approved_directory: target
                        .parent()
                        .unwrap_or_else(|| Path::new("/"))
                        .to_path_buf(),
                    project_roots: scope.clone(),
                });
            if let Some(external) = &external {
                ctx.permission
                    .assert(
                        Action::ExternalDirectory,
                        Resource::Path(display_path(&external.approved_directory.join("*"))),
                    )
                    .await?;
            }
            check_cancel(ctx)?;

            let metadata_path = target.clone();
            let metadata = scan_pool::schedule(move || Poll::Ready(fs::metadata(&metadata_path)))
                .await
                .map_err(std::io::Error::other)??;
            check_cancel(ctx)?;
            let (search_root, explicit_file) = if metadata.is_dir() {
                permission
                    .assert(Action::Grep, Resource::Glob(input.pattern.clone()))
                    .await?;
                if external.is_some() {
                    scope.push(target.clone());
                }
                (root.clone(), None)
            } else if metadata.is_file() {
                permission
                    .assert(Action::Grep, file_resource(&root))
                    .await?;
                let parent = root
                    .parent()
                    .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
                if let Some(external) = &external {
                    scope.push(external.approved_directory.clone());
                }
                (parent, Some((root, target)))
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

            let source = GREP_POLICY.try_with(Arc::clone).ok();
            let permission = ScanPermission::new(source, &permission, &workdir, external).await;
            let mut search = run_native_search(SearchRequest {
                permission: permission.clone(),
                scope,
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
            })
            .await?;
            check_cancel(ctx)?;

            let mut permission = permission;
            permission.refresh();
            search.filter_results(&permission);

            let mut warnings: Vec<_> = search
                .warnings
                .into_iter()
                .map(|warning| warning.text)
                .collect();
            if let Some(note) = &limit_note {
                warnings.insert(0, note.clone());
            }
            if let Some(note) = &context_note {
                warnings.insert(0, note.clone());
            }
            if search.total == 0 {
                return Ok(cap_tool_output_with_policy(
                    no_matches(&input.pattern, warnings, clamp_note.as_deref()),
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
            let mut display_truncated = false;

            for hit in search.matches {
                check_cancel(ctx)?;
                let FileHit { path, file, .. } = hit;
                if file.matches.is_empty() {
                    continue;
                }
                if groups.len() >= MAX_DISPLAY_GROUPS || total_rows >= MAX_DISPLAY_ROWS {
                    display_truncated = true;
                    break;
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
                if let Some(note) = &clamp_note {
                    summary_with_file.push_str(&format!(" ({note})"));
                }
                let summary_serialized =
                    serialized_string_len(&summary_with_file).saturating_sub(2);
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
            if let Some(note) = &clamp_note {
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
        })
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

fn clamp_limit(limit: Option<usize>) -> Result<(usize, Option<String>), ToolError> {
    let requested = limit.unwrap_or(DEFAULT_LIMIT);
    if requested == 0 {
        return Err(ToolError::Input(format!(
            "limit must be at least 1 (max {MAX_LIMIT})"
        )));
    }
    if requested > MAX_LIMIT {
        return Ok((
            MAX_LIMIT,
            Some(format!(
                "limit clamped to {MAX_LIMIT}: requested {requested}, allowed 1–{MAX_LIMIT}"
            )),
        ));
    }
    Ok((requested, None))
}

fn join_clamp_notes(context_note: Option<&str>, limit_note: Option<&str>) -> Option<String> {
    match (context_note, limit_note) {
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
        (Some(note), None) | (None, Some(note)) => Some(note.to_string()),
        (None, None) => None,
    }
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

type PolicySource = Arc<dyn Fn() -> Option<Arc<dyn BatchSnapshot>> + Send + Sync>;

tokio::task_local! {
    static GREP_POLICY: PolicySource;
}

/// Supply the live compiled policy reader without changing the Native ABI tool context.
pub async fn with_grep_policy<T>(
    source: impl Fn() -> Option<Arc<dyn BatchSnapshot>> + Send + Sync + 'static,
    execute: impl Future<Output = T>,
) -> T {
    GREP_POLICY.scope(Arc::new(source), execute).await
}

#[derive(Clone)]
struct ExternalScan {
    approved_directory: PathBuf,
    project_roots: Vec<PathBuf>,
}

impl ExternalScan {
    fn allows(&self, snapshot: &dyn BatchSnapshot, canonical: &Path) -> bool {
        if self
            .project_roots
            .iter()
            .any(|root| canonical.starts_with(root))
        {
            return true;
        }
        let directory = canonical.parent().unwrap_or_else(|| Path::new("/"));
        // The initial check can approve a scope once. Keep that approval
        // for the scan while honoring an explicit deny of it or a descendant.
        snapshot.external_directory_mode(&self.approved_directory) != Mode::Deny
            && (directory == self.approved_directory
                || snapshot.external_directory_mode(directory) != Mode::Deny)
    }
}

#[derive(Clone)]
enum ScanPermission {
    Compiled {
        source: PolicySource,
        snapshot: Option<Arc<dyn BatchSnapshot>>,
        initial_generation: u64,
        workdir: PathBuf,
        canonical_workdir: Option<PathBuf>,
        external: Option<ExternalScan>,
    },
    Direct(Arc<dyn Fn(&Resource) -> Mode + Send + Sync>),
}

impl ScanPermission {
    async fn new(
        source: Option<PolicySource>,
        plane: &crate::tool::PermissionPlane,
        workdir: &Path,
        external: Option<ExternalScan>,
    ) -> Self {
        if let Some(source) = source
            && let Some(snapshot) = source()
        {
            return Self::Compiled {
                source,
                initial_generation: snapshot.generation(),
                snapshot: Some(snapshot),
                workdir: workdir.to_path_buf(),
                canonical_workdir: PermissionPolicy::resolve_subject_path(workdir),
                external,
            };
        }
        Self::Direct(Arc::new(plane.grep_resource_check().await))
    }

    fn refresh(&mut self) -> bool {
        if let Self::Compiled {
            source, snapshot, ..
        } = self
        {
            let previous = snapshot.as_ref().map(|snapshot| snapshot.generation());
            *snapshot = source();
            return previous != snapshot.as_ref().map(|snapshot| snapshot.generation());
        }
        false
    }

    fn allows_file(&self, path: &Path, canonical: &Path, explicit: bool) -> bool {
        let (mode, allow_once) = match self {
            Self::Compiled {
                snapshot: Some(snapshot),
                initial_generation,
                workdir,
                canonical_workdir,
                external,
                ..
            } => {
                if external
                    .as_ref()
                    .is_some_and(|external| !external.allows(snapshot.as_ref(), canonical))
                {
                    return false;
                }
                (
                    snapshot.grep_path_mode(
                        path,
                        Some(canonical),
                        workdir,
                        canonical_workdir.as_deref(),
                    ),
                    explicit && snapshot.generation() == *initial_generation,
                )
            }
            Self::Compiled { snapshot: None, .. } => return false,
            Self::Direct(check) => {
                let mode = check(&file_resource(path));
                // The descriptor is opened at this resolved path. Include that
                // spelling even if the original path has since been replaced.
                let canonical_mode = if path == canonical {
                    mode
                } else {
                    check(&file_resource(canonical))
                };
                if mode == Mode::Deny || canonical_mode == Mode::Deny {
                    return false;
                }
                (mode, explicit)
            }
        };
        mode == Mode::Allow || (allow_once && mode == Mode::Ask)
    }

    fn denies_subtree(&self, directory: &Path) -> bool {
        match self {
            Self::Compiled {
                snapshot: Some(snapshot),
                workdir,
                ..
            } => snapshot.denies_grep_subtree(directory, workdir),
            Self::Compiled { snapshot: None, .. } => true,
            Self::Direct(_) => false,
        }
    }
}

struct SearchRequest {
    permission: ScanPermission,
    scope: Vec<PathBuf>,
    search_root: PathBuf,
    explicit_file: Option<(PathBuf, PathBuf)>,
    ignore_base: PathBuf,
    glob: Option<String>,
    matcher: Regex,
    block_matcher: Option<regex::bytes::Regex>,
    ascii_literal: bool,
    limit: usize,
    context: usize,
    cancel: CancellationToken,
}

impl SearchRequest {
    fn candidate(&self, path: &Path) -> Option<PathBuf> {
        let canonical = fs::canonicalize(path.parent()?)
            .ok()?
            .join(path.file_name()?);
        self.scope
            .iter()
            .any(|root| canonical.starts_with(root))
            .then_some(canonical)
    }

    fn check_cancel(&self) -> Result<(), SearchError> {
        if self.cancel.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        Ok(())
    }
}

struct FileHit {
    path: PathBuf,
    canonical: PathBuf,
    explicit: bool,
    file: FileMatches,
    count: usize,
    truncated: bool,
}

struct ScanWarning {
    path: PathBuf,
    canonical: PathBuf,
    explicit: bool,
    text: String,
}

#[derive(Default)]
struct SearchResult {
    matches: Vec<FileHit>,
    total: usize,
    truncated: bool,
    warnings: Vec<ScanWarning>,
}

impl SearchResult {
    fn retain(&mut self, scan: FileScan, request: &SearchRequest) {
        let FileScan {
            path,
            canonical,
            explicit,
            scan,
            ..
        } = scan;
        let mut file = scan.file;
        if file.oversized {
            push_scan_warning(
                &mut self.warnings,
                &path,
                &canonical,
                explicit,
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
        let count = file.matches.len();
        self.total += count;
        file.matches.retain(|line| *line <= file.display_lines);
        if let Some(last) = file.matches.last() {
            let end = last.saturating_add(request.context);
            file.rows.retain(|(line, _)| *line <= end);
            file.first_omitted = file.first_omitted.filter(|line| *line <= end);
        }
        if count != 0 || self.truncated {
            self.matches.push(FileHit {
                path,
                canonical,
                explicit,
                file,
                count,
                truncated: self.truncated,
            });
        }
    }

    fn filter_results(&mut self, permission: &ScanPermission) {
        self.matches
            .retain(|hit| permission.allows_file(&hit.path, &hit.canonical, hit.explicit));
        self.warnings.retain(|warning| {
            permission.allows_file(&warning.path, &warning.canonical, warning.explicit)
        });
        self.total = self.matches.iter().map(|hit| hit.count).sum();
        self.truncated = self.matches.iter().any(|hit| hit.truncated);
    }
}

#[cfg_attr(test, derive(Debug))]
enum SearchError {
    Cancelled,
    Io,
    Worker(String),
}

async fn run_native_search(mut request: SearchRequest) -> Result<SearchResult, ToolError> {
    let cancel = request.cancel.clone();
    request.cancel = cancel.child_token();
    let _cancel_on_drop = request.cancel.clone().drop_guard();
    let mut pending = Some(request);
    let mut search = None;
    let receiver = scan_pool::schedule(move || {
        if let Some(request) = pending.take() {
            search = Some(Search::new(request)?);
        }
        let Some(search) = search.as_mut() else {
            unreachable!("grep scan was initialized")
        };
        search.advance()
    });
    let result = tokio::select! {
        result = receiver => result.map_err(|error| SearchError::Worker(error.to_string())),
        _ = cancel.cancelled() => return Err(ToolError::Cancelled),
    };
    match result.and_then(|result| result) {
        Ok(result) => Ok(result),
        Err(SearchError::Cancelled) => Err(ToolError::Cancelled),
        Err(SearchError::Io) => Err(ToolError::Other("grep worker failed while reading".into())),
        Err(SearchError::Worker(error)) => {
            Err(ToolError::Other(format!("grep worker failed: {error}")))
        }
    }
}

struct DirectoryScan {
    path: PathBuf,
    canonical: PathBuf,
    entries: Option<fs::ReadDir>,
    sorted: BTreeMap<OsString, fs::DirEntry>,
    inherited_rule_count: usize,
}

struct Search {
    request: SearchRequest,
    glob: Option<Glob>,
    result: SearchResult,
    rules: IgnoreRules,
    directories: Vec<DirectoryScan>,
    file: Option<FileScan>,
}

impl Search {
    fn new(mut request: SearchRequest) -> Result<Self, SearchError> {
        request.check_cancel()?;
        request.permission.refresh();
        let mut search = Self {
            glob: request
                .glob
                .as_deref()
                .map(|pattern| Glob::new(pattern, &request)),
            request,
            result: SearchResult::default(),
            rules: IgnoreRules::default(),
            directories: Vec::new(),
            file: None,
        };
        let request = &search.request;
        if request.explicit_file.is_none()
            && request.permission.denies_subtree(&request.search_root)
        {
            return Ok(search);
        }
        search.rules = IgnoreRules::from_ancestor(
            &request.ignore_base,
            &request.search_root,
            request,
            &mut search.result.warnings,
        )?;
        if let Some((path, canonical)) = &request.explicit_file {
            search.rules.load_directory(
                &request.search_root,
                request,
                &mut search.result.warnings,
            )?;
            if search.matches_file(path)? {
                // The concrete path was already authorized by the interactive
                // assert, which can approve an explicit file once.
                search.file = FileScan::open(path.clone(), canonical.clone(), true, request);
            }
        } else {
            search.enter_directory(request.search_root.clone())?;
        }
        Ok(search)
    }

    fn enter_directory(&mut self, path: PathBuf) -> Result<(), SearchError> {
        let Ok(canonical) = fs::canonicalize(&path) else {
            return Ok(());
        };
        if !self
            .request
            .scope
            .iter()
            .any(|root| canonical.starts_with(root))
        {
            return Ok(());
        }
        let inherited_rule_count = self.rules.rules.len();
        self.rules
            .load_directory(&path, &self.request, &mut self.result.warnings)?;
        self.directories.push(DirectoryScan {
            path,
            entries: fs::read_dir(&canonical).ok(),
            canonical,
            sorted: BTreeMap::new(),
            inherited_rule_count,
        });
        Ok(())
    }

    fn matches_file(&self, path: &Path) -> Result<bool, SearchError> {
        Ok(!self.rules.matches(path, false, &self.request)?
            && self
                .glob
                .as_ref()
                .is_none_or(|glob| glob.allows(path, &self.request.search_root)))
    }

    fn refresh_policy(&mut self) -> bool {
        if self.request.permission.refresh() {
            self.result.filter_results(&self.request.permission);
            return true;
        }
        false
    }

    fn advance(&mut self) -> Poll<Result<SearchResult, SearchError>> {
        self.refresh_policy();
        if self.file.as_ref().is_some_and(|file| {
            !self
                .request
                .permission
                .allows_file(&file.path, &file.canonical, file.explicit)
        }) {
            self.file = None;
        }
        for _ in 0..SCAN_STEPS_PER_TURN {
            self.request.check_cancel()?;
            if self.result.truncated {
                break;
            }
            if let Some(file) = &mut self.file {
                if file.advance(&self.request) {
                    let Some(mut file) = self.file.take() else {
                        unreachable!("finished grep file")
                    };
                    file.scan.finish_partial(true, &self.request);
                    // A lookahead match can end the scan. Free any slots
                    // revoked during this turn before applying the limit.
                    let can_truncate = file.scan.file.extra_match
                        || file.scan.file.matches.len() > self.request.limit - self.result.total;
                    if !can_truncate
                        || !self.refresh_policy()
                        || self.request.permission.allows_file(
                            &file.path,
                            &file.canonical,
                            file.explicit,
                        )
                    {
                        self.result.retain(file, &self.request);
                    }
                }
                continue;
            }

            let Some(directory) = self.directories.last_mut() else {
                break;
            };
            if let Some(entries) = &mut directory.entries {
                match entries.next() {
                    Some(Ok(entry)) => {
                        let name = entry.file_name();
                        if !name.as_encoded_bytes().starts_with(b".") {
                            directory.sorted.insert(name, entry);
                        }
                    }
                    Some(Err(_)) => {}
                    None => directory.entries = None,
                }
                continue;
            }

            let Some((name, entry)) = directory.sorted.pop_first() else {
                self.rules.rules.truncate(directory.inherited_rule_count);
                self.directories.pop();
                continue;
            };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = directory.path.join(&name);
            let canonical = directory.canonical.join(name);
            if file_type.is_dir() {
                if !self.request.permission.denies_subtree(&path)
                    && !self.rules.matches(&path, true, &self.request)?
                {
                    self.enter_directory(path)?;
                }
            } else if file_type.is_file() && self.matches_file(&path)? {
                self.file = FileScan::open(path, canonical, false, &self.request);
            }
        }
        if self.result.truncated || (self.file.is_none() && self.directories.is_empty()) {
            Poll::Ready(Ok(std::mem::take(&mut self.result)))
        } else {
            Poll::Pending
        }
    }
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

#[derive(Default)]
struct LineScan {
    file: FileMatches,
    before: VecDeque<(usize, Option<String>)>,
    // The matcher splits at lone CRs. Display retains embedded CRs in an
    // LF-delimited row, as in the original tool.
    partial_row: Option<Option<Vec<u8>>>,
    line: usize,
    row_bytes: usize,
}

impl LineScan {
    fn visit(&mut self, bytes: Option<&[u8]>, end: LineEnd, request: &SearchRequest) {
        self.line += 1;
        self.file.oversized |= bytes.is_none();
        if self.display_complete(request) {
            return;
        }
        let text = bytes.map(String::from_utf8_lossy);
        if !self.file.extra_match
            && text
                .as_deref()
                .is_some_and(|text| request.matcher.is_match(text))
        {
            if self.file.matches.len() < request.limit {
                self.file.matches.push(self.line);
                for (line, text) in self.before.drain(..) {
                    if line + request.context >= self.line {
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
            self.finish_partial(end == LineEnd::Eof, request);
        } else {
            self.display_line(text, request);
        }
    }

    fn finish_partial(&mut self, eof: bool, request: &SearchRequest) {
        if let Some(row) = self.partial_row.take() {
            self.display_line(
                row.as_deref().map(|row| {
                    let row = if eof {
                        row.strip_suffix(b"\r").unwrap_or(row)
                    } else {
                        row
                    };
                    String::from_utf8_lossy(row)
                }),
                request,
            );
        }
    }

    fn display_line(&mut self, text: Option<Cow<'_, str>>, request: &SearchRequest) {
        self.file.display_lines += 1;
        let line = self.file.display_lines;
        let context = request.context;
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

    fn display_complete(&self, request: &SearchRequest) -> bool {
        self.file.extra_match
            && self
                .file
                .matches
                .last()
                .is_some_and(|last| self.file.display_lines >= last + request.context)
    }
}

struct FileScan {
    path: PathBuf,
    canonical: PathBuf,
    explicit: bool,
    reader: BufReader<File>,
    scan: LineScan,
    line: Vec<u8>,
    oversized: bool,
    trailing_cr: bool,
}

impl FileScan {
    fn open(
        path: PathBuf,
        canonical: PathBuf,
        explicit: bool,
        request: &SearchRequest,
    ) -> Option<Self> {
        if binary_extension(&path) || !request.permission.allows_file(&path, &canonical, explicit) {
            return None;
        }
        let mut reader = BufReader::with_capacity(BUFFER_BYTES, open_regular(&canonical)?);
        let sample = reader.fill_buf().ok()?;
        if is_binary(&sample[..sample.len().min(4096)]) {
            return None;
        }
        Some(Self {
            path,
            canonical,
            explicit,
            reader,
            scan: LineScan::default(),
            line: Vec::new(),
            oversized: false,
            trailing_cr: false,
        })
    }

    /// Process one buffer fill, carrying a partial logical line across turns.
    fn advance(&mut self, request: &SearchRequest) -> bool {
        let Ok(mut chunk) = self.reader.fill_buf() else {
            return true;
        };
        let consumed = chunk.len();
        let scan = &mut self.scan;
        if self.trailing_cr {
            let end = if let Some(rest) = chunk.strip_prefix(b"\n") {
                chunk = rest;
                LineEnd::Lf
            } else {
                LineEnd::Cr
            };
            scan.visit((!self.oversized).then_some(&self.line), end, request);
            self.line.clear();
            self.oversized = false;
            self.trailing_cr = false;
        }
        if consumed == 0 {
            if self.oversized || !self.line.is_empty() {
                scan.visit(
                    (!self.oversized).then_some(&self.line),
                    LineEnd::Eof,
                    request,
                );
            }
            return true;
        }

        let (safe, trailing_cr) = match chunk.strip_suffix(b"\r") {
            Some(safe) => (safe, true),
            None => (chunk, false),
        };
        self.trailing_cr = trailing_cr;
        let block_end = memrchr2(b'\r', b'\n', safe).map_or(0, |end| end + 1);
        let (mut block, rest) = safe.split_at(block_end);
        let fast_negative = !block.is_empty()
            && self.line.is_empty()
            && !self.oversized
            && scan.line == scan.file.display_lines
            && request.block_matcher.as_ref().is_some_and(|matcher| {
                (request.ascii_literal || std::str::from_utf8(block).is_ok())
                    && !matcher.is_match(block)
            })
            && (!block.contains(&b'\r')
                || (block.last() != Some(&b'\r')
                    && !block
                        .windows(2)
                        .any(|pair| pair[0] == b'\r' && pair[1] != b'\n')));
        if fast_negative {
            let lines = memchr::memchr_iter(b'\n', block).count();
            scan.line += lines;
            scan.file.display_lines += lines;
        } else {
            while let Some(index) = memchr2(b'\r', b'\n', block) {
                let crlf = block[index..].starts_with(b"\r\n");
                let end = if block[index] == b'\n' || crlf {
                    LineEnd::Lf
                } else {
                    LineEnd::Cr
                };
                let bytes = &block[..index];
                if self.line.is_empty() && !self.oversized {
                    scan.visit(Some(bytes), end, request);
                } else {
                    append_scan_line(&mut self.line, bytes, &mut self.oversized);
                    scan.visit((!self.oversized).then_some(&self.line), end, request);
                    self.line.clear();
                    self.oversized = false;
                }
                block = &block[index + 1 + usize::from(crlf)..];
            }
        }
        append_scan_line(&mut self.line, rest, &mut self.oversized);
        self.reader.consume(consumed);
        false
    }
}

fn append_scan_line(line: &mut Vec<u8>, bytes: &[u8], oversized: &mut bool) {
    if !*oversized {
        if line.len() + bytes.len() <= MAX_GREP_LOGICAL_LINE_BYTES {
            line.extend_from_slice(bytes);
        } else {
            *oversized = true;
            line.clear();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineEnd {
    Lf,
    Cr,
    Eof,
}

enum StreamLine {
    Eof,
    Retained,
    Oversized,
}

fn read_ignore_line(
    reader: &mut impl BufRead,
    retained: &mut Vec<u8>,
    cancel: &CancellationToken,
) -> Result<StreamLine, SearchError> {
    retained.clear();
    loop {
        if cancel.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        let buffer = reader.fill_buf().map_err(|_| SearchError::Io)?;
        if buffer.is_empty() {
            return Ok(if retained.is_empty() {
                StreamLine::Eof
            } else {
                StreamLine::Retained
            });
        }
        let delimiter = memchr2(b'\r', b'\n', buffer);
        let content_end = delimiter.unwrap_or(buffer.len());
        if retained.len() + content_end > MAX_IGNORE_LINE_BYTES {
            return Ok(StreamLine::Oversized);
        }
        retained.extend_from_slice(&buffer[..content_end]);

        let Some(delimiter) = delimiter else {
            let consumed = buffer.len();
            reader.consume(consumed);
            continue;
        };
        let cr = buffer[delimiter] == b'\r';
        reader.consume(delimiter + 1);
        if cr && reader.fill_buf().map_err(|_| SearchError::Io)?.first() == Some(&b'\n') {
            reader.consume(1);
        }
        return Ok(StreamLine::Retained);
    }
}

fn open_regular(path: &Path) -> Option<File> {
    #[cfg(unix)]
    let file = open_without_symlinks(path)?;
    #[cfg(not(unix))]
    let file = {
        if !fs::symlink_metadata(path).ok()?.is_file() {
            return None;
        }
        File::open(path).ok()?
    };
    file.metadata().ok()?.is_file().then_some(file)
}

#[cfg(unix)]
fn open_without_symlinks(path: &Path) -> Option<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    const FLAGS: libc::c_int =
        libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    #[cfg(target_os = "linux")]
    {
        let name = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: open_how is the kernel's integer-only parameter struct.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = FLAGS as u64;
        how.resolve = libc::RESOLVE_NO_SYMLINKS;
        // SAFETY: openat2 receives a live NUL-terminated path and a valid open_how.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                libc::AT_FDCWD,
                name.as_ptr(),
                &how,
                size_of::<libc::open_how>(),
            )
        };
        if fd >= 0 {
            // SAFETY: openat2 returns a new, uniquely owned descriptor on success.
            return Some(unsafe { File::from_raw_fd(fd as libc::c_int) });
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOSYS) {
            return None;
        }
    }

    let mut directory = File::open("/").ok()?;
    let mut components = path.components().skip(1).peekable();
    while let Some(component) = components.next() {
        let name = CString::new(component.as_os_str().as_bytes()).ok()?;
        let flags = FLAGS
            | if components.peek().is_some() {
                libc::O_DIRECTORY
            } else {
                0
            };
        // SAFETY: the NUL-terminated component and borrowed descriptor live through openat.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return None;
        }
        // SAFETY: a successful openat returns a new, uniquely owned descriptor.
        directory = unsafe { File::from_raw_fd(fd) };
    }
    Some(directory)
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

fn push_scan_warning(
    warnings: &mut Vec<ScanWarning>,
    path: &Path,
    canonical: &Path,
    explicit: bool,
    text: String,
) {
    if warnings.len() >= MAX_WARNING_COUNT {
        return;
    }
    let remaining =
        MAX_WARNING_BYTES.saturating_sub(warnings.iter().map(|warning| warning.text.len()).sum());
    if remaining > 0 {
        warnings.push(ScanWarning {
            path: path.to_path_buf(),
            canonical: canonical.to_path_buf(),
            explicit,
            text: truncate_utf8(&text, remaining),
        });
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
        warnings: &mut Vec<ScanWarning>,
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
        warnings: &mut Vec<ScanWarning>,
    ) -> Result<(), SearchError> {
        let cancel = &request.cancel;
        let relative = normalized_relative(directory, &request.ignore_base);
        let relative_start = relative.len() + usize::from(!relative.is_empty());
        for name in [".gitignore", ".ignore"] {
            if cancel.is_cancelled() {
                return Err(SearchError::Cancelled);
            }
            let path = directory.join(name);
            if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
                continue;
            }
            let Some(canonical) = request.candidate(&path) else {
                continue;
            };
            if !request.permission.allows_file(&path, &canonical, false) {
                continue;
            }
            let Some(file) = open_regular(&canonical) else {
                continue;
            };
            let mut reader = BufReader::new(file.take(MAX_IGNORE_BYTES + 1));
            let mut line_bytes = Vec::new();
            let mut parsed = Vec::new();
            let mut skip_source = false;
            let mut lines = 0;
            loop {
                if cancel.is_cancelled() {
                    return Err(SearchError::Cancelled);
                }
                let line_kind = match read_ignore_line(&mut reader, &mut line_bytes, cancel) {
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
                    StreamLine::Oversized => {
                        push_scan_warning(
                            warnings,
                            &path,
                            &canonical,
                            false,
                            format!(
                                "Skipping oversized ignore file {} (limit {} bytes per rule)",
                                display_path(&path),
                                MAX_IGNORE_LINE_BYTES
                            ),
                        );
                        skip_source = true;
                        break;
                    }
                    StreamLine::Retained => {
                        let Ok(line) = std::str::from_utf8(&line_bytes) else {
                            skip_source = true;
                            break;
                        };
                        lines += 1;
                        if lines > MAX_IGNORE_RULES || reader.get_ref().limit() == 0 {
                            push_scan_warning(
                                warnings,
                                &path,
                                &canonical,
                                false,
                                format!(
                                    "Skipping oversized ignore file {} (limit {} bytes and {} lines)",
                                    display_path(&path),
                                    MAX_IGNORE_BYTES,
                                    MAX_IGNORE_RULES,
                                ),
                            );
                            skip_source = true;
                            break;
                        }
                        if let Some(rule) = parse_ignore_rule(line, relative_start) {
                            parsed.push(rule);
                        }
                    }
                }
            }
            if !skip_source {
                if self.rules.len().saturating_add(parsed.len()) > MAX_IGNORE_RULES {
                    push_scan_warning(
                        warnings,
                        &path,
                        &canonical,
                        false,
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
    use std::time::Instant;

    async fn benchmark_request(dir: &Path) -> SearchRequest {
        let plane = crate::tool::PermissionPlane::new(crate::tool::PermissionRules::new(vec![
            crate::tool::Rule::new(Action::Grep, "*", Mode::Allow),
        ]))
        .0;
        let mut request = request(dir);
        request.permission = ScanPermission::Direct(Arc::new(plane.grep_resource_check().await));
        request
    }

    fn request(dir: &Path) -> SearchRequest {
        SearchRequest {
            permission: ScanPermission::Direct(Arc::new(|_| Mode::Allow)),
            scope: vec![dir.canonicalize().unwrap()],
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
        }
    }

    async fn live_test_permission(
        root: &Path,
        external: Option<ExternalScan>,
    ) -> (crate::tool::PermissionPlane, ScanPermission) {
        use crate::tool::{PermissionPlane, PermissionRuleSpec, PermissionRules};
        let roots = external.as_ref().map_or_else(
            || vec![root.to_path_buf()],
            |external| external.project_roots.clone(),
        );
        let base = PermissionPlane::new(PermissionRules::default())
            .0
            .with_policy(PermissionPolicy::compile(PermissionRuleSpec::default()).unwrap())
            .with_permission_workdir(root.to_path_buf())
            .for_session(hya_native_v3_wire::domain::SessionId::new());
        let (_, live) = base.compile_batch_with_scan(
            &roots,
            &[],
            |mode| (0, mode, None),
            crate::tool::project_scope::resolve_path,
        );
        let permission =
            ScanPermission::new(Some(Arc::new(move || Some(live()))), &base, root, external).await;
        (base, permission)
    }

    #[tokio::test]
    async fn revoking_external_scope_blocks_opens_and_removes_hits_and_warnings() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = outside.path().join("search");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("00-hit"), "needle\n").unwrap();
        std::fs::write(root.join(".ignore"), "#".repeat(MAX_IGNORE_LINE_BYTES + 1)).unwrap();
        for index in 1..26 {
            std::fs::write(root.join(format!("{index:02}-filler")), "").unwrap();
        }
        let late = root.join("99-hit");
        std::fs::write(&late, "needle\n").unwrap();

        let approved_directory = outside.path().canonicalize().unwrap();
        let external = ExternalScan {
            approved_directory: approved_directory.clone(),
            project_roots: vec![workspace.path().canonicalize().unwrap()],
        };
        let (base, permission) = live_test_permission(workspace.path(), Some(external)).await;
        let mut request = request(&root);
        request.permission = permission;
        let mut search = Search::new(request).unwrap();
        assert!(search.advance().is_pending());
        assert_eq!(search.result.total, 1);
        assert_eq!(search.result.warnings.len(), 1);

        base.replace_policy(
            PermissionPolicy::compile(crate::tool::PermissionRuleSpec {
                deny: vec![format!(
                    "ExternalDir({})",
                    display_path(&approved_directory)
                )],
                ..Default::default()
            })
            .unwrap(),
        );

        let mut rendering_policy = search.request.permission.clone();
        assert!(rendering_policy.refresh());
        assert!(
            FileScan::open(
                late.clone(),
                late.canonicalize().unwrap(),
                false,
                &SearchRequest {
                    permission: rendering_policy.clone(),
                    ..self::request(&root)
                }
            )
            .is_none()
        );
        let mut retained = std::mem::take(&mut search.result);
        retained.filter_results(&rendering_policy);
        assert_eq!(retained.total, 0);
        assert!(retained.warnings.is_empty());

        let result = loop {
            if let Poll::Ready(result) = search.advance() {
                break result.unwrap();
            }
        };
        assert_eq!(result.total, 0);
        assert!(result.matches.is_empty());
        assert!(result.warnings.is_empty());
    }

    #[tokio::test]
    async fn a_revoked_hit_frees_the_match_limit_for_a_later_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("00-revoked"), "needle\n").unwrap();
        for index in 1..27 {
            std::fs::write(root.join(format!("{index:02}-filler")), "").unwrap();
        }
        std::fs::write(root.join("99-public"), "needle\n").unwrap();
        let (base, permission) = live_test_permission(root, None).await;
        let mut request = request(root);
        request.permission = permission;
        request.limit = 1;
        let mut search = Search::new(request).unwrap();
        assert!(search.advance().is_pending());
        assert_eq!(search.result.total, 1);
        assert!(search.result.matches[0].path.ends_with("00-revoked"));

        base.replace_policy(
            PermissionPolicy::compile(crate::tool::PermissionRuleSpec {
                deny: vec!["Read(00-revoked)".into()],
                ..Default::default()
            })
            .unwrap(),
        );
        let result = loop {
            if let Poll::Ready(result) = search.advance() {
                break result.unwrap();
            }
        };
        assert_eq!(result.total, 1);
        assert!(!result.truncated);
        assert!(result.matches[0].path.ends_with("99-public"));
    }

    #[tokio::test]
    async fn scan_refreshes_denies_before_open_and_filters_previous_hits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("00-revoked.txt"), "needle\n").unwrap();
        std::fs::write(root.join("01-public.txt"), "needle\n").unwrap();
        for index in 2..16 {
            std::fs::write(root.join(format!("{index:02}-filler")), "").unwrap();
        }
        std::fs::write(root.join("99-revoked.txt"), "needle\n").unwrap();

        let (base, permission) = live_test_permission(root, None).await;
        let mut request = request(root);
        request.permission = permission;
        let mut search = Search::new(request).unwrap();
        assert!(search.advance().is_pending());
        assert_eq!(search.result.total, 2);

        base.replace_policy(
            PermissionPolicy::compile(crate::tool::PermissionRuleSpec {
                deny: vec!["Read(*revoked.txt)".into()],
                ..Default::default()
            })
            .unwrap(),
        );
        let mut result = loop {
            if let Poll::Ready(result) = search.advance() {
                break result.unwrap();
            }
        };
        assert_eq!(
            result.total, 1,
            "revoked hits and late candidates must be absent"
        );
        search.request.permission.refresh();
        result.filter_results(&search.request.permission);
        assert_eq!(result.total, 1);
        assert!(result.matches[0].path.ends_with("01-public.txt"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn candidate_replaced_by_symlink_during_authorization_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let candidate = dir.path().join("candidate");
        let secret = outside.path().join("secret");
        std::fs::write(&candidate, "needle public").unwrap();
        std::fs::write(&secret, "needle private").unwrap();
        let mut request = request(dir.path());
        request.permission = ScanPermission::Direct(Arc::new(move |_| {
            std::fs::remove_file(&candidate).unwrap();
            std::os::unix::fs::symlink(&secret, &candidate).unwrap();
            Mode::Allow
        }));
        assert_eq!(run_native_search(request).await.unwrap().total, 0);
    }

    #[tokio::test]
    async fn a_thousand_concurrent_greps_reuse_the_bounded_workers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), "needle\n").unwrap();
        let threads = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let scans = (0..1000).map(|_| {
            let threads = threads.clone();
            let mut request = request(dir.path());
            request.permission = ScanPermission::Direct(Arc::new(move |_| {
                let current = std::thread::current();
                assert_eq!(current.name(), Some("hya-scan"));
                threads.lock().unwrap().insert(current.id());
                Mode::Allow
            }));
            run_native_search(request)
        });
        let results = futures::future::join_all(scans).await;
        assert!(results.into_iter().all(|result| result.unwrap().total == 1));
        let workers = threads.lock().unwrap().len();
        assert!(
            (1..=scan_pool::worker_count()).contains(&workers),
            "{workers} worker threads"
        );
    }

    #[tokio::test]
    async fn small_grep_finishes_while_large_files_still_have_work() {
        use std::sync::{Condvar, Mutex};
        use std::time::Duration;

        let large = tempfile::tempdir().unwrap();
        let small = tempfile::tempdir().unwrap();
        // A large, sparse, single-line file must yield even before reaching a newline.
        let large_file = large.path().join("file");
        let mut file = File::create(&large_file).unwrap();
        use std::io::Write as _;
        file.write_all(&vec![b'x'; 4096]).unwrap();
        file.set_len(16 * 1024 * 1024).unwrap();
        std::fs::write(small.path().join("file"), "needle\n").unwrap();

        let workers = scan_pool::worker_count();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
        let finished = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        use std::sync::atomic::Ordering;
        let large_scans: Vec<_> = (0..workers)
            .map(|_| {
                let gate = gate.clone();
                let started = started.clone();
                let finished = finished.clone();
                let mut request = request(large.path());
                request.permission = ScanPermission::Direct(Arc::new(move |_| {
                    started.send(()).unwrap();
                    let (open, ready) = &*gate;
                    let (open, _) = ready
                        .wait_timeout_while(open.lock().unwrap(), Duration::from_secs(10), |open| {
                            !*open
                        })
                        .unwrap();
                    assert!(*open, "test did not release the worker");
                    Mode::Allow
                }));
                let mut search = Search::new(request).unwrap();
                scan_pool::schedule(move || {
                    search.advance().map(|result| {
                        let result = result.unwrap();
                        finished.fetch_add(1, Ordering::SeqCst);
                        result
                    })
                })
            })
            .collect();
        for _ in 0..workers {
            tokio::time::timeout(Duration::from_secs(10), starts.recv())
                .await
                .unwrap()
                .unwrap();
        }

        let mut search = Search::new(request(small.path())).unwrap();
        let small_scan = scan_pool::schedule(move || {
            search
                .advance()
                .map(|result| (result.unwrap(), finished.load(Ordering::SeqCst)))
        });
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();

        let (result, large_finished) = small_scan.await.unwrap();
        assert_eq!(result.total, 1);
        assert_eq!(
            large_finished, 0,
            "queued small grep must finish before the large scans"
        );
        for result in futures::future::join_all(large_scans).await {
            assert_eq!(result.unwrap().total, 0);
        }
    }

    #[tokio::test]
    #[ignore = "serial latency benchmark"]
    async fn read_in_code_grep_workers() {
        let empty = tempfile::tempdir().unwrap();
        let small = tempfile::tempdir().unwrap();
        for i in 0..32 {
            std::fs::write(small.path().join(format!("{i}.txt")), "haystack\nneedle\n").unwrap();
        }
        for sample in 0..5 {
            let mut empty_walk = 0.;
            let mut small_walk = 0.;
            for _ in 0..100 {
                let input = benchmark_request(empty.path()).await;
                let t = Instant::now();
                let result = run_native_search(input).await.unwrap();
                empty_walk += t.elapsed().as_secs_f64();
                assert!(result.matches.is_empty());

                let input = benchmark_request(small.path()).await;
                let t = Instant::now();
                let result = run_native_search(input).await.unwrap();
                small_walk += t.elapsed().as_secs_f64();
                assert_eq!(result.matches.len(), 32);
            }
            let workers = scan_pool::worker_count();
            println!(
                "grep sample={sample} workers={workers} empty_us={:.3} small_us={:.3}",
                empty_walk * 1e4,
                small_walk * 1e4
            );
        }
    }
}
