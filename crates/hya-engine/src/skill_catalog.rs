//! Discovery and parsing of `SKILL.md` catalogs for the skill plane.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer};

pub use hya_tool::{
    MAX_SKILL_DESCRIPTION_CHARS, MAX_SKILL_NAME_CHARS, ParsedSkill, SkillCatalogEntry,
    SkillCatalogOrigin, SkillDiagnostic, SkillDiagnosticKind, SkillDiscovery, SkillParseError,
    is_embedded_skill, skill_name_problem, skills_section,
};

/// Discover skills and diagnostics for a workdir and its Project roots.
/// With no workdir, return the user and trusted builtin catalog.
#[must_use]
pub fn discover(workdir: Option<&Path>, roots: &[PathBuf]) -> SkillDiscovery {
    workdir.map_or_else(discover_user_skills_with_diagnostics, |workdir| {
        discover_skills_for_roots_with_diagnostics(workdir, roots)
    })
}

/// Discover filesystem skills and diagnostics for a workdir and its Project
/// roots without merging the built-in `hya/core-skills` bundle (bare mode).
#[must_use]
pub fn discover_native(workdir: Option<&Path>, roots: &[PathBuf]) -> SkillDiscovery {
    match workdir {
        Some(workdir) => {
            let project_dirs = crate::catalog_scope::inert_catalog_dirs(Some(workdir), roots);
            discover_skill_dirs(&skill_dirs_for(workdir, roots), &project_dirs)
        }
        None => discover_skills_from_dirs_with_diagnostics(&user_skill_dirs()),
    }
}

/// YAML frontmatter shape for a `SKILL.md`. Every field beyond name/description is
/// optional so existing minimal skills keep parsing.
#[derive(Debug, Default, Deserialize)]
struct SkillFrontmatter {
    name: Option<String>,
    description: Option<String>,
    #[serde(
        default,
        rename = "allowed-tools",
        deserialize_with = "deserialize_allowed_tools"
    )]
    allowed_tools: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_lossy")]
    model: Option<String>,
    #[serde(default, deserialize_with = "deserialize_bool_lossy")]
    disable: bool,
    #[serde(
        default,
        rename = "disable-model-invocation",
        deserialize_with = "deserialize_bool_lossy"
    )]
    disable_model_invocation: bool,
}

fn deserialize_allowed_tools<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_norway::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_norway::Value::Sequence(items) => items
            .into_iter()
            .filter_map(|item| match item {
                serde_norway::Value::String(text) => {
                    let trimmed = text.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                }
                _ => None,
            })
            .collect(),
        serde_norway::Value::String(text) => parse_allowed_tools_str(&text),
        _ => Vec::new(),
    })
}

fn deserialize_opt_string_lossy<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_norway::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_norway::Value::String(text) if !text.trim().is_empty() => Some(text),
        _ => None,
    })
}

fn deserialize_bool_lossy<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_norway::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_norway::Value::Bool(flag) => flag,
        serde_norway::Value::String(text) => text.trim().eq_ignore_ascii_case("true"),
        _ => false,
    })
}

