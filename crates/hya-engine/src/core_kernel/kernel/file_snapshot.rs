use super::ToolFileCheckpoint;
use crate::{
    core_kernel::error::CoreError,
    store::{FileBlob, SessionStore},
    tool::effects::is_read_only_shell_command,
};
use hya_native_v3_wire::domain::{
    Event, FileChange, FileState, MessageId, SessionId, ToolCallId, event::FileStamp,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub type CapturedFiles = (Vec<FileBlob>, Option<Event>, Vec<FileStamp>);
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_SESSION_BLOB_BYTES: u64 = 256 * 1024 * 1024;
const STATUS_ARGS: &[&str] = &[
    "status",
    "--porcelain=v1",
    "-z",
    "--untracked-files=all",
    "--no-renames",
];
#[derive(Clone, Debug)]
enum Prior {
    Absent,
    NotFile,
    Content(Vec<u8>),
    Omitted(u64, Option<SystemTime>, &'static str),
}
#[derive(Clone, Debug)]
struct GitSnap {
    reservation_root: PathBuf,
    root: PathBuf,
    tree: Option<String>,
    dirty: BTreeMap<String, Prior>,
    skip: Option<String>,
}
#[derive(Clone, Debug, Default)]
enum Capture {
    #[default]
    None,
    Read(Option<PathBuf>, Option<PathBuf>),
    Paths(Vec<(PathBuf, Prior)>),
    Shell(Option<Box<GitSnap>>),
}
#[derive(Clone, Debug, Default)]
pub struct FileCapture(Capture);
impl FileCapture {
    pub async fn full_watched(
        tool: &str,
        input: &Value,
        wd: &Path,
        _: &super::WorkspaceWatches,
    ) -> Self {
        match tool {
            "read" | "lsp" | "grep" => {
                let raw = txt(input, "path")
                    .filter(|p| !p.is_empty())
                    .or_else(|| txt(input, "filePath"));
                let p = raw.filter(|p| !p.contains("://")).map(|p| resolve(wd, p));
                Self(Capture::Read(p, (tool == "grep").then(|| wd.to_path_buf())))
            }
            "write" | "edit" | "apply_patch" | "patch" => {
                let paths: Vec<_> = if matches!(tool, "write" | "edit") {
                    let raw = txt(input, "path").or_else(|| txt(input, "file_path"));
                    raw.filter(|p| !p.contains("://"))
                        .map(|p| resolve(wd, p))
                        .into_iter()
                        .collect()
                } else {
                    crate::tool::path::patch_input_paths(input)
                        .map(|p| resolve(wd, p))
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect()
                };
                let mut cap = Self(Capture::Paths(Vec::with_capacity(paths.len())));
                cap.add_paths(paths).await;
                cap
            }
            "bash" if txt(input, "command").is_some_and(is_read_only_shell_command) => {
                Self::default()
            }
            "bash" | "shell" if txt(input, "command").is_some() => {
                let cwd = txt(input, "cwd").map(|c| resolve(wd, c));
                let snap = GitSnap::before(cwd.as_deref().unwrap_or(wd), wd).await;
                Self(Capture::Shell(snap.map(Box::new)))
            }
            _ => Self::default(),
        }
    }
    pub async fn add_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let mut extra = None;
        for p in paths {
            let list = match &mut self.0 {
                Capture::Paths(v) => v,
                Capture::None | Capture::Read(..) => extra.get_or_insert_with(Vec::new),
                Capture::Shell(_) => return,
            };
            if !list.iter().any(|(e, _)| e == &p) {
                list.push((p.clone(), read_prior(&p, MAX_FILE_BYTES).await));
            }
        }
        if let Some(v) = extra {
            self.0 = Capture::Paths(v);
        }
    }
    pub fn merge_writes(&mut self, late: Self) {
        let Capture::Paths(late) = late.0 else { return };
        match &mut self.0 {
            Capture::Paths(prior) => {
                for (p, s) in late {
                    if !prior.iter().any(|(e, _)| e == &p) {
                        prior.push((p, s));
                    }
                }
            }
            Capture::None | Capture::Read(..) => self.0 = Capture::Paths(late),
            Capture::Shell(_) => {}
        }
    }
    pub async fn shell_unchanged(&self, _: &super::WorkspaceWatches) -> bool {
        matches!(&self.0, Capture::Shell(Some(s)) if s.unchanged().await)
    }
    pub fn covers_shell_cwd(&self, cwd: &Path) -> bool {
        let Capture::Shell(Some(s)) = &self.0 else {
            return false;
        };
        let canon = cwd.canonicalize().ok();
        let base = canon.as_deref().unwrap_or(cwd);
        // An explicit Bash cwd can reserve only part of the Git worktree.
        base.starts_with(&s.reservation_root)
            && base.ancestors().find(|d| d.join(".git").exists()) == Some(s.root.as_path())
    }
    pub async fn finish(
        self,
        store: &SessionStore,
        session: SessionId,
        message: MessageId,
        call: ToolCallId,
        output: Option<&Value>,
        ws: (&super::WorkspaceWatches, &Path),
    ) -> Result<CapturedFiles, CoreError> {
        let mut b = BatchBlobBudget::default();
        self.finish_span(store, session, message, Some(call), output, ws, &mut b)
            .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn finish_span(
        self,
        store: &SessionStore,
        session: SessionId,
        message: MessageId,
        call: Option<ToolCallId>,
        output: Option<&Value>,
        ws: (&super::WorkspaceWatches, &Path),
        budget: &mut BatchBlobBudget,
    ) -> Result<CapturedFiles, CoreError> {
        self.finish_in_wave(store, session, message, call, output, ws, budget, &mut None)
            .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn finish_in_wave(
        self,
        store: &SessionStore,
        session: SessionId,
        message: MessageId,
        call: Option<ToolCallId>,
        output: Option<&Value>,
        ws: (&super::WorkspaceWatches, &Path),
        budget: &mut BatchBlobBudget,
        checkpoint: &mut Option<ToolFileCheckpoint>,
    ) -> Result<CapturedFiles, CoreError> {
        if matches!(self.0, Capture::None) {
            return Ok((vec![], None, vec![]));
        }
        let ((watches, wd), mut stamps) = (ws, Vec::new());
        if !matches!(self.0, Capture::Shell(_)) && checkpoint.is_none() {
            *checkpoint = Some(watches.tool_cut(wd, session).await);
        }
        let (changed, observed) = match self.0 {
            Capture::None => (vec![], false),
            Capture::Read(path, grep_wd) => {
                if let Some(out) = output {
                    let mut ps: BTreeSet<PathBuf> = path.into_iter().collect();
                    let gs = out
                        .pointer("/metadata/display/groups")
                        .and_then(Value::as_array);
                    if let (Some(wd), Some(gs)) = (grep_wd, gs) {
                        ps.extend(
                            gs.iter()
                                .filter_map(|g| txt(g, "path"))
                                .map(|p| resolve(&wd, p)),
                        );
                    }
                    for p in ps {
                        if let Some(s) = stamp(&p).await
                            && s.size.is_some()
                        {
                            stamps.push(s);
                        }
                    }
                }
                (vec![], false)
            }
            Capture::Paths(paths) => {
                let mut ch = Vec::new();
                for (p, prior) in paths {
                    let diff = changed_since(&p, &prior).await;
                    if (diff || output.is_some())
                        && let Some(s) = stamp(&p).await
                    {
                        stamps.push(s);
                    }
                    if diff {
                        ch.push((p, prior));
                    }
                }
                (ch, false)
            }
            Capture::Shell(snap) => {
                *checkpoint = None;
                let proj = store.read_projection_shared(session).await?;
                let mut w = watches
                    .changes(store, session, proj, BTreeMap::new(), false)
                    .await;
                let sc = std::mem::take(&mut w.files);
                let ch = match snap {
                    Some(s) => s.after().await,
                    None => vec![],
                };
                for (p, _) in &ch {
                    if let Some(s) = stamp(p).await {
                        stamps.push(s);
                    }
                }
                let seen: BTreeSet<_> = stamps.iter().map(|s| s.path.clone()).collect();
                stamps.extend(sc.into_iter().filter(|s| !seen.contains(&s.path)));
                w.tool_observed(&stamps);
                (ch, true)
            }
        };
        if let Some(cp) = checkpoint {
            cp.observe(&stamps);
        }
        if changed.is_empty() {
            return Ok((vec![], None, stamps));
        }
        let (mut blobs, mut files) = (vec![], Vec::with_capacity(changed.len()));
        for (p, prior) in changed {
            let before = budget.keep_prior(store, session, prior, &mut blobs).await?;
            files.push(FileChange {
                path: p.to_string_lossy().into_owned(),
                before,
                observed,
            });
        }
        let ev = Event::FilesChanged {
            session,
            message,
            call,
            files,
        };
        Ok((blobs, Some(ev), stamps))
    }
}
fn txt<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}
async fn stamp(p: &Path) -> Option<FileStamp> {
    let abs = std::path::absolute(p).ok()?;
    stamp_metadata(&abs, tokio::fs::metadata(&abs).await)
}
#[cfg(target_os = "linux")]
pub(super) fn stamp_sync(p: &Path) -> Option<FileStamp> {
    stamp_metadata(p, std::fs::metadata(p))
}
pub(super) fn stamp_metadata(
    p: &Path,
    meta: std::io::Result<std::fs::Metadata>,
) -> Option<FileStamp> {
    let (mtime_ns, size) = match meta {
        Ok(m) if m.is_file() => {
            let ns = match m.modified().ok()?.duration_since(UNIX_EPOCH) {
                Ok(d) => d.as_nanos() as i128,
                Err(e) => -(e.duration().as_nanos() as i128),
            };
            (Some(i64::try_from(ns).ok()?), Some(m.len()))
        }
        Ok(_) => (None, None),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            (None, None)
        }
        Err(_) => return None,
    };
    Some(FileStamp {
        path: p.to_string_lossy().into_owned(),
        mtime_ns,
        size,
    })
}
pub(super) async fn external_changes(known: &BTreeMap<String, FileStamp>) -> Vec<FileStamp> {
    let mut out = vec![];
    for (p, b) in known {
        if let Some(a) = stamp(Path::new(p)).await
            && a != *b
        {
            out.push(a);
        }
    }
    out
}
pub fn observation(session: SessionId, external: bool, files: Vec<FileStamp>) -> Option<Event> {
    (!files.is_empty()).then_some(Event::FilesObserved {
        session,
        external,
        files,
    })
}
fn resolve(wd: &Path, p: &str) -> PathBuf {
    let (raw, mut out) = (Path::new(p), PathBuf::new());
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        wd.join(raw)
    };
    for c in joined.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            o => out.push(o.as_os_str()),
        }
    }
    out
}
async fn read_prior(p: &Path, limit: u64) -> Prior {
    let m = match tokio::fs::metadata(p).await {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Prior::Absent,
        Err(_) => return Prior::Omitted(0, None, "unreadable"),
    };
    if !m.is_file() {
        return Prior::NotFile;
    }
    let omitted = |r| Prior::Omitted(m.len(), m.modified().ok(), r);
    if m.len() > limit {
        return omitted(if m.len() > MAX_FILE_BYTES {
            "too_large"
        } else {
            "snapshot_budget"
        });
    }
    tokio::fs::read(p)
        .await
        .map_or_else(|_| omitted("unreadable"), Prior::Content)
}
pub(crate) async fn verify_restore_snapshot(path: &Path, saved: &FileState) -> Result<(), String> {
    let unchanged = match saved {
        FileState::Absent => matches!(
            tokio::fs::symlink_metadata(path).await,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound
        ),
        FileState::Stored { hash, size } => match read_prior(path, *size).await {
            Prior::Content(bytes) => {
                bytes.len() as u64 == *size && format!("{:x}", Sha256::digest(&bytes)) == *hash
            }
            _ => false,
        },
        FileState::Omitted { .. } => unreachable!("restore checks a restorable snapshot"),
    };
    if unchanged {
        Ok(())
    } else {
        Err("file changed since the snapshot; file left unchanged".into())
    }
}
async fn changed_since(p: &Path, prior: &Prior) -> bool {
    match (prior, tokio::fs::metadata(p).await.ok()) {
        (Prior::Absent, None) => false,
        (Prior::Absent, Some(m)) => m.is_file(),
        (Prior::NotFile, m) => m.is_some_and(|m| m.is_file()),
        (Prior::Content(_) | Prior::Omitted(..), None) => true,
        (Prior::Content(b), Some(m)) => {
            !m.is_file()
                || m.len() != b.len() as u64
                || tokio::fs::read(p).await.map_or(true, |c| c != *b)
        }
        (Prior::Omitted(len, modified, _), Some(m)) => {
            !m.is_file() || m.len() != *len || m.modified().ok() != *modified
        }
    }
}
async fn git(cwd: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false"])
        .args(args)
        .current_dir(cwd)
        .env("GIT_OPTIONAL_LOCKS", "0")
        // A promisor remote would lazily fetch via repo-configured programs.
        .env("GIT_NO_LAZY_FETCH", "1")
        // Older Git needs a nonempty entry that cannot name a remote alias.
        .env("GIT_ALLOW_PROTOCOL", "!")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .ok()?
        .ok()?;
    out.status.success().then_some(out.stdout)
}
async fn git_tree(root: &Path) -> Option<String> {
    let b = git(root, &["rev-parse", "-q", "--verify", "HEAD^{tree}"]).await?;
    let s = String::from_utf8_lossy(&b).trim().to_owned();
    (!s.is_empty()).then_some(s)
}
fn split_nul(b: &[u8]) -> impl Iterator<Item = String> + '_ {
    b.split(|&c| c == 0)
        .filter(|e| !e.is_empty())
        .map(|e| String::from_utf8_lossy(e).into_owned())
}
impl GitSnap {
    fn kept<'a>(
        skip: Option<&'a str>,
        status: &'a [u8],
        strip3: bool,
    ) -> impl Iterator<Item = String> + 'a {
        split_nul(status)
            .filter_map(move |e| {
                if strip3 {
                    e.get(3..).map(str::to_owned)
                } else {
                    Some(e)
                }
            })
            .filter(move |r| !skip.is_some_and(|s| r.starts_with(s)))
    }
    async fn before(cwd: &Path, wd: &Path) -> Option<Self> {
        let (cwd, wd) = (cwd.canonicalize().ok()?, wd.canonicalize().ok()?);
        let raw = git(
            &cwd,
            &["rev-parse", "--path-format=absolute", "--show-toplevel"],
        )
        .await?;
        let root = PathBuf::from(std::str::from_utf8(&raw).ok()?.trim());
        if !root.is_absolute() {
            return None;
        }
        let skip = wd
            .join(".hya")
            .strip_prefix(&root)
            .ok()
            .map(|r| format!("{}/", r.to_string_lossy()));
        let (tree, status) = (git_tree(&root).await, git(&root, STATUS_ARGS).await?);
        let (mut dirty, mut n, mut bytes) = (BTreeMap::new(), 0, 0u64);
        for rel in Self::kept(skip.as_deref(), &status, true) {
            let lim = if n < 2_000 && bytes < 16 * 1024 * 1024 {
                MAX_FILE_BYTES.min(16 * 1024 * 1024 - bytes)
            } else {
                0
            };
            let prior = read_prior(&root.join(&rel), lim).await;
            if let Prior::Content(ref b) = prior {
                n += 1;
                bytes += b.len() as u64;
            }
            dirty.insert(rel, prior);
        }
        Some(Self {
            reservation_root: if cwd.starts_with(&wd) { wd } else { cwd },
            root,
            tree,
            dirty,
            skip,
        })
    }
    async fn status_paths(&self) -> Option<BTreeSet<String>> {
        let status = git(&self.root, STATUS_ARGS).await?;
        Some(Self::kept(self.skip.as_deref(), &status, true).collect())
    }
    async fn unchanged(&self) -> bool {
        if git_tree(&self.root).await != self.tree {
            return false;
        }
        let Some(now) = self.status_paths().await else {
            return false;
        };
        if now.len() != self.dirty.len() || !now.iter().all(|rel| self.dirty.contains_key(rel)) {
            return false;
        }
        for (rel, prior) in &self.dirty {
            if changed_since(&self.root.join(rel), prior).await {
                return false;
            }
        }
        true
    }
    async fn after(self) -> Vec<(PathBuf, Prior)> {
        let Some(mut cands) = self.status_paths().await else {
            return vec![];
        };
        cands.extend(self.dirty.keys().cloned());
        let after_tree = git_tree(&self.root).await;
        if after_tree != self.tree {
            let args: &[&str] = match (&self.tree, &after_tree) {
                (Some(a), Some(b)) => {
                    &["diff-tree", "-r", "--name-only", "-z", "--no-renames", a, b]
                }
                (None, Some(t)) | (Some(t), None) => &["ls-tree", "-r", "--name-only", "-z", t],
                (None, None) => &[],
            };
            if !args.is_empty()
                && let Some(b) = git(&self.root, args).await
            {
                cands.extend(Self::kept(self.skip.as_deref(), &b, false));
            }
        }
        let mut changed = vec![];
        for rel in cands {
            let path = self.root.join(&rel);
            let prior = match self.dirty.get(&rel) {
                Some(p) => p.clone(),
                None => self.clean_prior(&rel).await,
            };
            if changed_since(&path, &prior).await {
                changed.push((path, prior));
            }
        }
        changed
    }
    async fn clean_prior(&self, rel: &str) -> Prior {
        let Some(tree) = &self.tree else {
            return Prior::Absent;
        };
        let spec = format!("{tree}:{rel}");
        let Some(sz) = git(&self.root, &["cat-file", "-s", &spec]).await else {
            return Prior::Absent;
        };
        let len: u64 = String::from_utf8_lossy(&sz).trim().parse().unwrap_or(0);
        if len > MAX_FILE_BYTES {
            return Prior::Omitted(len, None, "too_large");
        }
        git(&self.root, &["cat-file", "blob", &spec])
            .await
            .map_or(Prior::Omitted(len, None, "unreadable"), Prior::Content)
    }
}
#[derive(Default)]
enum BudgetState {
    #[default]
    Unloaded,
    Loaded(u64, HashSet<String>),
    Unavailable,
}
#[derive(Default)]
pub struct BatchBlobBudget(BudgetState);
impl BatchBlobBudget {
    pub async fn load(store: &SessionStore, session: SessionId) -> Result<Self, CoreError> {
        let inv = store.file_blob_inventory(session).await?;
        Ok(Self(BudgetState::Loaded(
            inv.values().sum(),
            inv.into_keys().collect(),
        )))
    }
    pub async fn snapshot_path(
        &mut self,
        store: &SessionStore,
        session: SessionId,
        path: &Path,
    ) -> Result<FileState, CoreError> {
        let mut blobs = vec![];
        let prior = read_prior(path, MAX_FILE_BYTES).await;
        let st = self.keep_prior(store, session, prior, &mut blobs).await?;
        if let Some((h, b)) = blobs.pop() {
            store.put_file_blob(session, &h, &b).await?;
        }
        Ok(st)
    }
    async fn keep_prior(
        &mut self,
        store: &SessionStore,
        session: SessionId,
        prior: Prior,
        blobs: &mut Vec<FileBlob>,
    ) -> Result<FileState, CoreError> {
        let omitted = |size, r: &str| {
            Ok(FileState::Omitted {
                size,
                reason: r.into(),
            })
        };
        let bytes = match prior {
            Prior::Absent | Prior::NotFile => return Ok(FileState::Absent),
            Prior::Content(b) => b,
            Prior::Omitted(size, _, r) => return omitted(size, r),
        };
        let size = bytes.len() as u64;
        if matches!(self.0, BudgetState::Unloaded) {
            match store.file_blob_inventory(session).await {
                Ok(inv) => {
                    self.0 = BudgetState::Loaded(inv.values().sum(), inv.into_keys().collect())
                }
                Err(e) if e.is_storage_fault() => {
                    self.0 = BudgetState::Unavailable;
                    return omitted(size, "store unavailable");
                }
                Err(e) => return Err(e.into()),
            }
        }
        let BudgetState::Loaded(used, hashes) = &mut self.0 else {
            return omitted(size, "store unavailable");
        };
        let hash = format!("{:x}", Sha256::digest(&bytes));
        if !hashes.contains(&hash) {
            if used.saturating_add(size) > MAX_SESSION_BLOB_BYTES {
                return omitted(size, "session_cap");
            }
            *used += size;
            hashes.insert(hash.clone());
            blobs.push((hash.clone(), bytes));
        }
        Ok(FileState::Stored { hash, size })
    }
}

