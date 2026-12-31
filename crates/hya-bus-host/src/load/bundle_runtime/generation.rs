//! The services and exports of one loaded native bundle.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::CoreError;
use crate::load::StreamGovernor;

pub struct NativeGeneration {
    pub loaded: Arc<crate::load::native_rpc::LazyLoaded>,
    pub services: Vec<Arc<crate::load::native_v3::Service>>,
    pub reducer: Option<Arc<dyn crate::store::StatefulReducer>>,
    pub governor: Option<Arc<dyn StreamGovernor>>,
    pub(super) retired: AtomicBool,
    pub(super) failed: AtomicBool,
    pub(super) drivers: Vec<Arc<dyn crate::tool::host_runtime::NativeDriver>>,
    pub(super) tools: crate::tool_loader::NativeTools,
}

impl NativeGeneration {
    pub(super) fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire) || self.loaded.bus.stale()
    }

    pub async fn start_services(&self) -> Result<(), CoreError> {
        if self.retired.load(Ordering::Acquire) {
            return Ok(());
        }
        let res = futures::future::join_all(
            self.services
                .iter()
                .map(|s| async move { (s.name(), s.start(&self.retired).await) }),
        )
        .await;
        if let Some((name, Err(e))) = res.into_iter().find(|(_, r)| r.is_err()) {
            self.failed.store(true, Ordering::Release);
            if let Some(g) = &self.governor {
                g.retire();
            }
            self.loaded.shutdown().await;
            return Err(CoreError::Invalid(format!(
                "start native v3 service `{name}`: {e}"
            )));
        }
        self.loaded.bus.started();
        Ok(())
    }

    pub fn retire(&self) {
        self.loaded.bus.retire();
        self.retired.store(true, Ordering::Release);
    }

    pub async fn stop_services(self: &Arc<Self>) {
        self.retire();
        let generation = self.clone();
        self.loaded
            .bus
            .after_drain(async move {
                generation.stop_ready_services().await;
            })
            .await;
    }

    pub(super) async fn stop_ready_services(&self) {
        let deadline = tokio::time::Instant::now() + crate::tool_loader::TEARDOWN_DEADLINE;
        futures::future::join_all(self.services.iter().map(|s| async move {
            if let Err(e) = s
                .stop(hya_domain::domain::FinishCause::Shutdown, deadline)
                .await
            {
                tracing::warn!(service = s.name(), %e, "native v3 service stop failed");
            }
        }))
        .await;
    }
}
