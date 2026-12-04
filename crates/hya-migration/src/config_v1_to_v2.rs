//! `config.yaml` v1-to-v2 migration.
//!
//! Extracts v1 domain blocks (`websearch`, `webfetch`, `lsp`, `formatter`,
//! `subagents`, `goal`, `compaction`) into
//! `<config-dir>/bundles/<percent-encoded-id>/config.yml` (except
//! `compaction.token_accounting`, which becomes `context.token_accounting`),
//! remaps legacy first-party bundle IDs in `bundles.builtin.{enable,disable}`,
//! and writes a clean `schema_version: 2` `config.yaml`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_norway::{Mapping, Value};

use crate::backup::{ArtifactKind, BackupTarget, atomic_write_bytes};
use crate::bundle_ids::{remap_bundle_id_list, user_bundle_config_path};
use crate::error::{MigrationError, Result};

/// Target `config.yaml` schema version.
pub const CONFIG_SCHEMA_VERSION_V2: u64 = 2;

/// Status of `config.yaml` returned by [`check_config`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigCheckStatus {
    /// `config.yaml` does not exist.
    NotFound,
    /// `config.yaml` is already valid v2 with no legacy sections or bundle IDs.
    AlreadyV2,
    /// The unified migrator found a valid v3 config.toml.
    UpToDate,
    /// `config.yaml` requires migration to v2.
    NeedsMigration,
}

/// Read-only inspection report for `config.yaml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigCheckReport {
    /// Path to `config.yaml`.
    pub path: PathBuf,
    /// Inspection classification.
    pub status: ConfigCheckStatus,
    /// Existing `schema_version`, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u64>,
    /// Legacy domain sections found in `config.yaml` that will be extracted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extracted_sections: Vec<String>,
    /// Target per-bundle `config.yml` files that will be created or updated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_bundle_configs: Vec<PathBuf>,
    /// Legacy bundle IDs found under `bundles.builtin`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remapped_bundle_ids: Vec<String>,
    /// Human-readable reasons why migration is needed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

/// Result summary for migrating `config.yaml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigMigrationReport {
    /// Path to `config.yaml`.
    pub path: PathBuf,
    /// Whether files were written (`false` on dry-run or already-v2).
    pub migrated: bool,
    /// Per-bundle `config.yml` files created or updated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bundle_configs_written: Vec<PathBuf>,
    /// Diagnostics and remapping notes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Planned config file mutations so the orchestrator can create a complete
/// SHA-256 backup snapshot BEFORE writing any file.
#[derive(Clone, Debug)]
pub struct ConfigMigrationPlan {
    /// Whether any change is needed.
    pub needs_migration: bool,
    /// Path to `config.yaml`.
    pub config_path: PathBuf,
    /// New serialized `config.yaml` bytes (when `needs_migration` is true).
    pub new_config_yaml: Option<String>,
    /// Map of `<bundle-config-path> -> new YAML content`.
    pub bundle_config_writes: BTreeMap<PathBuf, String>,
    /// Diagnostics and remapping notes.
    pub notes: Vec<String>,
}

impl ConfigMigrationPlan {
    /// Return every file that will be modified or created by this plan.
    #[must_use]
    pub fn backup_targets(&self) -> Vec<BackupTarget> {
        if !self.needs_migration {
            return Vec::new();
        }
        let mut out = vec![BackupTarget {
            path: self.config_path.clone(),
            kind: ArtifactKind::ConfigYaml,
        }];
        for path in self.bundle_config_writes.keys() {
            out.push(BackupTarget {
                path: path.clone(),
                kind: ArtifactKind::BundleConfig,
            });
        }
        out
    }
}

