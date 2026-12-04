use std::collections::HashSet;

use crate::app::config::{PermissionsFile, PermissionsStore, compile_effective_policy};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection as _, Row as _, SqliteConnection};

use super::{Path, Plan, Table, Toml, exists, invalid, read_toml, require_table};
use crate::migration::MigrationTargets;
use crate::migration::backup::ArtifactKind;
use crate::migration::db_v1_to_v2::StagingDbCopy;
use crate::migration::error::{MigrationError, Result};

const BUCKETS: [&str; 3] = ["deny", "ask", "allow"];

impl Plan {
    pub(super) async fn permissions(
        &mut self,
        targets: &MigrationTargets,
        legacy: Option<Toml>,
    ) -> Result<()> {
        let grants = saved_grants(&targets.db).await?;
        if legacy.is_none() && grants.is_empty() {
            return Ok(());
        }
        let path = targets.config.with_file_name("permissions.toml");
        let existing = read_toml(&path)?;
        if existing.is_some() {
            validate(&path)?;
        }
        let mut policy = existing
            .clone()
            .unwrap_or_else(|| Table::from_iter([("schema_version".into(), Toml::Integer(1))]));
        if let Some(legacy) = legacy {
            merge_legacy(&targets.config, &mut policy, legacy)?;
        }
        for (root, rule) in grants {
            let scope = if let Some(root) = root {
                table_entry(table_entry(&mut policy, "projects", &path)?, &root, &path)?
            } else {
                &mut policy
            };
            add_rule(scope, "allow", rule, &path)?;
        }
        if existing.as_ref() != Some(&policy) {
            self.toml(&path, ArtifactKind::PermissionsToml, "permissions", policy)?;
        }
        Ok(())
    }
}

pub(super) fn validate(path: &Path) -> Result<()> {
    PermissionsStore::open(path.to_path_buf())
        .map(|_| ())
        .map_err(|error| invalid(path, &format!("{error:#}")))
}

fn table_entry<'a>(table: &'a mut Table, key: &str, path: &Path) -> Result<&'a mut Table> {
    table
        .entry(key)
        .or_insert_with(|| Toml::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| invalid(path, "expected a permission table"))
}

fn add_rule(table: &mut Table, bucket: &str, rule: String, path: &Path) -> Result<()> {
    let rules = table
        .entry(bucket)
        .or_insert_with(|| Toml::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| invalid(path, "expected an array of permission rules"))?;
    if !rules
        .iter()
        .any(|item| item.as_str().is_some_and(|s| s.trim() == rule))
    {
        rules.push(Toml::String(rule));
    }
    Ok(())
}

fn merge_legacy(path: &Path, policy: &mut Table, legacy: Toml) -> Result<()> {
    let mut legacy = require_table(path, legacy)?;
    if let Some(mode) = legacy.remove("mode").or_else(|| legacy.remove("model")) {
        let mode = match mode.as_str() {
            Some("danger" | "yolo" | "bypassPermissions") => Toml::String("bypass".into()),
            Some("acceptEdits" | "auto_edits") => Toml::String("accept_edits".into()),
            Some("dontAsk") => Toml::String("dont_ask".into()),
            _ => mode,
        };
        policy.entry("default_mode").or_insert(mode);
    }
    if let Some(value) = legacy.remove("bypass_ignores_deny") {
        policy.entry("bypass_ignores_deny").or_insert(value);
    }
    let Some(rules) = legacy.get("rules") else {
        return Ok(());
    };
    let rules = rules
        .as_array()
        .ok_or_else(|| invalid(path, "permission.rules must be an array"))?;
    // Resolve legacy precedence before merging with the destination buckets.
    let mut selected = HashSet::new();
    for (index, rule) in rules.iter().enumerate().rev() {
        let field = |key| rule.get(key).and_then(Toml::as_str);
        let error = |detail| invalid(path, &format!("permission.rules[{index}]: {detail}"));
        let bucket = field("permission")
            .filter(|bucket| BUCKETS.contains(bucket))
            .ok_or_else(|| error("expected allow, ask, or deny"))?;
        let selector = field("selector")
            .filter(|selector| !selector.is_empty())
            .ok_or_else(|| error("expected a nonempty selector"))?;
        let rule = match field("target") {
            Some("command") => format!("Bash(re:{selector})"),
            Some("tool") => format!(
                "Tool({})",
                selector_glob(selector)
                    .ok_or_else(|| error("tool regex cannot be represented as a glob"))?
            ),
            Some("mcp") => {
                let glob = selector_glob(selector)
                    .ok_or_else(|| error("MCP regex cannot be represented as a glob"))?;
                if glob.starts_with("mcp__") {
                    glob
                } else if glob.starts_with('*') {
                    format!(
                        "Mcp({})",
                        if glob == "*" {
                            glob
                        } else {
                            format!("mcp__{glob}")
                        }
                    )
                } else {
                    return Err(error("expected a namespaced MCP selector"));
                }
            }
            _ => return Err(error("expected command, tool, or mcp target")),
        };
        if !valid_rule(&rule) {
            return Err(error("invalid converted permission rule"));
        }
        if !selected.insert(rule.clone()) {
            continue;
        }
        if field("target") == Some("command")
            && bucket != "allow"
            && !trim_safe_command_selector(selector)
        {
            return Err(error(
                "command restriction may depend on leading or trailing whitespace; Bash matches trimmed commands, so rewrite the selector before migrating",
            ));
        }
        add_rule(policy, bucket, rule, path)?;
    }
    Ok(())
}

