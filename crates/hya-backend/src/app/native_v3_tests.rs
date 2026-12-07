#![allow(clippy::unwrap_used)]

use std::sync::OnceLock;
use std::time::Duration;

use crate::app::InstalledBundleRefresh;
use crate::app::bundle_config::BundleConfigResolver;
use crate::app::bundle_registry::{BundleInstallCandidate, BundleRegistry, NamespaceInstallPolicy};
use crate::app::bundle_runtime::{BundleRuntimeConfig, fingerprint};
use crate::bundle::{BundleCatalog, BundleSource, PreparedCatalog, SourceFile};
use crate::engine::{
    AgentCatalog, AgentSpec, CategoryRegistry, CreateSession, EventBus, RuntimeCatalogRefresh,
    RuntimeRegistry, SessionEngine,
};
use crate::provider::ProviderRouter;
use crate::provider_test_support::{FakeProvider, FakeStep};
use crate::store::SessionStore;
use crate::tool::host_runtime::HookPoint;
use crate::tool::{Action, Mode, PermissionPlane, PermissionRules, Rule};
use hya_native_v3_wire::domain::{
    AgentName, EventSeq, ModelRef, OwnerRunId, ProjectId, SessionId, SessionKind,
};
use hya_native_v3_wire::{
    dispatch::host::turn_runner,
    rpc::{CallError, Encoded, Method, WireMessage},
    wire::host as h,
};
use serde_json::json;

use super::*;
use crate::tool_loader::Attachment;

const ID: &str = "test/host-peer";

fn prepared() -> &'static PreparedCatalog {
    static CATALOG: OnceLock<PreparedCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| prepare_host_peer(1))
}

fn prepare_host_peer(revision: u8) -> PreparedCatalog {
    let path = std::env::current_exe()
        .unwrap()
        .ancestors()
        .map(|p| {
            p.join(format!(
                "examples/{}test_v3_host_peer{}",
                std::env::consts::DLL_PREFIX,
                std::env::consts::DLL_SUFFIX
            ))
        })
        .find(|p| p.is_file())
        .unwrap();
    let library = std::fs::read(path).unwrap();
    crate::bundle::prepare::prepare_package(BundleSource::new(
            "test-host-peer",
            vec![
                SourceFile::new(
                    "bundle.yaml",
                    br#"kind: Bundle
schema_version: 2
identity: { id: test/host-peer, version: 1.0.0, publisher: test }
runtime:
  kind: native
  abi_version: 3
  required_interfaces:
    - { interface_id: 1, min_revision: 1 }
    - { interface_id: 2, min_revision: 1 }
    - { interface_id: 3, min_revision: 1 }
    - { interface_id: 4, min_revision: 1 }
    - { interface_id: 5, min_revision: 1 }
    - { interface_id: 6, min_revision: 1 }
    - { interface_id: 7, min_revision: 1 }
  optional_interfaces:
    - { interface_id: 11, min_revision: 1 }
  library: native/libhost-peer.so
  capabilities: [apis, hooks, services]
resources:
  hooks: [{ id: permission.approve, path: approve.json }]
permission_modes:
  - { id: careful, title: Careful, description: Approves reads }
default_agent: build
agents:
  - path: agents/build.md
  - path: agents/worker.md
"#
                    .as_slice(),
                ),
                SourceFile::new("native/libhost-peer.so", library),
                SourceFile::new("approve.json", "{}"),
                SourceFile::new(
                    "agents/build.md",
                    format!("---\nid: build\nrole: main\ncan_spawn: [worker]\n---\nUse tools. Fixture revision {revision}.\n"),
                ),
                SourceFile::new(
                    "agents/worker.md",
                    b"---\nid: worker\nrole: subagent\n---\nHandle delegated task.\n".as_slice(),
                ),
            ],
        ))
        .unwrap()
}

struct Fixture {
    loaded: Arc<LoadedV3>,
    host: Arc<AppHostRuntime>,
    engine: Arc<SessionEngine>,
    _dir: tempfile::TempDir,
    root: SessionId,
    project: ProjectId,
}

