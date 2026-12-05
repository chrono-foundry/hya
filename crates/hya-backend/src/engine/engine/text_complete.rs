use hya_native_v3_wire::domain::{MessageId, PartId, SessionId};

use super::SessionEngine;
use crate::core_kernel::kernel::round::CompleteText;
use crate::engine::hooks::NativeTextCompleteInput;
use futures::future::BoxFuture;

/// The `text.complete` hook, applied by the kernel round to each text part.
impl CompleteText for SessionEngine {
    fn complete<'a>(
        &'a self,
        session: SessionId,
        message: MessageId,
        part: PartId,
        text: String,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let hooks = self.active_hook_dispatcher(session)?;
            let original = text.clone();
            let text = hooks
                .text_complete(NativeTextCompleteInput {
                    session,
                    message,
                    part,
                    text,
                })
                .await;
            (text != original).then_some(text)
        })
    }
}
