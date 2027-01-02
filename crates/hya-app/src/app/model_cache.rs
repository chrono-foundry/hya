//! JSON caches for provider discovery and the synced catalogs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::provider::registry::{
    ModelRegistry, parse_models_dev_json, parse_models_dev_json_for_families,
};
use crate::provider::{
    DiscoveredModel, ExposeSecret as _, ModelCost, RouteCredential, valid_provider_id,
};

const DISCOVERY_DIR: &str = "models-discovered";
const REGISTRY_FILE: &str = "models-registry.json";
const REGISTRY_URL: &str = "https://models.dev/api.json";
const LITELLM_FILE: &str = "models-litellm.json";
const LITELLM_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";

#[derive(Debug)]
pub(crate) struct LiteLlmPrices(BTreeMap<String, (String, ModelCost)>);

impl LiteLlmPrices {
    fn parse(raw: &str) -> serde_json::Result<Self> {
        #[derive(Deserialize)]
        struct Row {
            litellm_provider: String,
            input_cost_per_token: f64,
            output_cost_per_token: f64,
            cache_read_input_token_cost: Option<f64>,
            cache_creation_input_token_cost: Option<f64>,
        }

        let rows: BTreeMap<String, &serde_json::value::RawValue> = serde_json::from_str(raw)?;
        let per_million = |price| price * 1_000_000.0;
        Ok(Self(
            rows.into_iter()
                .filter_map(|(id, entry)| {
                    let row: Row = serde_json::from_str(entry.get()).ok()?;
                    let cost = ModelCost::checked(
                        per_million(row.input_cost_per_token),
                        per_million(row.output_cost_per_token),
                        row.cache_read_input_token_cost.map(per_million),
                        row.cache_creation_input_token_cost.map(per_million),
                    )?;
                    Some((id, (row.litellm_provider, cost)))
                })
                .collect(),
        ))
    }

    pub(crate) fn get(&self, provider: &str, model: &str) -> Option<ModelCost> {
        // These built-in provider IDs differ from their names in LiteLLM.
        let provider = match provider {
            "google" => "gemini",
            "grok" => "xai",
            other => other,
        };
        let matching = |id: &str| {
            self.0
                .get(id)
                .filter(|(family, _)| family == provider)
                .map(|(_, cost)| *cost)
        };
        matching(&format!("{provider}/{model}")).or_else(|| matching(model))
    }
}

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

/// The endpoint and credential that a model list was fetched with.
///
/// Two scopes are equal when they send the same request, token included. An OAuth token
/// is renewed about every hour though, and the list it returned is still that account's.
/// The cache therefore also accepts a list that the same account fetched.
#[derive(Clone, Debug)]
pub struct CatalogScope {
    request: String,
    account: Option<String>,
}

impl PartialEq for CatalogScope {
    fn eq(&self, other: &Self) -> bool {
        self.request == other.request
    }
}
impl Eq for CatalogScope {}