/// Split an `allowed-tools` string in either comma-separated (Claude Code) or
/// whitespace-separated (Agent Skills) form while keeping parenthesized tool
/// filters such as `Bash(npm run *)` intact.
fn parse_allowed_tools_str(raw: &str) -> Vec<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Vec::new();
    }
    let mut depth = 0usize;
    let mut has_top_level_comma = false;
    for ch in raw.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                has_top_level_comma = true;
                break;
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    let mut current = String::new();
    depth = 0;
    for ch in raw.chars() {
        match ch {
            '(' => {
                depth += 1;
                current.push(ch);
            }
            ')' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
            }
            ',' if has_top_level_comma && depth == 0 => {
                let item = current.trim();
                if !item.is_empty() {
                    out.push(item.to_owned());
                }
                current.clear();
            }
            c if !has_top_level_comma && depth == 0 && c.is_whitespace() => {
                let item = current.trim();
                if !item.is_empty() {
                    out.push(item.to_owned());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let item = current.trim();
    if !item.is_empty() {
        out.push(item.to_owned());
    }
    out
}

/// Default skill search roots for a project workdir (project + user paths).
#[must_use]
pub fn skill_dirs_for_workdir(workdir: &Path) -> Vec<PathBuf> {
    skill_dirs(Some(workdir))
}

/// User (non-project) skill search roots, for listings with no workdir.
#[must_use]
pub fn user_skill_dirs() -> Vec<PathBuf> {
    skill_dirs(None)
}

fn skill_dirs(workdir: Option<&Path>) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    let mut dirs = Vec::new();
    dirs.extend(workdir.map(|workdir| workdir.join(".hya/skills")));
    dirs.extend(hya_paths::config_dir().map(|dir| dir.join("skills")));
    if let Some(home) = &home {
        dirs.push(home.join(".claude/skills"));
    }
    dirs.extend(workdir.map(|workdir| workdir.join(".agents/skills")));
    if let Some(home) = &home {
        dirs.push(home.join(".codex/skills"));
        dirs.push(home.join(".agents/skills"));
    }
    dirs
}

/// Deduplicate a directory list, keeping the first occurrence of each path.
fn dedupe_dirs(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    dirs.into_iter()
        .filter(|dir| seen.insert(dir.clone()))
        .collect()
}

/// Skill search roots for a `workdir` plus a Project's additional roots.
///
/// Order: `workdir/.hya/skills` first, then each `root/.hya/skills` (in
/// root order), then the user (non-project) directories, then
/// `workdir/.agents/skills` and each `root/.agents/skills` (in root order),
/// then the `.codex`/`.agents` user directories as today. Directories are
/// deduped (e.g. when a root equals `workdir`).
#[must_use]
pub fn skill_dirs_for(workdir: &Path, roots: &[PathBuf]) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    let mut dirs = Vec::new();

    let project_dirs = crate::catalog_scope::inert_catalog_dirs(Some(workdir), roots);
    dirs.extend(project_dirs.iter().map(|dir| dir.join(".hya/skills")));
    dirs.extend(hya_paths::config_dir().map(|dir| dir.join("skills")));
    if let Some(home) = &home {
        dirs.push(home.join(".claude/skills"));
    }
    dirs.extend(project_dirs.iter().map(|dir| dir.join(".agents/skills")));
    if let Some(home) = &home {
        dirs.push(home.join(".codex/skills"));
        dirs.push(home.join(".agents/skills"));
    }

    dedupe_dirs(dirs)
}

/// Discover skills under the default roots for `workdir`.
#[must_use]
pub fn discover_skills(workdir: &Path) -> Vec<SkillCatalogEntry> {
    discover_skill_dirs(&skill_dirs_for_workdir(workdir), &[workdir]).skills
}
/// [`discover_skills_for_roots_with_builtins`] with the diagnostics of the
/// files it skipped or warns about.
#[must_use]
pub fn discover_skills_for_roots_with_diagnostics(
    workdir: &Path,
    roots: &[PathBuf],
) -> SkillDiscovery {
    let project_dirs = crate::catalog_scope::inert_catalog_dirs(Some(workdir), roots);
    let mut discovery = discover_skill_dirs(&skill_dirs_for(workdir, roots), &project_dirs);
    discovery.skills = merge_skill_catalog(discovery.skills);
    discovery
}

/// [`discover_user_skills_with_builtins`] with the diagnostics of the files
/// it skipped or warns about.
#[must_use]
pub fn discover_user_skills_with_diagnostics() -> SkillDiscovery {
    let mut discovery = discover_skills_from_dirs_with_diagnostics(&user_skill_dirs());
    discovery.skills = merge_skill_catalog(discovery.skills);
    discovery
}

/// Discover native skills, then append bundled builtins that were not
/// overridden by a native entry of the same name.
#[must_use]
pub fn discover_skills_with_builtins(workdir: &Path) -> Vec<SkillCatalogEntry> {
    merge_skill_catalog(discover_skills(workdir))
}

/// [`discover_skills_with_builtins`] without a project: user skills plus
/// bundled builtins.
#[must_use]
pub fn discover_user_skills_with_builtins() -> Vec<SkillCatalogEntry> {
    merge_skill_catalog(discover_skills_from_dirs(&user_skill_dirs()))
}

/// [`discover_skills_with_builtins`] across a Project's roots: native
/// discovery over [`skill_dirs_for`] (workdir + roots, first-found-wins by
/// name), then bundled builtins appended for names not already present.
#[must_use]
pub fn discover_skills_for_roots_with_builtins(
    workdir: &Path,
    roots: &[PathBuf],
) -> Vec<SkillCatalogEntry> {
    discover_skills_for_roots_with_diagnostics(workdir, roots).skills
}

/// Discover project, user, and supplied bundle skills with diagnostics for
/// skipped skill files.
#[must_use]
pub fn discover_with_builtins(
    workdir: Option<&Path>,
    roots: &[PathBuf],
    builtins: &[SkillCatalogEntry],
) -> SkillDiscovery {
    let mut discovery = discover_native(workdir, roots);
    discovery.skills = merge_skills(discovery.skills, builtins.iter().cloned());
    discovery
}

