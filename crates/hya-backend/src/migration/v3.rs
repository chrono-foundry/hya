mod permissions;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use toml::{Table, Value as Toml};

use crate::migration::MigrationTargets;
use crate::migration::backup::{
    ArtifactKind, BackupTarget, atomic_write_bytes_with_mode, file_mode, sqlite_sidecar_paths,
    sync_parent_dir,
};
use crate::migration::config_v1_to_v2::ConfigMigrationPlan;
use crate::migration::error::{MigrationError, Result};
use crate::migration::tui_v1_to_v2::TuiMigrationPlan;

#[derive(Default)]
pub(crate) struct Plan {
    pub(crate) notes: Vec<String>,
    writes: Vec<(PathBuf, ArtifactKind, Vec<u8>)>,
    deletes: Vec<BackupTarget>,
    empty_dirs: BTreeSet<PathBuf>,
}

impl Plan {
    pub(crate) async fn build(
        targets: &MigrationTargets,
        config: &ConfigMigrationPlan,
        tui: &TuiMigrationPlan,
    ) -> Result<Self> {
        let mut plan = Self {
            notes: if config.needs_migration {
                config.notes.clone()
            } else {
                Vec::new()
            },
            ..Self::default()
        };
        let legacy_permissions = plan.config(targets, config)?;
        plan.permissions(targets, legacy_permissions).await?;
        plan.auth(targets)?;
        plan.tui(targets, tui)?;
        for path in [&targets.model_cache_db]
            .into_iter()
            .cloned()
            .chain(sqlite_sidecar_paths(&targets.model_cache_db))
        {
            if exists(&path)? {
                plan.delete(&path, ArtifactKind::ModelCacheDb);
            }
        }
        let mut seen = BTreeSet::new();
        for target in plan.backup_targets() {
            let path = std::path::absolute(&target.path)
                .map_err(|e| MigrationError::io(&target.path, "resolve migration path", e))?;
            if !seen.insert(path) {
                return Err(invalid(&target.path, "migration paths overlap"));
            }
            match fs::symlink_metadata(&target.path) {
                Ok(meta) if !meta.is_file() => {
                    return Err(invalid(&target.path, "expected a regular file"));
                }
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(MigrationError::io(
                        &target.path,
                        "inspect migration file",
                        e,
                    ));
                }
            }
        }
        Ok(plan)
    }

    pub(crate) fn backup_targets(&self) -> Vec<BackupTarget> {
        self.writes
            .iter()
            .map(|(path, kind, _)| BackupTarget {
                path: path.clone(),
                kind: *kind,
            })
            .chain(self.deletes.iter().cloned())
            .collect()
    }

    pub(crate) fn apply(&self) -> Result<()> {
        for (path, kind, bytes) in &self.writes {
            let mode = match kind {
                ArtifactKind::AuthJson => {
                    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                        if !exists(parent)? {
                            let mut builder = fs::DirBuilder::new();
                            builder.recursive(true);
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::DirBuilderExt as _;
                                builder.mode(0o700);
                            }
                            builder.create(parent).map_err(|e| {
                                MigrationError::io(parent, "create private auth directory", e)
                            })?;
                        } else {
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt as _;
                                fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                                    .map_err(|e| {
                                        MigrationError::io(
                                            parent,
                                            "restrict private auth directory permissions",
                                            e,
                                        )
                                    })?;
                            }
                        }
                    }
                    Some(0o600)
                }
                ArtifactKind::ConfigToml
                | ArtifactKind::ModelsToml
                | ArtifactKind::PermissionsToml => Some(0o600),
                _ => file_mode(path),
            };
            atomic_write_bytes_with_mode(path, bytes, mode)?;
            if fs::read(path).map_err(|e| MigrationError::io(path, "verify migrated file", e))?
                != *bytes
            {
                return Err(invalid(path, "migrated file failed read-back verification"));
            }
            match kind {
                ArtifactKind::ConfigToml => crate::app::config::validate_base_config(path)
                    .map_err(|_| {
                        invalid(path, "migrated configuration does not match the v3 schema")
                    })?,
                ArtifactKind::ModelsToml => crate::app::config::validate_models_file(path)
                    .map_err(|_| {
                        invalid(path, "migrated catalog does not match the models schema")
                    })?,
                ArtifactKind::PermissionsToml => {
                    permissions::validate(path)?;
                }
                ArtifactKind::AuthJson => {
                    use crate::app::auth::{CredentialStore as _, JsonFileCredentialStore};
                    JsonFileCredentialStore::new(path.clone())
                        .list()
                        .map_err(|_| {
                            invalid(path, "migrated credentials do not match the auth schema")
                        })?;
                }
                _ => {}
            }
        }
        for target in &self.deletes {
            fs::remove_file(&target.path)
                .map_err(|e| MigrationError::io(&target.path, "remove legacy file", e))?;
            sync_parent_dir(&target.path);
        }
        for dir in self.empty_dirs.iter().rev() {
            if dir.is_symlink() {
                continue;
            }
            match fs::remove_dir(dir) {
                Ok(()) => sync_parent_dir(dir),
                Err(e)
                    if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty) => {}
                Err(e) => return Err(MigrationError::io(dir, "remove empty legacy directory", e)),
            }
        }
        Ok(())
    }

    fn delete(&mut self, path: &Path, kind: ArtifactKind) {
        self.deletes.push(BackupTarget {
            path: path.into(),
            kind,
        });
    }

    fn toml(&mut self, path: &Path, kind: ArtifactKind, schema: &str, table: Table) -> Result<()> {
        let mut table = table;
        let version_key = if schema == "tui" {
            "version"
        } else {
            "schema_version"
        };
        let version = table
            .remove(version_key)
            .and_then(|v| v.as_integer())
            .ok_or_else(|| invalid(path, "missing output schema version"))?;
        let body = toml::to_string_pretty(&table)
            .map_err(|_| invalid(path, "cannot serialize migrated TOML"))?;
        let raw = format!(
            "#:schema https://hya.ed-aisys.com/schema/v3/{schema}.json\n{version_key} = {version}\n{body}"
        );
        self.writes.push((path.into(), kind, raw.into_bytes()));
        Ok(())
    }

    fn json(&mut self, path: &Path, kind: ArtifactKind, value: &impl Serialize) -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(value)
            .map_err(|_| invalid(path, "cannot serialize migrated JSON"))?;
        bytes.push(b'\n');
        self.writes.push((path.into(), kind, bytes));
        Ok(())
    }

    fn config(
        &mut self,
        targets: &MigrationTargets,
        legacy: &ConfigMigrationPlan,
    ) -> Result<Option<Toml>> {
        let path = &targets.config;
        let raw = read(path)?;
        let bundles_root = path.with_file_name("bundles");
        let mut bundle_files = BTreeMap::new();
        for dir in children(&bundles_root)? {
            let file = dir.join("config.yml");
            if dir.is_dir()
                && let Some(raw) = read(&file)?
            {
                bundle_files.insert(file, raw);
            }
        }
        if raw.is_none() && bundle_files.is_empty() {
            return Ok(None);
        }
        let dest = path.with_file_name("config.toml");
        let mut config = legacy
            .new_config_yaml
            .as_ref()
            .or(raw.as_ref())
            .map(|raw| yaml_table(path, raw))
            .transpose()?
            .unwrap_or_default();
        config.insert("schema_version".into(), Toml::Integer(3));
        let providers = config.remove("providers");
        let permissions = config.remove("permission");

        let original_bundle_files: Vec<_> = bundle_files.keys().cloned().collect();
        bundle_files.extend(legacy.bundle_config_writes.clone());
        let mut pins = Table::new();
        for (file, raw) in bundle_files {
            let id = decode_bundle_id(&file)?;
            let mut table = yaml_table(&file, &raw)?;
            if let Some(agents) = table.remove("agents") {
                merge_missing(&mut pins, require_table(&file, agents)?);
            }
            let bundles = config
                .entry("bundles")
                .or_insert_with(|| Toml::Table(Table::new()))
                .as_table_mut()
                .ok_or_else(|| invalid(path, "bundles must be a table"))?;
            if bundles.insert(id, Toml::Table(table)).is_some() {
                return Err(invalid(&file, "duplicate inline bundle configuration"));
            }
        }
        if !pins.is_empty() {
            let agents = config
                .entry("agents")
                .or_insert_with(|| Toml::Table(Table::new()))
                .as_table_mut()
                .ok_or_else(|| invalid(path, "agents must be a table"))?;
            merge_missing(agents, pins);
        }

        if let Some(mut existing) = read_toml(&dest)? {
            require_version(&dest, &existing, "schema_version", 3)?;
            merge_missing(&mut existing, config);
            config = existing;
        }
        self.toml(&dest, ArtifactKind::ConfigToml, "config", config)?;

        if let Some(providers) = providers {
            let models = path.with_file_name("models.toml");
            let mut old = read_toml(&models)?
                .unwrap_or_else(|| Table::from_iter([("schema_version".into(), Toml::Integer(1))]));
            require_version(&models, &old, "schema_version", 1)?;
            let before = old.clone();
            let added = require_table(path, providers)?;
            let table = old
                .entry("providers")
                .or_insert_with(|| Toml::Table(Table::new()))
                .as_table_mut()
                .ok_or_else(|| invalid(&models, "providers must be a table"))?;
            for (id, provider) in added {
                table.entry(id).or_insert(provider);
            }
            if old != before || !exists(&models)? {
                self.toml(&models, ArtifactKind::ModelsToml, "models", old)?;
            } else {
                crate::app::config::validate_models_file(&models).map_err(|_| {
                    invalid(&models, "existing catalog does not match the models schema")
                })?;
            }
        }
        if raw.is_some() {
            self.delete(path, ArtifactKind::ConfigYaml);
        }
        for file in original_bundle_files {
            self.delete(&file, ArtifactKind::BundleConfig);
            if let Some(parent) = file.parent() {
                self.empty_dirs.insert(parent.into());
            }
            self.empty_dirs.insert(bundles_root.clone());
        }
        Ok(permissions)
    }

    fn auth(&mut self, targets: &MigrationTargets) -> Result<()> {
        let mut legacy = BTreeMap::new();
        for path in children(&targets.auth_dir)? {
            if !matches!(
                path.extension().and_then(|v| v.to_str()),
                Some("yaml" | "yml")
            ) {
                continue;
            }
            let id = path
                .file_stem()
                .and_then(|v| v.to_str())
                .ok_or_else(|| invalid(&path, "invalid provider filename"))?;
            validate_provider(&path, id)?;
            let Some(raw) = read(&path)? else { continue };
            let mut value: Map<String, Value> = serde_norway::from_str(&raw)
                .map_err(|_| invalid(&path, "invalid legacy credential document"))?;
            let kind = match value.get("type") {
                None | Some(Value::Null) => "api".into(),
                Some(Value::String(s)) if s.trim().is_empty() => "api".into(),
                Some(Value::String(s)) => s.trim().to_ascii_lowercase(),
                _ => return Err(invalid(&path, "invalid credential type")),
            };
            if kind == "oauth"
                && value
                    .get("oauth_type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.trim() == "openai-codex")
            {
                self.notes.push(format!(
                    "Retired OAuth credentials for `{id}`: install and enable `hya/openai-oauth`, then sign in again with `hya auth login {id} --oauth chatgpt-plan`"
                ));
                self.delete(&path, ArtifactKind::AuthYaml);
                self.empty_dirs.insert(targets.auth_dir.clone());
                continue;
            }
            if kind == "api" {
                let token_missing = match value.get("token") {
                    None | Some(Value::Null) => true,
                    Some(Value::String(s)) => s.trim().is_empty(),
                    _ => false,
                };
                if token_missing
                    && let Some(Value::String(access)) = value.remove("access_token")
                    && !access.trim().is_empty()
                {
                    value.insert("token".into(), Value::String(access));
                }
            }
            value.insert("type".into(), Value::String(kind));
            let credential: Credential = serde_json::from_value(Value::Object(value))
                .map_err(|_| invalid(&path, "incomplete or unsupported legacy credential"))?;
            credential.validate(&path)?;
            if let Some(prior) = legacy.insert(id.to_owned(), credential.clone())
                && prior != credential
            {
                return Err(invalid(
                    &path,
                    "conflicting legacy credentials for provider",
                ));
            }
            self.delete(&path, ArtifactKind::AuthYaml);
        }
        if legacy.is_empty() {
            return Ok(());
        }
        let path = &targets.auth_json;
        let mut auth: BTreeMap<String, Value> = read_json(path)?.unwrap_or_default();
        let store = crate::app::auth::JsonFileCredentialStore::new(path.clone());
        for id in auth.keys() {
            store
                .accounts(id)
                .map_err(|_| invalid(path, "existing credentials do not match the auth schema"))?;
        }
        for (id, credential) in legacy {
            auth.entry(id).or_insert(
                serde_json::to_value(credential)
                    .map_err(|_| invalid(path, "cannot serialize migrated credential"))?,
            );
        }
        self.json(path, ArtifactKind::AuthJson, &auth)?;
        self.empty_dirs.insert(targets.auth_dir.clone());
        Ok(())
    }

    fn tui(&mut self, targets: &MigrationTargets, legacy: &TuiMigrationPlan) -> Result<()> {
        let path = &targets.tui_toml;
        let prefs_path = &targets.tui_json;
        let state = &targets.tui_state;
        let raw = read(prefs_path)?;
        let prefs: Option<Map<String, Value>> = legacy
            .new_tui_json
            .as_ref()
            .or(raw.as_ref())
            .map(|raw| parse_json(prefs_path, raw))
            .transpose()?;
        if prefs.is_none() && legacy.new_tui_toml.is_none() {
            return Ok(());
        }
        let mut tui = if let Some(raw) = &legacy.new_tui_toml {
            parse_toml(path, raw)?
        } else {
            read_toml(path)?.unwrap_or_default()
        };
        if tui.contains_key("version") {
            require_version(path, &tui, "version", 2)?;
        }
        tui.insert("version".into(), Toml::Integer(2));
        if let Some(mut prefs) = prefs {
            let mut output: Map<String, Value> = read_json(state)?.unwrap_or_default();
            for (old, new) in [
                ("theme", "theme"),
                ("vim", "vim"),
                ("notifications", "notifications"),
                ("permissionMode", "permission_mode"),
            ] {
                if let Some(val) = prefs.remove(old)
                    && !val.is_null()
                    && !tui.contains_key(new)
                {
                    tui.insert(new.into(), toml_value(prefs_path, val)?);
                }
            }
            if let Some(keys) = prefs.remove("keybindings").filter(|v| !v.is_null()) {
                let Value::Object(mut keys) = keys else {
                    return Err(invalid(prefs_path, "keybindings must be an object"));
                };
                let declared = tui
                    .entry("keys")
                    .or_insert_with(|| Toml::Table(Table::new()))
                    .as_table_mut()
                    .ok_or_else(|| invalid(path, "keys must be a table"))?;
                let mut disabled = Map::new();
                keys.retain(|key, value| {
                    if value.is_null() {
                        if !declared.contains_key(key) {
                            disabled.insert(key.clone(), Value::Null);
                        }
                        false
                    } else {
                        true
                    }
                });
                for (key, value) in keys {
                    if !declared.contains_key(&key) {
                        declared.insert(key, toml_value(prefs_path, value)?);
                    }
                }
                // JSON state can represent disabled keys and overrides the whole TOML map.
                if !disabled.is_empty() && !output.contains_key("keybindings") {
                    for (key, binding) in declared {
                        disabled.insert(
                            key.clone(),
                            serde_json::to_value(binding)
                                .map_err(|_| invalid(path, "invalid keybinding"))?,
                        );
                    }
                    output.insert("keybindings".into(), Value::Object(disabled));
                }
            }
            for key in [
                "paneLayout",
                "seenNotices",
                "extensionEnabled",
                "extensionTrusted",
                "extensionSandbox",
            ] {
                if let Some(val) = prefs.remove(key).filter(|v| !v.is_null()) {
                    output.entry(key).or_insert(val);
                }
            }
            self.delete(prefs_path, ArtifactKind::TuiJson);
            self.json(state, ArtifactKind::TuiStateJson, &output)?;
        }
        self.toml(path, ArtifactKind::TuiToml, "tui", tui)
    }
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Credential {
    Api {
        token: String,
    },
    Oauth {
        oauth_type: String,
        access_token: String,
        refresh_token: String,
        expires_at: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        id_token: Option<String>,
    },
}

impl Credential {
    fn validate(&self, path: &Path) -> Result<()> {
        let valid = match self {
            Self::Api { token } => !token.trim().is_empty(),
            Self::Oauth {
                oauth_type,
                access_token,
                refresh_token,
                expires_at,
                ..
            } => [oauth_type, access_token, refresh_token, expires_at]
                .iter()
                .all(|s| !s.trim().is_empty()),
        };
        if !valid {
            return Err(invalid(path, "empty credential field"));
        }
        Ok(())
    }
}

fn validate_provider(path: &Path, id: &str) -> Result<()> {
    crate::app::auth::validate_provider_id(id)
        .map_err(|_| invalid(path, "invalid credential provider identifier"))
}

fn invalid(path: &Path, detail: &str) -> MigrationError {
    MigrationError::InvalidArtifact {
        path: path.into(),
        detail: detail.into(),
    }
}

fn exists(path: &Path) -> Result<bool> {
    path.try_exists()
        .map_err(|e| MigrationError::io(path, "inspect migration path", e))
}

fn read(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(MigrationError::io(path, "read migration file", e)),
    }
}

