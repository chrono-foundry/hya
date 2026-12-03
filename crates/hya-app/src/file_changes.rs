use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum WatchPath {
    File,
    Tree,
    PluginTree,
}

type Targets = BTreeSet<(PathBuf, WatchPath)>;

pub(crate) struct FileChanges {
    generation: Arc<AtomicU64>,
    unreliable: Arc<AtomicBool>,
    polling: AtomicBool,
    targets: Arc<RwLock<Targets>>,
    state: Mutex<WatchState>,
}

struct WatchState {
    native: Option<RecommendedWatcher>,
    polling: Option<FingerprintPoller>,
    watched: BTreeMap<PathBuf, DirectoryWatch>,
}

#[derive(PartialEq, Eq)]
struct DirectoryWatch {
    mode: RecursiveMode,
    identity: FileIdentity,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    created: Option<std::time::SystemTime>,
}

impl FileIdentity {
    pub(crate) fn read(path: &Path) -> std::io::Result<Option<Self>> {
        match std::fs::metadata(path) {
            Ok(metadata) => Ok(Some(Self::from_metadata(&metadata))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        Self {
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(not(unix))]
            created: metadata.created().ok(),
        }
    }
}

impl FileChanges {
    pub(crate) fn new() -> Self {
        let generation = Arc::new(AtomicU64::new(0));
        let unreliable = Arc::new(AtomicBool::new(false));
        let targets = Arc::new(RwLock::new(Targets::new()));
        let mut state = WatchState {
            native: None,
            polling: None,
            watched: BTreeMap::new(),
        };
        let handler = Self::handler(&generation, &unreliable, &targets);
        if RecommendedWatcher::kind() != notify::WatcherKind::PollWatcher {
            state.native = RecommendedWatcher::new(handler, watcher_config()).ok();
        }
        let polling = state.native.is_none();
        Self {
            generation,
            unreliable,
            polling: AtomicBool::new(polling),
            targets,
            state: Mutex::new(state),
        }
    }

    fn handler(
        generation: &Arc<AtomicU64>,
        unreliable: &Arc<AtomicBool>,
        targets: &Arc<RwLock<Targets>>,
    ) -> impl Fn(notify::Result<Event>) + Send + 'static {
        let generation = Arc::clone(generation);
        let unreliable = Arc::clone(unreliable);
        let targets = Arc::clone(targets);
        move |result| {
            let Ok(event) = result else {
                unreliable.store(true, Ordering::Release);
                generation.fetch_add(1, Ordering::Release);
                return;
            };
            if event.need_rescan()
                || (!matches!(event.kind, EventKind::Access(_))
                    && targets
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .iter()
                        .any(|(target, mode)| {
                            event.paths.iter().any(|path| {
                                if target.starts_with(path) {
                                    return true;
                                }
                                match mode {
                                    WatchPath::File => false,
                                    WatchPath::Tree => path.starts_with(target),
                                    WatchPath::PluginTree => {
                                        path.strip_prefix(target).is_ok_and(|relative| {
                                            relative.components().count() == 1
                                                || relative
                                                    .file_name()
                                                    .is_some_and(|name| name == "plugin.toml")
                                        })
                                    }
                                }
                            })
                        }))
            {
                generation.fetch_add(1, Ordering::Release);
            }
        }
    }

    pub(crate) fn generation(&self) -> Option<u64> {
        (!self.unreliable.load(Ordering::Acquire)).then(|| self.generation.load(Ordering::Acquire))
    }

    /// A poller may miss a replacement with preserved timestamps. Callers
    /// that require inode-level precision can stat when native watching is absent.
    pub(crate) fn native_generation(&self) -> Option<u64> {
        if self.polling.load(Ordering::Acquire) {
            return None;
        }
        self.generation()
    }

