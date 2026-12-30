//! Refresh model lists in the background, without delaying catalog readers.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use super::{ModelsRev, ProviderManager, PublishedProviders};
use crate::app::config::{
    PendingCatalogDiscovery, apply_pending_catalogs, expired_catalogs, fetch_pending_catalogs,
    update_pending,
};
use crate::app::model_cache as mc;

/// Fetches the lists queued at startup, then every list older than
/// `catalog.refresh_ttl_hours`.
pub struct CatalogRefresher {
    manager: ProviderManager,
    pending: Vec<PendingCatalogDiscovery>,
    // Servers of several profiles share the cache files. The age of the list
    // this server loaded decides: a file that another server just rewrote
    // says nothing about the list in memory here.
    loaded: BTreeMap<String, SystemTime>,
}

impl CatalogRefresher {
    /// How often a running server looks for expired lists.
    pub const INTERVAL: Duration = Duration::from_secs(3600);

    /// Fetches what is due and publishes it. Returns whether it published.
    ///
    /// A list that cannot be fetched stays in use and due.
    pub async fn refresh_due(&mut self) -> anyhow::Result<bool> {
        let mut pending = std::mem::take(&mut self.pending);
        if pending.is_empty() {
            pending = self.expired().await?;
        }
        if pending.is_empty() {
            return Ok(false);
        }
        let state = &self.manager.state;
        let _refresh = state.discoveries.subscribe();
        let (start_rev, inputs) = {
            let mut guard = state.lock.lock().await;
            let inputs = ModelsRev::read_sync(&state.config_file)?;
            update_pending(&state.config_file, &mut pending, inputs.captured())?;
            if pending.is_empty() {
                return Ok(false);
            }
            let kinds = state.kinds.load_full();
            guard.revision += 1;
            let revision = guard.revision;
            for e in &mut pending {
                e.kinds = Arc::clone(&kinds);
                guard
                    .background_revisions
                    .insert(e.provider_id.clone(), revision);
            }
            (revision, inputs)
        };
        let captured = &inputs;
        // Listing models takes the same lock. Never hold it during a request.
        let mut fetched = fetch_pending_catalogs(pending, |id| async move {
            let guard = state.lock.lock().await;
            !guard.is_background_stale(&id, start_rev)
                && ModelsRev::read_sync(&state.config_file)
                    .is_ok_and(|now| captured.same_provider(&now, &id))
        })
        .await;
        let guard = state.lock.lock().await;
        // Clients may have edited or deleted a provider in the meantime.
        let now = ModelsRev::read_sync(&state.config_file)?;
        update_pending(&state.config_file, &mut fetched, now.captured())?;
        // A client mutated a provider or published a full reload/bundle meanwhile.
        fetched.retain(|f| {
            let id = &f.entry.provider_id;
            !guard.is_background_stale(id, start_rev) && inputs.same_provider(&now, id)
        });
        self.loaded.extend(self.manager.take_client_fetches());
        let kinds = state.kinds.load_full();
        for f in &mut fetched {
            f.entry.kinds = Arc::clone(&kinds);
        }
        let s = state.host.snapshot();
        let applied =
            apply_pending_catalogs(fetched, s.catalog.as_ref(), s.router.as_ref()).await?;
        let now = SystemTime::now();
        self.loaded
            .extend(applied.stored.into_iter().map(|id| (id, now)));
        let Some((router, catalog)) = applied.published else {
            return Ok(false);
        };
        state.host.publish(PublishedProviders {
            router: Arc::new(router),
            catalog,
        });
        Ok(true)
    }

    async fn expired(&mut self) -> anyhow::Result<Vec<PendingCatalogDiscovery>> {
        for (id, time) in mc::cached_providers() {
            self.loaded.entry(id).or_insert(time);
        }
        self.loaded.extend(self.manager.take_client_fetches());
        let state = &self.manager.state;
        expired_catalogs(&state.config_file, &state.kinds.load_full(), &self.loaded).await
    }
}

impl ProviderManager {
    fn take_client_fetches(&self) -> BTreeMap<String, SystemTime> {
        let fetches = &self.state.client_fetches;
        std::mem::take(&mut *fetches.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Prepares background refreshes for a server that just loaded its catalog.
    ///
    /// * `pending` - lists that startup queued.
    #[must_use]
    pub fn catalog_refresher(&self, pending: Vec<PendingCatalogDiscovery>) -> CatalogRefresher {
        CatalogRefresher {
            manager: self.clone(),
            pending,
            loaded: mc::cached_providers(),
        }
    }
}