fn children(path: &Path) -> Result<Vec<PathBuf>> {
    let dir = match fs::read_dir(path) {
        Ok(dir) => dir,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(MigrationError::io(path, "read migration directory", e)),
    };
    let mut children = dir
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| MigrationError::io(path, "read migration directory entry", e))?;
    children.sort();
    Ok(children)
}

fn decode_bundle_id(file: &Path) -> Result<String> {
    let encoded = file
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .ok_or_else(|| invalid(file, "invalid encoded bundle ID"))?;
    let mut bytes = encoded.as_bytes().iter().copied();
    let mut decoded = Vec::new();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = bytes.next().and_then(|b| char::from(b).to_digit(16));
            let low = bytes.next().and_then(|b| char::from(b).to_digit(16));
            let (Some(high), Some(low)) = (high, low) else {
                return Err(invalid(file, "invalid percent escape in bundle ID"));
            };
            decoded.push(((high << 4) | low) as u8);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).map_err(|_| invalid(file, "bundle ID is not UTF-8"))
}

fn yaml_table(path: &Path, raw: &str) -> Result<Table> {
    let value: Value = serde_norway::from_str(raw)
        .map_err(|_| invalid(path, "invalid legacy YAML configuration"))?;
    if value.is_null() {
        return Ok(Table::new());
    }
    require_table(path, toml_value(path, value)?)
}