impl Fixture {
    async fn build(scripts: Vec<Vec<FakeStep>>, install_hooks: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path().to_str().unwrap().to_string();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "schema_version = 3\ndefault_model = 'fake'\n").unwrap();
        std::fs::write(dir.path().join("hello.txt"), "fixture").unwrap();
        let store = SessionStore::connect_memory().await.unwrap();
        let project = store
            .create_project("fixture", std::slice::from_ref(&workdir))
            .await
            .unwrap()
            .id;
        let router =
            Arc::new(ProviderRouter::new().with(Arc::new(FakeProvider::scripted_turns(scripts))));
        let agent = AgentSpec {
            name: AgentName::new("build"),
            model: ModelRef::new("fake"),
            workdir: dir.path().into(),
            system_prompt: String::new(),
            reasoning: None,
        };
        let host = Arc::new(AppHostRuntime::new(
            store.clone(),
            OwnerRunId::new(),
            config,
            router.clone(),
            agent,
            Arc::new(CategoryRegistry::default()),
        ));
        host.declare_native_v3_hook_points(&[format!("{ID}:probe")]);
        let catalog = BundleCatalog::from_verified_catalogs(&[prepared()]).unwrap();
        let runtime = Arc::new(RuntimeRegistry::new(
            crate::core_kernel::kernel::tools::standard_registry(),
            Arc::new(AgentCatalog::new(Arc::new(catalog)).unwrap()),
        ));
        let permission = PermissionPlane::new(PermissionRules::new(vec![Rule::new(
            Action::Read,
            "*",
            Mode::Allow,
        )]))
        .0;
        let mut engine =
            SessionEngine::new(store, router, runtime, permission, EventBus::default())
                .with_fenced_sidecars(host.fenced_sidecars.clone());
        let bundle = &prepared().bundles()[0];
        let (loaded, _, _) = super::load(bundle, &host).unwrap();
        if install_hooks {
            engine = engine.with_hook_chain(crate::engine::HookChain::new(
                super::hooks::entries(bundle, &loaded, &host, false).unwrap(),
            ));
        }
        let engine = Arc::new(engine);
        host.attach_engine(&engine);
        let (apis, provider) = super::apis(bundle, &loaded).unwrap().unwrap();
        engine
            .runtime_registry()
            .refresh(|c| {
                c.upsert_sources(vec![
                    crate::engine::RuntimeSource::new(
                        crate::engine::RuntimeSourceId::bundle(ID),
                        [0; 32],
                        Arc::new(()),
                        Vec::new(),
                    )
                    .with_apis(apis, provider),
                ])
            })
            .unwrap();
        let root = engine
            .create(CreateSession {
                parent: None,
                agent: "build".into(),
                model: "fake".into(),
                workdir,
                project: Some(project),
                kind: SessionKind::Project,
            })
            .await
            .unwrap();
        Self {
            host,
            engine,
            loaded,
            _dir: dir,
            root,
            project,
        }
    }

    fn session(&self) -> String {
        self.root.to_string()
    }

    async fn rpc<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        input: I,
    ) -> Packet<O, Attachment> {
        relay(
            &self.loaded.client(),
            701,
            (method.id.interface << 16) | method.id.method,
            Packet::new(input),
        )
        .await
        .unwrap()
    }
}

async fn relay<I: WireMessage, O: WireMessage>(
    peer: &V3Client,
    interface_id: u32,
    method_id: u32,
    input: Packet<I, Attachment>,
) -> Result<Packet<O, Attachment>, CallError> {
    let opts = CallOptions {
        interface_id,
        method_id,
        encoding: ENCODING_PROTOBUF,
        deadline_mono_ns: 0,
        budget_ns: 0,
        context_token: 0,
    };
    let running = peer.invoke(opts, input.encode(ENCODING_PROTOBUF)?, None)?;
    let reply: Result<Encoded<Attachment>, CallError> =
        tokio::time::timeout(Duration::from_secs(15), running.wait())
            .await
            .unwrap()
            .into();
    let reply = reply?;
    assert!(reply.message.len() <= crate::tool_loader::HOST_MESSAGE_BYTES);
    reply.decode(ENCODING_PROTOBUF)
}

async fn hook_probe<O: WireMessage>(f: &Fixture, method: u32, session: String) -> O {
    relay(
        &f.loaded.client(),
        703,
        method,
        Packet::new(w::SessionRef { session }),
    )
    .await
    .unwrap()
    .message
}

async fn install_host_peer(registry: &BundleRegistry, catalog: &PreparedCatalog, revision: u8) {
    registry
        .install(
            &[],
            NamespaceInstallPolicy::DenyConflicts,
            BundleInstallCandidate {
                source_digest: [revision; 32],
                prepared_digest: catalog.digest().to_owned(),
                prepared_bytes: catalog.bytes().to_vec(),
                installed_at: revision.into(),
            },
        )
        .await
        .unwrap();
}

async fn service_calls(peer: &V3Client) -> (u64, u64) {
    let counts: b::AwaitReadinessRequest =
        relay(peer, 703, 15, Packet::new(b::ExportRef { handle: 47 }))
            .await
            .unwrap()
            .message;
    (counts.handle, counts.readiness_handle)
}