// Prove trimming safety by analyzing whether the selector's leading or
// trailing matched characters can be whitespace. Supports literals, escapes,
// character classes `[...]`, balanced groups `(...)`, alternations `|`, and
// quantifiers `*`, `+`, `?`, `{m,n}`. Selectors outside this subset fail closed.
fn trim_safe_command_selector(selector: &str) -> bool {
    let mut parser = TrimSafetyParser::new(selector);
    let Some(props) = parser.parse_alt(0) else {
        return false;
    };
    if parser.peek().is_some() {
        return false;
    }
    !props.may_start_ws && !props.may_end_ws
}

const MAX_REGEX_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug)]
struct EdgeProps {
    nullable: bool,
    may_start_ws: bool,
    may_end_ws: bool,
}

impl EdgeProps {
    const EMPTY: Self = Self {
        nullable: true,
        may_start_ws: false,
        may_end_ws: false,
    };

    const NON_WS: Self = Self {
        nullable: false,
        may_start_ws: false,
        may_end_ws: false,
    };

    const MAY_WS: Self = Self {
        nullable: false,
        may_start_ws: true,
        may_end_ws: true,
    };

    fn concat(self, other: Self) -> Self {
        Self {
            nullable: self.nullable && other.nullable,
            may_start_ws: self.may_start_ws || (self.nullable && other.may_start_ws),
            may_end_ws: other.may_end_ws || (other.nullable && self.may_end_ws),
        }
    }

