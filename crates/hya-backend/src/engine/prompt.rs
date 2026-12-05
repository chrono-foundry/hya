use std::path::{Path, PathBuf};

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

fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}
pub(crate) fn today() -> String {
    let n = time::OffsetDateTime::now_utc();
    format!("{:04}-{:02}-{:02}", n.year(), u8::from(n.month()), n.day())
}
pub(crate) fn discover_context_files(workdir: &Path) -> Vec<(String, String)> {
    context_chain(&canon(workdir))
        .into_iter()
        .filter_map(|p| {
            Some((
                p.to_string_lossy().into_owned(),
                std::fs::read_to_string(&p).ok()?,
            ))
        })
        .collect()
}
pub fn context_file_entries(workdir: &Path) -> Vec<ContextFileEntry> {
    let (start, home) = (
        canon(workdir),
        std::env::var_os("HOME").map(|h| canon(Path::new(&h))),
    );
    context_chain(&start)
        .into_iter()
        .filter_map(|path| {
            let bytes = std::fs::metadata(&path).ok()?.len();
            let dir = path.parent();
            let scope = if home.as_deref() == dir {
                "user"
            } else if dir == Some(start.as_path()) {
                "project"
            } else {
                "parent"
            };
            Some(ContextFileEntry { path, scope, bytes })
        })
        .collect()
}
fn context_chain(start: &Path) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let (mut chain, mut dir) = (Vec::new(), Some(start));
    while let Some(d) = dir {
        let p = d.join("AGENTS.md");
        if p.is_file() {
            chain.push(p);
        }
        if home.as_deref() == Some(d) {
            break;
        }
        dir = d.parent();
    }
    chain.reverse();
    chain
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
}
