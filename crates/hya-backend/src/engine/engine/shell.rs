//! The user's own tool calls (`!cmd`).
//!
//! A `/v2` shell turn (`!cmd`) offers [`SHELL_COMMAND`] to
//! `command.execute.before`. When a hook (such as `hya/direct-shell`) claims it
//! declaratively with [`NativeCommandBeforeOutcome::ExecuteUserTool`], the host
//! engine itself executes that single user-issued tool call bound strictly to
//! the inbound shell turn. Native bundles cannot invoke `approving_own_call()`
//! outside an inbound user `!` turn.

use std::sync::{Arc, Mutex};

use hya_native_v3_wire::domain::{
    AgentName, FinishReason, MessageId, SessionId, ToolCallId, ToolName,
};
use hya_tool::host_runtime::SHELL_COMMAND;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::turn::{TurnActivation, TurnRequestContext, UserCall};
use super::{AgentSpec, SessionEngine, TurnLease};
use crate::core::error::CoreError;
use crate::engine::hooks::{NativeCommandBeforeInput, NativeCommandBeforeOutcome};

mod admission;

/// A user-issued tool call declaratively claimed by a `command.execute.before`
/// hook for [`SHELL_COMMAND`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimedUserTool {
    /// Canonical tool name to invoke (e.g. `"bash"`).
    pub tool: ToolName,
    /// Tool input JSON payload.
    pub input: Value,
}

/// Exact terminal outcome of an executed shell/user-tool turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellTurnOutcome {
    /// Assistant message id produced by the shell turn.
    pub message: MessageId,
    /// Terminal finish reason (`Stop`, `Error`, or `Cancelled`).
    pub finish: FinishReason,
    /// Diagnostic error message when the call failed, was denied, or was vetoed.
    pub error: Option<String>,
}

impl SessionEngine {
    /// Offer `command` to `command.execute.before` as [`SHELL_COMMAND`] without
    /// mutating session state.
    ///
    /// Call this before persisting model changes or unarchiving a session so an
    /// unclaimed `!` (e.g. when `hya/direct-shell` is disabled) leaves the
    /// session untouched.
    ///
    /// # Errors
    /// [`CoreError::Invalid`] when no hook claims `!` or the hook returned an
    /// empty tool name; store/admission failures otherwise.
    pub(crate) async fn claim_shell_command(
        &self,
        session: SessionId,
        command: String,
    ) -> Result<ClaimedUserTool, CoreError> {
        self.ensure_external_turn_allowed(session).await?;
        let (binding, stable_id) = self.admission_binding(session).await?;
        let input = NativeCommandBeforeInput {
            session,
            command: SHELL_COMMAND.to_string(),
            arguments: command.clone(),
            text: command,
        };
        match self
            .command_execute_before(&binding, &stable_id, input)
            .await
        {
            NativeCommandBeforeOutcome::ExecuteUserTool { tool, input } => {
                if tool.trim().is_empty() {
                    return Err(CoreError::Invalid(
                        "the `!` command's hook returned an empty tool name".into(),
                    ));
                }
                Ok(ClaimedUserTool {
                    tool: ToolName::new(tool),
                    input,
                })
            }
            NativeCommandBeforeOutcome::Continue { .. } => Err(CoreError::Invalid(
                "no enabled bundle runs `!` shell commands; enable `hya/direct-shell`".into(),
            )),
        }
    }

    /// Execute a previously claimed [`ClaimedUserTool`] as the user's own tool
    /// call on `session`, under `message` and `cancel`.
    ///
    /// If `lease` is `None`, atomically acquires an idle turn lease (refusing
    /// with [`CoreError::TurnAlreadyActive`] when the session is busy).
    /// `approving_own_call()` is granted strictly inside this host path.
    ///
    /// # Errors
    /// [`CoreError::TurnAlreadyActive`] when the session already has an active
    /// turn; store, hook, and turn failures otherwise.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_claimed_shell(
        &self,
        session: SessionId,
        message: MessageId,
        agent: &AgentSpec,
        agent_override: Option<AgentName>,
        claimed: ClaimedUserTool,
        cancel: CancellationToken,
        lease: Option<TurnLease>,
    ) -> Result<ShellTurnOutcome, CoreError> {
        self.ensure_external_turn_allowed(session).await?;
        let lease = match lease {
            Some(lease) => lease,
            None => self.try_begin_session_turn(session).await?,
        };
        lease.set_message(message, false);
        if cancel.is_cancelled() {
            return Ok(ShellTurnOutcome {
                message,
                finish: FinishReason::Cancelled,
                error: None,
            });
        }
        let note = self.admit_shell_user_message(session).await?;
        let error_slot = Arc::new(Mutex::new(None));
        let request = TurnRequestContext::new(cancel, &[], None, None, None)
            .with_lease(lease)
            .with_admitted_prompt(Some(note))
            .with_user_call(UserCall {
                message,
                call: ToolCallId::new(),
                name: claimed.tool,
                input: claimed.input,
                agent_override,
                error: Arc::clone(&error_slot),
            });
        let finish = self
            .run_turn_with_external_dirs_and_claim(session, agent, TurnActivation::Root, request)
            .await?;
        let error = error_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        Ok(ShellTurnOutcome {
            message,
            finish,
            error,
        })
    }

    /// Claim `command` through `command.execute.before` for [`SHELL_COMMAND`]
    /// and execute it as the user's own tool call on `session`.
    ///
    /// # Errors
    /// [`CoreError::Invalid`] when no hook claims `!`;
    /// [`CoreError::TurnAlreadyActive`] when the session has an active turn;
    /// store, hook, and turn failures otherwise.
    pub async fn run_shell(
        &self,
        session: SessionId,
        agent: &AgentSpec,
        command: String,
        cancel: CancellationToken,
    ) -> Result<ShellTurnOutcome, CoreError> {
        let lease = self.try_begin_session_turn(session).await?;
        self.prepare_turn_runtime(&lease).await?;
        let claimed = self.claim_shell_command(session, command).await?;
        self.run_claimed_shell(
            session,
            MessageId::new(),
            agent,
            None,
            claimed,
            cancel,
            Some(lease),
        )
        .await
    }
}
