//! Push-driven service activity, independent of bundle transport.

use futures::future::BoxFuture;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::tool::host_runtime::HostError;
use hya_native_v3_wire::domain::SessionId;
use tokio_util::sync::CancellationToken;

use crate::engine::{EventBus, SessionActivity, SessionActivityObserver};

/// Session operations of an asynchronous background service.
pub trait PushService: Send + Sync {
    /// Request cooperative cancellation of work owned by this service.
    fn cancel_session<'a>(&'a self, session: SessionId) -> BoxFuture<'a, Result<bool, HostError>>;
    /// Acknowledge that all work for the session has stopped.
    fn wait_session_idle<'a>(&'a self, session: SessionId) -> BoxFuture<'a, Result<(), HostError>>;
}

#[derive(Default)]
pub(crate) struct ServiceActivity(Mutex<HashMap<SessionId, BusySession>>);

struct BusySession {
    count: usize,
    idle: CancellationToken,
}

impl ServiceActivity {
    pub(crate) fn acquire(self: &Arc<Self>, bus: EventBus, session: SessionId) -> ServiceLease {
        let mut active = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active
            .entry(session)
            .and_modify(|busy| busy.count += 1)
            .or_insert_with(|| {
                bus.publish_activity(SessionActivity::ServiceLease(session, true));
                BusySession {
                    count: 1,
                    idle: CancellationToken::new(),
                }
            });
        ServiceLease {
            activity: self.clone(),
            bus,
            session,
            _bundle_work: None,
        }
    }

    pub(crate) fn contains(&self, session: SessionId) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&session)
    }

    pub(crate) async fn wait_idle(&self, session: SessionId) {
        let idle = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&session)
            .map(|busy| busy.idle.clone());
        if let Some(idle) = idle {
            idle.cancelled().await;
        }
    }

    pub(crate) fn sessions(&self) -> Vec<SessionId> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    pub(crate) fn observe(&self, observer: &Arc<SessionActivityObserver>, register: impl FnOnce()) {
        let active = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        register();
        for &session in active.keys() {
            observer(SessionActivity::ServiceLease(session, true));
        }
    }
}

/// A host-owned busy reference. Dropping the last reference publishes idle.
pub struct ServiceLease {
    activity: Arc<ServiceActivity>,
    bus: EventBus,
    session: SessionId,
    _bundle_work: Option<crate::engine::engine::bundle_sessions::BundleWork>,
}

impl ServiceLease {
    pub(crate) fn with_bundle_work(
        mut self,
        work: crate::engine::engine::bundle_sessions::BundleWork,
    ) -> Self {
        self._bundle_work = Some(work);
        self
    }
}

impl Drop for ServiceLease {
    fn drop(&mut self) {
        let mut active = self
            .activity
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(busy) = active.get_mut(&self.session) else {
            unreachable!("session of a live service lease must be indexed");
        };
        busy.count -= 1;
        if busy.count == 0 {
            busy.idle.cancel();
            active.remove(&self.session);
            self.bus
                .publish_activity(SessionActivity::ServiceLease(self.session, false));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn idle_wait_completes_on_the_last_lease_release() {
        let activity = Arc::new(ServiceActivity::default());
        let bus = EventBus::default();
        let session = SessionId::new();
        let first = activity.acquire(bus.clone(), session);
        let last = activity.acquire(bus.clone(), session);
        let other = activity.acquire(bus, SessionId::new());
        let wait = activity.wait_idle(session);
        tokio::pin!(wait);
        assert!(futures::poll!(&mut wait).is_pending());
        drop(first);
        assert!(futures::poll!(&mut wait).is_pending());
        drop(last);
        assert!(futures::poll!(&mut wait).is_ready());
        assert!(activity.contains(other.session));
        activity.wait_idle(session).await;
    }
}