/// Top-level v1 sections mapped to `(target_bundle_id, section_key_in_bundle_config)`.
const TOP_LEVEL_DOMAIN_SECTIONS: [(&str, &str, &str); 7] = [
    ("compaction", "hya/compaction", "compaction"),
    ("goal", "hya/goal", "goal"),
    ("subagents", "hya/multi-agent", "subagents"),
    ("formatter", "hya/coding-extras", "formatter"),
    ("lsp", "hya/coding-extras", "lsp"),
    ("websearch", "hya/network", "websearch"),
    ("webfetch", "hya/network", "webfetch"),
];

/// Inspect `config.yaml` without writing anything.
pub fn check_config(config_path: &Path) -> Result<ConfigCheckReport> {
    if !config_path.is_file() {
        return Ok(ConfigCheckReport {
            path: config_path.to_path_buf(),
            status: ConfigCheckStatus::NotFound,
            schema_version: None,
            extracted_sections: Vec::new(),
            target_bundle_configs: Vec::new(),
            remapped_bundle_ids: Vec::new(),
            reasons: Vec::new(),
        });
    }

    let raw = fs::read_to_string(config_path)
        .map_err(|err| MigrationError::io(config_path, "read config.yaml", err))?;
    let mut root = parse_yaml_mapping(config_path, &raw)?;
    let schema_version = root
        .get(Value::String("schema_version".to_owned()))
        .and_then(Value::as_u64);

    if schema_version.is_some_and(|v| v > CONFIG_SCHEMA_VERSION_V2) {
        return Err(MigrationError::InvalidArtifact {
            path: config_path.into(),
            detail: "unsupported legacy YAML schema version".into(),
        });
    }

    let mut reasons = Vec::new();
    let mut extracted_sections = Vec::new();
    let mut target_bundle_configs = Vec::new();
    let mut add_target = |bundle_id: &str| {
        let p = user_bundle_config_path(config_path, bundle_id);
        if !target_bundle_configs.contains(&p) {
            target_bundle_configs.push(p);
        }
    };

    if schema_version != Some(CONFIG_SCHEMA_VERSION_V2) {
        let found = schema_version.map_or_else(|| "missing".to_owned(), |v| v.to_string());
        reasons.push(format!(
            "config.yaml `schema_version` is `{found}` (v2 requires `2`)"
        ));
    }

    for (key, bundle_id, _) in TOP_LEVEL_DOMAIN_SECTIONS {
        if root.contains_key(Value::String(key.to_owned())) {
            extracted_sections.push(key.to_owned());
            add_target(bundle_id);
            reasons.push(format!(
                "top-level section `{key}` moves to `{}`",
                user_bundle_config_path(config_path, bundle_id).display()
            ));
        }
    }

    if let Some(tools) = root
        .get(Value::String("tools".to_owned()))
        .and_then(Value::as_mapping)
    {
        for key in ["websearch", "webfetch"] {
            if tools.contains_key(Value::String(key.to_owned())) {
                extracted_sections.push(format!("tools.{key}"));
                add_target("hya/network");
                reasons.push(format!(
                    "section `tools.{key}` moves to `{}`",
                    user_bundle_config_path(config_path, "hya/network").display()
                ));
            }
        }
    }

    let mut remapped_bundle_ids = Vec::new();
    if let Some(builtin) = root
        .get(Value::String("bundles".to_owned()))
        .and_then(Value::as_mapping)
        .and_then(|b| b.get(Value::String("builtin".to_owned())))
        .and_then(Value::as_mapping)
    {
        for field in ["enable", "disable"] {
            if let Some(seq) = builtin
                .get(Value::String(field.to_owned()))
                .and_then(Value::as_sequence)
            {
                let ids: Vec<String> = seq
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                let (_, changed, notes) = remap_bundle_id_list(&ids);
                if changed {
                    for note in notes {
                        reasons.push(format!("bundles.builtin.{field}: {note}"));
                        remapped_bundle_ids.push(note);
                    }
                }
            }
        }
    }

    for (bundle, reason) in missing_moved_provider_bundles(&root, config_path) {
        reasons.push(format!(
            "bundles.builtin.enable: bare config needs `{bundle}` ({reason})"
        ));
    }

    rewrite_codex_providers(&mut root, &mut reasons);

    let status = if reasons.is_empty() {
        ConfigCheckStatus::AlreadyV2
    } else {
        ConfigCheckStatus::NeedsMigration
    };

    Ok(ConfigCheckReport {
        path: config_path.to_path_buf(),
        status,
        schema_version,
        extracted_sections,
        target_bundle_configs,
        remapped_bundle_ids,
        reasons,
    })
}

