use crate::provider_kinds::ProviderKinds;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hya_provider::{
    AuthPresence, CatalogDiscoveryRequest, CatalogFailure, HttpProvider, ModelCatalogSource,
    Protocol, ProviderAuthState, ProviderCatalogResult, ProviderCatalogSnapshot,
    ProviderCatalogSource, ProviderCatalogState, ProviderDiscoveryOutcome, ProviderModel,
    ProviderRouter, ReasoningEffort, RouteCredential, discover_models,
};

use super::ResolvedConfig;
use super::edit::ConfigEditError;
use super::file::{EngineSettings, FileConfig, active_config_path, resolve_mcp};
use super::models_file::{ModelsFile, load_models_at, models_path_from_report};
use super::provider::{
    EffectiveModel, ParsedProvider, ProviderCredential, ProviderSupport, is_local_preset,
    kind_protocol, merge_provider_models, provider_support, resolve_provider_credential,
    resolve_providers_filtered, route_for_models, status_auth, validate_base_url,
};

/// One provider deferred to background discovery refresh (no cached rows,
/// or a discovery-only provider with an empty `models:` list).
#[derive(Clone)]
pub struct PendingCatalogDiscovery {
    /// Declared provider id.
    pub provider_id: String,
    /// Catalog base URL from config.
    pub base_url: String,
    pub(crate) provider: ParsedProvider,
    pub(crate) kinds: Arc<ProviderKinds>,
    pub(crate) implicit: bool,
    pub(crate) filtered_registry: bool,
}

/// A read and schema-checked `config.toml`, before its provider kinds resolve.
pub struct ParsedConfig {
    path: std::path::PathBuf,
    file: FileConfig,
    models: ModelsFile,
    permissions_store: Arc<super::PermissionsStore>,
}

impl ParsedConfig {
    pub(crate) fn permission_settings(&self) -> (Arc<super::PermissionsStore>, Option<String>) {
        (
            self.permissions_store.clone(),
            self.file.permission_preset.clone(),
        )
    }

    /// The file's installed bundle selection (`bundles.builtin`).
    #[must_use]
    pub fn builtin_bundles(&self) -> &hya_bundle::BuiltinBundleSelection {
        &self.file.bundles.builtin
    }

    /// The configured `default_model`, if set.
    #[must_use]
    pub fn default_model(&self) -> Option<&str> {
        self.file.default_model.as_deref()
    }

    /// Number of declared providers in the active models catalog.
    #[must_use]
    pub fn provider_count(&self) -> usize {
        self.models.providers.len()
    }
}

fn failed_result(error: &CatalogFailure) -> ProviderCatalogResult {
    match error {
        CatalogFailure::Decode
        | CatalogFailure::Schema
        | CatalogFailure::BodyTooLarge
        | CatalogFailure::PaginationLimit => ProviderCatalogResult::Invalid,
        CatalogFailure::InvalidUrl
        | CatalogFailure::UnsafeUrl
        | CatalogFailure::Redirect
        | CatalogFailure::Transport
        | CatalogFailure::Timeout
        | CatalogFailure::HttpStatus { .. } => ProviderCatalogResult::Unavailable,
    }
}

pub(super) struct ProviderPlanResult {
    /// One route per effective protocol in the provider's model list (a single
    /// route unless entries override `kind`), all sharing the provider id,
    /// base URL, credential, and retry policy.
    pub(super) routes: Vec<HttpProvider>,
    pub(super) models: Vec<ProviderModel>,
    pub(super) state: ProviderCatalogState,
}

/// What a discovery run does to the provider's model cache rows.
#[derive(Clone, Debug)]
enum CacheAction {
    /// Replace the rows with a fresh remote list (possibly empty).
    Replace(Vec<crate::model_cache::CachedModel>),
    /// Keep the existing rows (transient failure: stale beats nothing).
    Keep,
}

/// Outcome of one remote model-list fetch for a provider.
#[derive(Clone, Debug)]
pub struct DiscoveryResult {
    auth: ProviderAuthState,
    result: ProviderCatalogResult,
    cache: CacheAction,
    error: Option<String>,
}

impl DiscoveryResult {
    /// Whether the list was fetched and parsed (possibly empty).
    #[must_use]
    pub fn ok(&self) -> bool {
        matches!(
            self.result,
            ProviderCatalogResult::Models | ProviderCatalogResult::Empty
        )
    }

