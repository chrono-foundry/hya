//! Live provider management behind the v2 provider routes: saved keys
//! (`auth.json` in the Hya data directory), provider declarations and model overrides
//! (`models.toml`), and remote model refresh (the model cache).
//!
//! Every mutation re-reads `models.toml` and the provider's credential,
//! rebuilds that provider's route and catalog rows (model cache ∪ config
//! entries), splices them into the engine's current router/catalog, and
//! publishes the result on the engine before returning — no restart. One
//! async mutex serializes mutations and the startup background refresh so
//! concurrent rebuilds never lose each other's routes.

use crate::app::provider_kinds::ProviderKinds;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use arc_swap::ArcSwap;

use crate::core::CoreError;
use crate::engine::SessionEngine;
use crate::server::{
    PROVIDER_CONTROL_FAILURE, PROVIDER_INVALID_REQUEST, PROVIDER_NOT_FOUND, ProviderChange,
    ProviderControl, ProviderControlError, ProviderControlFuture, ProviderDiscoveryReport,
    ProviderKeySource, ProviderModelOverride, ProviderProtocol, ProviderSettings, ProviderUpsert,
};
use anyhow::Context as _;

use crate::app::config::{self, ConfigEditError, DiscoverMode, PendingCatalogDiscovery};

#[derive(Clone, PartialEq, Eq)]
struct ModelsRevision {
    path: std::path::PathBuf,
    text: Option<String>,
}

impl ModelsRevision {
    fn read() -> anyhow::Result<Self> {
        let path = config::active_models_path()?;
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        Ok(Self { path, text })
    }
}

/// App-owned [`ProviderControl`] over one shared engine.
#[derive(Clone)]
pub struct ProviderManager {
    engine: Arc<SessionEngine>,
    kinds: Arc<ArcSwap<ProviderKinds>>,
    lock: Arc<tokio::sync::Mutex<Option<ModelsRevision>>>,
}

pub(crate) struct PreparedProviderPublication<'a> {
    manager: &'a ProviderManager,
    _guard: tokio::sync::MutexGuard<'a, Option<ModelsRevision>>,
    kinds: Arc<ProviderKinds>,
    router: Arc<hya_provider::ProviderRouter>,
    catalog: Arc<hya_provider::ProviderCatalogSnapshot>,
}

impl PreparedProviderPublication<'_> {
    pub(crate) fn publish(&self) {
        self.manager
            .engine
            .publish_provider_catalog(Arc::clone(&self.router), Arc::clone(&self.catalog));
        self.manager.kinds.store(Arc::clone(&self.kinds));
    }
}

fn failure(error: impl std::fmt::Display) -> ProviderControlError {
    ProviderControlError::new(PROVIDER_CONTROL_FAILURE, format!("{error:#}"))
}

fn invalid(message: impl Into<String>) -> ProviderControlError {
    ProviderControlError::new(PROVIDER_INVALID_REQUEST, message)
}

fn edit_error(error: ConfigEditError) -> ProviderControlError {
    match error {
        ConfigEditError::Invalid(message) => invalid(message),
        ConfigEditError::NotFound(message) => {
            ProviderControlError::new(PROVIDER_NOT_FOUND, message)
        }
        ConfigEditError::Io(error) => failure(error),
    }
}

/// How a provider upsert changes its separately saved credential.
pub(crate) enum SavedProviderKey<'a> {
    /// Leave the current credential in place.
    Keep,
    /// Save this API key, replacing any saved credential.
    Set(&'a str),
    /// Remove the saved credential, if any.
    Remove,
}

