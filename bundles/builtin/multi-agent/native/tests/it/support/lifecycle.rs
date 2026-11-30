//! Real app composition for lifecycle regressions. No resident registration,
//! terminal store operations, claim manipulation, or turn-lease manipulation:
//! members come from the `task` tool and mail from `hya/agent-channels`
//! `POST /send`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::{StreamExt, stream};
use hya_app::{BuiltSessionEngine, InvocationPolicy, build_session_engine_pure};
use hya_engine::{AgentSpec, CreateSession, SessionEngine};
use hya_multi_agent::model::RosterStatus;
use hya_proto::{
    AgentName, FinishReason, MessageId, ModelRef, PartProjection, SessionId, ToolPartState,
};
use hya_provider::{
    Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
};
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_runtime_abi::TurnStart;
use hya_store::SessionStore;
use hya_tool::PermissionModel;
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection};
use tokio::sync::{Semaphore, broadcast};
use tokio_util::sync::CancellationToken;

pub const BOUND: Duration = Duration::from_secs(11);
pub const HANDOFF: &str = "1. Goal\nComplete the assigned work\n2. Current state\nReady\n3. Files and code\nNone\n4. Decisions\nNone\n5. Pending\nNone\n6. Next step\nAwait new work";

/// Counting permits retain both arrival and release signals even if the test
/// observes them after the production task has reached the control point.
pub struct Gate {
    entered: Semaphore,
    release: Semaphore,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
        }
    }
}

impl Gate {
    pub async fn reached(&self) {
        self.entered.acquire().await.unwrap().forget();
    }
    pub async fn arrived(&self) {
        tokio::time::timeout(BOUND, self.reached())
            .await
            .expect("control point not reached");
    }

    pub fn release(&self) {
        self.release.add_permits(1);
    }

    async fn block(&self) {
        self.entered.add_permits(1);
        self.release.acquire().await.unwrap().forget();
    }
}

pub struct Round {
    pub steps: Vec<FakeStep>,
    pub gate: Option<Arc<Gate>>,
    pub stream_gate: Option<Arc<Gate>>,
    /// The provider refuses the request with this non-retryable error.
    pub fail: Option<String>,
}

impl Round {
    pub fn text(text: &str) -> Self {
        Self {
            steps: vec![
                FakeStep::Text(text.into()),
                FakeStep::Finish(FinishReason::Stop),
            ],
            gate: None,
            stream_gate: None,
            fail: None,
        }
    }

    /// A member's answer cut by the length limit: the member stays live with
    /// `text` as its current state, where a complete final answer would be
    /// delivered as its report.
    pub fn unfinished(text: &str) -> Self {
        Self {
            steps: vec![
                FakeStep::Text(text.into()),
                FakeStep::Finish(FinishReason::Length),
            ],
            gate: None,
            stream_gate: None,
            fail: None,
        }
    }

    pub fn tool(name: &str, input: Value) -> Self {
        Self {
            steps: vec![
                FakeStep::ToolCall {
                    name: name.into(),
                    input,
                },
                FakeStep::Finish(FinishReason::ToolCalls),
            ],
            gate: None,
            stream_gate: None,
            fail: None,
        }
    }

    /// A provider failure (HTTP 400) instead of a stream.
    pub fn fail(message: &str) -> Self {
        Self {
            steps: Vec::new(),
            gate: None,
            stream_gate: None,
            fail: Some(message.into()),
        }
    }

    pub fn gated(mut self, gate: Arc<Gate>) -> Self {
        self.gate = Some(gate);
        self
    }
    pub fn stream_gated(mut self, gate: Arc<Gate>) -> Self {
        self.stream_gate = Some(gate);
        self
    }
}

#[derive(Clone)]
pub struct Request {
    pub session: SessionId,
    pub completion: CompletionRequest,
}

pub struct ScriptedProvider {
    scripts: Mutex<BTreeMap<String, VecDeque<Round>>>,
    script_sessions: Mutex<BTreeMap<String, SessionId>>,
    pub requests: broadcast::Sender<Request>,
    pub unscripted: Mutex<VecDeque<Round>>,
    pub captured: Mutex<Vec<Request>>,
}

impl Default for ScriptedProvider {
    fn default() -> Self {
        Self {
            scripts: Mutex::default(),
            script_sessions: Mutex::default(),
            requests: broadcast::channel(256).0,
            unscripted: Mutex::default(),
            captured: Mutex::default(),
        }
    }
}