/// Build the full in-memory migration plan for `config.yaml` without writing to disk.
pub fn plan_config_migration(config_path: &Path) -> Result<ConfigMigrationPlan> {
    let check = check_config(config_path)?;
    if check.status != ConfigCheckStatus::NeedsMigration {
        let notes = match check.status {
            ConfigCheckStatus::NotFound => vec!["config.yaml not found; skipped".to_owned()],
            ConfigCheckStatus::AlreadyV2 => {
                vec!["config.yaml is already v2; no changes needed".to_owned()]
            }
            ConfigCheckStatus::NeedsMigration | ConfigCheckStatus::UpToDate => Vec::new(),
        };
        return Ok(ConfigMigrationPlan {
            needs_migration: false,
            config_path: config_path.to_path_buf(),
            new_config_yaml: None,
            bundle_config_writes: BTreeMap::new(),
            notes,
        });
    }

    let raw = fs::read_to_string(config_path)
        .map_err(|err| MigrationError::io(config_path, "read config.yaml", err))?;
    let mut root = parse_yaml_mapping(config_path, &raw)?;
    let mut notes = Vec::new();

    // Bundle id -> mapping of extracted sections (`section_key -> Value`).
    let mut extracted_by_bundle: BTreeMap<&'static str, Mapping> = BTreeMap::new();

    // `compaction.token_accounting` is a core setting: config.yaml `context.token_accounting`.
    if let Some(accounting) = root
        .get_mut(Value::String("compaction".to_owned()))
        .and_then(Value::as_mapping_mut)
        .and_then(|compaction| compaction.remove(Value::String("token_accounting".to_owned())))
    {
        let mut context = Mapping::new();
        context.insert(Value::String("token_accounting".to_owned()), accounting);
        root.insert(Value::String("context".to_owned()), Value::Mapping(context));
        notes.push("moved `compaction.token_accounting` -> `context.token_accounting`".to_owned());
    }

    for (top_key, bundle_id, section_key) in TOP_LEVEL_DOMAIN_SECTIONS {
        if let Some(val) = root.remove(Value::String(top_key.to_owned())) {
            extracted_by_bundle
                .entry(bundle_id)
                .or_default()
                .insert(Value::String(section_key.to_owned()), val);
            notes.push(format!(
                "extracted `{top_key}` -> bundle `{bundle_id}` (`{section_key}`)"
            ));
        }
    }

    // Extract `tools.websearch` and `tools.webfetch`; drop `tools` if it becomes empty.
    let mut remove_tools_key = false;
    if let Some(tools_val) = root.get_mut(Value::String("tools".to_owned()))
        && let Some(tools_map) = tools_val.as_mapping_mut()
    {
        for key in ["websearch", "webfetch"] {
            if let Some(val) = tools_map.remove(Value::String(key.to_owned())) {
                extracted_by_bundle
                    .entry("hya/network")
                    .or_default()
                    .insert(Value::String(key.to_owned()), val);
                notes.push(format!(
                    "extracted `tools.{key}` -> bundle `hya/network` (`{key}`)"
                ));
            }
        }
        if tools_map.is_empty() {
            remove_tools_key = true;
        }
    }
    if remove_tools_key {
        root.remove(Value::String("tools".to_owned()));
    }

    // Remap legacy bundle IDs in `bundles.builtin.{enable,disable}`, or ensure a
    // default `bundles.builtin` block exists so v2 config is self-documenting.
    remap_bundles_section(&mut root, &mut notes);
    rewrite_codex_providers(&mut root, &mut notes);
    enable_moved_provider_bundles(&mut root, config_path, &mut notes);

    // Emit `schema_version: 2` first, preserving remaining top-level key order.
    root.remove(Value::String("schema_version".to_owned()));
    let mut ordered = Mapping::with_capacity(root.len() + 1);
    ordered.insert(
        Value::String("schema_version".to_owned()),
        Value::Number(CONFIG_SCHEMA_VERSION_V2.into()),
    );
    for (k, v) in root {
        ordered.insert(k, v);
    }

    let new_config_yaml =
        serde_norway::to_string(&Value::Mapping(ordered)).map_err(|err| MigrationError::Yaml {
            context: format!("serialize migrated {}", config_path.display()),
            source: err,
        })?;

    // Merge extracted domain blocks into each target `<config-dir>/bundles/<encoded>/config.yml`.
    let mut bundle_config_writes = BTreeMap::new();
    for (bundle_id, sections) in extracted_by_bundle {
        let target_path = user_bundle_config_path(config_path, bundle_id);
        let mut merged = if target_path.is_file() {
            let existing = fs::read_to_string(&target_path).map_err(|err| {
                MigrationError::io(&target_path, "read existing bundle config.yml", err)
            })?;
            if existing.trim().is_empty() {
                Mapping::new()
            } else {
                parse_yaml_mapping(&target_path, &existing)?
            }
        } else {
            Mapping::new()
        };
        for (k, v) in sections {
            merged.insert(k, v);
        }
        let serialized = serde_norway::to_string(&Value::Mapping(merged)).map_err(|err| {
            MigrationError::Yaml {
                context: format!("serialize bundle config {}", target_path.display()),
                source: err,
            }
        })?;
        bundle_config_writes.insert(target_path, serialized);
    }

    Ok(ConfigMigrationPlan {
        needs_migration: true,
        config_path: config_path.to_path_buf(),
        new_config_yaml: Some(new_config_yaml),
        bundle_config_writes,
        notes,
    })
}

