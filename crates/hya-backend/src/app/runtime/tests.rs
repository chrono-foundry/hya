#![allow(clippy::unwrap_used, clippy::expect_used)]
use crate::tool::ToolRegistry;
use futures::future::BoxFuture;

use super::*;
use crate::app::bundle_registry::{
    BundleInstallCandidate, BundleInstallOutcome, BundleRegistry, NamespaceInstallPolicy,
};
use crate::app::bundle_runtime::sidecar::environment::validate_bundle_sidecar_skills;
use crate::app::bundle_runtime::sidecar::{
    bind_bundle_sidecar_tools, materialize_bundle_sidecar_resources, validate_bundle_sidecar_hooks,
};
use crate::app::test_env::{EnvGuard, StableEnvGuard};
use crate::bundle::prepare::prepare_package;
use crate::bundle::{
    AgentRole, Bundle, BundleIdentity, BundleSource, ModelPolicy, PreparedAgent, PreparedResource,
    ResourceView, SourceFile,
};
use crate::engine::CategoryEntry;
use crate::engine::CreateSession;
use crate::engine::{SidecarEnvironment, SidecarLifecycle, SidecarStart};
use crate::plugin::PluginContributionSet;
use crate::plugin::config::ProcessLaunch;
use crate::plugin::messages::{
    ActivationLifecycle, ActivationMetadata, HookName, HookRegistration, METHOD_TOOL_CALL,
    PluginKindWire, ToolCallParams, ToolInfo,
};
use crate::plugin::protocol::Frame;
use crate::plugin::{PluginHost, PreparedPlugin};
use crate::provider::{Capabilities, CompletionRequest, EventStream, Provider, ProviderError};
use crate::provider_test_support::{FakeProvider, FakeStep};
use crate::tool::{
    InteractionPlane, Mode, PermissionModel, PermissionPlane, PermissionRules, Rule, Tool, ToolCtx,
    ToolError, ToolOperation, ToolPermission,
};
use async_trait::async_trait;
use hya_native_v3_wire::domain::{
    Event, FinishReason, MessageId, OwnerRunId, ToolName, ToolSchema,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::AsyncBufReadExt;
use tokio_util::sync::CancellationToken;

/// Every enabled first-party bundle's tools plus the bare tools, through the
/// production composition path.
fn full_tools() -> ToolRegistry {
    bare_tool_registry()
}

fn to_agent_catalog(bundles: BundleCatalog) -> AgentCatalog {
    AgentCatalog::new(Arc::new(bundles)).expect("valid agent catalog")
}

fn agent_bundles(bundles: impl IntoIterator<Item = Bundle>) -> Vec<Bundle> {
    bundles.into_iter().collect()
}

struct RuntimeMarker(&'static str);

impl Tool for RuntimeMarker {
    fn name(&self) -> &str {
        self.0
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new(self.0),
            description: format!("{} runtime marker", self.0),
            input_schema: json!({ "type": "object" }),
            output_schema: None,
        }
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCtx,
        _input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move { Ok(json!({ "ok": true })) })
    }
}

struct ToolViewProvider {
    inner: FakeProvider,
    requests: Arc<std::sync::Mutex<Vec<CompletionRequest>>>,
}

#[async_trait]
impl Provider for ToolViewProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
        self.inner.capabilities(model)
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.requests.lock().unwrap().push(request.clone());
        self.inner.stream(request, session, message).await
    }
}

fn tempdir() -> PathBuf {
    static NEXT_TEMP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let serial = NEXT_TEMP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "hya-app-runtime-test-{nanos}-{serial}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_skill(dir: &Path, name: &str, description: &str, body: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}"),
    )
    .unwrap();
}

fn mcp_fixture() -> Vec<String> {
    vec![
        "python3".to_string(),
        "-c".to_string(),
        r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if "id" not in req:
        continue
    if req["method"] == "initialize":
        result = {"capabilities": {}}
    elif req["method"] == "tools/list":
        result = {"tools": [{"name":"ping","description":"Ping","inputSchema":{"type":"object"}}]}
    else:
        result = {"content":{"ok":True},"isError":False}
    print(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":result}), flush=True)
"#
        .to_string(),
    ]
}

fn plugin_fixture(id: &str) -> Vec<String> {
    vec![
        "python3".to_string(),
        "-c".to_string(),
        format!(
            r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if req.get("method") == "initialize":
        result = {{
            "protocol_version":1,
            "plugin":{{"id":"{id}","version":"1","kind":"rust"}},
            "hooks":[],
            "tools":[{{"name":"plugin_ping","description":"Ping","inputSchema":{{"type":"object"}}}}]
        }}
        print(json.dumps({{"jsonrpc":"2.0","id":req["id"],"result":result}}), flush=True)
    elif req.get("method") == "shutdown":
        print(json.dumps({{"jsonrpc":"2.0","id":req["id"],"result":{{}}}}), flush=True)
        sys.exit(0)
    elif "id" in req:
        print(json.dumps({{"jsonrpc":"2.0","id":req["id"],"result":{{"ok":True,"output":{{}}}}}}), flush=True)
"#
        ),
    ]
}

async fn engine_with_catalog(catalog: Arc<AgentCatalog>) -> SessionEngine {
    let runtime = Arc::new(RuntimeRegistry::from_snapshot(
        full_tools().snapshot(),
        catalog,
    ));
    let (permission, _rx) = PermissionPlane::new(PermissionRules::default());
    SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(DevProvider::new()))),
        runtime,
        permission,
        EventBus::default(),
    )
}

fn catalog_with_agents(stable_ids: &[&str]) -> Arc<AgentCatalog> {
    let bundles = stable_ids
        .iter()
        .map(|stable_id| Bundle {
            check: None,
            tui: None,
            format_version: 5,
            identity: BundleIdentity {
                id: format!("hya/recovery-resolution-{stable_id}"),
                version: "0.0.0".to_string(),
                publisher: "hya-tests".to_string(),
            },
            namespace: None,
            overrides: None,
            tool_plane: crate::bundle::BundleToolPlane::InternalPublic,
            digest: format!("test-only-{stable_id}"),
            agents: vec![PreparedAgent {
                private: false,
                id: AgentName::new(*stable_id),
                description: None,
                role: AgentRole::Main,
                color: None,
                prompt: Some(format!("{stable_id} recovery prompt")),
                prompt_source: None,
                prompt_digest: None,
                model_policy: ModelPolicy::default(),
                workdir: None,
                resource_view: ResourceView::default(),
                can_spawn: Vec::new(),
                hook_refs: Vec::new(),
                advertise: Vec::new(),
                handoff: crate::bundle::HandoffPolicy::Model,
            }],
            tools: Vec::new(),
            skills: Vec::new(),
            mcp: Vec::new(),
            hooks: Vec::new(),
            extensions: Vec::new(),
            schemas: vec![],
            process: None,
            apis: vec![],
            commands: Vec::new(),
            runtime: None,
            permission_modes: vec![],
            cli: Vec::new(),
            requires: Vec::new(),
            default_agent: None,
        })
        .collect::<Vec<_>>();
    Arc::new(to_agent_catalog(
        BundleCatalog::from_prepared(&bundles).expect("valid recovery catalog"),
    ))
}

fn activation_sidecar_fixture(hooks: &str) -> String {
    r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    method = req.get("method")
    if method == "initialize":
        result = {
            "protocol_version": 1,
            "plugin": {"id": "bundle-sidecar", "version": "0.1.0", "kind": "bun"},
            "hooks": __HOOKS__,
            "tools": [{"name": "echo", "description": "sidecar echo", "inputSchema": {"type": "object"}}],
            "workspaceAdapters": []
        }
        print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": result}), flush=True)
    elif method == "tool/call":
        print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {"ok": True, "output": "echo", "time_ms": 0}}), flush=True)
    elif method == "shutdown":
        print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": True}), flush=True)
        break
"#
        .replace("__HOOKS__", hooks)
}

fn sidecar_test_ctx(root: &Path) -> ToolCtx {
    let session = SessionId::new();
    let (permission, _permission_rx) = PermissionPlane::new(PermissionRules::new(vec![Rule::new(
        Action::Tool,
        "*",
        Mode::Allow,
    )]));
    let (interaction, _interaction_rx) = InteractionPlane::new();
    let mut ctx = ToolCtx::new(
        root.to_path_buf(),
        permission.for_session(session),
        Default::default(),
    );
    ctx.interaction = interaction.for_session(session);
    ctx.session = Some(session);
    ctx
}

fn materialized_resource(
    marker: &str,
    kind: &str,
    local_id: &str,
    source_path: &str,
) -> PreparedResource {
    PreparedResource {
        local_id: local_id.to_string(),
        stable_id: format!("bundle:hya/materialized/{kind}/{local_id}"),
        source_path: source_path.to_string(),
        digest: format!("{marker}-{source_path}-digest"),
        content: format!("{marker} {source_path}\n"),
        binary_base64: None,
        aliases: Vec::new(),
        overrides: None,
    }
}

fn materialized_bundle(marker: &str) -> Bundle {
    let mut resource_view = ResourceView::default();
    resource_view.allow.push("echo".to_string());
    Bundle {
        check: None,
        tui: None,
        format_version: 5,
        identity: BundleIdentity {
            id: "hya/materialized".to_string(),
            version: "0.0.0".to_string(),
            publisher: "hya-tests".to_string(),
        },
        namespace: None,
        overrides: None,
        tool_plane: crate::bundle::BundleToolPlane::InternalPublic,
        digest: format!("{marker}-bundle-digest"),
        agents: vec![PreparedAgent {
            private: false,
            id: AgentName::new("worker"),
            description: None,
            role: AgentRole::Child,
            color: None,
            prompt: Some(format!("{marker} worker prompt")),
            prompt_source: None,
            prompt_digest: None,
            model_policy: ModelPolicy::default(),
            workdir: None,
            resource_view,
            can_spawn: Vec::new(),
            hook_refs: vec!["bundle:hya/materialized/hook/event".to_string()],
            advertise: Vec::new(),
            handoff: crate::bundle::HandoffPolicy::Model,
        }],
        tools: vec![materialized_resource(
            marker,
            "tool",
            "echo",
            "extensions/runtime.js",
        )],
        skills: Vec::new(),
        mcp: Vec::new(),
        hooks: vec![materialized_resource(
            marker,
            "hook",
            "event",
            "extensions/runtime.js",
        )],
        extensions: vec![materialized_resource(
            marker,
            "extension",
            "runtime",
            "extensions/runtime.js",
        )],
        schemas: vec![],
        process: None,
        apis: vec![],
        commands: Vec::new(),
        runtime: None,
        permission_modes: vec![],
        cli: Vec::new(),
        requires: Vec::new(),
        default_agent: None,
    }
}

fn materialized_tool_bundle(marker: &str) -> Bundle {
    let mut bundle = materialized_bundle(marker);
    bundle.hooks.clear();
    bundle.agents[0].hook_refs.clear();
    bundle
}

fn disjoint_materialized_bundle(marker: &str) -> Bundle {
    let alpha_path = "extensions/alpha.js";
    let beta_path = "extensions/beta.js";
    let alpha_tool = materialized_resource(marker, "tool", "echo", alpha_path);
    let alpha_hook = materialized_resource(marker, "hook", "event", alpha_path);
    let alpha_extension = materialized_resource(marker, "extension", "alpha", alpha_path);
    let beta_tool = materialized_resource(marker, "tool", "beta", beta_path);
    let beta_hook = materialized_resource(marker, "hook", "tool.execute.before", beta_path);
    let beta_extension = materialized_resource(marker, "extension", "beta", beta_path);
    Bundle {
        check: None,
        tui: None,
        format_version: 5,
        identity: BundleIdentity {
            id: "hya/materialized".to_string(),
            version: "0.0.0".to_string(),
            publisher: "hya-tests".to_string(),
        },
        namespace: None,
        overrides: None,
        tool_plane: crate::bundle::BundleToolPlane::InternalPublic,
        digest: format!("{marker}-disjoint-bundle-digest"),
        agents: vec![PreparedAgent {
            private: false,
            id: AgentName::new("alpha"),
            description: None,
            role: AgentRole::Child,
            color: None,
            prompt: Some(format!("{marker} alpha prompt")),
            prompt_source: None,
            prompt_digest: None,
            model_policy: ModelPolicy::default(),
            workdir: None,
            resource_view: ResourceView {
                allow: vec![alpha_tool.stable_id.clone()],
                ..ResourceView::default()
            },
            can_spawn: Vec::new(),
            hook_refs: vec![alpha_hook.stable_id.clone()],
            advertise: Vec::new(),
            handoff: crate::bundle::HandoffPolicy::Model,
        }],
        tools: vec![alpha_tool, beta_tool],
        skills: Vec::new(),
        mcp: Vec::new(),
        hooks: vec![alpha_hook, beta_hook],
        extensions: vec![alpha_extension, beta_extension],
        schemas: vec![],
        process: None,
        apis: vec![],
        commands: Vec::new(),
        runtime: None,
        permission_modes: vec![],
        cli: Vec::new(),
        requires: Vec::new(),
        default_agent: None,
    }
}

fn disjoint_materialized_bundles(marker: &str) -> Vec<Bundle> {
    let alpha = disjoint_materialized_bundle(marker);
    let mut beta = alpha.clone();
    beta.identity.id = "hya/materialized-beta".to_string();
    beta.digest = format!("{marker}-beta-bundle-digest");
    let beta_tool = format!("bundle:{}/tool/beta", beta.identity.id);
    let beta_hook = format!("bundle:{}/hook/tool.execute.before", beta.identity.id);
    beta.tools = vec![PreparedResource {
        stable_id: beta_tool.clone(),
        ..alpha.tools[1].clone()
    }];
    beta.hooks = vec![PreparedResource {
        stable_id: beta_hook.clone(),
        ..alpha.hooks[1].clone()
    }];
    beta.extensions = vec![PreparedResource {
        stable_id: format!("bundle:{}/extension/beta", beta.identity.id),
        ..alpha.extensions[1].clone()
    }];
    beta.agents[0] = PreparedAgent {
        private: false,
        id: AgentName::new("beta"),
        prompt: Some(format!("{marker} beta prompt")),
        resource_view: ResourceView {
            allow: vec![beta_tool],
            ..ResourceView::default()
        },
        hook_refs: vec![beta_hook],
        ..alpha.agents[0].clone()
    };
    let mut alpha_only = alpha;
    alpha_only.tools.truncate(1);
    alpha_only.hooks.truncate(1);
    alpha_only.extensions.truncate(1);
    vec![alpha_only, beta]
}

fn set_materialized_extension_content(bundle: &mut Bundle, content: String) {
    let digest = format!(
        "materialized-content-{:x}",
        Sha256::digest(content.as_bytes())
    );
    for resource in bundle
        .tools
        .iter_mut()
        .chain(bundle.hooks.iter_mut())
        .chain(bundle.extensions.iter_mut())
    {
        resource.content = content.clone();
        resource.digest = digest.clone();
    }
}

fn materialized_bun_bundle(marker: &str) -> Bundle {
    let mut bundle = materialized_tool_bundle(marker);
    set_materialized_extension_content(
        &mut bundle,
        r#"
export default {
  id: "bundle-extension",
  server: async (input) => {
    if (input === null || typeof input !== "object" || Object.keys(input).length !== 0) {
      throw new Error("bundle extension received unexpected initialization input")
    }
    return {
      tool: {
        echo: {
          description: "bundle echo",
          execute: async () => "bundle-e2e",
        },
      },
    }
  },
}
"#
        .to_string(),
    );
    bundle
}

