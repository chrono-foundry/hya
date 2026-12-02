//! Linux orders a private marker on the same inotify instance as the root.
//! The runtime drains the native queue at checkpoints and bounds the journal by dirty names.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use hashlink::LinkedHashMap;
use hya_proto::SessionId;
use hya_proto::event::FileStamp;
use hya_store::DatabasePaths;

const MAX_DIRTY: usize = 8192;
const MAX_READERS: usize = 4096;
const SELF_EVENTS: u32 = libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;
const TOPOLOGY_EVENTS: u32 =
    libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO;
const DIRECTORY_EVENTS: u32 =
    TOPOLOGY_EVENTS | SELF_EVENTS | libc::IN_ATTRIB | libc::IN_MODIFY | libc::IN_ONLYDIR;

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Default)]
struct Journal {
    rev: u64,
    floor: u64,
    paths: LinkedHashMap<PathBuf, u64>,
    readers: LinkedHashMap<SessionId, Reader>,
    next_reader: u64,
}

#[derive(Default)]
struct Reader {
    generation: u64,
    polled: BTreeSet<String>,
    cut: Option<u64>,
    own: HashMap<String, (u64, FileStamp)>,
}

impl Journal {
    fn reader(&mut self, session: SessionId) -> &Reader {
        if !self.readers.contains_key(&session) {
            if self.readers.len() == MAX_READERS {
                self.readers.pop_front();
            }
            self.next_reader += 1;
            self.readers.insert(
                session,
                Reader {
                    generation: self.next_reader,
                    ..Reader::default()
                },
            );
        }
        &*self
            .readers
            .to_back(&session)
            .unwrap_or_else(|| unreachable!("reader registered"))
    }
}

pub(super) struct Monitor {
    inotify: fs::File,
    root: fs::File,
    directories: BTreeMap<PathBuf, i32>,
    names: HashMap<i32, PathBuf>,
    marker: fs::File,
    marker_watch: i32,
    root_id: (u64, u64),
    watch_id: u64,
    initial_files: Option<Vec<FileStamp>>,
    journal: Arc<Mutex<Journal>>,
    #[cfg(test)]
    measurement: CheckpointMeasurement,
}

#[cfg(test)]
#[derive(Default)]
struct CheckpointMeasurement {
    fences: usize,
    journal_entries_scanned: usize,
    lock_held: Duration,
}

#[derive(Clone)]
pub(super) struct Cut {
    journal: Arc<Mutex<Journal>>,
    session: SessionId,
    generation: u64,
    rev: u64,
}

impl Cut {
    fn reader<'a>(&self, journal: &'a mut Journal) -> Option<&'a mut Reader> {
        journal
            .readers
            .get_mut(&self.session)
            .filter(|reader| reader.generation == self.generation)
    }

    pub(super) fn acknowledge(self) {
        if let Some(reader) = self.reader(&mut lock(&self.journal)) {
            reader.cut = Some(reader.cut.unwrap_or_default().max(self.rev));
            reader.own.retain(|_, (rev, _)| *rev > self.rev);
        }
    }

    pub(super) fn set_polled(&self, paths: &BTreeSet<String>) {
        if let Some(reader) = self.reader(&mut lock(&self.journal)) {
            reader.polled.clone_from(paths);
        }
    }

    pub(super) fn observe_tool(&self, files: &[FileStamp]) {
        if files.is_empty() {
            return;
        }
        if let Some(reader) = self.reader(&mut lock(&self.journal)) {
            for file in files {
                let entry = reader
                    .own
                    .entry(file.path.clone())
                    .or_insert_with(|| (self.rev, file.clone()));
                if entry.0 <= self.rev {
                    entry.0 = self.rev;
                    entry.1.clone_from(file);
                }
            }
        }
    }
}

pub(super) struct Snapshot {
    pub polled: BTreeSet<String>,
    pub cut: Cut,
    // None requires re-enumerating the scope, including surviving equal-stamp files.
    pub paths: Option<BTreeMap<PathBuf, u64>>,
    pub own: HashMap<String, (u64, FileStamp)>,
    pub initial_files: Option<Vec<FileStamp>>,
}

pub(super) struct Filter {
    root: PathBuf,
    excluded: Vec<PathBuf>,
    git: bool,
}

