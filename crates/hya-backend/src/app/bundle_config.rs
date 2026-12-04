//! Resolve and merge the external and inline configuration for a bundle.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use sha2::{Digest as _, Sha256};

/// Environment variable naming the absolute bundle configuration directory.
pub(crate) const HYA_BUNDLE_CONFIG_DIR: &str = "HYA_BUNDLE_CONFIG_DIR";
/// Environment variable naming the absolute bundle configuration file.
pub(crate) const HYA_BUNDLE_CONFIG_FILE: &str = "HYA_BUNDLE_CONFIG_FILE";
/// File name of every bundle configuration file.
pub(crate) const BUNDLE_CONFIG_FILE_NAME: &str = "config.toml";
/// Directory beside the Hya `config.toml` holding user-scope bundle configs.
pub(crate) const USER_BUNDLE_CONFIG_DIR_NAME: &str = "bundles";

/// Where one bundle's configuration is resolved from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BundleConfigScope<'a> {
    /// User-installed bundles.
    User,
    /// A project bundle rooted at its source directory under `.hya/bundles`.
    Project(&'a Path),
}

/// Absolute configuration directory and file for one bundle.
///
/// The file need not exist; absence means an empty configuration.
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

impl BundleConfigLocation {
    /// Absolute configuration directory.
    #[must_use]
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Absolute `config.toml` path inside [`Self::dir`].
    #[must_use]
    pub(crate) fn file(&self) -> &Path {
        &self.file
    }

    /// `HYA_BUNDLE_CONFIG_DIR` / `HYA_BUNDLE_CONFIG_FILE` for executable code.
    #[must_use]
    pub(crate) fn env(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            (
                HYA_BUNDLE_CONFIG_DIR.to_string(),
                self.dir.to_string_lossy().into_owned(),
            ),
            (
                HYA_BUNDLE_CONFIG_FILE.to_string(),
                self.file.to_string_lossy().into_owned(),
            ),
        ])
    }

    fn layers(&self) -> anyhow::Result<(Option<toml::Table>, Option<toml::Table>)> {
        let external = match std::fs::read_to_string(&self.file) {
            Ok(raw) => Some(toml::from_str(&raw).map_err(|error| {
                anyhow::anyhow!(
                    "parse {}: {}",
                    self.file.display(),
                    crate::app::config::format_toml_error(&error, &raw)
                )
            })?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", self.file.display()));
            }
        };
        let inline = if self.snapshot {
            self.inline.clone()
        } else {
            crate::app::config::EngineSettings::load_existing_at(&self.base)?
                .file
                .bundles
                .inline
                .remove(&self.id)
        };
        Ok((external, inline))
    }

    fn effective(&self) -> anyhow::Result<(Option<toml::Table>, bool)> {
        let (external, inline) = self.layers()?;
        let Some(mut effective) = external.or_else(|| inline.as_ref().map(|_| toml::Table::new()))
        else {
            return Ok((None, false));
        };
        let inline_present = inline.is_some();
        if let Some(inline) = inline {
            merge_tables(&mut effective, inline);
        }
        let mut interpolated = false;
        for (_, value) in &mut effective {
            interpolated |= interpolate(value)?;
        }
        Ok((Some(effective), inline_present || interpolated))
    }

    /// Materialize effective TOML inside the process's private directory when needed.
    ///
    /// # Errors
    /// A layer could not be read, parsed, interpolated, or written.
    pub(crate) fn materialize(&self, root: &Path) -> anyhow::Result<Self> {
        let (effective, needs_file) = self.effective()?;
        if let Some(effective) = effective.filter(|_| needs_file) {
            let file = root.join(".hya-effective-config.toml");
            crate::app::agent_model_config::atomic_replace(
                &file,
                &toml::to_string(&effective)?,
                None,
            )?;
            return Ok(Self {
                file,
                ..self.clone()
            });
        }
        Ok(self.clone())
    }

    /// Digest of the external and inline config layers used by a process.
    #[must_use]
    pub(crate) fn content_digest(&self) -> Option<[u8; 32]> {
        let (external, inline) = self.layers().ok()?;
        if external.is_none() && inline.is_none() {
            return None;
        }
        let bytes = serde_json::to_vec(&(external, inline)).ok()?;
        Some(Sha256::digest(bytes).into())
    }
}

