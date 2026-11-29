//! `hya/session-title`: titles a root session from its first prompt.
//!
//! The first model-backed assistant message of an interactive root session (an
//! `event` hook on `MessageStarted`) queues one call to the `hya-title` agent
//! of `hya/core-agents` on [`TitleService`]. Restored turns (`session.restore`),
//! headless one-shot runs (`run.headless`), and child sessions are suppressed;
//! ended/deleted sessions (`session.end`) are evicted from tracking. With the
//! bundle disabled, sessions keep their default title.

mod service;
mod title;

use std::sync::Arc;

use async_trait::async_trait;
use hya_proto::title::is_default_or_fallback_title;
use hya_proto::{Envelope, Event, Role};
use hya_runtime_abi::{
    HeadlessRunPhase, HookPoint, HostError, NativeHeadlessRunInput, NativeHook,
    NativeSessionLifecycleInput, NativeSessionRestoreInput,
};

use service::TitleService;

/// Queues a title call when an interactive root session's model turn opens its message.
struct TitleTrigger(Arc<TitleService>);

#[async_trait]
impl NativeHook for TitleTrigger {
    fn id(&self) -> &str {
        "session-title"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[
            HookPoint::EventObserve,
            HookPoint::SessionRestore,
            HookPoint::HeadlessRun,
            HookPoint::SessionEnd,
        ]
    }

    fn on_event(&self, envelope: &Envelope) {
        match &envelope.event {
            Event::SessionCreated {
                session,
                parent: Some(_),
                ..
            } => {
                self.0.mark_child(*session);
            }
            Event::SessionTitled { session, title } if !is_default_or_fallback_title(title) => {
                self.0.mark_settled(*session);
            }
            Event::MessageStarted {
                session,
                role: Role::Assistant,
                model: Some(model),
                ..
            } => {
                self.0.enqueue(*session, model.clone());
            }
            _ => {}
        }
    }

    async fn session_restore(
        &self,
        input: NativeSessionRestoreInput,
    ) -> Result<Option<String>, HostError> {
        self.0.suppress(input.session);
        Ok(None)
    }

    async fn headless_run(
        &self,
        input: NativeHeadlessRunInput,
    ) -> Result<Option<String>, HostError> {
        if matches!(input.phase, HeadlessRunPhase::Start) {
            self.0.suppress(input.session);
        }
        Ok(None)
    }

    async fn session_end(&self, input: NativeSessionLifecycleInput) -> Result<(), HostError> {
        self.0.evict_session(input.session);
        Ok(())
    }
}

hya_runtime_abi::export_native_bundle_v2!(|_ctx, out| {
    let service = Arc::new(TitleService::default());
    out.services.push(service.clone());
    out.hooks.push(Arc::new(TitleTrigger(service)));
});

#[cfg(test)]
mod tests;
