#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::future::pending;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::{FutureExt, future::BoxFuture};
use hya_native_v3_wire::domain::SessionId;
use hya_tool::{
    NestedAgentRunOutcome, NestedAgentRunRequest, NestedToolPlane, NestedTools, PermissionPlane,
    PermissionRules, ToolOperation,
};
use secrecy::ExposeSecret;
use tempfile::TempDir;
use tokio::sync::{Notify, oneshot};

use super::*;
use crate::{check::Diagnostic, input::Options, trace::truncate};

fn schema(name: &str, keys: &[&str], required: &[&str], closed: bool) -> ToolSchema {
    let properties = keys
        .iter()
        .map(|&name| (name.to_owned(), json!({"type":"string"})))
        .collect::<serde_json::Map<_, _>>();
    let mut input_schema = json!({"type":"object", "properties":properties, "required":required});
    if closed {
        input_schema["additionalProperties"] = json!(false);
    }
    ToolSchema {
        name: ToolName::new(name),
        description: name.into(),
        input_schema,
        output_schema: None,
    }
}

fn echo_schemas() -> Vec<ToolSchema> {
    vec![
        schema("echo", &["value"], &["value"], true),
        schema("mcp__srv__read-file", &["path"], &["path"], false),
    ]
}

fn check_schemas() -> Vec<ToolSchema> {
    vec![
        schema("read", &["path", "offset", "limit"], &["path"], false),
        schema("bash", &["command", "timeout"], &["command"], true),
        schema("ext__check-file", &["path"], &["path"], false),
    ]
}

type AgentCall = dyn Fn(NestedAgentRunRequest) -> BoxFuture<'static, Result<NestedAgentRunOutcome, ToolError>>
    + Send
    + Sync;
type ToolCall = dyn Fn(String, Value) -> BoxFuture<'static, Result<Value, ToolError>> + Send + Sync;

struct Host {
    methods: Mutex<Vec<String>>,
    schemas: Vec<ToolSchema>,
    namespaces: Vec<hya_tool::ToolNamespace>,
    agent: Box<AgentCall>,
    call: Box<ToolCall>,
}

fn agent_outcome(handle: &str, session: &str, report: impl Into<String>) -> NestedAgentRunOutcome {
    NestedAgentRunOutcome {
        handle: handle.into(),
        session: session.into(),
        status: "done".into(),
        report: report.into(),
    }
}

impl Default for Host {
    fn default() -> Self {
        Self {
            methods: Mutex::default(),
            schemas: echo_schemas(),
            namespaces: Vec::new(),
            call: Box::new(|_, input| async move { Ok(json!({"echoed":input})) }.boxed()),
            agent: Box::new(|params| {
                async move {
                    Ok(agent_outcome(
                        &format!("h_{}", params.agent),
                        &format!("ses_{}", params.agent),
                        format!("ran {}: {}", params.agent, params.prompt),
                    ))
                }
                .boxed()
            }),
        }
    }
}

impl Host {
    fn methods(&self) -> Vec<String> {
        self.methods.lock().unwrap().clone()
    }
}

impl NestedTools for Host {
    fn list(&self) -> Vec<ToolSchema> {
        self.methods.lock().unwrap().push("tools.list".into());
        self.schemas.clone()
    }

    fn namespaces(&self) -> Vec<hya_tool::ToolNamespace> {
        self.namespaces.clone()
    }

    fn call<'a>(&'a self, name: &'a str, input: Value) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            self.methods.lock().unwrap().push(name.into());
            (self.call)(name.into(), input).await
        })
    }

    fn workspace_state<'a>(&'a self) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
        Box::pin(async move {
            self.methods.lock().unwrap().push("workspace.state".into());
            Ok(Some("rev-1".into()))
        })
    }

    fn run_agent<'a>(
        &'a self,
        params: NestedAgentRunRequest,
    ) -> BoxFuture<'a, Result<NestedAgentRunOutcome, ToolError>> {
        Box::pin(async move {
            self.methods.lock().unwrap().push("agent.run".into());
            (self.agent)(params).await
        })
    }
}

struct Fixture {
    dir: TempDir,
    host: Arc<Host>,
    tool: CodeModeTool,
    ctx: ToolCtx,
}

impl Fixture {
    fn new(agent_run: bool) -> Self {
        Self::with_host(agent_run, Host::default())
    }

    fn with_host(agent_run: bool, host: Host) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().to_owned();
        let tool = CodeModeTool::new(CodeModeConfig {
            config_dir: config_dir.clone(),
            agent_run,
            ..Default::default()
        });
        let mut ctx = ToolCtx::new(
            config_dir,
            PermissionPlane::new(PermissionRules::default()).0,
            CancellationToken::new(),
        );
        let host = Arc::new(host);
        ctx.nested = NestedToolPlane::new(host.clone());
        ctx.session = Some(SessionId::new());
        Self {
            dir,
            host,
            tool,
            ctx,
        }
    }

    fn judge(mut self, transport: impl JudgeTransport + 'static) -> Self {
        self.tool.config.judge = Some(Arc::new(|| Ok(Some(judge_config()))));
        self.tool = self.tool.with_judge_transport(Arc::new(transport));
        self
    }

    async fn input(&self, input: Value) -> Result<Value, ToolError> {
        self.tool.execute(&self.ctx, input).await
    }

    async fn script(&self, script: &str) -> Result<Value, ToolError> {
        self.input(json!({"script":script})).await
    }

    fn trace_file(&self) -> PathBuf {
        trace_path(self.dir.path(), &self.ctx)
    }

    fn records(&self) -> Vec<Value> {
        std::fs::read_to_string(self.trace_file())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn new_call(&mut self) {
        self.ctx.operation =
            ToolOperation::from_tool_call(hya_native_v3_wire::domain::ToolCallId::new());
    }
}

fn output(result: Result<Value, ToolError>) -> String {
    result.unwrap().as_str().unwrap().to_owned()
}

fn failure(result: Result<Value, ToolError>) -> String {
    match result.unwrap_err() {
        ToolError::Other(report) => report,
        error => panic!("expected script failure, got {error:?}"),
    }
}

fn contains(text: &str, expected: &str) {
    assert!(text.contains(expected), "expected {expected:?} in {text:?}");
}

fn judge_config() -> JudgeConfig {
    parse_judge_yaml_str("judge: {api_key: test-key}")
        .unwrap()
        .unwrap()
}

fn questions() -> Value {
    json!({
        "ready": {"type":"bool", "instructions":"Is the change ready?"},
        "kind": {"type":"choice", "instructions":"Next action?", "criteria":{"repair":"Needs fix","accept":"Ship it"}},
        "quality": {"type":"score", "instructions":"Quality score?", "criteria":["poor","good"]},
    })
}

fn jev_answers() -> Value {
    json!({
        "ready": {"type":"noul","noul":0.9},
        "kind": {"type":"choice","choice":"repair","probabilities":{"repair":0.97,"accept":0.03},"confidence":0.97},
        "quality": {"type":"score","score":1,"confidence":0.88},
    })
}

struct Transport<F>(F);

#[async_trait]
impl<F, Fut> JudgeTransport for Transport<F>
where
    F: Fn(JudgeConfig, Value, CancellationToken) -> Fut + Send + Sync,
    Fut: Future<Output = Result<(u16, String), String>> + Send,
{
    async fn post(
        &self,
        config: &JudgeConfig,
        body: Value,
        cancel: CancellationToken,
    ) -> Result<(u16, String), String> {
        (self.0)(config.clone(), body, cancel).await
    }
}

fn fake_judge() -> impl JudgeTransport {
    Transport(|_, _, _| async { Ok((200, json!({"answers":jev_answers()}).to_string())) })
}

// Options and truncation