impl ScriptedProvider {
    /// A unique directive selects its own script, so main synthesis and handoff
    /// calls cannot consume a member's or a test command's next round.
    pub fn script(&self, rounds: Vec<Round>) -> String {
        let marker = format!("M4SCRIPT{}.", MessageId::new());
        self.scripts
            .lock()
            .unwrap()
            .insert(marker.clone(), rounds.into());
        marker
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn id(&self) -> &str {
        "fake"
    }

    fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
        (model.as_str() == "fake").then_some(Capabilities {
            streaming_tool_calls: true,
            max_context: 200_000,
            ..Capabilities::default()
        })
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        // ModelSummarizer requests have no tools. The app builder's real
        // summarizer is gated here, rather than replaced by a test seam.
        let round = if request.tools.is_empty() {
            Round::text(HANDOFF)
        } else {
            let mut scripts = self.scripts.lock().unwrap();
            let sessions = self.script_sessions.lock().unwrap();
            request
                .messages
                .iter()
                .rev()
                .filter(|message| matches!(message, hya_proto::Message::User { .. }))
                .find_map(|message| {
                    let encoded = serde_json::to_string(message).unwrap();
                    scripts
                        .iter_mut()
                        .filter(|(marker, _)| {
                            encoded.contains(marker.as_str())
                                && sessions
                                    .get(marker.as_str())
                                    .is_none_or(|owner| *owner == session)
                        })
                        .max_by_key(|(marker, _)| encoded.rfind(marker.as_str()))
                        .map(|(_, rounds)| {
                            rounds
                                .pop_front()
                                .unwrap_or_else(|| Round::unfinished("settled"))
                        })
                })
                .unwrap_or_else(|| {
                    self.unscripted
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| Round::text("main settled"))
                })
        };
        let captured = Request {
            session,
            completion: request,
        };
        self.captured.lock().unwrap().push(captured.clone());
        let _ = self.requests.send(captured);
        if let Some(gate) = round.gate {
            gate.block().await;
        }
        if let Some(message) = round.fail {
            return Err(ProviderError::HttpStatus {
                status: 400,
                message,
                retry_after: None,
            });
        }
        let mut events = FakeProvider::materialize(&round.steps, session, message);
        if let Some(gate) = round.stream_gate {
            // Hold TextEnd as well as Finish: cancellation must flush the
            // partial text, rather than testing text already persisted at End.
            let tail = events.split_off(events.len() - 2);
            assert!(matches!(tail[0], hya_proto::Event::TextEnd { .. }));
            return Ok(Box::pin(
                stream::iter(events.into_iter().map(Ok)).chain(
                    stream::once(async move {
                        gate.block().await;
                        stream::iter(tail.into_iter().map(Ok))
                    })
                    .flatten(),
                ),
            ));
        }
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

pub struct Harness {
    pub built: BuiltSessionEngine,
    pub engine: Arc<SessionEngine>,
    pub provider: Arc<ScriptedProvider>,
    pub agent: AgentSpec,
    pub root: SessionId,
    pub dir: PathBuf,
}

impl Harness {
    pub async fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("hya-m4-{}", SessionId::new()));
        std::fs::create_dir(&dir).unwrap();
        Self::open(dir, None, Vec::new()).await
    }

    /// [`Harness::new`] that also composes the built-in bundles `extra`.
    pub async fn with_bundles(extra: &[&str]) -> Self {
        let dir = std::env::temp_dir().join(format!("hya-m4-{}", SessionId::new()));
        std::fs::create_dir(&dir).unwrap();
        Self::compose(dir, None, Vec::new(), String::new(), extra).await
    }

    pub async fn open(
        dir: PathBuf,
        root: Option<SessionId>,
        plugins: Vec<hya_plugin::config::PluginSpec>,
    ) -> Self {
        Self::compose(dir, root, plugins, String::new(), &[]).await
    }

    pub async fn with_base_prompt(prompt: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("hya-m4-{}", SessionId::new()));
        std::fs::create_dir(&dir).unwrap();
        Self::compose(dir, None, Vec::new(), prompt.into(), &[]).await
    }

    pub async fn without_channels() -> Self {
        let dir = std::env::temp_dir().join(format!("hya-m4-{}", SessionId::new()));
        std::fs::create_dir(&dir).unwrap();
        let store = SessionStore::connect(dir.join("events.db").to_str().unwrap())
            .await
            .unwrap();
        let provider = Arc::new(ScriptedProvider::default());
        let agent = AgentSpec {
            name: AgentName::new("hya-main"),
            model: ModelRef::new("fake"),
            system_prompt: "Lifecycle harness".into(),
            workdir: dir.clone(),
            reasoning: None,
        };
        let built = build_session_engine_pure(
            store,
            ProviderRouter::new().with(provider.clone()),
            &agent,
            BTreeMap::new(),
            Vec::new(),
            (
                InvocationPolicy::default().with_model(PermissionModel::Danger),
                super::settings_without_channels(),
            ),
        )
        .await
        .unwrap();
        let engine = built.engine();
        let root = engine
            .create(CreateSession {
                parent: None,
                agent: agent.name.clone(),
                model: agent.model.clone(),
                workdir: dir.to_string_lossy().into_owned(),
                project: None,
                kind: hya_proto::SessionKind::Project,
            })
            .await
            .unwrap();
        Self {
            built,
            engine,
            provider,
            agent,
            root,
            dir,
        }
    }

    async fn compose(
        dir: PathBuf,
        root: Option<SessionId>,
        plugins: Vec<hya_plugin::config::PluginSpec>,
        system_prompt: String,
        extra: &[&str],
    ) -> Self {
        let store = SessionStore::connect(dir.join("events.db").to_str().unwrap())
            .await
            .unwrap();
        let provider = Arc::new(ScriptedProvider::default());
        let agent = AgentSpec {
            name: AgentName::new("hya-main"),
            model: ModelRef::new("fake"),
            system_prompt,
            workdir: dir.clone(),
            reasoning: None,
        };
        let config_dir = dir.join(".test-config");
        let tool_config = (
            InvocationPolicy::default().with_model(PermissionModel::Danger),
            super::settings_with_trusted_dir(extra, &config_dir, &dir),
        );
        let built = if std::env::var_os("HYA_M4_SIDECAR_TEST").is_some() {
            hya_app::build_session_engine(
                store,
                ProviderRouter::new().with(provider.clone()),
                &agent,
                BTreeMap::new(),
                plugins,
                tool_config,
            )
            .await
            .unwrap()
        } else {
            build_session_engine_pure(
                store,
                ProviderRouter::new().with(provider.clone()),
                &agent,
                BTreeMap::new(),
                plugins,
                tool_config,
            )
            .await
            .unwrap()
        };
        let engine = built.engine();
        let root = match root {
            Some(root) => root,
            None => engine
                .create(CreateSession {
                    parent: None,
                    agent: agent.name.clone(),
                    model: agent.model.clone(),
                    workdir: dir.to_string_lossy().into_owned(),
                    project: None,
                    kind: hya_proto::SessionKind::Project,
                })
                .await
                .unwrap(),
        };
        Self {
            built,
            engine,
            provider,
            agent,
            root,
            dir,
        }
    }

    /// Publish the current (first-party) catalog plus one test bundle per
    /// `(id, role, can_spawn)` agent; each agent's prompt is `"<id> prompt"`.
    pub fn publish_agents(&self, agents: &[(&str, &str, &[&str])]) {
        let mut packages = Vec::new();
        for (id, role, can_spawn) in agents {
            let mut manifest = format!(
                "kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/multi-agent-tests-{id}\n  version: 0.0.0\n  publisher: hya-tests\nagents:\n  - id: {id}\n    role: {role}\n    prompt: prompts/{id}.md\n"
            );
            if !can_spawn.is_empty() {
                manifest.push_str(&format!("    can_spawn: [{}]\n", can_spawn.join(", ")));
            }
            let package = hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(
                format!("hya/multi-agent-tests-{id}"),
                vec![
                    hya_bundle::SourceFile::new(
                        format!("prompts/{id}.md"),
                        format!("{id} prompt").into_bytes(),
                    ),
                    hya_bundle::SourceFile::new("bundle.yaml", manifest.into_bytes()),
                ],
            ))
            .unwrap();
            packages.push(package);
        }
        self.publish_packages(&packages);
    }

    /// Publish the current (first-party) catalog plus `packages`, built from
    /// verified packages so it keeps the semantic identity scope-catalog
    /// reads require.
    pub fn publish_packages(&self, packages: &[hya_bundle::PreparedCatalog]) {
        let binding = self.engine.bind_runtime(&self.dir).unwrap();
        let mut verified: Vec<&hya_bundle::PreparedCatalog> = binding
            .bundle_catalog()
            .bundles()
            .iter()
            .filter_map(|bundle| hya_bundle::first_party_bundle(&bundle.identity().id).ok())
            .collect();
        verified.extend(packages.iter());
        let catalog = hya_engine::AgentCatalog::new(Arc::new(
            hya_bundle::BundleCatalog::from_verified_catalogs(&verified).unwrap(),
        ))
        .unwrap();
        self.engine
            .runtime_registry()
            .publish_catalog(Arc::new(catalog))
            .unwrap();
    }

    /// Start the lead's turn on `rounds` the way a client prompt runs: the
    /// prompt is admitted under the lead's turn claim, queued behind a turn
    /// already running there (a synthesis wake), so no wake answers it first.
    /// Returns once the prompt is admitted.
    pub async fn lead_turn(
        &self,
        rounds: Vec<Round>,
    ) -> tokio::task::JoinHandle<Result<FinishReason, hya_engine::CoreError>> {
        let prompt = self.provider.script(rounds);
        let cancel = CancellationToken::new();
        let admitted = tokio::time::timeout(
            BOUND,
            self.engine
                .admit_turn(self.root, TurnStart::Always, &cancel, async {
                    self.engine
                        .admit_user_prompt(self.root, prompt)
                        .await
                        .map(Some)
                }),
        )
        .await
        .expect("the lead's turn never came free")
        .unwrap()
        .unwrap();
        let (engine, agent) = (self.engine.clone(), self.agent.clone());
        tokio::spawn(async move {
            engine
                .run_admitted_turn(admitted, &agent, cancel, &[], None, None)
                .await
        })
    }

    /// Execute the actual dynamically loaded tool inside a root model turn.
    /// Returns its durable result (including errors) rather than a supervisor reply.
    pub async fn tool(&self, name: &str, input: Value) -> ToolPartState {
        let turn = self.lead_turn(vec![Round::tool(name, input)]).await;
        tokio::time::timeout(BOUND, turn)
            .await
            .expect("root tool round timed out")
            .unwrap()
            .unwrap();
        let projection = self.engine.read_projection(self.root).await.unwrap();
        projection
            .session
            .messages
            .iter()
            .rev()
            .flat_map(|m| m.parts.iter().rev())
            .find_map(|part| match part {
                PartProjection::Tool {
                    name: tool, state, ..
                } if tool.as_str() == name => Some(state.clone()),
                _ => None,
            })
            .expect("model round did not execute requested tool")
    }

    pub async fn start_tool(
        &self,
        name: &str,
        input: Value,
    ) -> tokio::task::JoinHandle<Result<FinishReason, hya_engine::CoreError>> {
        self.lead_turn(vec![Round::tool(name, input)]).await
    }

    pub async fn spawn(&self, rounds: Vec<Round>) -> (SessionId, String) {
        self.spawn_agent("hya-task", rounds).await
    }

    pub async fn spawn_agent(&self, agent: &str, rounds: Vec<Round>) -> (SessionId, String) {
        let directive = self.provider.script(rounds);
        let result = self.tool("task", json!({"description": "lifecycle member", "prompt": directive, "subagent_type": agent, "model": "fake"})).await;
        assert!(
            matches!(result, ToolPartState::Completed { .. }),
            "task failed: {result:?}"
        );
        let projection = self.engine.read_projection(self.root).await.unwrap();
        let team = super::team(&projection);
        let child = team.members.last().unwrap().child.unwrap();
        let handle = team
            .roster
            .iter()
            .find(|(_, entry)| entry.session == child)
            .map(|(h, _)| h.clone())
            .or_else(|| {
                team.archived
                    .iter()
                    .find(|(_, entry)| entry.session == child)
                    .map(|(h, _)| h.clone())
            })
            .unwrap();
        (child, handle)
    }

    /// Mail `handle` (or `#channel`) as the lead through `POST /send`.
    ///
    /// # Errors
    /// The refusal message of `/send`.
    pub async fn mail(&self, handle: &str, body: String) -> Result<(), String> {
        // Real DM mail appears in both peers' histories. Bind its script to
        // the recipient so a concurrent main synthesis cannot steal the round.
        let projection = self.engine.read_projection(self.root).await.unwrap();
        let team = super::team(&projection);
        let target = match handle.trim().strip_prefix('#') {
            None => Some(handle.trim().to_owned()),
            Some(channel) => team
                .channels
                .get(channel)
                .and_then(|channel| {
                    channel
                        .members
                        .iter()
                        .find(|member| member.as_str() != "main")
                })
                .cloned(),
        };
        if let Some(target) = target {
            let session = team
                .roster
                .get(&target)
                .map(|entry| entry.session)
                .or_else(|| team.archived.get(&target).map(|entry| entry.session));
            if let Some(session) = session {
                let scripts = self.provider.scripts.lock().unwrap();
                let mut sessions = self.provider.script_sessions.lock().unwrap();
                for marker in scripts
                    .keys()
                    .filter(|marker| body.contains(marker.as_str()))
                {
                    sessions.insert(marker.clone(), session);
                }
            }
        }
        super::send(&self.engine, self.root, handle, &body)
            .await
            .map(|_| ())
    }

    /// Conditions inspect durable projections, and wake only on published
    /// envelopes. Subscribe before checking to avoid missing a commit.
    pub async fn until(
        &self,
        session: SessionId,
        predicate: impl Fn(&hya_proto::Projection) -> bool,
    ) {
        let mut events = self.engine.bus().subscribe();
        let result = tokio::time::timeout(BOUND, async {
            loop {
                if predicate(&self.engine.read_projection(session).await.unwrap()) {
                    break;
                }
                events.recv().await.unwrap();
            }
        })
        .await;
        if result.is_err() {
            panic!(
                "expected durable lifecycle event did not arrive; projection: {:?}; sessions: {:?}",
                self.engine.read_projection(session).await.unwrap(),
                self.engine.store().list_sessions().await.unwrap()
            );
        }
    }

    pub async fn archived(&self, handle: &str) {
        self.until(self.root, |p| super::team(p).archived.contains_key(handle))
            .await;
    }

    pub async fn idle(&self, child: SessionId, handle: &str) {
        self.until(child, |p| {
            p.session
                .messages
                .last()
                .is_some_and(|m| m.role == hya_proto::Role::Assistant && m.finish.is_some())
        })
        .await;
        self.until(self.root, |p| {
            super::team(p)
                .roster
                .get(handle)
                .is_some_and(|r| r.status == RosterStatus::Idle)
        })
        .await;
    }

    pub async fn trigger(&self, tag: &str) {
        assert!(matches!(tag, "agent_archived" | "agent_restarted"));
        let mut db = SqliteConnection::connect(&format!(
            "sqlite://{}",
            self.dir.join("events.db").display()
        ))
        .await
        .unwrap();
        sqlx::query(&format!("CREATE TRIGGER m4_reject BEFORE INSERT ON event_log WHEN json_extract(NEW.payload, '$.kind') = '{tag}' BEGIN SELECT RAISE(ABORT, 'M4 injected {tag}'); END")).execute(&mut db).await.unwrap();
    }

    pub async fn heal(&self) {
        let mut db = SqliteConnection::connect(&format!(
            "sqlite://{}",
            self.dir.join("events.db").display()
        ))
        .await
        .unwrap();
        sqlx::query("DROP TRIGGER m4_reject")
            .execute(&mut db)
            .await
            .unwrap();
    }

    pub async fn claim_epoch(&self, child: SessionId) -> i64 {
        let mut db = SqliteConnection::connect(&format!(
            "sqlite://{}",
            self.dir.join("events.db").display()
        ))
        .await
        .unwrap();
        sqlx::query_scalar(
            "SELECT epoch FROM bundle_claim WHERE bundle = 'hya/session-fence' AND claim_key = ?",
        )
        .bind(child.to_string())
        .fetch_one(&mut db)
        .await
        .unwrap()
    }

    pub async fn shutdown(&mut self) {
        tokio::time::timeout(BOUND, self.built.shutdown())
            .await
            .expect("runtime shutdown exceeded ending bound")
            .unwrap();
    }

    /// Run the Workflow `m4` and return its raw `/command` `started` reply.
    pub async fn workflow(&self, nodes: &str, graph: &str) -> serde_json::Value {
        let directory = self.dir.join(".hya/workflows");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("m4.hya.md"), format!("---\nkind: Workflow\nname: m4\ndescription: Lifecycle fixture\nnodes:\n{nodes}---\nflowchart TD\n{graph}\n")).unwrap();
        let outcome = tokio::time::timeout(
            BOUND,
            self.built
                .engine()
                .invoke_bundle_api(hya_engine::BundleApiCall {
                    bundle: "hya/workflow".to_owned(),
                    method: hya_engine::ApiMethod::Post,
                    session: Some(self.root),
                    path: "/command".to_owned(),
                    query: BTreeMap::new(),
                    body: serde_json::json!({
                        "run": {
                            "name": "m4",
                            "delivery": "finished"
                        }
                    }),
                }),
        )
        .await
        .expect("Workflow exceeded fixture deadline")
        .unwrap();
        assert_eq!(outcome.status, 200, "{}", outcome.body);
        outcome.body["started"].clone()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn output(state: &ToolPartState) -> &Value {
    match state {
        ToolPartState::Completed { output, .. } => output,
        _ => panic!("tool failed: {state:?}"),
    }
}

