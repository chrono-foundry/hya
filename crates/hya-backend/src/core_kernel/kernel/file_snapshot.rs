//! Durable pre-change file snapshots for session revert (`FilesChanged`).
//!
//! Before a file-changing tool runs, the kernel captures the prior content of
//! the files it may change; after the call it compares, stores the prior
//! content of every file that actually changed as a per-session
//! content-addressed blob, and prepares one `FilesChanged` event naming the
//! blobs for the host to commit with the result.
//!
//! Coverage:
//! - `write`, `edit`: the `path` (`file_path`) argument.
//! - `apply_patch`: the `*** Add/Delete/Update File:` and `*** Move to:`
//!   headers of the patch text.
//! - `bash` (model-issued and the user's `!` commands): only when the command
//!   workdir is inside a Git work tree. `git status` before and after the
//!   command finds the files it touched (tracked or untracked, never ignored);
//!   a file that was clean before is read back from the `HEAD` tree, a dirty
//!   one from the in-memory capture taken before the command. Paths under the
//!   workdir's `.hya/` (tool artifacts) are skipped.
//!   A completed shell samples workspace changes as its own observations
//!   (`FilesObserved { external: false }`) independently of Git revert capture.
//!
//! Limits (no unbounded growth): a file larger than [`MAX_FILE_BYTES`] is
//! recorded as `omitted` (`too_large`); a session keeps at most
//! [`MAX_SESSION_BLOB_BYTES`] of blobs (`session_cap` beyond); the bash
//! pre-capture reads at most [`MAX_DIRTY_FILES`] dirty files and
//! [`MAX_DIRTY_BYTES`] in total (`snapshot_budget` beyond). Blobs are
//! deduplicated by hash within a session and deleted with it. A capture
//! failure never fails the tool call: it only loses the snapshot.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::store::{FileBlob, SessionStore};
use hya_native_v3_wire::domain::event::FileStamp;
use hya_native_v3_wire::domain::{Event, FileChange, FileState, MessageId, SessionId, ToolCallId};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::ToolFileCheckpoint;
use crate::core_kernel::error::CoreError;

/// Prepared blobs, revert event, and workspace observations for a completed tool.
pub type CapturedFiles = (Vec<FileBlob>, Option<Event>, Vec<FileStamp>);

/// Largest file whose content is kept for revert.
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Largest total of kept contents per session.
pub const MAX_SESSION_BLOB_BYTES: u64 = 256 * 1024 * 1024;
/// Most dirty files the bash pre-capture reads.
pub(crate) const MAX_DIRTY_FILES: usize = 2_000;
/// Most bytes the bash pre-capture reads in total.
pub(crate) const MAX_DIRTY_BYTES: u64 = 16 * 1024 * 1024;
/// Bound on each git call of the bash capture.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Size and modification time: tells an unread (omitted) file changed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Signature {
    len: u64,
    modified: Option<SystemTime>,
}

/// A file's state captured before a call, held in memory until it ends.
#[derive(Clone, Debug)]
enum Prior {
    Absent,
    /// Exists but is not a regular file (directory, socket, …): not tracked.
    NotFile,
    Content(Vec<u8>),
    Omitted {
        signature: Signature,
        reason: &'static str,
    },
}

/// What a file-changing call may touch, captured before it runs.
#[derive(Clone, Debug, Default)]
enum Capture {
    /// The call changes no files this engine tracks.
    #[default]
    None,
    /// A read of an explicit path or a grep result with structured paths.
    Read {
        path: Option<PathBuf>,
        grep_workdir: Option<PathBuf>,
    },
    /// Known target paths (write / edit / apply_patch).
    Paths(Vec<(PathBuf, Prior)>),
    /// A bash command; `Some` inside a git work tree.
    Shell(Option<Box<GitCapture>>),
}

#[derive(Clone, Debug)]
struct GitCapture {
    repo: Arc<GitRepo>,
    before: Arc<GitState>,
}

#[derive(Debug)]
struct GitRepo {
    root: PathBuf,
    gitdir: PathBuf,
    common: PathBuf,
    dot_git: Option<Stat>,
    commondir: Option<Stat>,
}

#[derive(Debug, PartialEq, Eq)]
struct Stat {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
}

#[derive(Debug, PartialEq, Eq)]
struct HeadFingerprint {
    head: Stat,
    refs: Vec<(String, Option<Stat>)>,
    packed_refs: Option<Stat>,
}

#[derive(Debug, PartialEq, Eq)]
struct Fingerprint {
    head: HeadFingerprint,
    index: Option<Stat>,
    exclude: Option<Stat>,
}

#[derive(Debug)]
struct GitState {
    tree: Option<String>,
    dirty: BTreeMap<String, Prior>,
    skip: Option<String>,
    cut: Option<(u64, u64)>,
    fingerprint: Option<Fingerprint>,
}

impl GitState {
    fn matches(&self, cut: Option<(u64, u64)>, fingerprint: &Option<Fingerprint>) -> bool {
        cut.is_some()
            && cut == self.cut
            && fingerprint.is_some()
            && *fingerprint == self.fingerprint
    }
}

#[derive(Default)]
pub(super) struct GitCache(Mutex<VecDeque<(Arc<GitRepo>, Arc<GitState>)>>);

impl GitCache {
    fn get(&self, root: &Path) -> Option<(Arc<GitRepo>, Arc<GitState>)> {
        let mut entries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = entries.iter().position(|(repo, _)| repo.root == root)?;
        let entry = entries.remove(index)?;
        entries.push_front(entry.clone());
        Some(entry)
    }

    fn put(&self, repo: Arc<GitRepo>, state: Arc<GitState>) {
        let mut entries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.retain(|(cached, _)| cached.root != repo.root);
        entries.push_front((repo, state));
        entries.truncate(16);
    }
}

/// The paths a tool may read or change, with pre-call content for revert.
#[derive(Clone, Debug, Default)]
pub struct FileCapture(Capture);

impl FileCapture {
    /// Capture a tool's reads or potential writes before execution.
    #[cfg(test)]
    pub(crate) async fn full(tool: &str, input: &Value, workdir: &Path) -> Self {
        Self::full_watched(tool, input, workdir, &super::WorkspaceWatches::default()).await
    }

    /// Use the runtime's worktree watch and Git snapshot cache.
    pub async fn full_watched(
        tool: &str,
        input: &Value,
        workdir: &Path,
        watches: &super::WorkspaceWatches,
    ) -> Self {
        match tool {
            "read" | "lsp" | "grep" => {
                let path = text(input, "path")
                    .filter(|path| !path.is_empty())
                    .or_else(|| text(input, "filePath"))
                    .filter(|path| !path.contains("://"))
                    .map(|path| resolve(workdir, path));
                Self(Capture::Read {
                    path,
                    grep_workdir: (tool == "grep").then(|| workdir.to_path_buf()),
                })
            }
            "write" | "edit" | "apply_patch" | "patch" => {
                Self::paths(target_paths(tool, input, workdir)).await
            }
            "bash" | "shell" if text(input, "command").is_some() => {
                let cwd = text(input, "cwd").map(|cwd| resolve(workdir, cwd));
                Self::git(cwd.as_deref().unwrap_or(workdir), workdir, watches).await
            }
            _ => Self::default(),
        }
    }