    /// Stable wire label: `models`, `empty`, `auth_required`,
    /// `auth_rejected`, `unavailable`, `invalid`, or `unsupported`.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match (self.auth, self.result) {
            (ProviderAuthState::AuthRequired, _) => "auth_required",
            (ProviderAuthState::AuthRejected, _) => "auth_rejected",
            (_, ProviderCatalogResult::Models) => "models",
            (_, ProviderCatalogResult::Empty) => "empty",
            (_, ProviderCatalogResult::Invalid) => "invalid",
            (_, ProviderCatalogResult::Unsupported) => "unsupported",
            (_, ProviderCatalogResult::Unavailable | ProviderCatalogResult::Offline) => {
                "unavailable"
            }
        }
    }

    /// Bounded, non-secret failure description.
    #[must_use]
    pub fn error_message(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Number of remote models fetched.
    #[must_use]
    pub fn model_count(&self) -> usize {
        match &self.cache {
            CacheAction::Replace(rows) => rows.len(),
            CacheAction::Keep => 0,
        }
    }

    /// Ids of the fetched models, in endpoint order (empty unless fetched).
    #[must_use]
    pub fn model_ids(&self) -> Vec<&str> {
        match &self.cache {
            CacheAction::Replace(rows) => rows.iter().map(|row| row.id.as_str()).collect(),
            CacheAction::Keep => Vec::new(),
        }
    }

    fn timed_out(auth: ProviderAuthState) -> Self {
        Self {
            auth,
            result: ProviderCatalogResult::Unavailable,
            cache: CacheAction::Keep,
            error: Some(CatalogFailure::Timeout.to_string()),
        }
    }
}

/// Fetch one provider's remote model list (bounded; no retry loop).
///
/// A 401/403 clears the provider's cached rows (they are not usable with this
/// credential); a transport, status, or decode failure keeps them.
async fn discover_provider(
    kinds: &ProviderKinds,
    provider: &ParsedProvider,
    credential: &ProviderCredential,
    protocol: Arc<dyn Protocol>,
) -> DiscoveryResult {
    let current = if credential.saved
        && let Some(dir) = crate::auth::auth_dir()
    {
        match crate::auth::cached_auth(&dir).credential(&provider.id, true) {
            Ok(saved) => saved.map(|saved| {
                RouteCredential::new(
                    saved.credential().access_token(),
                    saved
                        .credential()
                        .oauth()
                        .and_then(|oauth| oauth.account_id.clone()),
                )
            }),
            Err(error) => {
                return DiscoveryResult {
                    auth: ProviderAuthState::AuthRequired,
                    result: ProviderCatalogResult::Unavailable,
                    cache: CacheAction::Keep,
                    error: Some(error.to_string()),
                };
            }
        }
    } else {
        credential.route_credential()
    };
    let presence = |auth: AuthPresence| match auth {
        AuthPresence::Credentialed => ProviderAuthState::Credentialed,
        AuthPresence::Unauthenticated => ProviderAuthState::Unauthenticated,
    };
    let fetched_at = crate::model_cache::now_ms();
    let request = CatalogDiscoveryRequest::new(
        provider.id.clone(),
        protocol.clone(),
        provider.base_url.clone(),
        current.clone(),
    )
    .with_headers(provider.headers.clone());
    let discover = async {
        match kinds.host_codec(protocol.kind()) {
            Some(codec) => {
                hya_provider::http::host_codec::discover(
                    codec.as_ref(),
                    &provider.base_url,
                    current,
                    &provider.headers,
                )
                .await
            }
            None => discover_models(request).await,
        }
    };
    let result = if is_local_preset(&provider.id) {
        match tokio::time::timeout(std::time::Duration::from_millis(200), discover).await {
            Ok(result) => result,
            Err(_) => return DiscoveryResult::timed_out(status_auth(credential)),
        }
    } else {
        discover.await
    };
    match result {
        ProviderDiscoveryOutcome::Discovered { models, auth } => {
            let rows = models
                .iter()
                .filter(|model| provider.id != "hya" || model.id != "offline")
                .map(|model| crate::model_cache::CachedModel::from_discovered(model, fetched_at))
                .collect::<Vec<_>>();
            DiscoveryResult {
                auth: presence(auth),
                result: if rows.is_empty() {
                    ProviderCatalogResult::Empty
                } else {
                    ProviderCatalogResult::Models
                },
                cache: CacheAction::Replace(rows),
                error: None,
            }
        }
        ProviderDiscoveryOutcome::Empty { auth } => DiscoveryResult {
            auth: presence(auth),
            result: ProviderCatalogResult::Empty,
            cache: CacheAction::Replace(Vec::new()),
            error: None,
        },
        ProviderDiscoveryOutcome::AuthRequired => DiscoveryResult {
            auth: ProviderAuthState::AuthRequired,
            result: ProviderCatalogResult::Unavailable,
            cache: CacheAction::Replace(Vec::new()),
            error: Some("the model list requires an API key (HTTP 401/403)".to_string()),
        },
        ProviderDiscoveryOutcome::AuthRejected => DiscoveryResult {
            auth: ProviderAuthState::AuthRejected,
            result: ProviderCatalogResult::Unavailable,
            cache: CacheAction::Replace(Vec::new()),
            error: Some("the provider rejected the API key (HTTP 401/403)".to_string()),
        },
        ProviderDiscoveryOutcome::Unsupported { .. } => DiscoveryResult {
            auth: status_auth(credential),
            result: ProviderCatalogResult::Unsupported,
            cache: CacheAction::Keep,
            error: Some("no model-list adapter for this provider kind".to_string()),
        },
        ProviderDiscoveryOutcome::Failed { error } => DiscoveryResult {
            auth: status_auth(credential),
            result: failed_result(&error),
            cache: CacheAction::Keep,
            error: Some(error.to_string()),
        },
    }
}

