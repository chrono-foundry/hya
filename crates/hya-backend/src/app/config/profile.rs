//! Standalone user profiles and their inheritance.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use anyhow::{Context as _, ensure};
use serde::Deserialize;

use super::layers::{ConfigSource, merge_layer, read_table};

static CLI_PROFILE: RwLock<Option<String>> = RwLock::new(None);

/// Store the process-wide profile selected by the CLI.
pub fn set_cli_profile(name: String) {
    if let Ok(mut slot) = CLI_PROFILE.write() {
        *slot = Some(name);
    }
}

/// Clear the process-wide CLI profile override (for refined flag scans).
pub fn clear_cli_profile() {
    if let Ok(mut slot) = CLI_PROFILE.write() {
        *slot = None;
    }
}

/// Profile provided explicitly on the command line, for daemon forwarding.
#[must_use]
pub fn cli_profile() -> Option<String> {
    CLI_PROFILE.read().ok().and_then(|slot| slot.clone())
}

pub(super) fn profile_override() -> Option<(String, ConfigSource)> {
    cli_profile()
        .map(|name| (name, ConfigSource::Cli("--profile".into())))
        .or_else(|| {
            std::env::var("HYA_PROFILE")
                .ok()
                .filter(|name| !name.is_empty())
                .map(|name| (name, ConfigSource::Env("HYA_PROFILE".into())))
        })
}

/// A profile file. Nested overrides use the same shape as the base config
/// and are validated after inheritance and layer merging.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileConfig {
    /// Human-readable summary.
    pub description: Option<String>,
    /// Parent profile name.
    pub extends: Option<String>,
    /// Override for the models catalog location.
    pub models_file: Option<String>,
    /// Default model.
    pub default_model: Option<String>,
    /// Default agent.
    pub default_agent: Option<String>,
    /// Global reasoning effort.
    pub reasoning: Option<String>,
    /// Named model roles.
    pub roles: Option<toml::Table>,
    /// Legacy named model categories.
    pub categories: Option<toml::Table>,
    /// Agent overrides.
    pub agents: Option<toml::Table>,
    /// Built-in selection and bundle settings.
    pub bundles: Option<toml::Table>,
    /// Plugin declarations and settings.
    pub plugins: Option<toml::Table>,
    /// Named MCP server settings.
    pub mcp: Option<toml::Table>,
    /// User-local permissions file override.
    pub permissions_file: Option<String>,
    /// Named preset in the selected permissions file.
    pub permission_preset: Option<String>,
    /// Tool settings.
    pub tools: Option<toml::Table>,
    /// Context accounting settings.
    pub context: Option<toml::Table>,
    /// Provider retry settings.
    pub provider_retry: Option<toml::Table>,
    /// Estimated in-process projection cache budget in bytes.
    pub projection_cache_budget_bytes: Option<std::num::NonZeroUsize>,
    /// Catalog scope cache settings.
    pub catalog_scopes: Option<toml::Table>,
}

/// Metadata for one standalone profile.
#[derive(Debug)]
pub struct ProfileSummary {
    /// Name accepted by `--profile`.
    pub name: String,
    /// Location of the profile file.
    pub path: PathBuf,
    /// Description declared in this file.
    pub description: Option<String>,
    /// Immediate parent declared in this file.
    pub extends: Option<String>,
}

/// Full inspection of one profile, independent of the active base config.
#[derive(Debug)]
pub struct ProfileDetail {
    /// Metadata declared by the selected profile.
    pub summary: ProfileSummary,
    /// Inheritance order from oldest ancestor to selected profile.
    pub chain: Vec<String>,
    /// Merged overrides after removing profile metadata.
    pub effective: toml::Table,
}

fn profiles_dir(config_file: &Path) -> PathBuf {
    config_file.with_file_name("profiles")
}

/// Resolve a validated profile name relative to the base configuration.
pub(crate) fn profile_path(config_file: &Path, name: &str) -> anyhow::Result<PathBuf> {
    ensure!(
        !name.is_empty()
            && !name.starts_with('.')
            && !name.contains("..")
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
        "invalid profile name {name:?}; use ASCII letters, digits, dots, underscores or hyphens"
    );
    Ok(profiles_dir(config_file).join(format!("{name}.toml")))
}