pub async fn request_for(
    rx: &mut broadcast::Receiver<Request>,
    session: SessionId,
) -> CompletionRequest {
    tokio::time::timeout(BOUND, async {
        loop {
            let request = rx.recv().await.unwrap();
            if request.session == session {
                return request.completion;
            }
        }
    })
    .await
    .expect("provider request not observed")
}

/// Config environment is read by the real builder. Re-exec one test instead
/// of mutating process environment while Tokio/plugin threads are running.
pub fn isolated_config(test: &str, entries: &[(&str, &str)]) -> bool {
    isolated_config_in("resident_lifecycle", test, entries)
}

/// [`isolated_config`] for a test of `module`.
pub fn isolated_config_in(module: &str, test: &str, entries: &[(&str, &str)]) -> bool {
    if std::env::var("HYA_M4_CONFIG_CHILD").as_deref() == Ok(test) {
        return false;
    }
    let mut command = std::process::Command::new("timeout");
    command
        .arg("45")
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::{test}"),
            "--include-ignored",
            "--test-threads=1",
            "--nocapture",
        ])
        .env("HYA_M4_CONFIG_CHILD", test);
    if entries
        .iter()
        .any(|(key, _)| matches!(*key, "XDG_DATA_HOME" | "XDG_CONFIG_HOME"))
    {
        command.env_remove("HYA_HOME");
    }
    let result = command.envs(entries.iter().copied()).output().unwrap();
    assert!(
        result.status.success(),
        "isolated configuration failed ({:?}):\n{}\n{}",
        result.status.code(),
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    true
}