impl Filter {
    pub fn new(root: PathBuf, db: Option<&DatabasePaths>, git: bool) -> Self {
        let mut excluded = Vec::new();
        if let Some(db) = db {
            excluded.extend(
                [
                    &db.database,
                    &db.lock,
                    &db.discovery,
                    &db.log,
                    &db.stop,
                    &db.relay_identity,
                ]
                .map(Clone::clone),
            );
            for suffix in ["-wal", "-shm", "-journal"] {
                let mut name = db.database.as_os_str().to_owned();
                name.push(suffix);
                excluded.push(PathBuf::from(name));
            }
        }
        Self {
            root,
            excluded,
            git,
        }
    }

    // Tool calls may explicitly observe files through symlinks or outside the
    // watched tree. Poll only these exceptions between native checkpoints.
    pub fn requires_stat(&self, path: &Path) -> bool {
        !self.contains(path) || path.canonicalize().is_ok_and(|p| p != path)
    }

    pub fn contains(&self, path: &Path) -> bool {
        path.strip_prefix(&self.root).is_ok_and(|rel| {
            if self.git {
                // Git still reports tracked or unignored changes in directories
                // omitted by workspace observations.
                return !rel.components().any(|c| c.as_os_str() == ".git");
            }
            !rel.components().any(|c| {
                [".git", "target", "node_modules", ".venv", ".dev"]
                    .iter()
                    .any(|name| c.as_os_str() == *name)
            }) && !rel.starts_with(".hya/tool-output")
                && !rel.starts_with(".hya/local")
        }) && !self.excluded.iter().any(|p| p == path)
    }
}

fn fd_path(file: &fs::File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn open_directory(parent: Option<&fs::File>, name: &OsStr) -> io::Result<Option<fs::File>> {
    let parent = parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
    let name = CString::new(name.as_bytes())?;
    // SAFETY: name is NUL-terminated and any non-AT_FDCWD descriptor is borrowed.
    let fd = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd >= 0 {
        // SAFETY: fd is uniquely owned following a successful open.
        return Ok(Some(unsafe { fs::File::from_raw_fd(fd) }));
    }
    let error = io::Error::last_os_error();
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Ok(None),
        _ => Err(error),
    }
}

fn watch(inotify: &fs::File, path: &Path, mask: u32) -> io::Result<i32> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: the descriptor and NUL-terminated path live through the call.
    let id = unsafe { libc::inotify_add_watch(inotify.as_raw_fd(), path.as_ptr(), mask) };
    if id < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(id)
}

impl Monitor {
    pub fn new(path: &Path, filter: Arc<Filter>, collect_initial: bool) -> io::Result<Self> {
        let root = open_directory(None, path.as_os_str())?.ok_or(io::ErrorKind::NotADirectory)?;
        let meta = root.metadata()?;
        // SAFETY: inotify_init1 takes only flags and returns a new owned fd.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is valid and uniquely owned following a successful init.
        let inotify = unsafe { fs::File::from_raw_fd(fd) };
        // A private inode provides a checkpoint in the same event queue.
        let marker = tempfile::tempfile()?;
        let marker_watch = watch(&inotify, &fd_path(&marker), libc::IN_MODIFY)?;
        static NEXT_WATCH: AtomicU64 = AtomicU64::new(1);
        let mut monitor = Self {
            inotify,
            root,
            directories: BTreeMap::new(),
            names: HashMap::new(),
            marker,
            marker_watch,
            root_id: (meta.dev(), meta.ino()),
            watch_id: NEXT_WATCH.fetch_add(1, Ordering::Relaxed),
            initial_files: None,
            journal: Arc::new(Mutex::new(Journal::default())),
            #[cfg(test)]
            measurement: CheckpointMeasurement::default(),
        };
        let mut initial = collect_initial.then(Vec::new);
        monitor.attach(path, &filter, initial.as_mut())?;
        if let Some(files) = &mut initial {
            files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        }
        monitor.initial_files = initial;
        Ok(monitor)
    }