fn profile_names(config_file: &Path) -> anyhow::Result<Vec<String>> {
    let dir = profiles_dir(config_file);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("list {}", dir.display())),
    };
    let mut names = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if let Some(name) = path.file_stem().and_then(|name| name.to_str())
            && path.extension().is_some_and(|ext| ext == "toml")
            && profile_path(config_file, name).is_ok()
            && path.metadata()?.is_file()
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

fn read_profile(
    path: &Path,
    name: &str,
    mut table: toml::Table,
) -> anyhow::Result<(ProfileSummary, toml::Table)> {
    let profile: ProfileConfig = toml::Value::Table(table.clone())
        .try_into()
        .with_context(|| format!("parse profile {}", path.display()))?;
    table.remove("description");
    table.remove("extends");
    Ok((
        ProfileSummary {
            name: name.to_owned(),
            path: path.to_owned(),
            description: profile.description,
            extends: profile.extends,
        },
        table,
    ))
}

/// List named profiles in deterministic order.
///
/// Returns an error when a profile cannot be read or parsed.
pub fn list_profiles(config_file: &Path) -> anyhow::Result<Vec<ProfileSummary>> {
    profile_names(config_file)?
        .into_iter()
        .map(|name| {
            let path = profile_path(config_file, &name)?;
            let table = read_table(&path)?
                .with_context(|| format!("missing profile {}", path.display()))?;
            read_profile(&path, &name, table).map(|(summary, _)| summary)
        })
        .collect()
}

pub(super) fn profile_chain(
    config_file: &Path,
    name: &str,
    optional_default: bool,
) -> anyhow::Result<Vec<(ProfileSummary, toml::Table)>> {
    let mut chain: Vec<(ProfileSummary, toml::Table)> = Vec::new();
    let mut name = name.to_owned();
    loop {
        let path = profile_path(config_file, &name)?;
        if let Some(index) = chain.iter().position(|(summary, _)| summary.name == name) {
            let cycle = chain[index..]
                .iter()
                .map(|(summary, _)| summary.name.as_str())
                .chain(std::iter::once(name.as_str()))
                .collect::<Vec<_>>()
                .join(" -> ");
            anyhow::bail!("profile inheritance cycle: {cycle}");
        }
        ensure!(
            chain.len() < 8,
            "profile inheritance exceeds depth 8 at {name:?}"
        );
        let Some(table) = read_table(&path)? else {
            if optional_default && chain.is_empty() && name == "default" {
                break;
            }
            let names = profile_names(config_file)?;
            anyhow::bail!(
                "profile {name:?} was not found at {}; available profiles: {}",
                path.display(),
                if names.is_empty() {
                    "(none)".into()
                } else {
                    names.join(", ")
                }
            );
        };
        let (summary, table) = read_profile(&path, &name, table)?;
        let parent = summary.extends.clone();
        chain.push((summary, table));
        let Some(parent) = parent else {
            break;
        };
        name = parent;
    }
    chain.reverse();
    Ok(chain)
}

/// Inspect one profile and resolve its parent chain.
///
/// Returns an error for a missing or invalid profile or inheritance chain.
pub fn show_profile(config_file: &Path, name: &str) -> anyhow::Result<ProfileDetail> {
    let layers = profile_chain(config_file, name, false)?;
    let mut effective = toml::Table::new();
    let mut provenance = Default::default();
    let mut chain = Vec::new();
    let mut summary = None;
    for (profile, table) in layers {
        merge_layer(
            &mut effective,
            table,
            &mut provenance,
            &ConfigSource::Profile {
                name: profile.name.clone(),
                path: profile.path.clone(),
            },
        );
        chain.push(profile.name.clone());
        summary = Some(profile);
    }
    Ok(ProfileDetail {
        summary: summary.context("missing profile")?,
        chain,
        effective,
    })
}
