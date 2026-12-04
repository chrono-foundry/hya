//! JSON caches for provider discovery and the synced model registry.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use hya_provider::registry::{
    ModelRegistry, parse_models_dev_json, parse_models_dev_json_for_families,
};
use hya_provider::{DiscoveredModel, ModelCost, valid_provider_id};
use serde::{Deserialize, Serialize};

/// One cached remote model row.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct CachedModel {
    /// Upstream model id.
    pub id: String,
    /// Display name the remote list published.
    pub display_name: Option<String>,
    /// Advertised context window in tokens (`0` = unknown).
    pub context_limit: u32,
    /// Advertised max output tokens (`0` = unknown).
    pub output_limit: u32,
    /// Default reasoning effort label the remote list published.
    pub reasoning_default: Option<String>,
    /// Advertised reasoning effort labels (empty = none published).
    pub reasoning_variants: Vec<String>,
    /// Whether the model advertises tool calling.
    pub tools: Option<bool>,
    /// Whether the model accepts image input.
    pub image_input: Option<bool>,
    /// Pricing in USD per million tokens.
    pub cost: Option<ModelCost>,
    /// Unix milliseconds of the fetch that produced this row.
    pub fetched_at_ms: i64,
}

impl CachedModel {
    /// Build a cache row from one discovered remote model.
    #[must_use]
    pub(crate) fn from_discovered(model: &DiscoveredModel, fetched_at_ms: i64) -> Self {
        Self {
            id: model.id.trim().to_string(),
            display_name: model
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string),
            context_limit: model.context_limit.unwrap_or(0),
            output_limit: model.output_limit.unwrap_or(0),
            reasoning_default: model
                .reasoning_default
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            reasoning_variants: model
                .reasoning_variants
                .iter()
                .map(|variant| variant.trim().to_string())
                .filter(|variant| !variant.is_empty())
                .collect(),
            tools: model.tools,
            image_input: model.image_input,
            cost: model.cost,
            fetched_at_ms,
        }
    }
}

/// Current time in unix milliseconds.
#[must_use]
pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

const DISCOVERY_DIR: &str = "models-discovered";
const REGISTRY_FILE: &str = "models-registry.json";
const REGISTRY_URL: &str = "https://models.dev/api.json";

fn write_json(path: &Path, json: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::app::agent_model_config::atomic_replace(path, json, None)
}

/// Read the last successful provider catalogs from the Hya cache root.
pub(crate) async fn read_all_or_empty() -> BTreeMap<String, Vec<CachedModel>> {
    let mut catalogs = BTreeMap::new();
    let Some(root) = hya_version::paths::cache_dir() else {
        return catalogs;
    };
    let mut entries = match tokio::fs::read_dir(root.join(DISCOVERY_DIR)).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return catalogs,
        Err(error) => {
            eprintln!("hya: read model discovery cache: {error}");
            return catalogs;
        }
    };
    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(error) => {
                eprintln!("hya: read model discovery cache entry: {error}");
                break;
            }
        };
        let name = entry.file_name();
        let Some(provider) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|id| valid_provider_id(id))
        else {
            continue;
        };
        let path = entry.path();
        let result = async {
            let raw = tokio::fs::read_to_string(&path).await?;
            Ok::<_, anyhow::Error>(serde_json::from_str(&raw)?)
        }
        .await;
        match result {
            Ok(models) => {
                catalogs.insert(provider.to_string(), models);
            }
            Err(error) => eprintln!("hya: read {}: {error}", path.display()),
        }
    }
    catalogs
}

/// Atomically replace one provider's JSON discovery cache. Cache failures do
/// not discard models already fetched for the current process.
pub async fn store_provider_or_warn(provider_id: &str, models: &[CachedModel]) {
    if !valid_provider_id(provider_id) {
        eprintln!("hya: invalid provider id for model discovery cache: {provider_id}");
        return;
    }
    let Some(root) = hya_version::paths::cache_dir() else {
        return;
    };
    let path = root.join(DISCOVERY_DIR).join(format!("{provider_id}.json"));
    let json = match serde_json::to_string_pretty(models) {
        Ok(json) => json,
        Err(error) => {
            eprintln!("hya: serialize {}: {error}", path.display());
            return;
        }
    };
    let result = tokio::task::spawn_blocking(move || write_json(&path, &json)).await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("hya: write model discovery cache: {error:#}"),
        Err(error) => eprintln!("hya: write model discovery cache: {error}"),
    }
}

fn registry_cache(enabled: bool, ttl_hours: u64) -> Option<(PathBuf, Duration)> {
    if !enabled || std::env::var_os("HYA_DISABLE_MODELS_FETCH").is_some_and(|value| value == "1") {
        return None;
    }
    Some((
        hya_version::paths::cache_dir()?.join(REGISTRY_FILE),
        Duration::from_secs(ttl_hours.saturating_mul(3600)),
    ))
}

pub(crate) async fn startup_registry(
    enabled: bool,
    ttl_hours: u64,
    families: Option<&BTreeSet<&str>>,
) -> Option<ModelRegistry> {
    let (path, ttl) = registry_cache(enabled, ttl_hours)?;
    load_startup_registry(path, REGISTRY_URL, ttl, families).await
}

