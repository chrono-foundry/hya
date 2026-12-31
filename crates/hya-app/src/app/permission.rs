//! Headless permission helper for non-interactive backend modes.

use crate::permission::AskRequest;
use crate::tool::Decision;

/// Decline every request, after telling `declined` about it.
pub fn spawn_reject_responder(
    mut asks: tokio::sync::mpsc::UnboundedReceiver<AskRequest>,
    mut declined: impl FnMut(&AskRequest) + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    crate::app::tasks::spawn_service("reject_responder", async move {
        while let Some(req) = asks.recv().await {
            declined(&req);
            let _ = req.reply.send(Decision::Reject { feedback: None });
        }
    })
}