/// Resolve one bundle's configuration location.
///
/// `config_file` is the active Hya `config.toml` path (it need not exist); its
/// parent is the Hya config dir. Relative inputs are made absolute against the
/// current directory without touching the filesystem.
///
/// # Errors
///
/// Returns an error when the bundle id is empty or a path cannot be made
/// absolute.
pub(crate) fn bundle_config_location(
    config_file: &Path,
    bundle_id: &str,
    scope: BundleConfigScope<'_>,
) -> anyhow::Result<BundleConfigLocation> {
    let (namespace, name) = split_bundle_id(bundle_id)?;
    let (dir, filename) = match scope {
        BundleConfigScope::User => (
            user_bundle_config_root(config_file).join(namespace),
            format!("{name}.toml"),
        ),
        BundleConfigScope::Project(dir) => (dir.to_owned(), BUNDLE_CONFIG_FILE_NAME.to_owned()),
    };
    let dir = std::path::absolute(&dir)
        .with_context(|| format!("resolve bundle config directory {}", dir.display()))?;
    let file = dir.join(filename);
    Ok(BundleConfigLocation {
        dir,
        file,
        base: config_file.to_owned(),
        id: bundle_id.to_owned(),
        inline: None,
        snapshot: false,
    })
}

/// `<hya config dir>/bundles`: parent of every user-scope bundle config dir.
#[must_use]
pub(crate) fn user_bundle_config_root(config_file: &Path) -> PathBuf {
    config_file
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(USER_BUNDLE_CONFIG_DIR_NAME)
}

/// Snapshot resolver: which bundle ids are project-scoped, and where.
///
/// Project bundles belong to one registered Project, so a resolver describes
/// one catalog scope: build it from that scope's project bundle map
/// (`crate::engine::TurnBinding::project_bundle_dirs`, or the map a Project scope
/// refresh publishes). A project bundle shadows a user install of the same
/// id, so an id present in the project map resolves to its project source
/// directory and every other id resolves to the user scope.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BundleConfigResolver {
    config_file: PathBuf,
    project: BTreeMap<String, PathBuf>,
    inline: Option<BTreeMap<String, toml::Table>>,
}

impl BundleConfigResolver {
    /// Resolver over an explicit project map (`bundle id -> source dir`).
    #[must_use]
    pub fn new(config_file: PathBuf, project: BTreeMap<String, PathBuf>) -> Self {
        Self {
            config_file,
            project,
            inline: None,
        }
    }

    pub(crate) fn with_inline(mut self, inline: BTreeMap<String, toml::Table>) -> Self {
        self.inline = Some(inline);
        self
    }

    /// Active Hya `config.toml` path this resolver is rooted at.
    #[must_use]
    pub(crate) fn config_file(&self) -> &Path {
        &self.config_file
    }

    /// Project-scoped bundle ids and their source directories.
    #[must_use]
    pub(crate) fn project_dirs(&self) -> &BTreeMap<String, PathBuf> {
        &self.project
    }

    pub(crate) fn read(&self, bundle_id: &str) -> anyhow::Result<serde_json::Value> {
        let (table, _) = self.location(bundle_id)?.effective()?;
        Ok(serde_json::to_value(table)?)
    }