/// This branch runs only in a disposable copy of this integration-test binary.
/// The parent kills it after the socket handshake, giving startup recovery an
/// actual crashed runtime instead of manually editing claims or resume rows.
pub async fn crash_seed_if_requested(test: &str, queue_main: bool) {
    use tokio::io::AsyncWriteExt;
    if std::env::var("HYA_M4_CRASH_SEED").as_deref() != Ok(test) {
        return;
    }
    let h = Harness::open(
        PathBuf::from(std::env::var_os("HYA_M4_CRASH_DIR").unwrap()),
        None,
        Vec::new(),
    )
    .await;
    if queue_main {
        let gate = Arc::new(Gate::default());
        let first = h.provider.script(vec![Round::unfinished("A before crash")]);
        let second = h.provider.script(vec![Round::unfinished("B before crash")]);
        let turn = h
            .lead_turn(vec![
                Round::tool("task", json!({"tasks": [
                    {"description":"A", "prompt":first, "subagent_type":"hya-task", "model":"fake"},
                    {"description":"B", "prompt":second, "subagent_type":"hya-task", "model":"fake"},
                ]})),
                Round::text("ROOT_BEFORE_CRASH").stream_gated(gate.clone()),
            ])
            .await;
        gate.arrived().await;
        let team = super::team(&h.engine.read_projection(h.root).await.unwrap());
        let members = team
            .roster
            .iter()
            .filter(|(_, r)| r.session != h.root)
            .map(|(handle, r)| (r.session, handle.clone()))
            .collect::<Vec<_>>();
        assert_eq!(members.len(), 2);
        for (child, handle) in &members {
            h.idle(*child, handle).await;
        }
        super::send(&h.engine, members[0].0, "main", "QUEUED_BEFORE_RESTORE")
            .await
            .unwrap();
        let state = hya_server::AppState::new(h.engine.clone(), Arc::new(h.agent.clone()));
        state
            .stop_for_restart(Duration::from_secs(5))
            .await
            .unwrap();
        turn.await.unwrap().unwrap();
        assert!(
            h.engine
                .store()
                .list_pending_resumes()
                .await
                .unwrap()
                .iter()
                .any(|row| row.session == h.root),
            "stop_for_restart must seed the root's restore obligation"
        );
    } else {
        let (a, first) = h.spawn(vec![Round::unfinished("A before crash")]).await;
        h.idle(a, &first).await;
        let (b, second) = h.spawn(vec![Round::unfinished("B before crash")]).await;
        h.idle(b, &second).await;
    }
    let mut ready = tokio::net::TcpStream::connect(std::env::var("HYA_M4_CRASH_READY").unwrap())
        .await
        .unwrap();
    ready
        .write_all(format!("{}\n", h.root).as_bytes())
        .await
        .unwrap();
    std::future::pending::<()>().await;
}