/// Apply a discovery result to the provider's cached rows, persisting a
/// replacement, and return the rows to plan with.
async fn apply_discovery(
    provider_id: &str,
    cached: Vec<crate::model_cache::CachedModel>,
    discovery: &DiscoveryResult,
) -> Vec<crate::model_cache::CachedModel> {
    match &discovery.cache {
        CacheAction::Replace(rows) => {
            crate::model_cache::store_provider_or_warn(provider_id, rows).await;
            rows.clone()
        }
        CacheAction::Keep => cached,
    }
}

/// Fetch the model list of a provider that is not saved yet, with `api_key`
/// as its credential, exactly as a saved provider would be fetched. Nothing
/// is written; pass the result to [`store_discovery`] once the provider is
/// saved.
///
/// # Errors
/// [`ConfigEditError::Invalid`] for a `kind` label `kinds` does not have or
/// a bad base URL.
pub async fn probe_provider(
    provider_id: &str,
    kind: &str,
    base_url: &str,
    api_key: Option<&str>,
    kinds: &ProviderKinds,
) -> Result<DiscoveryResult, ConfigEditError> {
    let protocol = kinds
        .protocol(kind)
        .cloned()
        .ok_or_else(|| ConfigEditError::Invalid(unknown_kind(kind, kinds)))?;
    validate_base_url(base_url).map_err(ConfigEditError::Invalid)?;
    let provider = ParsedProvider {
        id: provider_id.to_string(),
        kind: kind.to_string(),
        base_url: base_url.to_string(),
        api_key: None,
        models: Vec::new(),
        retry: hya_provider::RetryConfig::default(),
        prompt_cache: None,
        headers: BTreeMap::new(),
        compat: hya_provider::ModelCompat::default(),
        include: Vec::new(),
        exclude: Vec::new(),
        registry: None,
        authoritative_discovery: false,
    };
    let credential = ProviderCredential {
        saved: false,
        token: api_key
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_string),
        account_id: None,
        oauth_type: None,
    };
    Ok(discover_provider(kinds, &provider, &credential, protocol).await)
}

/// The error for a provider `kind` label that `kinds` does not have: the
/// registered labels and the provider bundles that did not load, with why.
#[must_use]
pub fn unknown_kind(kind: &str, kinds: &ProviderKinds) -> String {
    if kind == "openai-codex" {
        return crate::oauth::legacy_codex_hint("<provider>");
    }
    format!(
        "unknown provider kind `{kind}` (expected one of {}{})",
        kinds.labels().collect::<Vec<_>>().join(", "),
        super::provider::unavailable_bundles(kinds)
    )
}

/// Persist a [`probe_provider`] result as `provider_id`'s model cache rows
/// (a failed fetch leaves the cache untouched).
pub async fn store_discovery(provider_id: &str, discovery: &DiscoveryResult) {
    apply_discovery(provider_id, Vec::new(), discovery).await;
}

/// Build one provider's route, catalog rows, and status from its cached rows
/// merged with its config entries. A provider `kinds` cannot route gets an
/// `Unsupported` status and no route.
#[cfg(test)]
pub(super) fn plan_for_provider(
    provider: &ParsedProvider,
    credential: &ProviderCredential,
    cached: &[crate::model_cache::CachedModel],
    discovery: Option<&DiscoveryResult>,
    kinds: &ProviderKinds,
) -> anyhow::Result<ProviderPlanResult> {
    match provider_support(provider, credential, kinds) {
        Ok(support) => plan_supported(provider, credential, &support, cached, discovery, kinds),
        Err(reason) => Ok(unsupported_plan(provider, credential, &reason)),
    }
}

/// The route-less plan of a provider whose kind or OAuth type no enabled
/// bundle provides; `reason` goes to stderr.
fn unsupported_plan(
    provider: &ParsedProvider,
    credential: &ProviderCredential,
    reason: &str,
) -> ProviderPlanResult {
    eprintln!("hya: {reason}");
    ProviderPlanResult {
        routes: Vec::new(),
        models: Vec::new(),
        state: ProviderCatalogState {
            provider_id: provider.id.clone(),
            kind: provider.kind.clone(),
            supports_oauth: false,
            min_output_tokens: 1,
            source: ProviderCatalogSource::None,
            auth: status_auth(credential),
            result: ProviderCatalogResult::Unsupported,
        },
    }
}