impl CatalogScope {
    pub fn new(
        kind: &str,
        url: &str,
        headers: &BTreeMap<String, String>,
        credential: Option<&RouteCredential>,
    ) -> Self {
        let mut headers: Vec<(String, &str)> = headers
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.as_str()))
            .collect();
        headers.sort_unstable();
        let digest = |owner: &[&str]| {
            let mut digest = Sha256::new();
            let endpoint = [kind, url.trim_end_matches('/')];
            let headers = headers.iter().flat_map(|(name, value)| [name, *value]);
            for value in endpoint
                .into_iter()
                .chain(owner.iter().copied())
                .chain(headers)
            {
                digest.update((value.len() as u64).to_be_bytes());
                digest.update(value.as_bytes());
            }
            format!("{:x}", digest.finalize())
        };
        let Some(credential) = credential else {
            return Self {
                request: digest(&["anonymous"]),
                account: None,
            };
        };
        let oauth = credential.oauth_type.as_deref().unwrap_or_default();
        let account = credential.account_id.as_deref().unwrap_or_default();
        let token = credential.token.expose_secret();
        Self {
            request: digest(&["credential", token, oauth, account]),
            account: (!oauth.is_empty() && !account.is_empty())
                .then(|| digest(&["account", oauth, account])),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct ProviderCatalogCache<T> {
    scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    models: T,
}

fn provider_path(provider_id: &str) -> Option<PathBuf> {
    if !valid_provider_id(provider_id) {
        return None;
    }
    Some(
        crate::version::paths::cache_dir()?
            .join(DISCOVERY_DIR)
            .join(format!("{provider_id}.json")),
    )
}

pub(crate) fn read_provider(provider_id: &str, scope: &CatalogScope) -> Option<Vec<CachedModel>> {
    read_cached(&provider_path(provider_id)?, scope)
}

fn read_cached(path: &Path, scope: &CatalogScope) -> Option<Vec<CachedModel>> {
    let raw = std::fs::read(path).ok()?;
    // Older catalogs lack a scope, so their account cannot be determined.
    let cache: ProviderCatalogCache<Vec<CachedModel>> = serde_json::from_slice(&raw).ok()?;
    let same_account = scope.account.is_some() && cache.account == scope.account;
    (cache.scope == scope.request || same_account).then_some(cache.models)
}

pub async fn store_provider_or_warn(
    provider_id: &str,
    scope: &CatalogScope,
    models: &[CachedModel],
) {
    let Some(path) = provider_path(provider_id) else {
        return;
    };
    let Ok(json) = serde_json::to_string_pretty(&ProviderCatalogCache {
        scope: scope.request.clone(),
        account: scope.account.clone(),
        models,
    }) else {
        return;
    };
    // A cancelled task may finish staging but must never publish after losing
    // its caller's generation lock. Only rename in the awaiting task.
    let staged = tokio::task::spawn_blocking(move || {
        crate::app::files::stage_replace(&path, json.as_bytes(), None).map(|tmp| (tmp, path))
    })
    .await;
    if let Ok(Ok((tmp, path))) = staged {
        let _ = tmp.persist(path);
    }
}

/// When each cached provider list was written, by provider ID.
pub(crate) fn cached_providers() -> BTreeMap<String, SystemTime> {
    let Some(dir) = crate::version::paths::cache_dir() else {
        return BTreeMap::new();
    };
    std::fs::read_dir(dir.join(DISCOVERY_DIR))
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let id = name.to_str()?.strip_suffix(".json")?;
            let modified = entry.metadata().ok()?.modified().ok()?;
            valid_provider_id(id).then(|| (id.to_owned(), modified))
        })
        .collect()
}

pub(crate) fn is_provider_expired(provider_id: &str, ttl_hours: u64) -> bool {
    provider_path(provider_id)
        .and_then(|p| std::fs::metadata(p).ok()?.modified().ok())
        .is_some_and(|t| is_expired(t, ttl_hours))
}

/// A time in the future counts as expired: the clock was set back.
pub(crate) fn is_expired(time: SystemTime, ttl_hours: u64) -> bool {
    time.elapsed().map_or(true, |age| age >= ttl(ttl_hours))
}

fn ttl(hours: u64) -> Duration {
    Duration::from_secs(hours.saturating_mul(3600))
}

pub(crate) fn remove_provider(provider_id: &str) -> std::io::Result<()> {
    if let Some(path) = provider_path(provider_id)
        && let Err(err) = std::fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        return Err(err);
    }
    Ok(())
}

/// Remote catalogs are off when the offline-catalogs initializer ran, and in
/// every test binary: that initializer is registered only for Linux/macOS
/// (`.init_array` / `__mod_init_func`), so on Windows it never sets the env
/// var. `cfg!(test)` names exactly the test binaries; the private-home
/// opt-in (`isolated_home_with_catalogs`) keeps cached catalogs in its child.
fn catalogs_disabled() -> bool {
    if std::env::var_os("HYA_DISABLE_MODELS_FETCH").is_some_and(|v| v == "1") {
        return true;
    }
    cfg!(test)
        && !(std::env::var_os("HYA_TEST_PRIVATE_HOME_CASE").is_some()
            && std::env::var_os("HYA_TEST_CACHED_CATALOGS").is_some_and(|v| v == "1"))
}

