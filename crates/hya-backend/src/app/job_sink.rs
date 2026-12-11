//! Host sink for the background job registry (`crate::tool::jobs`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{Event, SessionId};
use tokio_util::sync::CancellationToken;

use super::host_runtime::AppHostRuntime;
use crate::tool::host_runtime::{
    HostError, HostRuntime as _, TurnStart, TurnStartRequest, TurnStatus,
};
use crate::tool::jobs::{JobSink, WakeOutcome};

pub(crate) struct AppJobSink(Weak<AppHostRuntime>, AtomicBool);

impl AppJobSink {
    pub(crate) fn attach(host: &Arc<AppHostRuntime>, engine: &crate::engine::SessionEngine) {
        engine.attach_job_sink(Arc::new(Self(Arc::downgrade(host), AtomicBool::new(true))));
    }
}

impl JobSink for AppJobSink {
    fn auto_wake(&self) -> bool {
        self.1.load(Ordering::Relaxed)
    }
    fn set_auto_wake(&self, on: bool) {
        self.1.store(on, Ordering::Relaxed);
    }
    fn record(&self, session: SessionId, event: Event) -> BoxFuture<'static, ()> {
        let host = self.0.clone();
        Box::pin(async move {
            let Some(h) = host.upgrade() else { return };
            if let Err(e) = h.append_events(session, None, vec![event]).await {
                tracing::warn!(%session, "background job event was not recorded: {e}");
            }
        })
    }
    fn busy(&self, session: SessionId) -> BoxFuture<'static, bool> {
        let host = self.0.clone();
        Box::pin(async move {
            let Some(h) = host.upgrade() else {
                return false;
            };
            matches!(h.turn_status(session).await, Ok(TurnStatus::Running(_)))
        })
    }
    fn wake(&self, session: SessionId, prompt: String) -> BoxFuture<'static, WakeOutcome> {
        let host = self.0.clone();
        Box::pin(async move {
            let Some(h) = host.upgrade() else {
                return WakeOutcome::Failed;
            };
            match h.session_metadata(session).await {
                Ok(Some(m)) if !m.archived => {}
                _ => return WakeOutcome::Failed,
            }
            let req = TurnStartRequest {
                session,
                prompt: Some(prompt),
                agent: None,
                model: None,
                system_override: None,
                metadata: None,
                actor_claim: None,
                guidance: None,
                route: None,
                start: TurnStart::IfIdle,
            };
            match h.run_turn(req, CancellationToken::new()).await {
                Ok(_) => WakeOutcome::Ran,
                Err(HostError::Conflict(_)) => WakeOutcome::Busy,
                Err(e) => {
                    tracing::warn!(%session, "background job wake turn failed: {e}");
                    WakeOutcome::Failed
                }
            }
        })
    }
}