#[tokio::test]
async fn installed_refresh_stops_pinned_native_services_on_upgrade_and_disable() {
    let f = Fixture::build(Vec::new(), false).await;
    let path = f._dir.path().join("registry.sqlite3");
    let registry = BundleRegistry::connect(path.to_str().unwrap())
        .await
        .unwrap();
    let refresh = InstalledBundleRefresh::new(path)
        .with_config_file(f._dir.path().join("config.toml"))
        .with_host_runtime(f.host.clone());
    let runtime = f.engine.runtime_registry();
    let resolver = BundleConfigResolver::new(refresh.config_file().to_path_buf(), BTreeMap::new());
    let upgraded = prepare_host_peer(2);

    install_host_peer(&registry, prepared(), 1).await;
    assert!(refresh.refresh_explicit(&runtime).await.unwrap());
    for (current, next) in [(prepared(), Some(&upgraded)), (&upgraded, None)] {
        let binding = runtime.bind_turn(f._dir.path()).unwrap();
        let bundle = &current.bundles()[0];
        let config = BundleRuntimeConfig::capture(bundle, None, resolver.location(ID).unwrap());
        let key = (
            ID.to_owned(),
            fingerprint(bundle, &config, false).unwrap(),
            false,
        );
        let native = refresh.source_cache().get(&key).unwrap().native.unwrap();
        let loaded = native.loaded.get_if_loaded().unwrap();
        let peer = loaded.client();
        let mut shutdown = loaded.shutdown_result();
        let loaded = Arc::downgrade(loaded);
        assert_eq!(service_calls(&peer).await, (1, 0));

        if let Some(next) = next {
            // The fixture advertises a fixed bundle version. Replace its
            // registry entry before refreshing so the runtime sees a digest change.
            registry.uninstall(ID).await.unwrap();
            install_host_peer(&registry, next, 2).await;
        } else {
            registry
                .set_bundle_enabled("default", ID, false)
                .await
                .unwrap();
        }
        assert!(refresh.refresh_explicit(&runtime).await.unwrap());
        assert_eq!(service_calls(&peer).await, (1, 1));
        native.start_services().await.unwrap();
        drop(native);
        assert!(loaded.upgrade().is_some());
        assert_eq!(service_calls(&peer).await, (1, 1));

        drop(binding);
        assert!(loaded.upgrade().is_none());
        let report =
            tokio::time::timeout(Duration::from_secs(15), shutdown.wait_for(Option::is_some))
                .await
                .unwrap()
                .unwrap();
        // The fixture returns an error if teardown sends a second STOP.
        assert!(report.as_ref().unwrap().service_errors.is_empty());
    }
}

#[tokio::test]
async fn retired_generation_blocks_deferred_start_before_stop_task_runs() {
    let f = Fixture::build(Vec::new(), false).await;
    let path = f._dir.path().join("registry.sqlite3");
    let registry = BundleRegistry::connect(path.to_str().unwrap())
        .await
        .unwrap();
    let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    let refresh = Arc::new(
        InstalledBundleRefresh::new(path)
            .with_config_file(f._dir.path().join("config.toml"))
            .with_host_runtime(f.host.clone())
            .with_defer_cached_services(true)
            .with_stop_services_gate(Arc::clone(&gate)),
    );
    let runtime = f.engine.runtime_registry();

    install_host_peer(&registry, prepared(), 1).await;
    // Initial non-explicit refresh defers service start.
    assert!(refresh.refresh_if_changed(&runtime).await.unwrap());
    let deferred = refresh.take_deferred_services();
    assert_eq!(deferred.len(), 1);
    let (retired_native, _ready_tx) = deferred.into_iter().next().unwrap();
    // Pre-load the native library so we can query RPC counts, without starting its service.
    let loaded = retired_native.loaded.get_or_load_async().await.unwrap();
    let peer = loaded.client();
    assert_eq!(service_calls(&peer).await, (0, 0));

    // Disable the bundle and trigger an explicit refresh that retires `retired_native`.
    registry
        .set_bundle_enabled("default", ID, false)
        .await
        .unwrap();
    let refresh_task = {
        let refresh = Arc::clone(&refresh);
        let runtime = Arc::clone(&runtime);
        tokio::spawn(async move { refresh.refresh_explicit(&runtime).await })
    };

    // Wait until publication has finished and locks are released, while the detached
    // `stop_services` task is paused before it calls `stop_services()`.
    tokio::time::timeout(Duration::from_secs(15), gate.0.notified())
        .await
        .unwrap();

    // A concurrent deferred START arriving after publish and before STOP runs must be a no-op.
    retired_native.start_services().await.unwrap();
    assert_eq!(service_calls(&peer).await, (0, 0));

    gate.1.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(15), refresh_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    );
    assert_eq!(service_calls(&peer).await, (0, 0));
    drop(retired_native);
    loaded.shutdown().await;
}