    pub(crate) fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn set_paths(&self, paths: impl IntoIterator<Item = (PathBuf, WatchPath)>) {
        let Ok(cwd) = std::env::current_dir() else {
            self.unreliable.store(true, Ordering::Release);
            return;
        };
        let mut targets = Targets::new();
        for (path, mode) in paths {
            let path = cwd.join(path);
            if mode == WatchPath::File {
                add_file_target(&mut targets, &path);
            } else if mode == WatchPath::PluginTree {
                if let Ok(root) = path.canonicalize() {
                    targets.insert((root, mode));
                }
                if let Ok(entries) = std::fs::read_dir(&path) {
                    for entry in entries.flatten() {
                        add_file_target(&mut targets, &entry.path().join("plugin.toml"));
                    }
                }
            }
            targets.insert((path, mode));
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *self
            .targets
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = targets.clone();
        let mut desired = BTreeMap::new();
        for (path, mode) in &targets {
            if *mode != WatchPath::File
                && let Some(identity) = directory_identity(path)
            {
                desired.insert(
                    path.clone(),
                    DirectoryWatch {
                        mode: RecursiveMode::Recursive,
                        identity,
                    },
                );
            }
            if let Some((ancestor, identity)) = path
                .parent()
                .into_iter()
                .flat_map(Path::ancestors)
                .find_map(|dir| Some((dir, directory_identity(dir)?)))
            {
                desired
                    .entry(ancestor.to_path_buf())
                    .or_insert(DirectoryWatch {
                        mode: RecursiveMode::NonRecursive,
                        identity,
                    });
            }
        }

        let state = &mut *state;
        if let Some(native) = &mut state.native {
            if !self.unreliable.load(Ordering::Acquire)
                && sync_watches(native, &state.watched, &desired).is_ok()
            {
                state.watched = desired;
                return;
            }
            self.polling.store(true, Ordering::Release);
            state.native = None;
            state.watched.clear();
        }
        if let Some(poller) = &state.polling {
            poller.watch(targets);
            return;
        }
        state.polling = FingerprintPoller::new(Arc::clone(&self.generation), targets).ok();
        self.unreliable
            .store(state.polling.is_none(), Ordering::Release);
    }
}

fn add_file_target(targets: &mut Targets, path: &Path) {
    targets.insert((path.to_owned(), WatchPath::File));
    if let Ok(resolved) = path.canonicalize() {
        targets.insert((resolved, WatchPath::File));
    } else if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(resolved) = parent.canonicalize()
    {
        targets.insert((resolved.join(name), WatchPath::File));
    }
}

#[derive(PartialEq, Eq)]
struct Stamp {
    identity: FileIdentity,
    modified: Option<std::time::SystemTime>,
    size: u64,
}

fn fingerprint(paths: &Targets) -> BTreeMap<PathBuf, Stamp> {
    let mut stamps = BTreeMap::new();
    fn record(stamps: &mut BTreeMap<PathBuf, Stamp>, path: &Path, tree: bool) {
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            return;
        };
        stamps.insert(
            path.to_owned(),
            Stamp {
                identity: FileIdentity::from_metadata(&metadata),
                modified: metadata.modified().ok(),
                size: metadata.len(),
            },
        );
        if tree
            && metadata.is_dir()
            && let Ok(entries) = std::fs::read_dir(path)
        {
            for entry in entries.flatten() {
                record(stamps, &entry.path(), true);
            }
        }
    }
    for (path, mode) in paths {
        record(&mut stamps, path, *mode == WatchPath::Tree);
        if *mode == WatchPath::PluginTree
            && let Ok(entries) = std::fs::read_dir(path)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                record(&mut stamps, &path, false);
                let mut manifest = Targets::new();
                add_file_target(&mut manifest, &path.join("plugin.toml"));
                for (path, _) in manifest {
                    record(&mut stamps, &path, false);
                }
            }
        }
    }
    stamps
}

