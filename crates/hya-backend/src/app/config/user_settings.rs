//! The user's own `config.toml` and `permissions.toml`, for settings UIs.
//!
//! Reads each file as stored, masks secret values, lists the `config.toml`
//! keys a higher layer overrides, and applies key-by-key edits that keep the
//! files' comments and layout and pass the same validation as startup.

use std::path::PathBuf;

use anyhow::{Context as _, ensure};
use serde_json::{Map, Value as J};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike, Value};

use super::{ConfigSource as CS, active_config_path, load_effective_config, read_opt};
use crate::app::agent_model_config::lock_for;

/// Shown in place of a secret value.
pub(crate) const REDACTED: &str = "<redacted>";

/// One of the user configuration files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UserFile {
    /// `config.toml`.
    Config,
    /// `permissions.toml`.
    Permissions,
}

/// A user file as stored.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FileSnapshot {
    pub path: PathBuf,
    pub exists: bool,
    /// The file's keys as JSON, secrets masked; empty when `error` is set.
    pub values: J,
    pub error: Option<String>,
}

/// A `config.toml` key set by a layer above the base file.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Override {
    pub path: Vec<String>,
    pub source: String,
    pub value: J,
}

/// One key to set (`Some`) or remove (`None`).
pub(crate) type Edit = (Vec<String>, Option<J>);

/// Returns the path of a user file for the active `config.toml`.
///
/// * `file` - which file.
pub(crate) fn user_file_path(file: UserFile) -> anyhow::Result<PathBuf> {
    let cfg = active_config_path();
    match file {
        UserFile::Config => Ok(cfg),
        UserFile::Permissions => super::permissions_file::path_for_config(&cfg),
    }
}

/// Reads a user file. Errors reading or validating it are reported in the
/// snapshot, so one broken file does not hide the other.
///
/// * `file` - which file.
pub(crate) fn read_user_file(file: UserFile) -> FileSnapshot {
    let path = match user_file_path(file) {
        Ok(p) => p,
        Err(e) => {
            return FileSnapshot {
                path: PathBuf::new(),
                exists: false,
                values: J::Object(Map::new()),
                error: Some(format!("{e:#}")),
            };
        }
    };
    let exists = path.is_file();
    let parsed = (|| -> anyhow::Result<J> {
        let raw = match file {
            UserFile::Config => read_opt(&path)?.unwrap_or_default(),
            UserFile::Permissions => super::permissions_file::read(&path)?.1,
        };
        validate_raw(file, &raw)?;
        let table: toml::Table =
            toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
        let mut values = serde_json::to_value(table)?;
        redact(&mut values, false);
        Ok(values)
    })();
    match parsed {
        Ok(values) => FileSnapshot {
            path,
            exists,
            values,
            error: None,
        },
        Err(e) => FileSnapshot {
            path,
            exists,
            values: J::Object(Map::new()),
            error: Some(format!("{e:#}")),
        },
    }
}

/// Checks a file's text with the rules hya applies when it loads the file.
fn validate_raw(file: UserFile, raw: &str) -> anyhow::Result<()> {
    match file {
        // An empty or missing config.toml is valid: it means all defaults.
        UserFile::Config if raw.trim().is_empty() => Ok(()),
        UserFile::Config => super::parse_config(raw).map(drop),
        UserFile::Permissions => {
            super::permissions_file::validate(&super::permissions_file::parse(raw)?)
        }
    }
}

/// Lists the `config.toml` keys whose effective value comes from a profile,
/// an environment variable or a command-line flag. Returns nothing when the
/// configuration cannot be loaded; `read_user_file` reports that error.
pub(crate) fn overrides() -> Vec<Override> {
    let cfg = active_config_path();
    let Ok(report) = load_effective_config(&cfg, &[]) else {
        return Vec::new();
    };
    let Ok(mut effective) = serde_json::to_value(&report.table) else {
        return Vec::new();
    };
    redact(&mut effective, false);
    report
        .provenance
        .iter()
        .filter_map(|(path, sources)| {
            let source = match sources.last()? {
                CS::Profile { name, .. } => format!("profile:{name}"),
                CS::Env(var) => format!("env:{var}"),
                CS::Cli(flag) => format!("cli:{flag}"),
                _ => return None,
            };
            let value = path
                .iter()
                .try_fold(&effective, |v, k| v.get(k))
                .cloned()
                .unwrap_or(J::Null);
            Some(Override {
                path: path.clone(),
                source,
                value,
            })
        })
        .collect()
}