/// Persist a provider declaration, its saved credential, and any preflight
/// discovery result. A live server upsert passes no preflight result and
/// discovers after saving. The CLI can reuse the result shown before saving.
/// `kind` must be one of `kinds`.
///
/// # Errors
/// Returns config edit or credential file failures. If a credential update
/// fails, the earlier config edit has already been written.
pub(crate) async fn persist_provider_upsert(
    config_path: &Path,
    id: &str,
    kind: &str,
    base_url: &str,
    key: SavedProviderKey<'_>,
    discovery: Option<&config::DiscoveryResult>,
    kinds: &ProviderKinds,
) -> Result<(), ConfigEditError> {
    if !hya_provider::valid_provider_id(id) || id == "hya" {
        return Err(ConfigEditError::Invalid(format!(
            "invalid provider id `{id}`"
        )));
    }
    if kinds.protocol(kind).is_none() {
        return Err(ConfigEditError::Invalid(config::unknown_kind(kind, kinds)));
    }
    config::validate_base_url(base_url).map_err(ConfigEditError::Invalid)?;
    config::upsert_provider_entry(config_path, id, kind, base_url)?;
    match key {
        SavedProviderKey::Keep => {}
        SavedProviderKey::Set(key) => {
            crate::app::auth::save_token(id, key)
                .with_context(|| format!("save the key of `{id}`"))?;
        }
        SavedProviderKey::Remove => {
            crate::app::auth::remove_token(id)
                .with_context(|| format!("remove the old key of `{id}`"))?;
        }
    }
    if let Some(discovery) = discovery {
        config::store_discovery(id, discovery).await;
    }
    Ok(())
}

fn report(discovery: &config::DiscoveryResult) -> ProviderDiscoveryReport {
    ProviderDiscoveryReport {
        ok: discovery.ok(),
        result: discovery.label().to_string(),
        error_message: discovery.error_message().map(str::to_string),
        model_count: discovery.model_count(),
    }
}

impl ProviderManager {
    /// Manage providers on `engine`, resolving kinds against `kinds`.
    #[must_use]
    pub fn new(engine: Arc<SessionEngine>, kinds: Arc<ProviderKinds>) -> Self {
        Self {
            engine,
            kinds: Arc::new(ArcSwap::from(kinds)),
            lock: Arc::new(tokio::sync::Mutex::new(ModelsRevision::read().ok())),
        }
    }