    fn alt(self, other: Self) -> Self {
        Self {
            nullable: self.nullable || other.nullable,
            may_start_ws: self.may_start_ws || other.may_start_ws,
            may_end_ws: self.may_end_ws || other.may_end_ws,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum BranchAtom {
    Anchor,
    DotStar,
    Props(EdgeProps),
}

struct TrimSafetyParser<'a> {
    rest: &'a str,
}

impl<'a> TrimSafetyParser<'a> {
    fn new(input: &'a str) -> Self {
        Self { rest: input }
    }

    fn peek(&self) -> Option<char> {
        self.rest.chars().next()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.rest = &self.rest[ch.len_utf8()..];
        Some(ch)
    }

    fn parse_alt(&mut self, depth: usize) -> Option<EdgeProps> {
        if depth > MAX_REGEX_DEPTH {
            return None;
        }
        let mut combined = self.parse_branch(depth)?;
        while self.peek() == Some('|') {
            self.next();
            let rhs = self.parse_branch(depth)?;
            combined = combined.alt(rhs);
        }
        Some(combined)
    }

    fn parse_branch(&mut self, depth: usize) -> Option<EdgeProps> {
        let mut atoms = Vec::new();
        while let Some(ch) = self.peek() {
            if matches!(ch, '|' | ')') {
                break;
            }
            let (atom, quantifiable, is_dot) = match ch {
                '^' | '$' => {
                    self.next();
                    (BranchAtom::Anchor, false, false)
                }
                '.' => {
                    self.next();
                    (BranchAtom::Props(EdgeProps::MAY_WS), true, true)
                }
                '\\' => {
                    self.next();
                    let escaped = self.next()?;
                    match escaped {
                        'b' | 'B' => (BranchAtom::Props(EdgeProps::EMPTY), false, false),
                        'S' | 'w' | 'd' => (BranchAtom::Props(EdgeProps::NON_WS), true, false),
                        's' | 'W' | 'D' | 't' | 'r' | 'n' | 'v' | 'f' => {
                            (BranchAtom::Props(EdgeProps::MAY_WS), true, false)
                        }
                        ch if r"\\.^$|?*+()[]{}-#&~/".contains(ch) => {
                            (BranchAtom::Props(EdgeProps::NON_WS), true, false)
                        }
                        _ => return None,
                    }
                }
                '(' => {
                    self.next();
                    if self.peek() == Some('?') {
                        self.next();
                        if self.rest.starts_with(':') {
                            self.next();
                        } else if let Some(after) = self
                            .rest
                            .strip_prefix("i:")
                            .or_else(|| self.rest.strip_prefix("-i:"))
                        {
                            self.rest = after;
                        } else if self.rest.starts_with("P<") || self.rest.starts_with('<') {
                            let end = self.rest.find('>')?;
                            self.rest = &self.rest[end + 1..];
                        } else {
                            return None;
                        }
                    }
                    let inner = self.parse_alt(depth + 1)?;
                    if self.next() != Some(')') {
                        return None;
                    }
                    (BranchAtom::Props(inner), true, false)
                }
                '[' => {
                    let props = self.parse_char_class()?;
                    (BranchAtom::Props(props), true, false)
                }
                '*' | '+' | '?' | '{' | '}' | ']' => return None,
                literal => {
                    self.next();
                    let props = if literal.is_whitespace() {
                        EdgeProps::MAY_WS
                    } else {
                        EdgeProps::NON_WS
                    };
                    (BranchAtom::Props(props), true, false)
                }
            };

            let atom = if quantifiable {
                self.apply_quantifier(atom, is_dot)?
            } else {
                atom
            };
            atoms.push(atom);
        }

        // Strip outer anchors and nullable `.*` wildcards at branch edges.
        let mut slice = atoms.as_slice();
        while matches!(
            slice.first(),
            Some(BranchAtom::Anchor | BranchAtom::DotStar)
        ) {
            slice = &slice[1..];
        }
        while matches!(slice.last(), Some(BranchAtom::Anchor | BranchAtom::DotStar)) {
            slice = &slice[..slice.len() - 1];
        }
        if slice.is_empty() {
            return Some(EdgeProps::EMPTY);
        }

        let mut acc = EdgeProps::EMPTY;
        for atom in slice {
            let props = match *atom {
                BranchAtom::Anchor => return None,
                BranchAtom::DotStar => EdgeProps {
                    nullable: true,
                    may_start_ws: true,
                    may_end_ws: true,
                },
                BranchAtom::Props(props) => props,
            };
            acc = acc.concat(props);
        }
        Some(acc)
    }

    fn apply_quantifier(&mut self, atom: BranchAtom, is_dot: bool) -> Option<BranchAtom> {
        let BranchAtom::Props(mut props) = atom else {
            return Some(atom);
        };
        let quantifier = match self.peek() {
            Some('*') => {
                self.next();
                if self.peek() == Some('?') {
                    self.next();
                }
                if is_dot {
                    return Some(BranchAtom::DotStar);
                }
                props.nullable = true;
                true
            }
            Some('?') => {
                self.next();
                if self.peek() == Some('?') {
                    self.next();
                }
                props.nullable = true;
                true
            }
            Some('+') => {
                self.next();
                if self.peek() == Some('?') {
                    self.next();
                }
                true
            }
            Some('{') => {
                let (min, max) = self.parse_brace_quantifier()?;
                if self.peek() == Some('?') {
                    self.next();
                }
                if max == Some(0) {
                    props = EdgeProps::EMPTY;
                } else if min == 0 {
                    props.nullable = true;
                }
                true
            }
            _ => false,
        };
        if quantifier && matches!(self.peek(), Some('*' | '+' | '?' | '{')) {
            return None;
        }
        Some(BranchAtom::Props(props))
    }

    fn parse_brace_quantifier(&mut self) -> Option<(usize, Option<usize>)> {
        if self.next() != Some('{') {
            return None;
        }
        let min = self.parse_digits()?;
        match self.next()? {
            '}' => Some((min, Some(min))),
            ',' => {
                if self.peek() == Some('}') {
                    self.next();
                    Some((min, None))
                } else {
                    let max = self.parse_digits()?;
                    if self.next() != Some('}') || max < min {
                        return None;
                    }
                    Some((min, Some(max)))
                }
            }
            _ => None,
        }
    }

    fn parse_digits(&mut self) -> Option<usize> {
        let start = self.rest;
        let mut len = 0;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_digit() {
                self.next();
                len += ch.len_utf8();
            } else {
                break;
            }
        }
        if len == 0 {
            return None;
        }
        start[..len].parse::<usize>().ok()
    }

    fn parse_char_class(&mut self) -> Option<EdgeProps> {
        if self.next() != Some('[') {
            return None;
        }
        let negated = if self.peek() == Some('^') {
            self.next();
            true
        } else {
            false
        };
        let mut may_ws = negated;
        let mut first = true;
        let mut prev_literal: Option<char> = None;
        loop {
            let ch = self.next()?;
            if ch == ']' && !first {
                break;
            }
            first = false;
            match ch {
                '[' if self.peek() == Some(':') => {
                    self.next();
                    let end = self.rest.find(":]")?;
                    let name = &self.rest[..end];
                    self.rest = &self.rest[end + 2..];
                    let non_ws_class = matches!(
                        name,
                        "alnum"
                            | "alpha"
                            | "digit"
                            | "graph"
                            | "lower"
                            | "punct"
                            | "upper"
                            | "word"
                            | "xdigit"
                    );
                    if !non_ws_class {
                        may_ws = true;
                    }
                    prev_literal = None;
                }
                '[' => {
                    // Nested character class or set intersection: fail conservatively.
                    may_ws = true;
                    prev_literal = None;
                }
                '\\' => {
                    let escaped = self.next()?;
                    match escaped {
                        'S' | 'w' | 'd' => {
                            prev_literal = None;
                        }
                        's' | 'W' | 'D' | 't' | 'r' | 'n' | 'v' | 'f' => {
                            may_ws = true;
                            prev_literal = None;
                        }
                        ch if r"\\.^$|?*+()[]{}-#&~/".contains(ch) => {
                            prev_literal = Some(ch);
                        }
                        _ => {
                            may_ws = true;
                            prev_literal = None;
                        }
                    }
                }
                '-' if prev_literal.is_some() && self.peek() != Some(']') => {
                    let start = prev_literal?;
                    let end = match self.next()? {
                        '\\' => {
                            let escaped = self.next()?;
                            if r"\\.^$|?*+()[]{}-#&~/".contains(escaped) {
                                escaped
                            } else {
                                may_ws = true;
                                prev_literal = None;
                                continue;
                            }
                        }
                        end => end,
                    };
                    if range_may_match_whitespace(start, end) {
                        may_ws = true;
                    }
                    prev_literal = None;
                }
                literal => {
                    if literal.is_whitespace() {
                        may_ws = true;
                    }
                    prev_literal = Some(literal);
                }
            }
        }
        Some(EdgeProps {
            nullable: false,
            may_start_ws: may_ws,
            may_end_ws: may_ws,
        })
    }
}

fn range_may_match_whitespace(start: char, end: char) -> bool {
    if start > end || start.is_whitespace() || end.is_whitespace() {
        return true;
    }
    let ascii_ws = ['\t', '\n', '\x0b', '\x0c', '\r', ' '];
    ascii_ws.iter().any(|&ws| start <= ws && ws <= end) || end > '\x7f'
}

// Translate a regex consisting of literal segments, anchors and .*, over single-line names.
fn selector_glob(regex: &str) -> Option<String> {
    let (anchored_start, regex) = regex
        .strip_prefix('^')
        .map_or((false, regex), |s| (true, s));
    let (anchored_end, regex) = regex
        .strip_suffix('$')
        .map_or((false, regex), |s| (true, s));
    let mut glob = String::new();
    if !anchored_start {
        glob.push('*');
    }
    let mut chars = regex.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '.' if chars.next() == Some('*') => {
                if !glob.ends_with('*') {
                    glob.push('*');
                }
            }
            '\\' if chars.next() == Some('.') => glob.push('.'),
            _ if ch.is_ascii_alphanumeric() || "_-".contains(ch) => glob.push(ch),
            _ => return None,
        }
    }
    if !anchored_end && !glob.ends_with('*') {
        glob.push('*');
    }
    (!glob.is_empty()).then_some(glob)
}