fn toml_value(path: &Path, value: Value) -> Result<Toml> {
    Ok(match value {
        Value::Object(map) => {
            // YAML parses unquoted `{env:VAR}` or `{file:/path}` references as a singleton map.
            if let (1, Some((key, Value::Null))) = (map.len(), map.iter().next())
                && (key.strip_prefix("env:").is_some_and(is_env_name)
                    || key
                        .strip_prefix("file:")
                        .is_some_and(|path| !path.trim().is_empty()))
            {
                return Ok(Toml::String(format!("{{{key}}}")));
            }
            Toml::Table(
                map.into_iter()
                    .filter(|(_, v)| !v.is_null())
                    .map(|(k, v)| Ok((k, toml_value(path, v)?)))
                    .collect::<Result<Table>>()?,
            )
        }
        Value::Array(items) => Toml::Array(
            items
                .into_iter()
                .map(|v| toml_value(path, v))
                .collect::<Result<_>>()?,
        ),
        Value::String(s) => {
            let reference = s
                .strip_prefix("${")
                .and_then(|v| v.strip_suffix('}'))
                .filter(|v| is_env_name(v));
            if let Some(var) = reference {
                Toml::String(format!("{{env:{var}}}"))
            } else {
                Toml::String(s)
            }
        }
        scalar => Toml::try_from(scalar)
            .map_err(|_| invalid(path, "value cannot be represented in TOML"))?,
    })
}

