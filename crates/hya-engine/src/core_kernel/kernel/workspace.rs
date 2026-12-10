use super::{Emit, file_snapshot};
use crate::{core_kernel::error::CoreError, store::SessionStore};
use hya_native_v3_wire::domain::{Projection, SessionId, event::FileStamp};
use std::{borrow::Cow, collections::BTreeMap, path::Path, sync::Arc};
#[cfg(target_os = "linux")]
use {
    hashlink::LinkedHashMap,
    std::collections::{BTreeSet, HashMap},
    std::ffi::{CString, OsStr},
    std::fs,
    std::io::{self, Read as _},
    std::os::fd::{AsRawFd as _, FromRawFd as _},
    std::os::unix::{ffi::OsStrExt as _, fs::FileExt as _},
    std::path::PathBuf,
    std::sync::{LazyLock, Mutex, MutexGuard},
    std::time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
type Readers = Arc<Mutex<HashMap<(PathBuf, SessionId), Reader>>>;
#[derive(Default, Clone)]
pub struct WorkspaceWatches {
    #[cfg(target_os = "linux")]
    readers: Readers,
}
#[derive(Default)]
pub(super) struct Batch {
    pub files: Vec<FileStamp>,
    #[cfg(target_os = "linux")]
    cut: Option<(Readers, PathBuf, SessionId, u64)>,
}
pub struct ToolFileCheckpoint(Batch);
impl ToolFileCheckpoint {
    pub(super) fn observe(&self, files: &[FileStamp]) {
        self.0.tool_observed(files);
    }
}
impl Batch {
    pub(super) fn tool_observed(&self, _files: &[FileStamp]) {
        #[cfg(target_os = "linux")]
        if let Some((rs, root, sid, rev)) = &self.cut
            && !_files.is_empty()
        {
            let mut m = lock(rs);
            let r = m.entry((root.clone(), *sid)).or_default();
            for f in _files {
                let e = r
                    .own
                    .entry(f.path.clone())
                    .or_insert_with(|| (*rev, f.clone()));
                if e.0 <= *rev {
                    *e = (*rev, f.clone());
                }
            }
        }
    }
    pub(super) fn committed(self) {
        #[cfg(target_os = "linux")]
        if let Some((rs, root, sid, rev)) = self.cut
            && let Some(r) = lock(&rs).get_mut(&(root, sid))
        {
            r.cut = Some(r.cut.unwrap_or(0).max(rev));
            r.own.retain(|_, (v, _)| *v > rev);
        }
    }
}
fn overlay<'a>(
    f: &'a BTreeMap<String, FileStamp>,
    p: BTreeMap<String, FileStamp>,
) -> Cow<'a, BTreeMap<String, FileStamp>> {
    if p.is_empty() {
        Cow::Borrowed(f)
    } else {
        let mut m = f.clone();
        m.extend(p);
        Cow::Owned(m)
    }
}
impl WorkspaceWatches {
    #[must_use]
    pub fn path_revision(&self, _path: &Path) -> Option<(u64, u64)> {
        #[cfg(target_os = "linux")]
        {
            let mut h = lock(HUB.as_ref().ok()?);
            let rev = h.fence().ok()?;
            _path
                .parent()
                .is_some_and(|p| h.dirs.contains_key(p))
                .then_some((1, rev))
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
    pub async fn reconcile(
        &self,
        store: &SessionStore,
        emit: &dyn Emit,
        session: SessionId,
        pending: BTreeMap<String, FileStamp>,
    ) -> Result<Option<u64>, CoreError> {
        let proj = store.read_projection_shared(session).await?;
        let mut batch = self.changes(store, session, proj, pending, true).await;
        #[cfg(target_os = "linux")]
        let native = batch.cut.is_some();
        #[cfg(not(target_os = "linux"))]
        let native = false;
        let files = std::mem::take(&mut batch.files);
        if let Some(ev) = file_snapshot::observation(session, true, files) {
            emit.emit(session, vec![ev]).await?;
        }
        let proj = store.read_projection_shared(session).await?;
        batch.committed();
        Ok(native.then_some(proj.session.file_revision))
    }
    pub(super) async fn changes(
        &self,
        store: &SessionStore,
        session: SessionId,
        proj: Arc<Projection>,
        pending: BTreeMap<String, FileStamp>,
        inventory: bool,
    ) -> Batch {
        #[cfg(target_os = "linux")]
        if let Some(dir) = &proj.session.workdir {
            let (rs, p, db) = (
                self.readers.clone(),
                PathBuf::from(dir),
                store.paths().cloned(),
            );
            let (v, pend) = (proj.clone(), pending.clone());
            let task = tokio::task::spawn_blocking(move || {
                let (root, known) = (p.canonicalize()?, overlay(&v.session.files, pend));
                linux::changes(&rs, &root, db.as_ref(), session, &known, inventory)
            });
            if let Ok(Ok(Some(b))) = task.await {
                return b;
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (store, session, inventory);
        let known = overlay(&proj.session.files, pending);
        Batch {
            files: file_snapshot::external_changes(&known).await,
            #[cfg(target_os = "linux")]
            cut: None,
        }
    }
    pub(super) async fn tool_cut(&self, _dir: &Path, _session: SessionId) -> ToolFileCheckpoint {
        #[cfg(target_os = "linux")]
        {
            let (rs, dir) = (self.readers.clone(), _dir.to_owned());
            let task = tokio::task::spawn_blocking(move || {
                let root = dir.canonicalize().ok()?;
                let rev = lock(HUB.as_ref().ok()?).fence().ok()?;
                Some((rs, root, _session, rev))
            });
            let cut = task.await.ok().flatten();
            ToolFileCheckpoint(Batch { cut, files: vec![] })
        }
        #[cfg(not(target_os = "linux"))]
        {
            ToolFileCheckpoint(Batch::default())
        }
    }
    pub async fn remove_sessions(&self, _sessions: &[SessionId]) {
        #[cfg(target_os = "linux")]
        if !_sessions.is_empty() {
            lock(&self.readers).retain(|(_, s), _| !_sessions.contains(s));
        }
    }
    pub async fn sweep_idle_readers(&self) {
        #[cfg(target_os = "linux")]
        {
            let (now, keep) = (Instant::now(), Duration::from_secs(1800));
            lock(&self.readers).retain(|_, r| now.saturating_duration_since(r.last) < keep);
        }
    }
}
#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    const SELF_EV: u32 = libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;
    const TOPO_EV: u32 =
        libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO;
    const DIR_EV: u32 = TOPO_EV | SELF_EV | libc::IN_ATTRIB | libc::IN_MODIFY | libc::IN_ONLYDIR;
    const MAX_WATCHES: usize = 8_192;
    const MAX_ENTRIES: usize = 65_536;
    pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn opt<T>(r: io::Result<T>) -> io::Result<Option<T>> {
        match r {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            r => r.map(Some),
        }
    }
    pub(super) struct Reader {
        pub last: Instant,
        pub cut: Option<u64>,
        pub own: HashMap<String, (u64, FileStamp)>,
    }
    impl Default for Reader {
        fn default() -> Self {
            Self {
                last: Instant::now(),
                cut: None,
                own: HashMap::new(),
            }
        }
    }
    pub(super) struct Hub {
        ino: fs::File,
        marker: fs::File,
        mwd: i32,
        wds: HashMap<i32, PathBuf>,
        pub dirs: BTreeMap<PathBuf, i32>,
        /// Watched roots and their exclusions, so re-watched subtrees keep the
        /// root's skip list.
        roots: BTreeMap<PathBuf, Vec<PathBuf>>,
        failed: HashMap<PathBuf, Instant>,
        rev: u64,
        floor: u64,
        log: LinkedHashMap<PathBuf, u64>,
    }
    pub(super) static HUB: LazyLock<io::Result<Mutex<Hub>>> =
        LazyLock::new(|| Hub::new().map(Mutex::new));
    fn add_watch(ino: &fs::File, path: &Path, mask: u32) -> io::Result<i32> {
        let c = CString::new(path.as_os_str().as_bytes())?;
        let wd = unsafe { libc::inotify_add_watch(ino.as_raw_fd(), c.as_ptr(), mask) };
        if wd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(wd)
        }
    }
    fn allowed(root: &Path, path: &Path, ex: &[PathBuf]) -> bool {
        let ok = path.strip_prefix(root).is_ok_and(|rel| {
            let skip = |c: std::path::Component<'_>| {
                matches!(
                    c.as_os_str().to_str(),
                    Some(".git" | "target" | "node_modules" | ".venv" | ".dev")
                )
            };
            !rel.components().any(skip)
                && !rel.starts_with(".hya/tool-output")
                && !rel.starts_with(".hya/local")
                && !rel.starts_with(".hya/jobs")
        });
        ok && !ex.iter().any(|e| e == path)
    }
    impl Hub {
        fn new() -> io::Result<Self> {
            let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let (ino, marker) = (unsafe { fs::File::from_raw_fd(fd) }, tempfile::tempfile()?);
            let p = format!("/proc/self/fd/{}", marker.as_raw_fd());
            let mwd = add_watch(&ino, Path::new(&p), libc::IN_MODIFY)?;
            Ok(Self {
                ino,
                marker,
                mwd,
                wds: HashMap::new(),
                dirs: BTreeMap::new(),
                roots: BTreeMap::new(),
                failed: HashMap::new(),
                rev: 0,
                floor: 0,
                log: LinkedHashMap::new(),
            })
        }
        fn reset_log(&mut self) {
            self.log.clear();
            self.floor = self.rev;
        }
        fn rm(&mut self, list: Vec<(PathBuf, i32)>) {
            for (old, wd) in list {
                self.dirs.remove(&old);
                self.wds.remove(&wd);
                unsafe { libc::inotify_rm_watch(self.ino.as_raw_fd(), wd) };
            }
        }
        fn drop_prefix(&mut self, p: &Path) {
            let it = self
                .dirs
                .range(p.to_path_buf()..)
                .take_while(|(k, _)| k.starts_with(p));
            let s = it.map(|(k, &v)| (k.clone(), v)).collect();
            self.rm(s);
        }
        fn watch_tree(&mut self, root: &Path, start: &Path, ex: &[PathBuf]) -> io::Result<()> {
            let (mut todo, mut seen, mut added) = (vec![start.to_owned()], 0usize, Vec::new());
            let res: io::Result<()> = (|| {
                while let Some(d) = todo.pop() {
                    if !allowed(root, &d, ex) || self.dirs.contains_key(&d) {
                        continue;
                    }
                    let Some(m) = opt(fs::symlink_metadata(&d))? else {
                        continue;
                    };
                    if !m.is_dir() || d.canonicalize().ok().as_deref() != Some(d.as_path()) {
                        continue;
                    }
                    if self.dirs.len() >= MAX_WATCHES {
                        return Err(io::Error::other("watch budget exceeded"));
                    }
                    let Some(wd) = opt(add_watch(&self.ino, &d, DIR_EV))? else {
                        continue;
                    };
                    self.wds.insert(wd, d.clone());
                    self.dirs.insert(d.clone(), wd);
                    added.push((d.clone(), wd));
                    let Some(rd) = opt(fs::read_dir(&d))? else {
                        continue;
                    };
                    for e in rd {
                        seen += 1;
                        if seen > MAX_ENTRIES {
                            return Err(io::Error::other("entry budget exceeded"));
                        }
                        let e = e?;
                        if e.file_type().is_ok_and(|t| t.is_dir()) {
                            todo.push(e.path());
                        }
                    }
                }
                Ok(())
            })();
            if res.is_err() {
                self.rm(added);
            }
            res
        }
        pub(super) fn fence(&mut self) -> io::Result<u64> {
            self.marker.write_all_at(&[1], 0)?;
            let (mut buf, mut seen, mut topo) = ([0u8; 4096], false, BTreeSet::new());
            let end = Instant::now() + Duration::from_secs(5);
            while !seen && Instant::now() < end {
                let n = match (&self.ino).read(&mut buf) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    r => r?,
                };
                let (mut rest, hdr) = (&buf[..n], std::mem::size_of::<libc::inotify_event>());
                while !rest.is_empty() {
                    let ev =
                        unsafe { rest.as_ptr().cast::<libc::inotify_event>().read_unaligned() };
                    let (name, tail) = rest[hdr..].split_at(ev.len as usize);
                    rest = tail;
                    if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                        self.rev += 1;
                        self.reset_log();
                    } else if ev.wd == self.mwd {
                        seen = true;
                    } else if ev.mask & libc::IN_IGNORED == 0
                        && let Some(dir) = self.wds.get(&ev.wd)
                    {
                        let end_n = name.iter().position(|&b| b == 0);
                        let p = end_n.map_or_else(
                            || dir.clone(),
                            |e| dir.join(OsStr::from_bytes(&name[..e])),
                        );
                        if ev.mask & SELF_EV != 0
                            || (ev.mask & libc::IN_ISDIR != 0 && ev.mask & TOPO_EV != 0)
                        {
                            topo.insert(p.clone());
                        }
                        self.rev += 1;
                        if self.log.len() >= 8192 && !self.log.contains_key(&p) {
                            self.reset_log();
                        }
                        self.log.remove(&p);
                        self.log.insert(p, self.rev);
                    }
                }
            }
            for p in &topo {
                self.drop_prefix(p);
            }
            for p in topo {
                let Some((root, ex)) = self
                    .roots
                    .iter()
                    .filter(|(r, _)| p.starts_with(r))
                    .max_by_key(|(r, _)| r.as_os_str().len())
                    .map(|(r, ex)| (r.clone(), ex.clone()))
                else {
                    continue;
                };
                let _ = self.watch_tree(&root, &p, &ex);
            }
            Ok(self.rev)
        }
    }
    pub(super) fn changes(
        readers: &Readers,
        root: &Path,
        db: Option<&crate::store::DatabasePaths>,
        session: SessionId,
        known: &BTreeMap<String, FileStamp>,
        inventory: bool,
    ) -> io::Result<Option<Batch>> {
        let mut ex = Vec::new();
        if let Some(d) = db {
            let paths = [
                &d.database,
                &d.lock,
                &d.discovery,
                &d.log,
                &d.stop,
                &d.relay_identity,
            ];
            ex.extend(paths.into_iter().cloned());
            for suf in ["-wal", "-shm", "-journal"] {
                let mut s = d.database.as_os_str().to_owned();
                s.push(suf);
                ex.push(PathBuf::from(s));
            }
        }
        let Ok(hl) = HUB.as_ref() else {
            return Ok(None);
        };
        let (rev, delta, own) = {
            let mut h = lock(hl);
            if h.failed.get(root).is_some_and(|&t| t > Instant::now()) {
                return Ok(None);
            }
            let watched = h.dirs.contains_key(root);
            if !watched {
                if h.watch_tree(root, root, &ex).is_err() {
                    h.failed
                        .insert(root.to_owned(), Instant::now() + Duration::from_secs(30));
                    return Ok(None);
                }
                h.roots.insert(root.to_owned(), ex.clone());
            }
            let rev = h.fence()?;
            let mut rm = lock(readers);
            let r = rm.entry((root.to_owned(), session)).or_default();
            r.last = Instant::now();
            let d = r.cut.filter(|&v| watched && v >= h.floor).map(|v| {
                let it = h.log.iter().rev().take_while(|(_, r)| **r > v);
                it.filter(|(p, _)| p.starts_with(root))
                    .map(|(p, r)| (p.clone(), *r))
                    .collect::<BTreeMap<_, _>>()
            });
            (rev, d, r.own.clone())
        };
        if !inventory && delta.is_none() {
            return Ok(None);
        }
        let (full, mut cands, mut walked) = (delta.is_none(), BTreeMap::<String, u64>::new(), 0);
        let mut add = |k: String, r: u64| {
            cands.entry(k).and_modify(|x| *x = (*x).max(r)).or_insert(r);
        };
        for (seed, r) in delta.unwrap_or_else(|| BTreeMap::from([(root.to_owned(), 0)])) {
            if let Some(name) = seed.to_str() {
                let pfx = format!("{}/", name.trim_end_matches('/'));
                for (k, s) in known
                    .range(pfx.clone()..)
                    .take_while(|(k, _)| k.starts_with(&pfx))
                {
                    if s.size.is_some() && allowed(root, Path::new(k), &ex) {
                        add(k.clone(), r);
                    }
                }
                if known.get(name).is_some_and(|s| s.size.is_some()) {
                    add(name.to_owned(), r);
                }
            }
            let mut todo = vec![seed];
            while let Some(p) = todo.pop() {
                walked += 1;
                if walked > MAX_ENTRIES {
                    return Ok(None);
                }
                let bad_par = p != root
                    && p.parent().and_then(|d| d.canonicalize().ok()).as_deref() != p.parent();
                if !allowed(root, &p, &ex) || bad_par {
                    continue;
                }
                let Ok(m) = fs::symlink_metadata(&p) else {
                    continue;
                };
                if m.is_dir() {
                    let rd = match opt(fs::read_dir(&p)) {
                        Ok(Some(rd)) => rd,
                        Ok(None) => continue,
                        Err(_) => return Ok(None),
                    };
                    for e in rd {
                        todo.push(e?.path());
                    }
                } else if m.is_file()
                    && let Some(name) = p.to_str()
                {
                    add(name.to_owned(), r);
                }
            }
        }
        let mut files = Vec::new();
        for (name, r) in cands {
            let (p, before) = (Path::new(&name), known.get(&name));
            let meta = match p.parent().map(fs::canonicalize).transpose() {
                Ok(par) if par.as_deref() == p.parent() => fs::symlink_metadata(p),
                Ok(_) => Err(io::ErrorKind::NotFound.into()),
                Err(e) => Err(e),
            };
            let own_same = |a: &FileStamp| {
                own.get(&name)
                    .is_some_and(|(cut, o)| r <= *cut && before == Some(o) && o == a)
            };
            if let Some(after) = file_snapshot::stamp_metadata(p, meta)
                && (after.size.is_some() || before.is_some_and(|s| s.size.is_some()))
                && (full || !own_same(&after))
            {
                files.push(after);
            }
        }
        for (name, before) in known {
            let p = Path::new(name);
            if (!allowed(root, p, &ex) || p.canonicalize().is_ok_and(|c| c != p))
                && let Some(after) = file_snapshot::stamp_sync(p)
                && after != *before
            {
                files.push(after);
            }
        }
        let cut = Some((readers.clone(), root.to_owned(), session, rev));
        Ok(Some(Batch { files, cut }))
    }
}
#[cfg(target_os = "linux")]
use linux::{HUB, Reader, lock};