/// Apply a precomputed [`ConfigMigrationPlan`] using atomic temp-file writes.
pub fn apply_config_plan(
    plan: &ConfigMigrationPlan,
    dry_run: bool,
) -> Result<ConfigMigrationReport> {
    if !plan.needs_migration {
        return Ok(ConfigMigrationReport {
            path: plan.config_path.clone(),
            migrated: false,
            bundle_configs_written: Vec::new(),
            notes: plan.notes.clone(),
        });
    }
    if dry_run {
        let mut notes = plan.notes.clone();
        notes.push(format!(
            "dry-run: would write `{}` and {} bundle config file(s)",
            plan.config_path.display(),
            plan.bundle_config_writes.len()
        ));
        return Ok(ConfigMigrationReport {
            path: plan.config_path.clone(),
            migrated: false,
            bundle_configs_written: plan.bundle_config_writes.keys().cloned().collect(),
            notes,
        });
    }

    let mut written = Vec::with_capacity(plan.bundle_config_writes.len());
    for (path, yaml) in &plan.bundle_config_writes {
        atomic_write_bytes(path, yaml.as_bytes())?;
        written.push(path.clone());
    }
    if let Some(yaml) = &plan.new_config_yaml {
        atomic_write_bytes(&plan.config_path, yaml.as_bytes())?;
    }

    Ok(ConfigMigrationReport {
        path: plan.config_path.clone(),
        migrated: true,
        bundle_configs_written: written,
        notes: plan.notes.clone(),
    })
}