#[test]
fn first_line_options_enforce_exact_limits() {
    assert_eq!(Options::default().timeout_ms, 1_800_000);
    assert_eq!(Options::parse("return 1;").unwrap(), Options::default());
    for (timeout_ms, max_output_chars) in [(3_000_000, 3600), (1, 1)] {
        let script = format!(
            "// @options: {}",
            json!({ "timeout_ms":timeout_ms, "max_output_chars":max_output_chars })
        );
        assert_eq!(
            Options::parse(&script).unwrap(),
            Options {
                timeout_ms,
                max_output_chars
            }
        );
    }
    for script in [
        "\n// @options: {}",
        "text(1);\n// @options: {}",
        "// @options: {}\n// @options: {}",
        r#"// @options: {"timeout_ms":3000001}"#,
        r#"// @options: {"max_output_chars":3601}"#,
        r#"// @options: {"timeout_ms":0}"#,
        r#"// @options: {"max_output_chars":-1}"#,
        r#"// @options: {"timeout_ms":1.5}"#,
        r#"// @options: {"timeout_ms":null}"#,
        r#"// @options: {"max_output_chars":null}"#,
        r#"// @options: {"other":1}"#,
        "// @options: []",
        "// @options: nope",
    ] {
        assert!(Options::parse(script).is_err(), "{script}");
    }
}

#[tokio::test]
async fn tiny_budgets_stay_bounded_including_zero_length_tails() {
    for size in 1..=80 {
        assert!(truncate(&"x".repeat(500), size).encode_utf16().count() <= size);
    }
    let cut = truncate(&format!("{}{}", "a".repeat(50), "b".repeat(50)), 40);
    assert!(cut.encode_utf16().count() <= 40);
    assert!(cut.starts_with('a') && cut.ends_with('b'));
    contains(&cut, "… [truncated] …");
    let fixture = Fixture::new(false);
    let report = output(
        fixture
            .script("// @options: {\"max_output_chars\":18}\nreturn 'x'.repeat(9000);")
            .await,
    );
    assert!(report.encode_utf16().count() < 4800);
    contains(
        fixture.records().last().unwrap()["output"]
            .as_str()
            .unwrap(),
        &"x".repeat(9000),
    );
}

// Script VM, host calls, and trace

#[tokio::test]
async fn only_specified_effects_and_standard_globals_are_available() {
    let fixture = Fixture::new(false);
    let report = output(
        fixture
            .script(
                r#"return {
        require: typeof require, process: typeof process, fetch: typeof fetch,
        Bun: typeof Bun, setTimeout: typeof setTimeout, setInterval: typeof setInterval,
        consoleWarn: typeof console.warn, Promise: typeof Promise, JSON: typeof JSON,
        ALL_TOOLS: typeof ALL_TOOLS, describeTool: typeof describeTool,
        agent: typeof agent, agents: typeof agents, args
    };"#,
            )
            .await,
    );
    for key in [
        "require",
        "process",
        "fetch",
        "Bun",
        "setTimeout",
        "setInterval",
        "consoleWarn",
        "agent",
        "agents",
    ] {
        contains(&report, &format!("\"{key}\":\"undefined\""));
    }
    for (key, value) in [
        ("Promise", "function"),
        ("JSON", "object"),
        ("ALL_TOOLS", "object"),
        ("describeTool", "function"),
    ] {
        contains(&report, &format!("\"{key}\":\"{value}\""));
    }
    contains(&report, r#""args":{}"#);
}

