//! `hya/direct-shell`: the `!` command, over Lockstep Native ABI v2.
//!
//! A `/v2` shell turn reaches `command.execute.before` as the command
//! [`SHELL_COMMAND`] whose text is the user's command line. [`DirectShellHook`]
//! claims it and runs the text as the user's own `bash` call through
//! `HostTurnRunner::run_user_tool_call`, a turn on the host's one turn path.
//! Without this bundle the host has no runner for `!` and refuses shell turns.

use std::sync::Arc;

use async_trait::async_trait;
use hya_runtime_abi::{
    HookPoint, HostError, HostRuntime, HostTurnRunner, NativeCommandBeforeInput,
    NativeCommandBeforeOutcome, NativeHook, SHELL_COMMAND,
};
use serde_json::json;

/// Claims [`SHELL_COMMAND`] and runs it as the user's `bash` call.
pub struct DirectShellHook {
    runtime: Arc<dyn HostRuntime>,
}

impl DirectShellHook {
    /// A hook running shell commands through `runtime`'s turn runner.
    #[must_use]
    pub fn new(runtime: Arc<dyn HostRuntime>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl NativeHook for DirectShellHook {
    fn id(&self) -> &str {
        "direct-shell"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::CommandExecuteBefore]
    }

    async fn command_execute_before(
        &self,
        input: NativeCommandBeforeInput,
    ) -> Result<NativeCommandBeforeOutcome, HostError> {
        Ok(claim(self.runtime.turn_runner(), input).await)
    }
}

/// Run `input.text` as `bash` when `input` is the `!` command; pass any other
/// command through unchanged.
async fn claim(
    turns: &dyn HostTurnRunner,
    input: NativeCommandBeforeInput,
) -> NativeCommandBeforeOutcome {
    if input.command != SHELL_COMMAND {
        return NativeCommandBeforeOutcome::Continue { text: input.text };
    }
    NativeCommandBeforeOutcome::Handled {
        turn: turns
            .run_user_tool_call(
                input.session,
                "bash".into(),
                json!({ "command": input.text }),
            )
            .await,
    }
}

hya_runtime_abi::export_native_bundle_v2!(|ctx, out| {
    out.hooks
        .push(Arc::new(DirectShellHook::new(Arc::clone(ctx.runtime()))));
});

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Mutex;

    use hya_proto::{FinishReason, MessageId, SessionId};
    use hya_runtime_abi::{TurnOutcome, TurnSpawnRequest, TurnStartRequest, TurnStatus};
    use serde_json::Value;
    use tokio_util::sync::CancellationToken;

    use super::*;

    /// Records the user tool calls it is asked to run.
    #[derive(Default)]
    struct Turns(Mutex<Vec<(SessionId, String, Value)>>);

    #[async_trait]
    impl HostTurnRunner for Turns {
        async fn spawn_session(&self, _: TurnSpawnRequest) -> Result<SessionId, HostError> {
            unreachable!()
        }
        async fn run_turn(
            &self,
            _: TurnStartRequest,
            _: CancellationToken,
        ) -> Result<TurnOutcome, HostError> {
            unreachable!()
        }
        async fn run_user_tool_call(
            &self,
            session: SessionId,
            tool: String,
            input: Value,
        ) -> Result<TurnOutcome, HostError> {
            self.0.lock().unwrap().push((session, tool, input));
            Ok(TurnOutcome {
                session,
                message_id: Some(MessageId::new()),
                finish_reason: Some(FinishReason::Stop),
                output_text: String::new(),
                error: None,
                route_outcomes: Vec::new(),
            })
        }
        async fn spawn_session_and_run(
            &self,
            _: TurnSpawnRequest,
            _: CancellationToken,
        ) -> Result<TurnOutcome, HostError> {
            unreachable!()
        }
        async fn steer_turn(&self, _: SessionId, _: String) -> Result<(), HostError> {
            unreachable!()
        }
        async fn cancel_turn(&self, _: SessionId, _: Option<String>) -> Result<bool, HostError> {
            unreachable!()
        }
        async fn turn_status(&self, _: SessionId) -> Result<TurnStatus, HostError> {
            unreachable!()
        }
    }

    fn input(session: SessionId, command: &str, text: &str) -> NativeCommandBeforeInput {
        NativeCommandBeforeInput {
            session,
            command: command.into(),
            arguments: "unused".into(),
            text: text.into(),
        }
    }

    #[tokio::test]
    async fn claims_bang_as_bash_on_its_text_and_passes_other_commands() {
        let turns = Turns::default();
        let session = SessionId::new();

        let review = claim(&turns, input(session, "review", "Review the diff")).await;
        assert_eq!(
            review,
            NativeCommandBeforeOutcome::Continue {
                text: "Review the diff".into()
            }
        );
        assert!(turns.0.lock().unwrap().is_empty());

        // The text, possibly rewritten by an earlier hook, is what runs.
        let shell = claim(&turns, input(session, SHELL_COMMAND, "git status")).await;
        let NativeCommandBeforeOutcome::Handled { turn: Ok(outcome) } = shell else {
            panic!("`!` is claimed: {shell:?}");
        };
        assert_eq!(outcome.session, session);
        assert_eq!(
            *turns.0.lock().unwrap(),
            vec![(
                session,
                "bash".to_string(),
                json!({ "command": "git status" })
            )]
        );
    }
}