fn plan_supported(
    provider: &ParsedProvider,
    credential: &ProviderCredential,
    support: &ProviderSupport,
    cached: &[crate::model_cache::CachedModel],
    discovery: Option<&DiscoveryResult>,
    kinds: &ProviderKinds,
) -> anyhow::Result<ProviderPlanResult> {
    let protocol = &support.protocol;
    let mut provider = provider.clone();
    provider.authoritative_discovery |=
        discovery.is_some_and(|discovery| matches!(discovery.cache, CacheAction::Replace(_)));
    let merged_result = merge_provider_models(&provider, cached, kinds)?;
    let merged = merged_result.models;
    let skipped = merged_result.skipped;
    for entry in &skipped {
        eprintln!("hya: skipped model `{}` — {}", entry.model_id, entry.reason);
    }
    if merged.is_empty() && !skipped.is_empty() {
        let summary = skipped
            .iter()
            .map(|entry| entry.reason.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        return Ok(unsupported_plan(&provider, credential, &summary));
    }
    let auth = discovery.map_or_else(|| status_auth(credential), |discovery| discovery.auth);
    let source = if merged.is_empty() {
        ProviderCatalogSource::None
    } else if merged
        .iter()
        .any(|model| model.source != ModelCatalogSource::Configured)
    {
        ProviderCatalogSource::Discovered
    } else {
        ProviderCatalogSource::Configured
    };
    let result = if merged.is_empty() {
        discovery.map_or(ProviderCatalogResult::Empty, |discovery| discovery.result)
    } else {
        ProviderCatalogResult::Models
    };
    let state = ProviderCatalogState {
        provider_id: provider.id.clone(),
        kind: protocol.kind().to_string(),
        supports_oauth: kinds.supports_oauth(protocol.kind()),
        min_output_tokens: protocol.min_output_tokens(),
        source,
        auth,
        result,
    };
    if merged.is_empty() {
        if auth == ProviderAuthState::AuthRequired
            && let Some(error) = discovery.and_then(DiscoveryResult::error_message)
        {
            eprintln!("hya: {error}");
        }
        return Ok(ProviderPlanResult {
            routes: Vec::new(),
            models: Vec::new(),
            state,
        });
    }
    // Partition by effective protocol: the provider's own kind first, then
    // each override kind in first-appearance order. Every partition becomes
    // one route under the same provider id, base URL, credential, and retry
    // policy; `ProviderRouter::resolve` picks the route whose models claim
    // the requested ref, so the partitions' disjoint model sets route
    // themselves.
    let mut partitions: Vec<(&str, Vec<EffectiveModel>)> = Vec::new();
    for model in &merged {
        match partitions.iter_mut().find(|(kind, _)| *kind == model.kind) {
            Some((_, models)) => models.push(model.clone()),
            None => partitions.push((&model.kind, vec![model.clone()])),
        }
    }
    partitions.sort_by_key(|(kind, _)| usize::from(*kind != protocol.kind()));
    let mut routes = Vec::with_capacity(partitions.len());
    let mut models = Vec::new();
    for (kind, partition) in partitions {
        let route_protocol = kind_protocol(kinds, &provider.id, None, kind)?;
        // Scope protocol-specific session headers (e.g. Grok `x-xai-*` /
        // `x-grok-*` and Codex `chatgpt-account-id`) strictly to partitions
        // matching the provider's configured kind or OAuth credential type so
        // foreign mixed-gateway model overrides do not leak session headers.
        let route = route_for_models(
            &provider,
            credential,
            route_protocol,
            kinds,
            &partition,
            kind == protocol.kind(),
        )?;
        models.extend(hya_provider::Provider::catalog(&route));
        routes.push(route);
    }
    Ok(ProviderPlanResult {
        routes,
        models,
        state,
    })
}

/// Read and validate the base config, active profile, and selected models file.
/// Returns `None` when none of those files exist.
///
/// # Errors
/// The file cannot be read or does not parse.
pub fn parse() -> anyhow::Result<Option<ParsedConfig>> {
    let path = active_config_path();
    let report = super::load_layers(&path, &[])?;
    let models_file = models_path_from_report(&path, &report);
    let permissions_path = super::permissions_path_from_report(&path, &report);
    let configured = path.try_exists()?
        || super::profile::profile_path(&path, report.settings.active_profile())?.try_exists()?
        || models_file.try_exists()?
        || permissions_path.try_exists()?
        || report.settings.file.permission_preset.is_some();
    if !configured {
        return Ok(None);
    }
    let models = load_models_at(&models_file)?;
    let permissions_store = Arc::new(super::PermissionsStore::with_preset(
        permissions_path,
        report.settings.file.permission_preset.clone(),
    )?);
    Ok(Some(ParsedConfig {
        file: report.settings.file,
        models,
        permissions_store,
        path,
    }))
}

fn local_discovery_enabled(models: &ModelsFile) -> bool {
    models.catalog.discover_local
        && !std::env::var_os("HYA_DISABLE_LOCAL_DISCOVERY").is_some_and(|value| value == "1")
}

fn add_local_presets(models: &mut ModelsFile) -> BTreeSet<String> {
    let mut implicit = BTreeSet::new();
    for id in ["ollama", "lmstudio"] {
        if !models.providers.contains_key(id) {
            models.providers.insert(
                id.to_owned(),
                super::provider::ProviderConfig::local_preset(),
            );
            implicit.insert(id.to_owned());
        }
    }
    implicit
}

async fn sync_registry(
    models: &ModelsFile,
    force: bool,
    has_providers: bool,
) -> Option<Arc<hya_provider::registry::ModelRegistry>> {
    if !force && !has_providers {
        return None;
    }
    crate::model_cache::synced_registry(
        models.catalog.models_dev,
        models.catalog.refresh_ttl_hours,
        force,
    )
    .await
    .map(Arc::new)
}

fn startup_registry_families<'a>(
    providers: &'a [ParsedProvider],
    cache: &'a BTreeMap<String, Vec<crate::model_cache::CachedModel>>,
    kinds: &'a ProviderKinds,
    implicit_local: &BTreeSet<String>,
    local: bool,
) -> Option<BTreeSet<&'a str>> {
    let mut families = BTreeSet::from(["deepseek"]);
    for provider in providers {
        if implicit_local.contains(&provider.id) {
            continue;
        }
        let Some(protocol) = kinds.protocol(&provider.kind) else {
            continue;
        };
        let rows = cache.get(&provider.id).map_or(&[][..], Vec::as_slice);
        let preset_bootstrap = super::models_file::preset(&provider.id).is_some()
            && !is_local_preset(&provider.id)
            && !cache.contains_key(&provider.id);
        if (local || !is_local_preset(&provider.id))
            && rows.is_empty()
            && provider.models.is_empty()
            && !preset_bootstrap
        {
            // Blocking startup discovery can introduce vendor-qualified IDs from any family.
            return None;
        }
        families.extend([provider.id.as_str(), protocol.kind()]);
        families.extend(
            provider
                .models
                .iter()
                .filter_map(|model| kinds.protocol(&model.kind))
                .map(|protocol| protocol.kind()),
        );
        families.extend(
            rows.iter()
                .map(|row| row.id.trim())
                .chain(provider.models.iter().map(|model| model.id.as_str()))
                .filter_map(|id| id.split_once('/').map(|(vendor, _)| vendor)),
        );
    }
    Some(families)
}

