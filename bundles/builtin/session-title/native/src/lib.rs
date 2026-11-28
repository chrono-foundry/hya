//! `hya/session-title`: titles a root session from its first prompt.
//!
//! The first model-backed assistant message of a session (an `event` hook on
//! `MessageStarted`) queues one call to the `hya-title` agent of
//! `hya/core-agents` on [`TitleService`]. With the bundle disabled, sessions
//! keep their default title.

mod service;
mod title;

use std::sync::Arc;

use hya_proto::{Envelope, Event, Role};
use hya_runtime_abi::{HookPoint, NativeHook};

use service::TitleService;

/// Queues a title call when a session's model turn opens its message.
struct TitleTrigger(Arc<TitleService>);

impl NativeHook for TitleTrigger {
    fn id(&self) -> &str {
        "session-title"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::EventObserve]
    }

    fn on_event(&self, envelope: &Envelope) {
        if let Event::MessageStarted {
            session,
            role: Role::Assistant,
            model: Some(model),
            ..
        } = &envelope.event
        {
            self.0.enqueue(*session, model.clone());
        }
    }
}

hya_runtime_abi::export_native_bundle_v2!(|_ctx, out| {
    let service = Arc::new(TitleService::default());
    out.services.push(service.clone());
    out.hooks.push(Arc::new(TitleTrigger(service)));
});

#[cfg(test)]
mod tests;
