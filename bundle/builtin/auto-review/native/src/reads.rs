//! The files behind the paths that the host says a read-only command names.

use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use hya_auto_review_core::FileRead;
use hya_auto_review_core::route::normalize;

/// Directory entries looked at, and files found, for the wildcards of one command.
const MAX_ENTRIES: usize = 50_000;
const MAX_FILES: usize = 4096;

/// A path as the host reports it: absolute, below `~`, or relative to `start`.
#[derive(Clone, Copy, Debug)]
pub struct Named<'a> {
    pub path: &'a str,
    /// The shell expands the wildcards in it.
    pub glob: bool,
    pub contents_below: bool,
}

/// What a command started in `start` reads: every path as it is spelled and, where it exists,
/// with its links resolved. `None` if that cannot be told.
pub fn files<'a>(
    named: impl IntoIterator<Item = Named<'a>>,
    start: &Path,
    home: Option<&Path>,
) -> Option<Vec<FileRead>> {
    // The shell knows its directory by the path without links.
    let resolved = crate::resolved_target(start);
    let spelled = start;
    let start = resolved.as_deref().unwrap_or(start);
    let mut budget = MAX_ENTRIES;
    let mut files = vec![FileRead {
        path: normalize(spelled),
        contents_below: false,
    }];
    let start_read = Named {
        path: ".",
        glob: false,
        contents_below: false,
    };
    for read in std::iter::once(start_read).chain(named) {
        let path = match read.path.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                home?.join(rest.trim_start_matches('/'))
            }
            _ => start.join(read.path),
        };
        let mut found = vec![path];
        if read.glob {
            found.extend(expand(&found[0], &mut budget)?);
        }
        for path in found {
            for path in std::iter::once(normalize(&path)).chain(crate::resolved_target(&path)) {
                if is_alias(&path) {
                    return None;
                }
                let file = FileRead {
                    path,
                    contents_below: read.contents_below,
                };
                // Git shows the whole repository from any directory in it.
                let top = path_of_repository(&file);
                for file in std::iter::once(file).chain(top) {
                    if files.last() != Some(&file) {
                        files.push(file);
                    }
                }
            }
            if files.len() > MAX_FILES {
                return None;
            }
        }
    }
    Some(files)
}

/// The top of the repository around a directory whose contents are read.
fn path_of_repository(file: &FileRead) -> Option<FileRead> {
    let top = file
        .path
        .ancestors()
        .take_while(|_| file.contents_below)
        .find(|dir| dir.join(".git").exists())?;
    Some(FileRead {
        path: top.to_owned(),
        contents_below: true,
    })
}

/// Whether `path` is another name for any file, which no comparison of paths can tell: macOS has
/// `/System/Volumes/Data`, `/.vol/<device>/<inode>` and `/.nofollow`, Linux has
/// `/proc/<pid>/root`, `cwd`, `fd` and more.
fn is_alias(path: &Path) -> bool {
    let path = path.to_string_lossy().to_lowercase();
    let mut names = path.split('/').skip(1);
    match (names.next(), names.next(), names.next()) {
        (Some(first), ..) if first.starts_with('.') => true,
        (Some("system"), Some("volumes"), _) | (Some("dev"), Some("fd"), _) => true,
        (Some("proc"), Some(process), Some(entry)) => {
            (process.ends_with("self") || process.bytes().all(|b| b.is_ascii_digit()))
                && matches!(
                    entry,
                    "root" | "cwd" | "fd" | "fdinfo" | "task" | "map_files" | "exe"
                )
        }
        _ => false,
    }
}

/// The existing paths that match the wildcards in `pattern`. `None` if there are too many, or one
/// that could be an option.
fn expand(pattern: &Path, budget: &mut usize) -> Option<Vec<PathBuf>> {
    let mut found = vec![PathBuf::new()];
    for component in pattern.components() {
        let name = component.as_os_str().to_string_lossy();
        if !name.contains(['*', '?', '[']) {
            for path in &mut found {
                path.push(component);
            }
            continue;
        }
        let chars: Vec<char> = name.chars().collect();
        let mut next = Vec::new();
        for dir in &found {
            let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
            for entry in [".".into(), "..".into()]
                .into_iter()
                .chain(entries.map(|e| e.file_name()))
            {
                *budget = budget.checked_sub(1)?;
                let entry_name = entry.to_string_lossy();
                let entry_chars: Vec<char> = entry_name.chars().collect();
                // Without a UTF-8 locale the shell matches bytes.
                if matches(&chars, &entry_chars) || matches(name.as_bytes(), entry.as_bytes()) {
                    // The program would take it for an option.
                    if entry_name.starts_with('-') {
                        return None;
                    }
                    next.push(dir.join(entry));
                }
            }
            if next.len() > MAX_FILES {
                return None;
            }
        }
        found = next;
    }
    Some(found)
}