/// Resolve a parsed config against the registered provider `kinds`: resolve
/// every provider catalog before publishing.
///
/// A provider's effective model list is its model-cache rows
/// (`$XDG_CACHE_HOME/hya/models-discovered/<provider>.json`) merged per model id with its
/// config `models:` entries (config fields win). Providers with cached rows
/// or config entries start without waiting on discovery HTTP; a provider with
/// neither makes one bounded blocking request. Providers with no cached rows,
/// and discovery-only providers (empty `models:`), are queued on
/// [`ResolvedConfig::pending_discovery`] for background refresh.
///
/// # Errors
/// Invalid permission, MCP, or provider declarations (a kind `kinds` does
/// not have included), or a route-build failure.
pub async fn resolve(
    parsed: ParsedConfig,
    kinds: &Arc<ProviderKinds>,
) -> anyhow::Result<ResolvedConfig> {
    let ParsedConfig {
        path,
        file,
        mut models,
        permissions_store,
    } = parsed;
    let permission = super::compile_effective_policy(
        &permissions_store.snapshot(),
        file.permission_preset.as_deref(),
        &[],
        None,
    )?;
    let mcp = resolve_mcp(&file)?;
    let local = local_discovery_enabled(&models);
    let implicit_local = if local {
        add_local_presets(&mut models)
    } else {
        BTreeSet::new()
    };
    let mut parsed = resolve_providers_filtered(&models, file.provider_retry.as_ref(), None, true)?;
    let mut cache = if parsed.is_empty() {
        BTreeMap::new()
    } else {
        crate::model_cache::read_all_or_empty().await
    };
    let mut startup_registry_filtered = false;
    if parsed.iter().any(|provider| !is_local_preset(&provider.id)) {
        let families = startup_registry_families(&parsed, &cache, kinds, &implicit_local, local);
        startup_registry_filtered = families.is_some();
        let registry = crate::model_cache::startup_registry(
            models.catalog.models_dev,
            models.catalog.refresh_ttl_hours,
            families.as_ref(),
        )
        .await
        .map(Arc::new);
        for provider in &mut parsed {
            if !implicit_local.contains(&provider.id) {
                provider.registry.clone_from(&registry);
            }
        }
    }
    let semaphore = Arc::new(tokio::sync::Semaphore::new(4));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut tasks = tokio::task::JoinSet::new();
    let mut plans = Vec::new();
    let mut pending_discovery = Vec::new();
    for mut provider in parsed {
        let credential = resolve_provider_credential(&provider)?;
        let support = match provider_support(&provider, &credential, kinds) {
            Ok(support) => support,
            Err(reason) => {
                plans.push(unsupported_plan(&provider, &credential, &reason));
                continue;
            }
        };
        let cached = cache.remove(&provider.id);
        provider.authoritative_discovery = cached.is_some();
        let cached = cached.unwrap_or_default();
        let implicit = implicit_local.contains(&provider.id);
        let pending = PendingCatalogDiscovery {
            provider_id: provider.id.clone(),
            base_url: provider.base_url.clone(),
            provider: provider.clone(),
            kinds: Arc::clone(kinds),
            implicit,
            filtered_registry: !implicit && startup_registry_filtered,
        };
        let should_fetch = local || !is_local_preset(&provider.id);
        let preset_bootstrap = super::models_file::preset(&provider.id).is_some()
            && !is_local_preset(&provider.id)
            && !provider.authoritative_discovery;
        if implicit && cached.is_empty() && provider.models.is_empty() {
            // Never block startup on implicit local presets (`ollama`, `lmstudio`);
            // probe them asynchronously via `pending_discovery`.
            if should_fetch {
                pending_discovery.push(pending);
            }
            continue;
        }
        if !should_fetch || !provider.models.is_empty() || !cached.is_empty() || preset_bootstrap {
            if !implicit && should_fetch && (cached.is_empty() || provider.models.is_empty()) {
                pending_discovery.push(pending);
            }
            plans.push(plan_supported(
                &provider,
                &credential,
                &support,
                &cached,
                None,
                kinds,
            )?);
            continue;
        }
        // Nothing cached and nothing configured: one bounded blocking
        // request so a discovery-only provider is usable on first start. A
        // queued refresh is kept only when this attempt fails.
        if !implicit {
            pending_discovery.push(pending);
        }
        let semaphore = Arc::clone(&semaphore);
        let kinds = Arc::clone(kinds);
        tasks.spawn(async move {
            let discovery = match tokio::time::timeout_at(deadline, async {
                let _permit = semaphore.acquire_owned().await.ok();
                discover_provider(
                    &kinds,
                    &provider,
                    &credential,
                    Arc::clone(&support.protocol),
                )
                .await
            })
            .await
            {
                Ok(discovery) => discovery,
                Err(_) => DiscoveryResult::timed_out(status_auth(&credential)),
            };
            if implicit && discovery.model_count() == 0 {
                return Ok(None);
            }
            let rows = apply_discovery(&provider.id, Vec::new(), &discovery).await;
            plan_supported(
                &provider,
                &credential,
                &support,
                &rows,
                Some(&discovery),
                &kinds,
            )
            .map(Some)
        });
    }
    while let Some(result) = tasks.join_next().await {
        let Some(plan) =
            result.map_err(|error| anyhow::anyhow!("catalog discovery task: {error}"))??
        else {
            continue;
        };
        if !plan.routes.is_empty() && !plan.models.is_empty() {
            pending_discovery.retain(|entry| entry.provider_id != plan.state.provider_id);
        }
        plans.push(plan);
    }
    plans.sort_by(|left, right| left.state.provider_id.cmp(&right.state.provider_id));
    let mut router = ProviderRouter::new();
    let mut live_models = Vec::new();
    let mut states = Vec::new();
    for plan in plans {
        for route in plan.routes {
            router = router.with_http(Arc::new(route));
        }
        live_models.extend(plan.models);
        states.push(plan.state);
    }
    if live_models.is_empty() {
        router = router.with(Arc::new(hya_provider::DevProvider::new()));
    }
    let requested_default = match file.default_model.as_deref() {
        Some(value) if value.starts_with('@') => {
            let role = value.trim_start_matches('@');
            let categories = super::file::resolve_categories(&file)?;
            let is_servable = |model: &hya_proto::ModelRef| {
                let base = model
                    .as_str()
                    .split_once('#')
                    .map_or(model.as_str(), |(base, _)| base);
                live_models
                    .iter()
                    .any(|row| format!("{}/{}", row.provider_id, row.model_id) == base)
            };
            categories
                .resolve_servable(role, is_servable)
                .map(|resolved| resolved.model)
                .or_else(|| Some(hya_proto::ModelRef::new(value)))
        }
        Some(value) => Some(hya_proto::ModelRef::new(value)),
        None => None,
    };
    let catalog = Arc::new(ProviderCatalogSnapshot::build(
        live_models,
        states,
        requested_default,
    ));
    router = router.with_catalog_snapshot(Arc::clone(&catalog));
    // Validate labels at the file boundary before passing the snapshot.
    if let Some(value) = file.reasoning.as_deref()
        && ReasoningEffort::parse(value).is_none()
    {
        anyhow::bail!("invalid global reasoning effort `{value}`");
    }
    Ok(ResolvedConfig {
        router,
        default_model: catalog.default_model().to_string(),
        catalog,
        mcp,
        default_agent: file.default_agent.clone(),
        plugins: file.plugins.clone(),
        permission,
        pending_discovery,
        settings: EngineSettings {
            startup_provider_kinds: None,
            file,
            config_file: Some(path),
            permissions_store: Some(permissions_store),
            permission_mode_override: None,
        },
    })
}

