//! Generation-scoped ownership for opaque native handles.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ffi::Handle;

/// Proxy identity. Handles are never reused within a generation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct HandleIdentity {
    /// Identity of the owning bundle generation.
    pub bundle_generation: u64,
    /// Identity in that generation's handle table.
    pub handle_id: Handle,
}

/// Registry of objects exported by one side of a generation.
pub struct HandleTable<T> {
    generation: u64,
    next: AtomicU64,
    entries: Mutex<HashMap<Handle, T>>,
}

impl<T> HandleTable<T> {
    /// Create an empty table in the given generation.
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            next: AtomicU64::new(1),
            entries: Mutex::default(),
        }
    }

    /// Export a new object, returning `None` if the ID space is exhausted.
    pub fn insert(&self, value: T) -> Option<HandleIdentity> {
        #[allow(deprecated)] // Keep the workspace MSRV.
        let handle_id = self
            .next
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .ok()?;
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(handle_id, value);
        Some(HandleIdentity {
            bundle_generation: self.generation,
            handle_id,
        })
    }

    /// Export a batch under one table lock and return its consecutive IDs.
    #[allow(deprecated)] // Keep the workspace MSRV.
    pub fn insert_batch(&self, values: Vec<T>) -> Option<std::ops::Range<Handle>> {
        let len = u64::try_from(values.len()).ok()?;
        let first = self
            .next
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
                id.checked_add(len)
            })
            .ok()?;
        let ids = first..first + len;
        self.with_entries(|entries| entries.extend(ids.clone().zip(values)));
        Some(ids)
    }

    /// Validate and take transfers atomically under the table lock.
    /// The closure may remove issued IDs. Only this table may issue new IDs.
    pub fn with_entries<R>(&self, transfer: impl FnOnce(&mut HashMap<Handle, T>) -> R) -> R {
        transfer(
            &mut self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Look up a handle and clone the stored value. Store an `Arc<T>` when a
    /// concurrent call needs to retain the object across release.
    pub fn get(&self, id: Handle) -> Option<T>
    where
        T: Clone,
    {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .cloned()
    }

    /// Remove a single handle and take ownership of its object.
    pub fn remove(&self, id: Handle) -> Option<T> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id)
    }

    /// Release each known ID and return the number of objects released.
    pub fn release(&self, ids: &[Handle]) -> usize {
        let removed = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ids.iter()
                .filter_map(|id| entries.remove(id))
                .collect::<Vec<_>>()
        };
        removed.len()
    }

    /// Count exported values still owned by the peer.
    pub fn outstanding(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Release and count any entries still owned by the peer at shutdown.
    pub fn reclaim(&self) -> usize {
        self.drain().len()
    }

    /// Take all entries so the owner can dispose of their values off the caller's thread.
    pub fn drain(&self) -> HashMap<Handle, T> {
        std::mem::take(
            &mut *self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn batched_release_under_sustained_churn_leaves_no_exported_objects() {
        let table = HandleTable::new(17);
        let value = Arc::new(42);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut last = 0;
                    for _ in 0..1_000 {
                        let ids = (0..32)
                            .map(|_| {
                                let identity = table.insert(Arc::clone(&value)).unwrap();
                                assert_eq!(identity.bundle_generation, 17);
                                assert!(identity.handle_id > last);
                                last = identity.handle_id;
                                last
                            })
                            .collect::<Vec<_>>();
                        let borrowed = table.get(last).unwrap();
                        assert_eq!(table.release(&ids), ids.len());
                        assert_eq!(table.release(&ids), 0);
                        assert_eq!(*borrowed, 42);
                    }
                });
            }
        });
        assert_eq!(table.reclaim(), 0);
        assert_eq!(Arc::strong_count(&value), 1);
    }
}
