//! Resolve and merge external and inline configuration for a bundle.

mod settings;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::config::{FileConfig, split_bundle_id, user_bundle_config_root};
use crate::app::bundle_runtime::{BundleConfig, is_native_runtime};
use crate::bundle::{Bundle, PreparedProcessExtension};
use crate::core_kernel::CoreError;
use anyhow::Context as _;
use sha2::{Digest as _, Sha256};

pub const BUNDLE_CONFIG_FILE_NAME: &str = "config.toml";
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BundleConfigScope<'a> {
    User,
    Project(&'a Path),
}
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(crate) struct BundleConfigLocation {
    dir: PathBuf,
    file: PathBuf,
    base: PathBuf,
    id: String,
    #[serde(skip)]
    inline: Option<toml::Table>,
    #[serde(skip)]
    snapshot: bool,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BundleConfigResolver<'a> {
    config_file: PathBuf,
    project: BTreeMap<String, PathBuf>,
    inline: Option<&'a BTreeMap<String, toml::Table>>,
}

impl BundleConfigLocation {
    pub(crate) fn file(&self) -> &Path {
        &self.file
    }
    fn layers(&self) -> anyhow::Result<(Option<toml::Table>, Option<toml::Table>)> {
        let ext = match std::fs::read_to_string(&self.file) {
            Ok(raw) => Some(toml::from_str(&raw).map_err(|e| {
                anyhow::anyhow!(
                    "parse {}: {}",
                    self.file.display(),
                    crate::app::config::format_toml_error(&e, &raw)
                )
            })?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("read {}", self.file.display())),
        };
        let inl = if self.snapshot {
            self.inline.clone()
        } else {
            FileConfig::load_at(&self.base)?
                .bundles
                .inline
                .remove(&self.id)
        };
        Ok((ext, inl))
    }
    fn merged(&self) -> anyhow::Result<(Option<toml::Table>, bool)> {
        let (ext, inl) = self.layers()?;
        let had = inl.is_some();
        let eff = match (ext, inl) {
            (None, None) => return Ok((None, false)),
            (Some(table), None) | (None, Some(table)) => table,
            (Some(mut table), Some(higher)) => {
                merge_tables(&mut table, higher);
                table
            }
        };
        Ok((Some(eff), had))
    }

    /// Only the selected algorithm's non-secret settings enter a pure call.
    /// Keep file and environment references literal, even in sibling tables.
    pub(crate) fn compaction_options(&self) -> anyhow::Result<Vec<u8>> {
        let (mut table, _) = self.merged()?;
        match table.as_mut().and_then(|t| t.remove("compaction")) {
            None => Ok(b"{}".to_vec()),
            Some(toml::Value::Table(options)) => Ok(serde_json::to_vec(&options)?),
            Some(_) => anyhow::bail!("expected a compaction table"),
        }
    }

    fn effective(&self) -> anyhow::Result<(Option<toml::Table>, bool)> {
        let (eff, had) = self.merged()?;
        let Some(mut eff) = eff else {
            return Ok((None, false));
        };
        let interp = eff.iter_mut().try_fold(false, |c, (_, v)| {
            Ok::<_, anyhow::Error>(c | interpolate(v)?)
        })?;
        Ok((Some(eff), had || interp))
    }
    /// What the bundle reads. The merged text is present if inline settings or
    /// secret references make it differ from the bundle's own file.
    pub(crate) fn load(&self) -> anyhow::Result<BundleConfig> {
        let (eff, needs) = self.effective()?;
        let effective = match eff.filter(|_| needs) {
            Some(eff) => Some(toml::to_string(&eff)?),
            None => None,
        };
        Ok(BundleConfig {
            dir: self.dir.clone(),
            file: self.file.clone(),
            effective,
        })
    }
    pub(crate) fn content_digest(&self) -> Option<[u8; 32]> {
        let (e, i) = self.layers().ok()?;
        if e.is_none() && i.is_none() {
            return None;
        }
        Some(Sha256::digest(serde_json::to_vec(&(e, i)).ok()?).into())
    }
}

impl<'a> BundleConfigResolver<'a> {
    pub fn new(config_file: PathBuf, project: BTreeMap<String, PathBuf>) -> Self {
        Self {
            config_file,
            project,
            inline: None,
        }
    }
    pub(crate) fn with_inline(mut self, inline: &'a BTreeMap<String, toml::Table>) -> Self {
        self.inline = Some(inline);
        self
    }
    pub(crate) fn read(&self, id: &str) -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::to_value(self.location(id)?.effective()?.0)?)
    }
    pub(crate) fn location(&self, id: &str) -> anyhow::Result<BundleConfigLocation> {
        let scope = self
            .project
            .get(id)
            .map_or(BundleConfigScope::User, |d| BundleConfigScope::Project(d));
        let mut loc = bundle_config_location(&self.config_file, id, scope)?;
        if let Some(inline) = self.inline {
            loc.snapshot = true;
            loc.inline = inline.get(id).cloned();
        }
        Ok(loc)
    }
}