    /// Capture additional resolved writes before handing them to a native tool.
    pub async fn add_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let mut additional = None;
        for path in paths {
            let captured = match &mut self.0 {
                Capture::Paths(captured) => captured,
                Capture::None | Capture::Read { .. } => additional.get_or_insert_with(Vec::new),
                Capture::Shell(_) => return,
            };
            if !captured.iter().any(|(prior, _)| prior == &path) {
                captured.push((path.clone(), read_prior(&path).await));
            }
        }
        if let Some(captured) = additional {
            self.0 = Capture::Paths(captured);
        }
    }

    /// Merge write pre-images collected as a tool resolved secondary targets.
    pub fn merge_writes(&mut self, late: Self) {
        let Capture::Paths(late) = late.0 else {
            return;
        };
        match &mut self.0 {
            Capture::Paths(prior) => {
                for (path, snapshot) in late {
                    if !prior.iter().any(|(existing, _)| existing == &path) {
                        prior.push((path, snapshot));
                    }
                }
            }
            Capture::None | Capture::Read { .. } => self.0 = Capture::Paths(late),
            Capture::Shell(_) => {}
        }
    }

    async fn paths(paths: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut captured = Vec::new();
        for path in paths {
            let prior = read_prior(&path).await;
            captured.push((path, prior));
        }
        Self(Capture::Paths(captured))
    }

    async fn git(cwd: &Path, workdir: &Path, watches: &super::WorkspaceWatches) -> Self {
        Self(Capture::Shell(
            GitCapture::before(cwd, workdir, watches)
                .await
                .map(Box::new),
        ))
    }

    /// Check both sides of the snapshot fence without starting Git.
    pub async fn shell_unchanged(&self, watches: &super::WorkspaceWatches) -> bool {
        let Capture::Shell(Some(capture)) = &self.0 else {
            return false;
        };
        let cut = watches.git_cut(&capture.repo.root).await;
        capture.before.matches(cut, &capture.repo.fingerprint())
    }

    /// Whether a canonical shell directory still belongs to this capture's checkout.
    pub fn covers_shell_cwd(&self, cwd: &Path) -> bool {
        if let Capture::Shell(Some(capture)) = &self.0
            && let Some((root, marker)) = git_checkout(cwd)
        {
            capture.repo.root == root && capture.repo.dot_git.as_ref() == Some(&marker)
        } else {
            false
        }
    }

    /// Prepare the revert snapshot and stamps once the tool has ended.
    /// A failed mutation can still leave changed files behind.
    pub async fn finish(
        self,
        store: &SessionStore,
        session: SessionId,
        message: MessageId,
        call: ToolCallId,
        output: Option<&Value>,
        workspace: (&super::WorkspaceWatches, &Path),
    ) -> Result<CapturedFiles, CoreError> {
        self.finish_span(
            store,
            session,
            message,
            Some(call),
            output,
            workspace,
            &mut BatchBlobBudget::default(),
        )
        .await
    }

    /// Finish a shell interval. A shared interval has no individual call ID.
    #[allow(clippy::too_many_arguments)]
    pub async fn finish_span(
        self,
        store: &SessionStore,
        session: SessionId,
        message: MessageId,
        call: Option<ToolCallId>,
        output: Option<&Value>,
        workspace: (&super::WorkspaceWatches, &Path),
        budget: &mut BatchBlobBudget,
    ) -> Result<CapturedFiles, CoreError> {
        self.finish_in_wave(
            store, session, message, call, output, workspace, budget, &mut None,
        )
        .await
    }

    /// Finish a receipt using the completion wave's notification fence and blob budget.
    #[allow(clippy::too_many_arguments)]
    pub async fn finish_in_wave(
        self,
        store: &SessionStore,
        session: SessionId,
        message: MessageId,
        call: Option<ToolCallId>,
        output: Option<&Value>,
        workspace: (&super::WorkspaceWatches, &Path),
        budget: &mut BatchBlobBudget,
        checkpoint: &mut Option<ToolFileCheckpoint>,
    ) -> Result<CapturedFiles, CoreError> {
        if matches!(self.0, Capture::None) {
            return Ok((Vec::new(), None, Vec::new()));
        }
        let (watches, workdir) = workspace;
        let mut shell_watch = if matches!(self.0, Capture::Shell(_)) {
            *checkpoint = None;
            Some(
                watches
                    .changes(
                        store,
                        session,
                        store.read_projection_shared(session).await?,
                        BTreeMap::new(),
                        false,
                    )
                    .await,
            )
        } else {
            if checkpoint.is_none() {
                *checkpoint = Some(watches.tool_cut(workdir, session).await);
            }
            None
        };
        let (blobs, event, stamps) = self
            .finish_at(
                store,
                session,
                message,
                call,
                output,
                shell_watch
                    .as_mut()
                    .map_or_else(Vec::new, |watch| std::mem::take(&mut watch.files)),
                watches,
                budget,
            )
            .await?;
        if let Some(watch) = shell_watch {
            watch.tool_observed(&stamps);
        } else if let Some(checkpoint) = checkpoint {
            checkpoint.observe(&stamps);
        }
        Ok((blobs, event, stamps))
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_at(
        self,
        store: &SessionStore,
        session: SessionId,
        message: MessageId,
        call: Option<ToolCallId>,
        output: Option<&Value>,
        shell_changes: Vec<FileStamp>,
        watches: &super::WorkspaceWatches,
        budget: &mut BatchBlobBudget,
    ) -> Result<CapturedFiles, CoreError> {
        let mut stamps = Vec::new();
        let (changed, observed) = match self.0 {
            Capture::None => return Ok((Vec::new(), None, stamps)),
            Capture::Read { path, grep_workdir } => {
                if let Some(output) = output {
                    let mut paths: BTreeSet<PathBuf> = path.into_iter().collect();
                    if let Some(workdir) = grep_workdir
                        && let Some(groups) = output
                            .pointer("/metadata/display/groups")
                            .and_then(Value::as_array)
                    {
                        paths.extend(
                            groups
                                .iter()
                                .filter_map(|group| text(group, "path"))
                                .map(|path| resolve(&workdir, path)),
                        );
                    }
                    for path in paths {
                        if let Some(file) = stamp(&path).await
                            && file.size.is_some()
                        {
                            stamps.push(file);
                        }
                    }
                }
                return Ok((Vec::new(), None, stamps));
            }
            Capture::Paths(paths) => {
                let mut changed = Vec::new();
                for (path, prior) in paths {
                    let changed_here = changed_since(&path, &prior).await;
                    if (changed_here || output.is_some())
                        && let Some(file) = stamp(&path).await
                    {
                        stamps.push(file);
                    }
                    if changed_here {
                        changed.push((path, prior));
                    }
                }
                (changed, false)
            }
            Capture::Shell(capture) => {
                let changed = match capture {
                    Some(capture) => capture.after(watches).await,
                    None => Vec::new(),
                };
                for (path, _) in &changed {
                    if let Some(file) = stamp(path).await {
                        stamps.push(file);
                    }
                }
                let captured: BTreeSet<_> = stamps.iter().map(|s| s.path.clone()).collect();
                stamps.extend(
                    shell_changes
                        .into_iter()
                        .filter(|s| !captured.contains(&s.path)),
                );
                (changed, true)
            }
        };
        if changed.is_empty() {
            return Ok((Vec::new(), None, stamps));
        }
        let mut blobs = Vec::new();
        let mut files = Vec::with_capacity(changed.len());
        for (path, prior) in changed {
            files.push(FileChange {
                path: path.to_string_lossy().into_owned(),
                before: budget.keep_prior(store, session, prior, &mut blobs).await?,
                observed,
            });
        }
        Ok((
            blobs,
            Some(Event::FilesChanged {
                session,
                message,
                call,
                files,
            }),
            stamps,
        ))
    }
}

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

/// Observe a path after tool execution or before the next request.
async fn stamp(path: &Path) -> Option<FileStamp> {
    let path = std::path::absolute(path).ok()?;
    stamp_metadata(&path, tokio::fs::metadata(&path).await)
}

#[cfg(target_os = "linux")]
pub(super) fn stamp_sync(path: &Path) -> Option<FileStamp> {
    stamp_metadata(path, std::fs::metadata(path))
}

