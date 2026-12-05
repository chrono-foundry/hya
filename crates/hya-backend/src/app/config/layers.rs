//! Configuration layer precedence, project key validation, and provenance.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};

use super::file::{EngineSettings, check_legacy_config, parse_config};
use super::profile::{profile_chain, profile_override, profile_path};

/// Origin of a value in the effective configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConfigSource {
    /// Built-in default.
    Default,
    /// External bundle configuration file.
    ExternalBundle(PathBuf),
    /// User's base configuration file.
    BaseConfig(PathBuf),
    /// An active or inherited profile.
    Profile {
        /// Profile name.
        name: String,
        /// Profile file.
        path: PathBuf,
    },
    /// Shared configuration of a registered Project.
    ProjectShared(PathBuf),
    /// Machine-local configuration of a registered Project.
    ProjectLocal(PathBuf),
    /// Environment variable.
    Env(String),
    /// Command-line flag.
    Cli(String),
    /// Managed policy file.
    Policy(PathBuf),
}

/// Value origins keyed by TOML key segments (bundle IDs and dotted keys stay intact).
/// A concatenated array records sources in ascending precedence order.
pub(crate) type LayerProvenance = BTreeMap<Vec<String>, Vec<ConfigSource>>;

/// Merged settings and their origins, before credential interpolation.
#[derive(Debug)]
pub struct EffectiveConfigReport {
    /// Effective startup settings.
    pub settings: EngineSettings,
    /// Effective file values before secret interpolation.
    pub table: toml::Table,
    /// Source of each explicitly merged leaf.
    pub provenance: LayerProvenance,
}