/// Applies `edits` to a user file in order and writes it once, under its
/// lock, only when every edit applied and the result validates.
///
/// Returns whether the file changed.
///
/// * `file` - which file.
/// * `edits` - key paths with their new values (`None` removes the key).
pub(crate) fn update_user_file(file: UserFile, edits: &[Edit]) -> anyhow::Result<bool> {
    for (path, value) in edits {
        check_path(path)?;
        if let Some(v) = value {
            ensure!(
                !contains_redacted(v),
                "{} contains {REDACTED}; send the real value or leave the key alone",
                path.join(".")
            );
        }
    }
    match file {
        UserFile::Config => {
            let path = active_config_path();
            let _lock = lock_for(&path)?;
            let mut doc = super::read_document(&path)?;
            let before = doc.to_string();
            apply_edits(&mut doc, edits)?;
            if doc.to_string() == before {
                return Ok(false);
            }
            super::write_document(&path, &doc)?;
            Ok(true)
        }
        UserFile::Permissions => {
            let (_, changed) = super::permissions_file::edit(&active_config_path(), |doc| {
                let before = doc.to_string();
                apply_edits(doc, edits)?;
                Ok(doc.to_string() != before)
            })?;
            Ok(changed)
        }
    }
}

fn check_path(path: &[String]) -> anyhow::Result<()> {
    ensure!(!path.is_empty(), "an edit needs a key path");
    ensure!(
        path.iter().all(|k| !k.is_empty()),
        "key path {path:?} has an empty key"
    );
    ensure!(
        path[0] != "schema_version",
        "schema_version cannot be edited"
    );
    Ok(())
}

fn contains_redacted(v: &J) -> bool {
    match v {
        J::String(s) => s == REDACTED,
        J::Array(xs) => xs.iter().any(contains_redacted),
        J::Object(m) => m.values().any(contains_redacted),
        _ => false,
    }
}

/// Applies edits to a parsed document.
fn apply_edits(doc: &mut DocumentMut, edits: &[Edit]) -> anyhow::Result<()> {
    for (path, value) in edits {
        match value {
            Some(v) if !v.is_null() => set_path(doc.as_table_mut(), path, v)?,
            _ => {
                remove_path(doc.as_table_mut(), path);
            }
        }
    }
    Ok(())
}

fn set_path(root: &mut dyn TableLike, path: &[String], v: &J) -> anyhow::Result<()> {
    let (last, parents) = path.split_last().context("empty key path")?;
    let mut t = root;
    for (i, k) in parents.iter().enumerate() {
        if !t.contains_key(k) {
            // Implicit: a table that only holds sub-tables prints no header.
            let mut new = Table::new();
            new.set_implicit(true);
            t.insert(k, Item::Table(new));
        }
        t = t
            .get_mut(k)
            .and_then(Item::as_table_like_mut)
            .with_context(|| format!("{} is not a table", path[..=i].join(".")))?;
    }
    replace_member(t, last, v)
}

// An object replaces the whole table. Retain the existing table and the
// keys that survive the replacement so their decorations and order survive.
fn replace_member(t: &mut dyn TableLike, key: &str, v: &J) -> anyhow::Result<()> {
    if let J::Object(m) = v {
        if !t.get(key).is_some_and(Item::is_table_like) {
            t.insert(key, Item::Table(Table::new()));
        }
        let table = t
            .get_mut(key)
            .and_then(Item::as_table_like_mut)
            .context("expected table")?;
        let removed: Vec<_> = table
            .iter()
            .filter(|(k, _)| !m.contains_key(*k))
            .map(|(k, _)| k.to_owned())
            .collect();
        for k in removed {
            table.remove(&k);
        }
        for (k, child) in m {
            if child.is_null() {
                table.remove(k);
            } else {
                replace_member(table, k, child)?;
            }
        }
    } else {
        let new = json_value(v)?;
        if let Some(old) = t.get(key).and_then(Item::as_value)
            && same_value(old, &new)
        {
            return Ok(());
        }
        super::set_value(t, key, new);
    }
    Ok(())
}

fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(x), Value::String(y)) => x.value() == y.value(),
        (Value::Integer(x), Value::Integer(y)) => x.value() == y.value(),
        (Value::Boolean(x), Value::Boolean(y)) => x.value() == y.value(),
        (Value::Float(x), Value::Float(y)) => x.value().to_bits() == y.value().to_bits(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(a, b)| same_value(a, b))
        }
        (Value::InlineTable(x), Value::InlineTable(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|other| same_value(v, other)))
        }
        _ => false,
    }
}