pub(super) fn stamp_metadata(
    path: &Path,
    meta: std::io::Result<std::fs::Metadata>,
) -> Option<FileStamp> {
    let (mtime_ns, size) = match meta {
        Ok(metadata) if metadata.is_file() => {
            let modified = metadata.modified().ok()?;
            let nanos = match modified.duration_since(UNIX_EPOCH) {
                Ok(duration) => duration.as_nanos() as i128,
                Err(error) => -(error.duration().as_nanos() as i128),
            };
            (Some(i64::try_from(nanos).ok()?), Some(metadata.len()))
        }
        Ok(_) => (None, None),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            (None, None)
        }
        Err(_) => return None,
    };
    Some(FileStamp {
        path: path.to_string_lossy().into_owned(),
        mtime_ns,
        size,
    })
}

/// Return paths whose on-disk metadata differs from the current projection.
pub(super) async fn external_changes(known: &BTreeMap<String, FileStamp>) -> Vec<FileStamp> {
    let mut changes = Vec::new();
    for (path, before) in known {
        if let Some(after) = stamp(Path::new(path)).await
            && after != *before
        {
            changes.push(after);
        }
    }
    changes
}

/// A nonempty batch of stamps for the session log.
pub fn observation(session: SessionId, external: bool, files: Vec<FileStamp>) -> Option<Event> {
    (!files.is_empty()).then_some(Event::FilesObserved {
        session,
        external,
        files,
    })
}

/// Paths a write / edit / apply_patch call targets, resolved like the tools
/// resolve them (lexically against the workdir).
fn target_paths(tool: &str, input: &Value, workdir: &Path) -> Vec<PathBuf> {
    let text = |key| text(input, key);
    match tool {
        "write" | "edit" => text("path")
            .or_else(|| text("file_path"))
            // `local://` and other handles are not workdir files.
            .filter(|path| !path.contains("://"))
            .map(|path| vec![resolve(workdir, path)])
            .unwrap_or_default(),
        _ => crate::tool::path::patch_input_paths(input)
            .map(|path| resolve(workdir, path))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
    }
}

/// Lexical resolution against the workdir (no symlink resolution), matching
/// the base tools.
fn resolve(workdir: &Path, path: &str) -> PathBuf {
    let raw = Path::new(path);
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        workdir.join(raw)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn signature(metadata: &std::fs::Metadata) -> Signature {
    Signature {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    }
}

async fn read_prior(path: &Path) -> Prior {
    read_prior_within(path, MAX_FILE_BYTES).await
}

async fn read_prior_within(path: &Path, limit: u64) -> Prior {
    let metadata = match tokio::fs::metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Prior::Absent,
        Err(_) => {
            return Prior::Omitted {
                signature: Signature {
                    len: 0,
                    modified: None,
                },
                reason: "unreadable",
            };
        }
    };
    if !metadata.is_file() {
        return Prior::NotFile;
    }
    if metadata.len() > limit {
        return Prior::Omitted {
            signature: signature(&metadata),
            reason: if metadata.len() > MAX_FILE_BYTES {
                "too_large"
            } else {
                "snapshot_budget"
            },
        };
    }
    match tokio::fs::read(path).await {
        Ok(bytes) => Prior::Content(bytes),
        Err(_) => Prior::Omitted {
            signature: signature(&metadata),
            reason: "unreadable",
        },
    }
}

/// Whether the file at `path` differs from `prior`.
async fn changed_since(path: &Path, prior: &Prior) -> bool {
    let metadata = tokio::fs::metadata(path).await.ok();
    match (prior, metadata) {
        (Prior::Absent, None) => false,
        (Prior::Absent, Some(metadata)) => metadata.is_file(),
        (Prior::NotFile, metadata) => metadata.is_some_and(|m| m.is_file()),
        (Prior::Content(_) | Prior::Omitted { .. }, None) => true,
        (Prior::Content(bytes), Some(metadata)) => {
            if !metadata.is_file() || metadata.len() != bytes.len() as u64 {
                return true;
            }
            tokio::fs::read(path)
                .await
                .map_or(true, |current| current != *bytes)
        }
        (
            Prior::Omitted {
                signature: before, ..
            },
            Some(metadata),
        ) => !metadata.is_file() || signature(&metadata) != *before,
    }
}

/// Lowercase hex sha256 of `bytes` (the blob key).
fn content_hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn git(cwd: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = git_output(cwd, args).await?;
    output.status.success().then_some(output.stdout)
}

/// Run an observational Git command without taking the index lock.
async fn git_output(cwd: &Path, args: &[&str]) -> Option<std::process::Output> {
    let run = tokio::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        // Never take the index lock the user's own git may need.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(GIT_TIMEOUT, run).await.ok()?.ok()
}

fn split_nul(bytes: &[u8]) -> impl Iterator<Item = String> + '_ {
    bytes
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
}