fn is_env_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn require_table(path: &Path, value: Toml) -> Result<Table> {
    match value {
        Toml::Table(table) => Ok(table),
        _ => Err(invalid(path, "expected a table")),
    }
}

fn merge_missing(target: &mut Table, incoming: Table) {
    for (key, value) in incoming {
        match (target.entry(key), value) {
            (toml::map::Entry::Vacant(entry), value) => {
                entry.insert(value);
            }
            (toml::map::Entry::Occupied(mut entry), Toml::Table(value)) => {
                if let Some(existing) = entry.get_mut().as_table_mut() {
                    merge_missing(existing, value);
                }
            }
            _ => {}
        }
    }
}

fn require_version(path: &Path, table: &Table, key: &str, version: i64) -> Result<()> {
    if table.get(key).and_then(Toml::as_integer) != Some(version) {
        return Err(invalid(path, &format!("requires {key} = {version}")));
    }
    Ok(())
}

fn read_toml(path: &Path) -> Result<Option<Table>> {
    read(path)?.map(|raw| parse_toml(path, &raw)).transpose()
}

fn parse_toml(path: &Path, raw: &str) -> Result<Table> {
    toml::from_str(raw).map_err(|_| invalid(path, "invalid TOML document"))
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    read(path)?.map(|raw| parse_json(path, &raw)).transpose()
}

fn parse_json<T: DeserializeOwned>(path: &Path, raw: &str) -> Result<T> {
    serde_json::from_str(raw).map_err(|_| invalid(path, "invalid JSON document"))
}
