use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Instant, SystemTime};

pub(crate) struct PromptEnv {
    pub platform: String,
    pub date: String,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextFileEntry {
    pub path: PathBuf,
    pub scope: &'static str,
    pub bytes: u64,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_nsec: (i64, i64),
}

fn file_stamp(p: &Path) -> Option<FileStamp> {
    let m = std::fs::metadata(p).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Some(FileStamp {
            modified: m.modified().ok(),
            len: m.len(),
            ino: m.ino(),
            ctime_nsec: (m.ctime(), m.ctime_nsec()),
        })
    }
    #[cfg(not(unix))]
    {
        Some(FileStamp {
            modified: m.modified().ok(),
            len: m.len(),
        })
    }
}

struct CachedContext {
    checked_at: Instant,
    dir_stamps: Vec<(PathBuf, Option<FileStamp>)>,
    file_stamps: Vec<(PathBuf, FileStamp)>,
    files: Vec<(String, String)>,
}

type ContextCacheMap = HashMap<(PathBuf, Option<OsString>), CachedContext>;

static CONTEXT_CACHE: LazyLock<Mutex<ContextCacheMap>> = LazyLock::new(Mutex::default);

fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}
pub(crate) fn today() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

fn try_cached_context_files(key: &(PathBuf, Option<OsString>)) -> Option<Vec<(String, String)>> {
    let mut cache = CONTEXT_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let entry = cache.get_mut(key)?;
    if entry.checked_at.elapsed() < std::time::Duration::from_millis(50) {
        let files_valid = entry
            .file_stamps
            .iter()
            .all(|(p, st)| file_stamp(p).as_ref() == Some(st));
        if files_valid {
            return Some(entry.files.clone());
        }
    } else {
        let dirs_valid = entry.dir_stamps.iter().all(|(d, st)| file_stamp(d) == *st);
        let files_valid = dirs_valid
            && entry
                .file_stamps
                .iter()
                .all(|(p, st)| file_stamp(p).as_ref() == Some(st));
        if files_valid {
            entry.checked_at = Instant::now();
            return Some(entry.files.clone());
        }
    }
    None
}

fn discover_context_files_uncached(
    workdir: &Path,
    home: Option<OsString>,
) -> Vec<(String, String)> {
    let start = canon(workdir);
    let raw_home = home.as_deref().map(Path::new);
    let canonical_home = raw_home.map(canon);
    let dirs = context_dirs(&start, [raw_home, canonical_home.as_deref()]);
    let dir_stamps = dirs
        .iter()
        .map(|&d| (d.to_path_buf(), file_stamp(d)))
        .collect();
    let chain = dirs.into_iter().rev().map(|dir| dir.join("AGENTS.md"));
    let mut file_stamps = Vec::new();
    let mut files = Vec::new();
    for p in chain.filter(|path| path.is_file()) {
        if let (Some(st), Ok(content)) = (file_stamp(&p), std::fs::read_to_string(&p)) {
            file_stamps.push((p.clone(), st));
            files.push((p.to_string_lossy().into_owned(), content));
        }
    }
    let mut cache = CONTEXT_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.len() >= 128 {
        cache.clear();
    }
    cache.insert(
        (workdir.to_path_buf(), home),
        CachedContext {
            checked_at: Instant::now(),
            dir_stamps,
            file_stamps,
            files: files.clone(),
        },
    );
    files
}

#[cfg(test)]
pub(crate) fn discover_context_files(workdir: &Path) -> Vec<(String, String)> {
    let home = std::env::var_os("HOME");
    let key = (workdir.to_path_buf(), home.clone());
    if let Some(files) = try_cached_context_files(&key) {
        return files;
    }
    discover_context_files_uncached(workdir, home)
}

