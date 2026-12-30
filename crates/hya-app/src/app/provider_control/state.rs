//! One provider manager owns its serialized edits, current generation and sign-ins.
//! Keeping the handle separate lets hosts share it without depending on config edits.
use crate::app::{provider_login::ProviderLogins, provider_registry::ProviderKinds};
use crate::provider::{ModelRouting, ProviderCatalogSnapshot};
use arc_swap::ArcSwap;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};

/// Router and discovery catalog from one publication. Hold both through a rebuild.
#[derive(Clone)]
pub struct PublishedProviders {
    pub router: Arc<dyn ModelRouting>,
    pub catalog: Arc<ProviderCatalogSnapshot>,
}

/// Minimal host operations for provider edits and login-driven refreshes.
/// A host must read and replace the two values together, even during reloads.
pub trait ProviderCatalogHost: Send + Sync {
    fn snapshot(&self) -> PublishedProviders;
    fn publish(&self, providers: PublishedProviders);
    /// Mark cached model bindings stale after editing provider inputs.
    fn invalidate_catalog_inputs(&self);
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ModelsMeta {
    pub(super) len: u64,
    pub(super) modified: Option<SystemTime>,
    #[cfg(unix)]
    pub(super) change: (u64, u64, i64, i64),
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ModelsRev {
    pub(super) path: PathBuf,
    pub(super) meta: Option<ModelsMeta>,
    pub(super) contents: Option<String>,
}

pub(super) struct ProviderLockState {
    pub(super) models_rev: Option<ModelsRev>,
    pub(super) revision: u64,
    pub(super) global_revision: u64,
    pub(super) provider_revisions: BTreeMap<String, u64>,
    pub(super) background_revisions: BTreeMap<String, u64>,
}

impl ProviderLockState {
    pub(super) fn new(models_rev: Option<ModelsRev>) -> Self {
        Self {
            models_rev,
            revision: 0,
            global_revision: 0,
            provider_revisions: BTreeMap::new(),
            background_revisions: BTreeMap::new(),
        }
    }

    pub(super) fn bump_provider(&mut self, id: &str, writes_models: bool) -> u64 {
        if writes_models {
            // A partial edit invalidates the old baseline but cannot acknowledge
            // the new file, which may include external edits to other providers.
            self.models_rev = None;
        }
        self.revision += 1;
        self.provider_revisions.insert(id.to_owned(), self.revision);
        self.revision
    }

    pub(super) fn bump_global(&mut self) -> u64 {
        self.revision += 1;
        self.global_revision = self.revision;
        self.revision
    }

    pub(super) fn is_background_stale(&self, id: &str, start_rev: u64) -> bool {
        self.is_provider_stale(id, start_rev)
            || self.background_revisions.get(id) != Some(&start_rev)
    }

    pub(super) fn is_provider_stale(&self, id: &str, start_rev: u64) -> bool {
        self.global_revision > start_rev
            || self
                .provider_revisions
                .get(id)
                .is_some_and(|&rev| rev > start_rev)
    }
}

#[derive(Clone)]
pub struct ProviderManager {
    pub(super) state: Arc<ProviderState>,
}

pub(super) struct ProviderState {
    pub(super) host: Arc<dyn ProviderCatalogHost>,
    pub(super) config_file: PathBuf,
    pub(super) kinds: Arc<ArcSwap<ProviderKinds>>,
    pub(super) lock: tokio::sync::Mutex<ProviderLockState>,
    // A receiver lives for each in-flight edit or discovery. Waiting for the
    // last one to drop must not queue a writer ahead of unrelated edits.
    pub(super) discoveries: tokio::sync::watch::Sender<()>,
    pub(super) read_reload: tokio::sync::Mutex<()>,
    /// When a client last had each list fetched. Written under `lock`.
    pub(super) client_fetches: Mutex<BTreeMap<String, SystemTime>>,
    pub(super) logins: ProviderLogins,
}
