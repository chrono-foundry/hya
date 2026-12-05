//! Generation-scoped ownership for opaque native handles.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ffi::Handle;

/// Proxy identity. Handles are never reused within a generation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct HandleIdentity {
    /// Owning bundle generation.
    pub bundle_generation: u64,
    /// Handle ID in that generation's table.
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

    #[allow(deprecated)] // Keep the workspace MSRV.
    fn alloc_ids(&self, count: u64) -> Option<Handle> {
        self.next
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
                id.checked_add(count)
            })
            .ok()
    }

    /// Export a new object, returning `None` if the ID space is exhausted.
    pub fn insert(&self, value: T) -> Option<HandleIdentity> {
        let handle_id = self.alloc_ids(1)?;
        self.with_entries(|e| e.insert(handle_id, value));
        Some(HandleIdentity {
            bundle_generation: self.generation,
            handle_id,
        })
    }

    /// Export a batch under one table lock and return its consecutive IDs.
    pub fn insert_batch(&self, values: Vec<T>) -> Option<std::ops::Range<Handle>> {
        let len = u64::try_from(values.len()).ok()?;
        let first = self.alloc_ids(len)?;
        let ids = first..first + len;
        self.with_entries(|e| e.extend(ids.clone().zip(values)));
        Some(ids)
    }

    /// Validate and take transfers atomically under the table lock.
    pub fn with_entries<R>(&self, transfer: impl FnOnce(&mut HashMap<Handle, T>) -> R) -> R {
        transfer(
            &mut self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Look up a handle and clone the stored value.
    pub fn get(&self, id: Handle) -> Option<T>
    where
        T: Clone,
    {
        self.with_entries(|e| e.get(&id).cloned())
    }

    /// Remove a single handle and take ownership of its object.
    pub fn remove(&self, id: Handle) -> Option<T> {
        self.with_entries(|e| e.remove(&id))
    }

    /// Release each known ID and return the number of objects released.
    pub fn release(&self, ids: &[Handle]) -> usize {
        let removed: Vec<_> =
            self.with_entries(|e| ids.iter().filter_map(|id| e.remove(id)).collect());
        removed.len()
    }

    /// Count exported values still owned by the peer.
    pub fn outstanding(&self) -> usize {
        self.with_entries(|e| e.len())
    }

    /// Release and count any entries still owned by the peer at shutdown.
    pub fn reclaim(&self) -> usize {
        self.drain().len()
    }

    /// Take all entries so the owner can dispose of their values off the caller's thread.
    pub fn drain(&self) -> HashMap<Handle, T> {
        self.with_entries(std::mem::take)
    }
}