/// Removes a key and prunes tables the removal leaves empty. Returns whether
/// the key existed.
fn remove_path(t: &mut dyn TableLike, path: &[String]) -> bool {
    let Some((first, rest)) = path.split_first() else {
        return false;
    };
    if rest.is_empty() {
        return t.remove(first).is_some();
    }
    let Some(child) = t.get_mut(first).and_then(Item::as_table_like_mut) else {
        return false;
    };
    let removed = remove_path(child, rest);
    if removed && child.is_empty() {
        t.remove(first);
    }
    removed
}

/// Converts JSON to a TOML value; objects become inline tables.
fn json_value(v: &J) -> anyhow::Result<Value> {
    Ok(match v {
        J::Bool(b) => (*b).into(),
        J::String(s) => s.as_str().into(),
        J::Number(n) => number(n)?,
        J::Array(xs) => {
            let mut a = Array::new();
            for x in xs {
                a.push(json_value(x)?);
            }
            a.into()
        }
        J::Object(m) => {
            let mut t = InlineTable::new();
            for (k, child) in m {
                if !child.is_null() {
                    t.insert(k, json_value(child)?);
                }
            }
            t.into()
        }
        J::Null => anyhow::bail!("null is only allowed as a whole edit value"),
    })
}

/// JSON (and protobuf `Value`) numbers are doubles; hya's numeric keys are
/// integers, so a whole number is written as one.
fn number(n: &serde_json::Number) -> anyhow::Result<Value> {
    if let Some(i) = n.as_i64() {
        return Ok(i.into());
    }
    let f = n.as_f64().context("number out of range")?;
    // 2^63: the first double past i64::MAX.
    if f.fract() == 0.0 && f.abs() < 9.223_372_036_854_776e18 {
        #[allow(clippy::cast_possible_truncation)]
        return Ok((f as i64).into());
    }
    Ok(f.into())
}

/// Masks secret values in place. A key is secret when its name looks like a
/// credential; every value under `env` and `headers` is too. `{env:VAR}` and
/// `{file:path}` references are kept, as they reveal no secret.
///
/// * `v` - value to mask.
/// * `secret` - whether `v` sits under a secret key.
pub(crate) fn redact(v: &mut J, secret: bool) {
    const WORDS: &[&str] = &[
        "apikey",
        "token",
        "secret",
        "password",
        "authorization",
        "credential",
        "privatekey",
        "cookie",
    ];
    match v {
        J::Object(m) => {
            for (k, child) in m.iter_mut() {
                let n = k.to_ascii_lowercase().replace(['-', '_'], "");
                // `api_key_file` and the like hold a path, not the secret.
                let named = WORDS.iter().any(|w| n.contains(w))
                    && n != "tokenaccounting"
                    && !n.ends_with("file");
                redact(
                    child,
                    secret || named || matches!(n.as_str(), "env" | "headers"),
                );
            }
        }
        J::Array(xs) => xs.iter_mut().for_each(|x| redact(x, secret)),
        J::String(s) if is_reference(s) => {}
        _ if secret => *v = J::String(REDACTED.into()),
        _ => {}
    }
}

fn is_reference(s: &str) -> bool {
    ["{env:", "{file:"]
        .iter()
        .any(|p| s.starts_with(p) && s.ends_with('}') && s.len() > p.len() + 1)
}

