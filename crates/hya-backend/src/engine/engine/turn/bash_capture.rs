//! File receipts for a dispatched Bash call, including caller abandonment.

use std::path::PathBuf;
use std::sync::Arc;

use crate::core_kernel::kernel::file_snapshot::{
    BatchBlobBudget, CapturedFiles, FileCapture, observation,
};
use hya_native_v3_wire::domain::{ActorClaim, MessageId, SessionId, ToolCallId};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::super::{SessionEngine, tool_reservation::ToolReservation, turn_gate::TurnHold};
use crate::core_kernel::CoreError;
use crate::engine::{
    hooks::{HookChain, activation_hook_for, scope_optional_activation_hooks},
    store_bridge::ToolResultBatch,
};

pub(super) struct BashCapture {
    pending: Option<PendingCapture>,
    pub jobs: TaskTracker,
    cancel: CancellationToken,
    runtime: tokio::runtime::Handle,
}

struct PendingCapture {
    engine: Arc<SessionEngine>,
    session: SessionId,
    message: MessageId,
    call: ToolCallId,
    actor: Option<ActorClaim>,
    activation: Option<Arc<HookChain>>,
    workdir: PathBuf,
    files: FileCapture,
    _reservation: Option<Arc<ToolReservation>>,
    _turn: Option<TurnHold>,
}

impl BashCapture {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        engine: Arc<SessionEngine>,
        session: SessionId,
        message: MessageId,
        call: ToolCallId,
        actor: Option<ActorClaim>,
        workdir: PathBuf,
        files: FileCapture,
        reservation: Option<Arc<ToolReservation>>,
        cancel: CancellationToken,
    ) -> Self {
        let turn = engine.turn_gate.hold(session, message);
        Self {
            jobs: TaskTracker::new(),
            cancel,
            runtime: tokio::runtime::Handle::current(),
            pending: Some(PendingCapture {
                engine,
                session,
                message,
                call,
                actor,
                activation: activation_hook_for(session),
                workdir,
                files,
                _reservation: reservation,
                _turn: turn,
            }),
        }
    }

    pub(super) fn files(&self) -> &FileCapture {
        &self
            .pending
            .as_ref()
            .unwrap_or_else(|| unreachable!("armed capture"))
            .files
    }

    pub(super) fn disarm(mut self) {
        self.pending.take();
    }

    pub(super) async fn snapshot(
        &self,
        call: Option<ToolCallId>,
        budget: &mut BatchBlobBudget,
    ) -> Result<CapturedFiles, CoreError> {
        let Some(pending) = &self.pending else {
            unreachable!("armed capture");
        };
        pending.snapshot(call, budget).await
    }
}

impl Drop for BashCapture {
    fn drop(&mut self) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        self.cancel.cancel();
        self.jobs.close();
        let jobs = self.jobs.clone();
        self.runtime.spawn(async move {
            jobs.wait().await;
            let call = pending.call;
            if let Err(error) = pending.commit(Some(call)).await {
                tracing::warn!(%call, %error, "abandoned Bash file capture failed");
            }
        });
    }
}

impl PendingCapture {
    async fn snapshot(
        &self,
        call: Option<ToolCallId>,
        budget: &mut BatchBlobBudget,
    ) -> Result<CapturedFiles, CoreError> {
        self.files
            .clone()
            .finish_span(
                &self.engine.store,
                self.session,
                self.message,
                call,
                None,
                (&self.engine.workspace_watches, &self.workdir),
                budget,
            )
            .await
    }

    async fn commit(self, call: Option<ToolCallId>) -> Result<(), CoreError> {
        let cancel = CancellationToken::new();
        let completion = self
            .engine
            .lock_tool_completion(self.session, &cancel)
            .await?;
        let (blobs, changed, stamps) = self.snapshot(call, &mut BatchBlobBudget::default()).await?;
        let events: Vec<_> = changed
            .into_iter()
            .chain(observation(self.session, false, stamps))
            .collect();
        if !events.is_empty() {
            scope_optional_activation_hooks(
                self.session,
                self.activation,
                self.engine.publish_tool_results(
                    self.actor.as_ref(),
                    self.session,
                    vec![ToolResultBatch {
                        blobs,
                        events,
                        staged: Vec::new(),
                    }],
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    completion,
                    &cancel,
                ),
            )
            .await?;
        }
        Ok(())
    }
}