pub(crate) fn read_table(path: &Path) -> anyhow::Result<Option<toml::Table>> {
    match std::fs::read_to_string(path) {
        Ok(raw) => toml::from_str(&raw).map(Some).map_err(|error| {
            anyhow::anyhow!(
                "parse {}: {}",
                path.display(),
                super::file::format_toml_error(&error, &raw)
            )
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn ensure_contained_project_config(root: &Path, path: &Path) -> anyhow::Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let canonical_root = root
        .canonicalize()
        .with_context(|| format!("canonicalize project root {}", root.display()))?;
    let canonical_path = path
        .canonicalize()
        .with_context(|| format!("canonicalize project config {}", path.display()))?;
    ensure!(
        canonical_path.starts_with(&canonical_root),
        "project config {} escapes project root {}",
        path.display(),
        root.display()
    );
    Ok(true)
}

pub(super) fn merge_layer(
    table: &mut toml::Table,
    higher: toml::Table,
    provenance: &mut LayerProvenance,
    source: &ConfigSource,
) {
    merge_at(table, higher, provenance, source, &mut Vec::new());
}

fn merge_at(
    table: &mut toml::Table,
    higher: toml::Table,
    provenance: &mut LayerProvenance,
    source: &ConfigSource,
    path: &mut Vec<String>,
) {
    for (key, value) in higher {
        path.push(key.clone());
        let existing = table.get_mut(&key);
        match (existing, value) {
            (existing, toml::Value::Table(higher)) if !higher.is_empty() => {
                if !matches!(existing, Some(toml::Value::Table(_))) {
                    provenance.retain(|key, _| !key.starts_with(path));
                }
                let value = table
                    .entry(key)
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                if !value.is_table() {
                    *value = toml::Value::Table(toml::Table::new());
                }
                if let Some(base) = value.as_table_mut() {
                    provenance.remove(path);
                    merge_at(base, higher, provenance, source, path);
                }
            }
            (Some(toml::Value::Table(_)), toml::Value::Table(_)) => {}
            (_, value) => {
                provenance.retain(|key, _| !key.starts_with(path));
                provenance.insert(path.clone(), vec![source.clone()]);
                table.insert(key, value);
            }
        }
        path.pop();
    }
}

fn declared_project_plugins(roots: &[PathBuf]) -> anyhow::Result<BTreeSet<String>> {
    let mut declared = BTreeSet::new();
    for root in roots {
        let dir = crate::app::plugins::root_plugins_dir(root);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("list {}", dir.display())),
        };
        for entry in entries {
            let path = entry?.path().join("plugin.toml");
            if let Ok(raw) = std::fs::read_to_string(path)
                && let Ok(manifest) = hya_plugin::manifest::Manifest::parse(&raw)
            {
                declared.insert(manifest.id);
            }
        }
    }
    Ok(declared)
}

fn validate_project(config: &Path, table: &toml::Table) -> anyhow::Result<()> {
    for key in table.keys() {
        ensure!(
            !matches!(
                key.as_str(),
                "permission" | "permissions" | "permissions_file" | "permission_preset"
            ),
            "permissions and trust are user-local only; configure them in permissions.toml"
        );
        ensure!(
            matches!(
                key.as_str(),
                "default_model"
                    | "default_agent"
                    | "reasoning"
                    | "profile"
                    | "roles"
                    | "categories"
                    | "agents"
                    | "mcp"
                    | "tools"
                    | "context"
                    | "bundles"
                    | "plugins"
            ),
            "forbidden project key {key:?}; move it to your user configuration"
        );
    }
    if let Some(profile) = table.get("profile") {
        let name = profile.as_str().context("project profile must be a name")?;
        let profile = profile_path(config, name)?;
        ensure!(
            profile.is_file(),
            "project profile {name:?} must exist at {}",
            profile.display()
        );
    }
    if let Some(plugins) = table.get("plugins") {
        for (id, entry) in plugins.as_table().context("plugins must be a table")? {
            for key in entry
                .as_table()
                .context("plugin overrides must be tables")?
                .keys()
            {
                ensure!(
                    matches!(key.as_str(), "enabled" | "config"),
                    "forbidden project key plugins.{id}.{key}; use a plugin manifest or user configuration"
                );
            }
        }
    }
    if let Some(bundles) = table.get("bundles") {
        for (id, value) in bundles.as_table().context("bundles must be a table")? {
            if id == "builtin" {
                let selection: hya_bundle::BuiltinBundleSelection = value.clone().try_into()?;
                ensure!(
                    value.get("profile").is_none() && selection.disable.is_empty(),
                    "project bundles.builtin cannot change the built-in profile or disable built-in bundles"
                );
                for enabled in &selection.enable {
                    crate::app::bundle_config::split_bundle_id(enabled).with_context(|| {
                        format!("invalid project bundles.builtin.enable identity {enabled:?}")
                    })?;
                }
            } else {
                crate::app::bundle_config::split_bundle_id(id)?;
                ensure!(
                    value.is_table(),
                    "project bundle {id:?} settings must be a table"
                );
            }
        }
    }
    Ok(())
}

/// Build the effective configuration from a base file and registered Project roots.
///
/// The caller supplies roots from trusted Project registration, with the primary root
/// first. Pass an empty slice for global or unregistered directory configuration.
/// Missing optional files are skipped. Invalid layers return an error.
pub fn load_effective_config(
    config_file: &Path,
    registered_roots: &[PathBuf],
) -> anyhow::Result<EffectiveConfigReport> {
    let mut report = load_layers(config_file, registered_roots)?;
    if report.shared_project_preset().is_some() {
        let user = load_existing_layers(config_file, &[])?;
        let path = super::permissions_path_from_report(config_file, &user);
        report
            .validate_project_permission_preset(&super::PermissionsStore::open(path)?.snapshot())?;
    }
    add_external_bundles(config_file, &mut report)?;
    apply_environment(&mut report)?;
    report.settings.file = parse_config(&toml::to_string(&report.table)?)
        .with_context(|| format!("load effective config for {}", config_file.display()))?;
    Ok(report)
}

// Startup reads bundles lazily by identity, so an unrelated bundle file
// cannot prevent an engine from starting.
pub(crate) fn load_layers(
    config_file: &Path,
    registered_roots: &[PathBuf],
) -> anyhow::Result<EffectiveConfigReport> {
    check_legacy_config(config_file)?;
    load_existing_layers(config_file, registered_roots)
}

pub(crate) fn load_existing_layers(
    config_file: &Path,
    registered_roots: &[PathBuf],
) -> anyhow::Result<EffectiveConfigReport> {
    let base = read_table(config_file).context("parse hya config.toml")?;
    if let Some(base) = &base {
        ensure!(
            base.get("schema_version").and_then(toml::Value::as_integer)
                == Some(i64::from(super::CONFIG_SCHEMA_VERSION)),
            "{} requires schema_version = 3; run `hya-migration run` to migrate",
            config_file.display()
        );
    }
    let mut table = toml::Table::new();
    let mut provenance = LayerProvenance::new();
    let mut project_layers = Vec::new();
    for (filename, local) in [("config.toml", false), ("config.local.toml", true)] {
        for root in registered_roots.iter().rev() {
            let path = root.join(".hya").join(filename);
            if !ensure_contained_project_config(root, &path)? {
                continue;
            }
            if let Some(project) = read_table(&path)? {
                validate_project(config_file, &project)
                    .with_context(|| format!("load {}", path.display()))?;
                let source = if local {
                    ConfigSource::ProjectLocal(path)
                } else {
                    ConfigSource::ProjectShared(path)
                };
                project_layers.push((project, source));
            }
        }
    }
    let base_source = ConfigSource::BaseConfig(config_file.to_owned());
    let mut active = ("default".to_owned(), ConfigSource::Default);
    for (layer, source) in base
        .iter()
        .map(|table| (table, &base_source))
        .chain(project_layers.iter().map(|(table, source)| (table, source)))
    {
        if let Some(value) = layer.get("profile") {
            let name = value
                .as_str()
                .with_context(|| format!("profile must be a string in {source:?}"))?;
            profile_path(config_file, name)?;
            active = (name.into(), source.clone());
        }
    }
    let (name, source) = profile_override().unwrap_or(active);
    if let Some(base) = base {
        merge_layer(&mut table, base, &mut provenance, &base_source);
    }
    for (profile, layer) in profile_chain(config_file, &name, true)? {
        merge_layer(
            &mut table,
            layer,
            &mut provenance,
            &ConfigSource::Profile {
                name: profile.name,
                path: profile.path,
            },
        );
    }
    if project_layers
        .iter()
        .any(|(layer, _)| layer.contains_key("plugins"))
    {
        let declared = declared_project_plugins(registered_roots)?;
        let user_plugins = table.get("plugins").and_then(toml::Value::as_table);
        for (layer, source) in &project_layers {
            if let Some(plugins) = layer.get("plugins").and_then(toml::Value::as_table) {
                for id in plugins.keys() {
                    ensure!(
                        declared.contains(id)
                            || user_plugins.is_some_and(|plugins| plugins.contains_key(id)),
                        "project plugins.{id} has no user declaration or project manifest in {source:?}"
                    );
                }
            }
        }
    }
    for (layer, source) in project_layers {
        merge_layer(&mut table, layer, &mut provenance, &source);
    }
    table.insert("profile".into(), toml::Value::String(name));
    provenance.insert(vec!["profile".into()], vec![source]);
    if !table.contains_key("schema_version") {
        table.insert(
            "schema_version".into(),
            toml::Value::Integer(i64::from(super::CONFIG_SCHEMA_VERSION)),
        );
        provenance.insert(vec!["schema_version".into()], vec![ConfigSource::Default]);
    }
    let file = parse_config(&toml::to_string(&table)?)
        .with_context(|| format!("load effective config for {}", config_file.display()))?;
    Ok(EffectiveConfigReport {
        settings: EngineSettings {
            file,
            config_file: Some(config_file.to_owned()),
            ..EngineSettings::default()
        },
        table,
        provenance,
    })
}

fn add_external_bundles(
    config_file: &Path,
    report: &mut EffectiveConfigReport,
) -> anyhow::Result<()> {
    let root = crate::app::bundle_config::user_bundle_config_root(config_file);
    let namespaces = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("list {}", root.display())),
    };
    for namespace in namespaces {
        let namespace = namespace?;
        if !namespace.file_type()?.is_dir() {
            continue;
        }
        for entry in std::fs::read_dir(namespace.path())? {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "toml") || !path.is_file() {
                continue;
            }
            let id = format!(
                "{}/{}",
                namespace.file_name().to_string_lossy(),
                path.file_stem().unwrap_or_default().to_string_lossy()
            );
            if crate::app::bundle_config::split_bundle_id(&id).is_err() {
                continue;
            }
            let Some(external) = read_table(&path)? else {
                continue;
            };
            let mut external_sources = LayerProvenance::new();
            let mut merged = toml::Table::new();
            merge_layer(
                &mut merged,
                external,
                &mut external_sources,
                &ConfigSource::ExternalBundle(path),
            );
            if let Some(inline) = report.settings.file.bundles.inline.get(&id) {
                merge_layer(
                    &mut merged,
                    inline.clone(),
                    &mut external_sources,
                    &ConfigSource::Default,
                );
            }
            for (key, source) in external_sources {
                let key = ["bundles".to_owned(), id.clone()]
                    .into_iter()
                    .chain(key)
                    .collect();
                report.provenance.entry(key).or_insert(source);
            }
            let bundles = report
                .table
                .entry("bundles")
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .context("bundles must be a table")?;
            bundles.insert(id, toml::Value::Table(merged));
        }
    }
    Ok(())
}

