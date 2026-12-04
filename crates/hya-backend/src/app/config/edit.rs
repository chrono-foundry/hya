use std::path::Path;

use anyhow::Context as _;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike, Value, value};

use super::file::{DEFAULT_CONFIG_TOML, config_path, parse_config};
use super::models_file::{
    DEFAULT_MODELS_TOML, load_models_at, models_path_from_report, parse_models,
};
use super::provider::resolve_providers_filtered;

/// Upsert a non-secret OAuth provider route into `models.toml`.
///
/// Creates the file (and parents) when missing. Preserves unrelated top-level
/// keys and the provider's other keys. Does **not** write secrets — tokens
/// live in `auth.json`.
///
/// Existing user-authored model lists remain untouched. OAuth login creates an
/// empty model field for a new provider so the next startup can discover it;
/// fetched or guessed ids are never persisted here.
pub(crate) fn upsert_oauth_provider(
    config_path: &Path,
    provider_id: &str,
    kind: &str,
    base_url: &str,
) -> anyhow::Result<()> {
    upsert_provider_entry(config_path, provider_id, kind, base_url)
        .map(|_| ())
        .map_err(anyhow::Error::from)
}

/// Failure of a configuration edit.
#[derive(Debug, thiserror::Error)]
pub enum ConfigEditError {
    /// The edit would produce an invalid config, or names something absent.
    #[error("{0}")]
    Invalid(String),
    /// The provider or model entry is not in `models.toml`.
    #[error("{0}")]
    NotFound(String),
    /// Reading, parsing, or writing the file failed.
    #[error(transparent)]
    Io(#[from] anyhow::Error),
}

/// Patch for one model's `models` entry. Each field is optional: `None`
/// keeps the entry's current value (or keeps it absent). An empty (after
/// trimming) `display_name` removes `name`; a zero limit removes that
/// `limit.*` key (and an empty `limit` map). `reasoning Some(_)` writes a
/// boolean `reasoning` (`Some(true)` keeps a detailed `reasoning` mapping);
/// there is no clear for `reasoning` here: remove the whole entry instead.
/// Keys this writer does not manage are always preserved.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelEntryOverride {
    /// Entry `name` (display name).
    pub display_name: Option<String>,
    /// Entry `limit.context`.
    pub context_limit: Option<u32>,
    /// Entry `limit.output`.
    pub output_limit: Option<u32>,
    /// Entry `reasoning true|false`.
    pub reasoning: Option<bool>,
}

/// Non-secret facts about one provider declaration in `models.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderDeclaration {
    /// Provider id.
    pub id: String,
    /// `kind` label as written.
    pub kind: String,
    /// `base_url` as written.
    pub base_url: String,
    /// Whether the declaration has a non-empty inline `api_key`.
    pub inline_api_key: bool,
}

pub(crate) fn read_document(path: &Path) -> anyhow::Result<DocumentMut> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            super::file::read_config_at(path)?;
            DEFAULT_CONFIG_TOML.to_owned()
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    parse_config(&raw)?;
    raw.parse()
        .with_context(|| format!("parse {}", path.display()))
}

pub(crate) fn write_document(path: &Path, doc: &DocumentMut) -> Result<(), ConfigEditError> {
    let rendered = doc.to_string();
    parse_config(&rendered).map_err(|error| ConfigEditError::Invalid(format!("{error:#}")))?;

    write_rendered(path, &rendered)
}

fn write_rendered(path: &Path, rendered: &str) -> Result<(), ConfigEditError> {
    let permissions = match std::fs::metadata(path) {
        Ok(metadata) => Some(metadata.permissions()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(anyhow::Error::from(error).into()),
    };
    crate::app::agent_model_config::atomic_replace(path, rendered, permissions)?;
    Ok(())
}

pub(super) fn provider_file_path(config_path: &Path) -> anyhow::Result<std::path::PathBuf> {
    let report = super::load_layers(config_path, &[])?;
    Ok(models_path_from_report(config_path, &report))
}

/// Path of the active standalone provider and model file.
///
/// # Errors
/// The base configuration could not be read or parsed.
pub(crate) fn active_models_path() -> anyhow::Result<std::path::PathBuf> {
    provider_file_path(&super::file::active_config_path())
}

fn read_models_document(path: &Path) -> anyhow::Result<DocumentMut> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            DEFAULT_MODELS_TOML.to_owned()
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    parse_models(&raw).with_context(|| format!("load {}", path.display()))?;
    Ok(raw.parse()?)
}

fn write_models_document(path: &Path, doc: &DocumentMut) -> Result<(), ConfigEditError> {
    let rendered = doc.to_string();
    let validation = parse_models(&rendered)
        .and_then(|file| resolve_providers_filtered(&file, None, None, false));
    validation.map_err(|error| ConfigEditError::Invalid(format!("{error:#}")))?;
    write_rendered(path, &rendered)
}

pub(crate) fn table_at<'a>(
    parent: &'a mut dyn TableLike,
    key: &str,
) -> anyhow::Result<&'a mut dyn TableLike> {
    if !parent.contains_key(key) {
        parent.insert(key, Item::Table(Table::new()));
    }
    parent
        .get_mut(key)
        .and_then(Item::as_table_like_mut)
        .with_context(|| format!("{key} must be a table"))
}

