//! Native Code Mode runs JavaScript with access to the caller's tool view.

mod agent;
mod check;
mod erase;
mod input;
mod judge;
mod search;
mod store;
mod trace;
mod vm;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{ToolName, ToolSchema};
use hya_tool::{Tool, ToolCtx, ToolError};
use input::{Input, Options};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use trace::{Report, RunLog};

pub use judge::{
    JudgeConfig, JudgeSource, JudgeTransport, load_legacy_judge_yaml, parse_judge_yaml_str,
};

/// Registered tool name for native Code Mode.
pub const TOOL_NAME: &str = "code-mode__run";

/// Filesystem, capability, and VM settings for Code Mode.
#[derive(Clone)]
pub struct CodeModeConfig {
    /// Directory containing the stored scripts and per-call traces.
    pub config_dir: PathBuf,
    /// Advertise and expose the child agent helpers.
    pub agent_run: bool,
    /// Judge settings for `models.classify`.
    pub judge: JudgeSource,
    /// QuickJS heap limit in bytes. Defaults to 128 MiB.
    pub memory_limit_bytes: usize,
    /// QuickJS stack limit in bytes. Defaults to 1 MiB.
    pub max_stack_bytes: usize,
}

impl Default for CodeModeConfig {
    fn default() -> Self {
        Self {
            config_dir: PathBuf::from("."),
            agent_run: false,
            judge: None,
            memory_limit_bytes: 128 * 1024 * 1024,
            max_stack_bytes: 1024 * 1024,
        }
    }
}

/// Run JavaScript against the tools and optional child agents of the caller.
#[derive(Clone)]
pub struct CodeModeTool {
    config: CodeModeConfig,
    transport: Arc<dyn JudgeTransport>,
    scripts: Arc<Mutex<()>>,
}

impl CodeModeTool {
    /// Create a Code Mode tool with the default Jev HTTP transport.
    pub fn new(config: CodeModeConfig) -> Self {
        Self {
            config,
            transport: Arc::new(judge::HttpTransport::default()),
            scripts: Arc::new(Mutex::new(())),
        }
    }

    /// Use a custom Jev transport, for example to run offline.
    pub fn with_judge_transport(mut self, transport: Arc<dyn JudgeTransport>) -> Self {
        self.transport = transport;
        self
    }

    fn lock_scripts(&self) -> Result<MutexGuard<'_, ()>, ToolError> {
        self.scripts
            .lock()
            .map_err(|error| ToolError::Other(error.to_string()))
    }

    fn call(
        &self,
        ctx: ToolCtx,
        input: Input,
        cancel: CancellationToken,
    ) -> Result<Value, ToolError> {
        let directory = std::path::absolute(&self.config.config_dir)?;
        let scripts = directory.join("scripts");
        let (script, args, stored, save_as) = match input {
            Input::List => {
                let _lock = self.lock_scripts()?;
                return Ok(Value::String(store::list(&scripts)?));
            }
            Input::Show(name) => {
                let _lock = self.lock_scripts()?;
                let (script, metadata) = store::load(&scripts, &name)?;
                return Ok(Value::String(serde_json::to_string(
                    &json!({"script":script, "metadata":metadata}),
                )?));
            }
            Input::Run { name, args } => {
                let _lock = self.lock_scripts()?;
                let (script, _) = store::load(&scripts, &name)?;
                (script, args, Some(name), None)
            }
            Input::Inline {
                script,
                args,
                save_as,
            } => (script, args, None, save_as),
        };
        let mut report = Report {
            script: &script,
            args: &args,
            stored: stored.as_deref(),
            save_as: save_as.as_deref(),
            options: Options::default(),
            failure: None,
            started: Instant::now(),
        };
        let (failure, log) = match Options::parse(&script) {
            Ok(options) => {
                report.options = options;
                self.run_script(&ctx, &script, &args, options, &cancel)
            }
            Err(error) => (Some(error), RunLog::default()),
        };
        report.failure = failure.as_deref();
        let overloaded = log.overloaded;
        let output = report.write(&trace_path(&directory, &ctx), log);
        if let Some(name) = stored.as_deref().or(save_as.as_deref()) {
            let _lock = self.lock_scripts()?;
            store::record(
                &scripts,
                name,
                save_as.as_ref().map(|_| script.as_str()),
                failure.as_deref(),
            )?;
        }
        let output = output?;
        if cancel.is_cancelled() {
            Err(ToolError::Cancelled)
        } else if failure.is_some() && overloaded {
            Err(ToolError::Overloaded(output))
        } else if failure.is_some() {
            Err(ToolError::Other(output))
        } else {
            Ok(Value::String(output))
        }
    }

    fn run_script(
        &self,
        ctx: &ToolCtx,
        script: &str,
        args: &Value,
        options: Options,
        cancel: &CancellationToken,
    ) -> (Option<String>, RunLog) {
        let deadline = vm::Deadline::new(cancel.clone(), options.timeout_ms);
        match check::check(script, || ctx.nested.list(), self.config.agent_run) {
            Ok(checked) => {
                let (result, log) = vm::execute(
                    &checked.javascript,
                    args,
                    &checked.schemas,
                    self,
                    &ctx.nested,
                    deadline,
                );
                (result.err(), log)
            }
            Err(diagnostics) => (Some(check::render(script, &diagnostics)), RunLog::default()),
        }
    }
}