async fn prepared_sidecar_plugin(
    tools: &[ToolInfo],
    hooks: &[HookRegistration],
) -> (PluginHost, PreparedPlugin) {
    let declaration = json!({
        "protocol_version": 1,
        "plugin": {"id": "test", "version": "1", "kind": "bun"},
        "tools": tools, "hooks": hooks,
    });
    let script = format!(
        r#"
import json, sys
declaration = json.loads({declaration:?})
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req: continue
    result = declaration if req['method'] == 'initialize' else {{}}
    print(json.dumps({{'jsonrpc':'2.0', 'id':req['id'], 'result':result}}), flush=True)
    if req['method'] == 'shutdown': break
"#,
        declaration = declaration.to_string()
    );
    let host = PluginHost::connect(
        PluginSpec {
            id: "test".into(),
            kind: PluginKindWire::Bun,
            command: vec!["python3".into(), "-c".into(), script],
            timeout_ms: None,
            env: BTreeMap::new(),
            config: Default::default(),
            plugin_dir: None,
            launch: ProcessLaunch::Bundle {
                root: std::env::temp_dir(),
                activation: Some(ActivationMetadata {
                    activation_id: "test".into(),
                    lifecycle: ActivationLifecycle::Transient,
                }),
            },
        },
        host_info(),
        None,
    )
    .await
    .unwrap();
    let plugin = host.prepared_plugins().remove(0);
    (host, plugin)
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_stops_sources_retained_by_a_plugin_tool_and_a_retired_mcp_binding() {
    let _env = StableEnvGuard::new();
    let root = tempdir();
    let plugin_pid = root.join("plugin.pid");
    let mcp_pid = root.join("mcp.pid");
    let with_pid = |mut command: Vec<String>, path: &Path| {
        command[2] = format!(
            "import os\nfrom pathlib import Path\nPath({}).write_text(str(os.getpid()))\n{}",
            serde_json::to_string(path).unwrap(),
            command[2]
        );
        command
    };
    let (router, model) = offline_router(None);
    let agent = agent_with_model(&model, None);
    let mut built = build_session_engine(
        SessionStore::connect_memory().await.unwrap(),
        router,
        &agent,
        BTreeMap::from([(
            "owned".into(),
            McpServerConfig {
                command: with_pid(mcp_fixture(), &mcp_pid),
                ..Default::default()
            },
        )]),
        vec![PluginSpec {
            id: "owned".into(),
            kind: PluginKindWire::Rust,
            command: with_pid(plugin_fixture("owned"), &plugin_pid),
            timeout_ms: Some(1000),
            env: BTreeMap::new(),
            config: Default::default(),
            plugin_dir: None,
            launch: Default::default(),
        }],
        (
            InvocationPolicy::default(),
            config::EngineSettings::default(),
        ),
        EngineBuild {
            defer_mcp: false,
            defer_cached_services: false,
            pure: true,
            project_plugins: true,
        },
    )
    .await
    .unwrap();
    let runtime = built.engine().runtime_registry();
    let plugin_tool = runtime
        .bind_turn(&root)
        .unwrap()
        .resolve_tool("owned__plugin_ping")
        .unwrap();
    runtime
        .refresh(|candidate| {
            candidate.remove_sources(&std::collections::BTreeSet::from([
                crate::engine::RuntimeSourceId::plugin("owned"),
            ]));
            Ok(())
        })
        .unwrap();
    let mcp_binding = runtime.bind_turn(&root).unwrap();
    assert!(mcp_binding.resolve_tool("owned__plugin_ping").is_none());
    assert!(mcp_binding.resolve_tool("mcp__owned__ping").is_some());
    runtime
        .refresh(|candidate| {
            candidate.remove_sources(&std::collections::BTreeSet::from([
                crate::engine::RuntimeSourceId::mcp("owned"),
            ]));
            Ok(())
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), built.shutdown())
        .await
        .unwrap()
        .unwrap();
    for path in [&plugin_pid, &mcp_pid] {
        let pid: i32 = std::fs::read_to_string(path).unwrap().parse().unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    }
    let mut ctx = sidecar_test_ctx(&root);
    let (permission, _rx) = PermissionPlane::new(PermissionRules::new(vec![
        Rule::new(Action::Tool, "*", Mode::Allow),
        Rule::new(Action::Mcp, "*", Mode::Allow),
    ]));
    ctx.permission = permission;
    for tool in [
        plugin_tool,
        mcp_binding.resolve_tool("mcp__owned__ping").unwrap(),
    ] {
        assert!(tool.tool.execute(&ctx, json!({})).await.is_err());
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn built_shutdown_cancels_and_joins_deferred_mcp_preparation() {
    let _env = StableEnvGuard::new();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/sse", listener.local_addr().unwrap());
    let (entered, handshake) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut sse, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 4096];
        assert!(sse.read(&mut buffer).await.unwrap() > 0);
        sse.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: endpoint\ndata: /messages\n\n").await.unwrap();
        let (mut post, _) = listener.accept().await.unwrap();
        assert!(post.read(&mut buffer).await.unwrap() > 0);
        entered.send(()).unwrap();
        assert_eq!(sse.read(&mut buffer).await.unwrap(), 0);
    });
    let (router, model) = offline_router(None);
    let agent = agent_with_model(&model, None);
    let mut built = build_session_engine(
        SessionStore::connect_memory().await.unwrap(),
        router,
        &agent,
        BTreeMap::from([(
            "gated".into(),
            McpServerConfig {
                url: Some(endpoint),
                transport: Some("sse".into()),
                ..Default::default()
            },
        )]),
        Vec::new(),
        (
            InvocationPolicy::default(),
            config::EngineSettings::default(),
        ),
        EngineBuild {
            defer_mcp: true,
            defer_cached_services: false,
            pure: true,
            project_plugins: true,
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), handshake)
        .await
        .unwrap()
        .unwrap();
    assert!(!built.lifecycle.io_tasks.is_empty());
    tokio::time::timeout(Duration::from_secs(5), built.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!(built.lifecycle.tasks.is_empty());
    assert!(built.lifecycle.io_tasks.is_empty());
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn runtime_store_ownership_contention_and_startup_recovery() {
    let _env = StableEnvGuard::new();
    let dir = tempdir();
    let db = dir.join("sessions.db");
    let db_str = db.to_str().unwrap();

    // File-store owner contention in both strict and fallback policies.
    let held = open_runtime_store(db_str).await.unwrap();
    let strict_err = open_runtime_store(db_str).await.err().unwrap();
    let fallback_err = open_runtime_store_or_memory(db_str).await.err().unwrap();
    assert!(strict_err.is_owner_busy());
    assert!(fallback_err.is_owner_busy());
    let legacy_err = open_store(db_str).await.err().unwrap();
    assert!(matches!(
        legacy_err.downcast_ref::<crate::store::StoreError>(),
        Some(crate::store::StoreError::RuntimeOwnerBusy)
    ));
    let invalid_db = dir.join("directory.db");
    std::fs::create_dir(&invalid_db).unwrap();
    assert!(
        !open_runtime_store(invalid_db.to_str().unwrap())
            .await
            .err()
            .unwrap()
            .is_owner_busy()
    );
    drop(held);
    std::fs::remove_dir_all(dir).unwrap();

    // In-memory store: engine claims owner until shutdown, blocks concurrent rebuild,
    // closes crash-left turns & prior workflow runs on rebuild.
    let store = SessionStore::connect_memory().await.unwrap();
    let open_session = SessionId::new();
    store
        .append_event(
            open_session,
            &Event::MessageStarted {
                session: open_session,
                message: MessageId::new(),
                role: hya_native_v3_wire::domain::Role::Assistant,
                agent: None,
                model: None,
            },
        )
        .await
        .unwrap();

    let build = || {
        let store = store.clone();
        async move {
            let (router, model) = offline_router(None);
            let agent = agent_with_model(&model, None);
            build_session_engine(
                store,
                router,
                &agent,
                BTreeMap::new(),
                Vec::new(),
                (
                    InvocationPolicy::default(),
                    config::EngineSettings::default(),
                ),
                crate::app::EngineBuild {
                    pure: true,
                    ..Default::default()
                },
            )
            .await
        }
    };
    let mut first = build().await.unwrap();
    let first_owner = first.engine().runtime_owner();
    let recovered_msg = first
        .engine()
        .read_projection(open_session)
        .await
        .unwrap()
        .session
        .messages
        .remove(0);
    assert_eq!(recovered_msg.finish, Some(FinishReason::Cancelled));
    assert_eq!(recovered_msg.cause, Some(FinishCause::Interrupted));

    // Concurrent build on the same store fails with RuntimeOwnerBusy.
    let busy = match build().await {
        Ok(mut second) => {
            second.shutdown().await.unwrap();
            first.shutdown().await.unwrap();
            panic!("concurrent engine must not claim an owned store");
        }
        Err(err) => err,
    };
    assert!(matches!(
        busy.downcast_ref::<crate::store::StoreError>(),
        Some(crate::store::StoreError::RuntimeOwnerBusy)
    ));

    first.shutdown().await.unwrap();
    let mut next = build().await.unwrap();
    // Repeated shutdown on old owner must not release `next`'s ownership claim.
    first.shutdown().await.unwrap();
    assert!(matches!(
        store.claim_runtime_owner(OwnerRunId::new()),
        Err(crate::store::StoreError::RuntimeOwnerBusy)
    ));
    assert_ne!(next.engine().runtime_owner(), first_owner);
    next.shutdown().await.unwrap();
    store.claim_runtime_owner(OwnerRunId::new()).unwrap();
}

#[tokio::test]
async fn resolve_runtime_config_permission_and_reasoning() {
    let dir = tempdir();
    let _env = EnvGuard::with_home(&dir, &dir);
    let config_path = dir.join("hya/config.toml");

    // 1. Missing config -> offline fallback + offline notice data.
    let missing = resolve_runtime(None, RuntimeFlags::default())
        .await
        .unwrap();
    assert_eq!(missing.model, "hya/offline");
    let notice = missing.offline_notice.expect("offline notice");
    assert!(notice.config_path.ends_with("hya/config.toml"));
    assert!(notice.render().contains("OFFLINE"));

    // 2. Startup snapshot frozen across later config edits; permission + yolo; invalid rules fail startup.
    std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    std::fs::write(&config_path, "schema_version = 3\nreasoning = \"high\"\n").unwrap();
    let permissions_path = config_path.with_file_name("permissions.toml");
    std::fs::write(
        &permissions_path,
        "schema_version = 1\ndefault_mode = 'allow'\n",
    )
    .unwrap();
    let rt = resolve_runtime(None, RuntimeFlags::default())
        .await
        .unwrap();
    assert_eq!(rt.permission.model(), PermissionModel::Allow);
    assert_eq!(
        resolve_runtime(None, RuntimeFlags::default())
            .await
            .unwrap()
            .with_yolo(true)
            .permission
            .model(),
        PermissionModel::Bypass
    );
    std::fs::write(&config_path, "schema_version = 3\nreasoning = \"low\"\n").unwrap();
    let agent = agent_base_with_model(&rt.model, None);
    let mut built = build_session_engine(
        SessionStore::connect_memory().await.unwrap(),
        rt.router,
        &agent,
        rt.mcp,
        rt.plugins,
        (rt.permission, rt.settings),
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        built
            .engine()
            .effective_effort(&agent.model, None, None, None)
            .await
            .unwrap()
            .effort,
        Some(ReasoningEffort::High)
    );
    built.shutdown().await.unwrap();

    std::fs::write(
        &permissions_path,
        "schema_version = 1\nallow = ['Bash(re:()']\n",
    )
    .unwrap();
    assert!(
        resolve_runtime(None, RuntimeFlags::default())
            .await
            .is_err()
    );
    std::fs::remove_file(&permissions_path).unwrap();

    // 3. Selected model reasoning default stays in catalog, not baked into root Agent.
    std::fs::write(
        &config_path,
        "schema_version = 3\ndefault_model = \"gateway/gpt-5.6-sol\"\n",
    )
    .unwrap();
    std::fs::write(
        config_path.with_file_name("models.toml"),
        "schema_version = 1\n\n[providers.gateway]\nkind = \"openai\"\nbase_url = \"https://example.test/v1\"\napi_key = \"test\"\nmodels = [{ id = \"gpt-5.6-sol\", reasoning = { default = \"medium\", variants = [\"low\", \"medium\"] } }]\n",
    )
    .unwrap();
    let reasoning_rt = resolve_runtime(None, RuntimeFlags::default())
        .await
        .unwrap();
    assert_eq!(
        reasoning_rt.router.catalog()[0].reasoning_default,
        Some(ReasoningEffort::Medium)
    );
    assert_eq!(agent_with_model(&reasoning_rt.model, None).reasoning, None);
}

#[test]
fn agent_spec_catalog_and_pure_runtime_invariants() {
    let home = tempdir();
    let workdir = tempdir();
    let _env = EnvGuard::with_home(&home, &workdir);

    let catalog = builtin_agent_catalog().expect("builtin agent catalog");
    assert!(
        catalog
            .semantic_identity_v1()
            .is_some_and(|identity| !identity.is_empty())
    );

    std::fs::write(workdir.join("AGENTS.md"), "SERVER_BASE_MUST_NOT_BAKE").unwrap();
    write_skill(
        &workdir.join(".hya/skills/baseline"),
        "baseline-skill",
        "Baseline skill",
        "baseline body",
    );

    let server_base = agent_base_with_model("fake", None);
    assert_eq!(server_base.system_prompt, HARNESS_AGENT_BASE);
    assert_eq!(server_base.workdir, PathBuf::new());
    assert!(!server_base.system_prompt.contains("## Environment"));
    assert!(
        !server_base
            .system_prompt
            .contains("SERVER_BASE_MUST_NOT_BAKE")
    );

    for direct in [
        agent_with_model("fake", None),
        agent_with_model("fake", None),
    ] {
        assert!(!direct.system_prompt.contains("baseline-skill"));
        assert!(direct.workdir.is_absolute());
        assert_eq!(
            std::fs::canonicalize(&direct.workdir).unwrap(),
            std::fs::canonicalize(&workdir).unwrap()
        );
    }
}

#[tokio::test]
async fn pure_and_bare_flags_shape_the_resolved_runtime() {
    let home = tempdir();
    let _env = EnvGuard::with_home(&home, &home);
    std::fs::create_dir_all(home.join("hya")).unwrap();
    std::fs::write(
        home.join("hya/config.toml"),
        "schema_version = 3\ndefault_agent = \"hya-main\"\n\n[mcp.external]\ncommand = [\"echo\"]\n",
    )
    .unwrap();
    std::fs::write(
        home.join("hya/models.toml"),
        "schema_version = 1\n\n[providers.claude]\nkind = \"anthropic\"\nbase_url = \"https://anthropic.example.test/v1\"\napi_key = \"test\"\nmodels = [\"sonnet\"]\n\n[providers.local]\nkind = \"openai\"\nbase_url = \"https://local.example.test/v1\"\napi_key = \"test\"\nmodels = [\"qwen\"]\n",
    )
    .unwrap();

    let full = resolve_runtime(None, RuntimeFlags::default())
        .await
        .unwrap();
    assert!(!full.pure && full.mcp.contains_key("external"));
    assert!(full.kinds.protocol("anthropic").is_none());
    assert!(full.router.resolve(&ModelRef::new("local/qwen")).is_some());

    let pure = resolve_runtime(
        None,
        RuntimeFlags {
            bare: false,
            bundles: None,
            pure: true,
        },
    )
    .await
    .unwrap();
    assert!(pure.pure && pure.mcp.is_empty() && pure.plugins.is_empty());

    // Bare registers only the core kinds before the providers resolve: the
    // anthropic provider is unsupported, the openai one still routes.
    let bare = resolve_runtime(
        None,
        RuntimeFlags {
            bare: true,
            bundles: None,
            pure: false,
        },
    )
    .await
    .unwrap();
    assert!(bare.kinds.protocol("anthropic").is_none());
    assert_eq!(bare.default_agent, None);
    assert_eq!(
        bare.settings.builtin_bundles(),
        &crate::bundle::BuiltinBundleSelection::bare()
    );
    assert!(
        bare.router
            .resolve(&ModelRef::new("claude/sonnet"))
            .is_none()
    );
    assert!(bare.router.resolve(&ModelRef::new("local/qwen")).is_some());
    let claude = bare
        .catalog
        .providers()
        .iter()
        .find(|state| state.provider_id == "claude")
        .unwrap();
    assert_eq!(
        claude.result,
        crate::provider::ProviderCatalogResult::Unsupported
    );
    assert_eq!(claude.kind, "anthropic");
}

#[tokio::test]
async fn built_engine_lazily_refreshes_installed_catalog_at_root_binding() {
    let home = tempdir();
    let workdir = tempdir();
    let _env = EnvGuard::with_home(&home, &workdir);
    let registry_path = home.join("hya/bundles/registry.sqlite3");
    assert!(!registry_path.exists());

    let (router, model) = offline_router(None);
    let agent = agent_with_model(&model, None);
    let mut built = build_session_engine(
        SessionStore::connect_memory().await.unwrap(),
        router,
        &agent,
        BTreeMap::new(),
        Vec::new(),
        (
            InvocationPolicy::default(),
            config::EngineSettings::default(),
        ),
        Default::default(),
    )
    .await
    .unwrap();
    let engine = built.engine();
    assert!(!registry_path.exists());
    let old_binding = engine.bind_runtime(&workdir).unwrap();
    assert!(
        old_binding
            .resolve_agent("runtime-installed-agent")
            .is_none()
    );

    std::fs::create_dir_all(registry_path.parent().unwrap()).unwrap();
    let registry = BundleRegistry::connect(registry_path.to_str().unwrap())
        .await
        .unwrap();
    let installed = prepare_package(BundleSource::new(
        "runtime-installed",
        vec![SourceFile::new(
            "bundle.hya.md",
            b"---\nkind: Bundle\nschema_version: 2\nidentity:\n  id: hya/runtime-installed-test\n  version: 1.0.0\n  publisher: hya\nagents:\n  - id: runtime-installed-agent\n    role: main\n---\nYou are the runtime-installed agent.\n",
        )],
    ))
    .unwrap();
    let outcome = registry
        .install(
            &[],
            NamespaceInstallPolicy::DenyConflicts,
            BundleInstallCandidate {
                source_digest: [0x52; 32],
                prepared_digest: installed.digest().to_string(),
                prepared_bytes: installed.bytes().to_vec(),
                installed_at: 1_725_000_020,
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome, BundleInstallOutcome::Installed { generation: 1 });

    let fresh_binding = engine.bind_root_runtime(&workdir).await.unwrap();
    assert!(
        fresh_binding
            .resolve_agent("runtime-installed-agent")
            .is_some()
    );
    assert!(
        old_binding
            .resolve_agent("runtime-installed-agent")
            .is_none()
    );
    built.shutdown().await.unwrap();
}

#[tokio::test]
async fn engine_snapshot_rejects_builder_bypass_and_publishes_deferred_set_atomically() {
    let _env = StableEnvGuard::new();
    let (router, _model) = offline_router(None);
    let builder = Arc::new(full_tools());
    let (permission, _asks) = PermissionPlane::new(PermissionRules::default());
    let engine = Arc::new(SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        Arc::new(router),
        Arc::new(RuntimeRegistry::from_snapshot(
            builder.snapshot(),
            builtin_agent_catalog().unwrap(),
        )),
        permission,
        EventBus::default(),
    ));
    builder
        .register(Arc::new(RuntimeMarker("builder_bypass")))
        .unwrap();
    assert!(
        engine
            .tool_schemas()
            .iter()
            .all(|s| s.name.as_str() != "builder_bypass")
    );

    let saw_complete_old_view = Arc::new(AtomicBool::new(false));
    let observed = saw_complete_old_view.clone();
    let inspect_engine = engine.clone();
    let mut next = 0;
    let deferred_tools = std::iter::from_fn(move || {
        let item = match next {
            0 => Some(Arc::new(RuntimeMarker("mcp__deferred__first")) as Arc<dyn Tool>),
            1 => {
                let visible: Vec<_> = inspect_engine
                    .tool_schemas()
                    .into_iter()
                    .map(|s| s.name.to_string())
                    .collect();
                observed.store(
                    !visible.iter().any(|n| n == "mcp__deferred__first")
                        && !visible.iter().any(|n| n == "mcp__deferred__second"),
                    Ordering::SeqCst,
                );
                Some(Arc::new(RuntimeMarker("mcp__deferred__second")) as Arc<dyn Tool>)
            }
            _ => None,
        };
        next += 1;
        item
    });
    engine
        .refresh_runtime(|candidate| {
            for tool in deferred_tools {
                candidate.register_tool_with_permission(tool, ToolPermission::Mcp)?;
            }
            Ok(())
        })
        .unwrap();

    assert!(saw_complete_old_view.load(Ordering::SeqCst));
    let visible: Vec<_> = engine
        .tool_schemas()
        .into_iter()
        .map(|s| s.name.to_string())
        .collect();
    assert!(visible.iter().any(|n| n == "mcp__deferred__first"));
    assert!(visible.iter().any(|n| n == "mcp__deferred__second"));
    assert!(!visible.iter().any(|n| n == "builder_bypass"));
}

#[tokio::test]
async fn deferred_mcp_and_hot_reload_plugin_source_wiring() {
    let root = tempdir();
    let _env = EnvGuard::with_home(&root.join("home"), &root);
    let log = root.join("bad-plugin-starts");
    let (router, model) = offline_router(None);
    let agent = agent_with_model(&model, None);
    let mut hook_cmd = plugin_fixture("source-hooks");
    hook_cmd[2] = hook_cmd[2].replace(
        "\"hooks\":[]",
        "\"hooks\":[{\"name\":\"message.user.before\"}]",
    );
    let started = std::time::Instant::now();
    let mut built = build_session_engine(
        SessionStore::connect_memory().await.unwrap(),
        router,
        &agent,
        BTreeMap::from([
            (
                "slow".into(),
                McpServerConfig {
                    command: vec![
                        "python3".into(),
                        "-c".into(),
                        "import sys; sys.stdin.read()".into(),
                    ],
                    ..Default::default()
                },
            ),
            (
                "ready".into(),
                McpServerConfig {
                    command: mcp_fixture(),
                    ..Default::default()
                },
            ),
        ]),
        vec![
            PluginSpec {
                id: "source-hooks".into(),
                kind: PluginKindWire::Rust,
                command: hook_cmd,
                timeout_ms: Some(1_000),
                env: BTreeMap::new(),
                config: Default::default(),
                plugin_dir: None,
                launch: Default::default(),
            },
            PluginSpec {
                id: "bad".into(),
                kind: PluginKindWire::Rust,
                command: vec![
                    "python3".into(),
                    "-c".into(),
                    format!(
                        "with open({}, 'a') as f: f.write('start\\n')",
                        serde_json::to_string(&log).unwrap()
                    ),
                ],
                timeout_ms: Some(1_000),
                env: BTreeMap::new(),
                config: Default::default(),
                plugin_dir: None,
                launch: Default::default(),
            },
        ],
        (
            InvocationPolicy::default(),
            config::EngineSettings::default(),
        ),
        EngineBuild {
            defer_mcp: true,
            defer_cached_services: false,
            pure: false,
            project_plugins: true,
        },
    )
    .await
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    let control = built.mcp_control();
    assert_eq!(
        control.status().await.get("slow"),
        Some(&crate::plugin::mcp::McpStatus::Connecting)
    );
    let binding = built.engine().runtime_registry().bind_turn(&root).unwrap();
    assert!(binding.resolve_tool("source-hooks__plugin_ping").is_some());
    assert_eq!(
        binding
            .bundle_hooks_for_agent(crate::engine::BARE_AGENT_ID)
            .len(),
        1
    );

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if control.status().await.get("ready")
                == Some(&crate::plugin::mcp::McpStatus::Connected)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // Deferred MCP resolution must not retry the failed startup plugin.
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
    built.shutdown().await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn startup_mixed_mcp_plugin_and_compat_mcp_control() {
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::with_home(home.path(), home.path());
    let (router, model) = offline_router(None);
    let agent = agent_with_model(&model, None);
    let bundle = prepare_package(BundleSource::new("startup-catalog-fixture", vec![
        SourceFile::new("bundle.yaml", "kind: Bundle\nschema_version: 2\nidentity: { id: test/startup, version: 1.0.0, publisher: test }\n"),
    ])).unwrap();
    let registry_path = crate::app::bundle_registry_path();
    std::fs::create_dir_all(registry_path.parent().unwrap()).unwrap();
    BundleRegistry::connect(registry_path.to_str().unwrap())
        .await
        .unwrap()
        .install(
            &[],
            NamespaceInstallPolicy::DenyConflicts,
            BundleInstallCandidate {
                source_digest: [1; 32],
                prepared_digest: bundle.digest().to_owned(),
                prepared_bytes: bundle.bytes().to_vec(),
                installed_at: 1,
            },
        )
        .await
        .unwrap();
    let mut built = build_session_engine(
        SessionStore::connect_memory().await.unwrap(),
        router,
        &agent,
        BTreeMap::from([(
            "mixed".into(),
            McpServerConfig {
                command: mcp_fixture(),
                timeout_ms: Some(1_000),
                ..Default::default()
            },
        )]),
        vec![PluginSpec {
            id: "mixed-plugin".into(),
            kind: PluginKindWire::Rust,
            command: plugin_fixture("mixed-plugin"),
            timeout_ms: Some(1_000),
            env: BTreeMap::new(),
            config: Default::default(),
            plugin_dir: None,
            launch: Default::default(),
        }],
        (
            InvocationPolicy::default(),
            config::EngineSettings::default(),
        ),
        EngineBuild {
            defer_mcp: false,
            defer_cached_services: false,
            pure: false,
            project_plugins: true,
        },
    )
    .await
    .unwrap();
    let engine = built.engine();
    let manifest = engine.runtime_registry().effective_manifest();
    assert_eq!(
        manifest.generation.get(),
        hya_native_v3_wire::domain::ConfigGeneration::INITIAL.get() + 3
    );
    assert!(
        manifest
            .sources
            .contains_key(&crate::engine::RuntimeSourceId::bundle("test/startup"))
    );
    assert!(manifest.sources.contains_key(&SourceId::mcp("mixed")));
    assert!(
        manifest
            .sources
            .contains_key(&SourceId::plugin("mixed-plugin"))
    );
    let names: Vec<_> = engine
        .tool_schemas()
        .into_iter()
        .map(|s| s.name.to_string())
        .collect();
    assert!(names.iter().any(|n| n == "mcp__mixed__ping"));
    assert!(names.iter().any(|n| n == "mixed-plugin__plugin_ping"));

    // Dynamic MCP control upsert + disable preserves prior turn bindings.
    let workdir = tempdir();
    let control = built.mcp_control();
    let before = engine.runtime_registry().bind_turn(&workdir).unwrap();
    control
        .upsert(
            "dynamic".into(),
            McpServerConfig {
                command: mcp_fixture(),
                timeout_ms: Some(1_000),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let connected = engine.runtime_registry().bind_turn(&workdir).unwrap();
    assert!(before.resolve_tool("mcp__dynamic__ping").is_none());
    assert!(connected.resolve_tool("mcp__dynamic__ping").is_some());
    assert_eq!(
        control.status().await.get("dynamic"),
        Some(&crate::plugin::mcp::McpStatus::Connected)
    );
    assert_eq!(
        control.tools().await.get("dynamic"),
        Some(&vec!["mcp__dynamic__ping".to_string()])
    );

    assert!(control.set_enabled("dynamic".into(), false).await.unwrap());
    let removed = engine.runtime_registry().bind_turn(&workdir).unwrap();
    assert!(removed.resolve_tool("mcp__dynamic__ping").is_none());
    assert!(connected.resolve_tool("mcp__dynamic__ping").is_some());
    assert_eq!(
        control.status().await.get("dynamic"),
        Some(&crate::plugin::mcp::McpStatus::Disabled)
    );
    assert_eq!(control.tools().await.get("dynamic"), None);
    built.shutdown().await.unwrap();
    std::fs::remove_dir_all(workdir).unwrap();
}

#[tokio::test]
async fn initial_context_backfills_and_survives_runtime_restart() {
    let home = tempdir();
    let workdir = home.join("project");
    let _env = EnvGuard::with_home(&home, &workdir);

    for pure in [false, true] {
        let db = home.join(if pure { "pure.db" } else { "full.db" });
        let agents_path = workdir.join("AGENTS.md");
        std::fs::write(&agents_path, "ORIGINAL_PROJECT_INSTRUCTIONS").unwrap();
        let agent = agent_with_model("fake", None);
        assert_eq!(agent.system_prompt, HARNESS_AGENT_BASE);

        let session = SessionId::new();
        let store = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
        store
            .append_event(
                session,
                &Event::SessionCreated {
                    session,
                    parent: None,
                    agent: agent.name.clone(),
                    model: agent.model.clone(),
                    workdir: workdir.to_string_lossy().into_owned(),
                    project: None,
                    kind: hya_native_v3_wire::domain::SessionKind::Project,
                },
            )
            .await
            .unwrap();
        assert!(
            store
                .read_projection_shared(session)
                .await
                .unwrap()
                .session
                .initial_context
                .is_none()
        );

        let mut first_system = None;
        for restart in [false, true] {
            let store = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
            let provider = Arc::new(FakeProvider::scripted(vec![FakeStep::Finish(
                FinishReason::Stop,
            )]));
            // The first prompt's title call would add a request.
            let mut settings = config::EngineSettings::default();
            settings.set_builtin_bundles(crate::bundle::BuiltinBundleSelection {
                disable: vec!["hya/session-title".into()],
                ..crate::bundle::BuiltinBundleSelection::full()
            });
            let mut runtime = build_session_engine(
                store,
                ProviderRouter::new().with(provider.clone()),
                &agent,
                BTreeMap::new(),
                Vec::new(),
                (InvocationPolicy::default(), settings),
                EngineBuild {
                    defer_mcp: false,
                    defer_cached_services: false,
                    pure,
                    project_plugins: true,
                },
            )
            .await
            .unwrap();
            let engine = runtime.engine();
            engine
                .admit_user_prompt(session, "continue".into())
                .await
                .unwrap();
            assert_eq!(
                engine
                    .run_turn(session, &agent, CancellationToken::new())
                    .await
                    .unwrap(),
                FinishReason::Stop
            );
            let events = engine.replay(session).await.unwrap();
            let recorded: Vec<_> = events
                .iter()
                .filter_map(|e| match &e.event {
                    Event::InitialContextRecorded { text, .. } => Some((e.seq, text)),
                    _ => None,
                })
                .collect();
            let [(recorded_seq, text)] = recorded.as_slice() else {
                panic!(
                    "expected one InitialContextRecorded, got {}",
                    recorded.len()
                );
            };
            let step = events
                .iter()
                .find_map(|e| match &e.event {
                    Event::StepStarted {
                        view: Some(view), ..
                    } => Some(view),
                    _ => None,
                })
                .unwrap();
            assert!(step.cut.0 >= recorded_seq.0);
            assert_eq!(
                engine
                    .read_projection(session)
                    .await
                    .unwrap()
                    .session
                    .initial_context
                    .as_ref(),
                Some(*text)
            );
            let requests = provider.requests();
            let [request] = requests.as_slice() else {
                panic!("expected one request, got {}", requests.len());
            };
            let system = request.system.as_deref().unwrap();
            assert!(system.contains("## Environment"));
            assert_eq!(system.contains("ORIGINAL_PROJECT_INSTRUCTIONS"), !pure);
            assert!(!system.contains("UPDATED_PROJECT_INSTRUCTIONS"));
            if restart {
                assert_eq!(Some(system), first_system.as_deref());
            } else {
                first_system = Some(system.to_string());
                std::fs::write(&agents_path, "UPDATED_PROJECT_INSTRUCTIONS").unwrap();
            }
            runtime.shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn category_fallback_chains_and_sidecar_factory_resolution() {
    let _env = StableEnvGuard::new();
    let workdir = tempdir();
    let sidecar_environment =
        BundleSidecarEnvironment::from_command(vec!["bun".into(), "sidecar.js".into()], tempdir());

    // 1. Category fallback suffix chains.
    let mut fb_entries = HashMap::new();
    fb_entries.insert(
        "deep".into(),
        CategoryEntry::from_candidates(&[
            "provider/first".into(),
            "provider/second".into(),
            "provider/third".into(),
        ])
        .unwrap(),
    );
    fb_entries.insert(
        "single".into(),
        CategoryEntry::from_candidates(&["provider/only".into()]).unwrap(),
    );
    let fallbacks = category_model_fallbacks(&CategoryRegistry::from_entries(fb_entries));
    assert_eq!(fallbacks.len(), 2);
    assert_eq!(
        fallbacks[&ModelRef::new("provider/first")],
        ["provider/first", "provider/second", "provider/third"].map(ModelRef::new)
    );
    assert_eq!(
        fallbacks[&ModelRef::new("provider/second")],
        ["provider/second", "provider/third"].map(ModelRef::new)
    );
    assert!(!fallbacks.contains_key(&ModelRef::new("provider/only")));

    // 2. An executable agent's sidecar resolves before the child exists.
    let exec_engine = engine_with_catalog(Arc::new(to_agent_catalog(
        BundleCatalog::from_prepared(&agent_bundles([materialized_bundle("exec")])).unwrap(),
    )))
    .await;
    let exec_binding = exec_engine.bind_runtime(&workdir).unwrap();
    assert!(
        sidecar_environment
            .factory_for(&exec_binding, "worker")
            .unwrap()
            .is_some()
    );
}

#[test]
fn sidecar_materialization_scoping_and_validation_invariants() {
    let _env = StableEnvGuard::new();

    // 1. Duplicate hook declaration is rejected.
    let empty_rt = RuntimeRegistry::new(full_tools(), catalog_with_agents(&[]));
    let empty_binding = empty_rt.bind_turn(&std::env::temp_dir()).unwrap();
    let dup = validate_bundle_sidecar_hooks(
        &empty_binding,
        "build",
        &[
            HookRegistration {
                scope: Default::default(),
                name: HookName::Event.into(),
                mode: None,
                matcher: None,
                cache_grants: None,
                registration_id: None,
                parallel: None,
            },
            HookRegistration {
                scope: Default::default(),
                name: HookName::Event.into(),
                mode: None,
                matcher: None,
                cache_grants: None,
                registration_id: None,
                parallel: None,
            },
        ],
    );
    assert!(matches!(
        dup,
        Err(CoreError::Invalid(ref msg)) if msg.contains("duplicate Bundle sidecar hook declaration `event`")
    ));

    // 2. Cross-bundle resource selection is refused.
    let owner = materialized_bundle("owner");
    let mut selector = owner.clone();
    selector.identity.id = "hya/selector".into();
    selector.digest = "selector-digest".into();
    selector.agents[0].id = AgentName::new("selector");
    selector.agents[0].resource_view = ResourceView {
        allow: vec!["bundle:hya/materialized/tool/echo".into()],
        ..ResourceView::default()
    };
    selector.agents[0].hook_refs = vec!["bundle:hya/materialized/hook/event".into()];
    selector.tools.clear();
    selector.hooks.clear();
    selector.extensions.clear();
    let cross_rt = RuntimeRegistry::new(
        full_tools(),
        Arc::new(to_agent_catalog(
            BundleCatalog::from_prepared(&[selector, owner]).unwrap(),
        )),
    );
    let cross_dir = tempdir();
    let cross_binding = cross_rt.bind_turn(&cross_dir).unwrap();
    assert!(matches!(
        cross_binding.has_selected_bundle_sidecar_capability("selector"),
        Err(crate::bundle::BundleError::ResourceNotInPlane { reference, .. })
            if reference == "bundle:hya/materialized/tool/echo"
    ));

    // 3. Captured turn binding pins materialized resources across catalog publication & isolates agent closures.
    let old_cat = Arc::new(to_agent_catalog(
        BundleCatalog::from_prepared(&disjoint_materialized_bundles("old")).unwrap(),
    ));
    let new_cat = Arc::new(to_agent_catalog(
        BundleCatalog::from_prepared(&disjoint_materialized_bundles("new")).unwrap(),
    ));
    let disjoint_rt = RuntimeRegistry::new(full_tools(), old_cat);
    let old_binding = disjoint_rt.bind_turn(&cross_dir).unwrap();
    disjoint_rt.publish_catalog(new_cat).unwrap();
    let alpha_dir = tempdir();
    let alpha_files =
        materialize_bundle_sidecar_resources(&old_binding, "alpha", &alpha_dir).unwrap();
    assert_eq!(alpha_files, vec![alpha_dir.join("extensions/alpha.js")]);
    assert_eq!(
        std::fs::read_to_string(alpha_dir.join("extensions/alpha.js")).unwrap(),
        "old extensions/alpha.js\n"
    );
    assert!(!alpha_dir.join("extensions/beta.js").exists());
    let new_binding = disjoint_rt.bind_turn(&cross_dir).unwrap();
    let new_dir = tempdir();
    materialize_bundle_sidecar_resources(&new_binding, "alpha", &new_dir).unwrap();
    assert_eq!(
        std::fs::read_to_string(new_dir.join("extensions/alpha.js")).unwrap(),
        "new extensions/alpha.js\n"
    );

    // 4. Deduplicated extension materialization orders by canonical identity.
    let mut ordered = disjoint_materialized_bundle("ordered");
    ordered.agents[0]
        .resource_view
        .allow
        .push(ordered.tools[1].stable_id.clone());
    ordered.extensions[0].local_id = "zeta".into();
    ordered.extensions[0].stable_id = "bundle:hya/materialized/extension/zeta".into();
    ordered.extensions[1].local_id = "alpha".into();
    ordered.extensions[1].stable_id = "bundle:hya/materialized/extension/alpha".into();
    let ord_rt = RuntimeRegistry::new(
        full_tools(),
        Arc::new(to_agent_catalog(
            BundleCatalog::from_prepared(&[ordered]).unwrap(),
        )),
    );
    let ord_dir = tempdir();
    let ord_binding = ord_rt.bind_turn(&cross_dir).unwrap();
    let ord_files = materialize_bundle_sidecar_resources(&ord_binding, "alpha", &ord_dir).unwrap();
    assert_eq!(
        ord_files,
        vec![
            ord_dir.join("extensions/beta.js"),
            ord_dir.join("extensions/alpha.js"),
        ]
    );

    // 5. Factory scoping: static-only / non-selecting agent stays process-free; executable agent gets a factory.
    let worker_bundle = materialized_bundle("scoped");
    let mut lead_bundle = worker_bundle.clone();
    lead_bundle.identity.id = "hya/scoped-lead".into();
    lead_bundle.digest = "scoped-lead-digest".into();
    lead_bundle.tools.clear();
    lead_bundle.hooks.clear();
    lead_bundle.extensions.clear();
    lead_bundle.agents[0].id = AgentName::new("lead");
    lead_bundle.agents[0].role = AgentRole::Main;
    lead_bundle.agents[0].resource_view = ResourceView::default();
    lead_bundle.agents[0].hook_refs.clear();
    let scoped_rt = RuntimeRegistry::new(
        full_tools(),
        Arc::new(to_agent_catalog(
            BundleCatalog::from_prepared(&[lead_bundle, worker_bundle]).unwrap(),
        )),
    );
    let scoped_binding = scoped_rt.bind_turn(&cross_dir).unwrap();
    let staging = tempdir();
    let env = BundleSidecarEnvironment::from_command(
        vec!["bun".into(), "sidecar.js".into()],
        staging.clone(),
    );
    assert!(env.factory_for(&scoped_binding, "lead").unwrap().is_none());
    assert!(
        env.factory_for(&scoped_binding, "worker")
            .unwrap()
            .is_some()
    );

    // 6. Skill declaration validation matches complete package (or empty for static skills).
    let make_skill = |local_id: &str| {
        let content = format!("---\nname: {local_id}\ndescription: {local_id}\n---\nbody\n");
        PreparedResource {
            local_id: local_id.into(),
            stable_id: format!("bundle:hya/materialized/skill/{local_id}"),
            source_path: format!("resources/skills/{local_id}.md"),
            digest: format!("{:x}", Sha256::digest(content.as_bytes())),
            content,
            binary_base64: None,
            aliases: Vec::new(),
            overrides: None,
        }
    };
    let selected = make_skill("selected");
    let unselected = make_skill("unselected");
    let mut skill_bundle = disjoint_materialized_bundle("skills");
    skill_bundle.agents[0]
        .resource_view
        .allow
        .push(selected.stable_id.clone());
    skill_bundle.skills = vec![selected.clone(), unselected.clone()];
    let skill_rt = RuntimeRegistry::new(
        full_tools(),
        Arc::new(to_agent_catalog(
            BundleCatalog::from_prepared(&[skill_bundle]).unwrap(),
        )),
    );
    let full = PluginContributionSet {
        skills: [&selected, &unselected]
            .into_iter()
            .map(|r| crate::plugin::SkillContribution {
                id: r.local_id.clone(),
                content: r.content.clone(),
                digest: r.digest.clone(),
            })
            .collect(),
        ..PluginContributionSet::default()
    };
    let src = crate::app::bundle_runtime::source::prepared_static_bundle_source(
        "hya/materialized",
        &[selected.clone(), unselected],
        &full,
    )
    .unwrap()
    .into_runtime_source();
    skill_rt.refresh(|c| c.upsert_sources(vec![src])).unwrap();
    let skill_binding = skill_rt.bind_turn(&cross_dir).unwrap();
    let partial = PluginContributionSet {
        skills: vec![crate::plugin::SkillContribution {
            id: selected.local_id,
            content: selected.content,
            digest: selected.digest,
        }],
        ..PluginContributionSet::default()
    };
    assert!(validate_bundle_sidecar_skills(&skill_binding, "alpha", &partial).is_err());
    assert!(validate_bundle_sidecar_skills(&skill_binding, "alpha", &full).is_ok());
    assert!(
        validate_bundle_sidecar_skills(&skill_binding, "alpha", &PluginContributionSet::default())
            .is_ok()
    );

    for d in [cross_dir, alpha_dir, new_dir, ord_dir, staging] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[tokio::test]
async fn bundle_sidecar_declaration_validation_and_tool_binding() {
    let _env = StableEnvGuard::new();
    let turn_dir = tempdir();

    // 1. Canonical tool binding preserves captured binding across catalog replacement.
    let old_cat = Arc::new(to_agent_catalog(
        BundleCatalog::from_prepared(&[materialized_bundle("old")]).unwrap(),
    ));
    let mut new_bundle = materialized_bundle("new");
    new_bundle.tools.clear();
    let new_cat = Arc::new(to_agent_catalog(
        BundleCatalog::from_prepared(&[new_bundle]).unwrap(),
    ));
    let rt = RuntimeRegistry::new(full_tools(), old_cat);
    let old_binding = rt.bind_turn(&turn_dir).unwrap();
    rt.publish_catalog(new_cat).unwrap();
    let echo = ToolInfo {
        effects: None,
        name: "echo".into(),
        description: "sidecar echo".into(),
        input_schema: json!({"type": "object"}),
    };
    let (host, plugin) = prepared_sidecar_plugin(std::slice::from_ref(&echo), &[]).await;
    let bindings = bind_bundle_sidecar_tools(&old_binding, "worker", &plugin).unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].tool.name(), "bundle:hya/materialized/tool/echo");
    assert_eq!(bindings[0].permission, ToolPermission::Tool);
    host.shutdown().await.unwrap();

    // 2. Loaded module tool set must match exact selected set (missing & extra rejected); order ignored.
    let mut multi = disjoint_materialized_bundle("multi");
    let all_tools: Vec<_> = multi.tools.iter().map(|r| r.stable_id.clone()).collect();
    let all_hooks: Vec<_> = multi.hooks.iter().map(|r| r.stable_id.clone()).collect();
    let exact_rt = RuntimeRegistry::new(
        full_tools(),
        Arc::new(to_agent_catalog(
            BundleCatalog::from_prepared(&[multi.clone()]).unwrap(),
        )),
    );
    let exact_binding = exact_rt.bind_turn(&turn_dir).unwrap();
    assert!(matches!(
        validate_bundle_sidecar_hooks(&exact_binding, "alpha", &[]),
        Err(CoreError::Invalid(_))
    ));
    let beta = ToolInfo {
        effects: None,
        name: "beta".into(),
        description: "beta".into(),
        input_schema: json!({"type": "object"}),
    };
    let (h_empty, p_empty) = prepared_sidecar_plugin(&[], &[]).await;
    assert!(matches!(
        bind_bundle_sidecar_tools(&exact_binding, "alpha", &p_empty),
        Err(CoreError::Invalid(_))
    ));
    h_empty.shutdown().await.unwrap();
    let (h_extra, p_extra) = prepared_sidecar_plugin(&[echo.clone(), beta.clone()], &[]).await;
    assert!(matches!(
        bind_bundle_sidecar_tools(&exact_binding, "alpha", &p_extra),
        Err(CoreError::Invalid(_))
    ));
    h_extra.shutdown().await.unwrap();

    // Order-independent matching for both hooks and tools.
    multi.agents[0].resource_view.allow = all_tools;
    multi.agents[0].hook_refs = all_hooks;
    let ord_rt = RuntimeRegistry::new(
        full_tools(),
        Arc::new(to_agent_catalog(
            BundleCatalog::from_prepared(&[multi]).unwrap(),
        )),
    );
    let ord_binding = ord_rt.bind_turn(&turn_dir).unwrap();
    let regs = [
        HookRegistration {
            scope: Default::default(),
            name: HookName::ToolExecuteBefore.into(),
            mode: None,
            matcher: None,
            cache_grants: None,
            registration_id: None,
            parallel: None,
        },
        HookRegistration {
            scope: Default::default(),
            name: HookName::Event.into(),
            mode: None,
            matcher: None,
            cache_grants: None,
            registration_id: None,
            parallel: None,
        },
    ];
    assert!(validate_bundle_sidecar_hooks(&ord_binding, "alpha", &regs).is_ok());
    let (h_ord, p_ord) = prepared_sidecar_plugin(&[echo, beta], &regs).await;
    let names: Vec<_> = bind_bundle_sidecar_tools(&ord_binding, "alpha", &p_ord)
        .unwrap()
        .iter()
        .map(|b| b.tool.name().to_string())
        .collect();
    assert_eq!(
        names,
        vec![
            "bundle:hya/materialized/tool/beta",
            "bundle:hya/materialized/tool/echo",
        ]
    );
    h_ord.shutdown().await.unwrap();

    // 3. Hook-only activation accepts zero tools; unsupported workspace adapters are ignored.
    let mut hook_only = materialized_bundle("hook-only");
    hook_only.tools.clear();
    hook_only.agents[0].resource_view = ResourceView::default();
    let ho_rt = RuntimeRegistry::new(
        full_tools(),
        Arc::new(to_agent_catalog(
            BundleCatalog::from_prepared(&[hook_only]).unwrap(),
        )),
    );
    let ho_binding = ho_rt.bind_turn(&turn_dir).unwrap();
    let (h_ho, p_ho) = prepared_sidecar_plugin(
        &[],
        &[HookRegistration {
            scope: Default::default(),
            name: HookName::Event.into(),
            mode: None,
            matcher: None,
            cache_grants: None,
            registration_id: None,
            parallel: None,
        }],
    )
    .await;
    assert!(
        bind_bundle_sidecar_tools(&ho_binding, "worker", &p_ho)
            .unwrap()
            .is_empty()
    );
    h_ho.shutdown().await.unwrap();

    let staging = tempdir();
    let adapter_rt = RuntimeRegistry::new(
        full_tools(),
        Arc::new(to_agent_catalog(
            BundleCatalog::from_prepared(&[materialized_tool_bundle("ws-adapter")]).unwrap(),
        )),
    );
    let adapter_binding = adapter_rt.bind_turn(&turn_dir).unwrap();
    let fixture = activation_sidecar_fixture("[]").replace(
        "\"workspaceAdapters\": []",
        r#""workspaceAdapters": [{"type":"worktree","name":"unsupported","description":"ignored"}]"#,
    );
    let env = BundleSidecarEnvironment::from_command(
        vec!["python3".into(), "-c".into(), fixture],
        staging.clone(),
    );
    let err = env
        .factory_for(&adapter_binding, "worker")
        .unwrap()
        .unwrap()
        .start(SidecarStart {
            activation_id: "unsupported-adapter".into(),
            lifecycle: SidecarLifecycle::Transient,
        })
        .await
        .err()
        .expect("workspace adapters must be rejected");
    assert!(err.to_string().contains("workspace adapters"), "{err}");
    std::fs::remove_dir_all(staging).unwrap();
    std::fs::remove_dir_all(turn_dir).unwrap();
}

#[tokio::test]
async fn bundle_sidecar_lifecycle_staging_cleanup_and_tool_cancellation() {
    let _env = StableEnvGuard::new();
    let turn_dir = tempdir();
    let staging = tempdir();
    let rt = RuntimeRegistry::new(
        full_tools(),
        Arc::new(to_agent_catalog(
            BundleCatalog::from_prepared(&[materialized_tool_bundle("lifecycle")]).unwrap(),
        )),
    );
    let binding = rt.bind_turn(&turn_dir).unwrap();
    let env = BundleSidecarEnvironment::from_command(
        vec![
            "python3".into(),
            "-c".into(),
            activation_sidecar_fixture("[]"),
        ],
        staging.clone(),
    );
    let factory = env.factory_for(&binding, "worker").unwrap().unwrap();
    let ctx = sidecar_test_ctx(&turn_dir);

    // 1. Explicit shutdown closes retained tools and removes activation staging.
    let mut h1 = factory
        .start(SidecarStart {
            activation_id: "act-shutdown".into(),
            lifecycle: SidecarLifecycle::Transient,
        })
        .await
        .unwrap();
    h1.ready().await.unwrap();
    assert!(staging.join("act-shutdown").is_dir());
    let tool1 = h1.tool_bindings()[0].tool.clone();
    h1.shutdown().await.unwrap();
    assert!(!staging.join("act-shutdown").exists());
    assert!(matches!(
        tool1.execute(&ctx, json!({})).await,
        Err(ToolError::Other(msg)) if msg.contains("plugin connection closed")
    ));

    // 2. Dropping handle closes connection, triggers loss token, and removes activation staging.
    let mut h2 = factory
        .start(SidecarStart {
            activation_id: "act-drop".into(),
            lifecycle: SidecarLifecycle::Transient,
        })
        .await
        .unwrap();
    h2.ready().await.unwrap();
    let tool2 = h2.tool_bindings()[0].tool.clone();
    tool2.execute(&ctx, json!({})).await.unwrap();
    let loss = h2.loss_token().expect("transport loss token");
    drop(h2);
    assert!(loss.is_cancelled());
    assert!(!staging.join("act-drop").exists());
    assert!(matches!(
        tool2.execute(&ctx, json!({})).await,
        Err(ToolError::Other(msg)) if msg.contains("plugin connection closed")
    ));

    // 3. Aborting pending start cleans activation staging.
    #[cfg(unix)]
    {
        let hang_env = BundleSidecarEnvironment::from_command(
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf started > sidecar-started.marker; cat >/dev/null".into(),
            ],
            staging.clone(),
        );
        let hang_factory = hang_env.factory_for(&binding, "worker").unwrap().unwrap();
        let act_dir = staging.join("act-cancel");
        let marker = act_dir.join("sidecar-started.marker");
        let start = tokio::spawn(async move {
            hang_factory
                .start(SidecarStart {
                    activation_id: "act-cancel".into(),
                    lifecycle: SidecarLifecycle::Transient,
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while !marker.is_file() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        start.abort();
        assert!(matches!(start.await, Err(err) if err.is_cancelled()));
        assert!(!act_dir.exists());
    }

    // 4. Tool cancellation returns ToolError::Cancelled without waiting for RPC reply.
    let session = SessionId::new();
    let call = hya_native_v3_wire::domain::ToolCallId::new();
    let canonical = "bundle:hya/materialized/tool/echo".to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let script = format!(
        r#"
import json, sys, socket
for line in sys.stdin:
    req = json.loads(line)
    if req['method'] == 'initialize':
        result = {{'protocol_version':1,'plugin':{{'id':'test','version':'1','kind':'bun'}},
                  'tools':[{{'name':'echo','description':'echo','inputSchema':{{'type':'object'}}}}]}}
        print(json.dumps({{'jsonrpc':'2.0','id':req['id'],'result':result}}), flush=True)
    elif req['method'] == 'tool/call':
        with socket.create_connection(('127.0.0.1', {port})) as conn:
            conn.sendall((json.dumps(req)+'\n').encode())
        sys.stdin.read()
"#
    );
    let host = PluginHost::connect(
        PluginSpec {
            id: "test".into(),
            kind: PluginKindWire::Bun,
            command: vec!["python3".into(), "-c".into(), script],
            timeout_ms: None,
            env: BTreeMap::new(),
            config: Default::default(),
            plugin_dir: None,
            launch: ProcessLaunch::Bundle {
                root: std::env::temp_dir(),
                activation: Some(ActivationMetadata {
                    activation_id: "cancel".into(),
                    lifecycle: ActivationLifecycle::Transient,
                }),
            },
        },
        host_info(),
        None,
    )
    .await
    .unwrap();
    let (observed_tx, observed_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (io, _) = listener.accept().await.unwrap();
        let line = tokio::io::BufReader::new(io)
            .lines()
            .next_line()
            .await
            .unwrap()
            .unwrap();
        let Frame::Request(req) = Frame::parse(&line).unwrap() else {
            panic!("expected request frame");
        };
        assert_eq!(req.method, METHOD_TOOL_CALL);
        let params: ToolCallParams = serde_json::from_value(req.params).unwrap();
        assert_eq!(params.tool, "echo");
        assert_eq!(params.session, session);
        assert_eq!(params.call, call);
        let _ = observed_tx.send(());
    });
    let mut cancel_ctx = sidecar_test_ctx(&turn_dir);
    cancel_ctx.session = Some(session);
    cancel_ctx.operation = ToolOperation::from_tool_call(call);
    let cancel = cancel_ctx.cancel.clone();
    let tool = host.prepared_plugins()[0].tool("echo", &canonical).unwrap();
    let mut execute = Box::pin(tool.execute(&cancel_ctx, json!({"text": "cancel"})));
    let outcome = tokio::time::timeout(Duration::from_millis(500), async {
        tokio::select! {
            result = &mut execute => (false, result),
            observed = observed_rx => {
                assert!(observed.is_ok());
                cancel.cancel();
                (true, execute.await)
            }
        }
    })
    .await
    .unwrap();
    server.abort();
    let _ = server.await;
    assert!(matches!(outcome, (true, Err(ToolError::Cancelled))));
    host.terminate().await.unwrap();

    std::fs::remove_dir_all(staging).unwrap();
    std::fs::remove_dir_all(turn_dir).unwrap();
}

#[tokio::test]
async fn one_bun_module_enforces_disjoint_views_in_engine_turns() {
    let _env = StableEnvGuard::new();
    disjoint_engine_turns(false).await;
}

#[tokio::test]
async fn one_bundle_process_enforces_disjoint_views_in_engine_turns() {
    let _env = StableEnvGuard::new();
    disjoint_engine_turns(true).await;
}

async fn disjoint_engine_turns(process: bool) {
    let root = tempdir();
    let staging = tempdir();
    let runtime_block = if process {
        "runtime: { kind: js, mode: process, command: [python3, '${BUNDLE_ROOT}/main.py'] }\nassets: [{ id: main, path: main.py }]"
    } else {
        "runtime: { kind: js, mode: managed, entry: main.js }"
    };
    let tool_path = if process { "tool.json" } else { "main.js" };
    let manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity: {{id: test/disjoint-turns, version: 1.0.0, publisher: test}}\n{runtime_block}\nagents:\n  - {{id: alpha, role: main, resource_view: {{allow: [alpha]}}}}\n  - {{id: beta, role: main, resource_view: {{allow: [beta]}}}}\nresources:\n  tools:\n    - {{id: alpha, path: {tool_path}}}\n    - {{id: beta, path: {tool_path}}}\n"
    );
    let prepared = prepare_package(BundleSource::new(
        "disjoint-turns",
        vec![
            SourceFile::new("bundle.yaml", manifest),
            SourceFile::new("tool.json", "{}"),
            SourceFile::new(
                "main.js",
                r#"
export default {server: async () => ({tool: {
  alpha: {description: "alpha", execute: async () => `alpha:${process.pid}`},
  beta: {description: "beta", execute: async () => `beta:${process.pid}`},
}})};
"#,
            ),
            SourceFile::new(
                "main.py",
                r#"
import json, os, sys
for line in sys.stdin:
    req = json.loads(line)
    if req['method'] == 'initialize':
        result = {'protocol_version': 1, 'plugin': {'id': 'disjoint-turns', 'version': '1', 'kind': 'rust'},
                  'tools': [{'name': name, 'description': name, 'inputSchema': {'type': 'object'}} for name in ['alpha', 'beta']]}
    elif req['method'] == 'tool/call':
        result = {'ok': True, 'output': {'title': '', 'output': req['params']['tool'] + ':' + str(os.getpid()), 'metadata': {}}, 'time_ms': 0}
    elif req['method'] == 'shutdown':
        print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': {}}), flush=True)
        break
    else:
        continue
    print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': result}), flush=True)
"#,
            ),
        ],
    ))
    .unwrap();
    let catalog = Arc::new(to_agent_catalog(
        BundleCatalog::from_prepared(prepared.bundles()).unwrap(),
    ));
    let runtime = Arc::new(RuntimeRegistry::new(full_tools(), catalog));
    let bundle = &prepared.bundles()[0];
    let process_extension = prepared.bundle_process("test/disjoint-turns");
    let cfg = crate::app::bundle_config::bundle_config_location(
        &root.join("config.toml"),
        "test/disjoint-turns",
        crate::app::bundle_config::BundleConfigScope::User,
    )
    .unwrap();
    let source = crate::app::bundle_runtime::prepare_source(
        bundle,
        crate::app::bundle_runtime::BundleRuntimeParts {
            process: process_extension,
            schemas: &[],
            apis: &[],
            permission_modes: &[],
            reads: None,
            host_runtime: None,
            official: false,
            #[cfg(unix)]
            preload: None,
            #[cfg(unix)]
            defer_cached_services: false,
        },
        &crate::app::bundle_runtime::BundleRuntimeConfig::capture(bundle, process_extension, cfg),
    )
    .await
    .unwrap();
    runtime
        .refresh(|c| c.upsert_sources(vec![source.source]))
        .unwrap();

    let mut pids = Vec::new();
    for (agent, other) in [("alpha", "beta"), ("beta", "alpha")] {
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let scripts = [
            agent.to_string(),
            other.to_string(),
            format!("bundle:test/disjoint-turns/tool/{other}"),
        ]
        .into_iter()
        .map(|name| {
            vec![
                FakeStep::ToolCall {
                    name,
                    input: json!({}),
                },
                FakeStep::Finish(FinishReason::ToolCalls),
            ]
        })
        .chain([vec![FakeStep::Finish(FinishReason::Stop)]])
        .collect();
        let provider = ToolViewProvider {
            inner: FakeProvider::scripted_turns(scripts),
            requests: requests.clone(),
        };
        let (permission, _rx) = PermissionPlane::new(PermissionRules::new(vec![Rule::new(
            Action::Tool,
            "*",
            Mode::Allow,
        )]));
        let environment = BundleSidecarEnvironment::from_command(
            plugins::bundle_sidecar_command().unwrap(),
            staging.clone(),
        );
        let engine = SessionEngine::new(
            SessionStore::connect_memory().await.unwrap(),
            Arc::new(ProviderRouter::new().with(Arc::new(provider))),
            runtime.clone(),
            permission,
            EventBus::default(),
        )
        .with_sidecar_environment(Arc::new(environment));
        let session = engine
            .create(CreateSession {
                parent: None,
                agent: AgentName::new(agent),
                model: ModelRef::new("fake"),
                workdir: root.to_string_lossy().into_owned(),
                project: None,
                kind: hya_native_v3_wire::domain::SessionKind::Project,
            })
            .await
            .unwrap();
        engine
            .admit_user_prompt(session, "exercise tool view".into())
            .await
            .unwrap();
        engine
            .run_turn(
                session,
                &AgentSpec {
                    name: AgentName::new(agent),
                    model: ModelRef::new("fake"),
                    system_prompt: "tool view".into(),
                    workdir: root.clone(),
                    reasoning: None,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        for request in requests.lock().unwrap().iter() {
            let names: Vec<_> = request.tools.iter().map(|t| t.name.as_str()).collect();
            assert!(names.contains(&agent));
            assert!(!names.contains(&other));
        }
        let events = engine.store().replay(session).await.unwrap();
        let results: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.event {
                Event::ToolResult { output, .. } => Some(output["output"].as_str().unwrap()),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 1);
        let (tool, pid) = results[0].split_once(':').unwrap();
        assert_eq!(tool, agent);
        pids.push(pid.to_string());
        let errors: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.event {
                Event::ToolError { message_text, .. } => Some(message_text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            errors,
            [
                format!("unknown tool: {other}"),
                format!("unknown tool: bundle:test/disjoint-turns/tool/{other}")
            ]
        );
    }
    if process {
        assert_eq!(pids[0], pids[1]);
    } else {
        assert_ne!(pids[0], pids[1]);
    }
    drop(runtime);
    assert!(std::fs::read_dir(&staging).unwrap().next().is_none());
    std::fs::remove_dir_all(staging).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn selected_main_bun_bundle_runs_harness_tool_hook_event_loop_and_reaps_sidecar() {
    let _env = StableEnvGuard::new();
    let canonical = "bundle:hya/materialized/tool/echo";
    let mut bundle = materialized_bun_bundle("bun-root-hooks");
    let event_hook =
        materialized_resource("bun-root-hooks", "hook", "event", "extensions/runtime.js");
    let before_hook = materialized_resource(
        "bun-root-hooks",
        "hook",
        "tool.execute.before",
        "extensions/runtime.js",
    );
    let after_hook = materialized_resource(
        "bun-root-hooks",
        "hook",
        "tool.execute.after",
        "extensions/runtime.js",
    );
    bundle.agents[0].hook_refs = vec![
        event_hook.stable_id.clone(),
        before_hook.stable_id.clone(),
        after_hook.stable_id.clone(),
    ];
    bundle.hooks.extend([event_hook, before_hook, after_hook]);
    bundle.agents[0].id = AgentName::new("root-hook-agent");
    bundle.agents[0].role = AgentRole::Main;
    set_materialized_extension_content(
        &mut bundle,
        r#"
let eventCount = 0
export default {
  id: "bundle-extension",
  server: async () => ({
    event: () => { eventCount += 1 },
    "tool.execute.before": async (params) => ({
      input: { ...params.input, hooked: true, eventCount },
    }),
    "tool.execute.after": async (params) => ({
      ...params.result,
      output: { ...params.result.output, output: `${params.result.output.output}:after` },
    }),
    tool: {
      echo: {
        description: "bundle echo",
        execute: async (input) => {
          if (input.hooked !== true || input.eventCount <= 0) throw new Error("missing hook mutation")
          return `bun-root-hooks:${input.eventCount}`
        },
      },
    },
  }),
}
"#
        .to_string(),
    );
    let catalog = Arc::new(to_agent_catalog(
        BundleCatalog::from_prepared(&[bundle]).unwrap(),
    ));
    let provider = FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::ToolCall {
                name: "echo".into(),
                input: json!({}),
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        vec![
            FakeStep::Text("bundle root complete".into()),
            FakeStep::Finish(FinishReason::Stop),
        ],
    ]);
    let (permission, _rx) = PermissionPlane::new(PermissionRules::new(vec![Rule::new(
        Action::Tool,
        canonical,
        Mode::Allow,
    )]));
    let workdir = tempdir();
    let staging_root = tempdir();
    let environment = BundleSidecarEnvironment::from_command(
        plugins::bundle_sidecar_command().expect("Bun must be available"),
        staging_root.clone(),
    );
    let engine = Arc::new(
        SessionEngine::new(
            SessionStore::connect_memory().await.unwrap(),
            Arc::new(ProviderRouter::new().with(Arc::new(provider))),
            Arc::new(RuntimeRegistry::new(full_tools(), catalog)),
            permission,
            EventBus::default(),
        )
        .with_sidecar_environment(Arc::new(environment)),
    );
    let session = engine
        .create(CreateSession {
            parent: None,
            agent: AgentName::new("root-hook-agent"),
            model: ModelRef::new("fake"),
            workdir: workdir.to_string_lossy().into_owned(),
            project: None,
            kind: hya_native_v3_wire::domain::SessionKind::Project,
        })
        .await
        .unwrap();
    engine
        .admit_user_prompt(session, "run root bundle hook".into())
        .await
        .unwrap();
    let finish = engine
        .run_turn(
            session,
            &AgentSpec {
                name: AgentName::new("root-hook-agent"),
                model: ModelRef::new("fake"),
                system_prompt: "root base".into(),
                workdir: workdir.clone(),
                reasoning: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(finish, FinishReason::Stop);

    let events = engine.store().replay(session).await.unwrap();
    let outputs: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::ToolResult { output, .. } => output.get("output").and_then(Value::as_str),
            _ => None,
        })
        .collect();
    assert_eq!(outputs.len(), 1);
    assert!(outputs[0].starts_with("bun-root-hooks:") && outputs[0].ends_with(":after"));
    assert!(std::fs::read_dir(&staging_root).unwrap().next().is_none());
    std::fs::remove_dir_all(staging_root).unwrap();
    std::fs::remove_dir_all(workdir).unwrap();
}

#[tokio::test]
async fn fenced_bun_bundle_member_reuses_one_sidecar_across_two_turns() {
    let _env = StableEnvGuard::new();
    let canonical = "bundle:hya/materialized/tool/echo";
    let mut bundle = materialized_bun_bundle("bun-resident");
    set_materialized_extension_content(
        &mut bundle,
        r#"
let calls = 0
export default {
  id: "bundle-extension",
  server: async () => ({
    tool: {
      echo: {
        description: "bundle echo",
        execute: async () => `${process.pid}:${++calls}`,
      },
    },
  }),
}
"#
        .to_string(),
    );
    let catalog = Arc::new(to_agent_catalog(
        BundleCatalog::from_prepared(&[bundle]).unwrap(),
    ));
    let provider = FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::ToolCall {
                name: "echo".into(),
                input: json!({}),
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        vec![
            FakeStep::Text("first".into()),
            FakeStep::Finish(FinishReason::Stop),
        ],
        vec![
            FakeStep::ToolCall {
                name: "echo".into(),
                input: json!({}),
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        vec![
            FakeStep::Text("second".into()),
            FakeStep::Finish(FinishReason::Stop),
        ],
    ]);
    let (permission, _rx) = PermissionPlane::new(PermissionRules::new(vec![Rule::new(
        Action::Tool,
        canonical,
        Mode::Allow,
    )]));
    let staging_root = tempdir();
    let environment = BundleSidecarEnvironment::from_command(
        plugins::bundle_sidecar_command().expect("Bun must be available"),
        staging_root.clone(),
    );
    let engine = SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        Arc::new(RuntimeRegistry::new(full_tools(), catalog)),
        permission,
        EventBus::default(),
    )
    .with_sidecar_environment(Arc::new(environment));
    let workdir = tempdir();
    let create = |parent| CreateSession {
        parent,
        agent: AgentName::new("worker"),
        model: ModelRef::new("fake"),
        workdir: workdir.to_string_lossy().into_owned(),
        project: None,
        kind: hya_native_v3_wire::domain::SessionKind::Project,
    };
    let lead = engine.create(create(None)).await.unwrap();
    let child = engine.create(create(Some(lead))).await.unwrap();
    let owner = OwnerRunId::new();
    let fence = engine
        .store()
        .acquire_bundle_claim(
            hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS,
            &child.to_string(),
            &owner.as_uuid().to_string(),
            None,
            None,
        )
        .await
        .unwrap();
    let claim = hya_native_v3_wire::domain::ActorClaim {
        actor_id: child,
        epoch: hya_native_v3_wire::domain::ActorEpoch::from_storage(fence.epoch),
        owner_run_id: owner,
    };
    let base = AgentSpec {
        name: AgentName::new("build"),
        model: ModelRef::new("fake"),
        system_prompt: "lead base".into(),
        workdir: workdir.clone(),
        reasoning: None,
    };
    let sidecars = crate::engine::FencedSidecars::default();
    // Two fenced turns of one member, as `hya/multi-agent` drives two wakes.
    for prompt in ["resident mail one", "resident mail two"] {
        let binding = engine.bind_runtime(&workdir).unwrap();
        let agent = engine
            .agent_spec_for_binding(&binding, &base, "worker")
            .unwrap();
        let agents = engine.agent_roster_for_binding(&binding, "worker").unwrap();
        let resources = engine
            .agent_resource_policy_for_binding(&binding, "worker")
            .unwrap();
        let admitted = engine
            .admit_user_prompt_with_binding(Some(&claim), child, prompt.into(), &binding, "worker")
            .await
            .unwrap();
        engine
            .run_driven_turn(
                child,
                crate::engine::DrivenTurn {
                    agent,
                    binding,
                    resolved: Some((agents, resources)),
                    claim: Some(claim),
                    guidance: None,
                    route: None,
                    lease: None,
                    admitted_prompt: Some(admitted),
                },
                &sidecars,
                CancellationToken::new(),
            )
            .await
            .unwrap();
    }
    let events = engine.store().replay(child).await.unwrap();
    let outputs: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::ToolResult { output, .. } => output.get("output").and_then(Value::as_str),
            _ => None,
        })
        .collect();
    assert_eq!(outputs.len(), 2);
    let (pid1, c1) = outputs[0].split_once(':').unwrap();
    let (pid2, c2) = outputs[1].split_once(':').unwrap();
    assert_eq!(pid1, pid2);
    assert_eq!((c1, c2), ("1", "2"));

    sidecars.release(&claim).await;
    std::fs::remove_dir_all(staging_root).unwrap();
    std::fs::remove_dir_all(workdir).unwrap();
}

#[tokio::test]
async fn catalog_scope_sweeper_evicts_idle_scopes_until_stopped() {
    let _env = StableEnvGuard::new();
    let (router, _model) = offline_router(None);
    let (permission, _asks) = PermissionPlane::new(PermissionRules::default());
    let runtime = Arc::new(RuntimeRegistry::new(
        full_tools(),
        builtin_agent_catalog().unwrap(),
    ));
    let engine = Arc::new(
        SessionEngine::new(
            SessionStore::connect_memory().await.unwrap(),
            Arc::new(router),
            Arc::clone(&runtime),
            permission,
            EventBus::default(),
        )
        .with_catalog_scope_cache(crate::engine::CatalogScopeCacheConfig {
            max_directory_scopes: 32,
            max_project_scopes: 32,
            idle_ttl: Duration::ZERO,
        }),
    );
    let root = std::env::temp_dir();
    let scope = crate::engine::CatalogScope::Project {
        id: hya_native_v3_wire::domain::ProjectId::new(),
        roots: vec![root.clone()],
    };
    let binding = engine.bind_scope_runtime(&scope, &root).await.unwrap();
    runtime
        .publish_scope(
            scope.key(),
            crate::engine::ScopeOverlay::new(builtin_agent_catalog().unwrap()),
        )
        .unwrap();
    drop(binding);
    assert!(runtime.scope_overlay(&scope.key()).is_some());

    let stop = CancellationToken::new();
    let sweeper = tokio::spawn(run_catalog_scope_sweeper(
        Arc::downgrade(&engine),
        stop.clone(),
        Duration::from_millis(10),
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        while runtime.scope_overlay(&scope.key()).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sweeper must evict idle scope");
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(2), sweeper)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn bare_profile_builds_unified_session_engine_with_eight_bare_tools_and_hya_bare_agent() {
    let home = tempdir();
    let _env = EnvGuard::with_home(&home, &home);

    let workdir = tempdir();
    std::fs::write(workdir.join("AGENTS.md"), "# Bare Test\nBARE_APP_MARKER\n").unwrap();
    write_skill(
        &workdir.join(".hya/skills/unit-skill"),
        "unit-skill",
        "Bare runtime unit skill.",
        "Skill body.",
    );

    config::set_project_trust(
        &config::active_config_path(),
        &workdir,
        config::ProjectTrust::All,
    )
    .unwrap();

    let bare_settings = || {
        let mut settings = config::EngineSettings::default();
        settings.set_builtin_bundles(crate::bundle::BuiltinBundleSelection::bare());
        settings
    };

    let rt = resolve_runtime(
        None,
        RuntimeFlags {
            bare: true,
            bundles: None,
            pure: false,
        },
    )
    .await
    .unwrap();
    let resolved_agent = agent_base_for_runtime(&rt, None).unwrap();
    assert_eq!(resolved_agent.name.as_str(), crate::engine::BARE_AGENT_ID);
    assert!(!resolved_agent.system_prompt.is_empty());
    assert!(!resolved_agent.system_prompt.contains("hya-main"));

    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider_bare = ToolViewProvider {
        inner: FakeProvider::scripted_turns(vec![vec![
            FakeStep::Text("BARE_UNIT_OK".into()),
            FakeStep::Finish(FinishReason::Stop),
        ]]),
        requests: Arc::clone(&requests),
    };
    let agent = AgentSpec {
        name: AgentName::new(crate::engine::BARE_AGENT_ID),
        model: ModelRef::new("fake/model"),
        system_prompt: String::new(),
        workdir: workdir.clone(),
        reasoning: None,
    };

    // 1. Bare mode (non-pure): 8 standard bare tools, `hya-bare` default agent,
    //    AGENTS.md + local skill discovery, zero builtin bundles.
    let mut built = build_session_engine(
        SessionStore::connect_memory().await.unwrap(),
        ProviderRouter::new().with(Arc::new(provider_bare)),
        &agent,
        BTreeMap::new(),
        Vec::new(),
        (InvocationPolicy::default(), bare_settings()),
        Default::default(),
    )
    .await
    .unwrap();

    let binding = built.engine().bind_root_runtime(&workdir).await.unwrap();
    let registry_names: std::collections::BTreeSet<String> = binding
        .tool_schemas()
        .into_iter()
        .map(|schema| schema.name.as_str().to_owned())
        .collect();
    assert_eq!(
        registry_names,
        ["bash", "edit", "grep", "read", "skill", "write"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        "todo/rewrite must remain kernel-exclusive and absent from ToolRegistry"
    );
    assert!(!registry_names.contains("todo"));
    assert!(!registry_names.contains("rewrite"));

    let session = built
        .engine()
        .create(CreateSession {
            parent: None,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: workdir.to_string_lossy().into_owned(),
            project: None,
            kind: hya_native_v3_wire::domain::SessionKind::Project,
        })
        .await
        .unwrap();
    built
        .engine()
        .admit_user_prompt(session, "hi bare".into())
        .await
        .unwrap();
    built
        .engine()
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    built.shutdown().await.unwrap();

    // 2. Bare + pure mode: skips AGENTS.md and external disk skills.
    let provider_pure = ToolViewProvider {
        inner: FakeProvider::scripted_turns(vec![vec![
            FakeStep::Text("BARE_PURE_UNIT_OK".into()),
            FakeStep::Finish(FinishReason::Stop),
        ]]),
        requests: Arc::clone(&requests),
    };
    let mut pure_built = build_session_engine(
        SessionStore::connect_memory().await.unwrap(),
        ProviderRouter::new().with(Arc::new(provider_pure)),
        &agent,
        BTreeMap::new(),
        Vec::new(),
        (InvocationPolicy::default(), bare_settings()),
        crate::app::EngineBuild {
            pure: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let pure_session = pure_built
        .engine()
        .create(CreateSession {
            parent: None,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: workdir.to_string_lossy().into_owned(),
            project: None,
            kind: hya_native_v3_wire::domain::SessionKind::Project,
        })
        .await
        .unwrap();
    pure_built
        .engine()
        .admit_user_prompt(pure_session, "hi bare pure".into())
        .await
        .unwrap();
    pure_built
        .engine()
        .run_turn(pure_session, &agent, CancellationToken::new())
        .await
        .unwrap();
    pure_built.shutdown().await.unwrap();

    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 2);
    let expected_offered: std::collections::BTreeSet<String> = [
        "bash", "edit", "grep", "read", "rewrite", "skill", "todo", "write",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    for req in captured.iter() {
        let offered: std::collections::BTreeSet<String> = req
            .tools
            .iter()
            .map(|t| t.name.as_str().to_owned())
            .collect();
        assert_eq!(offered, expected_offered);
    }
    let bare_sys = captured[0].system.as_deref().unwrap_or("");
    let pure_sys = captured[1].system.as_deref().unwrap_or("");
    assert!(bare_sys.contains("BARE_APP_MARKER"), "{bare_sys}");
    assert!(bare_sys.contains("unit-skill"), "{bare_sys}");
    assert!(!pure_sys.contains("BARE_APP_MARKER"), "{pure_sys}");
    assert!(!pure_sys.contains("unit-skill"), "{pure_sys}");
}

#[tokio::test]
async fn installed_bundle_missing_a_prerequisite_is_left_out_of_the_catalog() {
    let home = tempdir();
    let workdir = tempdir();
    let _env = EnvGuard::with_home(&home, &workdir);
    let registry_path = home.join("hya/bundles/registry.sqlite3");
    std::fs::create_dir_all(registry_path.parent().unwrap()).unwrap();
    let registry = BundleRegistry::connect(registry_path.to_str().unwrap())
        .await
        .unwrap();
    for (index, (id, body)) in [
        ("acme/needs", "requires: [acme/absent]\n"),
        ("acme/plain", ""),
    ]
    .into_iter()
    .enumerate()
    {
        let name = id.trim_start_matches("acme/");
        let installed = prepare_package(BundleSource::new(
            name,
            vec![SourceFile::new(
                "bundle.yaml",
                format!(
                    "kind: Bundle\nschema_version: 2\nidentity: {{ id: {id}, version: 1.0.0, publisher: acme }}\n{body}agents:\n  - {{ id: {name}-agent, role: main }}\n"
                ),
            )],
        ))
        .unwrap();
        registry
            .install(
                &[],
                NamespaceInstallPolicy::DenyConflicts,
                BundleInstallCandidate {
                    source_digest: [0x60 + index as u8; 32],
                    prepared_digest: installed.digest().to_string(),
                    prepared_bytes: installed.bytes().to_vec(),
                    installed_at: 1_725_000_030 + index as i64,
                },
            )
            .await
            .unwrap();
    }

    let (router, model) = offline_router(None);
    let agent = agent_with_model(&model, None);
    let mut built = build_session_engine(
        SessionStore::connect_memory().await.unwrap(),
        router,
        &agent,
        BTreeMap::new(),
        Vec::new(),
        (
            InvocationPolicy::default(),
            config::EngineSettings::default(),
        ),
        Default::default(),
    )
    .await
    .unwrap();
    let binding = built.engine().bind_root_runtime(&workdir).await.unwrap();
    assert!(binding.resolve_agent("plain-agent").is_some());
    assert!(binding.resolve_agent("needs-agent").is_none());
    built.shutdown().await.unwrap();
}

#[tokio::test]
async fn builtin_selection_precedence_and_bundles_flag() {
    let home = tempdir();
    let mut env = EnvGuard::with_home(&home, &home);
    env.remove(crate::bundle::BUILTIN_BUNDLES_ENV);
    std::fs::create_dir_all(home.join("hya")).unwrap();
    std::fs::write(
        home.join("hya/config.toml"),
        "schema_version = 3\ndefault_agent = \"hya-main\"\n\n[bundles.builtin]\nprofile = \"bare\"\nenable = [\"hya/network\"]\n",
    )
    .unwrap();

    // 1. config.toml applies when neither CLI flag nor env var is set.
    let from_cfg = builtin_selection_for(false, None).unwrap();
    assert_eq!(from_cfg.enable, vec!["hya/network"]);

    // 2. HYA_BUILTIN_BUNDLES overrides config.toml.
    env.set(crate::bundle::BUILTIN_BUNDLES_ENV, "workflow,tui");
    let from_env = builtin_selection_for(false, None).unwrap();
    assert_eq!(
        from_env.enable,
        vec![
            "hya/workflow",
            "hya/basic-tui-components",
            "hya/core-agents",
            "hya/core-skills",
            "hya/core-commands",
        ]
    );

    // 3. Explicit `--bundles` overrides HYA_BUILTIN_BUNDLES.
    let from_flag = builtin_selection_for(false, Some("workflow")).unwrap();
    assert_eq!(from_flag.enable, vec!["hya/workflow"]);

    // 4. `--bare` overrides HYA_BUILTIN_BUNDLES.
    let from_bare = builtin_selection_for(true, None).unwrap();
    assert!(from_bare.enable.is_empty());

    // 5. `--bare` + `--bundles` is rejected.
    assert!(builtin_selection_for(true, Some("workflow")).is_err());

    // 6. `resolve_runtime` with `--bundles workflow` drops `default_agent: hya-main`
    //    because `hya/core-agents` is not enabled, and keeps `hya-main` when `tui` is included.
    let wf_only = resolve_runtime(
        None,
        RuntimeFlags {
            bare: false,
            bundles: Some("workflow".into()),
            pure: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        wf_only.settings.builtin_bundles().enable,
        vec!["hya/workflow"]
    );
    assert_eq!(wf_only.default_agent, None);

    let wf_tui = resolve_runtime(
        None,
        RuntimeFlags {
            bare: false,
            bundles: Some("workflow,tui".into()),
            pure: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(wf_tui.default_agent.as_deref(), Some("hya-main"));
}

#[tokio::test]
async fn project_trust_filters_roots_and_reloads_the_bound_permission_slot() -> anyhow::Result<()> {
    use crate::core_kernel::CoreError;
    use crate::engine::CatalogScope;
    use crate::server::PermissionsControl as _;
    use crate::tool::{Action, Invocation};
    use config::{ProjectTrust, RuleBucket, add_permission_rule, set_project_trust};

    let home = tempdir();
    let first = tempdir();
    let second = tempdir();
    let _env = EnvGuard::with_home(&home, &first);
    let config_path = config::active_config_path();
    let global = config_path.parent().unwrap().join("skills/global");
    write_skill(&global, "global", "Global skill", "global");
    write_skill(
        &first.join(".hya/skills/first"),
        "first",
        "First skill",
        "first",
    );
    write_skill(
        &second.join(".agents/skills/second"),
        "second",
        "Second skill",
        "second",
    );
    std::fs::create_dir_all(second.join(".hya"))?;
    std::fs::write(second.join(".hya/config.toml"), "invalid [[!")?;
    set_project_trust(&config_path, &first, ProjectTrust::All)?;
    set_project_trust(&config_path, &second, ProjectTrust::Limited)?;
    let runtime = resolve_runtime(
        None,
        RuntimeFlags {
            bare: true,
            ..RuntimeFlags::default()
        },
    )
    .await?;
    let agent = agent_base_for_runtime(&runtime, None)?;
    let mut built = build_session_engine(
        SessionStore::connect_memory().await?,
        runtime.router,
        &agent,
        runtime.mcp,
        runtime.plugins,
        (runtime.permission, runtime.settings),
        Default::default(),
    )
    .await?;
    let engine = built.engine();
    let project = engine
        .store()
        .create_project(
            "trust fixture",
            &[
                first.to_string_lossy().into_owned(),
                second.to_string_lossy().into_owned(),
            ],
        )
        .await?;
    let scope = CatalogScope::Project {
        id: project.id,
        roots: vec![first.clone(), second.clone()],
    };
    let manager = crate::app::permissions_control::PermissionsManager::new(
        engine.clone(),
        built.catalog_refresh.clone(),
    );
    let binding = engine.bind_scope_runtime(&scope, &second).await?;
    let names: Vec<_> = binding
        .skills()
        .iter()
        .map(|skill| skill.name.as_str())
        .collect();
    assert!(names.contains(&"global"), "{names:?}");
    assert!(names.contains(&"first"), "{names:?}");
    assert!(!names.contains(&"second"), "{names:?}");
    let registry = engine.runtime_registry();
    let slot = registry
        .scope_overlay(&scope.key())
        .unwrap()
        .permission
        .clone()
        .unwrap();
    let command = Invocation::command("bash", "git status");
    assert_eq!(slot.evaluate_invocation(&command).mode, Mode::Ask);
    assert!(
        manager
            .add_grant(Some(&second), Action::Bash, "git *")
            .await
            .is_err()
    );
    manager
        .add_grant(Some(&second), Action::Bash, "git status")
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(slot.evaluate_invocation(&command).mode, Mode::Allow);
    let rules = manager.list_rules().map_err(anyhow::Error::msg)?;
    assert_eq!(rules[0].rule, "Bash(git status)");
    assert!(
        manager
            .delete_rule(&rules[0].id)
            .await
            .map_err(anyhow::Error::msg)?
    );
    assert_eq!(slot.evaluate_invocation(&command).mode, Mode::Ask);
    add_permission_rule(
        &config_path,
        Some(&second),
        RuleBucket::Deny,
        "Bash(git status)",
    )?;
    engine.bind_scope_runtime(&scope, &second).await?;
    assert_eq!(slot.evaluate_invocation(&command).mode, Mode::Deny);
    assert_eq!(
        engine.permission_plane().evaluate_invocation(&command).mode,
        Mode::Ask
    );

    let permissions_path = config::active_permissions_path()?;
    let nested = first.join("nested");
    std::fs::create_dir_all(&nested)?;
    set_project_trust(&config_path, &nested, ProjectTrust::None)?;
    assert!(matches!(
        engine.bind_scope_runtime(&scope, &nested).await,
        Err(CoreError::Invalid(message)) if message.contains("project trust is set to none")
    ));
    assert!(registry.scope_overlay(&scope.key()).is_none());
    engine.bind_scope_runtime(&scope, &first).await?;
    let valid = std::fs::read_to_string(&permissions_path)?;
    std::fs::write(&permissions_path, "invalid [[!")?;
    assert_eq!(
        manager
            .get_project_trust(&nested)
            .map_err(anyhow::Error::msg)?
            .trust,
        Some(ProjectTrust::None)
    );
    engine.bind_scope_runtime(&scope, &second).await?;
    assert_eq!(slot.evaluate_invocation(&command).mode, Mode::Deny);
    std::fs::write(&permissions_path, valid)?;
    manager
        .set_project_trust(&first, ProjectTrust::Limited)
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(registry.scope_overlay(&scope.key()).is_none());
    let limited = engine.bind_scope_runtime(&scope, &second).await?;
    assert!(
        limited
            .skills()
            .iter()
            .all(|skill| skill.name != "first" && skill.name != "second")
    );
    set_project_trust(&config_path, &second, ProjectTrust::None)?;
    assert!(matches!(
        engine.bind_scope_runtime(&scope, &first).await,
        Err(CoreError::Invalid(message)) if message.contains("project trust is set to none")
    ));
    assert!(registry.scope_overlay(&scope.key()).is_none());
    built.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
mod native_v3 {
    use super::*;

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/build_v3.rs"
    ));

    #[tokio::test]
    async fn c_v3_service_busy_leases_and_bundle_api_transport_parity() -> anyhow::Result<()> {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use hya_api::v2::{self as pb, bundle_api_client::BundleApiClient};
        use tower::ServiceExt as _;

        let home = tempdir();
        let workdir = tempdir();
        let _env = EnvGuard::with_home(&home, &workdir);
        let prepared = crate::app::native_v3::conformance::prepare();
        let id = "acme/v3-demo";
        let registry_path = crate::app::bundle_registry_path();
        std::fs::create_dir_all(registry_path.parent().unwrap())?;
        let registry = BundleRegistry::connect(&registry_path.to_string_lossy()).await?;
        registry
            .install(
                &[],
                NamespaceInstallPolicy::DenyConflicts,
                BundleInstallCandidate {
                    source_digest: [17; 32],
                    prepared_digest: prepared.digest().to_string(),
                    prepared_bytes: prepared.bytes().to_vec(),
                    installed_at: 1_725_000_030,
                },
            )
            .await?;
        let value = serde_json::json!({"unsigned": u64::MAX, "signed": i64::MIN});
        let exact = serde_json::to_vec(&value)?;
        let cli = crate::app::bundle_cli::invoke_read_only_bundle_api_for(
            id,
            "echo",
            value.clone(),
            workdir.clone(),
            vec![],
            false,
            None,
            false,
        )
        .await?
        .unwrap();
        assert_eq!((cli.status, cli.body), (207, value.clone()));
        let cli = crate::app::bundle_cli::invoke_read_only_bundle_api_for(
            id,
            "echo",
            serde_json::Value::Null,
            workdir.clone(),
            vec![],
            false,
            None,
            false,
        )
        .await?
        .unwrap();
        assert_eq!((cli.status, cli.body), (204, serde_json::Value::Null));
        let stateless = crate::app::invoke_stateless_bundle_api_for(
            id,
            "echo",
            value.clone(),
            workdir.clone(),
            false,
            None,
            false,
        )
        .await?
        .unwrap();
        assert_eq!((stateless.status, stateless.body), (207, value.clone()));
        // The fixture’s database: false command targets the Session-scoped
        // busy endpoint. The backend must fall through and open a session.
        assert!(
            crate::app::invoke_stateless_bundle_api_for(
                id,
                "busy",
                serde_json::Value::Null,
                workdir.clone(),
                false,
                None,
                false,
            )
            .await?
            .is_none()
        );
        let error = crate::app::bundle_cli::invoke_read_only_bundle_api_for(
            id,
            "busy",
            serde_json::Value::Null,
            workdir.clone(),
            vec![],
            false,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("database: read route"));
        let oversized =
            serde_json::Value::String("x".repeat(crate::engine::MAX_BUNDLE_API_BODY_BYTES));
        let error = crate::app::bundle_cli::invoke_read_only_bundle_api_for(
            id,
            "echo",
            oversized,
            workdir.clone(),
            vec![],
            false,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("at most 524288"));

        registry.set_bundle_enabled(id, false).await?;
        let (providers, model) = offline_router(None);
        let mut agent = agent_with_model(&model, None);
        agent.workdir = workdir.clone();
        let mut built = build_session_engine(
            SessionStore::connect_memory().await?,
            providers,
            &agent,
            BTreeMap::new(),
            Vec::new(),
            (
                InvocationPolicy::default(),
                config::EngineSettings::load_existing_at(&config::active_config_path())?,
            ),
            Default::default(),
        )
        .await?;
        assert!(built.installed_refresh.native_generation(id).is_none());
        registry.set_bundle_enabled(id, true).await?;
        built
            .installed_refresh
            .refresh_watched(&built.engine().runtime_registry())
            .await?;
        let generation = built.installed_refresh.native_generation(id).unwrap();
        let service = &generation.services[0];
        assert_eq!(service.health().await?.status, "ready");
        let engine = built.engine();
        let project = engine
            .store()
            .create_project("v3 conformance", &[workdir.to_string_lossy().into_owned()])
            .await?;
        let session = engine
            .create(crate::engine::CreateSession {
                parent: None,
                agent: agent.name.clone(),
                model: agent.model.clone(),
                workdir: workdir.to_string_lossy().into_owned(),
                project: Some(project.id),
                kind: hya_native_v3_wire::domain::SessionKind::Project,
            })
            .await?;
        let state = crate::server::AppState::builder(engine.clone(), Arc::new(agent)).build();
        let router = crate::server::router(state.clone());
        let mut grpc = BundleApiClient::new(crate::server::V2Grpc::new(state.clone()));
        let http = |method: &'static str, path: String, body: Vec<u8>| {
            let router = router.clone();
            async move {
                let response = router
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(path)
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                (
                    response.status().as_u16(),
                    to_bytes(response.into_body(), 1024 * 1024).await.unwrap(),
                )
            }
        };
        let echo_path = "/v2/bundles/acme%2Fv3-demo/api/echo?q=keep";
        let (status, body) = http("POST", echo_path.into(), exact.clone()).await;
        assert_eq!(status, 207, "{}", String::from_utf8_lossy(&body));
        assert_eq!(body.as_ref(), &exact);
        let (status, body) = http("POST", echo_path.into(), b"null".to_vec()).await;
        assert_eq!(status, 204);
        assert!(body.is_empty());
        let grpc_request = |body_json| {
            tonic::Request::new(pb::InvokeGlobalBundleApiRequest {
                bundle: id.into(),
                method: "POST".into(),
                path: "/echo".into(),
                query: [("q".into(), "keep".into())].into(),
                body_json,
                ..Default::default()
            })
        };
        let reply = grpc
            .invoke_global_bundle_api(grpc_request(Some(exact.clone())))
            .await?
            .into_inner();
        assert_eq!((reply.status, reply.body_json), (207, Some(exact)));
        let reply = grpc
            .invoke_global_bundle_api(grpc_request(Some(b"null".to_vec())))
            .await?
            .into_inner();
        assert_eq!(
            (reply.status, reply.body_json, reply.body),
            (204, None, None)
        );
        let large = vec![b' '; crate::engine::MAX_BUNDLE_API_BODY_BYTES + 1];
        assert_eq!(http("POST", echo_path.into(), large.clone()).await.0, 400);
        assert_eq!(
            grpc.invoke_global_bundle_api(grpc_request(Some(large)))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );

        let busy = || async {
            let (status, body) = http("GET", format!("/v2/projects/{}", project.id), vec![]).await;
            assert_eq!(status, 200);
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["busy"]
                .as_bool()
                .unwrap_or(false)
        };
        assert!(!busy().await);
        let session_api =
            |path: &str| format!("/v2/sessions/{session}/bundles/acme%2Fv3-demo/{path}");
        assert_eq!(http("POST", session_api("busy"), vec![]).await.0, 204);
        assert!(busy().await && engine.has_active_service_work(session));
        assert_eq!(http("POST", session_api("release"), vec![]).await.0, 204);
        assert!(busy().await);
        assert!(engine.cancel_service_work(session).await);
        engine.wait_service_work_idle(session).await?;
        assert!(!busy().await && !engine.has_active_service_work(session));
        assert!(!engine.cancel_service_work(session).await);

        let request = crate::tool::host_runtime::DriverRequest {
            session,
            agent: None,
            model: None,
            workdir: workdir.clone(),
            args: serde_json::json!({"n": u64::MAX}),
        };
        let invalid = crate::tool::host_runtime::DriverRequest {
            model: Some("unqualified".into()),
            ..request.clone()
        };
        let error = crate::app::headless::prepare_driver(
            &built,
            "acme/v3-demo:fixture",
            invalid,
            Default::default(),
        )?
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            crate::tool::host_runtime::HostError::InvalidInput(_)
        ));
        let report = crate::app::headless::prepare_driver(
            &built,
            "acme/v3-demo:fixture",
            request,
            Default::default(),
        )?
        .await?;
        assert_eq!(
            (report.stdout.as_str(), report.exit_code),
            ("fixture driver", 7)
        );

        assert_eq!(http("POST", session_api("busy"), vec![]).await.0, 204);
        let service = service.clone();
        service
            .stop(hya_native_v3_wire::domain::FinishCause::Shutdown)
            .await?;
        assert_eq!(service.health().await?.status, "stopped");
        assert!(!busy().await, "stop must retire unreleased leases");
        let old_binding = engine.bind_root_runtime(&workdir).await?;
        let broken = prepare_package(BundleSource::new(
            "broken-native-upgrade",
            vec![
                SourceFile::new(
                    "bundle.yaml",
                    "kind: Bundle\nschema_version: 2\nidentity: { id: acme/v3-demo, version: 1.0.1, publisher: acme }\nruntime: { kind: native, abi_version: 3, library: libfixture.so, capabilities: [services, apis, drivers] }\n",
                ),
                SourceFile::new("libfixture.so", b"broken native library"),
            ],
        ))?;
        registry
            .install(
                &[],
                NamespaceInstallPolicy::DenyConflicts,
                BundleInstallCandidate {
                    source_digest: [18; 32],
                    prepared_digest: broken.digest().to_string(),
                    prepared_bytes: broken.bytes().to_vec(),
                    installed_at: 1_725_000_031,
                },
            )
            .await?;
        let error = built
            .installed_refresh
            .refresh_watched(&engine.runtime_registry())
            .await
            .unwrap_err();
        assert!(error.to_string().contains(id));
        assert!(Arc::ptr_eq(
            &generation,
            &built.installed_refresh.native_generation(id).unwrap()
        ));
        assert!(built.driver("acme/v3-demo:fixture").is_some());
        assert!(engine.runtime_registry().bundle_apis(id).is_some());

        registry.set_bundle_enabled(id, false).await?;
        built
            .installed_refresh
            .refresh_watched(&engine.runtime_registry())
            .await?;
        assert!(built.driver("acme/v3-demo:fixture").is_none());
        assert!(engine.runtime_registry().bundle_apis(id).is_none());
        assert!(old_binding.bundle_apis(id).is_some());
        state.shutdown().await;
        built.shutdown().await?;
        let shutdown = generation.loaded.shutdown().await;
        assert_eq!(
            shutdown.finish_status,
            Some(hya_native_v3_wire::ffi::STATUS_OK)
        );
        assert_eq!(shutdown.leaked_slabs, 0);
        Ok(())
    }

    #[tokio::test]
    async fn bootstraps_v3_in_startup_cli_and_trusted_project_refresh() -> anyhow::Result<()> {
        use crate::engine::CatalogScope;

        let home = tempdir();
        let workdir = tempdir();
        let binaries = tempfile::tempdir()?;
        let _env = EnvGuard::with_home(&home, &workdir);
        let id = "acme/v3-demo";
        let manifest = "kind: Bundle\nschema_version: 2\nidentity: { id: acme/v3-demo, version: 1.0.0, publisher: acme }\ntool_plane: full\nruntime: { kind: native, abi_version: 3, library: libfixture.so, capabilities: [providers, apis], optional_interfaces: [{ interface_id: 6, min_revision: 2 }] }\n";
        let library = compile_v3_fixture(binaries.path(), 12);
        let prepared = prepare_package(BundleSource::new(
            "startup-v3",
            vec![
                SourceFile::new("bundle.yaml", manifest),
                SourceFile::new("libfixture.so", library.clone()),
            ],
        ))?;
        let registry_path = crate::app::bundle_registry_path();
        std::fs::create_dir_all(registry_path.parent().unwrap())?;
        let registry = BundleRegistry::connect(&registry_path.to_string_lossy()).await?;
        registry
            .install(
                &[],
                NamespaceInstallPolicy::DenyConflicts,
                BundleInstallCandidate {
                    source_digest: [3; 32],
                    prepared_digest: prepared.digest().to_string(),
                    prepared_bytes: prepared.bytes().to_vec(),
                    installed_at: 1_725_000_030,
                },
            )
            .await?;

        let config_path = config::active_config_path();
        config::set_project_trust(&config_path, &workdir, config::ProjectTrust::None)?;
        let marker = binaries.path().join("test_v3_bundle.c.loaded");
        for (cwd, roots) in [
            (workdir.clone(), Vec::new()),
            (binaries.path().to_path_buf(), vec![workdir.clone()]),
        ] {
            let error = crate::app::bundle_cli::invoke_read_only_bundle_api_for(
                id,
                "demo",
                serde_json::Value::Null,
                cwd,
                roots,
                false,
                None,
                false,
            )
            .await
            .unwrap_err();
            assert!(
                error.to_string().contains("project trust is set to none"),
                "{error}"
            );
            assert!(
                !marker.exists(),
                "library constructor ran before the trust check"
            );
        }
        config::set_project_trust(&config_path, &workdir, config::ProjectTrust::All)?;
        let cli_error = crate::app::bundle_cli::invoke_read_only_bundle_api_for(
            id,
            "demo",
            serde_json::Value::Null,
            workdir.clone(),
            Vec::new(),
            false,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            cli_error.to_string().contains("serves no API endpoint"),
            "{cli_error}"
        );
        assert!(
            marker.is_file(),
            "trusted CLI invocation should load the library"
        );
        crate::app::provider_kinds::load(&crate::bundle::BuiltinBundleSelection::default(), false)
            .await?;

        let (router, model) = offline_router(None);
        let agent = agent_with_model(&model, None);
        let settings = config::EngineSettings::load_existing_at(&config_path)?;
        let mut built = build_session_engine(
            SessionStore::connect_memory().await?,
            router,
            &agent,
            BTreeMap::new(),
            Vec::new(),
            (InvocationPolicy::default(), settings),
            Default::default(),
        )
        .await?;
        assert_eq!(
            built
                .installed_refresh
                .native_generation(id)
                .unwrap()
                .loaded
                .description
                .bundle_id,
            id
        );

        let engine = built.engine();
        let project = engine
            .store()
            .create_project("v3 fixture", &[workdir.to_string_lossy().into_owned()])
            .await?;
        let scope = CatalogScope::Project {
            id: project.id,
            roots: vec![workdir.clone()],
        };
        let dir = workdir.join(".hya/bundles/v3-demo");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("bundle.yaml"), manifest)?;
        std::fs::write(dir.join("libfixture.so"), library)?;
        let first = engine.refresh_bundles(&scope, &workdir).await?;
        assert!(first.errors.is_empty(), "{:?}", first.errors);
        assert_eq!(
            first.binding.bundle_catalog().bundles()[0].identity().id,
            id
        );
        assert!(!first.binding.bundle_catalog().grants_full_tool_plane(id));

        std::fs::write(
            dir.join("libfixture.so"),
            compile_v3_fixture(binaries.path(), 15),
        )?;
        std::fs::write(
            dir.join("bundle.yaml"),
            manifest.replace(
                "optional_interfaces:",
                "required_interfaces: [{ interface_id: 1, min_revision: 2 }], optional_interfaces:",
            ),
        )?;
        let rejected = engine.refresh_bundles(&scope, &workdir).await?;
        assert!(
            rejected
                .errors
                .iter()
                .any(|error| error.to_string().contains("SessionStore revision 2"))
        );
        assert!(!rejected.binding.bundle_catalog().grants_full_tool_plane(id));
        built.shutdown().await?;
        Ok(())
    }
}

#[tokio::test]
async fn grouped_approvals_only_write_permissions_toml_for_always() -> anyhow::Result<()> {
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use hya_api::v2 as pb;
    use tower::ServiceExt as _;

    let _env = StableEnvGuard::new();
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("config.toml");
    let permissions_path = dir.path().join("permissions.toml");
    let original = "schema_version = 1\nask = ['Bash']\nallow = ['Write']\n";
    let workspace = dir.path().join("workspace");
    let external = dir.path().join("external");
    std::fs::create_dir(&workspace)?;
    std::fs::create_dir(&external)?;
    let external = external.canonicalize()?;
    let destination = external.join("output.txt");
    let external_rule = format!("ExternalDir({})", external.display());
    std::fs::write(&config_path, "schema_version = 3\n")?;
    std::fs::write(&permissions_path, original)?;
    let build = |scripts| async {
        let mut runtime = offline_runtime(None, false, Arc::new(ProviderKinds::core()));
        runtime.settings = config::EngineSettings::load_existing_at(&config_path)?;
        runtime.settings.permissions_store = Some(Arc::new(config::PermissionsStore::open(
            permissions_path.clone(),
        )?));
        runtime
            .settings
            .set_builtin_bundles(crate::bundle::BuiltinBundleSelection::bare());
        runtime.pure = true;
        runtime.model = "fake".into();
        runtime.router =
            ProviderRouter::new().with(Arc::new(FakeProvider::scripted_turns(scripts)));
        ServerEngine::build(SessionStore::connect_memory().await?, runtime)
            .await?
            .assemble(|state| state)
    };
    let write = |content| {
        vec![
            FakeStep::ToolCall {
                name: "write".into(),
                input: json!({ "path": destination, "content": content }),
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ]
    };
    let mut scripts: Vec<_> = ["call", "step", "turn", "session", "persist", "persist"]
        .into_iter()
        .map(|label| {
            vec![
                FakeStep::ToolCall {
                    name: "bash".into(),
                    input: json!({ "command": format!("echo {label} sample") }),
                },
                FakeStep::Finish(FinishReason::ToolCalls),
            ]
        })
        .collect();
    scripts.push(write("first"));
    let mut runtime = build(scripts).await?;
    let engine = runtime.built.engine();
    let mut agent = agent_base_with_model("fake", None);
    agent.name = AgentName::new(crate::engine::BARE_AGENT_ID);
    agent.workdir = workspace;
    let create = || CreateSession {
        parent: None,
        agent: agent.name.clone(),
        model: agent.model.clone(),
        workdir: agent.workdir.display().to_string(),
        project: None,
        kind: hya_native_v3_wire::domain::SessionKind::Project,
    };
    let session = engine.create(create()).await?;
    engine
        .admit_user_prompt(session, "run fixture".into())
        .await?;
    let router = crate::server::router(runtime.app_state().clone());
    let approvals = async {
        let mut ready = tokio::time::interval(Duration::from_millis(10));
        for (scope, label) in [
            ("CALL", "call"),
            ("STEP", "step"),
            ("TURN", "turn"),
            ("SESSION", "session"),
            ("ALWAYS", "persist"),
            ("ALWAYS", "external"),
        ] {
            let interaction = loop {
                ready.tick().await;
                let response = router
                    .clone()
                    .oneshot(
                        Request::get(format!("/v2/interactions?session={session}"))
                            .body(Body::empty())?,
                    )
                    .await?;
                assert!(response.status().is_success());
                let bytes = to_bytes(response.into_body(), 65536).await?;
                let list: pb::ListInteractionsResponse = serde_json::from_slice(&bytes)?;
                if let Some(interaction) = list.interactions.into_iter().next() {
                    break interaction;
                }
            };
            let (pattern, saved_rule) = if label == "external" {
                (external.display().to_string(), external_rule.clone())
            } else {
                let pattern = format!("echo {label} *");
                let rule = format!("Bash({pattern})");
                (pattern, rule)
            };
            assert_eq!(interaction.group.unwrap().group_pattern, pattern);
            let response = router
                .clone()
                .oneshot(
                    Request::post(format!("/v2/interactions/{}/respond", interaction.id))
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({ "permissionGroup": {
                                "decision": "PERMISSION_GROUP_DECISION_ALLOW",
                                "scope": format!("APPROVAL_SCOPE_{scope}"),
                            }})
                            .to_string(),
                        ))?,
                )
                .await?;
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 65536).await?;
            assert!(
                status.is_success(),
                "{status}: {}",
                String::from_utf8_lossy(&bytes)
            );
            let response: pb::RespondInteractionResponse = serde_json::from_slice(&bytes)?;
            assert!(response.applied);
            let text = std::fs::read_to_string(&permissions_path)?;
            if scope == "ALWAYS" {
                assert!(text.contains(&saved_rule));
            } else {
                assert_eq!(text, original);
            }
        }
        anyhow::Ok(())
    };
    let (turn, approvals) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            approvals
        )
    })
    .await?;
    approvals?;
    turn?;
    let log = engine.store().replay(session).await?;
    assert_eq!(
        log.iter()
            .filter(|entry| matches!(entry.event, Event::ToolResult { .. }))
            .count(),
        7
    );
    assert!(
        engine
            .store()
            .list_saved_permissions(None)
            .await?
            .is_empty()
    );
    let rules = config::list_permission_rules(&config_path)?;
    assert!(rules.iter().any(|row| row.rule == "Bash(echo persist *)"));
    assert!(rules.iter().any(|row| row.rule == external_rule));
    assert_eq!(std::fs::read_to_string(&destination)?, "first");
    runtime
        .drain(crate::server::ShutdownReason::Stop, || {})
        .await;
    runtime.finish_shutdown().await?;
    let mut reopened = build(vec![write("after reload")]).await?;
    let engine = reopened.built.engine();
    let session = engine.create(create()).await?;
    engine
        .admit_user_prompt(session, "reuse approval".into())
        .await?;
    tokio::time::timeout(
        Duration::from_secs(10),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await??;
    assert_eq!(std::fs::read_to_string(&destination)?, "after reload");
    reopened
        .drain(crate::server::ShutdownReason::Stop, || {})
        .await;
    reopened.finish_shutdown().await?;
    Ok(())
}
