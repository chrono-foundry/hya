use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::tool::path::{absolutize, normalize};
use crate::tool::permission_batch::{ShellCommand, Subject, Target};
use crate::tool::project_scope::{Unresolved, resolve_path};

use super::{
    Action, Invocation, InvocationDecision, Mode, PermissionModel, Resource, glob_match,
    grant_directory,
};
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Whether a project's local configuration may be loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectTrust {
    /// Refuse to open the project.
    None,
    /// Open without project-local configuration or skills.
    Limited,
    /// Load project-local configuration and skills.
    All,
}

impl ProjectTrust {
    /// Parse the lowercase configuration label.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "limited" => Some(Self::Limited),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    /// Lowercase configuration label.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Limited => "limited",
            Self::All => "all",
        }
    }
}

impl std::fmt::Display for ProjectTrust {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A recorded trust decision, or an undecided project that needs user input.
pub type ProjectTrustStatus = Option<ProjectTrust>;

/// User-authored lists of Claude Code-style permission rules.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionRuleSpec {
    /// Fallback mode after configured rules.
    pub default_mode: PermissionModel,
    /// Let bypass ignore explicit deny entries.
    pub bypass_ignores_deny: bool,
    /// Denials evaluated first.
    pub deny: Vec<String>,
    /// Prompts evaluated before allows.
    pub ask: Vec<String>,
    /// Grants evaluated before the fallback mode.
    pub allow: Vec<String>,
    /// Absolute directories trusted for external-directory checks.
    pub additional_directories: Vec<PathBuf>,
    /// Effective trust of the bound Project roots.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_trust: Option<ProjectTrust>,
}