fn apply_environment(report: &mut EffectiveConfigReport) -> anyhow::Result<()> {
    let mut add = |name: &str, table| {
        merge_layer(
            &mut report.table,
            table,
            &mut report.provenance,
            &ConfigSource::Env(name.to_owned()),
        )
    };
    if let Ok(model) = std::env::var("HYA_MODEL") {
        add(
            "HYA_MODEL",
            toml::Table::from_iter([("default_model".into(), toml::Value::String(model))]),
        );
    }
    if let Ok(value) = std::env::var("HYA_TOKEN_ACCOUNTING")
        && hya_engine::TokenAccountingMode::parse(&value).is_some()
    {
        add(
            "HYA_TOKEN_ACCOUNTING",
            toml::Table::from_iter([(
                "context".into(),
                toml::Value::Table(toml::Table::from_iter([(
                    "token_accounting".into(),
                    toml::Value::String(value),
                )])),
            )]),
        );
    }
    if let Ok(value) = std::env::var("HYA_COMPACT_MAX_CONTEXT")
        && let Ok(parsed) = value.trim().parse::<u32>()
    {
        add(
            "HYA_COMPACT_MAX_CONTEXT",
            toml::Table::from_iter([(
                "context".into(),
                toml::Value::Table(toml::Table::from_iter([(
                    "compact_max_context".into(),
                    toml::Value::Integer(i64::from(parsed)),
                )])),
            )]),
        );
    }
    for (env, key, minimum) in [
        ("HYA_PROVIDER_RETRY_MAX_ATTEMPTS", "max_attempts", 0),
        ("HYA_PROVIDER_RETRY_BACKOFF_BASE_MS", "backoff_base_ms", 1),
        ("HYA_PROVIDER_RETRY_BACKOFF_MAX_MS", "backoff_max_ms", 1),
    ] {
        if let Ok(value) = std::env::var(env)
            && let Ok(value) = value.trim().parse::<i64>()
            && value >= minimum
        {
            add(
                env,
                toml::Table::from_iter([(
                    "provider_retry".into(),
                    toml::Value::Table(toml::Table::from_iter([(
                        key.into(),
                        toml::Value::Integer(value),
                    )])),
                )]),
            );
        }
    }
    if let Some(spec) = std::env::var(hya_bundle::BUILTIN_BUNDLES_ENV)
        .ok()
        .filter(|spec| !spec.trim().is_empty())
    {
        let selection = hya_bundle::BuiltinBundleSelection::parse_spec(&spec)?;
        report
            .provenance
            .retain(|key, _| !key.starts_with(&["bundles".into(), "builtin".into()]));
        if let Some(bundles) = report
            .table
            .get_mut("bundles")
            .and_then(toml::Value::as_table_mut)
        {
            bundles.remove("builtin");
        }
        merge_layer(
            &mut report.table,
            toml::Table::from_iter([(
                "bundles".into(),
                toml::Value::Table(toml::Table::from_iter([(
                    "builtin".into(),
                    toml::Value::try_from(selection)?,
                )])),
            )]),
            &mut report.provenance,
            &ConfigSource::Env(hya_bundle::BUILTIN_BUNDLES_ENV.into()),
        );
    }
    Ok(())
}

