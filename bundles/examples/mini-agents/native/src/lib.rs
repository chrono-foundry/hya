//! `example/mini-agents`: a minimal replacement for `hya/multi-agent`'s
//! `task` tool and child session, built against `hya-runtime-abi` alone.
//! Installed, it runs under `hya --bare` (which disables `hya/multi-agent`),
//! so a first-party bundle needs no path into the core that this one lacks.

use std::sync::Arc;

use async_trait::async_trait;
use hya_runtime_abi::hya_proto::{AgentName, ToolSchema};
use hya_runtime_abi::hya_tool::tool::obj_schema;
use hya_runtime_abi::hya_tool::{Action, Resource, Tool, ToolCtx, ToolError};
use hya_runtime_abi::{HostRuntime, TurnSpawnRequest};
use serde::Deserialize;
use serde_json::{Value, json};

/// Agent a child runs when the call names none.
pub const DEFAULT_AGENT: &str = "hya-bare";

/// `task`: run `prompt` as the first turn of a new child session of the
/// calling session and return the child's final text.
pub struct TaskTool {
    runtime: Arc<dyn HostRuntime>,
}

impl TaskTool {
    /// The tool over the host `runtime` it was registered with.
    #[must_use]
    pub fn new(runtime: Arc<dyn HostRuntime>) -> Self {
        Self { runtime }
    }
}

/// The model-facing schema; `tools/task.json` declares the same parameters.
fn task_schema() -> ToolSchema {
    obj_schema(
        "task",
        "Run one child agent on a task in a new child session and return its final answer.",
        json!({
            "description": {"type": "string", "description": "Short 3-5 word description of the task"},
            "prompt": {"type": "string", "description": "Task instructions for the child agent"},
            "agent": {"type": "string", "description": "Agent id to run (defaults to hya-bare)"}
        }),
        &["description", "prompt"],
    )
}

#[derive(Deserialize)]
struct TaskInput {
    description: String,
    prompt: String,
    agent: Option<String>,
}

#[async_trait]
impl Tool for TaskTool {
    fn name(&self) -> &str {
        "task"
    }

    fn schema(&self) -> ToolSchema {
        task_schema()
    }

    async fn execute(&self, ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
        let input: TaskInput =
            serde_json::from_value(input).map_err(|e| ToolError::Input(e.to_string()))?;
        let session = ctx
            .session
            .ok_or_else(|| ToolError::Input("task runs only inside a session".into()))?;
        let agent = AgentName::new(input.agent.as_deref().unwrap_or(DEFAULT_AGENT));
        ctx.permission
            .assert(Action::Task, Resource::Agent(agent.as_str().to_owned()))
            .await?;
        let host_error = |error: hya_runtime_abi::HostError| ToolError::Other(error.to_string());
        let projection = self
            .runtime
            .session_store()
            .read_projection(session)
            .await
            .map_err(host_error)?;
        let caller = projection
            .session
            .agent
            .clone()
            .ok_or_else(|| ToolError::Other("the calling session has no agent".into()))?;
        self.runtime
            .catalog_reader()
            .authorize_agent_run(session, &caller, &agent)
            .await
            .map_err(host_error)?;
        let outcome = self
            .runtime
            .turn_runner()
            .spawn_session_and_run(
                TurnSpawnRequest {
                    parent: Some(session),
                    agent,
                    model: None,
                    workdir: None,
                    title: Some(input.description),
                    prompt: input.prompt,
                    metadata: None,
                },
                ctx.cancel.clone(),
            )
            .await
            .map_err(host_error)?;
        Ok(json!({
            "child_session_id": outcome.session.to_string(),
            "output_text": outcome.output_text,
            "error": outcome.error,
        }))
    }
}

hya_runtime_abi::export_native_bundle_v2!(|ctx, out| {
    out.tools
        .push(Arc::new(TaskTool::new(Arc::clone(ctx.runtime()))) as Arc<dyn Tool>);
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_matches_the_declared_descriptor() -> Result<(), serde_json::Error> {
        let descriptor: Value = serde_json::from_str(include_str!("../../tools/task.json"))?;
        let schema = task_schema();
        assert_eq!(descriptor["name"], schema.name.as_str());
        assert_eq!(descriptor["description"], schema.description.as_str());
        assert_eq!(descriptor["parameters"], schema.input_schema);
        Ok(())
    }
}