impl Stat {
    fn read(path: &Path) -> std::io::Result<Option<Self>> {
        match std::fs::metadata(path) {
            Ok(meta) => Ok(Some(Self {
                dev: meta.dev(),
                ino: meta.ino(),
                size: if meta.is_dir() { 0 } else { meta.size() },
                mtime: if meta.is_dir() {
                    (0, 0)
                } else {
                    (meta.mtime(), meta.mtime_nsec())
                },
            })),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl GitRepo {
    fn from_marker(root: &Path) -> Option<Self> {
        let marker = root.join(".git");
        let dot_git = Stat::read(&marker).ok()?;
        let gitdir = if marker.is_dir() {
            marker.canonicalize().ok()?
        } else {
            let pointer = std::fs::read_to_string(&marker).ok()?;
            root.join(pointer.trim_end().strip_prefix("gitdir: ")?)
                .canonicalize()
                .ok()?
        };
        let common_path = gitdir.join("commondir");
        let commondir = Stat::read(&common_path).ok()?;
        let common = if commondir.is_some() {
            gitdir
                .join(std::fs::read_to_string(common_path).ok()?.trim_end())
                .canonicalize()
                .ok()?
        } else {
            gitdir.clone()
        };
        Some(Self {
            root: root.to_owned(),
            gitdir,
            common,
            dot_git,
            commondir,
        })
    }

    fn fingerprint(&self) -> Option<Fingerprint> {
        if Stat::read(&self.root.join(".git")).ok()? != self.dot_git
            || Stat::read(&self.gitdir.join("commondir")).ok()? != self.commondir
        {
            return None;
        }
        let head_path = self.gitdir.join("HEAD");
        let head = Stat::read(&head_path).ok()??;
        let mut contents = std::fs::read_to_string(head_path).ok()?;
        let mut refs = Vec::new();
        while let Some(target) = contents.trim_end().strip_prefix("ref: ") {
            // Git also bounds symbolic-ref resolution. Per-worktree refs
            // stay in gitdir while ordinary branch refs live in commondir.
            if refs.len() == 5
                || !target.starts_with("refs/")
                || !Path::new(target)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
            {
                return None;
            }
            let dir = if ["refs/bisect/", "refs/worktree/", "refs/rewritten/"]
                .iter()
                .any(|prefix| target.starts_with(prefix))
            {
                &self.gitdir
            } else {
                &self.common
            };
            let path = dir.join(target);
            let stamp = Stat::read(&path).ok()?;
            let exists = stamp.is_some();
            refs.push((target.to_owned(), stamp));
            if !exists {
                break;
            }
            contents = std::fs::read_to_string(path).ok()?;
        }
        Some(Fingerprint {
            head: HeadFingerprint {
                head,
                refs,
                packed_refs: Stat::read(&self.common.join("packed-refs")).ok()?,
            },
            index: Stat::read(&self.gitdir.join("index")).ok()?,
            exclude: Stat::read(&self.common.join("info/exclude")).ok()?,
        })
    }

    async fn state(
        &self,
        cut: Option<(u64, u64)>,
        fingerprint: Option<Fingerprint>,
        tree: Option<String>,
        skip: Option<String>,
    ) -> Option<Arc<GitState>> {
        let out = git(
            &self.root,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--no-renames",
            ],
        )
        .await?;
        let mut dirty = BTreeMap::new();
        let mut files = 0usize;
        let mut bytes = 0u64;
        for entry in split_nul(&out) {
            let Some(rel) = entry.get(3..) else { continue };
            if skip.as_ref().is_some_and(|skip| rel.starts_with(skip)) {
                continue;
            }
            let limit = if files < MAX_DIRTY_FILES && bytes < MAX_DIRTY_BYTES {
                MAX_FILE_BYTES.min(MAX_DIRTY_BYTES - bytes)
            } else {
                0
            };
            let prior = read_prior_within(&self.root.join(rel), limit).await;
            if let Prior::Content(content) = &prior {
                files += 1;
                bytes += content.len() as u64;
            }
            dirty.insert(rel.to_owned(), prior);
        }
        Some(Arc::new(GitState {
            tree,
            dirty,
            skip,
            cut,
            fingerprint,
        }))
    }

    async fn sample(
        &self,
        watches: &super::WorkspaceWatches,
        cached: &Arc<GitState>,
        skip: Option<String>,
    ) -> Option<Arc<GitState>> {
        let cut = watches.git_cut(&self.root).await;
        let fingerprint = self.fingerprint();
        if cached.matches(cut, &fingerprint) && skip == cached.skip {
            return Some(cached.clone());
        }
        let tree = if fingerprint.as_ref().is_some_and(|fp| {
            cached
                .fingerprint
                .as_ref()
                .is_some_and(|old| fp.head == old.head)
        }) {
            cached.tree.clone()
        } else {
            head_tree(&self.root).await
        };
        self.state(cut, fingerprint, tree, skip).await
    }
}

fn git_checkout(cwd: &Path) -> Option<(&Path, Stat)> {
    cwd.ancestors().find_map(|dir| {
        Stat::read(&dir.join(".git"))
            .ok()?
            .map(|stamp| (dir, stamp))
    })
}

impl GitCapture {
    async fn before(cwd: &Path, workdir: &Path, watches: &super::WorkspaceWatches) -> Option<Self> {
        let cwd = cwd.canonicalize().ok()?;
        let workdir = workdir.canonicalize().ok()?;
        let skip_for = |root: &Path| {
            workdir
                .join(".hya")
                .strip_prefix(root)
                .ok()
                .map(|rel| format!("{}/", rel.to_string_lossy()))
        };
        let marker = git_checkout(&cwd);
        let cached = marker.as_ref().and_then(|(root, stamp)| {
            let (repo, state) = watches.git.get(root)?;
            (repo.dot_git.as_ref() == Some(stamp)
                && Stat::read(&repo.gitdir.join("commondir")).ok()? == repo.commondir)
                .then_some((repo, state))
        });
        let (repo, before) = if let Some((repo, cached)) = cached {
            let before = repo.sample(watches, &cached, skip_for(&repo.root)).await?;
            (repo, before)
        } else {
            // Sample metadata before the first Git command. If it changes
            // during discovery the tree must be resolved again.
            let layout = marker
                .as_ref()
                .and_then(|(root, _)| GitRepo::from_marker(root));
            let cut = match &layout {
                Some(repo) => watches.git_cut(&repo.root).await,
                None => None,
            };
            let prior_fp = layout.as_ref().and_then(GitRepo::fingerprint);
            let out = git_output(
                &cwd,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--show-toplevel",
                    "--absolute-git-dir",
                    "--git-common-dir",
                    "HEAD^{tree}",
                ],
            )
            .await?;
            let mut lines = std::str::from_utf8(&out.stdout).ok()?.lines();
            let root = PathBuf::from(lines.next()?);
            let gitdir = PathBuf::from(lines.next()?);
            let common = PathBuf::from(lines.next()?);
            if !root.is_absolute() || !gitdir.is_absolute() || !common.is_absolute() {
                return None;
            }
            let dot_git = Stat::read(&root.join(".git")).ok()?;
            let commondir = Stat::read(&gitdir.join("commondir")).ok()?;
            let repo = Arc::new(GitRepo {
                root,
                gitdir,
                common,
                dot_git,
                commondir,
            });
            let same_layout = layout.is_some_and(|old| {
                old.root == repo.root && old.gitdir == repo.gitdir && old.common == repo.common
            });
            let cut = cut.filter(|_| same_layout);
            let fingerprint = if same_layout { prior_fp } else { None };
            let tree = if same_layout && fingerprint != repo.fingerprint() {
                head_tree(&repo.root).await
            } else if out.status.success() {
                lines.next().map(str::to_owned)
            } else {
                None
            };
            let before = repo
                .state(cut, fingerprint, tree, skip_for(&repo.root))
                .await?;
            (repo, before)
        };
        watches.git.put(repo.clone(), before.clone());
        Some(Self { repo, before })
    }

    /// Paths the command changed, each with its prior state.
    async fn after(self, watches: &super::WorkspaceWatches) -> Vec<(PathBuf, Prior)> {
        let Some(after) = self
            .repo
            .sample(watches, &self.before, self.before.skip.clone())
            .await
        else {
            return Vec::new();
        };
        if Arc::ptr_eq(&after, &self.before) {
            return Vec::new();
        }
        let mut candidates: BTreeSet<String> = self
            .before
            .dirty
            .keys()
            .chain(after.dirty.keys())
            .cloned()
            .collect();
        let tree_after = &after.tree;
        if *tree_after != self.before.tree {
            // The command moved HEAD (commit, checkout, reset): every path
            // that differs between the two trees is a candidate too.
            let listed = match (&self.before.tree, tree_after) {
                (Some(before), Some(after)) => {
                    git(
                        &self.repo.root,
                        &[
                            "diff-tree",
                            "-r",
                            "--name-only",
                            "-z",
                            "--no-renames",
                            before,
                            after,
                        ],
                    )
                    .await
                }
                (None, Some(after)) => {
                    git(
                        &self.repo.root,
                        &["ls-tree", "-r", "--name-only", "-z", after],
                    )
                    .await
                }
                (Some(before), None) => {
                    git(
                        &self.repo.root,
                        &["ls-tree", "-r", "--name-only", "-z", before],
                    )
                    .await
                }
                (None, None) => None,
            };
            if let Some(listed) = listed {
                candidates.extend(split_nul(&listed).filter(|rel| {
                    !self
                        .before
                        .skip
                        .as_ref()
                        .is_some_and(|skip| rel.starts_with(skip))
                }));
            }
        }
        let mut changed = Vec::new();
        for rel in candidates {
            let path = self.repo.root.join(&rel);
            let prior = match self.before.dirty.get(&rel) {
                Some(prior) => prior.clone(),
                None => self.clean_prior(&rel).await,
            };
            if changed_since(&path, &prior).await {
                changed.push((path, prior));
            }
        }
        watches.git.put(self.repo, after);
        changed
    }

    /// Prior content of a path that was clean before the command: its blob
    /// in the `HEAD` tree, or absent.
    async fn clean_prior(&self, rel: &str) -> Prior {
        let Some(tree) = &self.before.tree else {
            return Prior::Absent;
        };
        let spec = format!("{tree}:{rel}");
        let Some(size) = git(&self.repo.root, &["cat-file", "-s", &spec]).await else {
            return Prior::Absent;
        };
        let size: u64 = String::from_utf8_lossy(&size).trim().parse().unwrap_or(0);
        if size > MAX_FILE_BYTES {
            return Prior::Omitted {
                signature: Signature {
                    len: size,
                    modified: None,
                },
                reason: "too_large",
            };
        }
        match git(&self.repo.root, &["cat-file", "blob", &spec]).await {
            Some(bytes) => Prior::Content(bytes),
            None => Prior::Omitted {
                signature: Signature {
                    len: size,
                    modified: None,
                },
                reason: "unreadable",
            },
        }
    }
}

async fn head_tree(root: &Path) -> Option<String> {
    let out = git(root, &["rev-parse", "-q", "--verify", "HEAD^{tree}"]).await?;
    let tree = String::from_utf8_lossy(&out).trim().to_owned();
    (!tree.is_empty()).then_some(tree)
}

#[derive(Default)]
enum BudgetState {
    #[default]
    Unloaded,
    Loaded {
        used: u64,
        hashes: HashSet<String>,
    },
    Unavailable,
}

impl BudgetState {
    async fn load(
        store: &SessionStore,
        session: SessionId,
    ) -> Result<Self, crate::store::StoreError> {
        let inventory = store.file_blob_inventory(session).await?;
        Ok(Self::Loaded {
            used: inventory.values().sum(),
            hashes: inventory.into_keys().collect(),
        })
    }
}

/// Blob accounting for one session's completion batch. The caller holds the
/// session's completion guard from the first inventory through blob/event
/// publication. That makes checking and reserving bytes atomic across both
/// concurrent receipts and successive batches, including RAM acknowledgments.
#[derive(Default)]
pub struct BatchBlobBudget {
    state: BudgetState,
    content: HashMap<Vec<u8>, String>,
    #[cfg(test)]
    inventory_reads: usize,
    #[cfg(test)]
    hashed_bytes: usize,
}

impl BatchBlobBudget {
    /// Load eagerly for revert, which propagates store errors before changing files.
    pub async fn load(store: &SessionStore, session: SessionId) -> Result<Self, CoreError> {
        Ok(Self {
            state: BudgetState::load(store, session).await?,
            ..Self::default()
        })
    }

