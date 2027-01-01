//! Activation, admission, and retirement are scoped to one native generation.
use crate::hya_bus::Error;
use crate::load::files::lock_unpoison as lock;
use crate::tool_loader::LoadedV3;
use futures::{
    FutureExt,
    future::{BoxFuture, WeakShared},
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::task::{TaskTracker, task_tracker::TaskTrackerToken};

type Load = BoxFuture<'static, Result<Arc<LoadedV3>, Error>>;

#[derive(Default)]
pub struct Instance {
    id: std::sync::OnceLock<u64>,
    retired: tokio_util::sync::CancellationToken,
    started: AtomicBool,
    stale: AtomicBool,
    active: TaskTracker,
    pins: TaskTracker,
    attempt: Mutex<Option<WeakShared<Load>>>,
}

impl Instance {
    pub fn id(&self) -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        *self.id.get_or_init(|| NEXT.fetch_add(1, Ordering::Relaxed))
    }
    pub fn closed(&self) -> bool {
        self.retired.is_cancelled() || self.stale()
    }

    pub fn stale(&self) -> bool {
        self.stale.load(Ordering::Acquire)
    }

    pub fn invalidate(&self) {
        self.stale.store(true, Ordering::Release);
    }

    pub fn started(&self) {
        self.started.store(true, Ordering::Release);
    }

    pub fn ready(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    /// Register before observing retirement so cleanup cannot race an admitted call.
    pub fn admit(&self) -> Result<TaskTrackerToken, Error> {
        let token = self.active.token();
        if self.closed() {
            return Err(Error::Unavailable);
        }
        Ok(token)
    }

    /// A pin admits subsequent pure calls on this instance after rotation.
    /// Revocation and a stale library still invalidate every call.
    pub(crate) fn pin(&self) -> Result<TaskTrackerToken, Error> {
        let token = self.pins.token();
        if self.closed() {
            return Err(Error::Unavailable);
        }
        Ok(token)
    }

    pub(crate) fn admit_pinned(&self, _pin: &TaskTrackerToken) -> Result<TaskTrackerToken, Error> {
        if self.stale() {
            return Err(Error::Unavailable);
        }
        Ok(self.active.token())
    }

    /// Whether no call runs and no load is under way.
    pub fn drained(&self) -> bool {
        self.active.is_empty()
            && lock(&self.attempt)
                .as_ref()
                .and_then(WeakShared::upgrade)
                .is_none()
    }

    pub fn retire(&self) {
        self.retired.cancel();
        self.pins.close();
        self.active.close();
    }

    pub async fn retiring(&self) {
        self.retired.cancelled().await;
    }

    /// Observe retirement without keeping this instance alive.
    pub fn retirement(&self) -> tokio_util::sync::CancellationToken {
        self.retired.clone()
    }

    /// A native endpoint may ignore cancellation. Detach cleanup after the
    /// normal teardown budget, keeping its generation alive until the last
    /// callback. Never send STOP concurrently with an admitted execution.
    pub async fn after_drain(&self, cleanup: impl Future<Output = ()> + Send + 'static) {
        if !self.pins.is_empty() {
            let (pins, active) = (self.pins.clone(), self.active.clone());
            tokio::spawn(async move {
                pins.wait().await;
                active.wait().await;
                cleanup.await;
            });
            return;
        }
        let wait = self.active.wait();
        if tokio::time::timeout(crate::tool_loader::TEARDOWN_DEADLINE, wait)
            .await
            .is_ok()
        {
            cleanup.await;
        } else {
            let active = self.active.clone();
            tracing::warn!(
                pending = active.len(),
                "hya-bus deferring cleanup of retired instance"
            );
            tokio::spawn(async move {
                active.wait().await;
                cleanup.await;
            });
        }
    }

    // Every waiter observes exactly its attempt, including a load failure.
    // The weak reference cannot retain a retired generation or cache a failure.
    pub async fn load(
        &self,
        activate: impl Future<Output = Result<Arc<LoadedV3>, String>> + Send + 'static,
    ) -> Result<Arc<LoadedV3>, Error> {
        if self.closed() {
            return Err(Error::Unavailable);
        }
        let work = {
            let mut slot = lock(&self.attempt);
            if let Some(existing) = slot.as_ref().and_then(WeakShared::upgrade) {
                existing
            } else {
                let work = async move { activate.await.map_err(|_| Error::Unavailable) }
                    .boxed()
                    .shared();
                *slot = work.downgrade();
                work
            }
        };
        work.await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn rotation_drains_pins_then_callbacks_and_stale_cannot_be_reused() -> anyhow::Result<()>
    {
        let instance = Instance::default();
        let first = instance.pin()?;
        let last = instance.pin()?;
        instance.retire();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        instance
            .after_drain(async move {
                let _ = tx.send(());
            })
            .await;
        assert!(instance.admit().is_err());
        assert!(instance.pin().is_err());
        drop(first);
        tokio::task::yield_now().await;
        assert!((&mut rx).now_or_never().is_none());
        let call = instance.admit_pinned(&last)?;
        instance.invalidate();
        assert!(instance.admit_pinned(&last).is_err());
        drop(last);
        tokio::task::yield_now().await;
        assert!((&mut rx).now_or_never().is_none());
        drop(call);
        rx.await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_execution_defers_cleanup_until_the_actual_terminal_callback() {
        let instance = Instance::default();
        let active = instance.active.token();
        let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
        instance.retire();
        let started = tokio::time::Instant::now();
        instance
            .after_drain(async move {
                let _ = tx.send(());
            })
            .await;
        assert!(started.elapsed() >= crate::tool_loader::TEARDOWN_DEADLINE);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        drop(active);
        assert!(rx.await.is_ok());
    }

    #[tokio::test]
    async fn readiness_is_generation_local_and_retirement_drains_calls() {
        let old = Instance::default();
        let next = Instance::default();
        let in_flight = old.active.token();
        old.retire();
        old.started();
        assert!(old.closed());
        assert!(!next.closed());
        assert!(!next.started.load(Ordering::Acquire));
        assert!(old.active.wait().now_or_never().is_none());
        drop(in_flight);
        assert!(old.active.wait().now_or_never().is_some());
        next.invalidate();
        assert!(next.closed());
    }
}