#[cfg(all(test, unix))]
#[path = "../../../../hya-backend/tests/support/git_protocol_probe.rs"]
mod git_protocol_probe;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[tokio::test]
    async fn snapshot_git_sets_transport_deny_sentinel() {
        git_protocol_probe::check(
            concat!(
                module_path!(),
                "::snapshot_git_sets_transport_deny_sentinel"
            ),
            async {
                let cwd = tempfile::tempdir().unwrap();
                assert!(git(cwd.path(), &["--version"]).await.is_some());
            },
        )
        .await;
    }

    #[tokio::test]
    async fn capture_write_edit_read_and_blob_dedup_workflow() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::connect_memory().await.unwrap();
        let (session, msg, watches) = (
            SessionId::new(),
            MessageId::new(),
            super::super::WorkspaceWatches::default(),
        );
        let f = dir.path().join("a.txt");
        std::fs::write(&f, "before").unwrap();
        let cap =
            FileCapture::full_watched("edit", &json!({"path": "a.txt"}), dir.path(), &watches)
                .await;
        std::fs::write(&f, "after").unwrap();
        let mut budget = BatchBlobBudget::default();
        let (blobs, ev, stamps) = cap
            .finish_span(
                &store,
                session,
                msg,
                Some(ToolCallId::new()),
                Some(&json!({})),
                (&watches, dir.path()),
                &mut budget,
            )
            .await
            .unwrap();
        assert_eq!(blobs.len(), 1);
        assert!(matches!(ev, Some(Event::FilesChanged { ref files, .. }) if files.len() == 1));
        assert!(observation(session, false, stamps).is_some());

        let f2 = dir.path().join("b.txt");
        std::fs::write(&f2, "before").unwrap();
        let cap2 =
            FileCapture::full_watched("write", &json!({"path": "b.txt"}), dir.path(), &watches)
                .await;
        std::fs::write(&f2, "changed").unwrap();
        let (blobs2, _, _) = cap2
            .finish_span(
                &store,
                session,
                msg,
                Some(ToolCallId::new()),
                Some(&json!({})),
                (&watches, dir.path()),
                &mut budget,
            )
            .await
            .unwrap();
        assert!(blobs2.is_empty());
    }

    #[tokio::test]
    async fn capture_bash_inside_git_repo_records_modified_and_created_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "t@t"],
            &["config", "user.name", "t"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let nested = root.join("nested");
        let other = root.join("other");
        std::fs::create_dir(&nested).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(nested.join("tracked.txt"), "v1").unwrap();
        for args in [&["add", "."][..], &["commit", "-q", "-m", "init"]] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let watches = super::super::WorkspaceWatches::default();
        let read = FileCapture::full_watched(
            "bash",
            &json!({"command": "cat nested/tracked.txt | head -n 1"}),
            root,
            &watches,
        )
        .await;
        assert!(matches!(read.0, Capture::None));
        let cap = FileCapture::full_watched(
            "bash",
            &json!({"cwd": "../nested", "command": "echo v2 > tracked.txt; echo fresh > new.txt"}),
            &other,
            &watches,
        )
        .await;
        assert!(cap.covers_shell_cwd(&nested));
        assert!(!cap.covers_shell_cwd(&other));
        std::fs::write(nested.join("tracked.txt"), "v2").unwrap();
        std::fs::write(nested.join("new.txt"), "fresh").unwrap();
        let store = SessionStore::connect_memory().await.unwrap();
        let (blobs, ev, stamps) = cap
            .finish(
                &store,
                SessionId::new(),
                MessageId::new(),
                ToolCallId::new(),
                Some(&json!({})),
                (&watches, root),
            )
            .await
            .unwrap();
        assert_eq!(blobs[0].1, b"v1");
        assert!(
            matches!(ev, Some(Event::FilesChanged { ref files, .. }) if files.len() == 2)
                && stamps.len() >= 2
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn capture_does_not_run_repo_configured_upload_pack() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed: {out:?}");
            out.stdout
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(root.join("README.md"), "v1").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        let marker = root.join("upload-pack-ran");
        let script = dir.path().join("upload-pack.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        for (key, value) in [
            ("core.repositoryformatversion", "1"),
            ("extensions.partialClone", "origin"),
            ("remote.origin.url", root.to_str().unwrap()),
            ("remote.origin.promisor", "true"),
            ("remote.origin.uploadpack", script.to_str().unwrap()),
        ] {
            git(&["config", key, value]);
        }
        let head = String::from_utf8(git(&["rev-parse", "HEAD"])).unwrap();
        let (prefix, suffix) = head.trim().split_at(2);
        std::fs::remove_file(root.join(".git/objects").join(prefix).join(suffix)).unwrap();

        FileCapture::full_watched(
            "bash",
            &json!({"command": "echo v2 > README.md"}),
            root,
            &super::super::WorkspaceWatches::default(),
        )
        .await;
        assert!(!marker.exists(), "repo-configured upload-pack ran");
    }
}