struct FingerprintPoller {
    generation: Arc<AtomicU64>,
    work: Arc<Mutex<(Targets, BTreeMap<PathBuf, Stamp>)>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FingerprintPoller {
    fn new(generation: Arc<AtomicU64>, paths: Targets) -> std::io::Result<Self> {
        let work = Arc::new(Mutex::new((paths.clone(), fingerprint(&paths))));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (work, stop, generation) = (
                Arc::clone(&work),
                Arc::clone(&stop),
                Arc::clone(&generation),
            );
            std::thread::Builder::new()
                .name("hya-file-watch".into())
                .spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        std::thread::park_timeout(Duration::from_millis(250));
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let mut job = work
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let fresh = fingerprint(&job.0);
                        if fresh != job.1 {
                            job.1 = fresh;
                            generation.fetch_add(1, Ordering::Release);
                        }
                    }
                })?
        };
        Ok(Self {
            generation,
            work,
            stop,
            thread: Some(thread),
        })
    }

    fn watch(&self, paths: Targets) {
        let mut job = self
            .work
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if job.0 != paths {
            let next = fingerprint(&paths);
            // Sample the old set after the new baseline so an edit during
            // registration is either published here or seen by the next poll.
            if fingerprint(&job.0) != job.1 {
                self.generation.fetch_add(1, Ordering::Release);
            }
            *job = (paths, next);
        }
    }
}

impl Drop for FingerprintPoller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

fn watcher_config() -> Config {
    Config::default().with_follow_symlinks(false)
}

fn directory_identity(path: &Path) -> Option<FileIdentity> {
    let metadata = std::fs::metadata(path).ok()?;
    metadata
        .is_dir()
        .then(|| FileIdentity::from_metadata(&metadata))
}

fn sync_watches(
    watcher: &mut impl Watcher,
    current: &BTreeMap<PathBuf, DirectoryWatch>,
    desired: &BTreeMap<PathBuf, DirectoryWatch>,
) -> notify::Result<()> {
    for (path, previous) in current {
        if desired.get(path) != Some(previous) {
            let _ = watcher.unwatch(path);
        }
    }
    for (path, next) in desired {
        if current.get(path) != Some(next) {
            watcher.watch(path, next.mode)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn adding_project_watches_preserves_pending_edits() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("project-a");
        let b = root.path().join("project-b");
        for project in [&a, &b] {
            std::fs::create_dir_all(project.join("plugin")).unwrap();
            std::fs::write(project.join("plugin/plugin.toml"), "before").unwrap();
        }
        let mut paths = BTreeSet::from([(a.clone(), WatchPath::PluginTree)]);
        let generation = Arc::new(AtomicU64::new(0));
        // Drive the registration path without a background tick consuming the edit.
        let poller = FingerprintPoller {
            generation: Arc::clone(&generation),
            work: Arc::new(Mutex::new((paths.clone(), fingerprint(&paths)))),
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
        };
        std::fs::write(a.join("plugin/plugin.toml"), "edited before B binds").unwrap();
        paths.insert((b, WatchPath::PluginTree));
        poller.watch(paths);
        assert_eq!(generation.load(Ordering::Acquire), 1);
    }

    #[test]
    fn fingerprint_detects_same_second_edits_and_older_replacements() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("config.toml");
        let time = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let write = |path: &Path, text: &str, modified| {
            use std::io::Write as _;
            let mut file = std::fs::File::create(path).unwrap();
            file.write_all(text.as_bytes()).unwrap();
            file.set_modified(modified).unwrap();
        };
        write(&file, "one", time);
        let targets = BTreeSet::from([(file.clone(), WatchPath::File)]);
        let before = fingerprint(&targets);
        write(&file, "two", time + Duration::from_millis(100));
        let changed = fingerprint(&targets);
        assert!(before != changed);
        let replacement = root.path().join("replacement");
        write(&replacement, "new", time);
        std::fs::rename(&replacement, &file).unwrap();
        assert!(changed != fingerprint(&targets));
        let same_timestamp = fingerprint(&targets);
        write(&replacement, "new", time);
        std::fs::rename(&replacement, &file).unwrap();
        #[cfg(unix)]
        assert!(same_timestamp != fingerprint(&targets));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn observes_manifest_through_a_symlinked_plugin_entry() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let plugins = root.path().join("plugins");
        std::fs::create_dir(&plugins).unwrap();
        let manifest = outside.path().join("plugin.toml");
        std::fs::write(&manifest, "original").unwrap();
        std::os::unix::fs::symlink(outside.path(), plugins.join("linked")).unwrap();
        let watcher = FileChanges::new();
        watcher.set_paths([(plugins, WatchPath::PluginTree)]);
        let generation = watcher.generation().unwrap();
        std::fs::write(manifest, "edited").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while watcher.generation() == Some(generation) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
}