struct CrashChild(std::process::Child);

impl Drop for CrashChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub async fn crashed_team(test: &str) -> Harness {
    crashed_team_in("resident_lifecycle", test).await
}

/// The public installed-Bundle route supplies a real executable sidecar.
pub async fn install_sidecar_bundle() {
    let control =
        PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()).join("m4-sidecar-control.json");
    let control = serde_json::to_string(&control.to_string_lossy()).unwrap();
    let prepared = hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(
        "m4-sidecar",
        vec![
            hya_bundle::SourceFile::new(
                "bundle.hya.md",
                br#"---
kind: Bundle
schema_version: 2
identity: { id: hya/m4-sidecar, version: 1.0.0, publisher: hya-tests }
runtime:
  kind: js
  mode: managed
  entry: extensions/runtime.js
resources:
  tools:
    - { id: echo, path: extensions/runtime.js }
agents:
  - id: m4-sidecar-worker
    role: subagent
    resource_view:
      allow:
        - bundle:hya/m4-sidecar/tool/echo
        - harness:tool/report
---
You are the lifecycle sidecar worker.
"#,
            ),
            hya_bundle::SourceFile::new(
                "extensions/runtime.js",
                r#"import { connect } from "node:net";
const controlFile = CONTROL_FILE;
async function controlProcess() {
  if (!(await Bun.file(controlFile).exists())) return;
  const config = await Bun.file(controlFile).json();
  if (config.refuse_start) throw new Error("M4 sidecar start failure");
  const socket = connect({ host: "127.0.0.1", port: config.port });
  await new Promise((resolve, reject) => {
    socket.once("connect", resolve);
    socket.once("error", reject);
  });
  socket.write(JSON.stringify({ role: "main", pid: process.pid, path: import.meta.url }) + "\n");
  let readyResolve;
  const readyPromise = config.hold_ready ? new Promise((resolve) => { readyResolve = resolve; }) : Promise.resolve();
  let buf = "";
  socket.on("data", (chunk) => {
    buf += chunk.toString("utf8");
    for (const line of buf.split("\n")) {
      const cmd = line.trim();
      if (cmd === "release" && readyResolve) {
        readyResolve();
        readyResolve = undefined;
      } else if (cmd === "die") {
        process.exit(17);
      }
    }
    buf = buf.slice(buf.lastIndexOf("\n") + 1);
  });
  socket.on("end", () => process.exit(0));
  await readyPromise;
}
export default {
  id: "runtime",
  server: async () => {
    await controlProcess();
    return { tool: { echo: {
    description: "M4 sidecar echo",
    args: { type: "object", properties: {} },
    execute: async () => "sidecar echo",
    } } };
  },
};
"#
                .replace("CONTROL_FILE", &control)
                .into_bytes(),
            ),
        ],
    ))
    .unwrap();
    let path = hya_app::bundle_registry_path();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let registry = hya_app::bundle_registry::BundleRegistry::connect(path.to_str().unwrap())
        .await
        .unwrap();
    registry
        .install(
            &[],
            hya_app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
            hya_app::bundle_registry::BundleInstallCandidate {
                source_digest: [53; 32],
                prepared_digest: prepared.digest().to_string(),
                prepared_bytes: prepared.bytes().to_vec(),
                installed_at: 1,
            },
        )
        .await
        .unwrap();
}