    /// The current state of `path`, its content kept as a blob.
    pub async fn snapshot_path(
        &mut self,
        store: &SessionStore,
        session: SessionId,
        path: &Path,
    ) -> Result<FileState, CoreError> {
        let mut blobs = Vec::new();
        let state = self
            .keep_prior(store, session, read_prior(path).await, &mut blobs)
            .await?;
        // Revert stores one file at a time and only needs the retained hashes.
        self.content.clear();
        if let Some((hash, content)) = blobs.pop() {
            store.put_file_blob(session, &hash, &content).await?;
        }
        Ok(state)
    }

    async fn keep_prior(
        &mut self,
        store: &SessionStore,
        session: SessionId,
        prior: Prior,
        blobs: &mut Vec<FileBlob>,
    ) -> Result<FileState, CoreError> {
        let bytes = match prior {
            Prior::Absent | Prior::NotFile => return Ok(FileState::Absent),
            Prior::Content(bytes) => bytes,
            Prior::Omitted { signature, reason } => {
                return Ok(FileState::Omitted {
                    size: signature.len,
                    reason: reason.to_string(),
                });
            }
        };
        let size = bytes.len() as u64;
        if matches!(self.state, BudgetState::Unloaded) {
            #[cfg(test)]
            {
                self.inventory_reads += 1;
            }
            match BudgetState::load(store, session).await {
                Ok(state) => self.state = state,
                Err(error) => {
                    self.state = BudgetState::Unavailable;
                    return omit_or_propagate_budget_error(session, size, error);
                }
            }
        }
        let BudgetState::Loaded { used, hashes } = &mut self.state else {
            return Ok(FileState::Omitted {
                size,
                reason: "store unavailable".to_string(),
            });
        };
        let fits = used.saturating_add(size) <= MAX_SESSION_BLOB_BYTES;
        let mut content = std::mem::take(&mut self.content);
        let (content, hash, blob, _hashed) = tokio::task::spawn_blocking(move || {
            if let Some(hash) = content.get(&bytes).cloned() {
                return (content, hash, None, false);
            }
            let hash = content_hash(&bytes);
            let blob = fits.then(|| bytes.clone());
            content.insert(bytes, hash.clone());
            (content, hash, blob, true)
        })
        .await
        .map_err(|error| {
            CoreError::Invalid(format!("file snapshot hashing task failed: {error}"))
        })?;
        self.content = content;
        #[cfg(test)]
        if _hashed {
            self.hashed_bytes += size as usize;
        }
        if !hashes.contains(&hash) {
            if !fits {
                return Ok(FileState::Omitted {
                    size,
                    reason: "session_cap".to_string(),
                });
            }
            *used += size;
            hashes.insert(hash.clone());
            let bytes = blob.unwrap_or_else(|| unreachable!("new hash with available budget"));
            blobs.push((hash.clone(), bytes));
        }
        Ok(FileState::Stored { hash, size })
    }
}

fn omit_or_propagate_budget_error(
    session: SessionId,
    size: u64,
    error: crate::store::StoreError,
) -> Result<FileState, CoreError> {
    if error.is_storage_fault() {
        tracing::warn!(%session, "file blob budget unavailable: {error}");
        Ok(FileState::Omitted {
            size,
            reason: "store unavailable".to_string(),
        })
    } else {
        Err(error.into())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use serde_json::json;

    #[test]
    fn builtin_write_and_edit_share_keys_through_file_and_parent_aliases() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path();
        std::fs::write(workdir.join("real_b"), "before").unwrap();
        symlink("real_b", workdir.join("symlink_a")).unwrap();
        std::fs::hard_link(workdir.join("real_b"), workdir.join("hardlink_a")).unwrap();
        std::fs::create_dir(workdir.join("parent")).unwrap();
        symlink("parent", workdir.join("parent_alias")).unwrap();

        let registry = crate::core_kernel::kernel::tools::standard_registry();
        let write = registry.resolve("write").unwrap();
        let edit = registry.resolve("edit").unwrap();
        for (alias, target) in [
            ("symlink_a", "real_b"),
            ("hardlink_a", "real_b"),
            ("parent_alias/missing/new.txt", "parent/missing/new.txt"),
        ] {
            let write = write.call_effects(&json!({"path": alias}), workdir);
            let edit = edit.call_effects(&json!({"path": target}), workdir);
            assert_eq!(write.write_set.len(), 1);
            assert!(write.conflicts_with(&edit), "{alias} and {target}");
            assert_eq!(edit.read_set, edit.write_set);
            assert!(write.read_set.is_empty());
        }
        let one = write.call_effects(&json!({"path": "parent/one"}), workdir);
        let two = write.call_effects(&json!({"path": "parent_alias/two"}), workdir);
        assert!(!one.conflicts_with(&two));
    }

    #[test]
    fn directory_reads_and_missing_ancestors_conflict_with_writes() {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path();
        std::fs::create_dir(workdir.join("src")).unwrap();
        std::fs::create_dir(workdir.join("dir")).unwrap();
        std::fs::write(workdir.join("src/lib.rs"), "").unwrap();
        std::fs::hard_link(workdir.join("src/lib.rs"), workdir.join("alias.txt")).unwrap();
        std::fs::write(workdir.join(".gitignore"), "").unwrap();
        std::os::unix::fs::symlink("src", workdir.join("linked")).unwrap();
        let tools = crate::core_kernel::kernel::tools::standard_registry();
        let effects = |name: &str, path: &str| {
            tools
                .resolve(name)
                .unwrap()
                .call_effects(&json!({"path":path}), workdir)
        };
        let grep = effects("grep", "src");
        assert!(grep.conflicts_with(&effects("write", "src/lib.rs")));
        assert!(grep.conflicts_with(&effects("write", "linked/new.rs")));
        assert!(grep.conflicts_with(&effects("write", "alias.txt")));
        assert!(grep.conflicts_with(&effects("write", ".gitignore")));
        assert!(grep.conflicts_with(&effects("write", "tests/a.rs")));
        assert!(!grep.conflicts_with(&effects("read", "other.txt")));
        assert!(!effects("read", "a.txt").conflicts_with(&effects("write", "b.txt")));
        assert!(!grep.conflicts_with(&effects("grep", "dir")));
        assert!(!grep.conflicts_with(&effects("read", "src")));
        assert!(!grep.conflicts_with(&effects("grep", "src")));
        assert!(effects("read", "dir").conflicts_with(&effects("write", "dir/new.txt")));
        assert!(effects("write", "new").conflicts_with(&effects("write", "new/child")));
    }

    #[test]
    fn shell_effects_do_not_trust_path_resolved_builtins() {
        use crate::tool::effects::{EffectClass, Exclusivity};

        let tools = crate::core_kernel::kernel::tools::standard_registry();
        let bash = tools.resolve("bash").unwrap();
        for command in [
            "true",
            ":",
            "false",
            "true > output",
            "true | false",
            "true; false",
            "$(true)",
        ] {
            let effects = bash.call_effects(&json!({"command": command}), Path::new("."));
            assert_eq!(effects.effect_class, EffectClass::ProcessExec);
            assert_eq!(effects.exclusivity, Exclusivity::Exclusive);
        }
    }

    #[tokio::test]
    async fn file_capture_stays_within_declared_builtin_writes() {
        use crate::tool::effects::{Exclusivity, ResourceKey};
        use crate::tool::{
            Action, Mode, PermissionPlane, PermissionRules, Rule, SkillCatalogEntry,
            SkillCatalogOrigin, SkillPlane, ToolCtx,
        };
        use std::sync::Arc;
        use tokio_util::sync::CancellationToken;

        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path();
        assert!(git(workdir, &["init", "-q"]).await.is_some());
        std::fs::write(workdir.join("source.txt"), "alpha").unwrap();
        std::fs::write(workdir.join("untouched.txt"), "sentinel").unwrap();
        let (permission, _asks) = PermissionPlane::new(PermissionRules::new(
            [
                Action::Read,
                Action::Grep,
                Action::Skill,
                Action::Edit,
                Action::Bash,
            ]
            .map(|action| Rule::new(action, "*", Mode::Allow))
            .to_vec(),
        ));
        let mut ctx = ToolCtx::new(workdir.into(), permission, CancellationToken::new());
        ctx.skills = SkillPlane::from_snapshot(Arc::new(vec![SkillCatalogEntry {
            name: "demo".into(),
            description: "Demo skill".into(),
            content: "Read instructions.".into(),
            allowed_tools: Vec::new(),
            model: None,
            path: workdir.join("SKILL.md"),
            dir: workdir.into(),
            origin: SkillCatalogOrigin::Embedded,
            disable_model_invocation: false,
        }]));
        let store = SessionStore::connect_memory().await.unwrap();
        let session = SessionId::new();
        store
            .append_event(
                session,
                &Event::SessionCreated {
                    session,
                    parent: None,
                    agent: hya_native_v3_wire::domain::AgentName::new("build"),
                    model: hya_native_v3_wire::domain::ModelRef::new("fake"),
                    workdir: workdir.to_string_lossy().into_owned(),
                    project: None,
                    kind: hya_native_v3_wire::domain::SessionKind::Project,
                },
            )
            .await
            .unwrap();

        let registry = crate::core_kernel::kernel::tools::standard_registry();
        for (name, input, expected) in [
            ("read", json!({"path":"source.txt"}), None),
            ("grep", json!({"pattern":"alpha"}), None),
            ("skill", json!({"name":"demo"}), None),
            (
                "edit",
                json!({"path":"source.txt","old":"alpha","new":"beta"}),
                Some("source.txt"),
            ),
            (
                "write",
                json!({"path":"new.txt","content":"created"}),
                Some("new.txt"),
            ),
        ] {
            let resolved = registry.resolve(name).unwrap();
            let effects = resolved.call_effects(&input, workdir);
            assert_eq!(effects.exclusivity, Exclusivity::Concurrent, "{name}");
            let expected_key = expected.and_then(|path| ResourceKey::for_path(workdir, path));

            // Use the repo-wide capture so an unexpected write elsewhere is visible.
            let watches = crate::core_kernel::kernel::WorkspaceWatches::default();
            let capture = FileCapture::git(workdir, workdir, &watches).await;
            assert!(matches!(&capture.0, Capture::Shell(Some(_))));
            let output = resolved.tool.execute(&ctx, input).await.unwrap();
            let (_, changes, _) = capture
                .finish_at(
                    &store,
                    session,
                    MessageId::new(),
                    Some(ToolCallId::new()),
                    Some(&output),
                    Vec::new(),
                    &watches,
                    &mut BatchBlobBudget::default(),
                )
                .await
                .unwrap();
            match (changes, expected, expected_key) {
                (None, None, None) => assert!(effects.write_set.is_empty(), "{name}"),
                (Some(Event::FilesChanged { files, .. }), Some(path), Some(key)) => {
                    assert_eq!(files.len(), 1, "{name}: {files:?}");
                    assert_eq!(
                        Path::new(&files[0].path),
                        workdir.canonicalize().unwrap().join(path)
                    );
                    assert_eq!(effects.write_set, [key].into(), "{name}");
                }
                (observed, _, _) => panic!("{name} observed unexpected effects: {observed:?}"),
            }
        }
    }

    #[cfg(target_os = "linux")]
    async fn check_git_metadata_invalidation(linked: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        let run = |root: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        run(&main, &["init", "-q"]);
        std::fs::write(main.join("tracked"), "old").unwrap();
        run(&main, &["add", "tracked"]);
        run(&main, &["commit", "-qm", "baseline"]);
        let root = if linked {
            let linked = tmp.path().join("linked");
            run(
                &main,
                &["worktree", "add", "-qb", "linked", linked.to_str().unwrap()],
            );
            assert!(linked.join(".git").is_file());
            linked
        } else {
            main.clone()
        };
        let watches = crate::core_kernel::kernel::WorkspaceWatches::default();
        std::fs::write(root.join("tracked"), "new").unwrap();
        let initial = GitCapture::before(&root, &root, &watches).await.unwrap();
        let cut = initial.before.cut.expect("native Git worktree watch");
        assert!(initial.before.dirty.contains_key("tracked"));
        if linked {
            assert_eq!(
                initial.repo.common,
                main.join(".git").canonicalize().unwrap()
            );
            assert_ne!(initial.repo.gitdir, initial.repo.common);
        }
        for args in [
            &["add", "tracked"][..],
            &["commit", "-qm", "changed"],
            &["checkout", "-qb", "same-tree"],
            &["pack-refs", "--all", "--prune"],
            &["reset", "--soft", "HEAD^"],
        ] {
            let span = GitCapture::before(&root, &root, &watches).await.unwrap();
            let before = span.before.clone();
            run(&root, args);
            // Each operation above changes metadata while leaving the working file alone.
            assert_eq!(watches.git_cut(&root).await, Some(cut), "{args:?}");
            assert!(span.after(&watches).await.is_empty(), "{args:?}");
            let next = GitCapture::before(&root, &root, &watches).await.unwrap();
            assert_ne!(next.before.fingerprint, before.fingerprint, "{args:?}");
            assert_eq!(next.before.tree, head_tree(&root).await, "{args:?}");
            assert_eq!(
                next.before.dirty.contains_key("tracked"),
                matches!(args[0], "add" | "reset"),
                "{args:?}"
            );
            let (_, cached) = watches.git.get(&root).unwrap();
            assert!(Arc::ptr_eq(&cached, &next.before));
        }

        // An external write between spans must be refreshed before the next command.
        std::fs::write(root.join("tracked"), "external").unwrap();
        let next = GitCapture::before(&root, &root, &watches).await.unwrap();
        assert!(
            matches!(&next.before.dirty["tracked"], Prior::Content(bytes) if bytes == b"external")
        );
        assert!(next.after(&watches).await.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn git_metadata_invalidates_clean_worktree_cut() {
        check_git_metadata_invalidation(false).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linked_worktree_git_metadata_invalidates_clean_worktree_cut() {
        check_git_metadata_invalidation(true).await;
    }

    #[tokio::test]
    #[ignore = "serial release baseline; requires git and bash"]
    async fn read_in_code_git_capture() {
        use std::time::Instant;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output);
        };
        git(&["init", "-q"]);
        std::fs::write(root.join("tracked.rs"), "fn main() {}").unwrap();
        git(&["add", "tracked.rs"]);
        git(&[
            "-c",
            "user.name=Baseline",
            "-c",
            "user.email=baseline@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "fixture",
        ]);
        for sample in 0..5 {
            let watches = crate::core_kernel::kernel::WorkspaceWatches::default();
            let t = Instant::now();
            let capture = GitCapture::before(&root, &root, &watches).await.unwrap();
            let before = t.elapsed();
            let t = Instant::now();
            for _ in 0..16 {
                let output = tokio::process::Command::new("bash")
                    .args(["-c", "true"])
                    .current_dir(&root)
                    .output()
                    .await
                    .unwrap();
                assert!(output.status.success());
            }
            let body = t.elapsed();
            let t = Instant::now();
            assert!(capture.after(&watches).await.is_empty());
            let after = t.elapsed();
            let us = 1e6 / 16.;
            println!(
                "git_capture sample={sample} before_us={:.3} bash_us={:.3} after_us={:.3} capture_us={:.3}",
                before.as_secs_f64() * us,
                body.as_secs_f64() * us,
                after.as_secs_f64() * us,
                (before + after).as_secs_f64() * us
            );
        }
    }

    #[tokio::test]
    #[ignore = "serial release baseline"]
    async fn read_in_code_file_snapshot_hashing() {
        use std::{hint::black_box, time::Instant};
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.rs");
        let store = SessionStore::connect_memory().await.unwrap();
        for sample in 0..5 {
            for size in [4096, 262144] {
                let session = SessionId::new();
                let bytes = vec![b'x'; size];
                tokio::fs::write(&source, &bytes).await.unwrap();
                let mut budget = BatchBlobBudget::load(&store, session).await.unwrap();
                let t = Instant::now();
                for _ in 0..100 {
                    black_box(content_hash(black_box(&bytes)));
                }
                let hash_us = t.elapsed().as_secs_f64() * 1e4;
                let t = Instant::now();
                for _ in 0..100 {
                    let result = budget
                        .snapshot_path(&store, session, &source)
                        .await
                        .unwrap();
                    assert!(
                        matches!(result, FileState::Stored { size: n, .. } if n == size as u64)
                    );
                }
                println!(
                    "file sample={sample} bytes={size} hash_us={hash_us:.3} snapshot_us={:.3}",
                    t.elapsed().as_secs_f64() * 1e4
                );
            }
        }
    }

    #[test]
    fn patch_headers_name_every_target() {
        let workdir = Path::new("/w");
        let patch = "*** Begin Patch\n*** Add File: new.txt\n+x\n*** Update File: src/a.rs\n*** Move to: src/b.rs\n@@\n-a\n+b\n*** Delete File: ./old/../gone.txt\n*** End Patch";
        let paths = target_paths("apply_patch", &json!({ "patchText": patch }), workdir);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/w/gone.txt"),
                PathBuf::from("/w/new.txt"),
                PathBuf::from("/w/src/a.rs"),
                PathBuf::from("/w/src/b.rs"),
            ]
        );
    }