pub(crate) async fn synced_registry(
    enabled: bool,
    ttl_hours: u64,
    force: bool,
) -> Option<ModelRegistry> {
    let (path, ttl) = registry_cache(enabled, ttl_hours)?;
    match load_registry(&path, REGISTRY_URL, ttl, force).await {
        Ok(registry) => Some(registry),
        Err(error) => {
            eprintln!("hya: models.dev registry unavailable: {error:#}");
            None
        }
    }
}

async fn registry_is_fresh(path: &Path, ttl: Duration) -> bool {
    tokio::fs::metadata(path)
        .await
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < ttl)
}

async fn read_registry(path: &Path, families: Option<&BTreeSet<&str>>) -> Option<ModelRegistry> {
    let raw = tokio::fs::read_to_string(path).await.ok()?;
    match families {
        Some(families) => parse_models_dev_json_for_families(&raw, families),
        None => parse_models_dev_json(&raw),
    }
    .ok()
}

async fn load_startup_registry(
    path: PathBuf,
    url: &str,
    ttl: Duration,
    families: Option<&BTreeSet<&str>>,
) -> Option<ModelRegistry> {
    let fresh = registry_is_fresh(&path, ttl).await;
    let cached = read_registry(&path, families).await;
    if !fresh || cached.is_none() {
        let url = url.to_owned();
        tokio::spawn(async move {
            if let Err(error) = fetch_registry(path, &url).await {
                tracing::debug!("models.dev background registry refresh skipped: {error:#}");
            }
        });
    }
    cached
}

async fn load_registry(
    path: &Path,
    url: &str,
    ttl: Duration,
    force: bool,
) -> anyhow::Result<ModelRegistry> {
    if !force
        && registry_is_fresh(path, ttl).await
        && let Some(cached) = read_registry(path, None).await
    {
        return Ok(cached);
    }
    match fetch_registry(path.to_owned(), url).await {
        Ok(registry) => Ok(registry),
        Err(error) => read_registry(path, None).await.ok_or(error),
    }
}

async fn fetch_registry(path: PathBuf, url: &str) -> anyhow::Result<ModelRegistry> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(500))
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut response = client.get(url).send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(
            bytes.len().saturating_add(chunk.len()) <= 32 * 1024 * 1024,
            "models.dev registry exceeds 32 MiB"
        );
        bytes.extend_from_slice(&chunk);
    }
    let raw = String::from_utf8(bytes)?;
    let registry = parse_models_dev_json(&raw)?;
    match tokio::task::spawn_blocking(move || write_json(&path, &raw)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::debug!("write synced registry: {error:#}"),
        Err(error) if error.is_cancelled() => {}
        Err(error) => return Err(error.into()),
    }
    Ok(registry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[tokio::test]
    async fn registry_sync_respects_ttl_and_force() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "hya-registry-{}",
            hya_native_v3_wire::domain::SessionId::new()
        ));
        let path = root.join(REGISTRY_FILE);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            for context in [1000, 2000] {
                let (mut stream, _) = listener.accept().await?;
                let mut buffer = [0; 1024];
                let _bytes = stream.read(&mut buffer).await?;
                let raw = format!(
                    r#"{{"openai":{{"models":{{"test":{{"limit":{{"context":{context}}}}}}}}}}}"#
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{raw}",
                    raw.len()
                );
                stream.write_all(response.as_bytes()).await?;
            }
            Ok::<_, std::io::Error>(())
        });
        let limit = |registry: ModelRegistry| {
            registry
                .get("openai", "test")
                .and_then(|row| row.limit.context)
        };
        let ttl = Duration::from_secs(3600);
        assert_eq!(
            limit(load_registry(&path, &url, ttl, false).await?),
            Some(1000)
        );
        assert_eq!(
            limit(load_registry(&path, &url, ttl, false).await?),
            Some(1000)
        );
        assert_eq!(
            limit(load_registry(&path, &url, ttl, true).await?),
            Some(2000)
        );
        server.await??;
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn startup_uses_stale_registry_while_refreshing_in_background() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join(REGISTRY_FILE);
        let stale = r#"{"openai":{"models":{"old":{}}}}"#;
        std::fs::write(&path, stale)?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);

        // The server cannot answer until startup has returned the old data.
        let cached = load_startup_registry(path.clone(), &url, Duration::ZERO, None).await;
        assert!(cached.is_some_and(|registry| registry.get("openai", "old").is_some()));
        let refreshed = r#"{"openai":{"models":{"new":{}}}}"#;
        tokio::time::timeout(Duration::from_secs(3), async {
            let (mut stream, _) = listener.accept().await?;
            let mut buffer = [0; 1024];
            let _bytes = stream.read(&mut buffer).await?;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{refreshed}",
                refreshed.len()
            );
            stream.write_all(response.as_bytes()).await?;
            while tokio::fs::read_to_string(&path).await? == stale {}
            Ok::<_, std::io::Error>(())
        })
        .await??;
        assert_eq!(std::fs::read_to_string(path)?, refreshed);
        Ok(())
    }
}