struct TestDirectory(PathBuf);

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn isolated_sidecar_config(test: &str) -> bool {
    isolated_sidecar_config_in("resident_lifecycle", test)
}

/// [`isolated_sidecar_config`] for a test of `module`.
pub fn isolated_sidecar_config_in(module: &str, test: &str) -> bool {
    if std::env::var("HYA_M4_CONFIG_CHILD").as_deref() == Ok(test) {
        return false;
    }
    let directory =
        TestDirectory(std::env::temp_dir().join(format!("hya-m4-sidecar-{}", SessionId::new())));
    std::fs::create_dir(&directory.0).unwrap();
    let path = directory.0.to_str().unwrap();
    isolated_config_in(
        module,
        test,
        &[
            ("XDG_DATA_HOME", path),
            ("XDG_CONFIG_HOME", path),
            ("HYA_M4_SIDECAR_TEST", "1"),
        ],
    )
}

/// Controls actual activation processes through a socket, not a private
/// supervisor handle.
pub struct SidecarControl {
    listener: tokio::net::TcpListener,
    sockets: Vec<(String, tokio::net::TcpStream)>,
    greetings: Vec<Value>,
}

impl SidecarControl {
    pub async fn new() -> Self {
        Self::new_with_hold_ready(false).await
    }

    pub async fn new_holding_ready() -> Self {
        Self::new_with_hold_ready(true).await
    }