pub(crate) fn set_value(table: &mut dyn TableLike, key: &str, new: impl Into<Value>) {
    let mut new = new.into();
    if let Some(old) = table.get_mut(key).and_then(Item::as_value_mut) {
        *new.decor_mut() = old.decor().clone();
        *old = new;
    } else {
        table.insert(key, Item::Value(new));
    }
}

/// Add or update a provider's kind and base URL, preserving its model list.
/// Returns whether the provider was created.
///
/// # Errors
/// The configuration could not be read, validated, or written.
pub fn upsert_provider_entry(
    config_path: &Path,
    provider_id: &str,
    kind: &str,
    base_url: &str,
) -> Result<bool, ConfigEditError> {
    let path = provider_file_path(config_path)?;
    let _lock = crate::app::agent_model_config::lock_for(&path)?;
    let mut doc = read_models_document(&path)?;
    let providers = table_at(doc.as_table_mut(), "providers")?;
    let created = !providers.contains_key(provider_id);
    let provider = table_at(providers, provider_id)?;
    set_value(provider, "kind", kind);
    set_value(provider, "base_url", base_url);
    if !provider.contains_key("models") {
        provider.insert("models", value(Array::new()));
    }
    write_models_document(&path, &doc)?;
    Ok(created)
}

fn model_entry_id(entry: &Value) -> Option<&str> {
    entry
        .as_str()
        .or_else(|| entry.as_inline_table()?.get("id")?.as_str())
        .map(str::trim)
}

fn provider_at<'a>(
    doc: &'a mut DocumentMut,
    id: &str,
) -> Result<&'a mut dyn TableLike, ConfigEditError> {
    doc.get_mut("providers")
        .and_then(Item::as_table_like_mut)
        .and_then(|providers| providers.get_mut(id))
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| ConfigEditError::NotFound(format!("provider not configured: {id}")))
}

fn patch_model(entry: &mut dyn TableLike, metadata: &ModelEntryOverride) -> anyhow::Result<()> {
    match metadata.display_name.as_deref().map(str::trim) {
        Some("") => {
            entry.remove("name");
        }
        Some(name) => set_value(entry, "name", name),
        None => {}
    }
    if metadata.context_limit.is_some() || metadata.output_limit.is_some() {
        let limit = table_at(entry, "limit")?;
        for (field, tokens) in [
            ("context", metadata.context_limit),
            ("output", metadata.output_limit),
        ] {
            match tokens {
                Some(0) => {
                    limit.remove(field);
                }
                Some(tokens) => set_value(limit, field, i64::from(tokens)),
                None => {}
            }
        }
        if limit.is_empty() {
            entry.remove("limit");
        }
    }
    match metadata.reasoning {
        Some(true)
            if entry
                .get("reasoning")
                .and_then(Item::as_table_like)
                .is_some() => {}
        Some(reasoning) => set_value(entry, "reasoning", reasoning),
        None => {}
    }
    Ok(())
}

/// Patch one configured model, adding it when absent.
///
/// # Errors
/// The provider is missing, or the configuration could not be read, validated, or written.
pub fn set_model_entry(
    config_path: &Path,
    provider_id: &str,
    model_id: &str,
    metadata: &ModelEntryOverride,
) -> Result<(), ConfigEditError> {
    let path = provider_file_path(config_path)?;
    let _lock = crate::app::agent_model_config::lock_for(&path)?;
    let mut doc = read_models_document(&path)?;
    let provider = provider_at(&mut doc, provider_id)?;
    if !provider.contains_key("models") {
        provider.insert("models", value(Array::new()));
    }
    let models = provider.get_mut("models").context("missing models")?;
    if let Some(table) = models.as_table_like_mut() {
        patch_model(table_at(table, model_id)?, metadata)?;
    } else if let Some(tables) = models.as_array_of_tables_mut() {
        let position = tables.iter().position(|entry| {
            entry.get("id").and_then(Item::as_str).map(str::trim) == Some(model_id)
        });
        if let Some(entry) = position.and_then(|index| tables.get_mut(index)) {
            patch_model(entry, metadata)?;
        } else {
            let mut entry = Table::new();
            entry.insert("id", value(model_id));
            patch_model(&mut entry, metadata)?;
            tables.push(entry);
        }
    } else {
        let array = models.as_array_mut().context("models must be an array")?;
        let position = array
            .iter()
            .position(|entry| model_entry_id(entry) == Some(model_id));
        let mut entry = position
            .and_then(|index| array.get(index))
            .and_then(Value::as_inline_table)
            .cloned()
            .unwrap_or_else(|| {
                let mut table = InlineTable::new();
                table.insert("id", Value::from(model_id));
                table
            });
        patch_model(&mut entry, metadata)?;
        let updated = if entry.len() == 1 {
            Value::from(model_id)
        } else {
            Value::InlineTable(entry)
        };
        match position {
            Some(index) => {
                array.replace(index, updated);
            }
            None => array.push(updated),
        }
    }
    write_models_document(&path, &doc)
}

