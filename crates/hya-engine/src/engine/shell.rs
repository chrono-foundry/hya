//! The user's own tool calls (`!cmd` runs `bash`). Each is a turn on the one
//! turn path: its one round carries the user's call instead of a model
//! stream, and the call runs through the turn's tool gate.

use hya_proto::{FinishReason, MessageId, SessionId, ToolCallId, ToolName};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::turn::{TurnActivation, TurnRequestContext, UserCall};
use super::{AgentSpec, SessionEngine};
use crate::error::CoreError;

mod admission;

impl SessionEngine {
    /// Run `command` with `bash` as the user's own call
    /// ([`Self::run_user_tool_call`]).
    ///
    /// # Errors
    /// As [`Self::run_user_tool_call`].
    pub async fn run_shell(
        &self,
        session: SessionId,
        agent: &AgentSpec,
        command: String,
        cancel: CancellationToken,
    ) -> Result<(MessageId, FinishReason), CoreError> {
        self.run_user_tool_call(
            session,
            agent,
            ToolName::new("bash"),
            json!({ "command": command }),
            cancel,
        )
        .await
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