/// The configuration that a bundle's running source was built from.
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct BundleRuntimeConfig {
    location: BundleConfigLocation,
    digest: Option<[u8; 32]>,
    watched: bool,
}

impl BundleRuntimeConfig {
    pub(crate) fn capture(
        bundle: &Bundle,
        process: Option<&PreparedProcessExtension>,
        location: BundleConfigLocation,
    ) -> Self {
        let has_js_res = bundle.agents().is_empty()
            && (!bundle.tools().is_empty() || !bundle.hooks().is_empty());
        let watched = !is_native_runtime(bundle)
            && (process.is_some() || !bundle.mcp().is_empty() || has_js_res);
        Self {
            digest: watched.then(|| location.content_digest()).flatten(),
            location,
            watched,
        }
    }
    pub(crate) fn location(&self) -> &BundleConfigLocation {
        &self.location
    }
    pub(crate) fn watched(&self) -> bool {
        self.watched
    }
    pub(crate) fn digest(&self) -> Option<[u8; 32]> {
        self.digest
    }
    /// The configuration to start the bundle with. Only a watched bundle gets
    /// the merged text.
    pub(crate) fn load(&self) -> Result<BundleConfig, CoreError> {
        if self.watched {
            return self
                .location
                .load()
                .map_err(|e| CoreError::Invalid(format!("prepare bundle configuration: {e}")));
        }
        Ok(BundleConfig {
            dir: self.location.dir.clone(),
            file: self.location.file.clone(),
            effective: None,
        })
    }
    pub(crate) fn fingerprint(
        &self,
        bundle: &Bundle,
        official: bool,
    ) -> Result<[u8; 32], CoreError> {
        let id = (bundle.digest(), self.watched.then_some(self), official);
        let bytes = serde_json::to_vec(&id)
            .map_err(|e| CoreError::Invalid(format!("encode bundle runtime identity: {e}")))?;
        Ok(Sha256::digest(bytes).into())
    }
}

/// The configuration of a bundle that a sidecar runs for.
pub(crate) fn for_sidecar(
    id: &str,
    project: &BTreeMap<String, PathBuf>,
) -> Result<BundleConfig, CoreError> {
    let config_file = super::config::active_config_path();
    BundleConfigResolver::new(config_file, project.clone())
        .location(id)
        .and_then(|l| l.load())
        .map_err(|e| CoreError::Invalid(format!("prepare bundle configuration: {e:#}")))
}

pub(crate) fn bundle_config_location(
    cfg: &Path,
    id: &str,
    scope: BundleConfigScope<'_>,
) -> anyhow::Result<BundleConfigLocation> {
    let (ns, name) = split_bundle_id(id)?;
    let (dir, fname) = match scope {
        BundleConfigScope::User => (
            user_bundle_config_root(cfg).join(ns),
            format!("{name}.toml"),
        ),
        BundleConfigScope::Project(d) => (d.to_owned(), BUNDLE_CONFIG_FILE_NAME.to_owned()),
    };
    let dir = std::path::absolute(&dir)
        .with_context(|| format!("resolve bundle config dir {}", dir.display()))?;
    Ok(BundleConfigLocation {
        file: dir.join(fname),
        dir,
        base: cfg.to_owned(),
        id: id.to_owned(),
        inline: None,
        snapshot: false,
    })
}
pub fn is_bundle_config_entry(rel: &str) -> bool {
    rel == BUNDLE_CONFIG_FILE_NAME
        || rel
            .strip_prefix('.')
            .and_then(|r| r.strip_prefix(BUNDLE_CONFIG_FILE_NAME))
            .is_some_and(|r| r.starts_with('.'))
}
fn merge_tables(base: &mut toml::Table, higher: toml::Table) {
    for (k, v) in higher {
        match (base.get_mut(&k), v) {
            (Some(toml::Value::Table(b)), toml::Value::Table(h)) => merge_tables(b, h),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}
fn interpolate(v: &mut toml::Value) -> anyhow::Result<bool> {
    match v {
        toml::Value::String(raw) => {
            let exp = crate::app::config::resolve_secret(raw)?;
            let c = exp != *raw;
            *raw = exp;
            Ok(c)
        }
        toml::Value::Table(t) => t
            .iter_mut()
            .try_fold(false, |c, (_, x)| Ok(c | interpolate(x)?)),
        toml::Value::Array(a) => a.iter_mut().try_fold(false, |c, x| Ok(c | interpolate(x)?)),
        _ => Ok(false),
    }
}