    /// Stage the routes while holding the provider mutation lock through publication.
    pub(crate) async fn prepare_bundle_publication(
        &self,
        bundles: BTreeMap<String, Arc<crate::app::provider_kinds::BundleKinds>>,
    ) -> Result<Option<PreparedProviderPublication<'_>>, CoreError> {
        let guard = self.lock.lock().await;
        let Some(kinds) = self
            .kinds
            .load()
            .replacement(bundles)
            .map_err(|error| CoreError::Invalid(error.to_string()))?
        else {
            return Ok(None);
        };
        let rebuilt = self
            .build_catalog(&kinds)
            .await
            .map_err(|error| CoreError::Invalid(format!("rebuild provider routes: {error:#}")))?;
        Ok(Some(PreparedProviderPublication {
            manager: self,
            _guard: guard,
            kinds: Arc::new(kinds),
            router: Arc::new(rebuilt.router),
            catalog: rebuilt.catalog,
        }))
    }

    async fn build_catalog(
        &self,
        kinds: &ProviderKinds,
    ) -> anyhow::Result<config::ProviderRebuild> {
        let snapshot = self.engine.provider_snapshot();
        config::rebuild_providers(
            None,
            DiscoverMode::Never,
            snapshot.catalog(),
            snapshot.router(),
            kinds,
        )
        .await
    }

    async fn rebuild_catalog(&self, kinds: &ProviderKinds) -> anyhow::Result<bool> {
        let rebuilt = self.build_catalog(kinds).await?;
        let changed = self.engine.provider_snapshot().catalog() != rebuilt.catalog.as_ref();
        self.engine
            .publish_provider_catalog(Arc::new(rebuilt.router), rebuilt.catalog);
        Ok(changed)
    }

    /// Run the startup background refresh for `pending` providers under the
    /// mutation lock and publish the result. Returns whether anything was
    /// published.
    ///
    /// # Errors
    /// Returns route-build failures.
    pub(crate) async fn refresh_pending(
        &self,
        mut pending: Vec<PendingCatalogDiscovery>,
    ) -> anyhow::Result<bool> {
        if pending.is_empty() {
            return Ok(false);
        }
        let _guard = self.lock.lock().await;
        let kinds = self.kinds.load_full();
        for entry in &mut pending {
            entry.kinds = Arc::clone(&kinds);
        }
        let snapshot = self.engine.provider_snapshot();
        let (router, catalog) =
            config::refresh_pending_catalogs(pending, snapshot.catalog(), snapshot.router())
                .await?;
        self.engine
            .publish_provider_catalog(Arc::new(router), catalog);
        Ok(true)
    }

    /// Rebuild one provider from current config/credential/cache and publish.
    async fn rebuild(
        &self,
        provider_id: &str,
        mode: DiscoverMode,
    ) -> Result<ProviderChange, ProviderControlError> {
        let snapshot = self.engine.provider_snapshot();
        let ids = BTreeSet::from([provider_id.to_string()]);
        let rebuilt = config::rebuild_providers(
            Some(&ids),
            mode,
            snapshot.catalog(),
            snapshot.router(),
            &self.kinds.load_full(),
        )
        .await
        .map_err(failure)?;
        self.engine
            .publish_provider_catalog(Arc::new(rebuilt.router), rebuilt.catalog);
        Ok(ProviderChange {
            configured: rebuilt.configured.contains(provider_id),
            discovery: rebuilt.discovery.get(provider_id).map(report),
        })
    }

    fn require_configured(provider_id: &str) -> Result<(), ProviderControlError> {
        let declared = config::provider_declarations().map_err(failure)?;
        if declared.iter().any(|provider| provider.id == provider_id) {
            Ok(())
        } else {
            Err(ProviderControlError::new(
                PROVIDER_NOT_FOUND,
                format!("provider not configured: {provider_id}"),
            ))
        }
    }

    fn key_source(
        provider_id: &str,
        inline_api_key: bool,
    ) -> Result<ProviderKeySource, ProviderControlError> {
        Ok(
            match crate::app::auth::load_credential(provider_id).map_err(failure)? {
                Some(credential) if !credential.signed_in() => ProviderKeySource::None,
                Some(credential) if credential.oauth().is_some() => ProviderKeySource::Oauth,
                Some(_) => ProviderKeySource::Saved,
                None if inline_api_key => ProviderKeySource::Config,
                None => ProviderKeySource::None,
            },
        )
    }
}

impl ProviderControl for ProviderManager {
    fn available(&self) -> bool {
        true
    }