    /// Resolve `bundle_id` in whichever scope currently provides it.
    ///
    /// # Errors
    ///
    /// See [`bundle_config_location`].
    pub(crate) fn location(&self, bundle_id: &str) -> anyhow::Result<BundleConfigLocation> {
        let scope = self
            .project
            .get(bundle_id)
            .map_or(BundleConfigScope::User, |dir| {
                BundleConfigScope::Project(dir)
            });
        let mut location = bundle_config_location(&self.config_file, bundle_id, scope)?;
        if let Some(inline) = &self.inline {
            location.snapshot = true;
            location.inline = inline.get(bundle_id).cloned();
        }
        Ok(location)
    }
}

/// Whether a bundle-relative source path is the user-owned configuration file
/// or one of its lock/temporary siblings. Such paths are never part of a
/// project bundle's sources, closure, or content fingerprint.
#[must_use]
pub(crate) fn is_bundle_config_entry(relative: &str) -> bool {
    relative == BUNDLE_CONFIG_FILE_NAME
        || relative
            .strip_prefix('.')
            .and_then(|rest| rest.strip_prefix(BUNDLE_CONFIG_FILE_NAME))
            .is_some_and(|rest| rest.starts_with('.'))
}

pub(crate) fn split_bundle_id(id: &str) -> anyhow::Result<(&str, &str)> {
    if hya_bundle::validation::is_bundle_identity(id)
        && let Some((namespace, name)) = id.split_once('/')
        && !matches!(namespace, "." | "..")
        && !matches!(name, "." | "..")
    {
        return Ok((namespace, name));
    }
    bail!("invalid bundle identity `{id}`; expected ASCII <namespace>/<name>");
}

fn merge_tables(base: &mut toml::Table, higher: toml::Table) {
    for (key, value) in higher {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base)), toml::Value::Table(higher)) => {
                merge_tables(base, higher)
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

fn interpolate(value: &mut toml::Value) -> anyhow::Result<bool> {
    let mut changed = false;
    match value {
        toml::Value::String(raw) => {
            let expanded = crate::app::config::resolve_secret(raw)?;
            changed = expanded != *raw;
            *raw = expanded;
        }
        toml::Value::Table(table) => {
            for (_, value) in table {
                changed |= interpolate(value)?;
            }
        }
        toml::Value::Array(items) => {
            for value in items {
                changed |= interpolate(value)?;
            }
        }
        _ => {}
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_natural_paths_and_materializes_deep_merge() -> anyhow::Result<()> {
        let mut env = crate::app::test_env::EnvGuard::new();
        env.set("HYA_BUNDLE_TEST_VALUE", "from-env");
        let root = std::env::temp_dir().join(format!(
            "hya-bundle-config-{}",
            hya_native_v3_wire::domain::SessionId::new()
        ));
        let base = root.join("config.toml");
        let resolver = BundleConfigResolver::new(base.clone(), BTreeMap::new());
        let location = resolver.location("acme/tools")?;
        assert_eq!(location.file(), root.join("bundles/acme/tools.toml"));
        std::fs::create_dir_all(location.dir())?;
        std::fs::write(
            location.file(),
            r#"
[nested]
keep = 1
replace = [1, 2]
fixture = "{env:HYA_BUNDLE_TEST_VALUE}"
"#,
        )?;
        std::fs::write(
            &base,
            r#"
schema_version = 3
[bundles."acme/tools".nested]
replace = [3]
inline = true
"#,
        )?;
        let effective = resolver.read("acme/tools")?;
        assert_eq!(
            effective,
            serde_json::json!({
                "nested": {"keep": 1, "replace": [3], "fixture": "from-env", "inline": true}
            })
        );
        let materialized = location.materialize(&root)?;
        assert_ne!(location.file(), materialized.file());
        let parsed: toml::Table = toml::from_str(&std::fs::read_to_string(materialized.file())?)?;
        assert_eq!(serde_json::to_value(parsed)?, effective);
        let project = BundleConfigResolver::new(
            base,
            BTreeMap::from([("acme/tools".to_string(), root.join("project"))]),
        );
        assert_eq!(
            project.location("acme/tools")?.file(),
            root.join("project/config.toml")
        );
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