fn remap_bundles_section(root: &mut Mapping, notes: &mut Vec<String>) {
    let bundles_key = Value::String("bundles".to_owned());
    let builtin_key = Value::String("builtin".to_owned());

    if !root.contains_key(&bundles_key) {
        let mut builtin = Mapping::new();
        builtin.insert(
            Value::String("profile".to_owned()),
            Value::String("full".to_owned()),
        );
        builtin.insert(
            Value::String("enable".to_owned()),
            Value::Sequence(Vec::new()),
        );
        builtin.insert(
            Value::String("disable".to_owned()),
            Value::Sequence(Vec::new()),
        );
        let mut bundles = Mapping::new();
        bundles.insert(builtin_key, Value::Mapping(builtin));
        root.insert(bundles_key, Value::Mapping(bundles));
        notes.push("added default `bundles.builtin` (`profile: full`)".to_owned());
        return;
    }

    if let Some(bundles_map) = root.get_mut(&bundles_key).and_then(Value::as_mapping_mut)
        && let Some(builtin_map) = bundles_map
            .get_mut(&builtin_key)
            .and_then(Value::as_mapping_mut)
    {
        for field in ["enable", "disable"] {
            let field_key = Value::String(field.to_owned());
            if let Some(seq) = builtin_map.get(&field_key).and_then(Value::as_sequence) {
                let ids: Vec<String> = seq
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                let (remapped, changed, remap_notes) = remap_bundle_id_list(&ids);
                if changed {
                    builtin_map.insert(
                        field_key,
                        Value::Sequence(remapped.into_iter().map(Value::String).collect()),
                    );
                    for note in remap_notes {
                        notes.push(format!("bundles.builtin.{field}: {note}"));
                    }
                }
            }
        }
    }
}

/// Convert the retired Codex kind and enable the replacement in either profile.
fn rewrite_codex_providers(root: &mut Mapping, notes: &mut Vec<String>) {
    let key = |name: &str| Value::String(name.to_owned());
    let mut converted = false;
    if let Some(providers) = root
        .get_mut(key("providers"))
        .and_then(Value::as_mapping_mut)
    {
        for (id, provider) in providers {
            let (Some(id), Some(provider)) = (id.as_str(), provider.as_mapping_mut()) else {
                continue;
            };
            if provider.get(key("kind")).and_then(Value::as_str) == Some("openai-codex") {
                provider.insert(key("kind"), key("openai-chatgpt"));
                provider.insert(key("base_url"), key("https://api.openai.com/v1"));
                notes.push(format!(
                    "provider `{id}` moves from `openai-codex` to `openai-chatgpt`; sign in again with `hya auth login {id} --oauth chatgpt-plan`"
                ));
                converted = true;
            }
            let mut chatgpt_model = false;
            if let Some(models) = provider
                .get_mut(key("models"))
                .and_then(Value::as_sequence_mut)
            {
                for model in models.iter_mut().filter_map(Value::as_mapping_mut) {
                    if model.get(key("kind")).and_then(Value::as_str) == Some("openai-codex") {
                        model.insert(key("kind"), key("openai-chatgpt"));
                        notes.push(format!(
                            "provider `{id}`: model override uses `openai-chatgpt`"
                        ));
                        converted = true;
                    }
                    chatgpt_model |=
                        model.get(key("kind")).and_then(Value::as_str) == Some("openai-chatgpt");
                }
            }
            let uses_chatgpt = chatgpt_model
                || provider.get(key("kind")).and_then(Value::as_str) == Some("openai-chatgpt");
            let retired_route = provider
                .get(key("base_url"))
                .and_then(Value::as_str)
                .is_some_and(|url| {
                    url.trim().split_once("://").is_some_and(|(scheme, rest)| {
                        scheme.eq_ignore_ascii_case("https")
                            && rest.split_once('/').is_some_and(|(authority, path)| {
                                (authority.eq_ignore_ascii_case("chatgpt.com")
                                    || authority.eq_ignore_ascii_case("chatgpt.com:443"))
                                    && path.starts_with("backend-api/")
                            })
                    })
                });
            if uses_chatgpt && retired_route {
                provider.insert(key("base_url"), key("https://api.openai.com/v1"));
                notes.push(format!(
                    "provider `{id}` moves to `https://api.openai.com/v1`"
                ));
                converted = true;
            }
        }
    }
    if !converted {
        return;
    }

    let Some(bundles) = root
        .entry(key("bundles"))
        .or_insert_with(|| Value::Mapping(Mapping::new()))
        .as_mapping_mut()
    else {
        return;
    };
    let Some(builtin) = bundles
        .entry(key("builtin"))
        .or_insert_with(|| Value::Mapping(Mapping::new()))
        .as_mapping_mut()
    else {
        return;
    };
    let bundle = key("hya/openai-oauth");
    if let Some(disable) = builtin
        .get_mut(key("disable"))
        .and_then(Value::as_sequence_mut)
    {
        disable.retain(|id| id != &bundle);
    }
    if let Some(enable) = builtin
        .entry(key("enable"))
        .or_insert_with(|| Value::Sequence(Vec::new()))
        .as_sequence_mut()
        && !enable.contains(&bundle)
    {
        enable.push(bundle);
        notes.push("bundles.builtin.enable: added `hya/openai-oauth` for `openai-chatgpt`".into());
    }
}

