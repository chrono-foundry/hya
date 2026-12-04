use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::engine::RuntimeRegistry;

use crate::app::runtime_reconcile::RuntimeReconciler;

/// Refresh config plugins at the same bind/explicit-refresh boundary as bundles.
pub(crate) struct RuntimeExtensionsRefresh {
    pub(crate) catalogs: crate::app::ProjectScopeRefresh,
    reconciler: Arc<RuntimeReconciler>,
    config_file: PathBuf,
    applied: tokio::sync::Mutex<Option<String>>,
    pure: bool,
}

impl RuntimeExtensionsRefresh {
    pub(crate) fn new(
        catalogs: crate::app::ProjectScopeRefresh,
        reconciler: Arc<RuntimeReconciler>,
        pure: bool,
    ) -> Result<Self, crate::engine::CoreError> {
        let config_file = catalogs.installed().config_file().to_path_buf();
        let applied = read_plugin_config(&config_file)?;
        Ok(Self {
            catalogs,
            reconciler,
            config_file,
            applied: tokio::sync::Mutex::new(applied),
            pure,
        })
    }
}

fn read_plugin_config(path: &Path) -> Result<Option<String>, crate::engine::CoreError> {
    let report = crate::app::config::load_existing_layers(path, &[]).map_err(|error| {
        crate::engine::CoreError::Invalid(format!("load plugin config: {error:#}"))
    })?;
    toml::to_string(&report.table).map(Some).map_err(|error| {
        crate::engine::CoreError::Invalid(format!("serialize plugin config: {error}"))
    })
}

impl RuntimeExtensionsRefresh {
    async fn refresh_plugins(&self, explicit: bool) -> Result<(), crate::engine::CoreError> {
        if self.pure {
            return Ok(());
        }
        let mut applied = self.applied.lock().await;
        let loaded = match read_plugin_config(&self.config_file) {
            Ok(next) => {
                if !explicit && *applied == next {
                    return Ok(());
                }
                // Remember failed inputs too; only edits or explicit refresh retry.
                *applied = next.clone();
                next.as_deref()
                    .map_or_else(|| Ok(Vec::new()), crate::app::config::parse_plugin_config)
                    .map_err(|error| {
                        crate::engine::CoreError::Invalid(format!("load plugin config: {error:#}"))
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
            .map_err(|error| crate::engine::CoreError::Invalid(error.to_string()))?;
        let result = self
            .reconciler
            .reconcile_plan(plan, tokio_util::sync::CancellationToken::new())
            .await
            .map(|_| ())
            .map_err(|error| crate::engine::CoreError::Invalid(error.to_string()));
        if let Some(error) = config_error {
            return Err(error);
        }
        result
    }
}

#[async_trait::async_trait]
impl crate::engine::RuntimeCatalogRefresh for RuntimeExtensionsRefresh {
    fn input_generation(&self) -> Option<u64> {
        self.catalogs.input_generation()
    }

    fn invalidate_inputs(&self) {
        self.catalogs.invalidate_inputs();
    }

    fn detach_scope(&self, key: &crate::engine::ScopeKey) -> Option<Box<dyn Send>> {
        self.catalogs.detach_scope(key)
    }

    fn watch_scope(
        &self,
        runtime: &RuntimeRegistry,
        scope: &crate::engine::CatalogScope,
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
    ) -> Result<(), crate::engine::CoreError> {
        self.catalogs.validate_scope_trust(workdir, roots)
    }

    async fn refresh_if_changed(
        &self,
        runtime: &RuntimeRegistry,
    ) -> Result<bool, crate::engine::CoreError> {
        if self.pure {
            return Ok(false);
        }
        let before = runtime.effective_manifest().generation;
        let catalogs = self.catalogs.refresh_if_changed(runtime).await;
        let plugins = self.refresh_plugins(false).await;
        catalogs?;
        plugins?;
        Ok(runtime.effective_manifest().generation != before)
    }

    async fn refresh_explicit(
        &self,
        runtime: &RuntimeRegistry,
    ) -> Result<bool, crate::engine::CoreError> {
        if self.pure {
            return Ok(false);
        }
        let before = runtime.effective_manifest().generation;
        let catalogs = self.catalogs.refresh_explicit(runtime).await;
        let plugins = self.refresh_plugins(true).await;
        catalogs?;
        plugins?;
        Ok(runtime.effective_manifest().generation != before)
    }

    async fn refresh_scope(
        &self,
        runtime: &RuntimeRegistry,
        scope: &crate::engine::CatalogScope,
    ) -> Result<bool, crate::engine::CoreError> {
        self.catalogs.refresh_scope(runtime, scope).await
    }

    async fn refresh_scope_explicit(
        &self,
        runtime: &RuntimeRegistry,
        scope: &crate::engine::CatalogScope,
    ) -> Result<bool, crate::engine::CoreError> {
        self.catalogs.refresh_scope_explicit(runtime, scope).await
    }

    async fn diagnostics(&self, scope: &crate::engine::CatalogScope) -> Vec<String> {
        self.catalogs.diagnostics(scope).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
