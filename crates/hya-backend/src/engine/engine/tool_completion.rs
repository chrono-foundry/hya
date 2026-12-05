//! Shared staging and after-hook lifecycle for model and nested tool calls.

use std::collections::hash_map::Entry;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, PoisonError};

use crate::tool::{ToolError, effects::EffectClass};
use hya_native_v3_wire::domain::{MessageId, SessionId, ToolCallId};
use serde_json::Value;
use tokio::sync::OwnedMutexGuard;
use tokio_util::sync::CancellationToken;

use super::SessionEngine;
use super::host_runtime::{ACTIVE_STAGED_CALL_KEY, StagedCallKey, StagedEvent, StagedEvents};
use crate::engine::hooks::{
    HookChain, NativeToolAfterInput, NativeToolBeforeInput, NativeToolBeforeOutcome,
    NativeToolResult, TurnHookGrants,
};

impl SessionEngine {
    pub(super) fn open_staged_events(
        &self,
        session: SessionId,
        call: ToolCallId,
    ) -> StagedEventsGuard<'_> {
        let key = (session, call);
        let mut events = self
            .staged_events
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Entry::Vacant(slot) = events.entry(key) else {
            unreachable!("tool call {call} already stages events");
        };
        slot.insert(Vec::new());
        StagedEventsGuard {
            events: &self.staged_events,
            key,
            taken: false,
        }
    }

    pub(super) async fn lock_tool_completion(
        &self,
        session: SessionId,
        cancel: &CancellationToken,
    ) -> Result<OwnedMutexGuard<()>, crate::core_kernel::CoreError> {
        let lock = Arc::clone(
            self.tool_completion
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(session)
                .or_default(),
        );
        // A completed tool can still record its outcome if the lock is free.
        match Arc::clone(&lock).try_lock_owned() {
            Ok(guard) => Ok(guard),
            Err(_) => {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(crate::core_kernel::CoreError::Cancelled),
                    guard = lock.lock_owned() => Ok(guard),
                }
            }
        }
    }
}

/// Drops staged events and callbacks when a call exits before committing.
pub(super) struct StagedEventsGuard<'a> {
    events: &'a StagedEvents,
    key: (SessionId, StagedCallKey),
    taken: bool,
}

impl StagedEventsGuard<'_> {
    pub(super) async fn scope<T>(&self, future: impl Future<Output = T>) -> T {
        ACTIVE_STAGED_CALL_KEY.scope(self.key, future).await
    }

    pub(super) fn take(mut self) -> Vec<StagedEvent> {
        self.taken = true;
        self.remove()
    }

    fn remove(&self) -> Vec<StagedEvent> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key)
            .unwrap_or_default()
    }
}

impl Drop for StagedEventsGuard<'_> {
    fn drop(&mut self) {
        if !self.taken {
            self.remove();
        }
    }
}

pub(super) struct ToolHookContext<'a> {
    pub(super) session: SessionId,
    pub(super) message: MessageId,
    pub(super) call: ToolCallId,
    pub(super) tool: &'a str,
    pub(super) effect: Option<EffectClass>,
}

impl ToolHookContext<'_> {
    pub(super) async fn apply_tool_execute_before_hooks(
        &self,
        hooks: &HookChain,
        input: Value,
        grants: &TurnHookGrants,
        workdir: &Path,
    ) -> Result<Value, String> {
        match hooks
            .dispatch_tool_before(
                NativeToolBeforeInput {
                    session: self.session,
                    message: self.message,
                    call: self.call,
                    tool: self.tool.to_owned(),
                    input,
                },
                self.effect,
                grants,
                workdir,
            )
            .await
        {
            NativeToolBeforeOutcome::Continue { input } => Ok(input),
            NativeToolBeforeOutcome::Veto { reason } => Err(reason),
        }
    }

    /// Return a hook replacement, preserving permission and overload errors.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn apply_tool_execute_after_hooks(
        &self,
        hooks: &HookChain,
        staged: Option<&StagedEventsGuard<'_>>,
        input: Value,
        result: &Result<Value, ToolError>,
        time_ms: u64,
        notices: bool,
        cancel: &CancellationToken,
    ) -> Option<Result<Value, ToolError>> {
        if matches!(result, Err(ToolError::Cancelled)) {
            return None;
        }
        let original = match result {
            Ok(output) => NativeToolResult::Ok {
                output: output.clone(),
                time_ms,
            },
            Err(error) => NativeToolResult::Err {
                message: error.to_string(),
            },
        };
        let dispatch = hooks.dispatch_tool_after(
            NativeToolAfterInput {
                session: self.session,
                message: self.message,
                call: self.call,
                tool: self.tool.to_owned(),
                input,
                result: original,
                notices,
            },
            self.effect,
        );
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => return None,
            next = async {
                match staged {
                    Some(staged) => staged.scope(dispatch).await,
                    None => dispatch.await,
                }
            } => next?,
        };
        if matches!(
            result,
            Err(ToolError::Permission(_) | ToolError::Overloaded(_))
        ) {
            return None;
        }
        Some(match next {
            NativeToolResult::Ok { output, .. } => Ok(output),
            NativeToolResult::Err { message } => Err(ToolError::Other(message)),
        })
    }
}