fn valid_rule(rule: &str) -> bool {
    let mut file = PermissionsFile::default();
    file.allow = vec![rule.into()];
    compile_effective_policy(&file, None, &[], None).is_ok()
}

async fn saved_grants(path: &Path) -> Result<Vec<(Option<String>, String)>> {
    if !exists(path)? {
        return Ok(Vec::new());
    }
    // Query the staging copy so even SQLite's WAL bookkeeping stays out of the live database.
    let staging = StagingDbCopy::create(path)?;
    let opts = SqliteConnectOptions::new()
        .filename(&staging.db_path)
        .read_only(true);
    let sqlite_error = |source| MigrationError::Sqlx {
        context: format!("read legacy permission grants from {}", path.display()),
        source,
    };
    let mut conn = SqliteConnection::connect_with(&opts)
        .await
        .map_err(sqlite_error)?;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_schema WHERE type = 'table' AND name IN ('saved_permission', 'project_root')",
    ).fetch_all(&mut conn).await.map_err(sqlite_error)?;
    if !tables.iter().any(|t| t == "saved_permission") {
        return Ok(Vec::new());
    }
    let rows =
        sqlx::query("SELECT id, project_id, action, resource FROM saved_permission ORDER BY id")
            .fetch_all(&mut conn)
            .await
            .map_err(sqlite_error)?;
    let mut grants = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let warn = |detail| {
            eprintln!(
                "warning: {} saved_permission row {}: {detail}",
                path.display(),
                index + 1
            )
        };
        let (Ok(project), Ok(Some(action)), Ok(Some(resource))) = (
            row.try_get::<Option<String>, _>("project_id"),
            row.try_get::<Option<String>, _>("action"),
            row.try_get::<Option<String>, _>("resource"),
        ) else {
            warn("skipping malformed project, action or resource");
            continue;
        };
        let Some(rule) = grant_rule(&action, &resource).filter(|rule| valid_rule(rule)) else {
            warn("skipping empty or unrepresentable grant");
            continue;
        };
        match project.as_deref() {
            None | Some("" | "global") => grants.push((None, rule)),
            Some(project) if tables.iter().any(|t| t == "project_root") => {
                let roots: Vec<String> = sqlx::query_scalar(
                    "SELECT path FROM project_root WHERE project_id = ? ORDER BY path",
                )
                .bind(project)
                .fetch_all(&mut conn)
                .await
                .map_err(sqlite_error)?;
                if roots.is_empty() {
                    warn("skipping grant with no registered Project roots");
                }
                for root in roots {
                    match canonical_root(Path::new(&root)) {
                        Some(root) => grants.push((Some(root), rule.clone())),
                        None => warn("skipping grant for a Project root that cannot be resolved"),
                    }
                }
            }
            Some(_) => warn("skipping Project grant without a project_root table"),
        }
    }
    Ok(grants)
}