#[tokio::test]
async fn v3_hook_registration_routes_custom_points_and_filters_before_ffi() {
    use crate::engine::hooks::{HookChain, ToolVisibilityInput, ToolVisibilityOutcome};
    let f = Fixture::build(vec![], false).await;
    let chain = HookChain::new(
        super::hooks::entries(&prepared().bundles()[0], &f.loaded, &f.host, false).unwrap(),
    );
    for point in HookPoint::ALL {
        assert!(chain.handles(point), "{}", point.name());
    }
    assert_eq!(
        chain.entries()[0].hook().permission_identity(),
        Some([3; 32])
    );
    assert_eq!(
        chain
            .invoke_declared_in(None, "test/host-peer:custom", json!({"test": 5}))
            .await,
        Some(json!({"test": 5}))
    );
    let command = chain
        .command_execute_before(crate::engine::hooks::NativeCommandBeforeInput {
            session: f.root,
            command: "!".into(),
            arguments: "printf test".into(),
            text: "!printf test".into(),
        })
        .await;
    assert_eq!(
        command,
        crate::engine::hooks::NativeCommandBeforeOutcome::ExecuteUserTool {
            tool: "bash".into(),
            input: json!({"command": "printf test"}),
        }
    );
    let nonmatch = chain
        .tool_visibility(ToolVisibilityInput {
            session: f.root,
            agent: Some(AgentName::new("other")),
            candidate_tools: vec!["read".into()],
            interactive: false,
            depth: 0,
        })
        .await;
    assert!(matches!(nonmatch, ToolVisibilityOutcome::Preserve));
    let counts: b::AwaitReadinessRequest = hook_probe(&f, 1, f.session()).await;
    assert_eq!(counts.handle, 0, "nonmatching agent crossed FFI");
    for seq in 1..=64 {
        chain.dispatch_event(&hya_native_v3_wire::domain::Envelope {
            seq: EventSeq(seq),
            ts_millis: 0,
            event: Event::SessionTitled {
                session: f.root,
                title: "no match".into(),
            },
        });
    }
    let edges: b::AwaitReadinessRequest = hook_probe(&f, 5, f.session()).await;
    assert_eq!(edges.readiness_handle, 0);
    for seq in 65..=128 {
        chain.dispatch_event(&hya_native_v3_wire::domain::Envelope {
            seq: EventSeq(seq),
            ts_millis: 0,
            event: Event::TodosUpdated {
                session: f.root,
                todos: vec![],
            },
        });
    }
    let edges: b::AwaitReadinessRequest = hook_probe(&f, 6, f.session()).await;
    assert_eq!(edges.handle, 64);
    assert!((1..=64).contains(&edges.readiness_handle));
    f.loaded.shutdown().await;
}

#[tokio::test]
async fn v3_tool_after_stages_cross_session_event_and_post_commit_callback() {
    let f = Fixture::build(
        vec![vec![
            FakeStep::ToolCall {
                name: "read".into(),
                input: json!({"path": "hello.txt"}),
            },
            FakeStep::Finish(hya_native_v3_wire::domain::FinishReason::ToolCalls),
        ]],
        true,
    )
    .await;
    let target = f
        .engine
        .create(CreateSession {
            parent: Some(f.root),
            agent: "worker".into(),
            model: "fake".into(),
            workdir: f._dir.path().to_str().unwrap().into(),
            project: Some(f.project),
            kind: SessionKind::Project,
        })
        .await
        .unwrap();
    let _: w::Empty = hook_probe(&f, 3, format!("{}/{target}", f.root)).await;
    f.rpc(
        turn_runner::RUN_TURN,
        h::TurnStartInput {
            session: f.session(),
            prompt: Some("read hello.txt".into()),
            ..Default::default()
        },
    )
    .await;
    let _: w::Empty = hook_probe(&f, 4, f.session()).await;
    let tool_result = f
        .engine
        .replay(f.root)
        .await
        .unwrap()
        .into_iter()
        .find(|e| matches!(&e.event, Event::ToolResult { .. }))
        .unwrap();
    let event = f
        .engine
        .replay(target)
        .await
        .unwrap()
        .into_iter()
        .find(|e| matches!(&e.event, Event::Extension { session, kind, .. } if session == &target && kind == "hook-stage"))
        .unwrap();
    assert!(event.seq.0 > tool_result.seq.0);
    f.loaded.shutdown().await;
}