/// Replace the routes, rows, and statuses of `replaced` providers in the
/// current router/catalog with `plans`, keeping every other provider.
fn splice_catalog(
    current: &ProviderCatalogSnapshot,
    current_router: &ProviderRouter,
    replaced: &BTreeSet<String>,
    plans: Vec<ProviderPlanResult>,
) -> (ProviderRouter, Arc<ProviderCatalogSnapshot>) {
    let mut states = current
        .providers()
        .iter()
        .filter(|state| {
            !replaced.contains(&state.provider_id) && state.source != ProviderCatalogSource::Offline
        })
        .cloned()
        .collect::<Vec<_>>();
    states.extend(plans.iter().map(|plan| plan.state.clone()));
    states.sort_by(|left, right| left.provider_id.cmp(&right.provider_id));
    let mut models = current
        .models()
        .iter()
        .filter(|model| {
            !replaced.contains(&model.provider_id) && model.source != ModelCatalogSource::Offline
        })
        .cloned()
        .collect::<Vec<_>>();
    for plan in &plans {
        models.extend(plan.models.iter().cloned());
    }
    let catalog = Arc::new(ProviderCatalogSnapshot::build(
        models,
        states,
        Some(current.default_model().clone()),
    ));
    let offline = catalog
        .models()
        .iter()
        .all(|model| model.source == ModelCatalogSource::Offline);
    // The built-in offline route (`hya`) is present only while the current
    // catalog has no live row; it is re-added below only while the new one
    // has none. A configured provider named `hya` is an ordinary route.
    let offline_route_present = current
        .models()
        .iter()
        .all(|model| model.source == ModelCatalogSource::Offline);
    let mut router = current_router.clone();
    router.retain(|provider| {
        !(replaced.contains(provider.id()) || (offline_route_present && provider.id() == "hya"))
    });
    for plan in plans {
        for route in plan.routes {
            router = router.with_http(Arc::new(route));
        }
    }
    if offline {
        router = router.with(Arc::new(hya_provider::DevProvider::new()));
    }
    router = router.with_catalog_snapshot(Arc::clone(&catalog));
    (router, catalog)
}