fn canonical_root(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    match path.canonicalize() {
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && !path
                    .components()
                    .any(|part| part == std::path::Component::ParentDir) =>
        {
            std::path::absolute(path)
        }
        result => result,
    }
    .ok()?
    .into_os_string()
    .into_string()
    .ok()
}

// Mirror the durable grant formatter. Preserve exact invocation subjects when
// a legacy command contains a literal wildcard or starts with the regex marker.
fn grant_rule(action: &str, pattern: &str) -> Option<String> {
    if pattern.is_empty() || pattern.trim() != pattern || action.trim() != action {
        return None;
    }
    let tool = match action {
        "bash" if pattern != "*" && (pattern.contains('*') || pattern.starts_with("re:")) => {
            let mut escaped = String::new();
            for ch in pattern.chars() {
                if r"\.^$|?*+()[]{}-#&~".contains(ch) {
                    escaped.push('\\');
                }
                escaped.push(ch);
            }
            return Some(format!("Bash(re:^{escaped}$)"));
        }
        "bash" => "Bash",
        "read" | "grep" => "Read",
        "edit" => "Edit",
        "write" => "Write",
        "webfetch" => "WebFetch",
        "websearch" => "WebSearch",
        "skill" => "Skill",
        "tool" if pattern != "*" && pattern.contains('*') => return None,
        "tool" => "Tool",
        "mcp" if pattern == "*" => "Mcp",
        "mcp" if !pattern.contains('*') => {
            return Some(if pattern.starts_with("mcp__") {
                pattern.to_owned()
            } else {
                format!("mcp__{}", pattern.replace(':', "__"))
            });
        }
        "externaldirectory" if pattern != "*" => {
            let dir = match pattern.strip_suffix("/*") {
                Some("") => "/",
                Some(directory) => directory,
                None => pattern,
            };
            return Some(format!("ExternalDir({dir})"));
        }
        // A custom resource pattern cannot be attached to a Tool(name) rule.
        name if pattern == "*"
            && !name.is_empty()
            && name
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || b"_-.".contains(&ch)) =>
        {
            return Some(format!("Tool({name})"));
        }
        _ => return None,
    };
    Some(format!("{tool}({pattern})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restrictions_survive_existing_allows_and_legacy_last_match_wins() -> Result<()> {
        let mut policy = toml::from_str(
            r#"allow = ["Tool(write)", "Tool(read)"]
               deny = ["Tool(write)"]"#,
        )
        .map_err(|error| invalid(Path::new("permissions.toml"), &error.to_string()))?;
        let legacy = toml::from_str(
            r#"
            rules = [
                { target = "tool", selector = "^write$", permission = "allow" },
                { target = "tool", selector = "^write$", permission = "deny" },
                { target = "tool", selector = "^read$", permission = "deny" },
                { target = "tool", selector = "^read$", permission = "ask" },
                { target = "tool", selector = "^read$", permission = "ask" },
            ]
        "#,
        )
        .map_err(|error| invalid(Path::new("config.yaml"), &error.to_string()))?;
        merge_legacy(Path::new("config.yaml"), &mut policy, legacy)?;
        assert_eq!(
            policy["allow"],
            Toml::Array(vec![Toml::from("Tool(write)"), Toml::from("Tool(read)")])
        );
        assert_eq!(policy["deny"], Toml::Array(vec![Toml::from("Tool(write)")]));
        assert_eq!(policy["ask"], Toml::Array(vec![Toml::from("Tool(read)")]));
        Ok(())
    }

    #[test]
    fn whitespace_dependent_command_restrictions_block_migration() {
        for selector in [r"^\s+git", "^ git", "git $", r"git\s$", r"^[[:space:]]git"] {
            let mut legacy = Table::new();
            let rule = Table::from_iter([
                ("target".into(), Toml::from("command")),
                ("selector".into(), Toml::from(selector)),
                ("permission".into(), Toml::from("deny")),
            ]);
            legacy.insert("rules".into(), Toml::Array(vec![Toml::Table(rule)]));
            let result = merge_legacy(
                Path::new("config.yaml"),
                &mut Table::new(),
                Toml::Table(legacy),
            );
            assert!(
                result.is_err_and(|error| error
                    .to_string()
                    .contains("Bash matches trimmed commands")),
                "{selector}"
            );
        }
        assert!(trim_safe_command_selector(r"^git\s+push.*$"));
    }

    #[test]
    fn balanced_groups_alternations_classes_and_quantifiers_migrate_when_edges_are_non_whitespace()
    -> Result<()> {
        for safe in [
            "^git (push|force-push)",
            "^git (push|force-push)$",
            "^(?:git|hg) (push|force-push)$",
            "^rm -[rf]+",
            "^rm -[rf]{1,2}$",
            "^rm -[rf]{0,2}$",
            r"^git\s+(push|force-push)\b",
            "^git push|^rm -[rf]+",
            "^[a-z]+ --flag$",
        ] {
            assert!(trim_safe_command_selector(safe), "expected safe: {safe}");
            let mut legacy = Table::new();
            let rule = Table::from_iter([
                ("target".into(), Toml::from("command")),
                ("selector".into(), Toml::from(safe)),
                ("permission".into(), Toml::from("deny")),
            ]);
            legacy.insert("rules".into(), Toml::Array(vec![Toml::Table(rule)]));
            let mut policy = Table::new();
            merge_legacy(Path::new("config.yaml"), &mut policy, Toml::Table(legacy))?;
            assert_eq!(
                policy["deny"],
                Toml::Array(vec![Toml::from(format!("Bash(re:{safe})"))])
            );
        }

        for unsafe_sel in [
            "^git (push|pull )$",
            "^( git|hg) push$",
            "^git (push|force-push)?$",
            "^rm [rf]{0,2}$",
            "^rm -[r f]+$",
            "^[^a]git$",
            "^git .+$",
            "^git .*$",
        ] {
            assert!(
                !trim_safe_command_selector(unsafe_sel),
                "expected unsafe: {unsafe_sel}"
            );
        }
        Ok(())
    }
}
