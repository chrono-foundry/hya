//! Stop cancels turns; the next process restores them with an explicit prompt.

use std::time::Duration;

use hya_native_v3_wire::domain::FinishCause;

use super::{SessionEngine, TurnDrainReport};
use crate::core::error::CoreError;

impl SessionEngine {
    /// Inject a queued restore once and return the restore prompt the next
    /// turn answers: the new prompt, or the one injected by a previous process
    /// that died before its assistant turn started. `None`: nothing to restore.
    pub async fn inject_restart_prompt(
        &self,
        session: hya_native_v3_wire::domain::SessionId,
    ) -> Result<Option<hya_native_v3_wire::domain::MessageId>, CoreError> {
        // Bundles that answer `session.restore` append their lines to the
        // one restore message.
        let suffix: String = match self.session_hook_dispatcher(session) {
            Some(hooks) => hooks
                .session_restore(session)
                .await
                .iter()
                .map(|text| format!("\n\n{text}"))
                .collect(),
            None => String::new(),
        };
        let restored = self
            .store
            .take_restart_resume_with_suffix(
                session,
                self.runtime_owner,
                (!suffix.is_empty()).then_some(suffix.as_str()),
            )
            .await?;
        let Some((prompt, envelopes)) = restored else {
            return Ok(None);
        };
        self.emit_committed(envelopes).await;
        Ok(Some(prompt))
    }

    /// Dispatch `runtime.restored` once every restore prompt has been admitted.
    ///
    /// # Errors
    /// A bundle failed to start its recovered work: startup fails as it did
    /// when the core installed recovered episodes.
    pub(crate) async fn notify_runtime_restored(&self) -> Result<(), CoreError> {
        let global = self.global_hooks();
        let native = self.runtime.native_hook_chain(false);
        crate::engine::HookChain::concat([Some(&global), native.as_deref()].into_iter().flatten())
            .runtime_restored()
            .await
            .map_err(|error| CoreError::Tool(std::sync::Arc::new(error.into())))
    }

    /// Cancel active turns; the store indexes their shutdown finishes for restore.
    pub async fn stop_for_restart(&self, deadline: Duration) -> Result<TurnDrainReport, CoreError> {
        Ok(self.drain_turns(FinishCause::Shutdown, deadline).await)
    }
}