/// Provider kinds that 0.52 serves from a provider bundle instead of the core.
const MOVED_PROVIDER_KINDS: [(&str, &str); 4] = [
    ("anthropic", "hya/provider-anthropic"),
    ("google", "hya/provider-google"),
    ("openai-response", "hya/provider-openai"),
    ("grok-build", "hya/provider-grok"),
];

/// OAuth credential types whose login/refresh flows moved into a provider bundle.
const MOVED_OAUTH_TYPES: [(&str, &str); 1] = [("grok-build", "hya/provider-grok")];

/// Read stored OAuth credential `oauth_type` values from legacy YAML files in `auth/`.
fn stored_auth_oauth_types(config_path: &Path) -> Vec<String> {
    let Some(auth_dir) = config_path.parent().map(|dir| dir.join("auth")) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&auth_dir) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("yaml" | "yml")
        ) {
            continue;
        }
        if path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.starts_with('.'))
        {
            continue;
        }
        paths.push(path);
    }
    paths.sort();
    let mut out = Vec::new();
    for path in paths {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(Value::Mapping(map)) = serde_norway::from_str::<Value>(&raw) else {
            continue;
        };
        let kind = map
            .get(Value::String("type".to_owned()))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !kind.eq_ignore_ascii_case("oauth") {
            continue;
        }
        if let Some(oauth_type) = map
            .get(Value::String("oauth_type".to_owned()))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            out.push(oauth_type.to_owned());
        }
    }
    out
}

