use crate::tool::ResolvedTool;
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::MemberId;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::core_kernel::CoreError;
use crate::engine::hooks::HookEntry;

/// Scheduling lifecycle for a harness sidecar activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidecarLifecycle {
    /// One-shot sidecar for a single member turn.
    Transient,
    /// Long-lived sidecar kept across a fenced session's turns.
    Persistent,
}

/// Opaque sidecar activation metadata bound to one member turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidecarStart {
    /// Opaque activation id for this start.
    pub activation_id: String,
    /// One-shot or kept across turns.
    pub lifecycle: SidecarLifecycle,
}

impl SidecarStart {
    pub(crate) fn transient() -> Self {
        Self {
            activation_id: format!("activation-{}", MemberId::new()),
            lifecycle: SidecarLifecycle::Transient,
        }
    }

    pub(crate) fn persistent() -> Self {
        Self {
            activation_id: format!("activation-{}", MemberId::new()),
            lifecycle: SidecarLifecycle::Persistent,
        }
    }
}

/// A started sidecar's readiness acknowledgment.
pub trait SidecarHandle: Send {
    /// Wait until the sidecar is ready to serve tools/hooks.
    fn ready<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>>;

    /// Gracefully shut down the sidecar.
    fn shutdown<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>>;

    /// Whether the sidecar is still healthy. A fired loss token is unhealthy,
    /// including between turns before the idle-loss branch has observed it.
    fn is_healthy(&self) -> bool {
        self.loss_token().is_none_or(|token| !token.is_cancelled())
    }

    /// Optional token cancelled when the sidecar is lost.
    fn loss_token(&self) -> Option<CancellationToken> {
        None
    }

    /// Force terminate (defaults to shutdown).
    fn terminate<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move { self.shutdown().await })
    }

    /// Tools contributed by this sidecar activation.
    fn tool_bindings(&self) -> Arc<[ResolvedTool]> {
        Arc::from([])
    }

    /// Optional hook source bound to this sidecar.
    fn hook_dispatcher(&self) -> Option<HookEntry> {
        None
    }
}

/// Request-scoped factory for a sidecar already bound by the application.
pub trait BoundSidecarFactory: Send + Sync {
    /// Start a sidecar with the given lifecycle metadata.
    fn start<'a>(
        &'a self,
        start: SidecarStart,
    ) -> BoxFuture<'a, Result<Box<dyn SidecarHandle>, CoreError>>;
}

/// Application-owned resolver for a sidecar already bound to one turn snapshot.
///
/// Core receives only the captured binding and stable agent name. Materialization
/// and process ownership remain behind the opaque [`BoundSidecarFactory`].
pub trait SidecarEnvironment: Send + Sync {
    /// Resolve a bound factory for `stable_id` under `binding`, if any.
    fn factory_for(
        &self,
        binding: &crate::engine::TurnBinding,
        stable_id: &str,
    ) -> Result<Option<Arc<dyn BoundSidecarFactory>>, CoreError>;
}
