use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::{
    Action, Invocation, InvocationDecision, Mode, PermissionModel, PermissionTarget, Resource,
    glob_match, grant_directory,
};
use crate::tool::{
    path::{absolutize, normalize},
    project_scope::{Unresolved, resolve_path},
};

pub(crate) type PathResolver<'a> = dyn FnMut(&Path) -> Result<PathBuf, Unresolved> + 'a;
pub type ProjectTrustStatus = Option<ProjectTrust>;

str_enum! { #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)] #[serde(rename_all = "lowercase")] pub enum ProjectTrust { None => "none", Limited => "limited", All => "all" } }

#[derive(Debug, thiserror::Error)]
pub enum PermissionRuleError {
    #[error("invalid permission rule {0:?}: {1}")]
    Syntax(String, &'static str),
    #[error("invalid Bash regex in {0:?}: {1}")]
    Regex(String, #[source] regex::Error),
    #[error("invalid additional directory {0:?}: {1}")]
    Directory(PathBuf, #[source] std::io::Error),
}
#[derive(Clone, Debug)]
pub(crate) enum Pattern {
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
pub(crate) enum Target {
    Shell(ShellCommand),
    Paths {
        spellings: Vec<(bool, String)>,
        canonical: Result<PathBuf, Unresolved>,
    },
    Text(String),
    Url {
        raw: String,
        host: Option<String>,
    },
    Directory {
        lexical: PathBuf,
        canonical: Option<PathBuf>,
    },
    Unspecified,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionRuleSpec {
    pub default_mode: PermissionModel,
    pub bypass_ignores_deny: bool,
    pub deny: Vec<String>,
    pub ask: Vec<String>,
    pub allow: Vec<String>,
    pub additional_directories: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_trust: Option<ProjectTrust>,
}
#[derive(Clone, Debug)]
pub(crate) struct Glob {
    pub(crate) pattern: String,
    prefix_len: usize,
    pub(crate) absolute: bool,
    arg_prefix: bool,
}
#[derive(Clone, Debug)]
pub struct ParsedRule {
    pub(crate) selector: Arc<str>,
    action: Action,
    pub(crate) pattern: Pattern,
}
pub(crate) struct Subject {
    pub(crate) action: Action,
    pub(crate) target: Target,
}
pub(crate) struct ShellCommand {
    pub(crate) full: String,
    pub(crate) units: Vec<String>,
    inner_units: Vec<String>,
    requires_explicit_allow: bool,
    unanalyzable: bool,
}
#[derive(Clone, Debug)]
pub struct PermissionPolicy {
    pub(crate) spec: PermissionRuleSpec,
    pub(crate) deny: RuleTier,
    pub(crate) ask: RuleTier,
    pub(crate) allow: RuleTier,
    pub(crate) additional_directories: Vec<PathBuf>,
}

impl std::fmt::Display for ProjectTrust {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Glob {
    fn new(pat: &str, a: &Action) -> Self {
        let mut g = Self::plain(if is_file_action(a) {
            pat.trim_start_matches("./")
        } else {
            pat
        });
        g.arg_prefix = *a == Action::Bash && g.pattern.ends_with(" *");
        g
    }
    fn plain(p: &str) -> Self {
        Self {
            pattern: p.into(),
            prefix_len: p.find('*').unwrap_or(p.len()),
            absolute: Path::new(p).is_absolute(),
            arg_prefix: false,
        }
    }
    getters! { pub(crate) fn is_exact -> bool: |s| s.prefix_len == s.pattern.len(); }
    fn matches(&self, t: &str) -> bool {
        match_glob(&self.pattern, self.prefix_len, t)
    }
    fn matches_command(&self, c: &str) -> bool {
        if self.matches(c) {
            return true;
        }
        if !self.arg_prefix {
            return false;
        }
        let pre = &self.pattern[..self.pattern.len() - 2];
        let pl = pre.find('*').unwrap_or(pre.len());
        match_glob(pre, pl, c)
            || if pl == pre.len() {
                c.starts_with(pre) && c.as_bytes().get(pre.len()) == Some(&b'\t')
            } else {
                glob_match(&format!("{pre}\t*"), c)
            }
    }
}

fn match_glob(pat: &str, pl: usize, t: &str) -> bool {
    if pl == pat.len() {
        pat == t
    } else {
        t.starts_with(&pat[..pl]) && glob_match(&pat[pl..], &t[pl..])
    }
}

impl ParsedRule {
    pub fn parse(rule: &str) -> Result<Self, PermissionRuleError> {
        let rule = rule.trim();
        let bad = |m| PermissionRuleError::Syntax(rule.into(), m);
        let (name, sel) = match rule.split_once('(') {
            Some((n, t)) => (
                n.trim(),
                Some(
                    t.strip_suffix(')')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            bad("expected a nonempty pattern and closing parenthesis")
                        })?,
                ),
            ),
            None => (rule, None),
        };
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.*".contains(&b))
            || (name.contains('*') && !name.starts_with("mcp__"))
        {
            return Err(bad("invalid tool name"));
        }
        let action = match name.to_ascii_lowercase().as_str() {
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
            _ => {
                let mcp = name.starts_with("mcp__");
                if sel.is_some() {
                    return Err(bad(if mcp {
                        "use Mcp(pattern) for an MCP selector"
                    } else {
                        "use Tool(pattern) for custom tool names"
                    }));
                }
                return Ok(Self {
                    selector: Arc::from(rule),
                    action: if mcp { Action::Mcp } else { Action::Tool },
                    pattern: Pattern::Glob(Glob::plain(name)),
                });
            }
        };
        let pattern = match (&action, sel) {
            (Action::ExternalDirectory, Some(p))
                if clean_absolute(Path::new(p)) && !p.contains('*') =>
            {
                let path = Path::new(p);
                Pattern::Directory {
                    raw: path.into(),
                    lexical: normalize(path),
                    canonical: resolve_path(path).ok(),
                }
            }
            (Action::ExternalDirectory, _) => {
                return Err(bad("expected an exact absolute directory"));
            }
            (_, None) => Pattern::Any,
            (Action::Bash, Some(re)) if re.starts_with("re:") => Pattern::Regex(
                Regex::new(&re["re:".len()..])
                    .map_err(|e| PermissionRuleError::Regex(rule.into(), e))?,
            ),
            (Action::WebFetch, Some(d)) if d.starts_with("domain:") => {
                let dom = &d["domain:".len()..];
                if !dns_name(dom.strip_prefix("*.").unwrap_or(dom)) {
                    return Err(bad("expected a DNS host or *.host after domain:"));
                }
                Pattern::Domain(dom.to_ascii_lowercase())
            }
            (Action::Mcp, Some(p)) => Pattern::Glob(Glob::plain(&normalize_mcp(p))),
            (_, Some(p)) => Pattern::Glob(Glob::new(p, &action)),
        };
        Ok(Self {
            selector: Arc::from(rule),
            action,
            pattern,
        })
    }
    pub fn matches(&self, a: &Action, r: &Resource, wd: Option<&Path>) -> bool {
        let sub = Subject::new(a.clone(), r, wd);
        if let Pattern::Directory { raw, lexical, .. } = &self.pattern {
            return self.covers(&sub.action)
                && matches!(
                    &sub.target,
                    Target::Directory { lexical: t, canonical: res }
                        if t.is_absolute()
                            && (t.starts_with(lexical)
                                || resolve_path(raw)
                                    .ok()
                                    .as_ref()
                                    .zip(res.as_ref())
                                    .is_some_and(|(r, c)| c.starts_with(r)))
                );
        }
        self.matches_subject(&sub)
    }
    fn covers(&self, a: &Action) -> bool {
        self.action == *a
            || (self.action == Action::Read && *a == Action::Grep)
            || (self.action == Action::Edit && a.as_str() == "write")
    }
    pub(crate) fn matches_subject(&self, s: &Subject) -> bool {
        self.covers(&s.action) && self.matches_target(&s.target)
    }
    fn matches_target(&self, target: &Target) -> bool {
        if let Target::Shell(sh) = target {
            return sh.targets().any(|u| self.matches_command(u));
        }
        match (&self.pattern, target) {
            (Pattern::Any, _) => true,
            (Pattern::Glob(g), Target::Paths { spellings, .. }) => spellings
                .iter()
                .any(|(abs, p)| *abs == g.absolute && g.matches(p)),
            (Pattern::Glob(g), Target::Text(t)) => g.matches(t),
            (Pattern::Glob(g), Target::Url { raw, .. }) => g.matches(raw),
            (Pattern::Domain(dom), Target::Url { host: Some(h), .. }) => {
                dom.strip_prefix("*.").map_or_else(
                    || h == dom,
                    |suf| h.strip_suffix(suf).is_some_and(|pre| pre.ends_with('.')),
                )
            }
            (
                Pattern::Directory {
                    lexical, canonical, ..
                },
                Target::Directory {
                    lexical: t,
                    canonical: res,
                },
            ) => {
                t.is_absolute()
                    && (t.starts_with(lexical)
                        || canonical
                            .as_ref()
                            .zip(res.as_ref())
                            .is_some_and(|(r, c)| c.starts_with(r)))
            }
            _ => false,
        }
    }
    fn matches_command(&self, c: &str) -> bool {
        self.action == Action::Bash
            && match &self.pattern {
                Pattern::Any => true,
                Pattern::Glob(g) => g.matches_command(c),
                Pattern::Regex(re) => re.is_match(c),
                _ => false,
            }
    }
    fn explicitly_allows_command(&self, c: &str) -> bool {
        self.action == Action::Bash
            && match &self.pattern {
                Pattern::Glob(g) => g.is_exact() && g.pattern == c,
                Pattern::Regex(re) => re.is_match(c),
                _ => false,
            }
    }
}

impl Subject {
    fn new(a: Action, r: &Resource, wd: Option<&Path>) -> Self {
        Self::resolve(a, r, wd, &mut resolve_path)
    }
    pub(crate) fn resolve(
        action: Action,
        resource: &Resource,
        wd: Option<&Path>,
        resolve: &mut PathResolver<'_>,
    ) -> Self {
        let target = match (&action, resource) {
            (Action::Bash, Resource::Command(c)) => Target::Shell(ShellCommand::new(c)),
            (_, Resource::Path(p)) if is_file_action(&action) => {
                path_candidates(Path::new(p), wd, resolve)
            }
            (Action::ExternalDirectory, _) => {
                let p = PathBuf::from(grant_directory(&resource.pattern()));
                Target::Directory {
                    lexical: normalize(&p),
                    canonical: p.is_absolute().then(|| resolve(&p).ok()).flatten(),
                }
            }
            (Action::Mcp, _) => Target::Text(normalize_mcp(&resource.pattern())),
            (Action::WebFetch, _) => {
                let raw = resource.pattern();
                let host = http_host(&raw).map(str::to_ascii_lowercase);
                Target::Url { raw, host }
            }
            _ if is_file_action(&action) => Target::Unspecified,
            _ => Target::Text(resource.pattern()),
        };
        Self { action, target }
    }
}

pub(crate) fn is_file_action(a: &Action) -> bool {
    matches!(a, Action::Read | Action::Grep | Action::Glob | Action::Edit) || a.as_str() == "write"
}

pub(crate) fn resolve_once(
    paths: &mut HashMap<OsString, Result<PathBuf, Unresolved>>,
    p: &Path,
    can: &dyn Fn(&Path) -> Result<PathBuf, Unresolved>,
) -> Result<PathBuf, Unresolved> {
    if let Some(r) = paths.get(p.as_os_str()) {
        return r.clone();
    }
    let r = can(p);
    paths.insert(p.as_os_str().to_owned(), r.clone());
    r
}

fn clean_absolute(p: &Path) -> bool {
    p.is_absolute() && !p.components().any(|c| c == Component::ParentDir)
}

fn path_candidates(path: &Path, wd: Option<&Path>, resolve: &mut PathResolver<'_>) -> Target {
    let base = wd.map(|w| {
        if w.is_absolute() {
            Cow::Borrowed(w)
        } else {
            Cow::Owned(absolutize(w))
        }
    });
    let absolute = base
        .as_ref()
        .map_or_else(|| absolutize(path), |b| b.join(path));
    let (lexical, mut spellings) = (normalize(&absolute), Vec::with_capacity(4));
    let mut push = |p: &Path| {
        let (abs, txt) = (p.is_absolute(), p.to_string_lossy());
        if !spellings
            .iter()
            .any(|(a, t)| *a == abs && t == txt.as_ref())
        {
            spellings.push((abs, txt.into_owned()));
        }
    };
    if let Some(b) = &base {
        let rel = if clean_absolute(b) {
            lexical.strip_prefix(b.as_ref())
        } else {
            lexical.strip_prefix(normalize(b))
        };
        if let Ok(r) = rel {
            push(r);
        }
    } else if path.is_relative() {
        push(&normalize(path));
    }
    push(&lexical);
    let mut canonical = resolve(&absolute);
    if lexical != absolute {
        if let Ok(raw) = &canonical {
            if let Some(b) = &base
                && let Ok(cb) = resolve(b)
                && let Ok(r) = raw.strip_prefix(cb)
            {
                push(r);
            }
            push(raw);
        }
        canonical = resolve(&lexical);
    }
    if let Ok(cp) = &canonical {
        let cbase = match base {
            Some(b) => resolve(&b).ok(),
            None if path.is_relative() => std::env::current_dir().ok(),
            None => None,
        };
        if let Some(b) = cbase
            && let Ok(r) = cp.strip_prefix(b)
        {
            push(r);
        }
        push(cp);
    }
    Target::Paths {
        spellings,
        canonical,
    }
}

impl ShellCommand {
    fn new(cmd: &str) -> Self {
        let full = cmd.trim();
        let mut scan = ShellScan::default();
        let unanalyzable = parse_shell(cmd, 0, &mut scan, ShellScope::Top).is_err();
        Self {
            full: full.into(),
            units: scan.units,
            inner_units: scan.inner,
            requires_explicit_allow: scan.requires_explicit_allow || unanalyzable,
            unanalyzable,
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
            .any(|r| r.explicitly_allows_command(&self.full))
            || (!self.requires_explicit_allow
                && !self.units.is_empty()
                && self
                    .units
                    .iter()
                    .all(|u| rules.iter().any(|r| r.matches_command(u))))
    }
    pub(crate) fn group_prefix(&self) -> Option<String> {
        if self.is_compound()
            || self.units.as_slice() != [self.full.as_str()]
            || self.full.contains([
                '`', '$', '<', '>', '|', ';', '&', '\n', '\r', '\\', '\'', '"', '(', ')', '#', '*',
                '?', '[', ']', '{', '}',
            ])
        {
            return None;
        }
        let mut w = self.full.split_ascii_whitespace();
        let exe = w.next().filter(|x| !x.contains('='))?;
        let sub = w.next().filter(|x| {
            x.starts_with(|c: char| c.is_ascii_alphabetic())
                && x.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        });
        Some(sub.map_or_else(|| format!("{exe} *"), |s| format!("{exe} {s} *")))
    }
}

const MAX_SHELL_DEPTH: usize = 32;

enum ShellScanError {
    AmbiguousExpansion,
    Unclosed,
    DepthExceeded,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ShellScope {
    Top,
    Subcommand,
    Parameter,
    Arithmetic,
    Heredoc,
}

enum ShellStep {
    Word,
    Continuation,
    Explicit,
    Parameter {
        boundary: Option<usize>,
        explicit: bool,
    },
}

type Fragment<'a> = (Cow<'a, str>, ShellScope);

#[derive(Default)]
struct ShellScan {
    units: Vec<String>,
    inner: Vec<String>,
    requires_explicit_allow: bool,
    fragments: HashSet<(String, ShellScope, usize)>,
}

fn check_depth(depth: usize) -> Result<(), ShellScanError> {
    if depth > MAX_SHELL_DEPTH {
        return Err(ShellScanError::DepthExceeded);
    }
    Ok(())
}

fn after_continuations(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i..i + 2) == Some(b"\\\n") {
        i += 2;
    }
    i
}

fn skip_blanks(bytes: &[u8], mut i: usize) -> usize {
    i = after_continuations(bytes, i);
    while matches!(bytes.get(i), Some(b' ' | b'\t')) {
        i = after_continuations(bytes, i + 1);
    }
    i
}

fn check_parameter_form(bytes: &[u8], body: usize) -> Result<(), ShellScanError> {
    // Bash 5.3 reads these as commands. Older versions read them as parameter words.
    if matches!(
        bytes.get(after_continuations(bytes, body)),
        Some(b' ' | b'\t' | b'\n' | b'|')
    ) {
        return Err(ShellScanError::AmbiguousExpansion);
    }
    Ok(())
}

fn step_pid_or_legacy(bytes: &[u8], next: usize, i: &mut usize) -> Result<bool, ShellScanError> {
    match bytes.get(next) {
        Some(b'[') => Err(ShellScanError::AmbiguousExpansion),
        Some(b'$') => {
            if matches!(
                bytes.get(after_continuations(bytes, next + 1)),
                Some(b'(' | b'{' | b'[')
            ) {
                return Err(ShellScanError::AmbiguousExpansion);
            }
            *i = next + 1;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn step_substitution<'a>(
    full: &'a str,
    i: &mut usize,
    next: usize,
    depth: usize,
    in_double_quotes: bool,
    process: bool,
) -> Result<Option<Fragment<'a>>, ShellScanError> {
    let bytes = full.as_bytes();
    let (fragment, end) = match (bytes[*i], bytes.get(next)) {
        (b'\x60', _) => {
            let (body, end) = find_backtick(full, *i + 1, in_double_quotes)?;
            ((body, ShellScope::Subcommand), end)
        }
        (b'$', Some(b'(')) => {
            // A substitution reads its own here-documents.
            let (body, end, scope) = find_parens(full, next + 1, depth + 1, false, true)?;
            ((Cow::Borrowed(body), scope), end)
        }
        (b'<' | b'>', Some(b'(')) if process => {
            let scope = ShellScope::Subcommand;
            let (body, end) = find_delim(full, next + 1, b')', depth + 1, scope, false, true)?;
            ((Cow::Borrowed(body), scope), end)
        }
        _ => return Ok(None),
    };
    *i = end;
    Ok(Some(fragment))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParamQuotes {
    Unquoted,
    Double,
    /// An expanding here-document body, which has no quotes of its own.
    Heredoc,
}

fn step_parameter<'a>(
    full: &'a str,
    body: usize,
    i: &mut usize,
    depth: usize,
    quotes: ParamQuotes,
    allow_process: bool,
    on_fragment: &mut dyn FnMut(Fragment<'a>),
) -> Result<ShellStep, ShellScanError> {
    let word = find_param_end(full, body, depth, quotes, allow_process, on_fragment)?;
    if word.separator {
        on_fragment((
            Cow::Borrowed(&full[body..word.end - 1]),
            ShellScope::Parameter,
        ));
    }
    *i = word.end;
    Ok(ShellStep::Parameter {
        boundary: word.boundary.filter(|_| quotes == ParamQuotes::Unquoted),
        explicit: word.evaluates_value,
    })
}

fn step_shell_common<'a>(
    full: &'a str,
    i: &mut usize,
    quote: &mut Option<u8>,
    depth: usize,
    scope: ShellScope,
    on_fragment: &mut dyn FnMut(Fragment<'a>),
) -> Result<Option<ShellStep>, ShellScanError> {
    let bytes = full.as_bytes();
    let b = bytes[*i];
    let raw_next = bytes.get(*i + 1).copied();
    let arithmetic = scope == ShellScope::Arithmetic;
    let double_expansions = arithmetic || *quote == Some(b'"');
    if b == b'\\' {
        let escapes = match *quote {
            Some(b'\'') => false,
            Some(b'$') => raw_next != Some(b'\n'),
            Some(b'"') => matches!(raw_next, Some(b'"' | b'\\' | b'$' | b'\x60' | b'\n')),
            _ => true,
        };
        if escapes {
            *i += usize::from(raw_next.is_some()) + 1;
            return Ok(Some(match raw_next {
                Some(b'\n') => ShellStep::Continuation,
                None => ShellStep::Explicit,
                _ => ShellStep::Word,
            }));
        }
    }
    if matches!(*quote, None | Some(b'"')) {
        let next = after_continuations(bytes, *i + 1);
        if b == b'$' {
            if step_pid_or_legacy(bytes, next, i)? {
                return Ok(Some(ShellStep::Word));
            }
            if bytes.get(next) == Some(&b'{') {
                let quotes = if double_expansions {
                    ParamQuotes::Double
                } else {
                    ParamQuotes::Unquoted
                };
                return step_parameter(full, next + 1, i, depth, quotes, true, on_fragment)
                    .map(Some);
            }
            if !arithmetic && quote.is_none() && bytes.get(next) == Some(&b'\'') {
                *quote = Some(b'$');
                *i = next + 1;
                return Ok(Some(ShellStep::Explicit));
            }
        }
        if let Some(fragment) = step_substitution(
            full,
            i,
            next,
            depth,
            double_expansions,
            !arithmetic && quote.is_none(),
        )? {
            on_fragment(fragment);
            return Ok(Some(ShellStep::Word));
        }
    }
    if let Some(q) = *quote {
        if b == if q == b'$' { b'\'' } else { q } {
            *quote = None;
        }
    } else if arithmetic && b == b'\'' {
        // Bash pairs apostrophes when it finds the end of `((`, but arithmetic
        // has no quotes of its own.
        return Err(ShellScanError::AmbiguousExpansion);
    } else if b == b'"' || b == b'\'' {
        *quote = Some(b);
    } else {
        return Ok(None);
    }
    *i += 1;
    Ok(Some(ShellStep::Word))
}

fn shell_word_end(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>'
    )
}

fn brace_word_ends(bytes: &[u8], i: usize) -> bool {
    bytes
        .get(after_continuations(bytes, i + 1))
        .is_none_or(|&b| shell_word_end(b))
}

fn next_newline(bytes: &[u8], i: usize) -> usize {
    bytes[i..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(bytes.len(), |n| i + n)
}

struct Heredoc {
    delimiter: Vec<u8>,
    quoted: bool,
    strip_tabs: bool,
}

impl Heredoc {
    // Delimiter words undergo quote removal, but no shell expansions.
    fn read(bytes: &[u8], mut i: usize) -> Result<(Self, usize), ShellScanError> {
        let strip_tabs = bytes.get(i) == Some(&b'-');
        i = skip_blanks(bytes, i + usize::from(strip_tabs));
        if matches!(bytes.get(i), None | Some(b'#')) {
            return Err(ShellScanError::Unclosed);
        }
        let start = i;
        let (mut delimiter, mut quote, mut quoted) = (Vec::new(), None, false);
        while let Some(&b) = bytes.get(i) {
            if quote.is_none() && shell_word_end(b) {
                break;
            }
            if b == b'\\' && quote != Some(b'\'') {
                let next = bytes.get(i + 1).copied().ok_or(ShellScanError::Unclosed)?;
                if next == b'\n' {
                    i += 2;
                    continue;
                }
                if quote.is_none() || matches!(next, b'$' | b'\x60' | b'"' | b'\\') {
                    quoted = true;
                    delimiter.push(next);
                    i += 2;
                    continue;
                }
            }
            if quote == Some(b) {
                quote = None;
            } else if quote.is_none() && matches!(b, b'\'' | b'"') {
                quote = Some(b);
                quoted = true;
            } else if quote != Some(b'\'')
                && (b == b'`'
                    || b == b'$'
                        && matches!(
                            bytes.get(after_continuations(bytes, i + 1)),
                            Some(b'\'' | b'"' | b'{' | b'(' | b'[')
                        ))
            {
                return Err(ShellScanError::AmbiguousExpansion);
            } else {
                delimiter.push(b);
            }
            i += 1;
        }
        if i == start || quote.is_some() {
            return Err(ShellScanError::Unclosed);
        }
        Ok((
            Self {
                delimiter,
                quoted,
                strip_tabs,
            },
            i,
        ))
    }

    fn consume<'a>(
        &self,
        full: &'a str,
        start: usize,
        in_substitution: bool,
    ) -> Result<(&'a str, usize), ShellScanError> {
        let bytes = full.as_bytes();
        let mut i = start;
        while i < bytes.len() {
            let line_start = i;
            let mut joined = Vec::new();
            let line = loop {
                let end = next_newline(bytes, i);
                let line = &bytes[i..end];
                i = end + 1;
                // Only an unescaped backslash joins lines in an expanding heredoc.
                if !self.quoted
                    && end < bytes.len()
                    && line.iter().rev().take_while(|&&b| b == b'\\').count() % 2 == 1
                {
                    joined.extend_from_slice(&line[..line.len() - 1]);
                    continue;
                }
                if joined.is_empty() {
                    break line;
                }
                joined.extend_from_slice(line);
                break &joined;
            };
            let line = if self.strip_tabs {
                &line[line.iter().take_while(|&&b| b == b'\t').count()..]
            } else {
                line
            };
            if line == self.delimiter {
                return Ok((&full[start..line_start], i.min(bytes.len())));
            }
            // In a substitution Bash also ends the body at a line that starts
            // with the delimiter, and reads the rest of that line as commands.
            if in_substitution && line.starts_with(&self.delimiter) {
                return Err(ShellScanError::AmbiguousExpansion);
            }
        }
        Err(ShellScanError::Unclosed)
    }
}

fn redirect(bytes: &[u8], i: usize, heredocs: &mut Vec<Heredoc>) -> Result<usize, ShellScanError> {
    let next = after_continuations(bytes, i + 1);
    if bytes[i] == b'<' && bytes.get(next) == Some(&b'<') {
        let argument = after_continuations(bytes, next + 1);
        if bytes.get(argument) == Some(&b'<') {
            return Ok(argument + 1);
        }
        let (doc, end) = Heredoc::read(bytes, argument)?;
        heredocs.push(doc);
        return Ok(end);
    }
    Ok(i + 1)
}

fn parse_shell(
    full: &str,
    depth: usize,
    scan: &mut ShellScan,
    scope: ShellScope,
) -> Result<(), ShellScanError> {
    check_depth(depth)?;
    let top = scope == ShellScope::Top;
    // A parameter word and its separator scan can report the same substitution.
    if !top && !scan.fragments.insert((full.into(), scope, depth)) {
        return Ok(());
    }
    let (bytes, mut start, mut i, mut quote, mut ws) = (full.as_bytes(), 0, 0, None, true);
    let (mut command_start, mut after_compound) = (true, false);
    let (mut allow_time, mut loop_body) = (true, None);
    let mut cases = CaseScan::default();
    let (mut fragments, mut heredocs, mut continuations) = (Vec::new(), Vec::new(), Vec::new());
    while let Some(&b) = bytes.get(i) {
        let at = i;
        if loop_body == Some(i) {
            record_unit(full, start..i, &mut continuations, scan, top)?;
            start = i;
            (ws, command_start, after_compound, allow_time) = (true, true, false, true);
        }
        let step = if scope == ShellScope::Heredoc {
            step_heredoc(full, &mut i, depth, &mut |f| fragments.push(f))?;
            Some(ShellStep::Word)
        } else {
            step_shell_common(full, &mut i, &mut quote, depth, scope, &mut |f| {
                fragments.push(f)
            })?
        };
        if let Some(step) = step {
            parse_fragments(&mut fragments, depth, scan)?;
            match step {
                ShellStep::Continuation => {
                    scan.requires_explicit_allow = true;
                    continuations.push(at);
                }
                _ => {
                    scan.requires_explicit_allow |= matches!(
                        step,
                        ShellStep::Explicit | ShellStep::Parameter { explicit: true, .. }
                    );
                    cases.word(ws)?;
                    ws = false;
                    command_start = false;
                    after_compound = false;
                }
            }
            continue;
        }
        if scope == ShellScope::Arithmetic {
            i += 1;
            continue;
        }

        let case_syntax = cases.in_syntax();
        if scope != ShellScope::Parameter
            && let Some(step) = cases.step(bytes, &mut i, ws, command_start, after_compound)?
        {
            scan.requires_explicit_allow = true;
            if !matches!(step, CaseStep::Syntax) {
                if !case_syntax {
                    record_unit(full, start..at, &mut continuations, scan, top)?;
                }
                continuations.clear();
                start = i;
            }
            if let CaseStep::End(case_start) = step {
                scan.inner.push(full[case_start..i].into());
            }
            (ws, command_start, after_compound) = step.position(b);
            allow_time = true;
            continue;
        }
        if !case_syntax && command_start {
            if scope != ShellScope::Parameter {
                check_subscripts(full, i, depth)?;
                if let Some(body) = loop_body_start(full, i, depth)? {
                    loop_body = Some(body);
                }
            }
            let header = function_header(bytes, i);
            // A function definition changes what later commands run.
            scan.requires_explicit_allow |= header.is_some();
            if let Some((end, time)) =
                command_prefix(full, i, depth, allow_time)?.or(header.map(|end| (end, true)))
            {
                i = end;
                allow_time = time;
                // `)` is a metacharacter, so `f()#` starts a comment.
                ws = bytes[end - 1] == b')';
                continue;
            }
            // In a parameter word, `[[` is pattern text.
            let compound_end = if scope != ShellScope::Parameter
                && let Some(end) = shell_keyword(bytes, i, b"[[")
            {
                scan.requires_explicit_allow = true;
                let pending = !heredocs.is_empty();
                let end = find_cond_end(full, end, depth, pending, &mut |f| fragments.push(f))?;
                parse_fragments(&mut fragments, depth, scan)?;
                Some(end)
            } else {
                shell_keyword(bytes, i, b"fi").or_else(|| shell_keyword(bytes, i, b"done"))
            };
            if let Some(end) = compound_end {
                i = end;
                command_start = false;
                after_compound = true;
                ws = false;
                continue;
            }
        }

        match b {
            b'#' if ws && scope != ShellScope::Parameter => {
                scan.requires_explicit_allow = true;
                if case_syntax {
                    continuations.clear();
                } else {
                    record_unit(full, start..i, &mut continuations, scan, top)?;
                }
                i = next_newline(bytes, i);
                start = i;
            }
            b'(' | b'{' if b == b'(' || command_start && brace_word_ends(bytes, i) => {
                scan.requires_explicit_allow = true;
                let pending = !heredocs.is_empty();
                if b == b'('
                    && scope != ShellScope::Parameter
                    && byte_before(bytes, i) == Some(b'=')
                {
                    check_compound_value(full, i + 1, depth)?;
                }
                let group = if b == b'(' {
                    find_parens(full, i + 1, depth + 1, pending, false)
                } else {
                    let scope = ShellScope::Subcommand;
                    find_delim(full, i + 1, b'}', depth + 1, scope, pending, false)
                        .map(|(sub, end)| (sub, end, scope))
                };
                match group {
                    Ok((sub, end, sub_scope)) => {
                        parse_shell(sub, depth + 1, scan, sub_scope)?;
                        i = end;
                        // `)` ends a word after a subshell, but not in `a=(x)#` or `@(x)#`.
                        ws &= b == b'(';
                        command_start = false;
                        after_compound = true;
                    }
                    // Pattern text such as `${x%%(*}` runs nothing, and
                    // find_param_end already reported the word's substitutions.
                    Err(ShellScanError::Unclosed | ShellScanError::AmbiguousExpansion)
                        if scope == ShellScope::Parameter =>
                    {
                        record_unit(full, start..i, &mut continuations, scan, top)?;
                        i += 1;
                        start = i;
                        ws = true;
                        command_start = true;
                        after_compound = false;
                        allow_time = true;
                    }
                    Err(e) => return Err(e),
                }
            }
            b'&' if bytes.get(after_continuations(bytes, i + 1)) == Some(&b'>') => {
                scan.requires_explicit_allow = true;
                i = after_continuations(bytes, i + 1) + 1;
                ws = true;
                command_start = false;
                after_compound = false;
            }
            b'>' | b'<' | b')' => {
                scan.requires_explicit_allow = true;
                // A parameter word has no here-documents.
                i = if scope == ShellScope::Parameter {
                    i + 1
                } else {
                    redirect(bytes, i, &mut heredocs)?
                };
                ws = true;
                command_start = false;
                after_compound = false;
            }
            b'&' | b'|' | b';' | b'\n' => {
                if case_syntax {
                    continuations.clear();
                } else {
                    record_unit(full, start..i, &mut continuations, scan, top)?;
                }
                let next = after_continuations(bytes, i + 1);
                // `time` after `|` or `|&`, even on the next line, is a command
                // rather than a reserved word.
                allow_time = match b {
                    b'|' => bytes.get(next) == Some(&b'|'),
                    b'\n' => allow_time || !command_start,
                    _ => true,
                };
                i = if b == b'|' && matches!(bytes.get(next), Some(b'|' | b'&')) {
                    next + 1
                } else {
                    i + 1
                };
                if b == b'\n' {
                    for doc in heredocs.drain(..) {
                        let (body, end) = doc.consume(full, i, false)?;
                        if !doc.quoted {
                            parse_shell(body, depth + 1, scan, ShellScope::Heredoc)?;
                        }
                        i = end;
                    }
                }
                start = i;
                ws = true;
                command_start = true;
                after_compound = false;
            }
            _ => {
                ws = matches!(b, b' ' | b'\t');
                command_start &= ws;
                after_compound &= ws;
                i += 1;
            }
        }
    }
    if !heredocs.is_empty() || cases.is_open() {
        return Err(ShellScanError::Unclosed);
    }
    if !matches!(scope, ShellScope::Arithmetic | ShellScope::Heredoc) {
        record_unit(full, start..i, &mut continuations, scan, top)?;
    }
    if quote.is_some() {
        // An unterminated quote leaves the rest of the command unread.
        if scope != ShellScope::Parameter {
            return Err(ShellScanError::Unclosed);
        }
        scan.requires_explicit_allow = true;
    }
    Ok(())
}

fn parse_fragments(
    fragments: &mut Vec<Fragment<'_>>,
    depth: usize,
    scan: &mut ShellScan,
) -> Result<(), ShellScanError> {
    for (fragment, scope) in fragments.drain(..) {
        scan.requires_explicit_allow = true;
        parse_shell(&fragment, depth + 1, scan, scope)?;
    }
    Ok(())
}

/// Find the end of a `(` group or `((` arithmetic. A group starts its commands
/// with the here-documents of the enclosing line still pending, but a
/// substitution reads its own.
fn find_parens(
    full: &str,
    start: usize,
    depth: usize,
    pending_heredoc: bool,
    in_substitution: bool,
) -> Result<(&str, usize, ShellScope), ShellScanError> {
    let bytes = full.as_bytes();
    let after = after_continuations(bytes, start);
    if bytes.get(after) == Some(&b'(') {
        let scope = ShellScope::Arithmetic;
        let (sub, end) = find_delim(full, after + 1, b')', depth, scope, false, in_substitution)?;
        let end = after_continuations(bytes, end);
        if bytes.get(end) != Some(&b')') {
            return Err(ShellScanError::AmbiguousExpansion);
        }
        Ok((sub, end + 1, scope))
    } else {
        let scope = ShellScope::Subcommand;
        let (sub, end) = find_delim(
            full,
            start,
            b')',
            depth,
            scope,
            pending_heredoc,
            in_substitution,
        )?;
        Ok((sub, end, scope))
    }
}

fn shell_keyword(bytes: &[u8], mut i: usize, word: &[u8]) -> Option<usize> {
    for &b in word {
        if bytes.get(i) != Some(&b) {
            return None;
        }
        i = after_continuations(bytes, i + 1);
    }
    bytes.get(i).is_none_or(|&b| shell_word_end(b)).then_some(i)
}

fn compound_command_start(bytes: &[u8], i: usize) -> bool {
    match bytes.get(i) {
        Some(b'(') => true,
        Some(b'{') => brace_word_ends(bytes, i),
        _ => [
            b"if".as_slice(),
            b"while",
            b"until",
            b"for",
            b"case",
            b"select",
            b"[[",
        ]
        .iter()
        .any(|word| shell_keyword(bytes, i, word).is_some()),
    }
}

/// The end of a reserved word that a command may follow, and whether `time`
/// is still a reserved word after it. Bash reads `time` as one only where a
/// pipeline may start, so not after `|`, `|&`, or `coproc`.
fn command_prefix(
    full: &str,
    i: usize,
    depth: usize,
    allow_time: bool,
) -> Result<Option<(usize, bool)>, ShellScanError> {
    let bytes = full.as_bytes();
    if allow_time && let Some(mut end) = shell_keyword(bytes, i, b"time") {
        for option in [b"-p".as_slice(), b"--"] {
            end = shell_keyword(bytes, skip_blanks(bytes, end), option).unwrap_or(end);
        }
        return Ok(Some((end, true)));
    }
    if let Some(end) = shell_keyword(bytes, i, b"coproc") {
        let name = skip_blanks(bytes, end);
        if compound_command_start(bytes, name) {
            return Ok(Some((end, false)));
        }
        // Bash reads `name[...]` here, and the word after a NAME that no
        // compound command follows, as in an assignment.
        check_subscripts(full, name, depth)?;
        // `coproc NAME` names the coprocess only when a compound command follows.
        let word = word_end(full, name, depth)?;
        let open = skip_blanks(bytes, word);
        if !(word > name && open > word && compound_command_start(bytes, open)) {
            if word > name {
                check_subscripts(full, open, depth)?;
            }
            return Ok(Some((end, false)));
        }
        // An expansion in NAME runs before the compound command.
        if bytes[name..word]
            .iter()
            .any(|b| matches!(b, b'$' | b'`' | b'<' | b'>'))
        {
            return Err(ShellScanError::AmbiguousExpansion);
        }
        return Ok(Some((open, false)));
    }
    let prefix = [
        b"if".as_slice(),
        b"then",
        b"elif",
        b"else",
        b"while",
        b"until",
        b"do",
        b"!",
    ]
    .iter()
    .find_map(|word| shell_keyword(bytes, i, word));
    Ok(prefix.map(|end| (end, true)))
}

/// Bash starts a `for` or `select` loop body at `do`, or at `{` after
/// `for ((...))`, right after the header without a separator.
fn loop_body_start(full: &str, i: usize, depth: usize) -> Result<Option<usize>, ShellScanError> {
    let bytes = full.as_bytes();
    let Some(end) = shell_keyword(bytes, i, b"for").or_else(|| shell_keyword(bytes, i, b"select"))
    else {
        return Ok(None);
    };
    let mut header = skip_blanks(bytes, end);
    let arithmetic = bytes[i] == b'f'
        && bytes.get(header) == Some(&b'(')
        && bytes.get(after_continuations(bytes, header + 1)) == Some(&b'(');
    if arithmetic {
        header = find_parens(full, header + 1, depth + 1, false, false)?.1;
    } else {
        let name = header;
        while bytes
            .get(header)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            header = after_continuations(bytes, header + 1);
        }
        if header == name {
            return Ok(None);
        }
    }
    let body = skip_blanks(bytes, header);
    let starts = shell_keyword(bytes, body, b"do").is_some()
        || arithmetic && bytes.get(body) == Some(&b'{') && brace_word_ends(bytes, body);
    Ok(starts.then_some(body))
}

/// The end of the shell word at `i`.
fn word_end(full: &str, mut i: usize, depth: usize) -> Result<usize, ShellScanError> {
    let bytes = full.as_bytes();
    let mut quote = None;
    while let Some(&b) = bytes.get(i) {
        let sink = &mut |_| {};
        if step_shell_common(
            full,
            &mut i,
            &mut quote,
            depth,
            ShellScope::Subcommand,
            sink,
        )?
        .is_some()
        {
            continue;
        }
        if shell_word_end(b) {
            break;
        }
        i += 1;
    }
    Ok(i)
}

/// The end of a redirection at `i`, including its target word.
fn redirection_end(full: &str, i: usize, depth: usize) -> Result<Option<usize>, ShellScanError> {
    let bytes = full.as_bytes();
    let next = |j: usize| after_continuations(bytes, j + 1);
    let mut op = i;
    while bytes.get(op).is_some_and(u8::is_ascii_digit) {
        op = next(op);
    }
    // `{name}>file` stores the file descriptor in `name`.
    if op == i && bytes.get(op) == Some(&b'{') {
        let mut close = next(op);
        while bytes
            .get(close)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            close = next(close);
        }
        if close > next(op) && bytes.get(close) == Some(&b'}') {
            op = next(close);
        }
    }
    let (first, second) = (bytes.get(op), bytes.get(next(op)));
    let end = match (first, second) {
        (Some(b'<' | b'>'), Some(b'(')) => return Ok(None),
        (Some(b'<'), Some(b'<')) => {
            let third = next(next(op));
            if matches!(bytes.get(third), Some(b'<' | b'-')) {
                third + 1
            } else {
                third
            }
        }
        (Some(b'<'), Some(b'&' | b'>')) | (Some(b'>'), Some(b'>' | b'&' | b'|')) => next(op) + 1,
        (Some(b'<' | b'>'), _) => op + 1,
        (Some(b'&'), Some(b'>')) if op == i => {
            let third = next(next(op));
            if bytes.get(third) == Some(&b'>') {
                third + 1
            } else {
                third
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(word_end(full, skip_blanks(bytes, end), depth)?))
}

/// The end of a `[...]` subscript at `i`. Bash reads one as a single word up
/// to the matching `]`, where blanks and metacharacters neither end the word
/// nor start a comment, so such a subscript fails closed.
fn subscript_end(full: &str, mut i: usize, depth: usize) -> Result<usize, ShellScanError> {
    let bytes = full.as_bytes();
    let (mut quote, mut nest) = (None, 0usize);
    while bytes.get(i) == Some(&b'[') || nest > 0 {
        let b = *bytes.get(i).ok_or(ShellScanError::Unclosed)?;
        let sink = &mut |_| {};
        if step_shell_common(
            full,
            &mut i,
            &mut quote,
            depth,
            ShellScope::Subcommand,
            sink,
        )?
        .is_some()
        {
            continue;
        }
        match b {
            b'[' => nest += 1,
            b']' => nest -= 1,
            _ if shell_word_end(b) => return Err(ShellScanError::AmbiguousExpansion),
            _ => {}
        }
        i = after_continuations(bytes, i + 1);
    }
    Ok(i)
}

/// Check the `name[...]` subscripts that Bash reads in assignment positions:
/// the words after any leading redirections at the start of a command.
fn check_subscripts(full: &str, mut i: usize, depth: usize) -> Result<(), ShellScanError> {
    let bytes = full.as_bytes();
    let name = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    while let Some(end) = redirection_end(full, skip_blanks(bytes, i), depth)? {
        i = end;
    }
    loop {
        i = skip_blanks(bytes, i);
        if !bytes.get(i).is_some_and(|b| name(b) && !b.is_ascii_digit()) {
            return Ok(());
        }
        while bytes.get(i).is_some_and(name) {
            i = after_continuations(bytes, i + 1);
        }
        i = subscript_end(full, i, depth)?;
        i = match (bytes.get(i), bytes.get(after_continuations(bytes, i + 1))) {
            (Some(b'='), _) => i + 1,
            (Some(b'+'), Some(b'=')) => after_continuations(bytes, i + 1) + 1,
            _ => return Ok(()),
        };
        // Skip the assigned value; a compound array value is a parenthesized list.
        let value = after_continuations(bytes, i);
        if bytes.get(value) == Some(&b'(') {
            check_compound_value(full, value + 1, depth)?;
            let scope = ShellScope::Subcommand;
            i = find_delim(full, value + 1, b')', depth + 1, scope, false, false)?.1;
        }
        i = word_end(full, i, depth)?;
        if !matches!(bytes.get(i), Some(b' ' | b'\t')) {
            return Ok(());
        }
    }
}

/// Bash reads a word that starts with `[` in a compound array value, which
/// starts at `i` after `(`, like a subscript.
fn check_compound_value(full: &str, mut i: usize, depth: usize) -> Result<(), ShellScanError> {
    let bytes = full.as_bytes();
    let (mut quote, mut word_start) = (None, true);
    while let Some(&b) = bytes.get(i) {
        if word_start && b == b'[' {
            i = subscript_end(full, i, depth)?;
            word_start = false;
            continue;
        }
        let sink = &mut |_| {};
        if let Some(step) = step_shell_common(
            full,
            &mut i,
            &mut quote,
            depth,
            ShellScope::Subcommand,
            sink,
        )? {
            word_start &= matches!(step, ShellStep::Continuation);
            continue;
        }
        match b {
            b')' => return Ok(()),
            b'#' if word_start => i = next_newline(bytes, i),
            _ => {
                word_start = matches!(b, b' ' | b'\t' | b'\n');
                i += 1;
            }
        }
    }
    Err(ShellScanError::Unclosed)
}

/// The end of `name ()` or `function name [()]`, where a compound command starts.
fn function_header(bytes: &[u8], i: usize) -> Option<usize> {
    let keyword = shell_keyword(bytes, i, b"function");
    let name = keyword.map_or(i, |end| skip_blanks(bytes, end));
    // A word that starts with `#` is a comment.
    if bytes.get(name) == Some(&b'#') {
        return None;
    }
    let mut end = name;
    // `name[` starts a subscript word.
    while bytes.get(end).is_some_and(|&b| {
        !shell_word_end(b) && !matches!(b, b'\'' | b'"' | b'\\' | b'$' | b'`' | b'=' | b'[')
    }) {
        end = after_continuations(bytes, end + 1);
    }
    if end == name {
        return None;
    }
    let open = skip_blanks(bytes, end);
    // `@(`, `*(`, and the like start an extglob pattern word.
    if bytes.get(open) == Some(&b'(') && !(open == end && follows_pattern_operator(bytes, open)) {
        let close = skip_blanks(bytes, open + 1);
        if bytes.get(close) == Some(&b')') {
            return Some(close + 1);
        }
    }
    keyword.map(|_| end)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CondWord {
    /// The first word of a term, which a binary operator may follow.
    Lhs,
    /// A binary operator word such as `-eq`.
    Operator,
    Operand,
    Pattern,
    Regex,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CondPos {
    /// Where `(`, `!`, a unary operator, or a first word may start.
    Term,
    Before(CondWord),
    In(CondWord),
    /// Where `&&`, `||`, `)`, `]]`, or a binary operator may follow.
    AfterTerm,
}

/// Read a `[[ ... ]]` conditional from just after `[[` with Bash's grammar.
/// `#` after a blank starts a comment and `]]` always closes. The word after
/// `=~` keeps `|` and `(...)` groups, and `@(...)`-style groups continue any
/// word; a group's text up to its matching `)` is literal apart from quotes.
/// Bash pairs a group's parentheses without reading substitutions, so one in
/// a group fails closed, as does a parameter that holds parentheses, quotes,
/// or other expansions, and a newline where Bash would read the body of a
/// pending here-document.
fn find_cond_end<'a>(
    full: &'a str,
    mut i: usize,
    depth: usize,
    pending_heredoc: bool,
    on_fragment: &mut dyn FnMut(Fragment<'a>),
) -> Result<usize, ShellScanError> {
    const UNARY: &[u8] = b"abcdefghknoprstuvwxzGLNOSR";
    let bytes = full.as_bytes();
    let (mut quote, mut blank, mut word_end) = (None, true, true);
    let (mut pos, mut group) = (CondPos::Term, 0usize);
    while let Some(&b) = bytes.get(i) {
        if group > 0 && matches!(quote, None | Some(b'"')) {
            let at = after_continuations(bytes, i + 1);
            let next = bytes.get(at);
            if match b {
                b'\x60' => true,
                b'$' => match next {
                    Some(b'(' | b'[') => true,
                    // A plain `${name}` holds nothing that could pair differently.
                    Some(b'{') => {
                        bytes[at + 1..]
                            .iter()
                            .position(|&c| c == b'}')
                            .is_none_or(|len| {
                                bytes[at + 1..at + 1 + len]
                                    .iter()
                                    .any(|c| b"()'\"\\$`<>".contains(c))
                            })
                    }
                    _ => false,
                },
                b'<' | b'>' => quote.is_none() && next == Some(&b'('),
                _ => false,
            } {
                return Err(ShellScanError::AmbiguousExpansion);
            }
        }
        if let Some(step) = step_shell_common(
            full,
            &mut i,
            &mut quote,
            depth,
            ShellScope::Subcommand,
            on_fragment,
        )? {
            if !matches!(step, ShellStep::Continuation) {
                (blank, word_end) = (false, false);
                pos = match pos {
                    CondPos::Term => CondPos::In(CondWord::Lhs),
                    CondPos::Before(word) | CondPos::In(word) => CondPos::In(word),
                    CondPos::AfterTerm => CondPos::In(CondWord::Operator),
                };
            }
            continue;
        }
        if group > 0 {
            match b {
                b'(' => group += 1,
                b')' => group -= 1,
                _ => {}
            }
            i += 1;
            continue;
        }
        if b == b'\n' && pending_heredoc {
            return Err(ShellScanError::AmbiguousExpansion);
        }
        if b == b'#' && blank {
            i = next_newline(bytes, i);
            continue;
        }
        let extglob = b == b'(' && follows_pattern_operator(bytes, i);
        if let CondPos::In(word) = pos
            && shell_word_end(b)
            && !extglob
            && !(word == CondWord::Regex && matches!(b, b'(' | b'|'))
        {
            pos = if word == CondWord::Operator {
                CondPos::Before(CondWord::Operand)
            } else {
                CondPos::AfterTerm
            };
        }
        if !matches!(pos, CondPos::In(_)) && !matches!(b, b' ' | b'\t' | b'\n') {
            let keyword = |words: &[&[u8]]| words.iter().find_map(|w| shell_keyword(bytes, i, w));
            let (next, end) = match (pos, b) {
                // `)#` or `&&#` starts a comment, but such text may be a misread pattern.
                (_, b'#') if word_end => return Err(ShellScanError::AmbiguousExpansion),
                _ if word_end && let Some(end) = keyword(&[b"]]"]) => return Ok(end),
                (CondPos::Before(CondWord::Regex), b'(' | b'|') => {
                    (CondPos::In(CondWord::Regex), None)
                }
                // `!(` negates a group, or is one extglob word under `shopt -s extglob`.
                (CondPos::Term, b'!')
                    if bytes.get(after_continuations(bytes, i + 1)) == Some(&b'(') =>
                {
                    return Err(ShellScanError::AmbiguousExpansion);
                }
                (CondPos::Term, _) if let Some(end) = keyword(&[b"!"]) => {
                    (CondPos::Term, Some(end))
                }
                (CondPos::Term, b'-')
                    if let Some(end) = UNARY
                        .iter()
                        .find_map(|&op| shell_keyword(bytes, i, &[b'-', op])) =>
                {
                    (CondPos::Before(CondWord::Operand), Some(end))
                }
                (CondPos::AfterTerm, _) if let Some(end) = keyword(&[b"=~"]) => {
                    (CondPos::Before(CondWord::Regex), Some(end))
                }
                (CondPos::AfterTerm, _) if let Some(end) = keyword(&[b"==", b"=", b"!="]) => {
                    (CondPos::Before(CondWord::Pattern), Some(end))
                }
                (_, b')') => (CondPos::AfterTerm, None),
                (_, b'&' | b'|') => (CondPos::Term, None),
                (_, b'<' | b'>') => (CondPos::Before(CondWord::Operand), None),
                (_, b) if shell_word_end(b) => (pos, None),
                (CondPos::Term, _) => (CondPos::In(CondWord::Lhs), None),
                (CondPos::Before(word) | CondPos::In(word), _) => (CondPos::In(word), None),
                (CondPos::AfterTerm, _) => (CondPos::In(CondWord::Operator), None),
            };
            pos = next;
            if let Some(end) = end {
                i = end;
                (blank, word_end) = (false, true);
                continue;
            }
        }
        if b == b'('
            && (pos == CondPos::In(CondWord::Regex) || extglob && matches!(pos, CondPos::In(_)))
        {
            group = 1;
        }
        blank = matches!(b, b' ' | b'\t' | b'\n');
        word_end = group == 0 && !matches!(pos, CondPos::In(_)) && shell_word_end(b);
        i += 1;
    }
    Err(ShellScanError::Unclosed)
}

/// The byte before `i`, skipping line continuations.
fn byte_before(bytes: &[u8], mut i: usize) -> Option<u8> {
    while i >= 2 && bytes.get(i - 2..i) == Some(b"\\\n") {
        i -= 2;
    }
    i.checked_sub(1).map(|p| bytes[p])
}

fn follows_pattern_operator(bytes: &[u8], i: usize) -> bool {
    matches!(
        byte_before(bytes, i),
        Some(b'?' | b'*' | b'+' | b'@' | b'!')
    )
}

enum CasePhase {
    Subject {
        word: bool,
    },
    In,
    Pattern {
        started: bool,
        word: bool,
        nested: usize,
    },
    Body,
}

impl CasePhase {
    fn pattern() -> Self {
        Self::Pattern {
            started: false,
            word: false,
            nested: 0,
        }
    }
}

#[derive(Default)]
struct CaseScan(Vec<(usize, CasePhase)>);

#[derive(Clone, Copy)]
enum CaseStep {
    Syntax,
    Arm,
    Terminator,
    End(usize),
}

impl CaseStep {
    fn position(self, first: u8) -> (bool, bool, bool) {
        match self {
            Self::Syntax => (shell_word_end(first), false, false),
            Self::Arm => (true, true, false),
            Self::Terminator => (true, false, false),
            Self::End(_) => (false, false, true),
        }
    }
}

impl CaseScan {
    fn is_open(&self) -> bool {
        !self.0.is_empty()
    }

    fn in_syntax(&self) -> bool {
        matches!(
            self.0.last(),
            Some((
                _,
                CasePhase::Subject { .. } | CasePhase::In | CasePhase::Pattern { .. }
            ))
        )
    }

    fn word(&mut self, ws: bool) -> Result<(), ShellScanError> {
        match self.0.last_mut().map(|(_, phase)| phase) {
            Some(CasePhase::Subject { word }) => *word = true,
            Some(CasePhase::Pattern {
                started,
                word,
                nested,
            }) => {
                if ws && *word && *nested == 0 {
                    return Err(ShellScanError::AmbiguousExpansion);
                }
                *started = true;
                *word = true;
            }
            Some(CasePhase::In) => return Err(ShellScanError::AmbiguousExpansion),
            _ => {}
        }
        Ok(())
    }

    fn step(
        &mut self,
        bytes: &[u8],
        i: &mut usize,
        ws: bool,
        command_start: bool,
        after_compound: bool,
    ) -> Result<Option<CaseStep>, ShellScanError> {
        let b = bytes[*i];
        if b == b'#' && ws {
            return Ok(None);
        }
        let frame = self.0.last_mut();
        if frame
            .as_ref()
            .is_none_or(|(_, phase)| matches!(phase, CasePhase::Body))
            && command_start
            && let Some(end) = shell_keyword(bytes, *i, b"case")
        {
            self.0.push((*i, CasePhase::Subject { word: false }));
            *i = end;
            return Ok(Some(CaseStep::Syntax));
        }
        let Some((start, phase)) = frame else {
            return Ok(None);
        };
        match phase {
            CasePhase::Subject { word } => {
                if matches!(b, b' ' | b'\t' | b'\n') {
                    if *word {
                        *phase = CasePhase::In;
                    } else if b == b'\n' {
                        return Err(ShellScanError::AmbiguousExpansion);
                    }
                    return Ok(None);
                }
                if shell_word_end(b) {
                    return Err(ShellScanError::AmbiguousExpansion);
                }
                *word = true;
            }
            CasePhase::In => {
                if matches!(b, b' ' | b'\t' | b'\n') {
                    return Ok(None);
                }
                *i = shell_keyword(bytes, *i, b"in").ok_or(ShellScanError::AmbiguousExpansion)?;
                *phase = CasePhase::pattern();
                return Ok(Some(CaseStep::Syntax));
            }
            CasePhase::Pattern {
                started,
                word,
                nested,
            } => match b {
                b' ' | b'\t' | b'\n' => return Ok(None),
                b'e' if !*started && let Some(end) = shell_keyword(bytes, *i, b"esac") => {
                    let start = *start;
                    self.0.pop();
                    *i = end;
                    return Ok(Some(CaseStep::End(start)));
                }
                b'(' if !*started => *started = true,
                b'(' if *word && !ws && follows_pattern_operator(bytes, *i) => *nested += 1,
                b')' if *nested > 0 => *nested -= 1,
                b')' if *word => {
                    *phase = CasePhase::Body;
                    *i += 1;
                    return Ok(Some(CaseStep::Arm));
                }
                b'|' if *nested > 0 => {}
                b'|' if *word => *word = false,
                b if shell_word_end(b) => return Err(ShellScanError::AmbiguousExpansion),
                _ => self.word(ws)?,
            },
            CasePhase::Body => {
                if (command_start || after_compound)
                    && let Some(end) = shell_keyword(bytes, *i, b"esac")
                {
                    let start = *start;
                    self.0.pop();
                    *i = end;
                    return Ok(Some(CaseStep::End(start)));
                }
                if b == b')' {
                    return Err(ShellScanError::Unclosed);
                }
                if b == b';' {
                    let next = after_continuations(bytes, *i + 1);
                    let end = match bytes.get(next) {
                        Some(b'&') => Some(next + 1),
                        Some(b';') => {
                            let after = after_continuations(bytes, next + 1);
                            Some(if bytes.get(after) == Some(&b'&') {
                                after + 1
                            } else {
                                next + 1
                            })
                        }
                        _ => None,
                    };
                    if let Some(end) = end {
                        *phase = CasePhase::pattern();
                        *i = end;
                        return Ok(Some(CaseStep::Terminator));
                    }
                }
                return Ok(None);
            }
        }
        *i += 1;
        Ok(Some(CaseStep::Syntax))
    }
}

/// Find the unquoted `close` that ends a group or substitution. Inside a
/// substitution Bash also ends a here-document body at a line that only
/// starts with the delimiter; inside a group, the first line break reads the
/// bodies of here-documents still pending from the enclosing line.
fn find_delim(
    full: &str,
    start: usize,
    close: u8,
    depth: usize,
    scope: ShellScope,
    pending_heredoc: bool,
    in_substitution: bool,
) -> Result<(&str, usize), ShellScanError> {
    check_depth(depth)?;
    let (bytes, mut i, mut quote, mut ws, mut command_start) =
        (full.as_bytes(), start, None, true, true);
    let (mut nest, mut after_compound, mut heredocs) = (0, false, Vec::new());
    let (mut allow_time, mut loop_body) = (true, None);
    let mut cases = CaseScan::default();
    while let Some(&b) = bytes.get(i) {
        if loop_body == Some(i) {
            (ws, command_start, after_compound, allow_time) = (true, true, false, true);
        }
        if let Some(step) = step_shell_common(full, &mut i, &mut quote, depth, scope, &mut |_| {})?
        {
            if !matches!(step, ShellStep::Continuation) {
                cases.word(ws)?;
                ws = false;
                command_start = false;
                after_compound = false;
            }
            continue;
        }
        let pending = pending_heredoc || !heredocs.is_empty();
        if scope == ShellScope::Subcommand {
            if let Some(step) = cases.step(bytes, &mut i, ws, command_start, after_compound)? {
                (ws, command_start, after_compound) = step.position(b);
                allow_time = true;
                continue;
            }
            if !cases.in_syntax() && command_start {
                check_subscripts(full, i, depth)?;
                if let Some(body) = loop_body_start(full, i, depth)? {
                    loop_body = Some(body);
                }
                if let Some((end, time)) = command_prefix(full, i, depth, allow_time)?
                    .or_else(|| function_header(bytes, i).map(|end| (end, true)))
                {
                    i = end;
                    allow_time = time;
                    ws = bytes[end - 1] == b')';
                    continue;
                }
                if let Some(end) = shell_keyword(bytes, i, b"[[") {
                    i = find_cond_end(full, end, depth, pending, &mut |_| {})?;
                    ws = false;
                    command_start = false;
                    after_compound = true;
                    continue;
                }
            }
        }
        if b == close
            && (close == b')' || ((command_start || after_compound) && brace_word_ends(bytes, i)))
        {
            if nest == 0 {
                if !heredocs.is_empty() || cases.is_open() {
                    return Err(ShellScanError::Unclosed);
                }
                return Ok((&full[start..i], i + 1));
            }
            nest -= 1;
        } else if scope == ShellScope::Arithmetic {
            nest += usize::from(b == b'(');
        } else {
            match b {
                b'#' if ws => {
                    i = next_newline(bytes, i);
                    continue;
                }
                b'(' => {
                    if byte_before(bytes, i) == Some(b'=') {
                        check_compound_value(full, i + 1, depth)?;
                    }
                    i = find_parens(full, i + 1, depth + 1, pending, in_substitution)?.1;
                    // `)` ends a word after a subshell, but not in `a=(x)#` or `@(x)#`.
                    command_start = false;
                    after_compound = true;
                    continue;
                }
                b'{' if command_start && brace_word_ends(bytes, i) => {
                    let sub = ShellScope::Subcommand;
                    i = find_delim(full, i + 1, b'}', depth + 1, sub, pending, in_substitution)?.1;
                    ws = false;
                    command_start = false;
                    after_compound = true;
                    continue;
                }
                b'<' | b'>' => {
                    i = redirect(bytes, i, &mut heredocs)?;
                    ws = true;
                    command_start = false;
                    after_compound = false;
                    continue;
                }
                b'\n' => {
                    if pending_heredoc {
                        return Err(ShellScanError::AmbiguousExpansion);
                    }
                    i += 1;
                    for doc in heredocs.drain(..) {
                        i = doc.consume(full, i, in_substitution)?.1;
                    }
                    // `time` on the line after `|` is a command.
                    allow_time |= !command_start;
                    ws = true;
                    command_start = true;
                    after_compound = false;
                    continue;
                }
                b' ' | b'\t' => ws = true,
                _ => {
                    // A brace group can close immediately after a compound command.
                    if ws {
                        after_compound = command_start
                            && (shell_keyword(bytes, i, b"fi").is_some()
                                || shell_keyword(bytes, i, b"done").is_some());
                    }
                    ws = shell_word_end(b);
                    command_start = matches!(b, b';' | b'&' | b'|');
                    if b == b'|' {
                        // `time` after `|` or `|&` is a command.
                        let next = after_continuations(bytes, i + 1);
                        allow_time = bytes.get(next) == Some(&b'|');
                        if matches!(bytes.get(next), Some(b'|' | b'&')) {
                            i = next;
                        }
                    } else if command_start {
                        allow_time = true;
                    }
                }
            }
        }
        i += 1;
    }
    Err(ShellScanError::Unclosed)
}

fn step_heredoc<'a>(
    full: &'a str,
    i: &mut usize,
    depth: usize,
    on_fragment: &mut dyn FnMut(Fragment<'a>),
) -> Result<(), ShellScanError> {
    let bytes = full.as_bytes();
    let b = bytes[*i];
    if b == b'\\' && matches!(bytes.get(*i + 1), Some(b'$' | b'\x60' | b'\\' | b'\n')) {
        *i += 2;
        return Ok(());
    }
    let next = after_continuations(bytes, *i + 1);
    if b == b'$' {
        if step_pid_or_legacy(bytes, next, i)? {
            return Ok(());
        }
        if bytes.get(next) == Some(&b'{') {
            // The word's separator scan reports an unquoted `<(`.
            let quotes = ParamQuotes::Heredoc;
            step_parameter(full, next + 1, i, depth, quotes, false, on_fragment)?;
            return Ok(());
        }
    }
    if let Some(fragment) = step_substitution(full, i, next, depth, false, false)? {
        on_fragment(fragment);
    } else {
        *i += 1;
    }
    Ok(())
}

struct ParamWord {
    end: usize,
    boundary: Option<usize>,
    separator: bool,
    evaluates_value: bool,
}

/// Whether the parameter at `body` evaluates a variable's value as code:
/// indirection, a subscript, a substring offset, or a prompt transform.
fn evaluates_value(bytes: &[u8], body: usize) -> bool {
    let mut i = after_continuations(bytes, body);
    match bytes.get(i) {
        Some(b'!') => return true,
        Some(b'#')
            if bytes
                .get(after_continuations(bytes, i + 1))
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') =>
        {
            i = after_continuations(bytes, i + 1);
        }
        _ => {}
    }
    let name = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    if bytes.get(i).is_some_and(name) {
        while bytes.get(i).is_some_and(name) {
            i = after_continuations(bytes, i + 1);
        }
    } else {
        i = after_continuations(bytes, i + 1);
    }
    // Only these subscripts skip arithmetic evaluation.
    if matches!(bytes.get(i..i + 3), Some(b"[@]" | b"[*]")) {
        i = after_continuations(bytes, i + 3);
    }
    let next = bytes.get(after_continuations(bytes, i + 1));
    match bytes.get(i) {
        Some(b'[') => true,
        Some(b'@') => next == Some(&b'P'),
        Some(b':') => !matches!(next, Some(b'-' | b'=' | b'?' | b'+')),
        _ => false,
    }
}

/// The end of a single-quoted span that starts at `start`, failing closed if
/// the span holds any byte from `ambiguous`.
fn quoted_span_end(bytes: &[u8], start: usize, ambiguous: &[u8]) -> Result<usize, ShellScanError> {
    let len = bytes[start..]
        .iter()
        .position(|&c| c == b'\'')
        .ok_or(ShellScanError::Unclosed)?;
    if bytes[start..start + len]
        .iter()
        .any(|c| ambiguous.contains(c))
    {
        return Err(ShellScanError::AmbiguousExpansion);
    }
    Ok(start + len + 1)
}

/// Read a parameter word with Bash's parser rules: a backslash escapes the next
/// byte, and apostrophes quote unless inside a nested double-quoted string.
/// Arithmetic can still expand substitutions that start inside apostrophes.
fn find_param_end<'a>(
    full: &'a str,
    body: usize,
    depth: usize,
    mut quotes: ParamQuotes,
    allow_process: bool,
    on_fragment: &mut dyn FnMut(Fragment<'a>),
) -> Result<ParamWord, ShellScanError> {
    // POSIX mode reads apostrophes in a double-quoted `${...}` literally, so
    // they must not hide bytes that could move the word's end.
    const DOUBLE_QUOTED_SPAN: &[u8] = b"}\"$`\\";
    let bytes = full.as_bytes();
    let (mut i, mut quote, mut enclosing) = (body, None, Vec::new());
    let (mut boundary, mut separator) = (None, false);
    let mut evaluates = evaluates_value(bytes, body);
    check_parameter_form(bytes, body)?;
    while let Some(&b) = bytes.get(i) {
        let next = after_continuations(bytes, i + 1);
        let quoted = quotes != ParamQuotes::Unquoted;
        if b == b'\\' && quote != Some(b'\'') {
            // In a here-document, a pattern word's nested `"..."` ends at `\"`.
            if quotes == ParamQuotes::Heredoc
                && quote == Some(b'"')
                && bytes.get(i + 1) == Some(&b'"')
            {
                return Err(ShellScanError::AmbiguousExpansion);
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if b == b'$' {
            // A quoted word may read `$$'...'` as `$` and `$'...'`, and expand
            // the decoded text again.
            if quoted
                && bytes.get(next) == Some(&b'$')
                && bytes.get(after_continuations(bytes, next + 1)) == Some(&b'\'')
            {
                return Err(ShellScanError::AmbiguousExpansion);
            }
            if step_pid_or_legacy(bytes, next, &mut i)? {
                continue;
            }
            if bytes.get(next) == Some(&b'{') && quote != Some(b'\'') {
                check_parameter_form(bytes, next + 1)?;
                evaluates |= evaluates_value(bytes, next + 1);
                let inner = if quote == Some(b'"') {
                    ParamQuotes::Double
                } else {
                    quotes
                };
                enclosing.push((quote.take(), quotes));
                quotes = inner;
                i = next + 1;
                continue;
            }
            if bytes.get(next) == Some(&b'\'') && quote.is_none() {
                // Escapes in `$'...'` can hide quotes and substitutions, and
                // Bash may still run `<(`/`>(` in it when the word is quoted.
                let ambiguous: &[u8] = if quoted { DOUBLE_QUOTED_SPAN } else { b"$`\\" };
                let end = quoted_span_end(bytes, next + 1, ambiguous)?;
                if quoted
                    && bytes[next + 1..end]
                        .windows(2)
                        .any(|w| matches!(w, [b'<' | b'>', b'(']))
                {
                    return Err(ShellScanError::AmbiguousExpansion);
                }
                i = end;
                continue;
            }
        }
        if quote == Some(b'\'') {
            // The next apostrophe ends the quote even if a substitution runs past it.
            let close = bytes[i..].iter().position(|&c| c == b'\'').map(|n| i + n);
            let mut end = i;
            match step_substitution(full, &mut end, next, depth, false, true) {
                Ok(Some(fragment)) => {
                    on_fragment(fragment);
                    if close.is_some_and(|c| end <= c) {
                        i = end;
                        continue;
                    }
                }
                Ok(None) | Err(ShellScanError::Unclosed) => {}
                Err(e) => return Err(e),
            }
        } else {
            // In nested `"..."` within a quoted word, Bash removes backslashes
            // from a backtick body by rules the scanner does not model; only
            // `\$` reads the same either way.
            if b == b'\x60' && quoted && quote == Some(b'"') {
                let end = find_backtick(full, i + 1, true)?.1;
                let body = &bytes[i + 1..end - 1];
                if body
                    .iter()
                    .enumerate()
                    .any(|(k, &c)| c == b'\\' && body.get(k + 1) != Some(&b'$'))
                {
                    return Err(ShellScanError::AmbiguousExpansion);
                }
            }
            if let Some(fragment) = step_substitution(
                full,
                &mut i,
                next,
                depth,
                // Outside nested `"..."`, a backtick body keeps `\"`.
                quote == Some(b'"'),
                // `<(` inside a nested `"..."` is literal text.
                allow_process && quote.is_none(),
            )? {
                on_fragment(fragment);
                continue;
            }
        }

        match b {
            b'"' if quote != Some(b'\'') => {
                let mut before = i;
                while before >= 2 && bytes.get(before - 2..before) == Some(b"\\\n") {
                    before -= 2;
                }
                // POSIX mode pairs these quotes differently only in a double-quoted word.
                if quotes == ParamQuotes::Double
                    && (before
                        .checked_sub(1)
                        .is_some_and(|p| matches!(bytes[p], b'$' | b'<' | b'>'))
                        || matches!(bytes.get(next), Some(b'$' | b'<' | b'>')))
                {
                    return Err(ShellScanError::AmbiguousExpansion);
                }
                quote = if quote == Some(b'"') {
                    None
                } else {
                    Some(b'"')
                };
            }
            b'\'' if quote.is_none() && quoted => {
                i = quoted_span_end(bytes, i + 1, DOUBLE_QUOTED_SPAN)?;
                continue;
            }
            b'\'' if quote != Some(b'"') => {
                quote = if quote == Some(b'\'') {
                    None
                } else {
                    Some(b'\'')
                };
            }
            b'}' if quote.is_none() => match enclosing.pop() {
                Some((outer_quote, outer_quotes)) => {
                    quote = outer_quote;
                    quotes = outer_quotes;
                }
                None => {
                    return Ok(ParamWord {
                        end: i + 1,
                        boundary,
                        separator,
                        evaluates_value: evaluates,
                    });
                }
            },
            b'&' | b'|' | b';' | b'\n' | b'(' | b')' if quote.is_none() => {
                boundary.get_or_insert(i + 1);
                separator = true;
            }
            b' ' | b'\t' if quote.is_none() => {
                boundary.get_or_insert(i + 1);
            }
            _ => {}
        }
        i += 1;
    }
    Err(ShellScanError::Unclosed)
}

fn find_backtick(
    full: &str,
    start: usize,
    in_double_quotes: bool,
) -> Result<(Cow<'_, str>, usize), ShellScanError> {
    let (bytes, mut i, mut last, mut unescaped) = (full.as_bytes(), start, start, String::new());
    while let Some(&b) = bytes.get(i) {
        match (b, bytes.get(i + 1).copied()) {
            (b'\x60', _) => {
                let body = if last == start {
                    Cow::Borrowed(&full[start..i])
                } else {
                    unescaped.push_str(&full[last..i]);
                    Cow::Owned(unescaped)
                };
                return Ok((body, i + 1));
            }
            (b'\\', Some(next)) => {
                if matches!(next, b'$' | b'\x60' | b'\\' | b'\n')
                    || in_double_quotes && next == b'"'
                {
                    unescaped.push_str(&full[last..i]);
                    if next != b'\n' {
                        unescaped.push(char::from(next));
                    }
                    last = i + 2;
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    Err(ShellScanError::Unclosed)
}

fn record_unit(
    full: &str,
    range: std::ops::Range<usize>,
    continuations: &mut Vec<usize>,
    scan: &mut ShellScan,
    top: bool,
) -> Result<(), ShellScanError> {
    let raw = &full[range.clone()];
    let mut normalized = String::new();
    let unit = if continuations.is_empty() {
        raw.trim()
    } else {
        let mut start = range.start;
        for at in continuations.drain(..) {
            normalized.push_str(&full[start..at]);
            start = at + 2;
        }
        normalized.push_str(&full[start..range.end]);
        normalized.trim()
    };
    if !unit.is_empty() {
        if unit != raw.trim() {
            scan.inner.push(raw.trim().into());
        }
        (if top {
            &mut scan.units
        } else {
            &mut scan.inner
        })
        .push(unit.into());
        strip_leading_env(unit, &mut scan.inner)?;
    }
    Ok(())
}

fn strip_leading_env(unit: &str, inner: &mut Vec<String>) -> Result<(), ShellScanError> {
    let (bytes, mut idx, mut stripped) = (unit.as_bytes(), 0, false);
    loop {
        while matches!(bytes.get(idx), Some(b' ' | b'\t')) {
            idx += 1;
        }
        // `time` before a command name also runs it, reserved word or not.
        if let Some(end) = command_prefix(unit, idx, 0, true)?
            .map(|(end, _)| end)
            .or_else(|| function_header(bytes, idx))
        {
            idx = end;
            stripped = true;
            continue;
        }
        let Some(&first) = bytes.get(idx) else { break };
        if !(first.is_ascii_alphabetic() || first == b'_') {
            break;
        }
        let mut end = idx + 1;
        while bytes
            .get(end)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            end += 1;
        }
        let mut i = match (bytes.get(end), bytes.get(end + 1)) {
            (Some(b'='), _) => end + 1,
            (Some(b'+'), Some(b'=')) => end + 2,
            _ => break,
        };
        let mut quote = None;
        while let Some(&b) = bytes.get(i) {
            if let Some(step) = step_shell_common(
                unit,
                &mut i,
                &mut quote,
                0,
                ShellScope::Subcommand,
                &mut |_| {},
            )? {
                if let ShellStep::Parameter {
                    boundary: Some(boundary),
                    ..
                } = step
                {
                    // Keep both the actual suffix and the possible command inside the word.
                    inner.push(unit[boundary..].trim_start().into());
                }
                continue;
            }
            if matches!(b, b' ' | b'\t') {
                break;
            }
            i += 1;
        }
        stripped = true;
        idx = i;
    }
    let rest = unit[idx..].trim();
    if stripped && !rest.is_empty() {
        inner.push(rest.into());
    }
    Ok(())
}

fn dns_name(host: &str) -> bool {
    host.split('.').all(|l| {
        !l.is_empty()
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn http_host(url: &str) -> Option<&str> {
    let (scheme, tail) = url.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        || url.contains('\\')
        || url.bytes().any(|b| b.is_ascii_control())
    {
        return None;
    }
    let auth = tail.split(['/', '?', '#']).next()?.rsplit('@').next()?;
    let host = match auth.split_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => h,
        Some(_) => return None,
        None => auth,
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    dns_name(host).then_some(host)
}

fn normalize_mcp(n: &str) -> String {
    if n == "*" || n.starts_with("mcp__") {
        n.into()
    } else {
        format!("mcp__{}", n.replace(':', "__"))
    }
}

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
pub(crate) struct RuleTier(pub(crate) HashMap<Action, Vec<ParsedRule>>);

impl RuleTier {
    fn compile(sels: &[String]) -> Result<Self, PermissionRuleError> {
        let mut t = Self::default();
        for s in sels {
            let r = ParsedRule::parse(s)?;
            t.0.entry(r.action.clone()).or_default().push(r);
        }
        Ok(t)
    }
    pub(crate) fn for_action(&self, a: &Action) -> &[ParsedRule] {
        self.0.get(a).map_or(&[], Vec::as_slice)
    }
    pub(crate) fn matches(&self, subs: &[Subject]) -> bool {
        self.matching(subs, true).is_some()
    }
    fn matching(&self, subs: &[Subject], restrictive: bool) -> Option<&ParsedRule> {
        subs.iter().find_map(|s| {
            let aliased = match &s.action {
                Action::Grep | Action::Glob => self.for_action(&Action::Read),
                a if a.as_str() == "write" => self.for_action(&Action::Edit),
                _ => &[],
            };
            self.for_action(&s.action).iter().chain(aliased).find(|r| {
                (restrictive
                    && r.action == Action::Bash
                    && matches!(&s.target, Target::Shell(sh) if sh.unanalyzable))
                    || r.matches_target(&s.target)
            })
        })
    }
}

impl Default for PermissionPolicy {
    fn default() -> Self {
        Self::with_mode(PermissionModel::Default)
    }
}
impl PermissionPolicy {
    pub fn compile(spec: PermissionRuleSpec) -> Result<Self, PermissionRuleError> {
        let dirs = spec
            .additional_directories
            .iter()
            .map(|p| {
                if !p.is_absolute() {
                    return Err(PermissionRuleError::Directory(
                        p.clone(),
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "expected an absolute path",
                        ),
                    ));
                }
                p.canonicalize()
                    .map_err(|e| PermissionRuleError::Directory(p.clone(), e))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            deny: RuleTier::compile(&spec.deny)?,
            ask: RuleTier::compile(&spec.ask)?,
            allow: RuleTier::compile(&spec.allow)?,
            spec,
            additional_directories: dirs,
        })
    }
    getters! { pub fn default_mode -> PermissionModel: |s| s.spec.default_mode; }
    /// A policy without rules that runs in mode `m`.
    pub fn with_mode(m: PermissionModel) -> Self {
        Self::compile(PermissionRuleSpec {
            default_mode: m,
            ..Default::default()
        })
        .unwrap_or_else(|e| unreachable!("an empty permission spec compiles: {e}"))
    }
    pub fn resolve_subject_path(p: &Path) -> Option<PathBuf> {
        resolve_path(p).ok()
    }
    pub(crate) fn decision(&self, m: PermissionModel, subs: &[Subject]) -> Option<Mode> {
        self.decision_with_rules(m, subs, |_, _| {})
    }
    pub(crate) fn decision_with_rules(
        &self,
        m: PermissionModel,
        subs: &[Subject],
        mut matched: impl FnMut(&str, &str),
    ) -> Option<Mode> {
        if !(m == PermissionModel::Bypass && self.spec.bypass_ignores_deny)
            && let Some(r) = self.deny.matching(subs, true)
        {
            matched("deny", &r.selector);
            return Some(Mode::Deny);
        }
        let unanalyzable = subs
            .iter()
            .any(|s| matches!(&s.target, Target::Shell(sh) if sh.unanalyzable));
        if let Some(r) = self.ask.matching(subs, true) {
            matched("ask", &r.selector);
            if !unanalyzable {
                return Some(m.resolve_ask());
            }
        }
        if unanalyzable {
            return Some(if m == PermissionModel::DontAsk {
                Mode::Deny
            } else {
                Mode::Ask
            });
        }
        let compound = || {
            subs.iter().filter_map(|s| match &s.target {
                Target::Shell(sh) if sh.is_compound() => Some(sh),
                _ => None,
            })
        };
        let rules = self.allow.for_action(&Action::Bash);
        if compound().next().is_some() {
            if !compound().all(|sh| sh.allowed_by(rules)) {
                return None;
            }
            for sh in compound() {
                if let Some(r) = rules.iter().find(|r| r.explicitly_allows_command(&sh.full)) {
                    matched("allow", &r.selector);
                } else {
                    for u in &sh.units {
                        if let Some(r) = rules.iter().find(|r| r.matches_command(u)) {
                            matched("allow", &r.selector);
                        }
                    }
                }
            }
            Some(Mode::Allow)
        } else {
            let r = self.allow.matching(subs, false)?;
            matched("allow", &r.selector);
            Some(Mode::Allow)
        }
    }
    fn live_decision(&self, m: PermissionModel, subs: &[Subject]) -> Option<Mode> {
        if subs
            .iter()
            .any(|s| matches!(s.target, Target::Directory { .. }))
            && let Some(p) = self.refresh_selectors(&mut resolve_path)
        {
            return p.decision(m, subs);
        }
        self.decision(m, subs)
    }
    pub(crate) fn refresh_selectors(&self, resolve: &mut PathResolver<'_>) -> Option<Self> {
        let mut upd: Option<Self> = None;
        for (idx, tier) in [&self.deny, &self.ask, &self.allow].into_iter().enumerate() {
            for (pos, r) in tier
                .for_action(&Action::ExternalDirectory)
                .iter()
                .enumerate()
            {
                let Pattern::Directory { raw, canonical, .. } = &r.pattern else {
                    continue;
                };
                let res = resolve(raw).ok();
                if *canonical != res {
                    let next = upd.get_or_insert_with(|| self.clone());
                    if let Some(Pattern::Directory { canonical: c, .. }) =
                        [&mut next.deny, &mut next.ask, &mut next.allow][idx]
                            .0
                            .get_mut(&Action::ExternalDirectory)
                            .and_then(|v| v.get_mut(pos))
                            .map(|r| &mut r.pattern)
                    {
                        *c = res;
                    }
                }
            }
        }
        upd
    }
    pub(crate) fn resource_rule(
        &self,
        m: PermissionModel,
        a: &Action,
        r: &Resource,
        wd: Option<&Path>,
    ) -> Option<Mode> {
        self.live_decision(m, &[Subject::new(a.clone(), r, wd)])
    }
    pub(crate) fn resource_fallback(&self, m: PermissionModel, a: &Action, r: &Resource) -> Mode {
        if *a == Action::ExternalDirectory
            && let Resource::Path(t) = r
            && let p = Path::new(grant_directory(t))
            && clean_absolute(p)
            && resolve_path(p).is_ok_and(|res| {
                self.spec
                    .additional_directories
                    .iter()
                    .filter_map(|d| resolve_path(d).ok())
                    .any(|d| res.starts_with(d))
            })
        {
            return Mode::Allow;
        }
        m.fallback(
            matches!(a, Action::Read | Action::Grep | Action::Glob),
            *a == Action::Edit || a.as_str() == "write",
        )
    }
    pub fn evaluate_resource(&self, a: &Action, r: &Resource, wd: Option<&Path>) -> Mode {
        let m = self.default_mode();
        self.resource_rule(m, a, r, wd)
            .unwrap_or_else(|| self.resource_fallback(m, a, r))
    }
    pub fn evaluate_invocation(&self, inv: &Invocation, wd: Option<&Path>) -> InvocationDecision {
        self.invocation_decision(self.default_mode(), inv, wd)
    }
    pub(crate) fn invocation_decision(
        &self,
        m: PermissionModel,
        inv: &Invocation,
        wd: Option<&Path>,
    ) -> InvocationDecision {
        let (a, r) = inv.permission();
        let mode = self
            .live_decision(m, &invocation_subjects(inv, wd))
            .unwrap_or_else(|| {
                if a == Action::Tool {
                    m.fallback(
                        inv.fallback == Mode::Allow,
                        inv.operation()
                            .is_some_and(|op| op == Action::Edit || op.as_str() == "write"),
                    )
                } else {
                    self.resource_fallback(m, &a, &r)
                }
            });
        InvocationDecision {
            mode,
            subject: inv.primary.clone(),
        }
    }
    pub(crate) fn combined_resource(
        &self,
        m: PermissionModel,
        a: &Action,
        r: &Resource,
        inv: Option<&Invocation>,
        wd: Option<&Path>,
    ) -> Mode {
        let mut subs = vec![Subject::new(a.clone(), r, wd)];
        if let Some(i) = inv {
            subs.extend(invocation_subjects(i, wd));
        }
        self.live_decision(m, &subs).unwrap_or_else(|| {
            if let Some(i) = inv
                && matches!(a, Action::Custom(_))
                && i.fallback == Mode::Allow
            {
                m.fallback(true, false)
            } else {
                self.resource_fallback(m, a, r)
            }
        })
    }
}

fn invocation_subjects(inv: &Invocation, wd: Option<&Path>) -> Vec<Subject> {
    let mut p = HashMap::new();
    resolved_invocation_subjects(inv, wd, &mut |x| resolve_once(&mut p, x, &resolve_path))
}

pub(crate) fn resolved_invocation_subjects(
    inv: &Invocation,
    wd: Option<&Path>,
    resolve: &mut PathResolver<'_>,
) -> Vec<Subject> {
    let mut subs: Vec<_> = inv
        .subjects
        .iter()
        .map(|s| {
            let (a, r) = s.permission();
            Subject::resolve(a, &r, wd, resolve)
        })
        .collect();
    if let Some((a, r)) = &inv.resource {
        subs.push(Subject::resolve(a.clone(), r, wd, resolve));
    } else if inv.primary.target == PermissionTarget::Tool
        && let Some(action) = inv.operation()
    {
        subs.push(Subject {
            action,
            target: Target::Unspecified,
        });
    }
    subs
}