/// Force network discovery for the queued providers, update the model
/// cache, and return rebuilt routes plus a replacement snapshot.
///
/// Callers swap the result onto the live [`hya_engine::SessionEngine`] and notify
/// the TUI (`catalog.updated`) after this future completes.
///
/// # Errors
/// Returns route-build failures.
pub async fn refresh_pending_catalogs(
    pending: Vec<PendingCatalogDiscovery>,
    current: &ProviderCatalogSnapshot,
    current_router: &ProviderRouter,
) -> anyhow::Result<(ProviderRouter, Arc<ProviderCatalogSnapshot>)> {
    let replaced = pending
        .iter()
        .map(|entry| entry.provider_id.clone())
        .collect::<BTreeSet<_>>();
    let mut cache = crate::model_cache::read_all_or_empty().await;
    let mut full_registry: Option<Option<Arc<hya_provider::registry::ModelRegistry>>> = None;
    let mut plans = Vec::with_capacity(pending.len());
    for mut entry in pending {
        let credential = resolve_provider_credential(&entry.provider)?;
        let support = match provider_support(&entry.provider, &credential, &entry.kinds) {
            Ok(support) => support,
            Err(reason) => {
                plans.push(unsupported_plan(&entry.provider, &credential, &reason));
                continue;
            }
        };
        let discovery = discover_provider(
            &entry.kinds,
            &entry.provider,
            &credential,
            Arc::clone(&support.protocol),
        )
        .await;
        let cached = cache.remove(&entry.provider_id).unwrap_or_default();
        if entry.implicit && discovery.model_count() == 0 && cached.is_empty() {
            continue;
        }
        if entry.filtered_registry && discovery.model_count() > 0 {
            let loaded = match &full_registry {
                Some(loaded) => loaded.clone(),
                None => {
                    let loaded = crate::model_cache::read_cached_full_registry()
                        .await
                        .map(Arc::new);
                    full_registry = Some(loaded.clone());
                    loaded
                }
            };
            if loaded.is_some() {
                entry.provider.registry = loaded;
            }
        }
        let rows = apply_discovery(&entry.provider_id, cached, &discovery).await;
        plans.push(plan_supported(
            &entry.provider,
            &credential,
            &support,
            &rows,
            Some(&discovery),
            &entry.kinds,
        )?);
    }
    Ok(splice_catalog(current, current_router, &replaced, plans))
}

