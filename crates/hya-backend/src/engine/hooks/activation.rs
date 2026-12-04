use std::cell::Cell;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use hya_native_v3_wire::domain::SessionId;

use super::HookChain;

struct ActivationHookContext {
    session: SessionId,
    hooks: RwLock<Option<Arc<HookChain>>>,
    generation: Cell<u64>,
}

// Zero denotes a caller outside the session's activation scope.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

tokio::task_local! {
    static ACTIVATION_HOOK_CONTEXT: ActivationHookContext;
}

pub(crate) fn scope_activation_hooks<F, T>(
    session: SessionId,
    hooks: Arc<HookChain>,
    future: F,
) -> impl Future<Output = T>
where
    F: Future<Output = T>,
{
    scope_optional_activation_hooks(session, Some(hooks), future)
}

pub(crate) async fn scope_optional_activation_hooks<F, T>(
    session: SessionId,
    hooks: Option<Arc<HookChain>>,
    future: F,
) -> T
where
    F: Future<Output = T>,
{
    ACTIVATION_HOOK_CONTEXT
        .scope(
            ActivationHookContext {
                session,
                hooks: RwLock::new(hooks),
                generation: Cell::new(NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)),
            },
            Box::pin(future),
        )
        .await
}

pub(crate) fn activation_hook_generation(session: SessionId) -> u64 {
    ACTIVATION_HOOK_CONTEXT
        .try_with(|context| {
            if context.session == session {
                context.generation.get()
            } else {
                0
            }
        })
        .unwrap_or(0)
}

pub(crate) fn activation_hook_for(session: SessionId) -> Option<Arc<HookChain>> {
    ACTIVATION_HOOK_CONTEXT
        .try_with(|context| {
            (context.session == session).then(|| {
                #[cfg(test)]
                super::publish_counts::ACTIVATION_LOCKS.with(|n| n.set(n.get() + 1));
                context
                    .hooks
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            })
        })
        .ok()
        .flatten()
        .flatten()
}

pub(crate) fn replace_activation_hooks(session: SessionId, hooks: Option<Arc<HookChain>>) {
    let _ = ACTIVATION_HOOK_CONTEXT.try_with(|context| {
        if context.session == session {
            *context
                .hooks
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = hooks;
            context
                .generation
                .set(NEXT_GENERATION.fetch_add(1, Ordering::Relaxed));
        }
    });
}