/// Merge additional bundle-provided skills after native entries (first name wins).
#[must_use]
pub fn merge_skills(
    mut native: Vec<SkillCatalogEntry>,
    extra: impl IntoIterator<Item = SkillCatalogEntry>,
) -> Vec<SkillCatalogEntry> {
    let mut names = native
        .iter()
        .map(|skill| skill.name.clone())
        .collect::<HashSet<_>>();
    for skill in extra {
        if names.insert(skill.name.clone()) {
            native.push(skill);
        }
    }
    native
}

/// Merge the default first-party static skill catalog after native entries.
///
/// Native discovery owns precedence: a project/user skill with a builtin's
/// name remains the effective entry and the builtin is not duplicated.
#[must_use]
pub fn merge_skill_catalog(native: Vec<SkillCatalogEntry>) -> Vec<SkillCatalogEntry> {
    merge_skills(native, Vec::new())
}

/// Discover unique skills from explicit directory roots (first name wins).
#[must_use]
pub fn discover_skills_from_dirs(dirs: &[PathBuf]) -> Vec<SkillCatalogEntry> {
    discover_skills_from_dirs_with_diagnostics(dirs).skills
}

/// [`discover_skills_from_dirs`] with the diagnostics of the files it
/// skipped (invalid frontmatter, no name or description, a name found
/// first elsewhere) or warns about (a name or description that breaks the
/// Agent Skills rules). A directory without a readable `SKILL.md` is not a
/// skill and has no diagnostic.
#[must_use]
pub fn discover_skills_from_dirs_with_diagnostics(dirs: &[PathBuf]) -> SkillDiscovery {
    discover_skill_dirs(dirs, &[])
}

struct FirstSkill {
    root_idx: usize,
    path: PathBuf,
    canonical: Option<PathBuf>,
}

fn discover_skill_dirs(dirs: &[PathBuf], project_dirs: &[&Path]) -> SkillDiscovery {
    let mut first: HashMap<String, FirstSkill> = HashMap::new();
    let mut seen_roots: HashSet<PathBuf> = HashSet::new();
    let mut discovery = SkillDiscovery::default();

    for (root_idx, root) in dirs.iter().enumerate() {
        let project = project_dirs
            .iter()
            .find(|dir| *root == dir.join(".hya/skills") || *root == dir.join(".agents/skills"));
        let (directory, boundary) = match project {
            Some(project) => {
                let (Ok(directory), Ok(boundary)) = (root.canonicalize(), project.canonicalize())
                else {
                    continue;
                };
                if !directory.starts_with(&boundary) {
                    continue;
                }
                (directory, Some(boundary))
            }
            None => (root.clone(), None),
        };
        let canonical_root = directory
            .canonicalize()
            .unwrap_or_else(|_| directory.clone());
        if !seen_roots.insert(canonical_root) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        let mut entries = entries.flatten().collect::<Vec<_>>();
        entries.sort_by_key(std::fs::DirEntry::path);

        for entry in entries {
            let entry_path = entry.path();
            if !entry_path.is_dir() {
                continue;
            }
            let path = entry_path.join("SKILL.md");
            let source = if let Some(boundary) = &boundary {
                let Ok(resolved) = path.canonicalize() else {
                    continue;
                };
                if !resolved.starts_with(boundary) {
                    continue;
                }
                resolved
            } else {
                path.clone()
            };
            let Ok(raw) = std::fs::read_to_string(&source) else {
                continue;
            };
            let canonical_source = if boundary.is_some() {
                Some(source)
            } else {
                source.canonicalize().ok()
            };
            let mut diagnose = |kind: SkillDiagnosticKind, message: String| {
                discovery.diagnostics.push(SkillDiagnostic {
                    path: path.clone(),
                    kind,
                    message: format!("{}: {message}", path.display()),
                });
            };
            let parsed = match parse_skill_checked(&raw) {
                Ok(parsed) => parsed,
                Err(SkillParseError::Disabled) => continue,
                Err(SkillParseError::MissingName) => {
                    diagnose(
                        SkillDiagnosticKind::MissingName,
                        "no `name`; skipped".to_owned(),
                    );
                    continue;
                }
                Err(SkillParseError::MissingDescription) => {
                    diagnose(
                        SkillDiagnosticKind::MissingDescription,
                        "no `description`; skipped".to_owned(),
                    );
                    continue;
                }
                Err(error) => {
                    let reason = match error {
                        SkillParseError::NoFrontmatter => {
                            "does not start with a `---` frontmatter fence".to_owned()
                        }
                        SkillParseError::UnclosedFrontmatter => {
                            "the frontmatter has no closing `---`".to_owned()
                        }
                        SkillParseError::Yaml(error) => format!("frontmatter: {error}"),
                        _ => "invalid".to_owned(),
                    };
                    diagnose(SkillDiagnosticKind::Invalid, format!("{reason}; skipped"));
                    continue;
                }
            };
            if let Some(earlier) = first.get(&parsed.name) {
                // Earlier roots have higher precedence and silently shadow lower-priority roots.
                // Within the same root, only distinct files claiming the same name collide.
                if earlier.root_idx == root_idx {
                    let same_file =
                        earlier.canonical.is_some() && earlier.canonical == canonical_source;
                    if !same_file {
                        diagnose(
                            SkillDiagnosticKind::Collision,
                            format!(
                                "`{}` is already defined by {}; skipped",
                                parsed.name,
                                earlier.path.display()
                            ),
                        );
                    }
                }
                continue;
            }
            if let Some(problem) = skill_name_problem(&parsed.name) {
                diagnose(
                    SkillDiagnosticKind::Name,
                    format!("the name `{}` {problem}", parsed.name),
                );
            }
            if parsed.description.chars().count() > MAX_SKILL_DESCRIPTION_CHARS {
                diagnose(
                    SkillDiagnosticKind::DescriptionLength,
                    format!(
                        "the description is longer than {MAX_SKILL_DESCRIPTION_CHARS} characters"
                    ),
                );
            }
            first.insert(
                parsed.name.clone(),
                FirstSkill {
                    root_idx,
                    path: path.clone(),
                    canonical: canonical_source,
                },
            );
            let dir = path
                .parent()
                .map_or_else(|| entry_path.clone(), std::path::Path::to_path_buf);
            discovery.skills.push(SkillCatalogEntry {
                name: parsed.name,
                description: parsed.description,
                content: parsed.content,
                allowed_tools: parsed.allowed_tools,
                model: parsed.model,
                path,
                dir,
                origin: SkillCatalogOrigin::Filesystem,
                disable_model_invocation: parsed.disable_model_invocation,
            });
        }
    }

    discovery
}

