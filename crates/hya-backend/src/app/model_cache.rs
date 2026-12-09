//! JSON caches for provider discovery and the synced model registry.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::provider::registry::{
    ModelRegistry, parse_models_dev_json, parse_models_dev_json_for_families,
};
use crate::provider::{DiscoveredModel, ModelCost, valid_provider_id};

const DISCOVERY_DIR: &str = "models-discovered";
const REGISTRY_FILE: &str = "models-registry.json";
const REGISTRY_URL: &str = "https://models.dev/api.json";

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct CachedModel {
    pub id: String,
    pub display_name: Option<String>,
    pub context_limit: u32,
    pub output_limit: u32,
    pub reasoning_default: Option<String>,
    pub reasoning_variants: Vec<String>,
    pub tools: Option<bool>,
    pub image_input: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_cached_cost")]
    pub cost: Option<ModelCost>,
    pub fetched_at_ms: i64,
}

fn deserialize_cached_cost<'de, D>(deserializer: D) -> Result<Option<ModelCost>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Legacy JSON caches serialized non-finite prices as null.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CachedCost {
        input: Option<f64>,
        output: Option<f64>,
        cache_read: Option<f64>,
        cache_write: Option<f64>,
    }

    Ok(
        Option::<CachedCost>::deserialize(deserializer)?.and_then(|cost| {
            ModelCost::checked(cost.input?, cost.output?, cost.cache_read, cost.cache_write)
        }),
    )
}

fn trim_opt(s: &Option<String>) -> Option<String> {
    s.as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

impl CachedModel {
    pub(crate) fn from_discovered(m: &DiscoveredModel, fetched_at_ms: i64) -> Self {
        Self {
            id: m.id.trim().to_owned(),
            display_name: trim_opt(&m.display_name),
            context_limit: m.context_limit.unwrap_or(0),
            output_limit: m.output_limit.unwrap_or(0),
            reasoning_default: trim_opt(&m.reasoning_default),
            reasoning_variants: m
                .reasoning_variants
                .iter()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .collect(),
            tools: m.tools,
            image_input: m.image_input,
            cost: m.cost,
            fetched_at_ms,
        }
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub(crate) async fn read_all_or_empty() -> BTreeMap<String, Vec<CachedModel>> {
    let mut out = BTreeMap::new();
    let Some(root) = crate::version::paths::cache_dir() else {
        return out;
    };
    let Ok(entries) = std::fs::read_dir(root.join(DISCOVERY_DIR)) else {
        return out;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_suffix(".json"))
            .filter(|id| valid_provider_id(id))
        else {
            continue;
        };
        if let Ok(raw) = std::fs::read_to_string(e.path())
            && let Ok(ms) = serde_json::from_slice(raw.as_bytes())
        {
            out.insert(id.to_owned(), ms);
        }
    }
    out
}

pub async fn store_provider_or_warn(provider_id: &str, models: &[CachedModel]) {
    if !valid_provider_id(provider_id) {
        return;
    }
    let Some(root) = crate::version::paths::cache_dir() else {
        return;
    };
    let path = root.join(DISCOVERY_DIR).join(format!("{provider_id}.json"));
    let Ok(json) = serde_json::to_string_pretty(models) else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || {
        crate::app::agent_model_config::atomic_replace(&path, &json, None)
    })
    .await;
}

fn reg_path(enabled: bool, ttl_hours: u64) -> Option<(PathBuf, Duration)> {
    if !enabled || std::env::var_os("HYA_DISABLE_MODELS_FETCH").is_some_and(|v| v == "1") {
        return None;
    }
    Some((
        crate::version::paths::cache_dir()?.join(REGISTRY_FILE),
        Duration::from_secs(ttl_hours.saturating_mul(3600)),
    ))
}

fn read_reg(path: &Path, families: Option<&BTreeSet<&str>>) -> Option<ModelRegistry> {
    let raw = std::fs::read_to_string(path).ok()?;
    families
        .map_or_else(
            || parse_models_dev_json(&raw),
            |f| parse_models_dev_json_for_families(&raw, f),
        )
        .ok()
}

fn is_fresh(path: &Path, ttl: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|a| a < ttl)
}

async fn fetch_reg(path: PathBuf) -> anyhow::Result<ModelRegistry> {
    let cli = reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(500))
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut resp = cli.get(REGISTRY_URL).send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(c) = resp.chunk().await? {
        anyhow::ensure!(
            bytes.len().saturating_add(c.len()) <= 32 * 1024 * 1024,
            "models.dev registry exceeds 32 MiB"
        );
        bytes.extend_from_slice(&c);
    }
    let raw = String::from_utf8(bytes)?;
    let reg = parse_models_dev_json(&raw)?;
    let _ = tokio::task::spawn_blocking(move || {
        crate::app::agent_model_config::atomic_replace(&path, &raw, None)
    })
    .await;
    Ok(reg)
}

pub(crate) async fn startup_registry(
    enabled: bool,
    ttl: u64,
    families: Option<&BTreeSet<&str>>,
) -> Option<ModelRegistry> {
    let (path, ttl) = reg_path(enabled, ttl)?;
    let cached = read_reg(&path, families);
    if !is_fresh(&path, ttl) || cached.is_none() {
        tokio::spawn(async move {
            let _ = fetch_reg(path).await;
        });
    }
    cached
}

pub(crate) async fn synced_registry(enabled: bool, ttl: u64, force: bool) -> Option<ModelRegistry> {
    let (path, ttl) = reg_path(enabled, ttl)?;
    if !force
        && is_fresh(&path, ttl)
        && let Some(c) = read_reg(&path, None)
    {
        return Some(c);
    }
    fetch_reg(path.clone())
        .await
        .ok()
        .or_else(|| read_reg(&path, None))
}

pub(crate) async fn read_cached_full_registry() -> Option<ModelRegistry> {
    read_reg(&reg_path(true, 0)?.0, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_342_cached_prices_drop_invalid_values() -> anyhow::Result<()> {
        let row = |id,
                   input: serde_json::Value,
                   output: serde_json::Value,
                   cache_read,
                   cache_write| {
            serde_json::json!({
                "id": id,
                "context_limit": 1024,
                "output_limit": 256,
                "reasoning_variants": [],
                "cost": { "input": input, "output": output, "cache_read": cache_read, "cache_write": cache_write },
                "fetched_at_ms": 1,
            })
        };
        let legacy = serde_json::json!([
            row("negative-input", (-1.0).into(), 2.0.into(), 1.0, 1.0),
            row("negative-output", 1.0.into(), (-2.0).into(), 1.0, 1.0),
            row("negative-cache", 0.0.into(), 2.0.into(), -1.0, 0.5),
        ]);
        let rows: Vec<CachedModel> = serde_json::from_slice(&serde_json::to_vec(&legacy)?)?;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].cost, None);
        assert_eq!(rows[1].cost, None);
        assert_eq!(
            rows[2].cost,
            Some(ModelCost {
                input: 0.0,
                output: 2.0,
                cache_read: None,
                cache_write: Some(0.5)
            }),
        );
        let non_finite: CachedModel = serde_json::from_value(row(
            "non-finite-required",
            serde_json::json!(f64::INFINITY),
            2.0.into(),
            1.0,
            1.0,
        ))?;
        assert_eq!(non_finite.cost, None);
        Ok(())
    }
}
