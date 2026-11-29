//! `hya/direct-shell`: the `!` command, over Lockstep Native ABI v2.
//!
//! A `/v2` shell turn reaches `command.execute.before` as the command
//! [`SHELL_COMMAND`] whose text is the user's command line. [`DirectShellHook`]
//! claims it declaratively with [`NativeCommandBeforeOutcome::ExecuteUserTool`],
//! instructing the host engine to run the text as the user's own `bash` call
//! bound strictly to that inbound `/v2` shell request. Without this bundle the
//! host has no runner for `!` and refuses shell turns.

use std::sync::Arc;

use async_trait::async_trait;
use hya_runtime_abi::{
    HookPoint, HostError, NativeCommandBeforeInput, NativeCommandBeforeOutcome, NativeHook,
    SHELL_COMMAND,
};
use serde_json::json;

/// Claims [`SHELL_COMMAND`] declaratively as a user `bash` tool call.
#[derive(Debug, Default)]
pub struct DirectShellHook;

impl DirectShellHook {
    /// Create a direct-shell command hook.
    #[must_use]
    pub const fn new() -> Self {
        Self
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
        Ok(claim(input))
    }
}

/// Claim `input` as a declarative `bash` call when `input.command` is `!`;
/// pass any other command through unchanged.
fn claim(input: NativeCommandBeforeInput) -> NativeCommandBeforeOutcome {
    if input.command != SHELL_COMMAND {
        return NativeCommandBeforeOutcome::Continue { text: input.text };
    }
    NativeCommandBeforeOutcome::ExecuteUserTool {
        tool: "bash".into(),
        input: json!({ "command": input.text }),
    }
}

hya_runtime_abi::export_native_bundle_v2!(|out| {
    out.hooks.push(Arc::new(DirectShellHook::new()));
});

#[cfg(test)]
mod tests {
    use hya_proto::SessionId;

    use super::*;

    fn input(session: SessionId, command: &str, text: &str) -> NativeCommandBeforeInput {
        NativeCommandBeforeInput {
            session,
            command: command.into(),
            arguments: "unused".into(),
            text: text.into(),
        }
    }

    #[test]
    fn claims_bang_declaratively_as_bash_and_passes_other_commands() {
        let session = SessionId::new();

        let review = claim(input(session, "review", "Review the diff"));
        assert_eq!(
            review,
            NativeCommandBeforeOutcome::Continue {
                text: "Review the diff".into()
            }
        );

        // The text, possibly rewritten by an earlier hook, is returned as the
        // declarative `bash` input for the host to execute under user approval.
        let shell = claim(input(session, SHELL_COMMAND, "git status"));
        assert_eq!(
            shell,
            NativeCommandBeforeOutcome::ExecuteUserTool {
                tool: "bash".into(),
                input: json!({ "command": "git status" }),
            }
        );
    }
}