pub(crate) async fn discover_context_files_async(workdir: PathBuf) -> Vec<(String, String)> {
    let home = std::env::var_os("HOME");
    let key = (workdir.clone(), home.clone());
    if let Some(files) = try_cached_context_files(&key) {
        return files;
    }
    tokio::task::spawn_blocking(move || discover_context_files_uncached(&workdir, home))
        .await
        .unwrap_or_default()
}
pub fn context_file_entries(workdir: &Path) -> Vec<ContextFileEntry> {
    let start = canon(workdir);
    let home = std::env::var_os("HOME");
    let raw_home = home.as_deref().map(Path::new);
    let canonical_home = raw_home.map(canon);
    let homes = [raw_home, canonical_home.as_deref()];
    context_dirs(&start, homes)
        .into_iter()
        .rev()
        .filter_map(|dir| {
            let path = dir.join("AGENTS.md");
            let metadata = std::fs::metadata(&path).ok()?;
            if !metadata.is_file() {
                return None;
            }
            let scope = if homes.contains(&Some(dir)) {
                "user"
            } else if dir == start {
                "project"
            } else {
                "parent"
            };
            Some(ContextFileEntry {
                path,
                scope,
                bytes: metadata.len(),
            })
        })
        .collect()
}
fn context_dirs<'a>(start: &'a Path, homes: [Option<&Path>; 2]) -> Vec<&'a Path> {
    let mut dirs = Vec::new();
    for dir in start.ancestors() {
        dirs.push(dir);
        if homes.contains(&Some(dir)) {
            break;
        }
    }
    dirs
}
pub(crate) fn render_environment_and_context(
    env: &PromptEnv,
    files: &[(String, String)],
) -> String {
    let mut out = format!(
        "## Environment\n- platform: {}\n- date: {}\n",
        env.platform, env.date
    );
    for (name, content) in files {
        out.push_str(&format!(
            "\n## Project context: {name}\n{}\n",
            content.trim()
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_file_discovery_entries_and_rendering_order_parent_before_child() {
        let env = PromptEnv {
            platform: "linux".into(),
            date: "2026-06-21".into(),
        };
        let out =
            render_environment_and_context(&env, &[("AGENTS.md".into(), "Prefer spaces.".into())]);
        assert!(out.starts_with("## Environment\n- platform: linux\n- date: 2026-06-21\n"));
        assert!(
            out.contains("## Project context: AGENTS.md")
                && out.contains("Prefer spaces.")
                && !out.contains("You are hya")
        );
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let (parent, child) = (root.path().join("proj"), root.path().join("proj/nested"));
        assert!(std::fs::create_dir_all(&child).is_ok());
        assert!(std::fs::write(parent.join("AGENTS.md"), "PARENT_AGENTS_BODY").is_ok());
        assert!(std::fs::write(child.join("AGENTS.md"), "CHILD_AGENTS_BODY!").is_ok());
        let entries = context_file_entries(&child);
        let pc = canon(&parent);
        let (pe, ce) = (
            entries.iter().find(|e| e.path == pc.join("AGENTS.md")),
            entries
                .iter()
                .find(|e| e.path == pc.join("nested/AGENTS.md")),
        );
        assert_eq!(
            (
                pe.map(|e| (e.scope, e.bytes)),
                ce.map(|e| (e.scope, e.bytes))
            ),
            (Some(("parent", 18)), Some(("project", 18)))
        );
        assert!(
            entries.iter().position(|e| e.path == pc.join("AGENTS.md"))
                < entries
                    .iter()
                    .position(|e| e.path == pc.join("nested/AGENTS.md"))
        );
        let rendered = render_environment_and_context(&env, &discover_context_files(&child));
        assert!(
            rendered
                .find("PARENT_AGENTS_BODY")
                .zip(rendered.find("CHILD_AGENTS_BODY!"))
                .is_some_and(|(a, b)| a < b)
                && rendered.matches("## Project context:").count() >= 2
        );
    }

    #[cfg(unix)]
    #[test]
    fn context_walk_stops_at_a_symlinked_home() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let (real, link) = (root.path().join("real"), root.path().join("link"));
        assert!(std::fs::create_dir_all(real.join("home/proj")).is_ok());
        assert!(std::fs::write(real.join("AGENTS.md"), "ABOVE_HOME").is_ok());
        assert!(std::fs::write(real.join("home/AGENTS.md"), "HOME_AGENTS").is_ok());
        assert!(std::os::unix::fs::symlink(real.join("home"), &link).is_ok());
        let files = discover_context_files_uncached(&link.join("proj"), Some(link.into()));
        let bodies: Vec<_> = files.iter().map(|(_, c)| c.as_str()).collect();
        assert_eq!(bodies, ["HOME_AGENTS"]);
    }

    #[cfg(unix)]
    #[test]
    fn context_walk_stops_at_a_symlinked_home_for_a_missing_workdir() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let (real, home) = (root.path().join("real-home"), root.path().join("home"));
        assert!(std::fs::create_dir(&real).is_ok());
        assert!(std::fs::write(root.path().join("AGENTS.md"), "ABOVE_HOME").is_ok());
        assert!(std::fs::write(real.join("AGENTS.md"), "HOME_AGENTS").is_ok());
        assert!(std::os::unix::fs::symlink(real, &home).is_ok());
        let files = discover_context_files_uncached(&home.join("missing"), Some(home.into()));
        let bodies: Vec<_> = files.iter().map(|(_, c)| c.as_str()).collect();
        assert_eq!(bodies, ["HOME_AGENTS"]);
    }
}
