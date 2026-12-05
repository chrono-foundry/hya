//! Admission and response registration shared by the child RPC transports.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Mutex, MutexGuard, PoisonError};

use tokio::sync::{Semaphore, SemaphorePermit, TryAcquireError, oneshot};

/// Maximum concurrent ordinary requests on one connection.
pub const REQUEST_CAPACITY: usize = 64;

/// JSON-RPC handshake method.
pub const METHOD_INITIALIZE: &str = "initialize";
/// JSON-RPC shutdown method.
pub const METHOD_SHUTDOWN: &str = "shutdown";

tokio::task_local! {
    static IN_REVERSE_RPC: ();
}

/// Run a validated reverse-RPC handler with nested request admission exempted.
/// The exemption follows the handler future and ends when it returns or is dropped.
pub async fn scope_reverse_rpc<T>(operation: impl Future<Output = T>) -> T {
    IN_REVERSE_RPC.scope((), operation).await
}

/// Per-connection limit on ordinary RPC calls.
pub struct RequestAdmission(Semaphore);

impl Default for RequestAdmission {
    fn default() -> Self {
        Self(Semaphore::new(REQUEST_CAPACITY))
    }
}

impl RequestAdmission {
    /// Wait for ordinary request capacity from a background worker.
    pub async fn wait(&self) -> SemaphorePermit<'_> {
        let Ok(permit) = self.0.acquire().await else {
            unreachable!("request admission never closes its semaphore");
        };
        permit
    }

    /// Hold the returned permit until the request finishes.
    ///
    /// # Errors
    /// Returns `NoPermits` if all ordinary request slots are occupied.
    pub fn try_acquire(
        &self,
        method: &str,
    ) -> Result<Option<SemaphorePermit<'_>>, TryAcquireError> {
        if matches!(method, METHOD_INITIALIZE | METHOD_SHUTDOWN)
            || IN_REVERSE_RPC.try_with(|()| ()).is_ok()
        {
            Ok(None)
        } else {
            self.0.try_acquire().map(Some)
        }
    }
}

type ReplySlots<T> = Option<HashMap<u64, (oneshot::Sender<T>, usize)>>;
/// Reply slots for a multiplexed connection. A closed connection rejects new slots.
pub struct PendingReplies<T>(Mutex<ReplySlots<T>>);

impl<T> Default for PendingReplies<T> {
    fn default() -> Self {
        Self(Mutex::new(Some(HashMap::new())))
    }
}

impl<T> PendingReplies<T> {
    fn lock(&self) -> MutexGuard<'_, ReplySlots<T>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Register one unique request ID until reply, cancellation, or timeout.
    pub fn register(&self, id: u64, sender: oneshot::Sender<T>) -> Option<PendingReply<'_, T>> {
        self.register_with_limit(id, sender, crate::plugin::child_io::codec::MAX_LINE_BYTES)
    }

    /// Register a request with its negotiated reply limit.
    pub fn register_with_limit(
        &self,
        id: u64,
        sender: oneshot::Sender<T>,
        limit: usize,
    ) -> Option<PendingReply<'_, T>> {
        let count = {
            let mut entries = self.lock();
            let entries = entries.as_mut()?;
            entries.insert(id, (sender, limit));
            entries.len()
        };
        tracing::trace!(pending_count = count, "child RPC registered");
        Some(PendingReply { pending: self, id })
    }

    /// Remove the reply slot for an incoming response.
    pub fn take(&self, id: u64) -> Option<oneshot::Sender<T>> {
        let ((sender, _), count) = {
            let mut entries = self.lock();
            let entries = entries.as_mut()?;
            (entries.remove(&id)?, entries.len())
        };
        tracing::trace!(pending_count = count, "child RPC removed");
        Some(sender)
    }

    /// Ceiling for one pending response; unknown IDs use the ordinary limit.
    pub fn reply_limit(&self, id: u64) -> usize {
        self.lock()
            .as_ref()
            .and_then(|entries| entries.get(&id))
            .map_or(
                crate::plugin::child_io::codec::MAX_LINE_BYTES,
                |(_, limit)| *limit,
            )
    }

    /// Largest pending reply limit, used to bound the connection's frame buffer.
    pub fn max_reply_limit(&self) -> usize {
        self.lock()
            .as_ref()
            .and_then(|entries| entries.values().map(|(_, limit)| *limit).max())
            .unwrap_or(crate::plugin::child_io::codec::MAX_LINE_BYTES)
    }

    /// Close registration and wake all outstanding calls.
    pub fn close(&self, reply: T)
    where
        T: Clone,
    {
        let entries = self.lock().take();
        tracing::trace!(pending_count = 0, "child RPC connection closed");
        for (_, (sender, _)) in entries.into_iter().flatten() {
            let _ = sender.send(reply.clone());
        }
    }

    /// Number of registered replies.
    pub fn pending_count(&self) -> usize {
        self.lock().as_ref().map_or(0, HashMap::len)
    }
}

/// Removes the reply slot when dropped, including on future cancellation.
pub struct PendingReply<'a, T> {
    pending: &'a PendingReplies<T>,
    id: u64,
}

impl<T> Drop for PendingReply<'_, T> {
    fn drop(&mut self) {
        self.pending.take(self.id);
    }
}