/// Parse a `SKILL.md`: YAML frontmatter between `---` fences, then the markdown
/// body. Requires `name` and `description`; returns `None` for malformed or
/// `disable: true` skills so they are skipped during discovery.
#[must_use]
pub fn parse_skill(content: &str) -> Option<ParsedSkill> {
    parse_skill_checked(content).ok()
}

/// [`parse_skill`], saying why a file is not a skill.
///
/// # Errors
/// [`SkillParseError`]: no or unclosed frontmatter, YAML that does not
/// parse, no `name` or `description`, or `disable: true`.
pub fn parse_skill_checked(content: &str) -> Result<ParsedSkill, SkillParseError> {
    let (front, body) = split_frontmatter(content)?;
    let front = parse_frontmatter(front)?;
    if front.disable {
        return Err(SkillParseError::Disabled);
    }
    Ok(ParsedSkill {
        name: front.name.ok_or(SkillParseError::MissingName)?,
        description: front
            .description
            .ok_or(SkillParseError::MissingDescription)?,
        content: body.to_string(),
        allowed_tools: front.allowed_tools,
        model: front.model,
        disable_model_invocation: front.disable_model_invocation,
    })
}

fn split_frontmatter(content: &str) -> Result<(&str, &str), SkillParseError> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let content = content.trim_start_matches(['\r', '\n']);

    let (first_line, rest) = match content.find('\n') {
        Some(idx) => (&content[..idx], &content[idx + 1..]),
        None => (content, ""),
    };
    if first_line.trim_end_matches([' ', '\t', '\r']) != "---" {
        return Err(SkillParseError::NoFrontmatter);
    }

    let mut offset = 0;
    while offset < rest.len() {
        let line_end = rest[offset..]
            .find('\n')
            .map_or(rest.len(), |rel| offset + rel);
        let line = &rest[offset..line_end];
        if line.trim_end_matches([' ', '\t', '\r']) == "---" {
            let front = &rest[..offset];
            let body_start = if line_end < rest.len() {
                line_end + 1
            } else {
                line_end
            };
            return Ok((front, &rest[body_start..]));
        }
        if line_end == rest.len() {
            break;
        }
        offset = line_end + 1;
    }

    Err(SkillParseError::UnclosedFrontmatter)
}