/// Register the built-in code-mode tool with outer call effects.
pub fn register(
    registry: &hya_tool::ToolRegistry,
    tool: Arc<dyn Tool>,
) -> Result<(), hya_tool::DuplicateName> {
    registry.register_resolved(
        hya_tool::ResolvedTool::new(tool, hya_tool::ToolPermission::Tool)
            .with_effects(Arc::new(call_effects)),
        &[],
        None,
    )
}

/// Declare the outer call's effects. Scripts can dispatch nested tools or a
/// judge request and persist a trace, so the current runtime is exclusive.
fn call_effects(_: &Value, _: &Path) -> hya_tool::effects::ToolCallEffects {
    use hya_tool::effects::{EffectClass, Exclusivity, ToolCallEffects};

    ToolCallEffects::new(EffectClass::ProcessExec, Exclusivity::Exclusive)
}

impl Tool for CodeModeTool {
    fn name(&self) -> &str {
        TOOL_NAME
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new(TOOL_NAME),
            description: description(self.config.agent_run),
            input_schema: input::schema(),
            output_schema: None,
        }
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let input = Input::parse(&input)?;
            let ctx = ctx.clone();
            let tool = self.clone();
            let cancel = ctx.cancel.child_token();
            let _cancel_on_drop = cancel.clone().drop_guard();
            tokio::task::spawn_blocking(move || tool.call(ctx, input, cancel))
                .await
                .map_err(|error| ToolError::Other(format!("Code Mode worker: {error}")))?
        })
    }
}

fn trace_path(directory: &Path, ctx: &ToolCtx) -> PathBuf {
    let session = ctx
        .session
        .map_or_else(|| "no-session".into(), |id| id.to_string());
    let call = ctx.operation.source_tool_call_id().to_string();
    directory
        .join("traces")
        .join(trace::component(&session))
        .join(format!("{}.jsonl", trace::component(&call)))
}

fn description(agent_run: bool) -> String {
    let mut description = String::from("Run a TypeScript program that calls your other tools");
    if agent_run {
        description.push_str(" and can run child agents");
    }
    description.push_str(". Only what the program outputs comes back to you, so one call can run several tools, run them in parallel, branch on their results, and filter or combine them before you read them.\n\nInput is one of: `{script, args?, save_as?}` runs a program (`save_as` stores it under a name, also when it fails); `{run, args?}` runs a stored program with new `args`; `{list: true}` lists stored programs; `{show: name}` returns a stored program's source and last error so you can repair it.\n\n`script` is TypeScript, the body of an async function: top-level `await` and `return` work. Types are erased before it runs and are not checked; `enum`, `namespace`, decorators, and class modifiers such as `private` are refused. It has no file, network, import, or timer access; it reaches the outside only through these globals:\n\n- `args`: the `args` object of the call, or `{}`.\n- `await tools.<name>(args)` calls a tool with the arguments you would pass it directly and resolves to the tool's result value. A character of the tool name that cannot be part of a JavaScript identifier becomes `_`. File and shell tools resolve to an object such as `{title, output, metadata}` whose `output` is the text you would see when calling the tool directly. A failed or denied call rejects with an `Error` carrying the tool's error text; use `Promise.allSettled` to keep the results of the calls that succeed.\n- `ALL_TOOLS` is `[{name, description}]` for every tool the program can call. `searchTools(query, {limit?, namespace?})` returns the tools that fit a task as `[{name, description}]` with each description's first paragraph: tools named exactly in `query` first, then by relevance, 8 unless `limit` says otherwise; `namespace` keeps one MCP server's tools (`mcp__github` or `github`). `describeTool(name)` returns `{name, description, declaration}`, where `declaration` types the call as TypeScript, or `undefined`. `describeNamespace(name)` returns `{name, description?, instructions?, tools}` for the tools sharing a name prefix such as an MCP server's, with what the server says about using them, or `undefined`.\n");
    if agent_run {
        description.push_str("- `await agent({agent, prompt, description?, result?, model?, effort?, timeout_secs?})` (or `agents.run(...)`) starts one child agent you may run and waits for its report; it resolves to `{handle, session, status, report, result}`. `result` maps field names to descriptions: the child must end its report with a `RESULT: {...}` line holding those fields, which comes back parsed as `result` (or `null`). A child gets 600 seconds unless you pass `timeout_secs` (at most 1800). Start several with `Promise.all`.\n");
    }
    description.push_str("- `await models.classify({state, questions})` asks the configured judge model typed questions (`bool`, `choice`, `score`) about `state`; it rejects when no judge is configured.\n- `text(value)` adds an item to the output (a string as is, anything else as JSON); `return value` does the same. `console.log(...)` adds a line to a separate console block.\n- An optional first line sets limits: `// @options: {\"timeout_ms\": 1800000, \"max_output_chars\": 3000}` (at most 3000000 and 3600).\n\nOutput longer than `max_output_chars` keeps only its start and end, so select what you need inside the program: slice file text, filter matches, summarise command output. The result ends with one trace line per ");
    description.push_str(if agent_run {
        "tool, agent, or judge call"
    } else {
        "tool or judge call"
    });
    description.push_str(" (source line, call, arguments, outcome, time). Calls are real: calls made before an error are not undone. Before anything runs, the program is checked for syntax errors, unknown tools, missing required arguments, and unavailable globals; a program that fails the check makes no call, and the result names the line and column to fix.");
    description
}

#[cfg(test)]
mod tests;
