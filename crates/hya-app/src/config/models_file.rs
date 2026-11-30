use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::Deserialize;

use super::provider::ProviderConfig;

pub(super) const DEFAULT_MODELS_TOML: &str =
    "#:schema https://hya.ed-aisys.com/schema/v3/models.json\nschema_version = 1\n";

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelsFile {
    schema_version: u32,
    #[serde(default)]
    pub(super) catalog: CatalogFile,
    #[serde(default)]
    pub(super) providers: BTreeMap<String, ProviderConfig>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub(super) struct CatalogFile {
    pub(super) models_dev: bool,
    pub(super) refresh_ttl_hours: u64,
    pub(super) discover_local: bool,
}

impl Default for CatalogFile {
    fn default() -> Self {
        Self {
            models_dev: true,
            refresh_ttl_hours: 24,
            discover_local: true,
        }
    }
}

/// Resolve the models file relative to the layer that selected it, honoring the environment override.
pub fn models_path_from_report(
    config_path: &Path,
    report: &super::EffectiveConfigReport,
) -> PathBuf {
    if let Some(path) = std::env::var_os("HYA_MODELS_CONFIG").filter(|path| !path.is_empty()) {
        return path.into();
    }
    let Some(configured) = report.settings.file.models_file.as_deref() else {
        return config_path.with_file_name("models.toml");
    };
    let anchor = report
        .provenance
        .get(&vec!["models_file".to_owned()])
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

pub(super) fn parse_models(raw: &str) -> anyhow::Result<ModelsFile> {
    let models: ModelsFile = toml::from_str(raw).map_err(|error| {
        anyhow::anyhow!(
            "parse hya models.toml: {}",
            super::file::format_toml_error(&error, raw)
        )
    })?;
    anyhow::ensure!(
        models.schema_version == 1,
        "models.toml requires schema_version = 1"
    );
    Ok(models)
}

pub(super) fn load_models_at(path: &Path) -> anyhow::Result<ModelsFile> {
    match std::fs::read_to_string(path) {
        Ok(raw) => parse_models(&raw).with_context(|| format!("load {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(ModelsFile::default()),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// Validate the models file and enabled provider declarations offline.
pub fn validate_models_file(path: &Path) -> anyhow::Result<()> {
    let models = load_models_at(path)?;
    super::provider::resolve_providers_filtered(&models, None, None, false)
        .with_context(|| format!("validate {}", path.display()))?;
    Ok(())
}

pub(super) struct Preset {
    pub(super) kind: &'static str,
    pub(super) url: &'static str,
    pub(super) key_env: &'static [&'static str],
}

pub(super) fn preset(id: &str) -> Option<Preset> {
    let (kind, url, key_env): (_, _, &[_]) = match id {
        "anthropic" => (
            "anthropic",
            "https://api.anthropic.com/v1",
            &["ANTHROPIC_API_KEY"],
        ),
        "openai" => ("openai", "https://api.openai.com/v1", &["OPENAI_API_KEY"]),
        "google" => (
            "google",
            "https://generativelanguage.googleapis.com/v1beta",
            &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        ),
        "openrouter" => (
            "openai",
            "https://openrouter.ai/api/v1",
            &["OPENROUTER_API_KEY"],
        ),
        "grok" => ("openai", "https://api.x.ai/v1", &["XAI_API_KEY"]),
        "ollama" => ("openai", "http://127.0.0.1:11434/v1", &[]),
        "lmstudio" => ("openai", "http://127.0.0.1:1234/v1", &[]),
        _ => return None,
    };
    Some(Preset { kind, url, key_env })
}

pub(super) fn matches_glob(pattern: &str, text: &str) -> bool {
    let mut pattern = pattern.chars().peekable();
    let mut text = text.chars();
    let mut star = None;
    loop {
        match (pattern.peek().copied(), text.clone().next()) {
            (Some('*'), _) => {
                pattern.next();
                star = Some((pattern.clone(), text.clone()));
            }
            (Some(a), Some(b)) if a == '?' || a == b => {
                pattern.next();
                text.next();
            }
            (None, None) => return true,
            _ => match &mut star {
                Some((rest, candidate)) if !candidate.as_str().is_empty() => {
                    candidate.next();
                    pattern = rest.clone();
                    text = candidate.clone();
                }
                _ => return false,
            },
        }
    }
}