#[cfg(test)]
#[cfg(target_os = "linux")]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn watches_track_edits_renames_creations_pruned_polling_and_cleanup() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let watches = WorkspaceWatches::default();
        let session = SessionId::new();
        let (src, target) = (root.join("src"), root.join("target/debug"));
        fs::create_dir(&src)?;
        fs::create_dir_all(&target)?;
        let (edited, before, after, created, polled, hidden) = (
            src.join("edited.rs"),
            src.join("before.rs"),
            src.join("after.rs"),
            src.join("new/module.rs"),
            target.join("observed"),
            target.join("generated"),
        );
        for f in [&edited, &before, &polled, &hidden] {
            fs::write(f, "old")?;
        }
        let ps = file_snapshot::stamp_sync(&polled).unwrap();
        let mut known_map = BTreeMap::from([(ps.path.clone(), ps)]);
        let b1 = linux::changes(&watches.readers, &root, None, session, &known_map, true)?.unwrap();
        assert_eq!(b1.files.len(), 2);
        for f in &b1.files {
            known_map.insert(f.path.clone(), f.clone());
        }
        b1.committed();
        assert!(watches.path_revision(&edited).is_some());

        fs::write(&edited, "edited")?;
        fs::rename(&before, &after)?;
        fs::create_dir_all(src.join("new"))?;
        fs::write(&created, "new")?;
        fs::write(&polled, "explicitly observed")?;
        fs::write(&hidden, "ignored")?;
        let b2 = linux::changes(&watches.readers, &root, None, session, &known_map, true)?.unwrap();
        let actual: BTreeMap<_, _> = b2
            .files
            .iter()
            .map(|f| (Path::new(&f.path), f.size))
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
        watches.remove_sessions(&[session]).await;
        assert!(lock(&watches.readers).is_empty());
        Ok(())
    }

    #[test]
    fn directories_created_later_keep_the_root_skip_list() -> io::Result<()> {
        let (temp, outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let root = temp.path().canonicalize()?;
        let readers = Readers::default();
        let session = SessionId::new();
        let known = BTreeMap::new();
        linux::changes(&readers, &root, None, session, &known, true)?;
        for d in ["src/new", "target/debug", "node_modules/pkg", ".hya/jobs"] {
            fs::create_dir_all(root.join(d))?;
        }
        fs::create_dir(outside.path().join("venv"))?;
        fs::rename(outside.path().join("venv"), root.join(".venv"))?;
        linux::changes(&readers, &root, None, session, &known, true)?;
        let hub = lock(HUB.as_ref().unwrap());
        assert!(hub.dirs.contains_key(&root.join("src/new")));
        assert!(hub.dirs.contains_key(&root.join(".hya")));
        for d in ["target", "node_modules", ".hya/jobs", ".venv"] {
            assert!(!hub.dirs.contains_key(&root.join(d)), "{d} is watched");
        }
        Ok(())
    }
}