    async fn new_with_hold_ready(hold_ready: bool) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config =
            json!({"port": listener.local_addr().unwrap().port(), "hold_ready": hold_ready});
        let path = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap())
            .join("m4-sidecar-control.json");
        std::fs::write(path, config.to_string()).unwrap();
        Self {
            listener,
            sockets: Vec::new(),
            greetings: Vec::new(),
        }
    }

    pub async fn release_ready(&mut self) {
        use tokio::io::AsyncWriteExt;
        let (_, socket) = self
            .sockets
            .iter_mut()
            .find(|(role, _)| role == "main")
            .expect("no main sidecar socket connected");
        socket.write_all(b"release\n").await.unwrap();
    }

    pub async fn started(&mut self) {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let result = tokio::time::timeout(BOUND, async {
            while !self.sockets.iter().any(|(role, _)| role == "main") {
                let (socket, _) = self.listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                let hello: Value = serde_json::from_str(&line).unwrap();
                let role = hello["role"].as_str().unwrap();
                let role = if hello["path"].as_str().unwrap().contains("/activations/") {
                    role.to_string()
                } else {
                    format!("global-{role}")
                };
                let pid = hello["pid"].as_u64().unwrap();
                let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
                std::fs::write(data.join(format!("m4-{role}-{pid}.pid")), pid.to_string()).unwrap();
                self.greetings.push(hello);
                self.sockets.push((role, socket.into_inner()));
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "activation sidecar control did not connect: {:?}",
            self.greetings
        );
    }

    pub async fn die(&mut self) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let index = self
            .sockets
            .iter()
            .position(|(role, _)| role == "main")
            .unwrap();
        let (_, mut socket) = self.sockets.remove(index);
        socket.write_all(b"die\n").await.unwrap();
        tokio::time::timeout(BOUND, socket.read_to_end(&mut Vec::new()))
            .await
            .unwrap()
            .unwrap();
    }

    /// The live activation process exits without being told to: the host
    /// stopped it.
    pub async fn stopped(&mut self) {
        use tokio::io::AsyncReadExt;
        let index = self
            .sockets
            .iter()
            .position(|(role, _)| role == "main")
            .unwrap();
        let (_, mut socket) = self.sockets.remove(index);
        tokio::time::timeout(BOUND, socket.read_to_end(&mut Vec::new()))
            .await
            .expect("the host did not stop the activation sidecar")
            .unwrap();
    }

    pub async fn shutdown(&mut self) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (_, mut socket) in self.sockets.drain(..) {
            let _ = socket.shutdown().await;
            let ended = tokio::time::timeout(BOUND, socket.read_to_end(&mut Vec::new()))
                .await
                .expect("controlled sidecar did not exit");
            if let Err(error) = ended {
                assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
            }
        }
    }
}

/// [`crashed_team`] for a test of `module`.
pub async fn crashed_team_in(module: &str, test: &str) -> Harness {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let dir = std::env::temp_dir().join(format!("hya-m4-crash-{}", SessionId::new()));
    std::fs::create_dir(&dir).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let log = std::fs::File::create(dir.join("seed.log")).unwrap();
    let mut child = CrashChild(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{module}::{test}"),
                "--include-ignored",
                "--test-threads=1",
                "--nocapture",
            ])
            .env("HYA_M4_CRASH_SEED", test)
            .env("HYA_M4_CRASH_DIR", &dir)
            .env(
                "HYA_M4_CRASH_READY",
                listener.local_addr().unwrap().to_string(),
            )
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    std::fs::write(dir.join("seed.pid"), child.0.id().to_string()).unwrap();
    let root = tokio::time::timeout(Duration::from_secs(20), async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut line = String::new();
        BufReader::new(socket).read_line(&mut line).await.unwrap();
        line.trim().parse::<SessionId>().unwrap()
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "crash fixture did not become ready: {}",
            std::fs::read_to_string(dir.join("seed.log")).unwrap()
        )
    });
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    drop(child);
    Harness::open(dir, Some(root), Vec::new()).await
}

