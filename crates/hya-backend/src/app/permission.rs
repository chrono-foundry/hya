//! Headless permission helpers for non-interactive backend modes.

use crate::tool::{AskRequest, Decision};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Drain permission asks and reject each with no feedback (headless default).
///
/// Used when no TUI or user is present to answer; every ask becomes
/// [`Decision::Reject`]. Returns the spawned task handle.
pub(crate) fn spawn_reject_responder(
    mut asks: mpsc::UnboundedReceiver<AskRequest>,
) -> JoinHandle<()> {
    // The caller owns the responder through the handle: it lives until the
    // permission plane closes `asks`, so no runtime task set joins it.
    crate::app::runtime::spawn_service("reject_responder", async move {
        while let Some(req) = asks.recv().await {
            let _ = req.reply.send(Decision::Reject { feedback: None });
        }
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::tool::{
        Invocation, InvocationPolicy, PermissionModel, PermissionPlane, PermissionRules,
    };
    #[tokio::test]
    async fn headless_responder_rejects_native_asks() {
        let (plane, asks) = PermissionPlane::new_with_policy(
            PermissionRules::default(),
            InvocationPolicy::default().with_model(PermissionModel::Default),
        );
        let _responder = spawn_reject_responder(asks);

        assert!(
            plane
                .authorize(&Invocation::tool("write", crate::tool::Mode::Ask))
                .await
                .is_err()
        );
    }
}