    fn attach(
        &mut self,
        path: &Path,
        filter: &Filter,
        mut initial: Option<&mut Vec<FileStamp>>,
    ) -> io::Result<()> {
        if !filter.contains(path) || self.directories.contains_key(path) {
            return Ok(());
        }
        let relative = path.strip_prefix(&filter.root).map_err(io::Error::other)?;
        let mut dir = self.root.try_clone()?;
        // Open each component relative to its parent fd. Even a concurrent
        // symlink replacement cannot redirect the walk or the watch.
        for component in relative.components() {
            let Some(child) = open_directory(Some(&dir), component.as_os_str())? else {
                return Ok(());
            };
            dir = child;
        }
        let mut todo = vec![(path.to_owned(), Arc::new(dir), None::<OsString>)];
        let deadline = Instant::now() + Duration::from_secs(30);
        while let Some((dir, parent, name)) = todo.pop() {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "workspace watch setup exceeded 30s",
                ));
            }
            let file = if let Some(name) = name {
                let Some(child) = open_directory(Some(&parent), &name)? else {
                    continue;
                };
                Arc::new(child)
            } else {
                parent
            };
            let file_path = fd_path(&file);
            let id = watch(&self.inotify, &file_path, DIRECTORY_EVENTS)?;
            self.names.insert(id, dir.clone());
            self.directories.insert(dir.clone(), id);
            for entry in fs::read_dir(file_path)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    let name = entry.file_name();
                    let path = dir.join(&name);
                    if filter.contains(&path) && !self.directories.contains_key(&path) {
                        todo.push((path, file.clone(), Some(name)));
                    }
                } else if kind.is_file()
                    && let Some(files) = initial.as_deref_mut()
                {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "workspace watch setup exceeded 30s",
                        ));
                    }
                    let path = dir.join(entry.file_name());
                    if path.to_str().is_some()
                        && filter.contains(&path)
                        && let Some(stamp) =
                            super::file_snapshot::stamp_metadata(&path, entry.metadata())
                        && stamp.size.is_some()
                    {
                        files.push(stamp);
                    }
                }
            }
        }
        Ok(())
    }

    fn update_directories(&mut self, paths: BTreeSet<PathBuf>, filter: &Filter) -> io::Result<()> {
        // Remove old names before registering renamed directories. The kernel
        // may already have removed a descriptor on delete.
        for path in &paths {
            let stale: Vec<_> = self
                .directories
                .range(path.clone()..)
                .take_while(|(p, _)| p.starts_with(path))
                .map(|(path, id)| (path.clone(), *id))
                .collect();
            for (old, id) in stale {
                // SAFETY: the monitor owns the inotify instance.
                if unsafe { libc::inotify_rm_watch(self.inotify.as_raw_fd(), id) } < 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::EINVAL) {
                        return Err(error);
                    }
                }
                self.names.remove(&id);
                self.directories.remove(&old);
            }
        }
        for path in paths {
            self.attach(&path, filter, None)?;
        }
        Ok(())
    }

    fn read_changes(
        &self,
        filter: &Filter,
        journal: &mut Journal,
    ) -> io::Result<BTreeSet<PathBuf>> {
        self.marker.write_all_at(&[1], 0)?;
        let mut topology = BTreeSet::new();
        let mut inotify = &self.inotify;
        let mut buffer = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut marker_seen = false;
        while !marker_seen {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "workspace event checkpoint timed out",
                ));
            }
            let count = match inotify.read(&mut buffer) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                other => other?,
            };
            let mut events = &buffer[..count];
            while !events.is_empty() {
                // Linux read(2) returns only complete inotify events. The
                // buffer can have any alignment.
                // SAFETY: events contains a complete initialized header.
                let event = unsafe {
                    events
                        .as_ptr()
                        .cast::<libc::inotify_event>()
                        .read_unaligned()
                };
                let header = std::mem::size_of::<libc::inotify_event>();
                let (name, rest) = events[header..].split_at(event.len as usize);
                events = rest;

                if event.mask & (libc::IN_Q_OVERFLOW | libc::IN_UNMOUNT) != 0 {
                    return Err(io::Error::other(
                        "workspace notification stream interrupted",
                    ));
                }
                if event.wd == self.marker_watch {
                    marker_seen = true;
                    continue;
                }
                if event.mask & libc::IN_IGNORED != 0 {
                    continue;
                }
                let Some(dir) = self.names.get(&event.wd) else {
                    continue;
                };
                if dir == &filter.root && event.mask & SELF_EVENTS != 0 {
                    return Err(io::Error::other("workspace root replaced"));
                }
                let path = if let Some(end) = name.iter().position(|&byte| byte == 0) {
                    dir.join(OsStr::from_bytes(&name[..end]))
                } else {
                    dir.clone()
                };
                if path == filter.root || !filter.contains(&path) {
                    continue;
                }
                if event.mask & SELF_EVENTS != 0
                    || (event.mask & libc::IN_ISDIR != 0 && event.mask & TOPOLOGY_EVENTS != 0)
                {
                    if topology.len() >= MAX_DIRTY {
                        return Err(io::Error::other("workspace directory events overflowed"));
                    }
                    topology.insert(path.clone());
                }
                journal.rev += 1;
                let rev = journal.rev;
                if journal.paths.len() >= MAX_DIRTY && !journal.paths.contains_key(&path) {
                    journal.paths.clear();
                    journal.floor = rev;
                }
                journal.paths.insert(path, rev);
            }
        }
        Ok(topology)
    }

    pub(super) fn path_revision(
        &mut self,
        root: &Path,
        filter: &Arc<Filter>,
        path: &Path,
    ) -> io::Result<Option<(u64, u64)>> {
        let revision = self.revision(root, filter)?;
        let watched = path
            .parent()
            .is_some_and(|parent| self.directories.contains_key(parent));
        Ok(watched.then_some(revision))
    }

    pub(super) fn revision(&mut self, root: &Path, filter: &Arc<Filter>) -> io::Result<(u64, u64)> {
        let meta = fs::symlink_metadata(root)?;
        if self.root_id != (meta.dev(), meta.ino()) {
            return Err(io::Error::other("workspace root replaced"));
        }
        let mut journal = lock(&self.journal);
        #[cfg(test)]
        let acquired = Instant::now();
        let topology = self.read_changes(filter, &mut journal)?;
        let revision = journal.rev;
        #[cfg(test)]
        {
            self.measurement.fences += 1;
            self.measurement.lock_held += acquired.elapsed();
        }
        drop(journal);
        self.update_directories(topology, filter)?;
        Ok((self.watch_id, revision))
    }

    /// Tool observations only need a revision fence, not a reconciliation delta.
    pub(super) fn tool_cut(
        &mut self,
        root: &Path,
        filter: &Arc<Filter>,
        session: SessionId,
    ) -> io::Result<Cut> {
        let (_, rev) = self.revision(root, filter)?;
        let mut journal = lock(&self.journal);
        #[cfg(test)]
        let acquired = Instant::now();
        let generation = journal.reader(session).generation;
        #[cfg(test)]
        {
            self.measurement.lock_held += acquired.elapsed();
        }
        drop(journal);
        Ok(Cut {
            journal: self.journal.clone(),
            session,
            generation,
            rev,
        })
    }

    pub(super) fn remove_readers(&self, sessions: &[SessionId]) {
        let mut journal = lock(&self.journal);
        for session in sessions {
            journal.readers.remove(session);
        }
    }

    pub fn snapshot(
        &mut self,
        root: &Path,
        filter: &Arc<Filter>,
        session: SessionId,
    ) -> io::Result<Snapshot> {
        self.revision(root, filter)?;
        let mut j = lock(&self.journal);
        #[cfg(test)]
        let acquired = Instant::now();
        let reader = j.reader(session);
        let polled = reader.polled.clone();
        let since = reader.cut;
        let own = reader.own.clone();
        let generation = reader.generation;
        let paths = since.filter(|v| *v >= j.floor).map(|v| {
            j.paths
                .iter()
                .rev()
                .take_while(|(_, rev)| {
                    #[cfg(test)]
                    {
                        self.measurement.journal_entries_scanned += 1;
                    }
                    **rev > v
                })
                .map(|(p, r)| (p.clone(), *r))
                .collect()
        });
        let snapshot = Snapshot {
            polled,
            cut: Cut {
                journal: self.journal.clone(),
                session,
                generation,
                rev: j.rev,
            },
            paths,
            own,
            // Each directory was watched before listing it. A concurrent
            // change invalidates the initial samples and triggers inventory.
            initial_files: self.initial_files.take().filter(|_| j.rev == 0),
        };
        #[cfg(test)]
        {
            self.measurement.lock_held += acquired.elapsed();
        }
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn read_waves_scan_journal_once_at_reconciliation() -> io::Result<()> {
        const WAVE: usize = 8;
        for reads in [16, 2_560] {
            for sample in 0..5 {
                let temp = tempfile::tempdir()?;
                let root = temp.path().canonicalize()?;
                let files: Vec<_> = (0..reads)
                    .map(|index| root.join(index.to_string()))
                    .collect();
                for path in &files {
                    fs::write(path, b"before")?;
                }
                let filter = Arc::new(Filter::new(root.clone(), None, false));
                let mut monitor = Monitor::new(&root, filter.clone(), false)?;
                let session = SessionId::new();
                monitor.snapshot(&root, &filter, session)?.cut.acknowledge();
                monitor.measurement = CheckpointMeasurement::default();

                for wave in files.chunks(WAVE) {
                    for path in wave {
                        fs::write(path, b"changed")?;
                        assert_eq!(fs::read(path)?, b"changed");
                    }
                    let cut = monitor.tool_cut(&root, &filter, session)?;
                    let stamps: Vec<_> = wave
                        .iter()
                        .filter_map(|path| super::super::file_snapshot::stamp_sync(path))
                        .collect();
                    assert_eq!(stamps.len(), wave.len());
                    cut.observe_tool(&stamps);
                }
                assert_eq!(monitor.measurement.fences, reads / WAVE);
                assert_eq!(monitor.measurement.journal_entries_scanned, 0);
                let receipt_lock_ns =
                    monitor.measurement.lock_held.as_nanos() as f64 / reads as f64;
                let snapshot = monitor.snapshot(&root, &filter, session)?;
                assert_eq!(snapshot.paths.as_ref().map(BTreeMap::len), Some(reads));
                assert_eq!(snapshot.own.len(), reads);
                let measurement = &monitor.measurement;
                assert_eq!(measurement.journal_entries_scanned, reads);
                let total_lock_ns = measurement.lock_held.as_nanos() as f64 / reads as f64;
                eprintln!(
                    "reads={reads} sample={sample} fences={} scanned={} receipt_lock_ns/read={receipt_lock_ns:.1} total_lock_ns/read={total_lock_ns:.1}",
                    measurement.fences, measurement.journal_entries_scanned,
                );
            }
        }
        Ok(())
    }

    #[test]
    fn thousand_live_sessions_keep_their_workspace_cursors() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let filter = Arc::new(Filter::new(root.clone(), None, false));
        let monitor = Mutex::new(Monitor::new(&root, filter.clone(), false)?);
        let sessions: Vec<_> = (0..1_000).map(|_| SessionId::new()).collect();
        let ready = std::sync::Barrier::new(8);
        let resets = AtomicU64::new(0);
        std::thread::scope(|scope| {
            for chunk in sessions.chunks(125) {
                let (monitor, root, filter, ready, resets) =
                    (&monitor, &root, &filter, &ready, &resets);
                scope.spawn(move || {
                    for &session in chunk {
                        lock(monitor)
                            .snapshot(root, filter, session)
                            .unwrap()
                            .cut
                            .acknowledge();
                    }
                    ready.wait();
                    for &session in chunk {
                        let snapshot = lock(monitor).snapshot(root, filter, session).unwrap();
                        if snapshot.paths.is_none() {
                            resets.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        assert_eq!(lock(&lock(&monitor).journal).readers.len(), 1_000);
        let resets = resets.load(Ordering::Relaxed);
        eprintln!("sessions=1000 concurrent_workers=8 cursor_resets={resets}");
        assert_eq!(resets, 0);
        Ok(())
    }

    #[test]
    fn reader_lru_and_removal_fence_old_cuts() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let filter = Arc::new(Filter::new(root.clone(), None, false));
        let mut monitor = Monitor::new(&root, filter.clone(), false)?;
        let oldest = SessionId::new();
        let evicted = SessionId::new();
        let oldest_cut = monitor.tool_cut(&root, &filter, oldest)?;
        let evicted_cut = monitor.tool_cut(&root, &filter, evicted)?;
        for _ in 2..MAX_READERS {
            monitor.tool_cut(&root, &filter, SessionId::new())?;
        }
        monitor.tool_cut(&root, &filter, oldest)?;
        monitor.tool_cut(&root, &filter, SessionId::new())?;
        assert_eq!(lock(&monitor.journal).readers.len(), MAX_READERS);
        assert!(lock(&monitor.journal).readers.contains_key(&oldest));
        assert!(!lock(&monitor.journal).readers.contains_key(&evicted));
        monitor.remove_readers(&[oldest]);
        oldest_cut.acknowledge();
        assert!(!lock(&monitor.journal).readers.contains_key(&oldest));

        // A late acknowledgment also cannot advance a replacement cursor.
        monitor.tool_cut(&root, &filter, evicted)?;
        evicted_cut.acknowledge();
        assert!(monitor.snapshot(&root, &filter, evicted)?.paths.is_none());
        Ok(())
    }

    #[test]
    fn path_revision_changes_when_a_file_becomes_a_symlink() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let source = root.join("source");
        fs::write(&source, "old")?;
        let filter = Arc::new(Filter::new(root.clone(), None, false));
        let mut monitor = Monitor::new(&root, filter.clone(), false)?;
        let first = monitor.path_revision(&root, &filter, &source)?;
        assert!(first.is_some());
        assert_eq!(monitor.path_revision(&root, &filter, &source)?, first);
        fs::remove_file(&source)?;
        symlink("../outside", &source)?;
        let changed = monitor.path_revision(&root, &filter, &source)?;
        assert!(changed.is_some());
        assert_ne!(changed, first);
        Ok(())
    }

    #[test]
    fn initial_inventory_is_valid_only_at_an_unchanged_checkpoint() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let source = root.join("source");
        fs::write(&source, "old")?;
        let filter = Arc::new(Filter::new(root.clone(), None, false));
        let session = SessionId::new();
        let mut monitor = Monitor::new(&root, filter.clone(), true)?;
        let snapshot = monitor.snapshot(&root, &filter, session)?;
        let Some([stamp]) = snapshot.initial_files.as_deref() else {
            panic!("expected the initial source file at the first checkpoint");
        };
        assert_eq!(Path::new(&stamp.path), source);
        assert_eq!(stamp.size, Some(3));

        let mut monitor = Monitor::new(&root, filter.clone(), true)?;
        fs::write(source, "new content")?;
        let snapshot = monitor.snapshot(&root, &filter, session)?;
        assert!(snapshot.initial_files.is_none());
        assert!(
            snapshot.paths.is_none(),
            "checkpoint needs a full inventory"
        );
        Ok(())
    }

    #[test]
    fn attach_prunes_build_trees_and_symlinks() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?.join("workspace");
        let outside = root.with_file_name("outside");
        fs::create_dir_all(outside.join("nested"))?;
        let source = root.join("src");
        fs::create_dir_all(&source)?;
        for i in 0..512 {
            fs::create_dir_all(root.join(format!("target/debug/build/{i}/out")))?;
        }
        fs::create_dir_all(source.join("node_modules/package"))?;
        fs::create_dir_all(root.join(".venv/lib"))?;
        fs::create_dir_all(root.join(".dev/results"))?;
        let link = root.join("link");
        symlink(&outside, &link)?;

        let filter = Arc::new(Filter::new(root.clone(), None, false));
        let mut monitor = Monitor::new(&root, filter.clone(), false)?;
        // A stale topology event can name a real directory below a symlink.
        monitor.update_directories(BTreeSet::from([link.join("nested")]), &filter)?;
        assert_eq!(
            monitor.directories.into_keys().collect::<BTreeSet<_>>(),
            BTreeSet::from([root, source])
        );
        Ok(())
    }

    #[test]
    fn snapshot_rejects_root_replaced_with_symlink_to_same_inode() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?.join("workspace");
        fs::create_dir(&root)?;
        let filter = Arc::new(Filter::new(root.clone(), None, false));
        let mut monitor = Monitor::new(&root, filter.clone(), false)?;

        let moved = root.with_file_name("moved");
        fs::rename(&root, &moved)?;
        symlink(&moved, &root)?;
        assert!(monitor.snapshot(&root, &filter, SessionId::new()).is_err());
        assert!(Monitor::new(&root, filter, false).is_err());
        Ok(())
    }
}