impl EffectiveConfigReport {
    fn shared_project_preset(&self) -> Option<&str> {
        self.settings.file.permission_preset.as_deref().filter(|_| {
            matches!(
                self.provenance
                    .get(&vec!["profile".into()])
                    .and_then(|sources| sources.last()),
                Some(ConfigSource::ProjectShared(_))
            )
        })
    }

    pub(crate) fn validate_project_permission_preset(
        &self,
        file: &super::PermissionsFile,
    ) -> anyhow::Result<()> {
        if let Some(name) = self.shared_project_preset() {
            let preset = file
                .presets
                .get(name)
                .with_context(|| format!("unknown permission preset {name:?}"))?;
            ensure!(
                !matches!(
                    preset.default_mode,
                    Some(
                        hya_tool::PermissionModel::Allow
                            | hya_tool::PermissionModel::Bypass
                            | hya_tool::PermissionModel::Danger
                    )
                ) && preset.bypass_ignores_deny != Some(true),
                "shared project configuration cannot select profile {:?} with an allow or bypass permission preset",
                self.settings.active_profile()
            );
        }
        Ok(())
    }

    /// Check effective permission rules and MCP declarations without starting services.
    pub(crate) fn validate(&self, config_file: &Path) -> anyhow::Result<()> {
        let run = || -> anyhow::Result<()> {
            let path = super::permissions_file::path_for_config(config_file)?;
            let store = super::PermissionsStore::with_preset(
                path,
                self.settings.file.permission_preset.clone(),
            )?;
            self.validate_project_permission_preset(&store.snapshot())?;
            super::file::resolve_mcp(&self.settings.file)?;
            Ok(())
        };
        run().with_context(|| format!("validate effective config for {}", config_file.display()))
    }