fn parse_frontmatter(front: &str) -> Result<SkillFrontmatter, SkillParseError> {
    if front.trim().is_empty() {
        return Ok(SkillFrontmatter::default());
    }
    match serde_norway::from_str::<SkillFrontmatter>(front) {
        Ok(parsed) => Ok(parsed),
        Err(yaml_error) => parse_frontmatter_lenient(front)
            .ok_or_else(|| SkillParseError::Yaml(yaml_error.to_string())),
    }
}

/// Fallback parser for real-world `SKILL.md` files whose frontmatter contains
/// loose YAML in third-party fields (e.g., `argument-hint: [action] [target]`,
/// `globs: **/*.rs`) or unquoted colons in `description`.
fn parse_frontmatter_lenient(front: &str) -> Option<SkillFrontmatter> {
    let mut entries: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in front.lines() {
        if let Some(key) = parse_top_level_key(line) {
            entries.push((key, vec![line]));
        } else if let Some((_, lines)) = entries.last_mut() {
            lines.push(line);
        }
    }
    if entries.is_empty() {
        return None;
    }

    let mut out = SkillFrontmatter::default();
    for (key, lines) in entries {
        if !matches!(
            key,
            "name"
                | "description"
                | "allowed-tools"
                | "model"
                | "disable"
                | "disable-model-invocation"
        ) {
            continue;
        }
        let snippet = lines.join("\n");
        if let Ok(parsed) = serde_norway::from_str::<SkillFrontmatter>(&snippet) {
            match key {
                "name" => out.name = parsed.name,
                "description" => out.description = parsed.description,
                "allowed-tools" => out.allowed_tools = parsed.allowed_tools,
                "model" => out.model = parsed.model,
                "disable" => out.disable = parsed.disable,
                "disable-model-invocation" => {
                    out.disable_model_invocation = parsed.disable_model_invocation;
                }
                _ => {}
            }
            continue;
        }
        match key {
            // A malformed `name` entry (such as `name: [x`) stays a YAML error.
            "name" => return None,
            "description" => out.description = extract_lenient_scalar(&lines),
            "allowed-tools" => out.allowed_tools = extract_lenient_allowed_tools(&lines),
            "model" => out.model = extract_lenient_scalar(&lines),
            "disable" => {
                out.disable =
                    extract_lenient_scalar(&lines).is_some_and(|v| v.eq_ignore_ascii_case("true"));
            }
            "disable-model-invocation" => {
                out.disable_model_invocation =
                    extract_lenient_scalar(&lines).is_some_and(|v| v.eq_ignore_ascii_case("true"));
            }
            _ => {}
        }
    }
    Some(out)
}

fn parse_top_level_key(line: &str) -> Option<&str> {
    let trimmed_end = line.trim_end_matches('\r');
    if trimmed_end.is_empty() || trimmed_end.starts_with([' ', '\t', '#']) {
        return None;
    }
    let (key, after_colon) = trimmed_end.split_once(':')?;
    if key.is_empty()
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return None;
    }
    if !after_colon.is_empty() && !after_colon.starts_with([' ', '\t']) {
        return None;
    }
    Some(key)
}

fn unquote_if_wrapped(text: &str) -> &str {
    if text.len() >= 2 {
        if let Some(inner) = text
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            && !inner.contains('"')
        {
            return inner;
        }
        if let Some(inner) = text
            .strip_prefix('\'')
            .and_then(|rest| rest.strip_suffix('\''))
            && !inner.contains('\'')
        {
            return inner;
        }
    }
    text
}

fn extract_lenient_scalar(lines: &[&str]) -> Option<String> {
    let first = lines.first()?.trim_end_matches('\r');
    let (_, after_colon) = first.split_once(':')?;
    let first_val = after_colon.trim();

    let (is_literal, is_block) = match first_val {
        "|" | "|-" | "|+" => (true, true),
        ">" | ">-" | ">+" => (false, true),
        _ => (false, false),
    };

    let mut parts: Vec<&str> = Vec::new();
    if !is_block && !first_val.is_empty() {
        parts.push(first_val);
    }
    for line in lines.iter().skip(1) {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed);
        }
    }
    if parts.is_empty() {
        return None;
    }
    let joined = if is_literal {
        parts.join("\n")
    } else {
        parts.join(" ")
    };
    let cleaned = if parts.len() == 1 && !is_block {
        unquote_if_wrapped(&joined).to_owned()
    } else {
        joined
    };
    (!cleaned.is_empty()).then_some(cleaned)
}