/// Remove a configured model. Returns whether a matching entry existed.
///
/// # Errors
/// The provider is missing, or the configuration could not be read, validated, or written.
pub fn remove_model_entry(
    config_path: &Path,
    provider_id: &str,
    model_id: &str,
) -> Result<bool, ConfigEditError> {
    let path = provider_file_path(config_path)?;
    let _lock = crate::app::agent_model_config::lock_for(&path)?;
    let mut doc = read_models_document(&path)?;
    let Some(models) = provider_at(&mut doc, provider_id)?.get_mut("models") else {
        return Ok(false);
    };
    let removed = if let Some(table) = models.as_table_like_mut() {
        table.remove(model_id).is_some()
    } else if let Some(tables) = models.as_array_of_tables_mut() {
        let indices: Vec<_> = tables
            .iter()
            .enumerate()
            .filter_map(|(index, table)| {
                (table.get("id").and_then(Item::as_str).map(str::trim) == Some(model_id))
                    .then_some(index)
            })
            .collect();
        for &index in indices.iter().rev() {
            tables.remove(index);
        }
        !indices.is_empty()
    } else {
        let array = models.as_array_mut().context("models must be an array")?;
        let before = array.len();
        array.retain(|entry| model_entry_id(entry) != Some(model_id));
        array.len() != before
    };
    if removed {
        write_models_document(&path, &doc)?;
    }
    Ok(removed)
}

/// Remove a provider. Returns whether it was declared.
///
/// # Errors
/// The configuration could not be read, validated, or written.
pub(crate) fn remove_provider_entry(
    config_path: &Path,
    provider_id: &str,
) -> Result<bool, ConfigEditError> {
    let path = provider_file_path(config_path)?;
    let _lock = crate::app::agent_model_config::lock_for(&path)?;
    let mut doc = read_models_document(&path)?;
    let removed = doc
        .get_mut("providers")
        .and_then(Item::as_table_like_mut)
        .and_then(|providers| providers.remove(provider_id))
        .is_some();
    if removed {
        write_models_document(&path, &doc)?;
    }
    Ok(removed)
}

/// Set `default_model` in `config.toml`, creating the file with `schema_version = 3`
/// if it does not exist and preserving every other key and comment.
///
/// # Errors
/// [`ConfigEditError::Io`] or [`ConfigEditError::Invalid`] for read/parse/write failures.
pub(crate) fn set_default_model(config_path: &Path, model: &str) -> Result<(), ConfigEditError> {
    let model = model.trim();
    if model.is_empty() {
        return Err(ConfigEditError::Invalid(
            "default_model must not be empty".to_owned(),
        ));
    }
    let _lock = crate::app::agent_model_config::lock_for(config_path)?;
    let mut doc = read_document(config_path)?;
    doc["default_model"] = value(model);
    write_document(config_path, &doc)
}

/// Dotted paths outside the provider table that reference its models.
///
/// # Errors
/// The configuration could not be read or parsed.
pub(crate) fn provider_model_references(provider_id: &str) -> anyhow::Result<Vec<String>> {
    fn walk(item: &Item, path: &str, prefix: &str, out: &mut Vec<String>) {
        if item
            .as_str()
            .is_some_and(|text| text.trim().starts_with(prefix))
        {
            out.push(path.to_string());
        } else if let Some(table) = item.as_table_like() {
            for (name, child) in table.iter() {
                walk(child, &format!("{path}.{name}"), prefix, out);
            }
        } else if let Some(array) = item.as_array() {
            for (index, child) in array.iter().enumerate() {
                walk(
                    &Item::Value(child.clone()),
                    &format!("{path}[{index}]"),
                    prefix,
                    out,
                );
            }
        }
    }
    let Some(path) = config_path() else {
        return Ok(Vec::new());
    };
    let doc = read_document(&path)?;
    let mut out = Vec::new();
    let prefix = format!("{provider_id}/");
    for (name, item) in doc.iter().filter(|(name, _)| *name != "providers") {
        walk(item, name, &prefix, &mut out);
    }
    Ok(out)
}

/// Non-secret provider declarations from the active TOML configuration.
///
/// # Errors
/// The configuration could not be read or parsed.
pub fn provider_declarations() -> anyhow::Result<Vec<ProviderDeclaration>> {
    let path = super::file::active_config_path();
    let models_file = provider_file_path(&path)?;
    let models = load_models_at(&models_file)?;
    let mut out = Vec::new();
    for (id, provider) in models.providers {
        if !provider.enabled {
            continue;
        }
        let (kind, base_url) = provider.endpoint(&id)?;
        let preset_key = super::models_file::preset(&id).is_some_and(|preset| {
            preset
                .key_env
                .iter()
                .any(|name| std::env::var(name).is_ok_and(|key| !key.trim().is_empty()))
        });
        out.push(ProviderDeclaration {
            kind: kind.to_owned(),
            base_url: base_url.to_owned(),
            inline_api_key: provider
                .api_key
                .as_deref()
                .map_or(preset_key, |key| !key.trim().is_empty()),
            id,
        });
    }
    Ok(out)
}