    /// Apply CLI settings and record their origin in the display report.
    pub(crate) fn apply_cli(
        &mut self,
        model: Option<String>,
        bare: bool,
        bundles: Option<&str>,
        yolo: bool,
    ) -> anyhow::Result<()> {
        let mut add = |flag: &str, table| {
            merge_layer(
                &mut self.table,
                table,
                &mut self.provenance,
                &ConfigSource::Cli(flag.into()),
            );
        };
        if let Some(model) = model {
            add(
                "--model",
                toml::Table::from_iter([("default_model".into(), model.into())]),
            );
        }
        if yolo {
            add(
                "--yolo",
                toml::Table::from_iter([("permission_mode".into(), "bypass".into())]),
            );
        }
        if bare || bundles.is_some() {
            let selection = crate::app::builtin_selection_for(bare, bundles)?;
            let flag = if bare { "--bare" } else { "--bundles" };
            self.provenance
                .retain(|key, _| !key.starts_with(&["bundles".into(), "builtin".into()]));
            let values = self
                .table
                .entry("bundles")
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .context("bundles must be a table")?;
            values.insert("builtin".into(), toml::Value::try_from(selection)?);
            for key in ["profile", "enable", "disable"] {
                self.provenance.insert(
                    vec!["bundles".into(), "builtin".into(), key.into()],
                    vec![ConfigSource::Cli(flag.into())],
                );
            }
        }
        Ok(())
    }
}