fn catalog_path(file: &str, enabled: bool, ttl_hours: u64) -> Option<(PathBuf, Duration)> {
    if !enabled || catalogs_disabled() {
        return None;
    }
    Some((
        crate::version::paths::cache_dir()?.join(file),
        ttl(ttl_hours),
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

async fn fetch_catalog<T>(
    path: PathBuf,
    url: &str,
    parse: fn(&str) -> serde_json::Result<T>,
) -> anyhow::Result<T> {
    let cli = reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(500))
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut resp = cli.get(url).send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(c) = resp.chunk().await? {
        anyhow::ensure!(
            bytes.len().saturating_add(c.len()) <= 32 * 1024 * 1024,
            "model catalog exceeds 32 MiB: {url}"
        );
        bytes.extend_from_slice(&c);
    }
    let raw = String::from_utf8(bytes)?;
    let catalog = parse(&raw)?;
    let _ =
        tokio::task::spawn_blocking(move || crate::app::files::atomic_replace(&path, &raw)).await;
    Ok(catalog)
}

pub(crate) async fn startup_registry(
    enabled: bool,
    ttl: u64,
    families: Option<&BTreeSet<&str>>,
) -> Option<ModelRegistry> {
    let (path, ttl) = catalog_path(REGISTRY_FILE, enabled, ttl)?;
    let cached = read_reg(&path, families);
    if !is_fresh(&path, ttl) || cached.is_none() {
        tokio::spawn(async move {
            let _ = fetch_catalog(path, REGISTRY_URL, parse_models_dev_json).await;
        });
    }
    cached
}

pub(crate) async fn synced_registry(enabled: bool, ttl: u64, force: bool) -> Option<ModelRegistry> {
    let (path, ttl) = catalog_path(REGISTRY_FILE, enabled, ttl)?;
    if !force
        && is_fresh(&path, ttl)
        && let Some(c) = read_reg(&path, None)
    {
        return Some(c);
    }
    fetch_catalog(path.clone(), REGISTRY_URL, parse_models_dev_json)
        .await
        .ok()
        .or_else(|| read_reg(&path, None))
}

pub(crate) async fn read_cached_full_registry() -> Option<ModelRegistry> {
    read_reg(&catalog_path(REGISTRY_FILE, true, 0)?.0, None)
}

fn read_litellm(path: &Path) -> Option<LiteLlmPrices> {
    LiteLlmPrices::parse(&std::fs::read_to_string(path).ok()?).ok()
}

async fn read_startup_prices(path: &Path) -> Option<LiteLlmPrices> {
    let file = path.to_owned();
    tokio::task::spawn_blocking(move || read_litellm(&file))
        .await
        .unwrap_or_else(|_| read_litellm(path))
}

pub(crate) async fn startup_litellm(enabled: bool, ttl: u64) -> Option<LiteLlmPrices> {
    let (path, ttl) = catalog_path(LITELLM_FILE, enabled, ttl)?;
    let cached = read_startup_prices(&path).await;
    if !is_fresh(&path, ttl) || cached.is_none() {
        tokio::spawn(async move {
            let _ = fetch_catalog(path, LITELLM_URL, LiteLlmPrices::parse).await;
        });
    }
    cached
}

pub(crate) async fn synced_litellm(enabled: bool, ttl: u64, force: bool) -> Option<LiteLlmPrices> {
    let (path, ttl) = catalog_path(LITELLM_FILE, enabled, ttl)?;
    if !force
        && is_fresh(&path, ttl)
        && let Some(c) = read_litellm(&path)
    {
        return Some(c);
    }
    fetch_catalog(path.clone(), LITELLM_URL, LiteLlmPrices::parse)
        .await
        .ok()
        .or_else(|| read_litellm(&path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn startup_price_read_handles_missing_invalid_and_valid_caches() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(LITELLM_FILE);
        assert!(read_startup_prices(&path).await.is_none());
        std::fs::write(&path, "{")?;
        assert!(read_startup_prices(&path).await.is_none());
        std::fs::write(
            &path,
            r#"{"test/a":{"litellm_provider":"test","input_cost_per_token":0.000001,"output_cost_per_token":0.000002}}"#,
        )?;
        let prices = read_startup_prices(&path)
            .await
            .ok_or_else(|| anyhow::anyhow!("missing prices"))?;
        assert_eq!(
            prices.get("test", "a"),
            ModelCost::checked(1.0, 2.0, None, None)
        );
        assert!(prices.get("other", "a").is_none());
        Ok(())
    }

    // `offline_catalogs` sets `HYA_DISABLE_MODELS_FETCH=1` before `main`, so a test
    // reaches a remote catalog only if it opts in.
    #[test]
    fn test_processes_disable_remote_catalogs_by_default() {
        assert!(catalog_path(REGISTRY_FILE, true, 24).is_none());
        assert!(catalog_path(LITELLM_FILE, true, 24).is_none());
    }

    #[test]
    fn catalog_scope_normalizes_header_names_only() {
        let scope = |headers: &[(&str, &str)]| {
            let headers = headers
                .iter()
                .map(|&(name, value)| (name.to_owned(), value.to_owned()))
                .collect();
            CatalogScope::new("openai", "https://example.test/v1", &headers, None)
        };

        assert_eq!(
            scope(&[("Z-Header", "work"), ("a-header", "en")]),
            scope(&[("z-header", "work"), ("A-Header", "en")])
        );
        assert_ne!(
            scope(&[("X-Tenant", "work")]),
            scope(&[("X-Tenant", "WORK")])
        );

        let collision = scope(&[("X-Tenant", "a"), ("x-tenant", "b")]);
        assert_eq!(collision, scope(&[("X-Tenant", "b"), ("x-tenant", "a")]));
        assert_ne!(collision, scope(&[("x-tenant", "a")]));
        assert_ne!(collision, scope(&[("x-tenant", "b")]));
    }

    #[test]
    fn a_cached_list_outlives_the_oauth_token_but_not_the_account() -> anyhow::Result<()> {
        let scope = |token: &str, account: Option<&str>, oauth: Option<&str>, url: &str| {
            let credential = RouteCredential::new(token, account.map(str::to_owned))
                .with_oauth_type(oauth.map(str::to_owned));
            CatalogScope::new(
                "openai-chatgpt",
                url,
                &Default::default(),
                Some(&credential),
            )
        };
        let (url, plan) = ("https://example.test/v1", Some("chatgpt-plan"));
        let id = uuid::Uuid::now_v7().simple().to_string();
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(id);
        let hit = |stored: &CatalogScope, now: &CatalogScope| {
            let cache = ProviderCatalogCache {
                scope: stored.request.clone(),
                account: stored.account.clone(),
                models: Vec::<CachedModel>::new(),
            };
            std::fs::write(&path, serde_json::to_vec(&cache)?)?;
            anyhow::Ok(read_cached(&path, now).is_some())
        };
        let old = scope("old", Some("a"), plan, url);
        let renewed = scope("new", Some("a"), plan, url);
        // An answer still belongs to one token, so a refused old token cannot sign out a new one.
        assert_ne!(old, renewed);
        assert!(hit(&old, &old)? && hit(&old, &renewed)?);
        for other in [
            scope("new", Some("b"), plan, url),
            scope("new", Some("a"), plan, "https://other.test/v1"),
            scope("new", None, plan, url),
            scope("new", Some("a"), None, url),
        ] {
            assert!(!hit(&old, &other)?);
        }
        // An API key identifies its owner by itself.
        let key = |token| scope(token, None, None, url);
        assert!(hit(&key("k1"), &key("k1"))? && !hit(&key("k1"), &key("k2"))?);
        // A cache from before this field matches only the exact credential.
        std::fs::write(
            &path,
            format!(r#"{{"scope":"{}","models":[]}}"#, old.request),
        )?;
        assert!(read_cached(&path, &old).is_some() && read_cached(&path, &renewed).is_none());
        Ok(())
    }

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