    #[test]
    fn write_and_edit_targets_resolve_against_the_workdir() {
        let workdir = Path::new("/w");
        assert_eq!(
            target_paths("write", &json!({"path": "a/../b.txt"}), workdir),
            vec![PathBuf::from("/w/b.txt")]
        );
        assert_eq!(
            target_paths("edit", &json!({"file_path": "/abs/c.txt"}), workdir),
            vec![PathBuf::from("/abs/c.txt")]
        );
        assert!(target_paths("write", &json!({"path": "local://scratch"}), workdir).is_empty());
    }

    #[test]
    fn content_hash_is_lowercase_sha256_hex() {
        assert_eq!(
            content_hash(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[tokio::test]
    async fn full_blob_budget_reuses_stored_hash_and_hashes_omitted_content_once() {
        let store = SessionStore::connect_memory().await.unwrap();
        let session = SessionId::new();
        let stored = b"stored";
        let hash = content_hash(stored);
        let mut budget = BatchBlobBudget {
            state: BudgetState::Loaded {
                used: MAX_SESSION_BLOB_BYTES,
                hashes: HashSet::from([hash.clone()]),
            },
            ..BatchBlobBudget::default()
        };
        let mut blobs = Vec::new();
        for _ in 0..2 {
            let state = budget
                .keep_prior(&store, session, Prior::Content(stored.to_vec()), &mut blobs)
                .await
                .unwrap();
            assert_eq!(
                state,
                FileState::Stored {
                    hash: hash.clone(),
                    size: stored.len() as u64
                }
            );
            let state = budget
                .keep_prior(
                    &store,
                    session,
                    Prior::Content(b"omitted".to_vec()),
                    &mut blobs,
                )
                .await
                .unwrap();
            assert_eq!(
                state,
                FileState::Omitted {
                    size: 7,
                    reason: "session_cap".into()
                }
            );
        }
        assert!(blobs.is_empty());
        assert_eq!(budget.hashed_bytes, stored.len() + 7);
    }

    #[tokio::test]
    async fn edit_wave_loads_and_commits_once_and_hashes_distinct_contents() {
        const CALLS: usize = 16;
        const UNIQUE: usize = 4;
        const BYTES: usize = 32 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.db");
        let store = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
        let session = SessionId::new();
        let message = MessageId::new();
        let watches = crate::core_kernel::kernel::WorkspaceWatches::default();
        let mut budget = BatchBlobBudget::default();
        let mut checkpoint = None;
        let mut blobs = Vec::new();
        let mut events = Vec::new();
        for index in 0..CALLS {
            let name = format!("file-{index}");
            let path = dir.path().join(&name);
            tokio::fs::write(&path, vec![(index % UNIQUE) as u8; BYTES])
                .await
                .unwrap();
            let capture = FileCapture::full("edit", &json!({"path": name}), dir.path()).await;
            tokio::fs::write(&path, b"edited").await.unwrap();
            let (prior, event, _) = capture
                .finish_in_wave(
                    &store,
                    session,
                    message,
                    Some(ToolCallId::new()),
                    Some(&json!("ok")),
                    (&watches, dir.path()),
                    &mut budget,
                    &mut checkpoint,
                )
                .await
                .unwrap();
            blobs.extend(prior);
            events.push((session, event.unwrap()));
        }
        assert_eq!(budget.inventory_reads, 1);
        assert_eq!(budget.hashed_bytes, UNIQUE * BYTES);
        assert_eq!(blobs.len(), UNIQUE);
        let before = store.write_queue_metrics().unwrap().writer_groups;
        let envelopes = store
            .append_events_batch_with_blobs(session, blobs, events)
            .await
            .unwrap();
        let transactions = store.write_queue_metrics().unwrap().writer_groups - before;
        assert_eq!(transactions, 1);
        assert_eq!(envelopes.len(), CALLS);
        assert_eq!(
            store.file_blob_bytes(session).await.unwrap(),
            (UNIQUE * BYTES) as u64
        );
        for envelope in envelopes {
            let Event::FilesChanged {
                files,
                call: Some(_),
                ..
            } = envelope.event
            else {
                panic!("expected an attributed file change");
            };
            let FileState::Stored { hash, size } = &files[0].before else {
                panic!("duplicate contents must still be restorable");
            };
            let index = files[0]
                .path
                .rsplit_once('-')
                .unwrap()
                .1
                .parse::<usize>()
                .unwrap();
            assert_eq!(*size, BYTES as u64);
            assert_eq!(
                store.file_blob(session, hash).await.unwrap().unwrap(),
                vec![(index % UNIQUE) as u8; BYTES],
            );
        }
        eprintln!(
            "edits={CALLS} inventory_queries={} write_transactions={transactions} unique_blob_inserts={UNIQUE} sha256_bytes={} candidate_bytes={}",
            budget.inventory_reads,
            budget.hashed_bytes,
            CALLS * BYTES,
        );
    }

    #[tokio::test]
    async fn file_capture_omits_with_store_unavailable_when_first_blob_budget_read_fails() {
        let dir = tempfile::Builder::new()
            .prefix("hya-snapshot-omitted-")
            .tempdir()
            .unwrap();
        let db = dir.path().join("hya.db");
        let workdir = dir.path().join("work");
        tokio::fs::create_dir_all(&workdir).await.unwrap();
        let file = workdir.join("a.txt");
        tokio::fs::write(&file, b"before").await.unwrap();

        let store = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
        let session = SessionId::new();
        store
            .append_event(
                session,
                &Event::SessionCreated {
                    session,
                    parent: None,
                    agent: hya_native_v3_wire::domain::AgentName::new("build"),
                    model: hya_native_v3_wire::domain::ModelRef::new("fake"),
                    workdir: workdir.to_string_lossy().into_owned(),
                    project: None,
                    kind: hya_native_v3_wire::domain::SessionKind::Project,
                },
            )
            .await
            .unwrap();

        let capture = FileCapture::full("write", &json!({ "path": "a.txt" }), &workdir).await;
        tokio::fs::write(&file, b"after").await.unwrap();
        // Unlink the database file before `read_pool` opens any connection so the first
        // `file_blob_inventory` query fails with SQLITE_CANTOPEN.
        std::fs::remove_file(&db).unwrap();

        let (blobs, event, _stamps) = capture
            .finish_at(
                &store,
                session,
                MessageId::new(),
                Some(ToolCallId::new()),
                Some(&json!("ok")),
                Vec::new(),
                &crate::core_kernel::kernel::WorkspaceWatches::default(),
                &mut BatchBlobBudget::default(),
            )
            .await
            .expect("edit must continue when initial blob-budget read fails");
        assert!(blobs.is_empty());
        match event.expect("FilesChanged event") {
            Event::FilesChanged { files, .. } => {
                assert_eq!(files.len(), 1);
                assert_eq!(
                    files[0].before,
                    FileState::Omitted {
                        size: 6,
                        reason: "store unavailable".to_string(),
                    }
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn file_capture_propagates_non_storage_blob_budget_error() {
        let err = omit_or_propagate_budget_error(
            SessionId::new(),
            6,
            crate::store::StoreError::SessionKeyData("invalid key".into()),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            CoreError::Store(crate::store::StoreError::SessionKeyData(_))
        ));
    }

    #[cfg(target_os = "linux")]
    struct ShmReadStall(std::fs::File);

    #[cfg(target_os = "linux")]
    impl ShmReadStall {
        fn acquire(db: &Path) -> Self {
            use std::os::unix::io::AsRawFd;
            let shm_path = format!("{}-shm", db.display());
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&shm_path)
                .unwrap();
            let lock = libc::flock {
                l_type: libc::F_WRLCK as libc::c_short,
                l_whence: libc::SEEK_SET as libc::c_short,
                l_start: 120,
                l_len: 8,
                l_pid: 0,
            };
            assert_eq!(
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &lock) },
                0
            );
            Self(file)
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for ShmReadStall {
        fn drop(&mut self) {
            use std::os::unix::io::AsRawFd;
            let lock = libc::flock {
                l_type: libc::F_UNLCK as libc::c_short,
                l_whence: libc::SEEK_SET as libc::c_short,
                l_start: 120,
                l_len: 8,
                l_pid: 0,
            };
            unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_OFD_SETLK, &lock) };
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn file_capture_omits_with_store_unavailable_when_healthy_read_stalls() {
        let dir = tempfile::Builder::new()
            .prefix("hya-snapshot-stall-")
            .tempdir()
            .unwrap();
        let db = dir.path().join("hya.db");
        let workdir = dir.path().join("work");
        tokio::fs::create_dir_all(&workdir).await.unwrap();
        let file = workdir.join("a.txt");
        tokio::fs::write(&file, b"before").await.unwrap();

        let store = SessionStore::connect_with_write_timeout(
            db.to_str().unwrap(),
            std::time::Duration::from_millis(40),
        )
        .await
        .unwrap();
        let session = SessionId::new();
        store
            .append_event(
                session,
                &Event::SessionCreated {
                    session,
                    parent: None,
                    agent: hya_native_v3_wire::domain::AgentName::new("build"),
                    model: hya_native_v3_wire::domain::ModelRef::new("fake"),
                    workdir: workdir.to_string_lossy().into_owned(),
                    project: None,
                    kind: hya_native_v3_wire::domain::SessionKind::Project,
                },
            )
            .await
            .unwrap();
        // Warm `read_pool` on healthy disk, then stall shm locks while writes stay healthy.
        assert_eq!(store.file_blob_bytes(session).await.unwrap(), 0);
        let capture = FileCapture::full("write", &json!({ "path": "a.txt" }), &workdir).await;
        tokio::fs::write(&file, b"after").await.unwrap();

        let _stall = ShmReadStall::acquire(&db);
        let (blobs, event, _stamps) = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            capture.finish_at(
                &store,
                session,
                MessageId::new(),
                Some(ToolCallId::new()),
                Some(&json!("ok")),
                Vec::new(),
                &crate::core_kernel::kernel::WorkspaceWatches::default(),
                &mut BatchBlobBudget::default(),
            ),
        )
        .await
        .expect("stalled blob budget read must cut off at READ_TIMEOUT")
        .expect("stalled blob budget read must omit rather than abort");
        assert!(blobs.is_empty());
        match event.expect("FilesChanged event") {
            Event::FilesChanged { files, .. } => {
                assert_eq!(files.len(), 1);
                assert_eq!(
                    files[0].before,
                    FileState::Omitted {
                        size: 6,
                        reason: "store unavailable".to_string(),
                    }
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn file_capture_skips_budget_read_when_no_prior_needs_a_blob() {
        let dir = tempfile::Builder::new()
            .prefix("hya-snapshot-lazy-")
            .tempdir()
            .unwrap();
        let db = dir.path().join("hya.db");
        let workdir = dir.path().join("work");
        tokio::fs::create_dir_all(&workdir).await.unwrap();
        let file = workdir.join("new.txt");

        let store = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
        let session = SessionId::new();
        store
            .append_event(
                session,
                &Event::SessionCreated {
                    session,
                    parent: None,
                    agent: hya_native_v3_wire::domain::AgentName::new("build"),
                    model: hya_native_v3_wire::domain::ModelRef::new("fake"),
                    workdir: workdir.to_string_lossy().into_owned(),
                    project: None,
                    kind: hya_native_v3_wire::domain::SessionKind::Project,
                },
            )
            .await
            .unwrap();
        let capture = FileCapture::full("write", &json!({ "path": "new.txt" }), &workdir).await;
        tokio::fs::write(&file, b"created").await.unwrap();

        // Lock shm so any `file_blob_bytes` read would stall for `READ_TIMEOUT` (5s).
        let _stall = ShmReadStall::acquire(&db);
        let (blobs, event, _stamps) = tokio::time::timeout(
            std::time::Duration::from_millis(80),
            capture.finish_at(
                &store,
                session,
                MessageId::new(),
                Some(ToolCallId::new()),
                Some(&json!("ok")),
                Vec::new(),
                &crate::core_kernel::kernel::WorkspaceWatches::default(),
                &mut BatchBlobBudget::default(),
            ),
        )
        .await
        .expect("Prior::Absent must not query file_blob_bytes")
        .unwrap();
        assert!(blobs.is_empty());
        match event.expect("FilesChanged event") {
            Event::FilesChanged { files, .. } => {
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].before, FileState::Absent);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
