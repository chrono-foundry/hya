//! Per-runtime native watches for the session's durable workspace observations.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use hya_proto::{Projection, SessionId, event::FileStamp};
use hya_store::SessionStore;

use super::{Emit, file_snapshot};
use crate::error::CoreError;

#[cfg(target_os = "linux")]
mod native;
#[cfg(target_os = "linux")]
use {
    native::{Cut, Filter, Monitor, Snapshot, lock},
    std::{
        collections::VecDeque,
        fs, io,
        path::PathBuf,
        sync::Mutex,
        time::{Duration, Instant},
    },
};

/// Shared by the sessions of an engine. Dropping the last handle releases its watches.
///
/// On Linux, the first checkpoint inventories the workspace, and later
/// checkpoints use native events to pick up edits, new files, and renames.
/// Automatic discovery skips `.git`, `target`, `node_modules`, `.venv`, and
/// `.dev` path components and the root's `.hya/tool-output` and `.hya/local`
/// directories. Files a tool observes in skipped trees are checked by metadata.
#[derive(Default, Clone)]
pub struct WorkspaceWatches {
    pub(super) git: Arc<file_snapshot::GitCache>,
    #[cfg(target_os = "linux")]
    git_roots: Arc<Mutex<VecDeque<Arc<Root>>>>,
    #[cfg(target_os = "linux")]
    roots: Arc<Mutex<VecDeque<Arc<Root>>>>,
}