/// When a live provider rebuild fetches the remote model list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiscoverMode {
    /// Force both registry sync and provider discovery on explicit refresh.
    Always,
    /// Fetch the provider model list after upsert and honor the registry TTL.
    ProviderUpsert,
    /// Fetch only when the model cache has no rows for the provider (key save).
    IfUncached,
    /// Never fetch (key removal, config model edits).
    Never,
}

/// Result of rebuilding providers from the current `config.toml`.
pub struct ProviderRebuild {
    /// Router with the rebuilt routes spliced in.
    pub router: ProviderRouter,
    /// Catalog with the rebuilt rows and statuses spliced in.
    pub catalog: Arc<ProviderCatalogSnapshot>,
    /// Rebuilt provider ids that are declared in `config.toml`.
    pub configured: BTreeSet<String>,
    /// Fetch outcome per provider that fetched.
    pub discovery: BTreeMap<String, DiscoveryResult>,
}

/// Re-read `config.toml`, credentials, and the model cache, then rebuild
/// `ids` (every declared provider when `None`) over `kinds` and splice them
/// into the current router/catalog. A requested id no longer declared in
/// config loses its route and rows.
///
/// # Errors
/// Returns config read/parse/validation or route-build failures.
pub async fn rebuild_providers(
    ids: Option<&BTreeSet<String>>,
    mode: DiscoverMode,
    current: &ProviderCatalogSnapshot,
    current_router: &ProviderRouter,
    kinds: &ProviderKinds,
) -> anyhow::Result<ProviderRebuild> {
    let parsed = parse()?;
    let mut selected = Vec::new();
    let mut local = false;
    let mut implicit_local = BTreeSet::new();
    if let Some(mut parsed) = parsed {
        local = local_discovery_enabled(&parsed.models);
        if local {
            implicit_local = add_local_presets(&mut parsed.models);
        }
        selected = resolve_providers_filtered(
            &parsed.models,
            parsed.file.provider_retry.as_ref(),
            ids,
            true,
        )?;
        let force = matches!(mode, DiscoverMode::Always);
        let has_cloud_provider = selected
            .iter()
            .any(|provider| !is_local_preset(&provider.id));
        let registry = sync_registry(&parsed.models, force, has_cloud_provider).await;
        for provider in &mut selected {
            provider.registry.clone_from(&registry);
        }
    }
    let configured = selected
        .iter()
        .filter(|provider| !implicit_local.contains(&provider.id))
        .map(|provider| provider.id.clone())
        .collect::<BTreeSet<_>>();
    let mut replaced = configured.clone();
    if let Some(ids) = ids {
        replaced.extend(ids.iter().cloned());
    } else {
        replaced.extend(
            current
                .providers()
                .iter()
                .map(|state| state.provider_id.clone()),
        );
    }
    let mut cache = crate::model_cache::read_all_or_empty().await;
    let mut plans = Vec::with_capacity(selected.len());
    let mut discovery = BTreeMap::new();
    for mut provider in selected {
        let credential = resolve_provider_credential(&provider)?;
        let support = match provider_support(&provider, &credential, kinds) {
            Ok(support) => support,
            Err(reason) => {
                plans.push(unsupported_plan(&provider, &credential, &reason));
                continue;
            }
        };
        let cached = cache.remove(&provider.id);
        provider.authoritative_discovery = cached.is_some();
        let mut cached = cached.unwrap_or_default();
        let fetch = (local || !is_local_preset(&provider.id))
            && match mode {
                DiscoverMode::Always | DiscoverMode::ProviderUpsert => true,
                DiscoverMode::IfUncached => cached.is_empty(),
                DiscoverMode::Never => false,
            };
        let outcome = if fetch {
            let outcome =
                discover_provider(kinds, &provider, &credential, Arc::clone(&support.protocol))
                    .await;
            cached = apply_discovery(&provider.id, cached, &outcome).await;
            Some(outcome)
        } else {
            None
        };
        if implicit_local.contains(&provider.id) && cached.is_empty() {
            continue;
        }
        plans.push(plan_supported(
            &provider,
            &credential,
            &support,
            &cached,
            outcome.as_ref(),
            kinds,
        )?);
        if let Some(outcome) = outcome {
            discovery.insert(provider.id.clone(), outcome);
        }
    }
    let (router, catalog) = splice_catalog(current, current_router, &replaced, plans);
    Ok(ProviderRebuild {
        router,
        catalog,
        configured,
        discovery,
    })
}
