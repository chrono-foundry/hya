//! Lexical workspace paths for tools. These helpers do not resolve symlinks.

use std::path::{Component, Path, PathBuf};

/// Resolve a tool path against its workdir, then normalize it lexically.
#[must_use]
pub fn resolve_file(workdir: &Path, file_path: &str) -> PathBuf {
    let candidate = Path::new(file_path);
    if candidate.is_absolute() {
        normalize(candidate)
    } else {
        normalize(&workdir.join(candidate))
    }
}

/// Join relative paths to the process working directory when available.
#[must_use]
pub fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    }
}

/// Remove dot and parent components lexically. A collapsed path becomes `.`.
#[must_use]
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        // A collapsed path still names the current directory.
        out.push(".");
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PatchHeader {
    Add,
    Delete,
    Update,
    Move,
}

fn patch_header(line: &str) -> Option<(PatchHeader, &str)> {
    [
        ("*** Add File:", PatchHeader::Add),
        ("*** Delete File:", PatchHeader::Delete),
        ("*** Update File:", PatchHeader::Update),
        ("*** Move to:", PatchHeader::Move),
    ]
    .into_iter()
    .find_map(|(prefix, kind)| Some((kind, line.strip_prefix(prefix)?.trim())))
}

/// Extract patch targets from either supported input field for file tracking.
pub fn patch_input_paths(input: &serde_json::Value) -> impl Iterator<Item = &str> {
    input
        .get("patchText")
        .and_then(serde_json::Value::as_str)
        .or_else(|| input.get("patch").and_then(serde_json::Value::as_str))
        .into_iter()
        .flat_map(|patch| {
            patch.lines().filter_map(|line| {
                let (_, path) = patch_header(line.trim())?;
                (!path.is_empty()).then_some(path)
            })
        })
}

// Accept only patch syntax whose complete footprint we can establish. The
// bundle still owns applying hunks and validating context against file contents.
pub(crate) fn patch_targets(input: &serde_json::Value) -> Option<Vec<(PatchHeader, &str)>> {
    let patch = match (input.get("patchText"), input.get("patch")) {
        (Some(text), None) | (None, Some(text)) => text.as_str()?,
        _ => return None,
    };
    if patch.lines().any(|line| line.contains('\r')) {
        return None;
    }
    let mut lines = patch.trim().lines().peekable();
    if lines.next()?.trim() != "*** Begin Patch" {
        return None;
    }
    let mut targets = Vec::new();
    while let Some(line) = lines.next() {
        if line.trim() == "*** End Patch" {
            return (lines.next().is_none() && !targets.is_empty()).then_some(targets);
        }
        let (kind, path) = patch_header(line)?;
        if kind == PatchHeader::Move || path.is_empty() {
            return None;
        }
        targets.push((kind, path));
        match kind {
            PatchHeader::Add => while lines.next_if(|line| line.starts_with('+')).is_some() {},
            PatchHeader::Update => {
                if let Some((PatchHeader::Move, destination)) =
                    lines.peek().and_then(|line| patch_header(line))
                {
                    if destination.is_empty() {
                        return None;
                    }
                    targets.push((PatchHeader::Move, destination));
                    lines.next();
                }
                while lines.next_if(|line| line.starts_with("@@")).is_some() {
                    while lines
                        .next_if(|line| line.starts_with([' ', '+', '-']))
                        .is_some()
                    {}
                    lines.next_if_eq(&"*** End of File");
                }
            }
            PatchHeader::Delete | PatchHeader::Move => {}
        }
    }
    None
}

/// Convert a path to the slash-separated spelling used in tool output.
#[must_use]
pub fn display_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Build the `file://` spelling used by the LSP tool plane.
#[must_use]
pub fn file_uri(path: &Path) -> String {
    format!("file://{}", display_path(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_collapses_to_current_dir_instead_of_empty() {
        // Regression: workdir "." + path "." used to normalize to an empty
        // PathBuf, which every fs syscall (read_dir, metadata, ...) rejects
        // with a content-free "No such file or directory".
        assert_eq!(normalize(Path::new("./.")), PathBuf::from("."));
        assert_eq!(normalize(Path::new(".")), PathBuf::from("."));
        assert_eq!(normalize(Path::new("a/..")), PathBuf::from("."));
    }

    #[test]
    fn resolve_file_with_dot_workdir_and_dot_path_stays_a_valid_directory() {
        let resolved = resolve_file(Path::new("."), ".");
        assert_eq!(resolved, PathBuf::from("."));
        assert!(!resolved.as_os_str().is_empty());
    }

    #[test]
    fn normalize_still_resolves_ordinary_relative_components() {
        assert_eq!(normalize(Path::new("a/./b/../c")), PathBuf::from("a/c"));
    }
}