    fn reload_catalog(&self) -> ProviderControlFuture<'_, bool> {
        Box::pin(async {
            let mut previous = self.lock.lock().await;
            let revision = ModelsRevision::read().map_err(failure)?;
            if previous.as_ref() == Some(&revision) {
                return Ok(false);
            }
            let changed = self
                .rebuild_catalog(&self.kinds.load_full())
                .await
                .map_err(failure)?;
            *previous = Some(revision);
            Ok(changed)
        })
    }

    fn list_saved_keys(&self) -> ProviderControlFuture<'_, Vec<String>> {
        Box::pin(async { crate::app::auth::list_tokens().map_err(failure) })
    }

    fn list_settings(&self) -> ProviderControlFuture<'_, Vec<ProviderSettings>> {
        Box::pin(async {
            let declared = config::provider_declarations().map_err(failure)?;
            declared
                .into_iter()
                .map(|provider| {
                    Ok(ProviderSettings {
                        key_source: Self::key_source(&provider.id, provider.inline_api_key)?,
                        id: provider.id,
                        kind: provider.kind,
                        base_url: provider.base_url,
                    })
                })
                .collect()
        })
    }

    fn list_protocols(&self) -> Vec<ProviderProtocol> {
        let kinds = self.kinds.load();
        kinds
            .labels()
            .filter_map(|label| {
                let protocol = kinds.protocol(label)?;
                (protocol.kind() == label).then(|| ProviderProtocol {
                    kind: label.to_string(),
                    description: protocol.description().to_string(),
                    supports_oauth: kinds.supports_oauth(label),
                })
            })
            .collect()
    }

    fn set_key(
        &self,
        provider_id: String,
        key: String,
    ) -> ProviderControlFuture<'_, ProviderChange> {
        Box::pin(async move {
            let _guard = self.lock.lock().await;
            crate::app::auth::save_token(&provider_id, &key).map_err(failure)?;
            self.engine.invalidate_catalog_inputs();
            self.rebuild(&provider_id, DiscoverMode::IfUncached).await
        })
    }

    fn remove_key(&self, provider_id: String) -> ProviderControlFuture<'_, (bool, ProviderChange)> {
        Box::pin(async move {
            let _guard = self.lock.lock().await;
            let removed = crate::app::auth::remove_token(&provider_id).map_err(failure)?;
            if removed {
                self.engine.invalidate_catalog_inputs();
            }
            let change = self.rebuild(&provider_id, DiscoverMode::Never).await?;
            Ok((removed, change))
        })
    }

    fn upsert_provider(
        &self,
        request: ProviderUpsert,
    ) -> ProviderControlFuture<'_, ProviderChange> {
        Box::pin(async move {
            let _guard = self.lock.lock().await;
            let persisted = persist_provider_upsert(
                &config::active_config_path(),
                &request.id,
                &request.kind,
                &request.base_url,
                request
                    .api_key
                    .as_deref()
                    .map_or(SavedProviderKey::Keep, SavedProviderKey::Set),
                None,
                &self.kinds.load_full(),
            )
            .await;
            // The declaration is written before the credential update, which may fail.
            self.engine.invalidate_catalog_inputs();
            persisted.map_err(edit_error)?;
            self.rebuild(&request.id, DiscoverMode::ProviderUpsert)
                .await
        })
    }

    fn refresh_provider(&self, provider_id: String) -> ProviderControlFuture<'_, ProviderChange> {
        Box::pin(async move {
            let _guard = self.lock.lock().await;
            Self::require_configured(&provider_id)?;
            self.rebuild(&provider_id, DiscoverMode::Always).await
        })
    }

    fn set_model(
        &self,
        provider_id: String,
        model_id: String,
        metadata: ProviderModelOverride,
    ) -> ProviderControlFuture<'_, ProviderChange> {
        Box::pin(async move {
            let _guard = self.lock.lock().await;
            config::set_model_entry(
                &config::active_config_path(),
                &provider_id,
                &model_id,
                &config::ModelEntryOverride {
                    display_name: metadata.display_name,
                    context_limit: metadata.context_limit,
                    output_limit: metadata.output_limit,
                    reasoning: metadata.reasoning,
                },
            )
            .map_err(edit_error)?;
            self.engine.invalidate_catalog_inputs();
            self.rebuild(&provider_id, DiscoverMode::Never).await
        })
    }

    fn remove_model(
        &self,
        provider_id: String,
        model_id: String,
    ) -> ProviderControlFuture<'_, ProviderChange> {
        Box::pin(async move {
            let _guard = self.lock.lock().await;
            let removed =
                config::remove_model_entry(&config::active_config_path(), &provider_id, &model_id)
                    .map_err(edit_error)?;
            if !removed {
                return Err(ProviderControlError::new(
                    PROVIDER_NOT_FOUND,
                    format!("no config entry for model {model_id} on provider {provider_id}"),
                ));
            }
            self.engine.invalidate_catalog_inputs();
            self.rebuild(&provider_id, DiscoverMode::Never).await
        })
    }
}
