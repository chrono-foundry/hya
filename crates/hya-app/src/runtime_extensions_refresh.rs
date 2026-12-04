use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

use hya_engine::{CoreError, RuntimeCatalogRefresh, RuntimeRegistry};

use crate::ProviderManager;
use crate::runtime_reconcile::RuntimeReconciler;

/// Refresh config plugins at the same bind/explicit-refresh boundary as bundles.
pub(crate) struct RuntimeExtensionsRefresh {
    pub(crate) catalogs: crate::ProjectScopeRefresh,
    reconciler: Arc<RuntimeReconciler>,
    config_file: PathBuf,
    applied: tokio::sync::Mutex<Option<String>>,
    providers: OnceLock<Weak<ProviderManager>>,
    provider_refresh: tokio::sync::Mutex<ProviderRefresh>,
    pure: bool,
}

#[derive(Default)]
struct ProviderRefresh {
    base_revision: u64,
    errors: Vec<(String, String)>,
}

impl RuntimeExtensionsRefresh {
    pub(crate) fn new(
        catalogs: crate::ProjectScopeRefresh,
        reconciler: Arc<RuntimeReconciler>,
        pure: bool,
    ) -> Result<Self, hya_engine::CoreError> {
        let config_file = catalogs.installed().config_file().to_path_buf();
        let applied = read_plugin_config(&config_file)?;
        Ok(Self {
            catalogs,
            reconciler,
            config_file,
            applied: tokio::sync::Mutex::new(applied),
            providers: OnceLock::new(),
            provider_refresh: tokio::sync::Mutex::default(),
            pure,
        })
    }

    pub(crate) fn attach_providers(&self, providers: &Arc<ProviderManager>) {
        assert!(self.providers.set(Arc::downgrade(providers)).is_ok());
    }
}

fn read_plugin_config(path: &Path) -> Result<Option<String>, hya_engine::CoreError> {
    let report = crate::config::load_existing_layers(path, &[]).map_err(|error| {
        hya_engine::CoreError::Invalid(format!("load plugin config: {error:#}"))
    })?;
    toml::to_string(&report.table).map(Some).map_err(|error| {
        hya_engine::CoreError::Invalid(format!("serialize plugin config: {error}"))
    })
}

impl RuntimeExtensionsRefresh {
    async fn refresh_catalogs(
        &self,
        runtime: &RuntimeRegistry,
        explicit: bool,
    ) -> Result<bool, CoreError> {
        // Serialize base and provider publication so a concurrent bind cannot
        // return while the provider routes still belong to the previous base.
        let mut applied = self.provider_refresh.lock().await;
        let catalogs = if explicit {
            self.catalogs.refresh_explicit(runtime).await
        } else {
            self.catalogs.refresh_if_changed(runtime).await
        };
        let revision = self.catalogs.installed().base_catalogs().revision;
        if let Some(providers) = self.providers.get().and_then(Weak::upgrade)
            && (revision != applied.base_revision || explicit && !applied.errors.is_empty())
        {
            applied.errors = providers
                .reload_installed(self.catalogs.installed().provider_bundles())
                .await?;
            applied.base_revision = revision;
        } else if !explicit {
            return catalogs;
        }
        if applied.errors.is_empty() {
            return catalogs;
        }
        let mut errors = match catalogs {
            Ok(_) => Vec::new(),
            Err(CoreError::BundleRefresh(errors)) => errors,
            Err(error) => return Err(error),
        };
        errors.extend(applied.errors.iter().cloned());
        Err(CoreError::BundleRefresh(errors))
    }

    async fn refresh(&self, runtime: &RuntimeRegistry, explicit: bool) -> Result<bool, CoreError> {
        if self.pure {
            return Ok(false);
        }
        let before = runtime.effective_manifest().generation;
        let catalogs = self.refresh_catalogs(runtime, explicit).await;
        let plugins = self.refresh_plugins(explicit).await;
        catalogs?;
        plugins?;
        Ok(runtime.effective_manifest().generation != before)
    }

    async fn refresh_plugins(&self, explicit: bool) -> Result<(), hya_engine::CoreError> {
        let mut applied = self.applied.lock().await;
        let loaded = match read_plugin_config(&self.config_file) {
            Ok(next) => {
                if !explicit && *applied == next {
                    return Ok(());
                }
                // Remember failed inputs too; only edits or explicit refresh retry.
                *applied = next.clone();
                next.as_deref()
                    .map_or_else(|| Ok(Vec::new()), crate::config::parse_plugin_config)
                    .map_err(|error| {
                        hya_engine::CoreError::Invalid(format!("load plugin config: {error:#}"))
                    })
            }
            Err(error) => Err(error),
        };
        let (specs, config_error) = match loaded {
            Ok(specs) => (Some(specs), None),
            Err(error) if explicit => (None, Some(error)),
            Err(error) => return Err(error),
        };
        let plan = self
            .reconciler
            .replace_plugins(specs, explicit)
            .map_err(|error| hya_engine::CoreError::Invalid(error.to_string()))?;
        let result = self
            .reconciler
            .reconcile_plan(plan, tokio_util::sync::CancellationToken::new())
            .await
            .map(|_| ())
            .map_err(|error| hya_engine::CoreError::Invalid(error.to_string()));
        if let Some(error) = config_error {
            return Err(error);
        }
        result
    }
}

#[async_trait::async_trait]
impl RuntimeCatalogRefresh for RuntimeExtensionsRefresh {
    fn input_generation(&self) -> Option<u64> {
        self.catalogs.input_generation()
    }

    fn invalidate_inputs(&self) {
        self.catalogs.invalidate_inputs();
    }

    fn detach_scope(&self, key: &hya_engine::ScopeKey) -> Option<Box<dyn Send>> {
        self.catalogs.detach_scope(key)
    }

    fn watch_scope(
        &self,
        runtime: &RuntimeRegistry,
        scope: &hya_engine::CatalogScope,
        workdir: &Path,
    ) {
        self.catalogs.watch_scope(runtime, scope, workdir);
    }

    fn enforces_project_trust(&self) -> bool {
        true
    }

    fn validate_scope_trust(
        &self,
        workdir: &Path,
        roots: &[PathBuf],
    ) -> Result<(), hya_engine::CoreError> {
        self.catalogs.validate_scope_trust(workdir, roots)
    }

    async fn refresh_if_changed(
        &self,
        runtime: &RuntimeRegistry,
    ) -> Result<bool, hya_engine::CoreError> {
        self.refresh(runtime, false).await
    }

    async fn refresh_explicit(
        &self,
        runtime: &RuntimeRegistry,
    ) -> Result<bool, hya_engine::CoreError> {
        self.refresh(runtime, true).await
    }

    async fn refresh_scope(
        &self,
        runtime: &RuntimeRegistry,
        scope: &hya_engine::CatalogScope,
    ) -> Result<bool, hya_engine::CoreError> {
        self.catalogs.refresh_scope(runtime, scope).await
    }

    async fn refresh_scope_explicit(
        &self,
        runtime: &RuntimeRegistry,
        scope: &hya_engine::CatalogScope,
    ) -> Result<bool, hya_engine::CoreError> {
        self.catalogs.refresh_scope_explicit(runtime, scope).await
    }

    async fn diagnostics(&self, scope: &hya_engine::CatalogScope) -> Vec<String> {
        let mut diagnostics = self.catalogs.diagnostics(scope).await;
        diagnostics.extend(
            self.provider_refresh
                .lock()
                .await
                .errors
                .iter()
                .map(|(id, error)| format!("installed bundle {id}: {error}")),
        );
        diagnostics
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
