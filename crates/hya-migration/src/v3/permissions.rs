use std::collections::HashSet;

use hya_app::config::{PermissionsFile, PermissionsStore, compile_effective_policy};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection as _, Row as _, SqliteConnection};

use super::{Path, Plan, Table, Toml, exists, invalid, read_toml, require_table};
use crate::MigrationTargets;
use crate::backup::ArtifactKind;
use crate::db_v1_to_v2::StagingDbCopy;
use crate::error::{MigrationError, Result};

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

// Prove trimming safety for a concatenation with required non-whitespace
// literals at both edges, allowing nullable wildcards around that core.
// Selectors outside this subset need an explicit rewrite.
fn trim_safe_command_selector(selector: &str) -> bool {
    let body = selector.strip_prefix('^').unwrap_or(selector);
    let body = body
        .strip_suffix('$')
        .filter(|prefix| !prefix.ends_with('\\'))
        .unwrap_or(body);
    let mut body = body.trim_start_matches(".*");
    while let Some(prefix) = body
        .strip_suffix(".*")
        .filter(|prefix| !prefix.ends_with('\\'))
    {
        body = prefix;
    }
    if body.is_empty() {
        return true;
    }
    let mut chars = body.chars();
    let mut first = None;
    let mut last = false;
    let mut atoms = 0;
    while let Some(ch) = chars.next() {
        let literal = match ch {
            '\\' => match chars.next() {
                Some(ch) if r"\\.^$|?*+()[]{}-#&~".contains(ch) => true,
                Some('s' | 'S' | 't' | 'r' | 'n' | 'w' | 'W' | 'd' | 'D' | 'b' | 'B') => false,
                _ => return false,
            },
            '|' | '(' | ')' | '[' | ']' | '{' | '}' => return false,
            '.' | '^' | '$' | '+' => false,
            '?' | '*' if atoms == 1 => return false,
            '?' | '*' => false,
            literal => !literal.is_whitespace(),
        };
        first.get_or_insert(literal);
        atoms += 1;
        last = literal;
    }
    first == Some(true) && last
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
    let file = PermissionsFile {
        allow: vec![rule.into()],
        ..PermissionsFile::default()
    };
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
}
