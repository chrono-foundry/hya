use std::path::PathBuf;

use anyhow::Context as _;
use reqwest::Url;
use serde::{Deserialize, Serialize};

use super::{RegistryClient, atomic_json, segment};

/// Built-in endpoint for the first-party registry.
pub(crate) const OFFICIAL_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/chrono-foundry/hya-registry/main";

/// One effective registry configuration.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegistryEntry {
    /// Local name used for selection and caching.
    pub name: String,
    /// Registry root URL.
    pub url: String,
}

impl RegistryEntry {
    pub(crate) fn validate(&self) -> anyhow::Result<Url> {
        segment(&self.name)?;
        let mut url = Url::parse(&self.url)?;
        validate_url(&url)?;
        anyhow::ensure!(
            url.query().is_none(),
            "registry root URL cannot contain a query"
        );
        let mut path = url
            .path_segments_mut()
            .map_err(|()| anyhow::anyhow!("invalid registry root URL"))?;
        path.pop_if_empty().push("");
        drop(path);
        Ok(url)
    }
}

pub(super) fn validate_url(url: &Url) -> anyhow::Result<()> {
    let allowed = match url.scheme() {
        "https" => url.has_host(),
        "http" => url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|addr| addr.is_loopback())
        }),
        "file" => url.to_file_path().is_ok(),
        _ => false,
    };
    anyhow::ensure!(
        allowed
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "registry URL must use HTTPS, loopback HTTP, or a local file URL without credentials or fragments"
    );
    Ok(())
}

fn config_path() -> PathBuf {
    crate::app::config::expected_config_path().with_file_name("bundle-registries.json")
}

fn default_official() -> RegistryEntry {
    RegistryEntry {
        name: "official".into(),
        url: std::env::var("HYA_REGISTRY_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| OFFICIAL_REGISTRY_URL.into()),
    }
}

/// Persisted registry overrides. The implicit official registry is resolved on load.
#[derive(Default, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegistryConfig {
    #[serde(default)]
    official_disabled: bool,
    #[serde(default)]
    registries: Vec<RegistryEntry>,
}

impl RegistryConfig {
    /// Read the user registry configuration.
    ///
    /// # Errors
    /// The file is unreadable, malformed or contains invalid entries.
    pub(crate) fn load() -> anyhow::Result<Self> {
        let path = config_path();
        let config: Self = match std::fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data)
                .with_context(|| format!("decode {}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let mut names = std::collections::BTreeSet::new();
        for entry in &config.registries {
            entry.validate()?;
            anyhow::ensure!(
                names.insert(&entry.name),
                "duplicate registry {}",
                entry.name
            );
        }
        Ok(config)
    }

    /// Return effective registries with official first, then in configuration order.
    pub(crate) fn entries(&self) -> Vec<RegistryEntry> {
        let mut entries = self.registries.clone();
        if let Some(pos) = entries.iter().position(|r| r.name == "official") {
            let official = entries.remove(pos);
            entries.insert(0, official);
        } else if !self.official_disabled {
            entries.insert(0, default_official());
        }
        entries
    }

    /// Add or replace a named registry and save the configuration.
    ///
    /// # Errors
    /// The entry is invalid or the configuration cannot be saved.
    pub(crate) fn upsert(mut self, entry: RegistryEntry) -> anyhow::Result<()> {
        entry.validate()?;
        if let Some(existing) = self.registries.iter_mut().find(|r| r.name == entry.name) {
            *existing = entry;
        } else {
            self.registries.push(entry);
        }
        atomic_json(&config_path(), &self)
    }

    /// Remove a configured registry or disable the built-in official registry.
    ///
    /// # Errors
    /// The name is unknown or the configuration cannot be saved.
    pub(crate) fn remove(mut self, name: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.entries().iter().any(|r| r.name == name),
            "unknown registry {name:?}"
        );
        self.registries.retain(|r| r.name != name);
        if name == "official" {
            self.official_disabled = true;
        }
        atomic_json(&config_path(), &self)
    }

    /// Open one named registry, a direct registry URL, or all configured roots.
    ///
    /// # Errors
    /// The selector or an effective registry URL is invalid.
    pub(crate) fn clients(&self, selector: Option<&str>) -> anyhow::Result<Vec<RegistryClient>> {
        if let Some(url) = selector.filter(|s| s.contains("://")) {
            return Ok(vec![RegistryClient::new(RegistryEntry {
                name: if url.trim_end_matches('/') == OFFICIAL_REGISTRY_URL {
                    "official".into()
                } else {
                    let parsed = Url::parse(url)?;
                    use sha2::{Digest as _, Sha256};
                    format!("direct-{}", hex::encode(Sha256::digest(parsed.as_str())))
                },
                url: url.into(),
            })?]);
        }
        let entries = self.entries();
        if let Some(name) = selector {
            let entry = entries
                .into_iter()
                .find(|r| r.name == name)
                .with_context(|| format!("unknown registry {name:?}"))?;
            return Ok(vec![RegistryClient::new(entry)?]);
        }
        entries.into_iter().map(RegistryClient::new).collect()
    }
}