#[cfg(target_os = "linux")]
struct Root {
    path: PathBuf,
    filter: Arc<Filter>,
    monitor: Mutex<WatchState>,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct WatchState {
    active: Option<Monitor>,
    retry_after: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Batch {
    pub files: Vec<FileStamp>,
    #[cfg(target_os = "linux")]
    cut: Option<Cut>,
}

/// One notification fence shared by the tool receipts in a completion batch.
pub struct ToolFileCheckpoint(Batch);

impl ToolFileCheckpoint {
    pub(super) fn observe(&self, files: &[FileStamp]) {
        self.0.tool_observed(files);
    }
}

impl Batch {
    /// Whether a native watch produced this batch.
    #[cfg(target_os = "linux")]
    fn native(&self) -> bool {
        self.cut.is_some()
    }
    #[cfg(not(target_os = "linux"))]
    fn native(&self) -> bool {
        false
    }
    pub fn committed(self) {
        #[cfg(target_os = "linux")]
        if let Some(cut) = self.cut {
            cut.acknowledge();
        }
    }
    pub fn tool_observed(&self, _files: &[FileStamp]) {
        #[cfg(target_os = "linux")]
        if let Some(cut) = &self.cut {
            cut.observe_tool(_files);
        }
    }
}

fn known(
    files: &BTreeMap<String, FileStamp>,
    pending: BTreeMap<String, FileStamp>,
) -> Cow<'_, BTreeMap<String, FileStamp>> {
    if pending.is_empty() {
        return Cow::Borrowed(files);
    }
    let mut known = files.clone();
    known.extend(pending);
    Cow::Owned(known)
}

impl WorkspaceWatches {
    /// Fence the native watch that covers this path's parent. A missing
    /// revision means a caller must resolve the path again on the next check.
    #[must_use]
    pub fn path_revision(&self, path: &Path) -> Option<(u64, u64)> {
        #[cfg(target_os = "linux")]
        {
            let root = lock(&self.roots)
                .iter()
                .filter(|root| root.filter.contains(path))
                .max_by_key(|root| root.path.components().count())?
                .clone();
            let mut state = lock(&root.monitor);
            let monitor = state.active.as_mut()?;
            match monitor.path_revision(&root.path, &root.filter, path) {
                Ok(revision) => revision,
                Err(_) => {
                    state.active = None;
                    None
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            None
        }
    }

    /// Reconcile `session`'s workspace record with its root's native watch
    /// outside a round, as a round does, appending any observation through
    /// `emit`. `pending` holds stamps the running tool call has observed but
    /// not yet appended, so they are not reported as external changes.
    ///
    /// Returns the session's file revision afterwards, or `None` when the root
    /// has no native watch: the record then cannot see new files.
    ///
    /// # Errors
    /// Store or emit failures.
    pub async fn reconcile(
        &self,
        store: &SessionStore,
        emit: &dyn Emit,
        session: SessionId,
        pending: BTreeMap<String, FileStamp>,
    ) -> Result<Option<u64>, CoreError> {
        let projection = store.read_projection_shared(session).await?;
        let mut batch = self
            .changes(store, session, projection, pending, true)
            .await;
        let native = batch.native();
        if let Some(event) =
            file_snapshot::observation(session, true, std::mem::take(&mut batch.files))
        {
            emit.emit(session, vec![event]).await?;
        }
        let revision = store
            .read_projection_shared(session)
            .await?
            .session
            .file_revision;
        batch.committed();
        Ok(native.then_some(revision))
    }

    /// `pending` stamps take precedence over the projection's known files.
    pub(super) async fn changes(
        &self,
        store: &SessionStore,
        session: SessionId,
        projection: Arc<Projection>,
        pending: BTreeMap<String, FileStamp>,
        inventory: bool,
    ) -> Batch {
        #[cfg(target_os = "linux")]
        if let Some(dir) = &projection.session.workdir {
            let path = PathBuf::from(dir);
            let watches = self.clone();
            let db = store.paths().cloned();
            let view = projection.clone();
            let overlay = pending.clone();
            let collect_initial = inventory && view.session.files.is_empty() && overlay.is_empty();
            let result = tokio::task::spawn_blocking(move || {
                let path = path.canonicalize()?;
                let root = watches.root(path, db.as_ref(), false);
                let Some(snapshot) = root.snapshot(session, collect_initial)? else {
                    return Ok(None);
                };
                if !inventory && snapshot.paths.is_none() {
                    // A standalone shell turn cannot attribute an entire cold baseline to its command.
                    return Ok::<_, io::Error>(None);
                }
                root.collect(snapshot, &known(&view.session.files, overlay))
                    .map(Some)
            })
            .await;
            match result {
                Ok(Ok(Some(batch))) => return batch,
                Ok(Ok(None)) => {}
                Ok(Err(error)) => {
                    tracing::warn!(workdir=%dir,%error,"workspace watch unavailable; checking known files")
                }
                Err(error) => tracing::warn!(%error,"workspace watch task failed"),
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (store, session, inventory);
        Batch {
            files: file_snapshot::external_changes(&known(&projection.session.files, pending))
                .await,
            #[cfg(target_os = "linux")]
            cut: None,
        }
    }

    /// Fence notifications before taking the tool's own metadata samples. A later
    /// write at the same size/mtime then has a strictly newer watch revision.
    pub(super) async fn tool_cut(&self, dir: &Path, session: SessionId) -> ToolFileCheckpoint {
        #[cfg(target_os = "linux")]
        {
            let watches = self.clone();
            let dir = dir.to_owned();
            let cut = tokio::task::spawn_blocking(move || {
                let path = dir.canonicalize().ok()?;
                let root = lock(&watches.roots)
                    .iter()
                    .find(|r| r.path == path)?
                    .clone();
                root.with_monitor(false, |monitor| {
                    monitor.tool_cut(&root.path, &root.filter, session)
                })
                .ok()
                .flatten()
            })
            .await
            .unwrap_or_default();
            ToolFileCheckpoint(Batch {
                cut,
                files: Vec::new(),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (dir, session);
            ToolFileCheckpoint(Batch::default())
        }
    }

    /// Release cursors when the owning sessions are deleted.
    pub fn remove_sessions(&self, sessions: &[SessionId]) {
        #[cfg(target_os = "linux")]
        {
            let roots = lock(&self.roots).clone();
            for root in roots {
                if let Some(monitor) = lock(&root.monitor).active.as_ref() {
                    monitor.remove_readers(sessions);
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = sessions;
    }

    /// A repo-wide revision for Git capture, independent of session readers.
    pub(super) async fn git_cut(&self, path: &Path) -> Option<(u64, u64)> {
        #[cfg(target_os = "linux")]
        {
            let watches = self.clone();
            let path = path.to_owned();
            tokio::task::spawn_blocking(move || {
                let root = watches.root(path, None, true);
                root.with_monitor(false, |monitor| monitor.revision(&root.path, &root.filter))
                    .ok()
                    .flatten()
            })
            .await
            .ok()
            .flatten()
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            None
        }
    }

    #[cfg(target_os = "linux")]
    fn root(&self, path: PathBuf, db: Option<&hya_store::DatabasePaths>, git: bool) -> Arc<Root> {
        // Bound inotify instances in a long-lived daemon. Evicted readers
        // reconcile with their durable W on their next visit.
        const MAX_ROOTS: usize = 16;
        let mut roots = lock(if git { &self.git_roots } else { &self.roots });
        let root = roots
            .iter()
            .position(|r| r.path == path)
            .and_then(|i| roots.remove(i))
            .unwrap_or_else(|| {
                Arc::new(Root {
                    filter: Arc::new(Filter::new(path.clone(), db, git)),
                    path,
                    monitor: Mutex::default(),
                })
            });
        roots.push_front(root.clone());
        // A concurrent reader holds its root through reconciliation. Retain
        // in-use roots so another session cannot start a second watcher there.
        while roots.len() > MAX_ROOTS {
            let Some(index) = roots.iter().rposition(|r| Arc::strong_count(r) == 1) else {
                break;
            };
            roots.remove(index);
        }
        root
    }
}

#[cfg(target_os = "linux")]
impl Root {
    fn snapshot(&self, session: SessionId, collect_initial: bool) -> io::Result<Option<Snapshot>> {
        self.with_monitor(collect_initial, |monitor| {
            monitor.snapshot(&self.path, &self.filter, session)
        })
    }

    fn with_monitor<T>(
        &self,
        collect_initial: bool,
        mut read: impl FnMut(&mut Monitor) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        let mut slot = lock(&self.monitor);
        if slot.retry_after.is_some_and(|t| t > Instant::now()) {
            return Ok(None);
        }
        if let Some(monitor) = slot.active.as_mut() {
            match read(monitor) {
                Ok(snapshot) => return Ok(Some(snapshot)),
                Err(error) => {
                    tracing::warn!(path=%self.path.display(),%error,"restarting workspace watch")
                }
            }
            slot.active = None;
        }
        slot.retry_after = Some(Instant::now() + Duration::from_secs(30));
        let mut monitor = Monitor::new(&self.path, self.filter.clone(), collect_initial)?;
        let result = read(&mut monitor)?;
        slot.active = Some(monitor);
        slot.retry_after = None;
        Ok(Some(result))
    }

    fn collect(
        &self,
        snapshot: Snapshot,
        known: &BTreeMap<String, FileStamp>,
    ) -> io::Result<Batch> {
        if let Some(files) = snapshot.initial_files {
            return Ok(Batch {
                files,
                cut: Some(snapshot.cut),
            });
        }
        let mut changes = BTreeMap::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        let full = snapshot.paths.is_none();
        let mut polled = snapshot.polled;
        // Only paths newly observed by a tool may have become polling
        // exceptions. An idle round performs no tree walk or per-file stat.
        let candidates: Box<dyn Iterator<Item = &String>> = if full {
            Box::new(known.keys())
        } else {
            Box::new(snapshot.own.keys())
        };
        let extra: std::collections::BTreeSet<_> = candidates
            .filter(|key| !polled.contains(*key) && self.filter.requires_stat(Path::new(key)))
            .cloned()
            .collect();
        polled.extend(extra);
        let paths = snapshot
            .paths
            .unwrap_or_else(|| BTreeMap::from([(self.path.clone(), 0)]));
        for (path, rev) in paths {
            // A former directory may have been renamed, removed or replaced.
            // Its descendants need tombstones even if only the directory was named.
            if let Some(name) = path.to_str() {
                let prefix = format!("{}/", name.trim_end_matches('/'));
                for (key, stamp) in known
                    .range(prefix.clone()..)
                    .take_while(|(k, _)| k.starts_with(&prefix))
                {
                    if stamp.size.is_some()
                        && !polled.contains(key)
                        && self.filter.contains(Path::new(key))
                    {
                        changes
                            .entry(key.clone())
                            .and_modify(|r: &mut u64| *r = (*r).max(rev))
                            .or_insert(rev);
                    }
                }
                if known.get(name).is_some_and(|s| s.size.is_some()) {
                    changes
                        .entry(name.to_owned())
                        .and_modify(|r| *r = (*r).max(rev))
                        .or_insert(rev);
                }
            }
            let mut todo = vec![path];
            while let Some(p) = todo.pop() {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "workspace inventory exceeded 30s",
                    ));
                }
                if !self.filter.contains(&p) {
                    continue;
                }
                // Do not traverse a symlink that replaced a notified ancestor.
                if p != self.path
                    && p.parent()
                        .and_then(|dir| dir.canonicalize().ok())
                        .as_deref()
                        != p.parent()
                {
                    continue;
                }
                let meta = match fs::symlink_metadata(&p) {
                    Ok(m) => m,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if meta.is_dir() {
                    let entries = match fs::read_dir(&p) {
                        Ok(entries) => entries,
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                            ) =>
                        {
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    for entry in entries {
                        todo.push(entry?.path());
                    }
                } else if meta.is_file()
                    && let Some(name) = p.to_str()
                {
                    changes
                        .entry(name.to_owned())
                        .and_modify(|r| *r = (*r).max(rev))
                        .or_insert(rev);
                }
            }
        }

        let mut files = Vec::new();
        for (name, rev) in changes {
            let path = Path::new(&name);
            let before = known.get(&name);
            if polled.contains(&name) {
                if !path.canonicalize().is_ok_and(|p| p == path) {
                    continue;
                }
                // An explicitly read symlink may now be a regular file.
                polled.remove(&name);
            }
            let meta = match path.parent().map(fs::canonicalize).transpose() {
                Ok(parent) if parent.as_deref() == path.parent() => fs::symlink_metadata(path),
                Ok(_) => Err(io::ErrorKind::NotFound.into()),
                Err(e) => Err(e),
            };
            if let Some(after) = file_snapshot::stamp_metadata(path, meta)
                && (after.size.is_some() || before.is_some_and(|s| s.size.is_some()))
                && (full
                    || !snapshot.own.get(&name).is_some_and(|(cut, own)| {
                        rev <= *cut && own == &after && before == Some(own)
                    }))
            {
                files.push(after);
            }
        }
        snapshot.cut.set_polled(&polled);
        for name in polled {
            if let Some(before) = known.get(&name)
                && let Some(after) = file_snapshot::stamp_sync(Path::new(&name))
                && after != *before
            {
                files.push(after);
            }
        }
        Ok(Batch {
            files,
            cut: Some(snapshot.cut),
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    #[ignore = "serial release baseline"]
    #[allow(clippy::expect_used)]
    fn read_in_code_watch_snapshots() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        for i in 0..16 {
            let branch = dir.join(format!("src{i}"));
            fs::create_dir(&branch)?;
            for j in 0..64 {
                fs::write(branch.join(format!("f{j}.rs")), "fn main() {}")?;
            }
        }
        for sample in 0..5 {
            let watch = WorkspaceWatches::default();
            let root = watch.root(dir.clone(), None, false);
            let session = SessionId::new();
            let t = Instant::now();
            let snapshot = root.snapshot(session, true)?.expect("watch is supported");
            let cold_us = t.elapsed().as_secs_f64() * 1e6;
            let batch = root.collect(snapshot, &BTreeMap::new())?;
            assert_eq!(batch.files.len(), 1024);
            batch.committed();
            let mut warm = 0.;
            let mut changed = 0.;
            for i in 0..100 {
                let t = Instant::now();
                let snapshot = root.snapshot(session, false)?.expect("watch is supported");
                warm += t.elapsed().as_secs_f64();
                root.collect(snapshot, &BTreeMap::new())?.committed();
                fs::write(dir.join("src0/f0.rs"), format!("fn edit{i}() {{}}"))?;
                let t = Instant::now();
                let snapshot = root.snapshot(session, false)?.expect("watch is supported");
                let batch = root.collect(snapshot, &BTreeMap::new())?;
                changed += t.elapsed().as_secs_f64();
                assert_eq!(batch.files.len(), 1);
                batch.committed();
            }
            println!(
                "watch sample={sample} files=1024 cold_us={cold_us:.3} warm_us={:.3} changed_us={:.3}",
                warm * 1e4,
                changed * 1e4
            );
        }
        Ok(())
    }

    #[test]
    fn collects_source_changes_and_polls_known_files_in_pruned_trees() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().canonicalize()?;
        let root = WorkspaceWatches::default().root(path.clone(), None, false);
        let session = SessionId::new();
        let source = path.join("src");
        let target = path.join("target/debug");
        fs::create_dir(&source)?;
        fs::create_dir_all(&target)?;
        let edited = source.join("edited.rs");
        let before = source.join("before.rs");
        let after = source.join("after.rs");
        let created = source.join("new/module.rs");
        let polled = target.join("observed");
        let hidden = target.join("generated");
        for file in [&edited, &before, &polled, &hidden] {
            fs::write(file, "old")?;
        }
        let Some(polled_stamp) = file_snapshot::stamp_sync(&polled) else {
            panic!("missing stamp for explicitly observed file");
        };
        let mut known = BTreeMap::from([(polled_stamp.path.clone(), polled_stamp)]);
        let Some(snapshot) = root.snapshot(session, false)? else {
            panic!("missing native checkpoint");
        };
        let batch = root.collect(snapshot, &known)?;
        assert_eq!(batch.files.len(), 2);
        for file in &batch.files {
            assert!(Path::new(&file.path) == before || Path::new(&file.path) == edited);
            assert_eq!(file.size, Some(3));
            known.insert(file.path.clone(), file.clone());
        }
        batch.committed();

        fs::write(&edited, "edited")?;
        fs::rename(&before, &after)?;
        fs::create_dir_all(source.join("new"))?;
        fs::write(&created, "new")?;
        fs::write(&polled, "explicitly observed")?;
        fs::write(&hidden, "generated content")?;
        let Some(snapshot) = root.snapshot(session, false)? else {
            panic!("missing native checkpoint");
        };
        let batch = root.collect(snapshot, &known)?;
        let actual: BTreeMap<_, _> = batch
            .files
            .iter()
            .map(|file| (Path::new(&file.path), file.size))
            .collect();
        assert_eq!(
            actual,
            BTreeMap::from([
                (edited.as_path(), Some(6)),
                (before.as_path(), None),
                (after.as_path(), Some(3)),
                (created.as_path(), Some(3)),
                (polled.as_path(), Some(19)),
            ])
        );
        Ok(())
    }
}
