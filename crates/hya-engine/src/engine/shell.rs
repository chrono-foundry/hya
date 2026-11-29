//! The user's own tool calls. Each is a turn on the one turn path: its one
//! round carries the user's call instead of a model stream, and the call runs
//! through the turn's tool gate. A `/v2` shell turn (`!cmd`) reaches it only
//! through the bundle that claims the `!` command on `command.execute.before`.

use hya_proto::{FinishReason, MessageId, SessionId, ToolCallId, ToolName};
use hya_runtime_abi::{HostError, SHELL_COMMAND};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::turn::{TurnActivation, TurnRequestContext, UserCall};
use super::{AgentSpec, SessionEngine};
use crate::error::CoreError;
use crate::hooks::{NativeCommandBeforeInput, NativeCommandBeforeOutcome};

mod admission;

impl SessionEngine {
    /// Offer `command` to `command.execute.before` as the
    /// [`SHELL_COMMAND`]; the hook that claims it runs the shell turn
    /// (`hya/direct-shell` maps it to the user's own `bash` call). Returns
    /// the turn's assistant message.
    ///
    /// # Errors
    /// [`CoreError::Invalid`] when no hook claims the command or the claiming
    /// hook ran no turn; [`CoreError::TurnAlreadyActive`] when the session
    /// has an active turn; the claimed turn's failure otherwise.
    pub async fn run_shell(
        &self,
        session: SessionId,
        command: String,
    ) -> Result<MessageId, CoreError> {
        self.ensure_external_turn_allowed(session).await?;
        let (binding, stable_id) = self.admission_binding(session).await?;
        let input = NativeCommandBeforeInput {
            session,
            command: SHELL_COMMAND.to_string(),
            arguments: command.clone(),
            text: command,
        };
        let turn = match self
            .command_execute_before(&binding, &stable_id, input)
            .await
        {
            NativeCommandBeforeOutcome::Handled { turn } => turn,
            NativeCommandBeforeOutcome::Continue { .. } => {
                return Err(CoreError::Invalid(
                    "no enabled bundle runs `!` shell commands; enable `hya/direct-shell`".into(),
                ));
            }
        };
        let outcome = turn.map_err(|error| match error {
            HostError::Conflict(_) => CoreError::TurnAlreadyActive { session },
            HostError::Cancelled => CoreError::Cancelled,
            HostError::InvalidInput(message) => CoreError::Invalid(message),
            other => CoreError::bundle(other),
        })?;
        outcome
            .message_id
            .ok_or_else(|| CoreError::Invalid("the `!` command's hook ran no turn".into()))
    }

    /// Run one call of `tool` the user issued themself as a turn of
    /// `session`, refused while the session has an active turn. The turn
    /// admits the note "The following tool was executed by the user"; its one
    /// round carries the call. The user's approval is their own: an ask about
    /// the command or tool allows once, while Deny rules, a
    /// `tool.execute.before` veto, and an outside directory's ask still
    /// apply. Returns the turn's assistant message and finish, `Error` when
    /// the call failed.
    ///
    /// # Errors
    /// [`CoreError::TurnAlreadyActive`] when the session already has an
    /// active turn; store, hook, and turn failures otherwise.
    pub async fn run_user_tool_call(
        &self,
        session: SessionId,
        agent: &AgentSpec,
        tool: ToolName,
        input: Value,
        cancel: CancellationToken,
    ) -> Result<(MessageId, FinishReason), CoreError> {
        self.ensure_external_turn_allowed(session).await?;
        let lease = self.try_begin_turn(session)?;
        let message = MessageId::new();
        lease.set_message(message, false);
        let note = self.admit_shell_user_message(session).await?;
        let request = TurnRequestContext::new(cancel, &[], None, None, None)
            .with_lease(lease)
            .with_admitted_prompt(Some(note))
            .with_user_call(UserCall {
                message,
                call: ToolCallId::new(),
                name: tool,
                input,
            });
        let finish = self
            .run_turn_with_external_dirs_and_claim(session, agent, TurnActivation::Root, request)
            .await?;
        Ok((message, finish))
    }
}