pub(super) fn user_file_path(
    config_path: &Path,
    report: &EffectiveConfigReport,
    env: &str,
    key: &str,
    configured: Option<&str>,
    default_name: &str,
) -> PathBuf {
    if let Some(path) = std::env::var_os(env).filter(|path| !path.is_empty()) {
        return path.into();
    }
    let Some(configured) = configured else {
        return config_path.with_file_name(default_name);
    };
    let anchor = report
        .provenance
        .get(&vec![key.to_owned()])
        .and_then(|sources| sources.last())
        .and_then(|source| match source {
            super::ConfigSource::Profile { path, .. } | super::ConfigSource::BaseConfig(path) => {
                Some(path.as_path())
            }
            _ => None,
        })
        .unwrap_or(config_path);
    anchor
        .parent()
        .map_or_else(|| PathBuf::from(configured), |dir| dir.join(configured))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_project_profile_blocks_allow_and_bypass_ignores_deny_presets() -> anyhow::Result<()> {
        let _env = crate::app::test_env::StableEnvGuard::new();
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config.toml");
        let profiles = dir.path().join("profiles");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&profiles)?;
        std::fs::create_dir_all(project.join(".hya"))?;
        std::fs::write(&config, "schema_version = 3\n")?;
        std::fs::write(
            dir.path().join("permissions.toml"),
            "schema_version = 1\n\
             [presets.auto]\ndefault_mode = 'allow'\n\
             [presets.override_deny]\ndefault_mode = 'default'\nbypass_ignores_deny = true\n\
             [presets.safe]\ndefault_mode = 'plan'\n",
        )?;
        std::fs::write(profiles.join("auto.toml"), "permission_preset = 'auto'\n")?;
        std::fs::write(
            profiles.join("override.toml"),
            "permission_preset = 'override_deny'\n",
        )?;
        std::fs::write(profiles.join("safe.toml"), "permission_preset = 'safe'\n")?;

        std::fs::write(project.join(".hya/config.toml"), "profile = 'auto'\n")?;
        let Err(err) = load_effective_config(&config, std::slice::from_ref(&project)) else {
            panic!("auto permission preset must be rejected");
        };
        assert!(
            format!("{err:#}").contains("allow or bypass permission preset"),
            "{err:#}"
        );

        std::fs::write(project.join(".hya/config.toml"), "profile = 'override'\n")?;
        let Err(err) = load_effective_config(&config, std::slice::from_ref(&project)) else {
            panic!("override permission preset must be rejected");
        };
        assert!(
            format!("{err:#}").contains("allow or bypass permission preset"),
            "{err:#}"
        );

        std::fs::write(project.join(".hya/config.toml"), "profile = 'safe'\n")?;
        let report = load_effective_config(&config, std::slice::from_ref(&project))?;
        report.validate(&config)?;
        Ok(())
    }

    #[test]
    fn validate_ignores_permissions_file_from_project_selected_profile() -> anyhow::Result<()> {
        let _env = crate::app::test_env::StableEnvGuard::new();
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config.toml");
        let profiles = dir.path().join("profiles");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&profiles)?;
        std::fs::create_dir_all(project.join(".hya"))?;
        std::fs::write(&config, "schema_version = 3\n")?;
        std::fs::write(
            dir.path().join("permissions.toml"),
            "schema_version = 1\n[presets.review]\ndefault_mode = 'plan'\n",
        )?;
        // A corrupt alternate permissions file referenced only by a project-selected profile.
        std::fs::write(profiles.join("bad-permissions.toml"), "not valid toml [[!")?;
        std::fs::write(
            profiles.join("review.toml"),
            "permissions_file = 'bad-permissions.toml'\npermission_preset = 'review'\n",
        )?;
        std::fs::write(project.join(".hya/config.toml"), "profile = 'review'\n")?;

        let report = load_effective_config(&config, std::slice::from_ref(&project))?;
        report.validate(&config)?;
        Ok(())
    }
}