/// Moved provider bundles that a `profile: bare` config needs (either for a
/// provider/model `kind` or a stored OAuth credential under `auth/*.yaml`) and
/// has not yet enabled (or explicitly disabled).
fn missing_moved_provider_bundles(
    root: &Mapping,
    config_path: &Path,
) -> Vec<(&'static str, String)> {
    let key = |name: &str| Value::String(name.to_owned());
    let Some(builtin) = root
        .get(key("bundles"))
        .and_then(Value::as_mapping)
        .and_then(|bundles| bundles.get(key("builtin")))
        .and_then(Value::as_mapping)
    else {
        return Vec::new();
    };
    if builtin.get(key("profile")).and_then(Value::as_str) != Some("bare") {
        return Vec::new();
    }

    let enabled: Vec<String> = builtin
        .get(key("enable"))
        .and_then(Value::as_sequence)
        .map(|seq| {
            let ids: Vec<String> = seq
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            remap_bundle_id_list(&ids).0
        })
        .unwrap_or_default();
    let disabled: Vec<String> = builtin
        .get(key("disable"))
        .and_then(Value::as_sequence)
        .map(|seq| {
            let ids: Vec<String> = seq
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            remap_bundle_id_list(&ids).0
        })
        .unwrap_or_default();

    let mut kinds = Vec::new();
    if let Some(providers) = root.get(key("providers")).and_then(Value::as_mapping) {
        for provider in providers.values().filter_map(Value::as_mapping) {
            kinds.extend(provider.get(key("kind")).and_then(Value::as_str));
            if let Some(models) = provider.get(key("models")).and_then(Value::as_sequence) {
                kinds.extend(
                    models
                        .iter()
                        .filter_map(Value::as_mapping)
                        .filter_map(|model| model.get(key("kind")).and_then(Value::as_str)),
                );
            }
        }
    }

    let mut missing: Vec<(&'static str, String)> = Vec::new();
    let mut record = |bundle: &'static str, reason: String| {
        if enabled.iter().any(|id| id == bundle)
            || disabled.iter().any(|id| id == bundle)
            || missing.iter().any(|(existing, _)| *existing == bundle)
        {
            return;
        }
        missing.push((bundle, reason));
    };

    for &(kind, bundle) in &MOVED_PROVIDER_KINDS {
        if kinds.contains(&kind) {
            record(
                bundle,
                format!("provides provider kind `{kind}` used by this bare config"),
            );
        }
    }

    let oauth_types = stored_auth_oauth_types(config_path);
    if oauth_types
        .iter()
        .any(|oauth_type| oauth_type == "openai-codex")
    {
        record(
            "hya/openai-oauth",
            "replaces the retired `openai-codex` login. Sign in again with `hya auth login <provider> --oauth chatgpt-plan`".into(),
        );
    }
    for &(oauth_type, bundle) in &MOVED_OAUTH_TYPES {
        if oauth_types.iter().any(|found| found == oauth_type) {
            record(
                bundle,
                format!("provides OAuth flow `{oauth_type}` for saved credentials in `auth/`"),
            );
        }
    }

    missing
}

/// A bare selection no longer reaches the kinds or OAuth flows that moved into
/// provider bundles, so keep a bare config's providers and saved OAuth
/// credentials working by enabling the bundle for every moved kind or stored
/// OAuth type it uses.
fn enable_moved_provider_bundles(root: &mut Mapping, config_path: &Path, notes: &mut Vec<String>) {
    let key = |name: &str| Value::String(name.to_owned());
    let missing = missing_moved_provider_bundles(root, config_path);
    if missing.is_empty() {
        return;
    }
    let Some(builtin) = root
        .get_mut(key("bundles"))
        .and_then(Value::as_mapping_mut)
        .and_then(|bundles| bundles.get_mut(key("builtin")))
        .and_then(Value::as_mapping_mut)
    else {
        return;
    };
    let enable = builtin
        .entry(key("enable"))
        .or_insert_with(|| Value::Sequence(Vec::new()));
    let Some(enable) = enable.as_sequence_mut() else {
        return;
    };
    for (bundle, reason) in missing {
        if enable.iter().any(|id| id.as_str() == Some(bundle)) {
            continue;
        }
        enable.push(Value::String(bundle.to_owned()));
        let note = if reason.contains("provider kind") {
            format!(
                "bundles.builtin.enable: added `{bundle}`, which now provides a provider kind this bare config uses"
            )
        } else {
            format!("bundles.builtin.enable: added `{bundle}` ({reason})")
        };
        notes.push(note);
    }
}

fn parse_yaml_mapping(path: &Path, raw: &str) -> Result<Mapping> {
    if raw.trim().is_empty() {
        return Ok(Mapping::new());
    }
    let val: Value =
        serde_norway::from_str(raw).map_err(|error| MigrationError::InvalidArtifact {
            path: path.into(),
            detail: error.location().map_or_else(
                || "invalid YAML configuration".into(),
                |loc| {
                    format!(
                        "invalid YAML configuration at line {}, column {}",
                        loc.line(),
                        loc.column()
                    )
                },
            ),
        })?;
    match val {
        Value::Mapping(map) => Ok(map),
        Value::Null => Ok(Mapping::new()),
        _ => Err(MigrationError::InvalidArtifact {
            path: path.to_path_buf(),
            detail: "expected a top-level YAML mapping".to_owned(),
        }),
    }
}
