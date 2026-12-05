use std::path::{Path, PathBuf};

/// Process-local environment facts rendered into the Harness prompt layer.
/// The working directory is the kernel prompt's `<cwd>`.
pub(crate) struct PromptEnv {
    /// OS/platform label for the Environment block.
    pub platform: String,
    /// Calendar date string (`YYYY-MM-DD`).
    pub date: String,
}

/// UTC calendar date `YYYY-MM-DD` for Environment prompt material.
#[must_use]
pub(crate) fn today() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "{:04}-{:02}-{:02}",
        now.year(),
        u8::from(now.month()),
        now.day()
    )
}

/// Walk from `workdir` toward filesystem root (stopping at `$HOME`) and collect
/// every `AGENTS.md`, parent-first.
///
/// Each entry is `(absolute_or_display_path, file_contents)`. Missing or
/// unreadable files are skipped. This is the sole discovery implementation;
/// callers re-export rather than reimplement walk order.
#[must_use]
pub(crate) fn discover_context_files(workdir: &Path) -> Vec<(String, String)> {
    context_chain(workdir)
        .into_iter()
        .filter_map(|path| {
            let content = std::fs::read_to_string(&path).ok()?;
            Some((path.to_string_lossy().into_owned(), content))
        })
        .collect()
}

/// One `AGENTS.md` that [`discover_context_files`] reads, as frontends list it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ContextFileEntry {
    /// Absolute path.
    pub path: PathBuf,
    /// `project` (in `workdir` itself), `parent` (an ancestor), or `user`
    /// (`$HOME/AGENTS.md`).
    pub scope: &'static str,
    /// File size in bytes.
    pub bytes: u64,
}

/// The files [`discover_context_files`] reads for `workdir`, with their scope
/// and size, parent-first, without reading their contents.
#[must_use]
pub(crate) fn context_file_entries(workdir: &Path) -> Vec<ContextFileEntry> {
    let start = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| std::fs::canonicalize(&home).unwrap_or(home));
    context_chain(workdir)
        .into_iter()
        .filter_map(|path| {
            let bytes = std::fs::metadata(&path).ok()?.len();
            let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
            let scope = if home.as_deref() == Some(dir.as_path()) {
                "user"
            } else if dir == start {
                "project"
            } else {
                "parent"
            };
            Some(ContextFileEntry { path, scope, bytes })
        })
        .collect()
}

/// `AGENTS.md` paths from `workdir` up to `$HOME`, parent-first.
fn context_chain(workdir: &Path) -> Vec<PathBuf> {
    let start = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut chain: Vec<PathBuf> = Vec::new();
    let mut dir = Some(start.as_path());
    while let Some(d) = dir {
        let candidate = d.join("AGENTS.md");
        if candidate.is_file() {
            chain.push(candidate);
        }
        if home.as_deref() == Some(d) {
            break;
        }
        dir = d.parent();
    }
    chain.reverse();
    chain
}

/// Render Environment + project-context sections without an agent base.
///
/// Separators match historical Harness composition (`## Environment`, then
/// `## Project context: {name}` per discovered file).
#[must_use]
pub(crate) fn render_environment_and_context(
    env: &PromptEnv,
    context_files: &[(String, String)],
) -> String {
    let mut out = format!(
        "## Environment\n- platform: {}\n- date: {}\n",
        env.platform, env.date
    );
    for (name, content) in context_files {
        out.push_str("\n## Project context: ");
        out.push_str(name);
        out.push('\n');
        out.push_str(content.trim());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> PromptEnv {
        PromptEnv {
            platform: "linux".to_string(),
            date: "2026-06-21".to_string(),
        }
    }

    fn tempdir(label: &str) -> PathBuf {
        let Ok(duration) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        else {
            panic!("system clock before UNIX_EPOCH while creating tempdir for {label}");
        };
        let nanos = duration.as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "hya-core-prompt-{label}-{nanos}-{}",
            std::process::id()
        ));
        assert!(
            std::fs::create_dir_all(&dir).is_ok(),
            "failed to create tempdir for {label}: {}",
            dir.display()
        );
        std::fs::canonicalize(&dir).unwrap_or(dir)
    }

    #[test]
    fn context_file_discovery_entries_and_rendering_order_parent_before_child() {
        let out = render_environment_and_context(
            &env(),
            &[("AGENTS.md".to_string(), "Prefer spaces.".to_string())],
        );
        assert!(out.starts_with("## Environment\n- platform: linux\n- date: 2026-06-21\n"));
        assert!(out.contains("## Project context: AGENTS.md") && out.contains("Prefer spaces."));
        assert!(!out.contains("You are hya"));

        let root = tempdir("discover");
        let parent = root.join("proj");
        let child = parent.join("nested");
        assert!(std::fs::create_dir_all(&child).is_ok());
        assert!(std::fs::write(parent.join("AGENTS.md"), "PARENT_AGENTS_BODY").is_ok());
        assert!(std::fs::write(child.join("AGENTS.md"), "CHILD_AGENTS_BODY!").is_ok());

        let entries = context_file_entries(&child);
        let parent_canon = std::fs::canonicalize(&parent).unwrap_or(parent.clone());
        let p_entry = entries
            .iter()
            .find(|e| e.path == parent_canon.join("AGENTS.md"));
        let c_entry = entries
            .iter()
            .find(|e| e.path == parent_canon.join("nested/AGENTS.md"));
        assert_eq!(p_entry.map(|e| (e.scope, e.bytes)), Some(("parent", 18)));
        assert_eq!(c_entry.map(|e| (e.scope, e.bytes)), Some(("project", 18)));
        let order: Vec<_> = entries.iter().map(|e| e.path.clone()).collect();
        assert!(
            order
                .iter()
                .position(|p| p == &parent_canon.join("AGENTS.md"))
                < order
                    .iter()
                    .position(|p| p == &parent_canon.join("nested/AGENTS.md"))
        );

        let files = discover_context_files(&child);
        let rendered = render_environment_and_context(&env(), &files);
        assert!(
            rendered
                .find("PARENT_AGENTS_BODY")
                .zip(rendered.find("CHILD_AGENTS_BODY!"))
                .is_some_and(|(parent_pos, child_pos)| parent_pos < child_pos)
                && rendered.matches("## Project context:").count() >= 2
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