/// An invalid entry in a permission policy.
#[derive(Debug, thiserror::Error)]
pub enum PermissionRuleError {
    /// A rule has invalid syntax or a selector unsupported by its tool.
    #[error("invalid permission rule {0:?}: {1}")]
    Syntax(String, &'static str),
    /// A Bash regex failed to compile.
    #[error("invalid Bash regex in {0:?}: {1}")]
    Regex(String, #[source] regex::Error),
    /// Additional directories must be absolute and resolvable.
    #[error("invalid additional directory {0:?}: {1}")]
    Directory(PathBuf, #[source] std::io::Error),
}

#[derive(Clone, Debug)]
enum Pattern {
    Any,
    Glob(Glob),
    Regex(Regex),
    Domain(String),
    Directory {
        raw: PathBuf,
        lexical: PathBuf,
        canonical: Option<PathBuf>,
    },
}

#[derive(Clone, Debug)]
struct Glob {
    pattern: String,
    prefix_len: usize,
    absolute: bool,
    argument_prefix: Option<Box<Glob>>,
    tab_arguments: Option<Box<Glob>>,
}

impl Glob {
    fn new(pattern: &str, action: &Action) -> Self {
        let pattern = if is_file_action(action) {
            pattern.trim_start_matches("./")
        } else {
            pattern
        };
        let mut glob = Self::plain(pattern);
        if *action == Action::Bash
            && let Some(prefix) = pattern.strip_suffix(" *")
        {
            glob.argument_prefix = Some(Box::new(Self::plain(prefix)));
            glob.tab_arguments = Some(Box::new(Self::plain(&format!("{prefix}\t*"))));
        }
        glob
    }

    fn plain(pattern: &str) -> Self {
        Self {
            pattern: pattern.to_owned(),
            prefix_len: pattern.find('*').unwrap_or(pattern.len()),
            absolute: Path::new(pattern).is_absolute(),
            argument_prefix: None,
            tab_arguments: None,
        }
    }

    fn is_exact(&self) -> bool {
        self.prefix_len == self.pattern.len()
    }

    fn matches(&self, target: &str) -> bool {
        if self.is_exact() {
            self.pattern == target
        } else {
            target.starts_with(&self.pattern[..self.prefix_len])
                && glob_match(&self.pattern[self.prefix_len..], &target[self.prefix_len..])
        }
    }

    fn matches_command(&self, command: &str) -> bool {
        self.matches(command)
            || self
                .argument_prefix
                .as_ref()
                .is_some_and(|prefix| prefix.matches(command))
            || self
                .tab_arguments
                .as_ref()
                .is_some_and(|glob| glob.matches(command))
    }
}

/// Compiled Claude Code-style rule for a single tool or operation.
#[derive(Clone, Debug)]
pub struct ParsedRule {
    selector: Arc<str>,
    action: Action,
    pattern: Pattern,
}

impl ParsedRule {
    /// Parse a bare tool name or a `Tool(pattern)` rule.
    ///
    /// # Errors
    /// Returns an error for malformed syntax, invalid Bash regexes, or invalid directories.
    pub fn parse(rule: &str) -> Result<Self, PermissionRuleError> {
        let rule = rule.trim();
        let invalid = |reason| PermissionRuleError::Syntax(rule.to_owned(), reason);
        let (name, selector) = match rule.split_once('(') {
            Some((name, tail)) => {
                let selector = tail
                    .strip_suffix(')')
                    .map(str::trim)
                    .filter(|selector| !selector.is_empty())
                    .ok_or_else(|| {
                        invalid("expected a nonempty pattern and closing parenthesis")
                    })?;
                (name.trim(), Some(selector))
            }
            None => (rule, None),
        };
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.*".contains(&byte))
            || (name.contains('*') && !name.starts_with("mcp__"))
        {
            return Err(invalid("invalid tool name"));
        }

        let name_lower = name.to_ascii_lowercase();
        let action = match name_lower.as_str() {
            "bash" => Action::Bash,
            "read" => Action::Read,
            "edit" => Action::Edit,
            "write" => Action::custom("write"),
            "webfetch" => Action::WebFetch,
            "websearch" => Action::WebSearch,
            "mcp" => Action::Mcp,
            "skill" => Action::Skill,
            "externaldir" => Action::ExternalDirectory,
            "tool" => Action::Tool,
            _ if name.starts_with("mcp__") => {
                if selector.is_some() {
                    return Err(invalid("use Mcp(pattern) for an MCP selector"));
                }
                return Ok(Self {
                    selector: Arc::from(rule),
                    action: Action::Mcp,
                    pattern: Pattern::Glob(Glob::plain(name)),
                });
            }
            _ => {
                if selector.is_some() {
                    return Err(invalid("use Tool(pattern) for custom tool names"));
                }
                return Ok(Self {
                    selector: Arc::from(rule),
                    action: Action::Tool,
                    pattern: Pattern::Glob(Glob::plain(name)),
                });
            }
        };
        let pattern = match (&action, selector) {
            (Action::ExternalDirectory, Some(path))
                if clean_absolute(Path::new(path)) && !path.contains('*') =>
            {
                let path = Path::new(path);
                Pattern::Directory {
                    raw: path.to_owned(),
                    lexical: normalize(path),
                    canonical: resolve_path(path).ok(),
                }
            }
            (Action::ExternalDirectory, _) => {
                return Err(invalid("expected an exact absolute directory"));
            }
            (_, None) => Pattern::Any,
            (Action::Bash, Some(regex)) if regex.starts_with("re:") => Pattern::Regex(
                Regex::new(&regex[3..])
                    .map_err(|error| PermissionRuleError::Regex(rule.to_owned(), error))?,
            ),
            (Action::WebFetch, Some(domain)) if domain.starts_with("domain:") => {
                let domain = &domain[7..];
                let host = domain.strip_prefix("*.").unwrap_or(domain);
                if !dns_name(host) {
                    return Err(invalid("expected a DNS host or *.host after domain:"));
                }
                Pattern::Domain(domain.to_ascii_lowercase())
            }
            (Action::Mcp, Some(pattern)) => Pattern::Glob(Glob::plain(&normalize_mcp(pattern))),
            (_, Some(pattern)) => Pattern::Glob(Glob::new(pattern, &action)),
        };
        Ok(Self {
            selector: Arc::from(rule),
            action,
            pattern,
        })
    }

    /// Check whether a rule matches a resource or any of its resolved forms.
    ///
    /// For Bash this tests the full command and each shell unit. Compound
    /// allows are evaluated across all configured rules by [`PermissionPolicy`].
    #[must_use]
    pub fn matches(&self, action: &Action, resource: &Resource, workdir: Option<&Path>) -> bool {
        let subject = Subject::new(action.clone(), resource, workdir);
        if let Pattern::Directory { raw, lexical, .. } = &self.pattern {
            let current = Self {
                selector: self.selector.clone(),
                action: self.action.clone(),
                pattern: Pattern::Directory {
                    raw: raw.clone(),
                    lexical: lexical.clone(),
                    canonical: canonical_path(raw),
                },
            };
            return current.matches_subject(&subject);
        }
        self.matches_subject(&subject)
    }

    fn covers(&self, action: &Action) -> bool {
        &self.action == action
            || (self.action == Action::Read && *action == Action::Grep)
            || (self.action == Action::Edit && action.as_str() == "write")
    }

    fn matches_subject(&self, subject: &Subject) -> bool {
        self.covers(&subject.action) && self.matches_target(&subject.target)
    }

    fn matches_target(&self, target: &Target) -> bool {
        if let Target::Shell(shell) = target {
            return shell.targets().any(|unit| self.matches_command(unit));
        }
        match (&self.pattern, target) {
            (Pattern::Any, _) => true,
            (
                Pattern::Glob(glob),
                Target::Paths {
                    spellings: paths, ..
                },
            ) => paths
                .iter()
                .any(|(absolute, path)| *absolute == glob.absolute && glob.matches(path)),
            (Pattern::Glob(glob), Target::Text(target)) => glob.matches(target),
            (Pattern::Glob(glob), Target::Url { raw, .. }) => glob.matches(raw),
            (
                Pattern::Domain(domain),
                Target::Url {
                    host: Some(host), ..
                },
            ) => {
                if let Some(suffix) = domain.strip_prefix("*.") {
                    host.strip_suffix(suffix)
                        .is_some_and(|prefix| prefix.ends_with('.'))
                } else {
                    host == domain
                }
            }
            (
                Pattern::Directory {
                    lexical, canonical, ..
                },
                Target::Directory {
                    lexical: target,
                    canonical: resolved,
                },
            ) => {
                target.is_absolute()
                    && (target.starts_with(lexical)
                        || canonical
                            .as_ref()
                            .zip(resolved.as_ref())
                            .is_some_and(|(rule, target)| target.starts_with(rule)))
            }
            _ => false,
        }
    }

    fn matches_command(&self, command: &str) -> bool {
        self.action == Action::Bash
            && match &self.pattern {
                Pattern::Any => true,
                Pattern::Glob(glob) => glob.matches_command(command),
                Pattern::Regex(regex) => regex.is_match(command),
                _ => false,
            }
    }

    fn explicitly_allows_command(&self, command: &str) -> bool {
        self.action == Action::Bash
            && match &self.pattern {
                Pattern::Glob(glob) => glob.is_exact() && glob.pattern == command,
                Pattern::Regex(regex) => regex.is_match(command),
                _ => false,
            }
    }
}

type PathResolver<'a> = dyn FnMut(&Path) -> Result<PathBuf, Unresolved> + 'a;

fn resolve_once(
    paths: &mut HashMap<OsString, Result<PathBuf, Unresolved>>,
    path: &Path,
    canonical: &dyn Fn(&Path) -> Result<PathBuf, Unresolved>,
) -> Result<PathBuf, Unresolved> {
    if let Some(resolved) = paths.get(path.as_os_str()) {
        return resolved.clone();
    }
    let resolved = canonical(path);
    paths.insert(path.as_os_str().to_owned(), resolved.clone());
    resolved
}

fn canonical_path(path: &Path) -> Option<PathBuf> {
    resolve_path(path).ok()
}

impl Subject {
    fn new(action: Action, resource: &Resource, workdir: Option<&Path>) -> Self {
        Self::resolve(action, resource, workdir, &mut resolve_path)
    }

    fn resolve(
        action: Action,
        resource: &Resource,
        workdir: Option<&Path>,
        resolve: &mut PathResolver<'_>,
    ) -> Self {
        let target = match (&action, resource) {
            (Action::Bash, Resource::Command(command)) => Target::Shell(ShellCommand::new(command)),
            (_, Resource::Path(path)) if is_file_action(&action) => {
                path_candidates(Path::new(path), workdir, resolve)
            }
            (Action::ExternalDirectory, _) => {
                let path = PathBuf::from(grant_directory(&resource.pattern()));
                Target::Directory {
                    lexical: normalize(&path),
                    canonical: path.is_absolute().then(|| resolve(&path).ok()).flatten(),
                }
            }
            (Action::Mcp, _) => Target::Text(normalize_mcp(&resource.pattern())),
            (Action::WebFetch, _) => {
                let raw = resource.pattern();
                let host = http_host(&raw).map(str::to_ascii_lowercase);
                Target::Url { raw, host }
            }
            // A grep query is not a file path.
            _ if is_file_action(&action) => Target::Unspecified,
            _ => Target::Text(resource.pattern()),
        };
        Self { action, target }
    }
}

fn is_file_action(action: &Action) -> bool {
    matches!(
        action,
        Action::Read | Action::Grep | Action::Glob | Action::Edit
    ) || action.as_str() == "write"
}

fn clean_absolute(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|part| part == Component::ParentDir)
}

fn path_candidates(path: &Path, workdir: Option<&Path>, resolve: &mut PathResolver<'_>) -> Target {
    let base = workdir.map(|path| {
        if path.is_absolute() {
            std::borrow::Cow::Borrowed(path)
        } else {
            std::borrow::Cow::Owned(absolutize(path))
        }
    });
    let absolute = match &base {
        Some(base) => base.join(path),
        None => absolutize(path),
    };
    let mut canonical = resolve(&absolute);
    if let Some(base) = &base
        && path.file_name() == Some(path.as_os_str())
        && canonical.as_deref().ok().map(Path::as_os_str) == Some(absolute.as_os_str())
        && resolve(base).as_deref().ok().map(Path::as_os_str) == Some(base.as_os_str())
    {
        return Target::Paths {
            spellings: vec![
                (false, path.to_string_lossy().into_owned()),
                (
                    true,
                    absolute
                        .into_os_string()
                        .into_string()
                        .unwrap_or_else(|raw| raw.to_string_lossy().into_owned()),
                ),
            ],
            canonical,
        };
    }
    let lexical = normalize(&absolute);
    let mut spellings = Vec::with_capacity(4);
    let mut push = |path: &Path| {
        let candidate = (path.is_absolute(), path.to_string_lossy());
        if !spellings
            .iter()
            .any(|(absolute, text)| *absolute == candidate.0 && text == candidate.1.as_ref())
        {
            spellings.push((candidate.0, candidate.1.into_owned()));
        }
    };
    if let Some(base) = &base {
        let relative = if clean_absolute(base) {
            lexical.strip_prefix(base.as_ref())
        } else {
            lexical.strip_prefix(normalize(base))
        };
        if let Ok(relative) = relative {
            push(relative);
        }
    } else if path.is_relative() {
        push(&normalize(path));
    }
    push(&lexical);
    // Check the raw spelling and the lexical spelling used by file tools.
    if lexical != absolute {
        if let Ok(raw) = &canonical {
            if let Some(base) = &base
                && let Ok(base) = resolve(base)
                && let Ok(relative) = raw.strip_prefix(base)
            {
                push(relative);
            }
            push(raw);
        }
        canonical = resolve(&lexical);
    }
    if let Ok(canonical_path) = &canonical {
        let canonical_base = match base {
            Some(base) => resolve(&base).ok(),
            None if path.is_relative() => std::env::current_dir().ok(),
            None => None,
        };
        if let Some(base) = canonical_base
            && let Ok(relative) = canonical_path.strip_prefix(base)
        {
            push(relative);
        }
        push(canonical_path);
    }
    Target::Paths {
        spellings,
        canonical,
    }
}

mod batch;
mod snapshot;

const MAX_SHELL_PARSE_DEPTH: usize = 32;

impl ShellCommand {
    fn new(command: &str) -> Self {
        let full = command.trim();
        let mut units = Vec::new();
        let mut inner_units = Vec::new();
        let mut requires_explicit_allow = false;
        parse_shell_fragment(
            full,
            0,
            &mut units,
            &mut inner_units,
            &mut requires_explicit_allow,
            true,
        );
        Self {
            full: full.to_owned(),
            units,
            inner_units,
            requires_explicit_allow,
        }
    }

    fn targets(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.full.as_str())
            .chain(self.units.iter().map(String::as_str))
            .chain(self.inner_units.iter().map(String::as_str))
    }

    fn is_compound(&self) -> bool {
        self.requires_explicit_allow || self.units.len() > 1 || !self.inner_units.is_empty()
    }

    fn allowed_by(&self, rules: &[ParsedRule]) -> bool {
        rules
            .iter()
            .any(|rule| rule.explicitly_allows_command(&self.full))
            || (!self.requires_explicit_allow
                && !self.units.is_empty()
                && self
                    .units
                    .iter()
                    .all(|unit| rules.iter().any(|rule| rule.matches_command(unit))))
    }
}

fn parse_shell_fragment(
    input: &str,
    depth: usize,
    units: &mut Vec<String>,
    inner_units: &mut Vec<String>,
    requires_explicit_allow: &mut bool,
    collect_top_units: bool,
) {
    let full = input.trim();
    if full.is_empty() {
        return;
    }
    if depth >= MAX_SHELL_PARSE_DEPTH {
        *requires_explicit_allow = true;
        record_shell_unit(full, units, inner_units, collect_top_units);
        return;
    }
    let bytes = full.as_bytes();
    let mut start = 0;
    let mut index = 0;
    let mut quote = None;
    let mut word_start = true;
    while let Some(&byte) = bytes.get(index) {
        let next = bytes.get(index + 1).copied();
        if byte == b'\\'
            && quote != Some(b'\'')
            && (quote != Some(b'"') || matches!(next, Some(b'"' | b'\\' | b'$' | b'\x60' | b'\n')))
        {
            *requires_explicit_allow |= next.is_none() || next == Some(b'\n');
            index += if next.is_some() { 2 } else { 1 };
            word_start = false;
            continue;
        }
        if let Some(active) = quote {
            if byte == if active == b'$' { b'\'' } else { active } {
                quote = None;
                index += 1;
            } else if active == b'"' && byte == b'$' && next == Some(b'(') {
                *requires_explicit_allow = true;
                let (inner, after) = find_matching_paren(full, index + 2, depth + 1);
                parse_shell_fragment(
                    inner,
                    depth + 1,
                    units,
                    inner_units,
                    requires_explicit_allow,
                    false,
                );
                index = after;
            } else if active == b'"' && byte == b'\x60' {
                *requires_explicit_allow = true;
                let (inner, after) = find_matching_backtick(full, index + 1);
                parse_shell_fragment(
                    inner,
                    depth + 1,
                    units,
                    inner_units,
                    requires_explicit_allow,
                    false,
                );
                index = after;
            } else {
                index += 1;
            }
            continue;
        }

        match (byte, next) {
            (b'$', Some(b'\'')) => {
                // ANSI-C quoting can change the spelling of a command.
                quote = Some(b'$');
                *requires_explicit_allow = true;
                index += 2;
                word_start = false;
                continue;
            }
            (b'\'' | b'"', _) => {
                quote = Some(byte);
                index += 1;
                word_start = false;
                continue;
            }
            (b'#', _) if word_start => {
                record_shell_unit(&full[start..index], units, inner_units, collect_top_units);
                index += bytes[index..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .unwrap_or(bytes.len() - index);
                start = index;
                word_start = true;
                continue;
            }
            (b'$' | b'<' | b'>', Some(b'(')) => {
                *requires_explicit_allow = true;
                let (inner, after) = find_matching_paren(full, index + 2, depth + 1);
                parse_shell_fragment(
                    inner,
                    depth + 1,
                    units,
                    inner_units,
                    requires_explicit_allow,
                    false,
                );
                index = after;
                word_start = false;
                continue;
            }
            (b'(', _) => {
                *requires_explicit_allow = true;
                let (inner, after) = find_matching_paren(full, index + 1, depth + 1);
                parse_shell_fragment(
                    inner,
                    depth + 1,
                    units,
                    inner_units,
                    requires_explicit_allow,
                    false,
                );
                index = after;
                word_start = false;
                continue;
            }
            (b'\x60', _) => {
                *requires_explicit_allow = true;
                let (inner, after) = find_matching_backtick(full, index + 1);
                parse_shell_fragment(
                    inner,
                    depth + 1,
                    units,
                    inner_units,
                    requires_explicit_allow,
                    false,
                );
                index = after;
                word_start = false;
                continue;
            }
            (b'{', _) if full[start..index].trim().is_empty() => {
                *requires_explicit_allow = true;
                let (inner, after) = find_matching_brace(full, index + 1, depth + 1);
                parse_shell_fragment(
                    inner,
                    depth + 1,
                    units,
                    inner_units,
                    requires_explicit_allow,
                    false,
                );
                index = after;
                word_start = false;
                continue;
            }
            (b'&', Some(b'>')) => {
                *requires_explicit_allow = true;
                index += 2;
                word_start = false;
                continue;
            }
            (b'>' | b'<' | b')', _) => {
                *requires_explicit_allow = true;
                index += 1;
                word_start = false;
                continue;
            }
            (b'&' | b'|' | b';' | b'\n', _) => {
                record_shell_unit(&full[start..index], units, inner_units, collect_top_units);
                start = index + 1;
                word_start = true;
                index += 1;
                continue;
            }
            _ => {}
        }
        word_start = matches!(byte, b' ' | b'\t');
        index += 1;
    }
    record_shell_unit(&full[start..], units, inner_units, collect_top_units);
    if quote.is_some() {
        *requires_explicit_allow = true;
    }
}

fn find_matching_paren(full: &str, open_after: usize, depth: usize) -> (&str, usize) {
    if depth > MAX_SHELL_PARSE_DEPTH {
        return (&full[open_after..], full.len());
    }
    let bytes = full.as_bytes();
    let mut index = open_after;
    let mut nesting = 1usize;
    let mut quote = None;
    let mut word_start = true;
    while let Some(&byte) = bytes.get(index) {
        let next = bytes.get(index + 1).copied();
        if byte == b'\\'
            && quote != Some(b'\'')
            && (quote != Some(b'"') || matches!(next, Some(b'"' | b'\\' | b'$' | b'\x60' | b'\n')))
        {
            index += if next.is_some() { 2 } else { 1 };
            word_start = false;
            continue;
        }
        if let Some(active) = quote {
            if byte == if active == b'$' { b'\'' } else { active } {
                quote = None;
                index += 1;
            } else if active == b'"' && byte == b'$' && next == Some(b'(') {
                let (_, after) = find_matching_paren(full, index + 2, depth + 1);
                index = after;
            } else if active == b'"' && byte == b'\x60' {
                let (_, after) = find_matching_backtick(full, index + 1);
                index = after;
            } else {
                index += 1;
            }
            continue;
        }
        match (byte, next) {
            (b'$', Some(b'\'')) => {
                quote = Some(b'$');
                index += 2;
                word_start = false;
            }
            (b'\'' | b'"', _) => {
                quote = Some(byte);
                index += 1;
                word_start = false;
            }
            (b'\x60', _) => {
                let (_, after) = find_matching_backtick(full, index + 1);
                index = after;
                word_start = false;
            }
            (b'#', _) if word_start => {
                index += bytes[index..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .unwrap_or(bytes.len() - index);
                word_start = true;
            }
            (b'(', _) => {
                nesting += 1;
                index += 1;
                word_start = true;
            }
            (b')', _) => {
                nesting -= 1;
                if nesting == 0 {
                    return (&full[open_after..index], index + 1);
                }
                index += 1;
                word_start = false;
            }
            _ => {
                word_start = matches!(byte, b' ' | b'\t' | b';' | b'&' | b'|' | b'\n');
                index += 1;
            }
        }
    }
    (&full[open_after..], full.len())
}

fn find_matching_brace(full: &str, open_after: usize, depth: usize) -> (&str, usize) {
    if depth > MAX_SHELL_PARSE_DEPTH {
        return (&full[open_after..], full.len());
    }
    let bytes = full.as_bytes();
    let mut index = open_after;
    let mut nesting = 1usize;
    let mut quote = None;
    let mut word_start = true;
    while let Some(&byte) = bytes.get(index) {
        let next = bytes.get(index + 1).copied();
        if byte == b'\\'
            && quote != Some(b'\'')
            && (quote != Some(b'"') || matches!(next, Some(b'"' | b'\\' | b'$' | b'\x60' | b'\n')))
        {
            index += if next.is_some() { 2 } else { 1 };
            word_start = false;
            continue;
        }
        if let Some(active) = quote {
            if byte == if active == b'$' { b'\'' } else { active } {
                quote = None;
                index += 1;
            } else if active == b'"' && byte == b'$' && next == Some(b'(') {
                let (_, after) = find_matching_paren(full, index + 2, depth + 1);
                index = after;
            } else if active == b'"' && byte == b'\x60' {
                let (_, after) = find_matching_backtick(full, index + 1);
                index = after;
            } else {
                index += 1;
            }
            continue;
        }
        match (byte, next) {
            (b'$', Some(b'\'')) => {
                quote = Some(b'$');
                index += 2;
                word_start = false;
            }
            (b'\'' | b'"', _) => {
                quote = Some(byte);
                index += 1;
                word_start = false;
            }
            (b'\x60', _) => {
                let (_, after) = find_matching_backtick(full, index + 1);
                index = after;
                word_start = false;
            }
            (b'#', _) if word_start => {
                index += bytes[index..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .unwrap_or(bytes.len() - index);
                word_start = true;
            }
            (b'{', _) => {
                nesting += 1;
                index += 1;
                word_start = true;
            }
            (b'}', _) => {
                nesting -= 1;
                if nesting == 0 {
                    return (&full[open_after..index], index + 1);
                }
                index += 1;
                word_start = false;
            }
            _ => {
                word_start = matches!(byte, b' ' | b'\t' | b';' | b'&' | b'|' | b'\n');
                index += 1;
            }
        }
    }
    (&full[open_after..], full.len())
}

fn find_matching_backtick(full: &str, open_after: usize) -> (&str, usize) {
    let bytes = full.as_bytes();
    let mut index = open_after;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'\\' {
            index += if bytes.get(index + 1).is_some() { 2 } else { 1 };
            continue;
        }
        if byte == b'\x60' {
            return (&full[open_after..index], index + 1);
        }
        index += 1;
    }
    (&full[open_after..], full.len())
}

fn record_shell_unit(
    unit: &str,
    units: &mut Vec<String>,
    inner_units: &mut Vec<String>,
    collect_top_units: bool,
) {
    let unit = unit.trim();
    if unit.is_empty() {
        return;
    }
    if collect_top_units {
        units.push(unit.to_owned());
    } else {
        inner_units.push(unit.to_owned());
    }
    if let Some(stripped) = strip_leading_env_assignments(unit) {
        inner_units.push(stripped.to_owned());
    }
}

fn strip_leading_env_assignments(unit: &str) -> Option<&str> {
    let bytes = unit.as_bytes();
    let mut index = 0;
    let mut stripped_any = false;
    loop {
        while matches!(bytes.get(index), Some(b' ' | b'\t')) {
            index += 1;
        }
        let word_start = index;
        let Some(&first) = bytes.get(index) else {
            break;
        };
        if !(first.is_ascii_alphabetic() || first == b'_') {
            break;
        }
        let mut name_end = index + 1;
        while let Some(&b) = bytes.get(name_end) {
            if b.is_ascii_alphanumeric() || b == b'_' {
                name_end += 1;
            } else {
                break;
            }
        }
        let eq_end = match (bytes.get(name_end), bytes.get(name_end + 1)) {
            (Some(b'='), _) => name_end + 1,
            (Some(b'+'), Some(b'=')) => name_end + 2,
            _ => break,
        };
        let mut i = eq_end;
        let mut quote = None;
        while let Some(&b) = bytes.get(i) {
            let next = bytes.get(i + 1).copied();
            if b == b'\\'
                && quote != Some(b'\'')
                && (quote != Some(b'"')
                    || matches!(next, Some(b'"' | b'\\' | b'$' | b'\x60' | b'\n')))
            {
                i += if next.is_some() { 2 } else { 1 };
                continue;
            }
            if let Some(active) = quote {
                if b == if active == b'$' { b'\'' } else { active } {
                    quote = None;
                    i += 1;
                } else if active == b'"' && b == b'$' && next == Some(b'(') {
                    let (_, after) = find_matching_paren(unit, i + 2, 0);
                    i = after;
                } else if active == b'"' && b == b'\x60' {
                    let (_, after) = find_matching_backtick(unit, i + 1);
                    i = after;
                } else {
                    i += 1;
                }
                continue;
            }
            match (b, next) {
                (b' ' | b'\t', _) => break,
                (b'$', Some(b'\'')) => {
                    quote = Some(b'$');
                    i += 2;
                }
                (b'\'' | b'"', _) => {
                    quote = Some(b);
                    i += 1;
                }
                (b'$', Some(b'(')) => {
                    let (_, after) = find_matching_paren(unit, i + 2, 0);
                    i = after;
                }
                (b'\x60', _) => {
                    let (_, after) = find_matching_backtick(unit, i + 1);
                    i = after;
                }
                _ => i += 1,
            }
        }
        if i == word_start {
            break;
        }
        stripped_any = true;
        index = i;
    }
    if !stripped_any {
        return None;
    }
    let rest = unit[index..].trim();
    (!rest.is_empty()).then_some(rest)
}

fn dns_name(host: &str) -> bool {
    host.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

fn http_host(url: &str) -> Option<&str> {
    let (scheme, tail) = url.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        || url.contains('\\')
        || url.bytes().any(|byte| byte.is_ascii_control())
    {
        return None;
    }
    let authority = tail.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let host = match host_port.split_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok() => host,
        Some(_) => return None,
        None => host_port,
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    dns_name(host).then_some(host)
}

fn normalize_mcp(name: &str) -> String {
    if name == "*" || name.starts_with("mcp__") {
        return name.to_owned();
    }
    format!("mcp__{}", name.replace(':', "__"))
}

/// Convert an action and grant pattern into a TOML-compatible permission rule.
#[must_use]
pub fn format_rule_for_grant(action: Action, pattern: &str) -> String {
    let name = match action {
        Action::Bash => "Bash",
        Action::Read | Action::Grep => "Read",
        Action::Edit => "Edit",
        Action::WebFetch => "WebFetch",
        Action::WebSearch => "WebSearch",
        Action::Skill => "Skill",
        Action::Mcp if pattern != "*" => return normalize_mcp(pattern),
        Action::Mcp => "Mcp",
        Action::ExternalDirectory => return format!("ExternalDir({})", grant_directory(pattern)),
        Action::Tool => "Tool",
        _ if action.as_str() == "write" => "Write",
        _ => return format!("Tool({})", action.as_str()),
    };
    format!("{name}({pattern})")
}

#[derive(Clone, Debug, Default)]
struct RuleTier(HashMap<Action, Vec<ParsedRule>>);

impl RuleTier {
    fn compile(selectors: &[String]) -> Result<Self, PermissionRuleError> {
        let mut tier = Self::default();
        for selector in selectors {
            let rule = ParsedRule::parse(selector)?;
            tier.0.entry(rule.action.clone()).or_default().push(rule);
        }
        Ok(tier)
    }

    fn for_action(&self, action: &Action) -> &[ParsedRule] {
        self.0.get(action).map_or(&[], Vec::as_slice)
    }

    fn matches(&self, subjects: &[Subject]) -> bool {
        self.matching(subjects).is_some()
    }

    fn matching(&self, subjects: &[Subject]) -> Option<&ParsedRule> {
        subjects.iter().find_map(|subject| {
            let aliased = match &subject.action {
                Action::Grep | Action::Glob => self.for_action(&Action::Read),
                action if action.as_str() == "write" => self.for_action(&Action::Edit),
                _ => &[],
            };
            self.for_action(&subject.action)
                .iter()
                .chain(aliased)
                .find(|rule| rule.matches_target(&subject.target))
        })
    }
}

/// Compiled policy for one project or the user default scope.
#[derive(Clone, Debug)]
pub struct PermissionPolicy {
    pub(super) spec: PermissionRuleSpec,
    deny: RuleTier,
    ask: RuleTier,
    allow: RuleTier,
    pub(super) additional_directories: Vec<PathBuf>,
}

impl PermissionPolicy {
    /// Compile all rules and canonicalize externally authorized directories.
    ///
    /// # Errors
    /// Returns the first invalid rule or additional directory.
    pub fn compile(spec: PermissionRuleSpec) -> Result<Self, PermissionRuleError> {
        let additional_directories = spec
            .additional_directories
            .iter()
            .map(|path| {
                if !path.is_absolute() {
                    return Err(PermissionRuleError::Directory(
                        path.clone(),
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "expected an absolute path",
                        ),
                    ));
                }
                path.canonicalize()
                    .map_err(|error| PermissionRuleError::Directory(path.clone(), error))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::compile_with_directories(spec, additional_directories)
    }

    fn compile_with_directories(
        spec: PermissionRuleSpec,
        additional_directories: Vec<PathBuf>,
    ) -> Result<Self, PermissionRuleError> {
        let deny = RuleTier::compile(&spec.deny)?;
        let ask = RuleTier::compile(&spec.ask)?;
        let allow = RuleTier::compile(&spec.allow)?;
        Ok(Self {
            spec,
            deny,
            ask,
            allow,
            additional_directories,
        })
    }

    /// Configured fallback mode.
    #[must_use]
    pub fn default_mode(&self) -> PermissionModel {
        self.spec.default_mode
    }

    fn decision(&self, model: PermissionModel, subjects: &[Subject]) -> Option<Mode> {
        self.decision_with_rules(model, subjects, |_, _| {})
    }

    fn decision_with_rules(
        &self,
        model: PermissionModel,
        subjects: &[Subject],
        mut matched: impl FnMut(&str, &str),
    ) -> Option<Mode> {
        if model == PermissionModel::Danger {
            return Some(Mode::Allow);
        }
        // Compare every spelling at each tier before considering mode fallback.
        if !(model == PermissionModel::Bypass && self.spec.bypass_ignores_deny)
            && let Some(rule) = self.deny.matching(subjects)
        {
            matched("deny", &rule.selector);
            return Some(Mode::Deny);
        }
        if let Some(rule) = self.ask.matching(subjects) {
            matched("ask", &rule.selector);
            return Some(model.resolve_ask());
        }
        let compound = || {
            subjects.iter().filter_map(|subject| match &subject.target {
                Target::Shell(shell) if shell.is_compound() => Some(shell),
                _ => None,
            })
        };
        let rules = self.allow.for_action(&Action::Bash);
        let mut commands = compound().peekable();
        if commands.peek().is_some() {
            if !commands.all(|shell| shell.allowed_by(rules)) {
                return None;
            }
            for shell in compound() {
                if let Some(rule) = rules
                    .iter()
                    .find(|rule| rule.explicitly_allows_command(&shell.full))
                {
                    matched("allow", &rule.selector);
                } else {
                    for unit in &shell.units {
                        if let Some(rule) = rules.iter().find(|rule| rule.matches_command(unit)) {
                            matched("allow", &rule.selector);
                        }
                    }
                }
            }
            Some(Mode::Allow)
        } else {
            let rule = self.allow.matching(subjects)?;
            matched("allow", &rule.selector);
            Some(Mode::Allow)
        }
    }

    fn live_decision(&self, model: PermissionModel, subjects: &[Subject]) -> Option<Mode> {
        if subjects
            .iter()
            .any(|subject| matches!(subject.target, Target::Directory { .. }))
            && let Some(policy) = snapshot::refresh_selectors(self, &mut resolve_path)
        {
            return policy.decision(model, subjects);
        }
        self.decision(model, subjects)
    }

    pub(super) fn resource_rule(
        &self,
        model: PermissionModel,
        action: &Action,
        resource: &Resource,
        workdir: Option<&Path>,
    ) -> Option<Mode> {
        self.live_decision(model, &[Subject::new(action.clone(), resource, workdir)])
    }

    pub(super) fn resource_fallback(
        &self,
        model: PermissionModel,
        action: &Action,
        resource: &Resource,
    ) -> Mode {
        if *action == Action::ExternalDirectory
            && let Resource::Path(target) = resource
            && let path = Path::new(grant_directory(target))
            && clean_absolute(path)
            && resolve_path(path).is_ok_and(|resolved| {
                self.spec
                    .additional_directories
                    .iter()
                    .filter_map(|dir| canonical_path(dir))
                    .any(|dir| resolved.starts_with(dir))
            })
        {
            return Mode::Allow;
        }
        model.fallback(
            *action == Action::Read || *action == Action::Grep || *action == Action::Glob,
            *action == Action::Edit || action.as_str() == "write",
        )
    }

    /// Evaluate a resource. File checks rely on the caller's separate workspace boundary check.
    #[must_use]
    pub fn evaluate_resource(
        &self,
        action: &Action,
        resource: &Resource,
        workdir: Option<&Path>,
    ) -> Mode {
        let model = self.default_mode();
        self.resource_rule(model, action, resource, workdir)
            .unwrap_or_else(|| self.resource_fallback(model, action, resource))
    }

    /// Evaluate the invocation's tool name, classification, and any concrete resource.
    #[must_use]
    pub fn evaluate_invocation(
        &self,
        invocation: &Invocation,
        workdir: Option<&Path>,
    ) -> InvocationDecision {
        self.invocation_decision(self.default_mode(), invocation, workdir)
    }

    pub(super) fn invocation_decision(
        &self,
        model: PermissionModel,
        invocation: &Invocation,
        workdir: Option<&Path>,
    ) -> InvocationDecision {
        let (action, resource) = invocation.permission();
        let matched = self.live_decision(model, &invocation_subjects(invocation, workdir));
        let mode = matched.unwrap_or_else(|| {
            if action == Action::Tool {
                model.fallback(
                    invocation.fallback == Mode::Allow,
                    invocation
                        .operation()
                        .is_some_and(|op| op == Action::Edit || op.as_str() == "write"),
                )
            } else {
                self.resource_fallback(model, &action, &resource)
            }
        });
        InvocationDecision {
            mode,
            subject: invocation.primary.clone(),
        }
    }

    pub(super) fn combined_resource(
        &self,
        model: PermissionModel,
        action: &Action,
        resource: &Resource,
        invocation: Option<&Invocation>,
        workdir: Option<&Path>,
    ) -> Mode {
        let mut subjects = vec![Subject::new(action.clone(), resource, workdir)];
        if let Some(invocation) = invocation {
            subjects.extend(invocation_subjects(invocation, workdir));
        }
        self.live_decision(model, &subjects).unwrap_or_else(|| {
            if let Some(invocation) = invocation
                && matches!(action, Action::Custom(_))
                && invocation.fallback == Mode::Allow
            {
                model.fallback(true, false)
            } else {
                self.resource_fallback(model, action, resource)
            }
        })
    }
}

impl super::PolicyEvaluator for PermissionPolicy {
    fn default_mode(&self) -> PermissionModel {
        Self::default_mode(self)
    }

    fn invocation_decision(
        &self,
        model: PermissionModel,
        invocation: &Invocation,
        workdir: Option<&Path>,
    ) -> InvocationDecision {
        Self::invocation_decision(self, model, invocation, workdir)
    }

    fn resource_rule(
        &self,
        model: PermissionModel,
        action: &Action,
        resource: &Resource,
        workdir: Option<&Path>,
    ) -> Option<Mode> {
        Self::resource_rule(self, model, action, resource, workdir)
    }

    fn resource_fallback(
        &self,
        model: PermissionModel,
        action: &Action,
        resource: &Resource,
    ) -> Mode {
        Self::resource_fallback(self, model, action, resource)
    }

    fn combined_resource(
        &self,
        model: PermissionModel,
        action: &Action,
        resource: &Resource,
        invocation: Option<&Invocation>,
        workdir: Option<&Path>,
    ) -> Mode {
        Self::combined_resource(self, model, action, resource, invocation, workdir)
    }

    fn semantic_spec_json(&self) -> Option<Vec<u8>> {
        serde_json::to_vec(&self.spec).ok()
    }

    fn additional_directories(&self) -> &[PathBuf] {
        &self.additional_directories
    }
}

impl super::PermissionPlane {
    /// Derive an isolated policy slot for one Project while retaining the ask channel.
    #[must_use]
    pub fn with_policy(&self, policy: PermissionPolicy) -> Self {
        self.with_policy_evaluator(std::sync::Arc::new(policy))
    }

    /// Publish a compiled policy to this Project's slot and its derived planes.
    ///
    /// # Panics
    /// Panics if this plane has no policy slot. Install one with [`Self::with_policy`].
    pub fn replace_policy(&self, policy: PermissionPolicy) {
        self.replace_policy_evaluator(std::sync::Arc::new(policy));
    }
}

fn invocation_subjects(invocation: &Invocation, workdir: Option<&Path>) -> Vec<Subject> {
    let mut paths = HashMap::new();
    resolved_invocation_subjects(invocation, workdir, &mut |path| {
        resolve_once(&mut paths, path, &resolve_path)
    })
}

fn resolved_invocation_subjects(
    invocation: &Invocation,
    workdir: Option<&Path>,
    resolve: &mut PathResolver<'_>,
) -> Vec<Subject> {
    let mut subjects = Vec::with_capacity(invocation.subjects.len() + 1);
    subjects.extend(invocation.subjects.iter().map(|subject| {
        let (action, resource) = subject.permission();
        Subject::resolve(action, &resource, workdir, resolve)
    }));
    if let Some((action, resource)) = &invocation.resource {
        subjects.push(Subject::resolve(action.clone(), resource, workdir, resolve));
    } else if invocation.primary.target == super::PermissionTarget::Tool
        && let Some(action) = invocation.operation()
    {
        subjects.push(Subject {
            action,
            target: Target::Unspecified,
        });
    }
    subjects
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::tool::PermissionPlane;

    fn policy(
        mode: PermissionModel,
        deny: &[&str],
        ask: &[&str],
        allow: &[&str],
    ) -> PermissionPolicy {
        let strings = |rules: &[&str]| rules.iter().map(|rule| (*rule).to_owned()).collect();
        PermissionPolicy::compile(PermissionRuleSpec {
            default_mode: mode,
            deny: strings(deny),
            ask: strings(ask),
            allow: strings(allow),
            ..PermissionRuleSpec::default()
        })
        .expect("compile policy")
    }

    #[test]
    fn matches_each_rule_family() {
        let workdir = Path::new("/repo");
        for (rule, action, resource, expected) in [
            (
                "Bash(ls *)",
                Action::Bash,
                Resource::Command("ls -la ".into()),
                true,
            ),
            (
                "Bash(ls *)",
                Action::Bash,
                Resource::Command("lsof".into()),
                false,
            ),
            (
                "Bash(re:^git (status|diff)$)",
                Action::Bash,
                Resource::Command("git diff".into()),
                true,
            ),
            (
                "Read(./.env)",
                Action::Read,
                Resource::Path("/repo/.env".into()),
                true,
            ),
            (
                "Read(.env)",
                Action::Read,
                Resource::Path("/elsewhere/.env".into()),
                false,
            ),
            (
                "Read(src/**)",
                Action::Grep,
                Resource::Path("src/deep/lib.rs".into()),
                true,
            ),
            (
                "Edit(src/**)",
                Action::custom("write"),
                Resource::Path("src/lib.rs".into()),
                true,
            ),
            (
                "Write(src/**)",
                Action::Edit,
                Resource::Path("src/lib.rs".into()),
                false,
            ),
            (
                "WebFetch(domain:*.example.org)",
                Action::WebFetch,
                Resource::Url("https://docs.EXAMPLE.org:443/a".into()),
                true,
            ),
            (
                "WebFetch(domain:example.org)",
                Action::WebFetch,
                Resource::Url("https://example.org@evil.org/a".into()),
                false,
            ),
            (
                "WebFetch(domain:example.org)",
                Action::WebFetch,
                Resource::Url("https://example.org.evil.org/a".into()),
                false,
            ),
            (
                "WebFetch(https://example.org/*)",
                Action::WebFetch,
                Resource::Url("https://example.org/a".into()),
                true,
            ),
            (
                "WebSearch",
                Action::WebSearch,
                Resource::WebSearch("rust".into()),
                true,
            ),
            (
                "mcp__github__*",
                Action::Mcp,
                Resource::Command("github:list".into()),
                true,
            ),
            (
                "Mcp(github:list)",
                Action::Mcp,
                Resource::Command("mcp__github__list".into()),
                true,
            ),
            (
                "Skill(deploy)",
                Action::Skill,
                Resource::Skill("deploy".into()),
                true,
            ),
            (
                "Tool(custom*)",
                Action::Tool,
                Resource::Tool("custom_run".into()),
                true,
            ),
            (
                "my_plugin__run",
                Action::Tool,
                Resource::Tool("my_plugin__run".into()),
                true,
            ),
            (
                "ExternalDir(/tmp/out)",
                Action::ExternalDirectory,
                Resource::Path("/tmp/out/*".into()),
                true,
            ),
            (
                "ExternalDir(/tmp/out)",
                Action::ExternalDirectory,
                Resource::Path("/tmp/out/nested/*".into()),
                true,
            ),
            (
                "ExternalDir(/tmp/out)",
                Action::ExternalDirectory,
                Resource::Path("/tmp/out-sibling/*".into()),
                false,
            ),
        ] {
            assert_eq!(
                ParsedRule::parse(rule).expect("valid rule").matches(
                    &action,
                    &resource,
                    Some(workdir)
                ),
                expected,
                "{rule}: {resource:?}"
            );
        }
        for invalid in [
            "",
            "Bash(",
            "Bash()",
            "Bash(re:[)",
            "ExternalDir(relative)",
            "ExternalDir(/tmp/*)",
            "WebFetch(domain:../)",
        ] {
            assert!(ParsedRule::parse(invalid).is_err(), "{invalid}");
        }
        assert_eq!(
            format_rule_for_grant(Action::Mcp, "github:list"),
            "mcp__github__list"
        );
        assert_eq!(
            format_rule_for_grant(Action::ExternalDirectory, "/tmp/out/*"),
            "ExternalDir(/tmp/out)"
        );
    }

    #[test]
    fn invocation_precedence_and_modes() {
        let invocation = Invocation::command("bash", "git status");
        let evaluate =
            |policy: PermissionPolicy| policy.evaluate_invocation(&invocation, None).mode;
        assert_eq!(
            evaluate(policy(
                PermissionModel::Default,
                &["Bash"],
                &["Bash"],
                &["Bash"]
            )),
            Mode::Deny
        );
        assert_eq!(
            evaluate(policy(
                PermissionModel::Default,
                &[],
                &["Tool(bash)"],
                &["Bash"]
            )),
            Mode::Ask
        );
        assert_eq!(
            evaluate(policy(PermissionModel::DontAsk, &[], &["Bash"], &["Bash"])),
            Mode::Deny
        );
        assert_eq!(
            evaluate(policy(PermissionModel::DontAsk, &[], &[], &["Bash"])),
            Mode::Allow
        );
        assert_eq!(
            evaluate(policy(PermissionModel::Bypass, &["Bash"], &[], &[])),
            Mode::Deny
        );
        assert_eq!(
            evaluate(policy(PermissionModel::Bypass, &[], &["Bash"], &[])),
            Mode::Allow
        );
        assert_eq!(
            evaluate(
                PermissionPolicy::compile(PermissionRuleSpec {
                    default_mode: PermissionModel::Bypass,
                    bypass_ignores_deny: true,
                    deny: vec!["Bash".into()],
                    ..PermissionRuleSpec::default()
                })
                .expect("compile policy")
            ),
            Mode::Allow
        );

        let write = Invocation::tool("write", Mode::Ask);
        let evaluate_write = |model| {
            policy(model, &[], &[], &[])
                .evaluate_invocation(&write, None)
                .mode
        };
        assert_eq!(evaluate_write(PermissionModel::AcceptEdits), Mode::Allow);
        assert_eq!(evaluate_write(PermissionModel::Plan), Mode::Ask);
        assert_eq!(evaluate_write(PermissionModel::DontAsk), Mode::Deny);

        let read = Invocation::tool("read", Mode::Allow)
            .with_resource(Action::Read, Resource::Path("/repo/.env".into()));
        assert_eq!(
            policy(PermissionModel::Default, &["Read(.env)"], &[], &["Read"])
                .evaluate_invocation(&read, Some(Path::new("/repo")))
                .mode,
            Mode::Deny,
        );
    }

    #[test]
    fn bash_glob_space_star_uses_a_shell_word_boundary() {
        for (rule, expected) in [
            ("Bash(git diff *)", [true, true, true, false]),
            ("Bash(git diff*)", [true, true, true, true]),
            ("Bash(git diff)", [true, false, false, false]),
        ] {
            let policy = policy(PermissionModel::Default, &[], &[], &[rule]);
            for (command, allowed) in [
                "git diff",
                "git diff --stat",
                "git diff\t--stat",
                "git diff-index",
            ]
            .into_iter()
            .zip(expected)
            {
                let invocation = Invocation::command("bash", command);
                assert_eq!(
                    policy.evaluate_invocation(&invocation, None).mode == Mode::Allow,
                    allowed,
                    "{rule}: {command:?}",
                );
            }
        }
    }

    #[test]
    fn bash_checks_units_and_requires_explicit_rules_for_complex_syntax() {
        let policy = policy(
            PermissionModel::Default,
            &["Bash(rm -rf *)", "Bash(git diff && git status --blocked)"],
            &["Bash(git status --review)"],
            &[
                "Bash(git diff *)",
                "Bash(git status *)",
                "Tool(bash)",
                "Bash(git diff > /tmp/approved)",
                r"Bash(re:^git diff > /tmp/approved-\d+$)",
                "Bash(re:^git diff && get-exact$)",
            ],
        );
        for (command, expected) in [
            ("git diff && rm -rf /", Mode::Deny),
            ("git diff; rm -rf /", Mode::Deny),
            ("git diff | rm -rf /", Mode::Deny),
            ("git diff & rm -rf /", Mode::Deny),
            ("git diff || rm -rf /", Mode::Deny),
            ("git diff\nrm -rf /", Mode::Deny),
            ("git diff && git status --blocked", Mode::Deny),
            ("git diff && git status --review; rm -rf /", Mode::Deny),
            ("git diff; git status --review", Mode::Ask),
            ("git diff; unapproved", Mode::Ask),
            ("git diff $(rm -rf /)", Mode::Deny),
            ("git diff \"$(rm -rf /)\"", Mode::Deny),
            ("git diff \x60rm -rf /\x60", Mode::Deny),
            ("git diff \"`rm -rf /`\"", Mode::Deny),
            ("git diff <(rm -rf /)", Mode::Deny),
            ("git diff >(rm -rf /)", Mode::Deny),
            ("(rm -rf /)", Mode::Deny),
            ("git diff && (rm -rf /)", Mode::Deny),
            ("{ rm -rf /; }", Mode::Deny),
            ("FOO=1 rm -rf /", Mode::Deny),
            ("FOO=1 BAR=\"a b\" rm -rf /", Mode::Deny),
            ("git diff $(echo text)", Mode::Ask),
            ("git diff \"$(echo text)\"", Mode::Ask),
            ("git diff \x60echo text\x60", Mode::Ask),
            ("git diff <(echo text)", Mode::Ask),
            ("git diff >(echo text)", Mode::Ask),
            ("git diff < /tmp/in", Mode::Ask),
            ("git diff > /tmp/out", Mode::Ask),
            ("git diff &> /tmp/out", Mode::Ask),
            ("git diff 'unclosed", Mode::Ask),
            ("git diff; ( git status )", Mode::Ask),
            ("git diff; { git status; }", Mode::Ask),
            ("FOO=1 git diff", Mode::Ask),
            ("git diff '$(rm -rf /); >' && git status", Mode::Allow),
            ("git diff \"\\\"\\\\\\$\\\x60;>\" | git status", Mode::Allow),
            (r"git diff \; \> \|", Mode::Allow),
            ("git diff > /tmp/approved", Mode::Allow),
            ("git diff > /tmp/approved-12", Mode::Allow),
            ("git diff && get-exact", Mode::Allow),
        ] {
            let invocation = Invocation::command("bash", command);
            assert_eq!(
                policy.evaluate_invocation(&invocation, None).mode,
                expected,
                "invocation: {command:?}",
            );
            assert_eq!(
                policy.evaluate_resource(&Action::Bash, &Resource::Command(command.into()), None),
                expected,
                "resource: {command:?}",
            );
        }
    }

    #[test]
    fn bash_nested_substitutions_env_prefixes_and_input_redirection_cannot_bypass_rules() {
        for mode in [PermissionModel::Default, PermissionModel::Bypass] {
            let deny_policy = PermissionPolicy::compile(PermissionRuleSpec {
                default_mode: mode,
                bypass_ignores_deny: false,
                deny: vec!["Bash(rm -rf *)".into()],
                allow: vec!["Bash(echo *)".into(), "Bash(git diff *)".into()],
                ..PermissionRuleSpec::default()
            })
            .expect("compile deny policy");
            for command in [
                "(rm -rf /)",
                "echo $(rm -rf /)",
                "echo \"$(rm -rf /)\"",
                "echo \x60rm -rf /\x60",
                "echo \"\x60rm -rf /\x60\"",
                "{ rm -rf /; }",
                "git diff && (rm -rf /)",
                "git diff <(rm -rf /)",
                "git diff >(rm -rf /)",
                "FOO=1 rm -rf /",
                "FOO=1 BAR='x y' rm -rf /",
                "echo $(echo $(rm -rf /))",
            ] {
                let invocation = Invocation::command("bash", command);
                assert_eq!(
                    deny_policy.evaluate_invocation(&invocation, None).mode,
                    Mode::Deny,
                    "mode={mode:?}, invocation={command:?}"
                );
                assert_eq!(
                    deny_policy.evaluate_resource(
                        &Action::Bash,
                        &Resource::Command(command.into()),
                        None
                    ),
                    Mode::Deny,
                    "mode={mode:?}, resource={command:?}"
                );
            }
        }

        let grep_policy = policy(PermissionModel::Default, &[], &[], &["Bash(grep *)"]);
        let redirect = Invocation::command("bash", r#"grep "" < .env"#);
        assert_eq!(
            grep_policy.evaluate_invocation(&redirect, None).mode,
            Mode::Ask
        );
        assert_eq!(
            grep_policy.evaluate_resource(
                &Action::Bash,
                &Resource::Command(r#"grep "" < .env"#.into()),
                None
            ),
            Mode::Ask
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_rules_evaluate_lexical_and_resolved_paths_at_each_tier() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "hya-policy-{}",
            hya_native_v3_wire::domain::SessionId::new()
        ));
        let workdir = root.join("workdir");
        fs::create_dir_all(workdir.join("sub")).expect("create workdir");
        fs::write(workdir.join(".env"), "").expect("create file");
        symlink(".env", workdir.join("link")).expect("link to secret");
        symlink("sub", workdir.join("linked-dir")).expect("link to directory");
        symlink("workdir", root.join("workdir-alias")).expect("link to workdir");
        let canonical_workdir = workdir.canonicalize().expect("canonical workdir");
        for (name, action) in [
            ("Read", Action::Read),
            ("Read", Action::Grep),
            ("Edit", Action::Edit),
            ("Write", Action::custom("write")),
        ] {
            let relative = format!("{name}(.env)");
            let absolute = format!("{name}({})", canonical_workdir.join(".env").display());
            let allow = format!("{name}(link)");
            for rule in [&relative, &absolute] {
                let deny = policy(PermissionModel::Default, &[rule], &[], &[&allow]);
                let ask = policy(PermissionModel::Default, &[], &[rule], &[&allow]);
                for path in [
                    PathBuf::from("link"),
                    PathBuf::from("sub/../.env"),
                    workdir.join("link"),
                ] {
                    let resource = Resource::Path(path.to_string_lossy().into_owned());
                    assert_eq!(
                        deny.evaluate_resource(&action, &resource, Some(&workdir)),
                        Mode::Deny
                    );
                    assert_eq!(
                        ask.evaluate_resource(&action, &resource, Some(&workdir)),
                        Mode::Ask
                    );
                    assert_eq!(
                        deny.evaluate_resource(
                            &action,
                            &resource,
                            Some(&root.join("workdir-alias"))
                        ),
                        Mode::Deny
                    );
                }
            }
        }
        let write = Action::custom("write");
        let deny = policy(
            PermissionModel::Default,
            &["Write(sub/new/.env)"],
            &[],
            &["Write"],
        );
        assert_eq!(
            deny.evaluate_resource(
                &write,
                &Resource::Path("linked-dir/new/.env".into()),
                Some(&workdir)
            ),
            Mode::Deny,
        );
        let deny = policy(
            PermissionModel::Default,
            &["Read(link)"],
            &[],
            &["Read(.env)"],
        );
        assert_eq!(
            deny.evaluate_resource(
                &Action::Read,
                &Resource::Path("link".into()),
                Some(&workdir)
            ),
            Mode::Deny,
        );
        let allow = policy(PermissionModel::Strict, &[], &[], &["Read(.env)"]);
        assert_eq!(
            allow.evaluate_resource(
                &Action::Read,
                &Resource::Path("link".into()),
                Some(&workdir)
            ),
            Mode::Allow,
        );
        fs::remove_dir_all(root).expect("remove test directory");
    }

    #[tokio::test]
    async fn derived_planes_reload_independently_and_preserve_explicit_resource_rules() {
        let (root, mut asks) = PermissionPlane::new(super::super::PermissionRules::default());
        let project = root.with_policy(policy(
            PermissionModel::AcceptEdits,
            &[],
            &["Write(secret)"],
            &["Edit"],
        ));
        let sibling = root.with_policy(policy(PermissionModel::Bypass, &[], &[], &[]));
        let invocation = Invocation::tool("write", Mode::Ask);
        let authorized = project
            .authorize(&invocation)
            .await
            .expect("edit allowed at invocation");
        let worker = authorized.clone();
        let writing = tokio::spawn(async move {
            worker
                .assert(Action::Edit, Resource::Path("secret".into()))
                .await
        });
        let ask = asks
            .recv()
            .await
            .expect("resource rule asks despite invocation approval");
        assert_eq!(ask.action.as_str(), "write");
        assert_eq!(ask.remember.pattern(), "secret");
        ask.reply
            .send(super::super::Decision::AllowOnce)
            .expect("send reply");
        writing.await.expect("join").expect("approved once");
        let before = authorized.semantic_identity_v1();

        project.replace_policy(policy(
            PermissionModel::Bypass,
            &["Write(secret)"],
            &[],
            &[],
        ));
        assert_ne!(before, authorized.semantic_identity_v1());
        assert!(
            authorized
                .assert(Action::Edit, Resource::Path("secret".into()))
                .await
                .is_err()
        );
        assert!(
            sibling
                .assert(Action::Edit, Resource::Path("secret".into()))
                .await
                .is_ok()
        );
    }

    #[test]
    fn additional_directories_are_component_bounded_and_rules_win() {
        let root = std::env::temp_dir()
            .canonicalize()
            .expect("canonical temp directory");
        let policy = PermissionPolicy::compile(PermissionRuleSpec {
            additional_directories: vec![root.clone()],
            ask: vec![format!("ExternalDir({})", root.join("blocked").display())],
            ..PermissionRuleSpec::default()
        })
        .expect("compile policy");
        let check = |path: &Path| {
            policy.evaluate_resource(
                &Action::ExternalDirectory,
                &Resource::Path(path.join("*").display().to_string()),
                None,
            )
        };
        assert_eq!(check(&root.join("one/two")), Mode::Allow);
        assert_eq!(check(&root.join("blocked")), Mode::Ask);
        assert_eq!(check(&root.join("blocked/nested")), Mode::Ask);
        assert_eq!(check(&root.join("../outside")), Mode::Ask);
        assert_eq!(check(&root.with_extension("sibling")), Mode::Ask);
    }

    #[cfg(unix)]
    #[test]
    fn external_dir_rules_match_subdirectories_and_canonical_symlinks() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "hya-extdir-policy-{}",
            hya_native_v3_wire::domain::SessionId::new()
        ));
        let allowed = root.join("allowed");
        let secret = allowed.join("secret");
        let secret_sub = secret.join("sub");
        let outside = root.join("outside");
        fs::create_dir_all(&secret_sub).expect("create secret sub");
        fs::create_dir_all(&outside).expect("create outside");
        symlink(&secret, allowed.join("link-to-secret")).expect("link to secret");
        symlink(&outside, allowed.join("escape")).expect("link outside");
        symlink(&allowed, root.join("allowed-alias")).expect("link to allowed");

        let policy = PermissionPolicy::compile(PermissionRuleSpec {
            additional_directories: vec![allowed.clone()],
            deny: vec![format!("ExternalDir({})", secret.display())],
            ..PermissionRuleSpec::default()
        })
        .expect("compile policy");
        let check = |path: &Path| {
            policy.evaluate_resource(
                &Action::ExternalDirectory,
                &Resource::Path(path.join("*").display().to_string()),
                None,
            )
        };

        assert_eq!(check(&allowed), Mode::Allow);
        assert_eq!(check(&allowed.join("public/sub")), Mode::Allow);
        assert_eq!(check(&root.join("allowed-alias/public")), Mode::Allow);
        assert_eq!(check(&secret), Mode::Deny);
        assert_eq!(check(&secret_sub), Mode::Deny);
        assert_eq!(check(&secret_sub.join("file")), Mode::Deny);
        assert_eq!(check(&allowed.join("link-to-secret")), Mode::Deny);
        assert_eq!(check(&allowed.join("link-to-secret/sub/file")), Mode::Deny);
        assert_eq!(check(&root.join("allowed-alias/secret/sub")), Mode::Deny);
        // Symlink inside additional_directories escaping outside must not be allowed.
        assert_eq!(check(&allowed.join("escape")), Mode::Ask);
        assert_eq!(check(&allowed.join("escape/nested")), Mode::Ask);

        fs::remove_dir_all(root).expect("cleanup");
    }
}