#[tokio::test]
async fn static_and_dynamic_imports_are_rejected() {
    let mut fixture = Fixture::new(false);
    contains(
        &failure(fixture.script(r#"import fs from "node:fs";"#).await),
        "made no call",
    );
    fixture.new_call();
    contains(
        &failure(fixture.script(r#"return await import("node:fs");"#).await),
        "`import` is not available",
    );
}

#[tokio::test]
async fn concurrent_calls_preserve_start_order_lines_sizes_and_filtered_output() {
    let (first_tx, first_rx) = oneshot::channel();
    let (second_tx, second_rx) = oneshot::channel();
    let (released_tx, released_rx) = oneshot::channel();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let replies = Mutex::new(vec![second_rx, first_rx]);
    let recorded = calls.clone();
    let started = Notify::new();
    let both_started = Arc::new(started);
    let signal = both_started.clone();
    let fixture = Fixture::with_host(
        true,
        Host {
            agent: Box::new(move |params| {
                let mut recorded = recorded.lock().unwrap();
                recorded.push(params.prompt);
                if recorded.len() == 2 {
                    signal.notify_one();
                }
                let reply = replies.lock().unwrap().pop().unwrap();
                async move { Ok(reply.await.unwrap()) }.boxed()
            }),
            ..Host::default()
        },
    );
    let source = r#"text("started");
const count = 2;
const a = agents.run({ agent: "hya-bare", prompt: "first" });
const b = agents.run({ agent: "hya-bare", prompt: "second" });
const values = await Promise.all([a, b]);
console.log("kept", values.length);
return values.filter(v => v.report.startsWith("kept")).map(v => v.report);"#;
    let release = async {
        tokio::time::timeout(Duration::from_secs(5), both_started.notified())
            .await
            .unwrap();
        second_tx
            .send(agent_outcome("h2", "ses2", "discard"))
            .unwrap();
        released_tx.send(()).unwrap();
    };
    let first = async {
        released_rx.await.unwrap();
        first_tx
            .send(agent_outcome("h1", "ses1", "kept".repeat(1500)))
            .unwrap();
    };
    let (result, (), ()) = tokio::join!(fixture.script(source), release, first);
    let report = output(result);
    assert_eq!(*calls.lock().unwrap(), ["first", "second"]);
    let log = fixture.records();
    assert_eq!(
        log[0],
        json!({"script":source, "args":{}, "stored":null, "options":Options::default()})
    );
    assert_eq!(
        (
            log[1]["seq"].as_u64(),
            log[1]["line"].as_u64(),
            log[1]["name"].as_str()
        ),
        (Some(1), Some(3), Some("agents.run"))
    );
    assert_eq!(
        (
            log[2]["seq"].as_u64(),
            log[2]["line"].as_u64(),
            log[2]["name"].as_str()
        ),
        (Some(2), Some(4), Some("agents.run"))
    );
    contains(&report, "<console_output>\nkept 2\n</console_output>");
    assert!(report.find("#1").unwrap() < report.find("#2").unwrap());
    assert_eq!(
        log[1]["output"].as_str().unwrap().encode_utf16().count(),
        4000
    );
    assert_eq!(log[3]["status"], "completed");
    let full = log[3]["output"].as_str().unwrap();
    contains(full, &"kept".repeat(1500));
    assert!(!full.split("<trace>").next().unwrap().contains("discard"));
}

#[tokio::test]
async fn host_errors_keep_their_messages_are_traced_and_can_be_caught() {
    let fixture = Fixture::with_host(
        true,
        Host {
            agent: Box::new(|_| {
                async { Err(ToolError::Other("Permission denied: /secret".into())) }.boxed()
            }),
            ..Host::default()
        },
    );
    let report = output(fixture.script(r#"try { await agent({ agent: "hya-bare", prompt: "work" }); } catch (e) { text(e.message); }
return "recovered";"#).await);
    contains(&report, "Permission denied: /secret\nrecovered");
    contains(&report, "-> error: Permission denied: /secret");
    let log = fixture.records();
    assert_eq!(log[1]["line"], 1);
    assert_eq!(log[1]["ok"], false);
    assert_eq!(log[1]["error"], "Permission denied: /secret");
    assert_eq!(log[1]["result"], Value::Null);
}

#[tokio::test]
async fn uncaught_failures_keep_partial_output_and_the_complete_trace() {
    let fixture = Fixture::new(true);
    let report = failure(
        fixture
            .script(
                r#"text("before");
await agent({ agent: "hya-bare", prompt: "work" });
console.log("log before");
throw new Error("broken");"#,
            )
            .await,
    );
    assert!(report.starts_with("Script failed in "));
    contains(
        &report,
        "before\n<console_output>\nlog before\n</console_output>",
    );
    contains(&report, "Script error: broken");
    let log = fixture.records();
    assert_eq!(log[2]["status"], "failed");
    assert_eq!(log[1]["line"], 2);
    assert_eq!(log[1]["ok"], true);
    assert_eq!(log[1]["result"], Value::Null);
}

#[tokio::test]
async fn unawaited_calls_are_abandoned_and_cannot_append_after_return() {
    let (tx, rx) = oneshot::channel::<()>();
    let rx = Mutex::new(Some(rx));
    let fixture = Fixture::new(false).judge(Transport(move |_, _, _| {
        let rx = rx.lock().unwrap().take().unwrap();
        async move {
            let _ = rx.await;
            Ok((200, json!({"answers":jev_answers()}).to_string()))
        }
    }));
    let result = fixture.script(r#"models.classify({ state: {}, questions: { ready: { type: "bool", instructions: "Ready?" } } });
return "finished";"#).await;
    contains(&output(result), "finished");
    let log = fixture.records();
    assert_eq!(log[1]["ok"], false);
    assert_eq!(log[1]["abandoned"], true);
    assert_eq!(log[1]["error"], "Abandoned when the script ended");
    let saved = std::fs::read(fixture.trace_file()).unwrap();
    assert!(tx.send(()).is_err());
    assert_eq!(std::fs::read(fixture.trace_file()).unwrap(), saved);
}

#[tokio::test]
async fn invalid_helper_input_rejects_inside_script_and_is_recorded() {
    let fixture = Fixture::new(true);
    contains(
        &output(
            fixture
                .script("try { await agents.run(null as any); } catch (error) { return (error as Error).message; }")
                .await,
        ),
        "agents.run requires an argument object",
    );
    let log = fixture.records();
    assert_eq!(log[1]["kind"], "agent");
    assert_eq!(log[1]["ok"], false);
    assert!(log[1]["result"].is_null());
}

#[tokio::test]
async fn truncation_keeps_output_ends_first_and_last_trace_lines_and_full_file() {
    let fixture = Fixture::new(true);
    let report = output(
        fixture
            .script(
                r#"// @options: {"max_output_chars":3600}
text("START" + "x".repeat(9000) + "END");
for (let i = 0; i < 80; i++) await agent({ agent: "hya-bare", prompt: "y".repeat(5000) });"#,
            )
            .await,
    );
    assert!(report.encode_utf16().count() < 4800);
    for text in ["START", "END", "#1 L3", "#80 L3", "78 trace lines omitted"] {
        contains(&report, text);
    }
    let log = fixture.records();
    assert_eq!(log.len(), 82);
    contains(log[81]["output"].as_str().unwrap(), &"x".repeat(9000));
    for entry in &log[1..81] {
        assert!(entry["input"].as_str().unwrap().encode_utf16().count() <= 4000);
        assert!(entry["output"].as_str().unwrap().encode_utf16().count() <= 4000);
    }
}

#[tokio::test]
async fn executes_tools_and_hides_agents_when_disabled() {
    let fixture = Fixture::new(false);
    let report = output(fixture.input(json!({
        "script": r#"const a = await tools.echo({ value: args.msg }); const b = await tools.mcp__srv__read_file({ path: "a.txt" }); return { a, b, agentType: typeof agent, count: ALL_TOOLS.length, desc: describeTool("echo")?.name };"#,
        "args": {"msg": "ok"}
    })).await);
    for text in [
        r#""value":"ok""#,
        r#""agentType":"undefined""#,
        r#""count":2"#,
        r#""desc":"echo""#,
    ] {
        contains(&report, text);
    }
    contains(
        &std::fs::read_to_string(fixture.trace_file()).unwrap(),
        "tools.echo",
    );
}

#[tokio::test]
async fn executes_agent_helpers_through_the_generic_host_when_enabled() {
    let fixture = Fixture::new(true);
    let report = output(
        fixture
            .script(r#"const r = await agent({ agent: "hya-bare", prompt: "hello" }); return r;"#)
            .await,
    );
    contains(&report, "ran hya-bare");
    assert_eq!(
        fixture.host.methods(),
        [
            "tools.list",
            "workspace.state",
            "agent.run",
            "workspace.state"
        ]
    );
}

// Deadlines and rejected options

#[tokio::test]
async fn rejected_options_produce_a_failed_result_and_trace() {
    let fixture = Fixture::new(false);
    let report = failure(fixture.script("text('never');\n// @options: {}").await);
    contains(&report, "@options must appear only on the first line");
    assert_eq!(fixture.records().last().unwrap()["status"], "failed");
    assert!(fixture.host.methods().is_empty());
}

#[tokio::test]
async fn deadline_ends_a_hanging_async_script_and_keeps_partial_output() {
    let fixture = Fixture::new(false);
    let report = failure(fixture.script("// @options: {\"timeout_ms\":250}\ntext('before hang');\nawait new Promise(() => {});").await);
    contains(&report, "before hang");
    contains(&report, "Script timed out after 250 ms");
    assert_eq!(fixture.records().last().unwrap()["status"], "failed");
}

#[tokio::test]
async fn deadline_stops_cpu_loops_after_an_awaited_host_call() {
    let fixture = Fixture::new(true);
    let report = failure(
        fixture
            .script(
                r#"// @options: {"timeout_ms":300}
await agent({ agent: "hya-bare", prompt: "work" });
text("resumed");
while (true) {}"#,
            )
            .await,
    );
    contains(&report, "resumed");
    contains(&report, "Script timed out after 300 ms");
    assert_eq!(fixture.records()[1]["ok"], true);
}

struct Dropped(Arc<AtomicBool>);

impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn deadline_aborts_in_flight_host_calls() {
    let aborted = Arc::new(AtomicBool::new(false));
    let observed = aborted.clone();
    let fixture = Fixture::with_host(
        true,
        Host {
            agent: Box::new(move |_| {
                let observed = observed.clone();
                async move {
                    let _probe = Dropped(observed);
                    pending().await
                }
                .boxed()
            }),
            ..Host::default()
        },
    );
    let report = failure(
        fixture
            .script(
                r#"// @options: {"timeout_ms":150}
return await agent({ agent: "hya-bare", prompt: "slow" });"#,
            )
            .await,
    );
    contains(&report, "Script timed out");
    assert!(aborted.load(Ordering::Relaxed));
    assert_eq!(fixture.records()[1]["abandoned"], true);
}

#[tokio::test]
async fn deadline_aborts_outstanding_judge_work() {
    let token = Arc::new(Mutex::new(None));
    let observed = token.clone();
    let fixture = Fixture::new(false).judge(Transport(move |_, _, cancel| {
        *observed.lock().unwrap() = Some(cancel);
        pending()
    }));
    let report = failure(fixture.script(r#"// @options: {"timeout_ms":250}
await models.classify({ state: {}, questions: { ready: { type: "bool", instructions: "Ready?" } } });"#).await);
    assert!(
        token
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    );
    contains(&report, "Script timed out");
}

#[tokio::test]
async fn external_cancellation_interrupts_cpu_and_records_a_failed_trace() {
    let ready = Arc::new(Notify::new());
    let signal = ready.clone();
    let fixture = Fixture::with_host(
        false,
        Host {
            call: Box::new(move |_, _| {
                signal.notify_one();
                async { Ok(Value::Null) }.boxed()
            }),
            ..Host::default()
        },
    );
    let cancellation = async {
        tokio::time::timeout(Duration::from_secs(5), ready.notified())
            .await
            .unwrap();
        fixture.ctx.cancel.cancel();
    };
    let (result, ()) = tokio::join!(
        fixture.script("text('before'); await tools.echo({value:'ready'}); while (true) {}"),
        cancellation
    );
    assert!(matches!(result, Err(ToolError::Cancelled)));
    let log = fixture.records();
    assert_eq!(log.last().unwrap()["status"], "failed");
    contains(log.last().unwrap()["output"].as_str().unwrap(), "before");
    contains(
        log.last().unwrap()["output"].as_str().unwrap(),
        "Script cancelled",
    );
}

// Saved scripts and input validation

async fn list(fixture: &Fixture) -> Value {
    let listed = output(fixture.input(json!({"list":true})).await);
    serde_json::from_str(listed.strip_prefix("Stored scripts:\n").unwrap()).unwrap()
}

#[tokio::test]
async fn saves_completed_and_failed_scripts_lists_shows_and_reruns_with_fresh_args() {
    let mut fixture = Fixture::new(false);
    assert_eq!(
        output(fixture.input(json!({"list":true})).await),
        "Stored scripts:\n[]"
    );
    let error = format!("START{}END", "x".repeat(300));
    let source = format!(
        "// Repair this script\nif (args.fail) throw new Error({});\nreturn args.who;\n",
        json!(error)
    );
    let failed = failure(
        fixture
            .input(json!({"script":source, "args":{"fail":true}, "save_as":"greet"}))
            .await,
    );
    contains(&failed, "saved as greet");
    let trace_dir = fixture.trace_file().parent().unwrap().to_owned();
    let traces = || {
        std::fs::read_dir(&trace_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>()
    };
    let before = traces();
    let shown: Value =
        serde_json::from_str(&output(fixture.input(json!({"show":"greet"})).await)).unwrap();
    assert_eq!(shown["script"], source);
    let metadata = &shown["metadata"];
    for (key, value) in [
        ("name", json!("greet")),
        ("description", json!("Repair this script")),
        ("last_status", json!("failed")),
        ("runs", json!(1)),
    ] {
        assert_eq!(metadata[key], value);
    }
    let failed_items = list(&fixture).await;
    assert_eq!(failed_items[0]["last_status"], "failed");
    let last_error = failed_items[0]["last_error"].as_str().unwrap();
    assert_eq!(last_error.encode_utf16().count(), 200);
    assert!(
        last_error.starts_with("START") && last_error.ends_with("END (line 2)"),
        "{last_error}"
    );
    assert_eq!(traces(), before);

    fixture.new_call();
    let rerun = output(
        fixture
            .input(json!({"run":"greet", "args":{"who":"world"}}))
            .await,
    );
    contains(&rerun, "Script greet completed");
    contains(&rerun, "world");
    let listed = list(&fixture).await;
    assert_eq!(listed[0]["runs"], 2);
    assert!(listed[0].get("last_error").is_none());

    fixture.new_call();
    let completed = output(
        fixture
            .input(json!({"script":"return 1;", "save_as":"success"}))
            .await,
    );
    contains(&completed, "saved as success");
    assert_eq!(list(&fixture).await[1]["last_status"], "completed");
}

#[tokio::test]
async fn show_and_run_of_unknown_script_names_return_identical_errors() {
    let fixture = Fixture::new(false);
    for dir in [
        fixture.dir.path().to_owned(),
        fixture.dir.path().join("empty"),
    ] {
        let tool = CodeModeTool::new(CodeModeConfig {
            config_dir: dir,
            ..Default::default()
        });
        let run = failure(tool.execute(&fixture.ctx, json!({"run":"unknown"})).await);
        let show = failure(tool.execute(&fixture.ctx, json!({"show":"unknown"})).await);
        assert!(run.starts_with("Unknown script: unknown. Stored scripts:"));
        assert_eq!(show, run);
    }
}

#[tokio::test]
async fn invalid_script_names_are_rejected_before_execution() {
    let fixture = Fixture::new(false);
    for name in [
        json!(""),
        json!("../escape"),
        json!("Upper"),
        json!("two words"),
        json!("-start"),
        json!("a".repeat(65)),
        json!(12),
    ] {
        for input in [
            json!({"script":"throw new Error('must not run');","save_as":name}),
            json!({"run":name}),
            json!({"show":name}),
        ] {
            let expected = if name.is_number() && input.get("script").is_none() {
                "input must be exactly one of"
            } else {
                "must match"
            };
            let Err(ToolError::Input(error)) = fixture.input(input).await else {
                panic!("expected invalid input")
            };
            contains(&error, expected);
        }
    }
    assert!(fixture.host.methods().is_empty());
    assert!(!fixture.trace_file().exists());
    let report = output(
        fixture
            .input(json!({"script":"return 1;","save_as":"a".repeat(64)}))
            .await,
    );
    contains(&report, "saved as");
}

#[tokio::test]
async fn wrong_input_form_combinations_identify_all_four_forms() {
    let fixture = Fixture::new(false);
    for input in [
        Value::Null,
        json!([]),
        json!({}),
        json!({"script":1}),
        json!({"run":2}),
        json!({"show":2}),
        json!({"list":false}),
        json!({"script":"return 1","run":"x"}),
        json!({"script":"return 1","list":true}),
        json!({"run":"x","save_as":"y"}),
        json!({"list":true,"args":{}}),
        json!({"args":{}}),
        json!({"script":"return 1","extra":true}),
        json!({"script":"return 1","args":[]}),
        json!({"script":"return 1","args":null}),
        json!({"run":"x","args":"wrong"}),
        json!({"show":"x","args":{}}),
        json!({"show":"x","run":"x"}),
        json!({"show":"x","list":true}),
        json!({"show":"x","script":"return 1"}),
        json!({"show":"x","save_as":"x"}),
    ] {
        let Err(ToolError::Input(error)) = fixture.input(input).await else {
            panic!("expected invalid input")
        };
        contains(
            &error,
            "{script: string, args?: object, save_as?: string}, {run: string, args?: object}, {list: true}, or {show: string}",
        );
    }
}

// Judge configuration and Jev classification

#[test]
fn validates_judge_configuration() {
    assert!(parse_judge_yaml_str("{}").unwrap().is_none());
    let config = judge_config();
    assert_eq!(config.endpoint, "https://api.typesafe.ai/v1/systemone");
    assert_eq!(config.model, "jev-1.14.0");
    assert_eq!(config.api_key.expose_secret(), "test-key");
    assert_eq!(config.timeout_ms, 20_000);
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    std::fs::write(&key, "from-file\n").unwrap();
    let config = parse_judge_yaml_str(&format!(
        "judge:\n  api_key_file: {}\n  model: fake/judge\n  timeout_ms: 123",
        key.display()
    ))
    .unwrap()
    .unwrap();
    assert_eq!(config.api_key.expose_secret(), "from-file");
    assert_eq!(config.model, "fake/judge");
    assert_eq!(config.timeout_ms, 123);
    for raw in [
        "null",
        "judge: {}",
        "judge: {api_key: a, api_key_file: /b}",
        "judge: {api_key_file: relative}",
        "judge: {api_key: ' '}",
        "judge: {api_key: x, typo: 1}",
        "judge: {api_key: x, timeout_ms: 0}",
    ] {
        assert!(parse_judge_yaml_str(raw).is_err(), "{raw}");
    }
}

#[tokio::test]
async fn builds_jev_request_and_parses_bool_choice_and_score_answers() {
    let transport = Transport(|config: JudgeConfig, body: Value, _| async move {
        assert_eq!(config.endpoint, "https://api.typesafe.ai/v1/systemone");
        assert_eq!(config.api_key.expose_secret(), "test-key");
        assert_eq!(body["model"], "jev-1.14.0");
        assert_eq!(body["questions"]["ready"]["type"], "noul");
        assert_eq!(body["state"], json!(["source", {"n":3}]));
        Ok((200, json!({"answers":jev_answers()}).to_string()))
    });
    let config: JudgeSource = Some(Arc::new(|| Ok(Some(judge_config()))));
    let result = judge::classify(
        &config,
        &transport,
        &json!({"state":["source", {"n":3}], "questions":questions()}),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let mut expected = jev_answers();
    expected["ready"] = json!({"type":"bool","probability":0.9});
    assert_eq!(result["answers"], expected);
    let transport = Transport(|_, body: Value, _| async move {
        assert!(body["state"].is_null());
        assert_eq!(body["questions"].as_object().unwrap().len(), 1);
        Ok((200, json!({"answers":jev_answers()}).to_string()))
    });
    let result = judge::classify(
        &config,
        &transport,
        &json!({"state":null, "questions":{"ready":questions()["ready"]}}),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result["answers"]["ready"], expected["ready"]);
}

#[tokio::test]
async fn missing_judge_http_errors_malformed_answers_and_transport_errors_are_clear() {
    let input = json!({"state":{}, "questions":questions()});
    let cancel = CancellationToken::new();
    let config: JudgeSource = Some(Arc::new(|| Ok(Some(judge_config()))));
    contains(
        &judge::classify(&None, &fake_judge(), &input, &cancel)
            .await
            .unwrap_err(),
        "No judge configured; set api_key or api_key_file under [tools.code.judge] in config.toml",
    );
    for (response, expected) in [
        (Ok((401, "denied".into())), "HTTP 401"),
        (Ok((200, r#"{"answers":{}}"#.into())), "no answer for ready"),
        (Err("network offline".into()), "network offline"),
    ] {
        let transport = Transport(move |_, _, _| std::future::ready(response.clone()));
        contains(
            &judge::classify(&config, &transport, &input, &cancel)
                .await
                .unwrap_err(),
            expected,
        );
    }
    let invalid = json!({"state":{}, "questions":{"bad":{"type":"wrong"}}});
    assert!(
        judge::classify(&config, &fake_judge(), &invalid, &cancel)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn classify_trace_summarizes_decisions_and_reports_a_missing_judge() {
    let mut fixture = Fixture::new(false).judge(fake_judge());
    let compact = format!(
        "return await models.classify({{ state: 'sample', questions: {} }});",
        json!({"kind":questions()["kind"]})
    );
    contains(
        &output(fixture.script(&compact).await),
        "#1 L1 models.classify kind -> repair (p=0.97)",
    );
    fixture.new_call();
    let full = format!(
        "const state = {{ diff: 'fix' }};\nreturn await models.classify({{ state, questions: {} }});",
        questions()
    );
    let trace = output(fixture.script(&full).await);
    let records = fixture.records();
    assert_eq!(records[1]["kind"], "classify");
    assert_eq!(records[1]["line"], 2);
    assert_eq!(records[1]["name"], "models.classify");
    assert_eq!(records[1]["ok"], true);
    contains(&trace, "kind -> repair (p=0.97)");
    contains(&trace, r#""type":"bool","probability":0.9"#);

    let absent = Fixture::new(false);
    contains(
        &failure(
            absent
                .script("return await models.classify({ state: {}, questions: {} });")
                .await,
        ),
        "No judge configured",
    );
}

// Generic agent execution

#[tokio::test]
async fn calls_generic_agent_host_and_parses_final_result_line() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let seen = observed.clone();
    let fixture = Fixture::with_host(
        true,
        Host {
            agent: Box::new(move |request| {
                seen.lock().unwrap().push(request);
                async {
                    Ok(agent_outcome(
                        "hysec_1",
                        "hysec_1",
                        "Checked files.\nRESULT: {}\n[done] RESULT: {\"count\": 2}",
                    ))
                }
                .boxed()
            }),
            ..Host::default()
        },
    );
    let source = r#"return await agent({
        agent:"hya-bare", prompt:"Count files", result:{ count:"number of files" },
        model:"hya/offline", effort:"low", timeout_secs:45
    });"#;
    let result = output(fixture.script(source).await);
    let seen = observed.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let request = &seen[0];
    assert_eq!(request.agent, "hya-bare");
    assert_eq!(request.model.as_deref(), Some("hya/offline"));
    assert_eq!(request.effort.as_deref(), Some("low"));
    assert_eq!(request.timeout_secs, Some(45));
    contains(&request.prompt, "RESULT: {...}");
    contains(&request.prompt, "- count: number of files");
    let parsed: Value = serde_json::from_str(result.lines().nth(1).unwrap()).unwrap();
    assert_eq!(
        parsed,
        json!({
            "handle":"hysec_1", "session":"hysec_1", "status":"done",
            "report":"Checked files.\nRESULT: {}\n[done] RESULT: {\"count\": 2}", "result":{"count":2}
        })
    );
    let log = fixture.records();
    assert_eq!(log[1]["state_before"], "rev-1");
    assert_eq!(log[1]["state_after"], "rev-1");
    assert_eq!(log[1]["result"], json!({"count":2}));
}

// Native config replaces the sidecar's boolean environment parser.
#[tokio::test]
async fn native_agent_setting_defaults_off_and_accepts_both_boolean_values() {
    assert!(!CodeModeConfig::default().agent_run);
    for agent_run in [false, true] {
        let fixture = Fixture::new(agent_run);
        let report = output(
            fixture
                .script("return [typeof agent, typeof agents];")
                .await,
        );
        let expected = if agent_run {
            r#"["function","object"]"#
        } else {
            r#"["undefined","undefined"]"#
        };
        contains(&report, expected);
    }
}

// Pre-run diagnostics

fn diagnostics(script: &str, agent_run: bool) -> Vec<Diagnostic> {
    check::check(script, check_schemas, agent_run)
        .err()
        .unwrap_or_default()
}

fn messages(script: &str) -> Vec<String> {
    diagnostics(script, true)
        .iter()
        .map(|d| format!("{}:{} {}", d.line, d.column.unwrap(), d.message))
        .collect()
}

#[tokio::test]
async fn rejected_script_makes_no_call_and_reports_line_and_column() {
    let fixture = Fixture::with_host(
        true,
        Host {
            schemas: check_schemas(),
            ..Host::default()
        },
    );
    let script = r#"await tools.read({ path: "a" });
const b = await tools.read({ path: "x" };"#;
    let report = failure(fixture.script(script).await);
    assert!(fixture.host.methods().is_empty());
    assert_eq!(fixture.records().len(), 2);
    contains(&report, "made no call");
    contains(&report, "L2:41:");
    contains(
        &report,
        &format!("  {}\n{}^", script.lines().nth(1).unwrap(), " ".repeat(42)),
    );
}

#[test]
fn first_line_syntax_errors_report_script_columns_excluding_wrapper() {
    let first = diagnostics("const a = [1,;", true);
    let second = diagnostics("x;\nconst a = [1,;", true);
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_eq!((first[0].line, first[0].column), (1, Some(13)));
    assert_eq!((second[0].line, second[0].column), (2, Some(13)));
    assert_eq!(first[0].message, second[0].message);
    contains(&first[0].message, "Unexpected");
    let non_async = diagnostics(r#"["a"].map((p) => await tools.read({ path: p }));"#, true);
    assert_eq!(non_async.len(), 1);
    assert_eq!((non_async[0].line, non_async[0].column), (1, Some(17)));
    contains(&non_async[0].message, "await");
}

#[test]
fn checks_unknown_tools_argument_names_required_arguments_and_agent_gating() {
    assert_eq!(
        messages(r#"await tools.read_file({ path: "x" });"#),
        [
            "1:12 tools.read_file does not exist; nearest callable tools: tools.read, tools.ext__check_file, tools.bash",
        ]
    );
    assert_eq!(
        messages(r#"await tools.read({ file_path: "x" });"#),
        ["1:12 tools.read: missing required argument `path` (given: file_path)",]
    );
    assert_eq!(
        messages(r#"await tools.bash({ cmd: "ls" });"#),
        [
            "1:12 tools.bash: unknown argument `cmd`; it takes command, timeout",
            "1:12 tools.bash: missing required argument `command`",
        ]
    );
    contains(
        &messages(r#"await agents.run({ agent: "a", prompt: "p", timeout: 5 });"#)[0],
        "agents.run: unknown argument `timeout`",
    );
    assert_eq!(
        messages("await models.classify({ state: 1 });"),
        ["1:13 models.classify: missing required argument `questions`",]
    );
    let disabled = diagnostics(
        r#"await agent({ agent: "hya-bare", prompt: "hi" });"#,
        false,
    );
    contains(&disabled[0].message, "child agent execution is not enabled");
    assert!(!disabled[0].message.contains("hya/multi-agent"));
    let source = "require('fs');";
    contains(
        &check::render(source, &diagnostics(source, false)),
        "made no call",
    );
}

#[test]
fn unavailable_globals_are_reported_unless_bound_or_probed_with_typeof() {
    let found = messages("const fs = require('fs');\nsetTimeout(() => {}, 1);\nimport('x');");
    assert_eq!(
        found
            .iter()
            .map(|text| text.split_whitespace().next().unwrap())
            .collect::<Vec<_>>(),
        ["1:11", "2:0", "3:0"]
    );
    assert!(diagnostics("const process = 1; return [process, typeof fetch];", false).is_empty());
    assert!(diagnostics("const f = (setTimeout, { fetch }) => setTimeout + fetch; function g(Bun) { return Bun; } try {} catch (require) { require; }", false).is_empty());
}

#[test]
fn valid_js_constructs_include_templates_regexes_comments_shorthand_spread_and_computed_keys() {
    let source = r#"// tools.nope({}) in a comment
const text = "tools.nope({})", tpl = `a ${ `b ${ { x: tools.read } && 1 }` } tools.nope()`;
const re = /tools\.nope\(/g, half = 4 / 2 / 1;
const path = args.path ?? "README.md";
const a = await tools.read({ path });
const b = await tools.read({ ...args, limit: "1" });
const c = await tools.read({ ["path"]: path });
const d = await tools.bash({ command: "ls", timeout: "1" });
const e = await tools.ext__check_file({ "path": path });
const f = await tools.read(args);
const g = await agents.run({ agent: "hya-bare", prompt: `where ${path}`, result: { file: "f" } });
return [a, b, c, d, e, f, g, re, text, tpl, half];"#;
    assert_eq!(diagnostics(source, true), []);
}

#[tokio::test]
async fn runtime_failure_names_its_script_line() {
    let fixture = Fixture::with_host(
        false,
        Host {
            schemas: check_schemas(),
            ..Host::default()
        },
    );
    let report = failure(
        fixture
            .script("const a = 1;\nconst b = null;\nreturn b.field;")
            .await,
    );
    let line = report
        .lines()
        .find(|line| line.starts_with("Script error: "))
        .unwrap();
    assert!(line.ends_with("(line 3)"), "{line}");
}

// Native equivalents of initialization, RPC response correlation, and stdio execution.

#[test]
fn tool_schema_advertises_agent_run_only_when_enabled() {
    for agent_run in [false, true] {
        let tool = CodeModeTool::new(CodeModeConfig {
            agent_run,
            ..Default::default()
        });
        assert_eq!(tool.name(), "code-mode__run");
        let schema = tool.schema();
        assert_eq!(schema.name.as_str(), tool.name());
        assert_eq!(schema.description.contains("agents.run"), agent_run);
        assert_eq!(schema.input_schema["oneOf"].as_array().unwrap().len(), 4);
    }
}

#[tokio::test]
async fn native_bridge_correlates_responses_and_errors() {
    let (signal_tx, signal_rx) = oneshot::channel();
    let to_first = Mutex::new(Some(signal_rx));
    let to_second = Mutex::new(Some(signal_tx));
    let fixture = Fixture::with_host(
        false,
        Host {
            call: Box::new(move |_, input| {
                if input["value"] == "first" {
                    let rx = to_first.lock().unwrap().take().unwrap();
                    async move {
                        rx.await.unwrap();
                        Err(ToolError::Other("boom".into()))
                    }
                    .boxed()
                } else {
                    let tx = to_second.lock().unwrap().take().unwrap();
                    async move {
                        tx.send(()).unwrap();
                        Ok(json!({"status":"done"}))
                    }
                    .boxed()
                }
            }),
            ..Host::default()
        },
    );
    let report = output(
        fixture
            .script(
                r#"const pending = [tools.echo({value:"first"}), tools.echo({value:"second"})];
return (await Promise.allSettled(pending)).map(r => r.reason?.message ?? r.value);"#,
            )
            .await,
    );
    contains(&report, r#"["boom",{"status":"done"}]"#);
    let log = fixture.records();
    assert_eq!(log[1]["error"], "boom");
    assert_eq!(log[2]["ok"], true);
}

#[tokio::test]
async fn native_execute_respects_agent_gate_in_metadata_checker_and_host() {
    for agent_run in [false, true] {
        let fixture = Fixture::with_host(
            agent_run,
            Host {
                agent: Box::new(|params| {
                    async move {
                        assert_eq!(params.agent, "hya-bare");
                        assert_eq!(params.prompt, "hi");
                        Ok(agent_outcome("hysec_9", "hysec_9", "native ok"))
                    }
                    .boxed()
                }),
                ..Host::default()
            },
        );
        let tool: &dyn Tool = &fixture.tool;
        assert_eq!(tool.schema().description.contains("agents.run"), agent_run);
        let result = tool
            .execute(
                &fixture.ctx,
                json!({"script":r#"return await agent({ agent: "hya-bare", prompt: "hi" });"#}),
            )
            .await;
        if agent_run {
            contains(&output(result), "native ok");
            assert_eq!(
                fixture.host.methods(),
                [
                    "tools.list",
                    "workspace.state",
                    "agent.run",
                    "workspace.state"
                ]
            );
        } else {
            contains(&failure(result), "child agent execution is not enabled");
            assert_eq!(fixture.host.methods(), ["tools.list"]);
        }
    }
}

#[test]
fn bindings_resolve_in_their_lexical_scope_before_or_after_declaration() {
    let cases = [
        (
            "{ text(process); let [process] = [1]; } process;",
            "process",
        ),
        ("{ var { value: require } = {}; } require;", ""),
        ("{ class fetch { f() { return fetch; } } } fetch;", "fetch"),
        (
            "const f = class Buffer { f() { return Buffer; } }; Buffer;",
            "Buffer",
        ),
        (
            "const f = function process({fetch}, ...Buffer) { return [process, fetch, Buffer]; }; process;",
            "process",
        ),
        (
            "class C { static { var process; text(process); } } process;",
            "process",
        ),
        ("function require() { return require; } require;", ""),
        ("try {} catch ({fetch}) { text(fetch); } fetch;", "fetch"),
        (
            "for (let process = 0; process < 1; process++) {} process;",
            "process",
        ),
        (
            "for (const [Buffer] of []) { text(Buffer); } Buffer;",
            "Buffer",
        ),
        (
            "for (const require in {}) { text(require); } require;",
            "require",
        ),
        ("function f(p = fetch) { var fetch; }", "fetch"),
        ("{ let tools; tools.nope(); } tools.nope();", "tools.nope"),
        ("let a = 1; ({ a, process });", "process"),
    ];
    for (source, name) in cases {
        let found = diagnostics(source, false);
        if name.is_empty() {
            assert!(found.is_empty(), "{source}: {found:?}");
        } else {
            assert_eq!(found.len(), 1, "{source}: {found:?}");
            contains(&found[0].message, name);
            let offset = if name == "tools.nope" {
                source.rfind("nope")
            } else {
                source.rfind(name)
            };
            if source != "function f(p = fetch) { var fetch; }" {
                assert_eq!(found[0].column, offset, "{source}");
            }
        }
    }
}

#[test]
fn reports_only_first_five_diagnostics_and_escapes_trace_path_components() {
    let source = "require; process; fetch; Bun; Buffer; exports; module;";
    let report = check::render(source, &diagnostics(source, false));
    assert_eq!(report.matches("\nL1:").count(), 5);
    contains(&report, "… 2 more");
    assert_eq!(trace::component("../é? !"), "%2E%2E%2F%C3%A9%3F%20!");
}

#[tokio::test]
async fn rejects_identifier_collisions_and_does_not_expose_internal_bridge() {
    let fixture = Fixture::new(false);
    let report = output(fixture.script("return [Object.getPrototypeOf(tools), typeof enqueue, typeof emit, typeof settle, typeof std, typeof os];").await);
    contains(
        &report,
        r#"[null,"undefined","undefined","undefined","undefined","undefined"]"#,
    );
    let fixture = Fixture::with_host(
        false,
        Host {
            schemas: vec![
                schema("my-tool", &[], &[], false),
                schema("my_tool", &[], &[], false),
            ],
            ..Host::default()
        },
    );
    contains(
        &failure(fixture.script("return 1;").await),
        "tool identifier collision: my_tool",
    );
}

#[tokio::test]
async fn wrapper_cannot_be_closed_by_user_source() {
    let fixture = Fixture::new(false);
    let script = "})(); text('outside'); (async function () {";
    let report = failure(fixture.script(script).await);
    contains(&report, "made no call");
    assert!(!report.contains("\noutside\n"));
    assert!(fixture.host.methods().is_empty());
}

#[test]
fn legacy_yaml_logs_deprecation_for_the_first_config_with_a_judge() {
    use std::io::Write;

    #[derive(Clone)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl Write for Log {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yml");
    let empty = dir.path().join("empty.yml");
    std::fs::write(&empty, "{}").unwrap();
    std::fs::write(&path, "judge: {api_key: secret-test-key}").unwrap();
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let captured = bytes.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || Log(captured.clone()))
        .finish();
    let (loaded, config) = tracing::subscriber::with_default(subscriber, || {
        load_legacy_judge_yaml(&[dir.path().join("not-found.yml"), empty, path.clone()])
    })
    .unwrap()
    .unwrap();
    assert_eq!(loaded, path);
    assert_eq!(config.api_key.expose_secret(), "secret-test-key");
    let warning = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    contains(&warning, "WARN");
    contains(&warning, "config.yml is deprecated");
    contains(&warning, "[tools.code.judge]");
    assert!(!warning.contains("secret-test-key"));
}

#[tokio::test]
async fn host_calls_start_even_if_javascript_keeps_running_synchronously() {
    let entered = Arc::new(Notify::new());
    let signal = entered.clone();
    let fixture = Fixture::with_host(
        false,
        Host {
            call: Box::new(move |_, _| {
                signal.notify_one();
                pending().boxed()
            }),
            ..Host::default()
        },
    );
    let cancellation = async {
        let started = tokio::time::timeout(Duration::from_secs(2), entered.notified()).await;
        fixture.ctx.cancel.cancel();
        started.unwrap();
    };
    let script = "tools.echo({value:'start'}); while (true) {}";
    let (result, ()) = tokio::join!(fixture.script(script), cancellation);
    assert!(matches!(result, Err(ToolError::Cancelled)));
    let log = fixture.records();
    assert_eq!(log[1]["line"], 1);
    assert_eq!(log[1]["abandoned"], true);
}

#[tokio::test]
async fn default_judge_transport_posts_authenticated_json_and_resolves_lazily() {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    struct Resolver {
        address: std::net::SocketAddr,
        calls: AtomicUsize,
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let resolver = Arc::new(Resolver {
        address: listener.local_addr().unwrap(),
        calls: AtomicUsize::new(0),
    });
    let mut fixture = Fixture::new(false);
    let resolve = resolver.clone();
    fixture.tool.config.judge = Some(Arc::new(move || {
        resolve.calls.fetch_add(1, Ordering::Relaxed);
        Ok(Some(JudgeConfig {
            endpoint: format!("http://{}/judge", resolve.address),
            ..judge_config()
        }))
    }));
    assert_eq!(resolver.calls.load(Ordering::Relaxed), 0);
    output(fixture.script("return true;").await);
    assert_eq!(resolver.calls.load(Ordering::Relaxed), 0);

    let server = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut head = String::new();
        loop {
            let start = head.len();
            assert_ne!(reader.read_line(&mut head).await.unwrap(), 0);
            if &head[start..] == "\r\n" {
                break;
            }
        }
        assert!(head.starts_with("POST /judge HTTP/1.1\r\n"), "{head}");
        let head = head.to_ascii_lowercase();
        contains(&head, "\r\nauthorization: bearer test-key\r\n");
        contains(&head, "\r\ncontent-type: application/json\r\n");
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["model"], "jev-1.14.0");
        assert_eq!(body["questions"]["ready"]["type"], "noul");

        let body = json!({"answers":jev_answers()}).to_string();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        reader
            .into_inner()
            .write_all(reply.as_bytes())
            .await
            .unwrap();
    };

    fixture.new_call();
    let script = format!(
        "// @options: {{\"timeout_ms\":3000}}\nreturn await models.classify({{state:null,questions:{}}});",
        questions()
    );
    let (result, served) = tokio::join!(
        fixture.script(&script),
        tokio::time::timeout(Duration::from_secs(3), server),
    );
    served.unwrap();
    contains(
        &output(result),
        r#""ready":{"type":"bool","probability":0.9}"#,
    );
    assert_eq!(resolver.calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn configured_quickjs_heap_and_stack_limits_preserve_partial_output() {
    let mut heap = Fixture::new(false);
    heap.tool.config.memory_limit_bytes = 2 * 1024 * 1024;
    let report = failure(
        heap.script("text('before heap'); return 'a'.repeat(4 * 1024 * 1024);")
            .await,
    );
    contains(&report, "before heap");
    contains(&report.to_ascii_lowercase(), "out of memory");
    assert_eq!(heap.records().last().unwrap()["status"], "failed");

    let mut stack = Fixture::new(false);
    stack.tool.config.max_stack_bytes = 256 * 1024;
    let report = failure(
        stack
            .script("text('before stack'); function recurse() { recurse(); } recurse();")
            .await,
    );
    contains(&report, "before stack");
    contains(&report, "Maximum call stack size exceeded");
    assert_eq!(stack.records().last().unwrap()["status"], "failed");
}

#[tokio::test]
async fn nested_overload_retains_its_type_at_the_script_boundary() {
    let fixture = Fixture::with_host(
        true,
        Host {
            call: Box::new(|_, _| {
                async { Err(ToolError::Overloaded("leaf pool full".into())) }.boxed()
            }),
            agent: Box::new(|_| {
                async { Err(ToolError::Overloaded("step pool full".into())) }.boxed()
            }),
            ..Host::default()
        },
    );
    for (script, reason) in [
        ("await tools.echo({value: 'x'});", "leaf pool full"),
        (
            "await agent({agent: 'worker', prompt: 'go'});",
            "step pool full",
        ),
    ] {
        let outcome = fixture.script(script).await;
        assert!(
            matches!(&outcome, Err(ToolError::Overloaded(report)) if report.contains(reason)),
            "{outcome:?}"
        );
    }
    assert!(matches!(
        fixture.script("try { await tools.echo({value: 'x'}); } catch {} throw new Error('different failure');").await,
        Err(ToolError::Other(report)) if report.contains("different failure")
    ));
}

#[test]
fn all_seven_host_tools_declare_effects() {
    use hya_tool::effects::{EffectClass, Exclusivity};

    let tools = hya_core::kernel::tools::standard_registry();
    register(
        &tools,
        Arc::new(CodeModeTool::new(CodeModeConfig::default())),
    )
    .unwrap();
    let workdir = tempfile::tempdir().unwrap();
    for (name, class) in [
        ("read", EffectClass::ReadOnly),
        ("grep", EffectClass::ReadOnly),
        ("skill", EffectClass::ReadOnly),
        ("write", EffectClass::WorkspaceWrite),
        ("edit", EffectClass::WorkspaceWrite),
        ("bash", EffectClass::ProcessExec),
        (TOOL_NAME, EffectClass::ProcessExec),
    ] {
        let tool = tools.resolve(name).unwrap();
        assert!(
            tool.has_declared_effects(),
            "missing declaration for {name}"
        );
        let effects = tool.call_effects(
            &json!({"path": "demo.txt", "command": "git status"}),
            workdir.path(),
        );
        assert_eq!(effects.effect_class, class, "{name}");
        if matches!(name, "bash" | TOOL_NAME) {
            assert_eq!(effects.exclusivity, Exclusivity::Exclusive, "{name}");
        }
    }
}

fn javascript(script: &str) -> String {
    match check::check(script, check_schemas, true) {
        Ok(checked) => checked.javascript,
        Err(diagnostics) => panic!("{diagnostics:?}"),
    }
}

#[test]
fn typescript_is_erased_in_place() {
    let script = r#"interface Hit { path: string; line?: number }
type Hits = Hit[];
declare const later: number;
function first<T>(items: T[], fallback?: T): T | undefined { return items[0] ?? fallback; }
function pick(this: void, a: string): string;
function pick(this: void, a: string) { return a; }
class Box<T> implements Iterable<T> {
  items!: T[];
  label?: string;
  declare tag: string;
  [key: string]: unknown;
  *[Symbol.iterator](): Iterator<T> { yield* this.items; }
}
const hits = [{ path: "a" }] as Hits satisfies Hit[];
const n = <number>(hits.length!);
let total!: number;
try { total = first<number>([n])!; } catch (error: unknown) {}
return (x?: string): x is string => x !== undefined;"#;
    let js = javascript(script);
    assert_eq!(js.len(), script.len());
    assert_eq!(js.lines().count(), script.lines().count());
    for (ts, js) in script.lines().zip(js.lines()) {
        assert_eq!(ts.len(), js.len(), "{ts}\n{js}");
    }
    let lines = js.lines().map(str::trim_end).collect::<Vec<_>>();
    assert_eq!(
        lines,
        [
            ";",
            ";",
            ";",
            "function first   (items     , fallback    )                { return items[0] ?? fallback; }",
            ";",
            "function pick(            a        ) { return a; }",
            "class Box                           {",
            "  items      ;",
            "  label         ;",
            "  ;",
            "  ;",
            "  *[Symbol.iterator]()              { yield* this.items; }",
            "}",
            "const hits = [{ path: \"a\" }]                        ;",
            "const n =         (hits.length );",
            "let total         ;",
            "try { total = first        ([n]) ; } catch (error         ) {}",
            "return (x         )              => x !== undefined;",
        ]
    );
}

#[tokio::test]
async fn typescript_scripts_run_with_exact_call_lines() {
    let fixture = Fixture::new(false);
    let report = output(
        fixture
            .script(
                "type Echo = { value: string };\nconst input: Echo = { value: \"ts\" };\n\nconst result = await tools.echo(input) as Echo;\nreturn result.value;",
            )
            .await,
    );
    contains(&report, "#1 L4 tools.echo");
    contains(&report, "ts");
}

#[test]
fn typescript_with_runtime_meaning_is_refused_with_its_position() {
    assert_eq!(
        diagnostics("const a = 1;\nenum Color { Red }", true)
            .iter()
            .map(|d| (d.line, d.column))
            .collect::<Vec<_>>(),
        [(2, Some(0))]
    );
    for (script, expected) in [
        ("enum Color { Red }", "`enum` creates a runtime object"),
        (
            "namespace N { export const a = 1; }",
            "namespace declaration",
        ),
        ("class A { private x = 1 }", "TypeScript class modifiers"),
        (
            "class A { constructor(readonly x: number) {} }",
            "TypeScript class modifiers",
        ),
        ("abstract class A {}", "TypeScript class modifiers"),
        ("class A { @dec m() {} }", "decorators are not supported"),
        ("import fs from \"node:fs\";", "`import` is not available"),
    ] {
        let found = diagnostics(script, true);
        assert!(
            found.iter().any(|d| d.message.contains(expected)),
            "{script}: {found:?}"
        );
    }
}

fn described(name: &str, description: &str, properties: Value) -> ToolSchema {
    ToolSchema {
        name: ToolName::new(name),
        description: description.into(),
        input_schema: json!({"type": "object", "properties": properties}),
        output_schema: None,
    }
}

fn search_schemas() -> Vec<ToolSchema> {
    vec![
        described(
            "read",
            "Read a text file or image.",
            json!({"path": {"type": "string"}}),
        ),
        described(
            "bash",
            "Run a shell command.",
            json!({"command": {"type": "string", "description": "Shell command line"}}),
        ),
        described(
            "mcp__github__search_code",
            "Search code across GitHub repositories.\n\nLong details.",
            json!({"q": {"type": "string"}}),
        ),
        described(
            "mcp__github__get_issue",
            "Get one issue.",
            json!({"issue_number": {"type": "integer"}}),
        ),
        described(
            "mcp__dev-radius__search",
            "Search radius records.",
            json!({"query": {"type": "string"}}),
        ),
    ]
}

fn ranked(query: &str, limit: usize, namespace: Option<&str>) -> Vec<String> {
    let schemas = search_schemas();
    search::Index::new(&schemas)
        .search(query, limit, namespace)
        .into_iter()
        .map(|at| schemas[at].name.as_str().to_owned())
        .collect()
}

#[test]
fn search_ranks_by_relevance_with_exact_names_first() {
    assert_eq!(
        ranked("search code on github", 3, None)[0],
        "mcp__github__search_code"
    );
    assert_eq!(ranked("shell command", 8, None), ["bash"]);
    assert_eq!(ranked("issueNumber", 8, None), ["mcp__github__get_issue"]);
    // An exact name wins over stronger text matches, in every spelling.
    for name in [
        "get_issue",
        "mcp__github__get_issue",
        "MCP__GITHUB__GET-ISSUE",
    ] {
        assert_eq!(
            ranked(&format!("search code {name}"), 1, None),
            ["mcp__github__get_issue"]
        );
    }
    assert_eq!(
        ranked("search", 8, Some("github")),
        ["mcp__github__search_code"]
    );
    assert_eq!(
        ranked("search", 8, Some("mcp__dev-radius")),
        ["mcp__dev-radius__search"]
    );
    assert_eq!(
        ranked("search", 8, Some("dev_radius")),
        ["mcp__dev-radius__search"]
    );
    assert!(ranked("unrelated words", 8, None).is_empty());
}

#[tokio::test]
async fn scripts_search_and_describe_tools() {
    let fixture = Fixture::with_host(
        false,
        Host {
            schemas: search_schemas(),
            namespaces: vec![hya_tool::ToolNamespace {
                name: "mcp__github".into(),
                description: Some("GitHub repositories".into()),
                instructions: Some("Prefer search_code.".into()),
            }],
            ..Host::default()
        },
    );
    let report = output(
        fixture
            .script(
                r#"const hits = searchTools("search github code", { limit: 2 });
const tool = describeTool(hits[0].name);
let invalid: string;
try { searchTools("x", { limit: 0 }); } catch (error) { invalid = (error as Error).message; }
const github = describeNamespace("github");
const radius = describeNamespace("dev-radius");
return { hits, declaration: tool?.declaration, invalid, github, radius, none: describeNamespace("nope") ?? null };"#,
            )
            .await,
    );
    contains(
        &report,
        r#""hits":[{"name":"mcp__github__search_code","description":"Search code across GitHub repositories."},"#,
    );
    contains(
        &report,
        r#""declaration":"mcp__github__search_code(args: {\n  q?: string;\n}): Promise<any>;""#,
    );
    contains(&report, "searchTools limit must be a positive integer");
    contains(
        &report,
        r#""github":{"name":"mcp__github","description":"GitHub repositories","instructions":"Prefer search_code.","tools":[{"name":"mcp__github__search_code","description":"Search code across GitHub repositories."},{"name":"mcp__github__get_issue","description":"Get one issue."}]}"#,
    );
    contains(
        &report,
        r#""radius":{"name":"mcp__dev-radius","tools":[{"name":"mcp__dev-radius__search","description":"Search radius records."}]}"#,
    );
    contains(&report, r#""none":null"#);
}