fn extract_lenient_allowed_tools(lines: &[&str]) -> Vec<String> {
    let mut list_items = Vec::new();
    for line in lines.iter().skip(1) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('-') {
            let item = unquote_if_wrapped(rest.trim()).trim();
            if !item.is_empty() {
                list_items.push(item.to_owned());
            }
        }
    }
    if !list_items.is_empty() {
        return list_items;
    }
    let Some(scalar) = extract_lenient_scalar(lines) else {
        return Vec::new();
    };
    let raw = scalar.trim();
    let raw = raw
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(raw);
    parse_allowed_tools_str(raw)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[cfg(unix)]
    #[test]
    fn repository_skill_sources_stay_under_the_trusted_directory() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir("contained-skills");
        let root = tmp.join("project");
        let skill_root = root.join(".hya/skills");
        let internal_shared = root.join("shared-skills");
        let outside = tmp.join("outside");
        write_skill(&outside, "external", "outside the repository");
        write_skill(&skill_root, "local", "in the repository");
        write_skill(&internal_shared, "internal-link", "inside the repository");
        std::fs::create_dir_all(skill_root.join("linked")).unwrap();
        symlink(
            outside.join("external/SKILL.md"),
            skill_root.join("linked/SKILL.md"),
        )
        .unwrap();
        symlink(
            outside.join("external"),
            skill_root.join("linked-dir-outside"),
        )
        .unwrap();
        symlink(
            internal_shared.join("internal-link"),
            skill_root.join("linked-dir-inside"),
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".agents")).unwrap();
        symlink(&outside, root.join(".agents/skills")).unwrap();

        let discovery = discover_skill_dirs(&[skill_root, root.join(".agents/skills")], &[&root]);
        assert_eq!(
            discovery
                .skills
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            ["internal-link", "local"]
        );
        assert!(discovery.diagnostics.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn user_symlinks_and_precedence_dedupe_without_false_collisions() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir("user-symlinks");
        let target_store = tmp.join("store");
        let claude = tmp.join("claude-skills");
        let codex = tmp.join("codex-skills");
        let agents = tmp.join("agents-skills");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::create_dir_all(&codex).unwrap();
        std::fs::create_dir_all(&agents).unwrap();

        write_skill(&target_store, "linked-shared", "shared via symlink");
        write_skill(&target_store, "agents-only-link", "only in agents");
        write_skill(&claude, "copied-shared", "from claude");
        write_skill(&agents, "copied-shared", "from agents");

        symlink(
            target_store.join("linked-shared"),
            claude.join("linked-shared"),
        )
        .unwrap();
        symlink(
            target_store.join("linked-shared"),
            codex.join("linked-shared"),
        )
        .unwrap();
        symlink(
            target_store.join("linked-shared"),
            agents.join("linked-shared"),
        )
        .unwrap();
        // Same-root symlink alias pointing to the exact same SKILL.md should not collide.
        symlink(
            target_store.join("linked-shared"),
            claude.join("linked-shared-alias"),
        )
        .unwrap();
        symlink(
            target_store.join("agents-only-link"),
            agents.join("agents-only-link"),
        )
        .unwrap();
        // Dangling symlink is skipped without diagnostics.
        symlink(tmp.join("does-not-exist"), claude.join("dangling")).unwrap();

        // A second root symlinked to an earlier root is skipped completely.
        let claude_alias = tmp.join("claude-alias");
        symlink(&claude, &claude_alias).unwrap();

        let discovery = discover_skills_from_dirs_with_diagnostics(&[
            claude.clone(),
            claude_alias,
            codex,
            agents,
        ]);
        let names: Vec<_> = discovery
            .skills
            .iter()
            .map(|skill| (skill.name.as_str(), skill.description.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("copied-shared", "from claude"),
                ("linked-shared", "shared via symlink"),
                ("agents-only-link", "only in agents"),
            ]
        );
        assert!(
            discovery.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            discovery.diagnostics
        );
    }

    #[test]
    fn frontmatter_parsing_naming_and_model_invocation_visibility() {
        hya_bundle_prepare::install_source_preparer();
        let full = parse_skill("---\nname: reviewer\ndescription: reviews code\nallowed-tools: [read, grep]\nmodel: anthropic/claude-sonnet-4-6\nlicense: MIT\n---\nBODY TEXT\n").unwrap();
        assert_eq!(
            (
                full.name.as_str(),
                full.description.as_str(),
                full.content.as_str()
            ),
            ("reviewer", "reviews code", "BODY TEXT\n")
        );
        assert_eq!(full.allowed_tools, vec!["read", "grep"]);
        assert_eq!(full.model.as_deref(), Some("anthropic/claude-sonnet-4-6"));

        let mini = parse_skill("---\nname: mini\ndescription: tiny\n---\nbody").unwrap();
        assert!(mini.allowed_tools.is_empty() && mini.model.is_none());
        assert!(
            parse_skill("---\nname: off\ndescription: nope\ndisable: true\n---\nbody").is_none()
        );

        let manual = parse_skill("---\nname: manual\ndescription: run by hand\ndisable-model-invocation: true\n---\nbody").unwrap();
        assert!(manual.disable_model_invocation);
        let sample_skill = || SkillCatalogEntry {
            name: "visible".to_owned(),
            description: "a visible skill".to_owned(),
            content: "skill body".to_owned(),
            path: PathBuf::new(),
            dir: PathBuf::new(),
            allowed_tools: Vec::new(),
            model: None,
            origin: SkillCatalogOrigin::Embedded,
            disable_model_invocation: false,
        };
        let mut hidden = sample_skill();
        hidden.name = "manual".to_owned();
        hidden.disable_model_invocation = true;
        let shown = sample_skill();
        let section = skills_section(&[hidden.clone(), shown.clone()]).unwrap();
        assert!(section.contains(&shown.name) && !section.contains("manual"));
        assert_eq!(skills_section(&[hidden]), None);

        assert_eq!(skill_name_problem("pdf-tools-2"), None);
        assert_eq!(skill_name_problem(&"a".repeat(MAX_SKILL_NAME_CHARS)), None);
        for bad in [
            "PDF",
            "pdf_tools",
            "-pdf",
            "pdf--tools",
            &"a".repeat(MAX_SKILL_NAME_CHARS + 1),
        ] {
            assert!(skill_name_problem(bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn lenient_frontmatter_parses_real_world_third_party_skills() {
        // Claude Code skill with unquoted bracket argument-hint and comma-separated allowed-tools.
        let docker_proxy = parse_skill_checked(
            "---\nname: docker-proxy\ndescription: Manage Docker networks and Nginx Proxy Manager.\nargument-hint: [action] [target]\nallowed-tools: Bash, Read, Grep, Glob, Agent\nuser-invocable: true\n---\n# Docker Proxy\n",
        )
        .unwrap();
        assert_eq!(docker_proxy.name, "docker-proxy");
        assert_eq!(
            docker_proxy.description,
            "Manage Docker networks and Nginx Proxy Manager."
        );
        assert_eq!(
            docker_proxy.allowed_tools,
            vec!["Bash", "Read", "Grep", "Glob", "Agent"]
        );
        assert_eq!(docker_proxy.content, "# Docker Proxy\n");

        // Space-separated allowed-tools with parenthesized filter (Agent Skills spec).
        let spaced = parse_skill_checked(
            "---\nname: git-helper\ndescription: Helps with git\nallowed-tools: Bash(npm run *) Read Grep\n---\nbody",
        )
        .unwrap();
        assert_eq!(
            spaced.allowed_tools,
            vec!["Bash(npm run *)", "Read", "Grep"]
        );

        // Unquoted colons in description and unquoted globs in unknown fields.
        let loose_desc = parse_skill_checked(
            "---\nname: deploy-guide\ndescription: Use when: deploying apps (step 1: build)\nglobs: **/*.rs\nallowed-tools: [Bash(git: *), Read]\ndisable-model-invocation: \"true\"\n---\nbody",
        )
        .unwrap();
        assert_eq!(
            loose_desc.description,
            "Use when: deploying apps (step 1: build)"
        );
        assert_eq!(loose_desc.allowed_tools, vec!["Bash(git: *)", "Read"]);
        assert!(loose_desc.disable_model_invocation);

        // UTF-8 BOM, CRLF line endings, trailing spaces on fences, closing fence at EOF.
        let crlf_bom = parse_skill_checked(
            "\u{feff}---  \r\nname: win-skill\r\ndescription: Windows formatted\r\n---",
        )
        .unwrap();
        assert_eq!(crlf_bom.name, "win-skill");
        assert_eq!(crlf_bom.description, "Windows formatted");
        assert_eq!(crlf_bom.content, "");

        // Multiline folded description alongside invalid unknown field.
        let multiline = parse_skill_checked(
            "---\nname: multi\ndescription: >\n  First line\n  second line.\nargument-hint: [a] [b]\n---\nbody\n",
        )
        .unwrap();
        assert_eq!(multiline.description.trim(), "First line second line.");

        // String disable: "true" still disables the skill.
        assert_eq!(
            parse_skill_checked("---\nname: off\ndescription: nope\ndisable: \"true\"\n---\nbody"),
            Err(SkillParseError::Disabled)
        );
    }

    #[test]
    fn skill_dirs_for_orders_and_dedupes_roots() {
        let workdir = Path::new("/work");
        let dirs = skill_dirs_for(
            workdir,
            &[
                PathBuf::from("/work"),
                PathBuf::from("/root-a"),
                PathBuf::from("/root-b"),
            ],
        );
        let mut seen = HashSet::new();
        for d in &dirs {
            assert!(seen.insert(d.clone()), "duplicate directory: {d:?}");
        }
        let hya_positions: Vec<_> = dirs.iter().filter(|d| d.ends_with(".hya/skills")).collect();
        assert_eq!(
            hya_positions,
            vec![
                &PathBuf::from("/work/.hya/skills"),
                &PathBuf::from("/root-a/.hya/skills"),
                &PathBuf::from("/root-b/.hya/skills"),
            ]
        );
        let idx = |needle: &PathBuf| dirs.iter().position(|d| d == needle).unwrap();
        if let Some(config) = hya_paths::config_dir() {
            let user_idx = idx(&config.join("skills"));
            assert!(user_idx > idx(&PathBuf::from("/root-b/.hya/skills")));
            assert!(user_idx < idx(&PathBuf::from("/work/.agents/skills")));
        }
    }

    #[test]
    fn discovery_precedence_and_diagnostics() {
        let tmp = tempdir("diagnostics");
        let workdir = tmp.join("workdir");
        let root = tmp.join("root");
        std::fs::create_dir_all(workdir.join(".hya/skills")).unwrap();
        std::fs::create_dir_all(root.join(".hya/skills")).unwrap();
        write_skill(&workdir.join(".hya/skills"), "shared", "from workdir");
        write_skill(&root.join(".hya/skills"), "shared", "from root");
        write_skill(&root.join(".hya/skills"), "only-in-root", "root only");

        let skills =
            discover_skills_from_dirs(&skill_dirs_for(&workdir, std::slice::from_ref(&root)));
        assert_eq!(
            skills
                .iter()
                .find(|s| s.name == "shared")
                .unwrap()
                .description,
            "from workdir"
        );
        assert!(skills.iter().any(|s| s.name == "only-in-root"));

        let first = tmp.join("first");
        let second = tmp.join("second");
        write_skill(&first, "shared", "from first");
        write_skill(&second, "shared", "from second");
        write_skill(&second, "Bad_Name", "listed with a warning");
        write_skill(
            &second,
            "long-description",
            &"x".repeat(MAX_SKILL_DESCRIPTION_CHARS + 1),
        );
        for (dir, text) in [
            (
                "dup-a",
                "---\nname: dup\ndescription: first in root\n---\nbody",
            ),
            (
                "dup-b",
                "---\nname: dup\ndescription: second in root\n---\nbody",
            ),
            ("no-fence", "name: x\n"),
            ("unclosed", "---\nname: x\ndescription: y\n"),
            ("bad-yaml", "---\nname: [x\n---\nbody"),
            ("no-name", "---\ndescription: y\n---\nbody"),
            ("no-description", "---\nname: z\n---\nbody"),
            (
                "off",
                "---\nname: off\ndescription: y\ndisable: true\n---\nbody",
            ),
        ] {
            std::fs::create_dir_all(second.join(dir)).unwrap();
            std::fs::write(second.join(dir).join("SKILL.md"), text).unwrap();
        }
        let discovery =
            discover_skills_from_dirs_with_diagnostics(&[first.clone(), second.clone()]);
        assert_eq!(
            discovery
                .skills
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["shared", "Bad_Name", "dup", "long-description"]
        );
        let kinds: Vec<_> = discovery
            .diagnostics
            .iter()
            .map(|d| {
                (
                    d.path
                        .parent()
                        .and_then(Path::file_name)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    d.kind.as_str(),
                )
            })
            .collect();
        assert_eq!(
            kinds,
            [
                ("Bad_Name".into(), "name"),
                ("bad-yaml".into(), "invalid"),
                ("dup-b".into(), "collision"),
                ("long-description".into(), "description_length"),
                ("no-description".into(), "missing_description"),
                ("no-fence".into(), "invalid"),
                ("no-name".into(), "missing_name"),
                ("unclosed".into(), "invalid"),
            ]
        );
        assert_eq!(
            discover_skills_from_dirs(&[first, second]).len(),
            discovery.skills.len()
        );
    }

    fn tempdir(label: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hya-skill-catalog-{label}-{}-{id}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_skill(dir: &Path, name: &str, description: &str) {
        let skill_dir = dir.join(name);
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\nbody"),
        )
        .unwrap();
    }
}