/// Whether the shell pattern may match `name`. A bracket expression counts as any character,
/// so this can say yes too often.
fn matches<T: Copy + PartialEq + From<u8>>(pattern: &[T], name: &[T]) -> bool {
    let [dot, star, any, open, close] = b".*?[]".map(T::from);
    if name.first() == Some(&dot) && pattern.first().is_some_and(|p| *p == star || *p == any) {
        return false;
    }
    // Every position of the pattern that the characters so far can lead to.
    let skip_stars = |at: &mut Vec<bool>| {
        for i in 0..pattern.len() {
            if at[i] && pattern[i] == star {
                at[i + 1] = true;
            }
        }
    };
    let mut at = vec![false; pattern.len() + 1];
    at[0] = true;
    skip_stars(&mut at);
    for c in name {
        let mut next = vec![false; pattern.len() + 1];
        for i in (0..pattern.len()).filter(|i| at[*i]) {
            let p = pattern[i];
            if p == star {
                next[i] = true;
            } else {
                next[i + 1] |= p == any || p == *c;
            }
            if p == open {
                for end in (i + 1..pattern.len()).filter(|end| pattern[*end] == close) {
                    next[end + 1] = true;
                }
            }
        }
        skip_stars(&mut next);
        at = next;
    }
    at[pattern.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards_and_links_lead_to_the_files() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().canonicalize()?;
        let work = home.join("work");
        for path in ["work/src", ".ssh", ".config/hya"] {
            std::fs::create_dir_all(home.join(path))?;
        }
        std::fs::write(home.join(".ssh/id"), "")?;
        std::fs::write(home.join(".config/hya/a"), "")?;
        std::os::unix::fs::symlink(home.join(".ssh"), work.join("keys"))?;
        let reach = |path: &str, target: &str| {
            let named = Named {
                path,
                glob: true,
                contents_below: false,
            };
            files([named], &work, Some(&home))
                .is_some_and(|files| files.iter().any(|f| f.path == home.join(target)))
        };
        for (path, target) in [
            ("~/.s*/id", ".ssh/id"),
            ("~/.s[a-s]h/i?", ".ssh/id"),
            ("~/.config/h*a/a", ".config/hya/a"),
            ("~/.config//hya/./a", ".config/hya/a"),
            ("k*/id", ".ssh/id"),
            ("keys/../.config/hya/a", ".config/hya/a"),
            ("../.*/id", ".ssh/id"),
            (".*/.ssh/id", ".ssh/id"),
            ("src/new", "work/src/new"),
        ] {
            assert!(reach(path, target), "{path}");
        }
        assert!(!reach("~/*/id", ".ssh/id"));
        assert!(!reach("~/x*/id", ".ssh/id"));
        let quoted = Named {
            path: "~/.s*/id",
            glob: false,
            contents_below: true,
        };
        let found = files([quoted], &work, Some(&home)).ok_or("known")?;
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[1].contents_below);
        assert!(files([quoted], &work, None).is_none());
        // `cd ..` in a linked directory leaves what the link leads to.
        let up = Named {
            path: "../a",
            ..quoted
        };
        std::os::unix::fs::symlink(home.join(".config/hya"), work.join("link"))?;
        let found = files([up], &work.join("link"), Some(&home)).ok_or("known")?;
        assert!(
            found.iter().any(|f| f.path == home.join(".config/a")),
            "{found:?}"
        );
        for path in [
            "/System/Volumes/Data/etc",
            "/system/volumes/data",
            "/.vol/1/2",
            "/.nofollow/etc",
            "/proc/self/cwd/a",
            "/proc/12/root",
            "/proc/thread-self/fd/3",
            "/dev/fd/3",
        ] {
            assert!(
                files([Named { path, ..quoted }], &work, None).is_none(),
                "{path}"
            );
        }
        std::fs::create_dir(home.join(".git"))?;
        let below = Named {
            path: "src",
            glob: false,
            contents_below: true,
        };
        let found = files([below], &work, None).ok_or("known")?;
        assert!(found.iter().any(|f| f.path == home && f.contents_below));
        let cpu = Named {
            path: "/proc/cpuinfo",
            ..quoted
        };
        assert!(files([cpu], &work, None).is_some());
        std::fs::write(work.join("-r"), "")?;
        for (path, known) in [("*", false), ("?r", false), ("s*", true)] {
            let named = Named {
                path,
                glob: true,
                contents_below: false,
            };
            assert_eq!(files([named], &work, None).is_some(), known, "{path}");
        }
        Ok(())
    }

    #[test]
    fn a_pattern_matches_whole_names() {
        for (pattern, name, expected) in [
            ("a*c", "abbc", true),
            ("a*c", "abcd", false),
            ("*", ".a", false),
            (".*", "..", true),
            ("[]a]b", "ab", true),
            ("a[", "a[", true),
            ("**", "", true),
            ("?", "ab", false),
        ] {
            assert_eq!(
                matches(pattern.as_bytes(), name.as_bytes()),
                expected,
                "{pattern} {name}"
            );
        }
        // One character, or two bytes.
        assert!(matches(&['?'], &['é']));
        assert!(matches(b"??", "é".as_bytes()));
    }
}
