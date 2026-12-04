use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use hashlink::LinkedHashMap;

use super::ScopeKey;

/// Limits on cached Directory and Project catalog overlays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogScopeCacheConfig {
    /// Capacity for memory-only Directory overlays.
    pub max_directory_scopes: usize,
    /// Capacity for Project overlays, which can own sidecar processes.
    pub max_project_scopes: usize,
    /// How long an overlay may remain idle after its last pin is released.
    pub idle_ttl: Duration,
}

impl Default for CatalogScopeCacheConfig {
    fn default() -> Self {
        Self {
            max_directory_scopes: 1024,
            max_project_scopes: 32,
            idle_ttl: Duration::from_secs(30 * 60),
        }
    }
}

#[derive(Default)]
pub(crate) struct ScopeCache {
    // Admission and detachment must be ordered even after the LRU lock is
    // released. Never hold this across discovery, hook dispatch, or awaits.
    admission: RwLock<()>,
    state: Mutex<CacheState>,
}

#[derive(Default)]
struct CacheState {
    config: CatalogScopeCacheConfig,
    directories: ScopeTier,
    projects: ScopeTier,
}

#[derive(Default)]
struct ScopeTier {
    pinned: HashMap<ScopeKey, usize>,
    evictable: LinkedHashMap<ScopeKey, Instant>,
}

impl CacheState {
    fn tier(&mut self, key: &ScopeKey) -> Option<&mut ScopeTier> {
        match key {
            ScopeKey::Global => None,
            ScopeKey::Directory(_) => Some(&mut self.directories),
            ScopeKey::Project(_) => Some(&mut self.projects),
        }
    }
}

impl ScopeTier {
    fn evict(&mut self, max: usize, ttl: Duration, now: Instant, victims: &mut Vec<ScopeKey>) {
        while let Some((_, idle_since)) = self.evictable.front() {
            if self.pinned.len() + self.evictable.len() <= max && now - *idle_since < ttl {
                break;
            }
            if let Some((key, _)) = self.evictable.pop_front() {
                victims.push(key);
            }
        }
    }
}

/// A lease preventing idle or capacity eviction of a catalog scope.
/// Clones share the same lease. The scope becomes idle when its final lease ends.
#[derive(Clone)]
pub(crate) struct ScopePin {
    _lease: Arc<ScopeLease>,
}

struct ScopeLease {
    cache: Arc<ScopeCache>,
    key: ScopeKey,
}

impl Drop for ScopeLease {
    fn drop(&mut self) {
        let mut state = self
            .cache
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(tier) = state.tier(&self.key) else {
            unreachable!("a global scope has no lease");
        };
        let count = tier.pinned.get_mut(&self.key).unwrap_or_else(|| {
            unreachable!("a leased scope is pinned");
        });
        *count -= 1;
        if *count == 0 {
            tier.pinned.remove(&self.key);
            tier.evictable.insert(self.key.clone(), Instant::now());
        }
    }
}

impl ScopePin {
    pub(crate) fn key(&self) -> &ScopeKey {
        &self._lease.key
    }
}

impl ScopeCache {
    pub(crate) fn admit(&self) -> RwLockReadGuard<'_, ()> {
        #[cfg(test)]
        tests::notify_admission_attempt(&self.admission);
        self.admission
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn pin(
        self: &Arc<Self>,
        key: ScopeKey,
        _admission: &RwLockReadGuard<'_, ()>,
    ) -> Option<ScopePin> {
        self.pin_inner(key)
    }

    pub(crate) fn pin_victim(
        self: &Arc<Self>,
        key: ScopeKey,
        _admission: &RwLockWriteGuard<'_, ()>,
    ) -> Option<ScopePin> {
        self.pin_inner(key)
    }

    fn pin_inner(self: &Arc<Self>, key: ScopeKey) -> Option<ScopePin> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let tier = state.tier(&key)?;
        let count = tier.pinned.entry(key.clone()).or_insert_with(|| {
            tier.evictable.remove(&key);
            0
        });
        *count += 1;
        Some(ScopePin {
            _lease: Arc::new(ScopeLease {
                cache: Arc::clone(self),
                key,
            }),
        })
    }

    pub(crate) fn set_config(&self, config: CatalogScopeCacheConfig) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .config = config;
    }

    pub(crate) fn evict<T>(
        &self,
        detach: impl FnOnce(Vec<ScopeKey>, &RwLockWriteGuard<'_, ()>) -> T,
    ) -> T {
        let _admission = self
            .admission
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let victims = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            #[cfg(test)]
            let _timer = tests::HoldTimer::start();
            let mut victims = Vec::new();
            let now = Instant::now();
            let config = state.config;
            state.directories.evict(
                config.max_directory_scopes,
                config.idle_ttl,
                now,
                &mut victims,
            );
            state.projects.evict(
                config.max_project_scopes,
                config.idle_ttl,
                now,
                &mut victims,
            );
            victims
        };
        detach(victims, &_admission)
    }
}

#[cfg(test)]
mod tests;