/// Returns the active profile name, `default` when it cannot be read.
pub(crate) fn active_profile() -> String {
    super::state_profile().unwrap_or_else(|_| "default".into())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    fn edits(xs: &[(&[&str], Option<J>)]) -> Vec<Edit> {
        xs.iter()
            .map(|(p, v)| (p.iter().map(|s| (*s).to_owned()).collect(), v.clone()))
            .collect()
    }

    fn apply(raw: &str, xs: &[(&[&str], Option<J>)]) -> String {
        let mut doc: DocumentMut = raw.parse().unwrap();
        apply_edits(&mut doc, &edits(xs)).unwrap();
        doc.to_string()
    }

    #[test]
    fn edits_keep_comments_and_add_tables() {
        let raw = "# mine\nschema_version = 3\nreasoning = \"low\" # effort\n";
        let out = apply(
            raw,
            &[
                (&["reasoning"], Some(json!("high"))),
                (&["context", "compact_max_context"], Some(json!(200000.0))),
                (&["tools", "code", "mode"], Some(json!("with_tools"))),
                (
                    &["mcp", "docs"],
                    Some(json!({"url": "https://x.test/mcp", "timeout_ms": 1000, "enabled": null})),
                ),
            ],
        );
        assert_eq!(
            out,
            "# mine\nschema_version = 3\nreasoning = \"high\" # effort\n\n[context]\ncompact_max_context = 200000\n\n[tools.code]\nmode = \"with_tools\"\n\n[mcp.docs]\nurl = \"https://x.test/mcp\"\ntimeout_ms = 1000\n"
        );
        super::super::parse_config(&out).unwrap();
    }

    #[test]
    fn removing_prunes_empty_tables_and_keeps_inline_ones() {
        let raw = "schema_version = 3\n[context]\ncompact_max_context = 1\n[provider_retry]\nmax_attempts = 2\nbackoff_base_ms = 3\n";
        let out = apply(
            raw,
            &[
                (&["context", "compact_max_context"], None),
                (&["provider_retry", "max_attempts"], Some(J::Null)),
                (&["missing", "key"], None),
            ],
        );
        assert_eq!(
            out,
            "schema_version = 3\n[provider_retry]\nbackoff_base_ms = 3\n"
        );
        let inline = apply(
            "schema_version = 3\nadmission = { session_tools = 2 }\n",
            &[(&["admission"], Some(json!({"session_tools": 4})))],
        );
        assert_eq!(
            inline,
            "schema_version = 3\nadmission = { session_tools = 4 }\n"
        );
    }

    #[test]
    fn replacing_objects_keeps_surviving_keys_in_place() {
        let raw = "schema_version = 3\n# keep context\n[context] # header\ncompact_max_context = 1_000 # cap\ntoken_accounting = 'auto'\n";
        let same = json!({"compact_max_context": 1000, "token_accounting": "auto"});
        assert_eq!(apply(raw, &[(&["context"], Some(same))]), raw);
        let changed = apply(
            raw,
            &[(&["context"], Some(json!({"compact_max_context": 2000})))],
        );
        assert_eq!(
            changed,
            "schema_version = 3\n# keep context\n[context] # header\ncompact_max_context = 2000 # cap\n"
        );
        let inline =
            "schema_version = 3\nadmission = { session_tools = 2, queue_capacity = 4 } # note\n";
        assert_eq!(
            apply(
                inline,
                &[(
                    &["admission"],
                    Some(json!({"session_tools": 6, "queue_capacity": 4}))
                )]
            ),
            inline.replace("= 2", "= 6"),
        );
    }

    #[test]
    fn rejects_bad_paths_and_masked_values() {
        for bad in [
            edits(&[(&[], Some(json!(1)))]),
            edits(&[(&["schema_version"], Some(json!(4)))]),
            edits(&[(&["mcp", ""], Some(json!({})))]),
            edits(&[(&["mcp", "x", "env"], Some(json!({"T": REDACTED})))]),
        ] {
            assert!(update_user_file(UserFile::Config, &bad).is_err(), "{bad:?}");
        }
        let mut doc: DocumentMut = "schema_version = 3\nreasoning = \"low\"\n".parse().unwrap();
        let err = apply_edits(
            &mut doc,
            &edits(&[(&["reasoning", "deep"], Some(json!(1)))]),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("reasoning is not a table"),
            "{err}"
        );
    }

    #[test]
    fn redaction_masks_secrets_only() {
        let mut v = json!({
            "context": {"token_accounting": "auto"},
            "tools": {"code": {"judge": {"api_key": "sk-1", "api_key_file": "/k", "timeout_ms": 5}}},
            "mcp": {"m": {
                "command": ["npx", "server"],
                "url": "https://x.test",
                "env": {"A": "plain", "B": "{env:TOKEN}"},
                "headers": {"Authorization": "Bearer x"}
            }},
        });
        redact(&mut v, false);
        assert_eq!(
            v,
            json!({
                "context": {"token_accounting": "auto"},
                "tools": {"code": {"judge": {"api_key": REDACTED, "api_key_file": "/k", "timeout_ms": 5}}},
                "mcp": {"m": {
                    "command": ["npx", "server"],
                    "url": "https://x.test",
                    "env": {"A": REDACTED, "B": "{env:TOKEN}"},
                    "headers": {"Authorization": REDACTED}
                }},
            })
        );
    }
}