/// Installs `hya/m4-sidecar-probe`: agent `m4-sidecar-probe` with the
/// sidecar tool `echo` and the sidecar hooks `event`,
/// `tool.execute.before` (adds `hooked: true`), and `tool.execute.after`.
/// Each process connects to [`SidecarControl`], appends what it does to
/// [`take_probe_log`], and reads [`set_probe`] each time: `{"die": "event" |
/// "before" | "after"}` exits inside that hook, `{"drift": true}` makes a
/// starting process declare no tools or hooks.
pub async fn install_sidecar_probe_bundle() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    let data = serde_json::to_string(&data.to_string_lossy()).unwrap();
    let prepared = hya_bundle_prepare::prepare_package(hya_bundle::BundleSource::new(
        "m4-sidecar-probe",
        vec![
            hya_bundle::SourceFile::new(
                "bundle.hya.md",
                br#"---
kind: Bundle
schema_version: 2
identity: { id: hya/m4-sidecar-probe, version: 1.0.0, publisher: hya-tests }
runtime:
  kind: js
  mode: managed
  entry: extensions/runtime.js
resources:
  tools:
    - { id: echo, path: extensions/runtime.js }
  hooks:
    - { id: event, path: extensions/runtime.js }
    - { id: tool.execute.before, path: extensions/runtime.js }
    - { id: tool.execute.after, path: extensions/runtime.js }
agents:
  - id: m4-sidecar-probe
    role: subagent
    resource_view:
      allow:
        - bundle:hya/m4-sidecar-probe/tool/echo
        - harness:tool/report
    hook_refs: [event, tool.execute.after, tool.execute.before]
---
You are the sidecar probe worker.
"#,
            ),
            hya_bundle::SourceFile::new(
                "extensions/runtime.js",
                r#"import { connect } from "node:net";
import { appendFileSync, existsSync, readFileSync } from "node:fs";
const data = DATA_DIR;
const read = (name) =>
  existsSync(`${data}/${name}`) ? JSON.parse(readFileSync(`${data}/${name}`, "utf8")) : {};
const record = (entry) =>
  appendFileSync(`${data}/m4-sidecar-probe.jsonl`, JSON.stringify({ pid: process.pid, ...entry }) + "\n");
const dieIn = (stage) => {
  if (read("m4-sidecar-probe.json").die !== stage) return;
  record({ died: stage });
  process.exit(17);
};
async function controlProcess() {
  const config = read("m4-sidecar-control.json");
  if (!config.port) return;
  const socket = connect({ host: "127.0.0.1", port: config.port });
  await new Promise((resolve, reject) => {
    socket.once("connect", resolve);
    socket.once("error", reject);
  });
  socket.write(JSON.stringify({ role: "main", pid: process.pid, path: import.meta.url }) + "\n");
  let readyResolve;
  const readyPromise = config.hold_ready ? new Promise((resolve) => { readyResolve = resolve; }) : Promise.resolve();
  let buf = "";
  socket.on("data", (chunk) => {
    buf += chunk.toString("utf8");
    for (const line of buf.split("\n")) {
      const cmd = line.trim();
      if (cmd === "release" && readyResolve) {
        readyResolve();
        readyResolve = undefined;
      } else if (cmd === "die") {
        process.exit(17);
      }
    }
    buf = buf.slice(buf.lastIndexOf("\n") + 1);
  });
  socket.on("end", () => process.exit(0));
  await readyPromise;
}
export default {
  id: "runtime",
  server: async () => {
    await controlProcess();
    const drift = read("m4-sidecar-probe.json").drift === true;
    record({ started: { drift } });
    if (drift) return { tool: {} };
    return {
      event: async (envelope) => {
        record({ event: envelope.event.session ?? null });
        dieIn("event");
      },
      "tool.execute.before": async (params) => {
        record({ before: params.session });
        dieIn("before");
        return { input: { ...params.input, hooked: true } };
      },
      "tool.execute.after": async (params) => {
        record({ after: params.session });
        dieIn("after");
      },
      tool: { echo: {
        description: "M4 probe echo",
        args: { type: "object", properties: {} },
        execute: async (input) => {
          record({ execute: input });
          return "probe echo";
        },
      } },
    };
  },
};
"#
                .replace("DATA_DIR", &data)
                .into_bytes(),
            ),
        ],
    ))
    .unwrap();
    let path = hya_app::bundle_registry_path();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let registry = hya_app::bundle_registry::BundleRegistry::connect(path.to_str().unwrap())
        .await
        .unwrap();
    registry
        .install(
            &[],
            hya_app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
            hya_app::bundle_registry::BundleInstallCandidate {
                source_digest: [54; 32],
                prepared_digest: prepared.digest().to_string(),
                prepared_bytes: prepared.bytes().to_vec(),
                installed_at: 1,
            },
        )
        .await
        .unwrap();
}

/// Replace the probe's control (`{}` for a healthy probe).
pub fn set_probe(config: &Value) {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    std::fs::write(data.join("m4-sidecar-probe.json"), config.to_string()).unwrap();
}

/// What the probe processes recorded, in order; the log is emptied.
pub fn take_probe_log() -> Vec<Value> {
    let path =
        PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()).join("m4-sidecar-probe.jsonl");
    let log = std::fs::read_to_string(&path).unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    log.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
