#![allow(clippy::unwrap_used)]

use hya_engine::{AgentCatalog, RuntimeRegistry};
use std::cell::Cell;
use std::sync::Arc;
use std::time::Instant;

pub(super) fn runtime() -> RuntimeRegistry {
    let bundles = hya_bundle::BundleCatalog::from_prepared(&[]).unwrap();
    RuntimeRegistry::new(
        hya_tool::ToolRegistry::default(),
        Arc::new(AgentCatalog::new(Arc::new(bundles)).unwrap()),
    )
}

thread_local! {
    static LOCKS: Cell<Option<[(f64, f64); 3]>> = const { Cell::new(None) };
}

pub(super) struct LockSpan(Option<(usize, Instant)>);

pub(super) fn begin_wait() -> Option<Instant> {
    LOCKS.get().map(|_| Instant::now())
}

pub(super) fn acquired(start: Option<Instant>, index: usize) -> LockSpan {
    LockSpan(start.map(|start| {
        let now = Instant::now();
        let mut totals = LOCKS.get().unwrap();
        totals[index].0 += (now - start).as_secs_f64();
        LOCKS.set(Some(totals));
        (index, now)
    }))
}

impl Drop for LockSpan {
    fn drop(&mut self) {
        if let Some((index, start)) = self.0 {
            let mut totals = LOCKS.get().unwrap();
            totals[index].1 += start.elapsed().as_secs_f64();
            LOCKS.set(Some(totals));
        }
    }
}

/// Time 64 calls per worker after the fixture has initialized its caches.
pub(super) async fn refresh_batch(
    name: &str,
    sample: usize,
    concurrency: usize,
    call: impl AsyncFn(),
) {
    LOCKS.set(Some([(0., 0.); 3]));
    let t = Instant::now();
    let call = &call;
    futures::future::join_all((0..concurrency).map(|_| async move {
        for _ in 0..64 {
            call().await;
        }
    }))
    .await;
    let us = 1e6 / (concurrency * 64) as f64;
    let [outer, generation, project] = LOCKS.take().unwrap();
    println!(
        "refresh sample={sample} kind={name} concurrency={concurrency} wall_per_call_us={:.3} outer_wait_us={:.3} outer_hold_us={:.3} generation_wait_us={:.3} generation_hold_us={:.3} project_wait_us={:.3} project_hold_us={:.3}",
        t.elapsed().as_secs_f64() * us,
        outer.0 * us,
        outer.1 * us,
        generation.0 * us,
        generation.1 * us,
        project.0 * us,
        project.1 * us
    );
}

pub(super) fn context(bytes: usize) -> hya_provider::CompletionRequest {
    // Code-like history with newlines/quoting and 200 distinct conversation
    // messages. The byte count denotes input text before JSON escaping.
    let source = "pub fn search(path: &str) {\n    println!(\"scan {path}\");\n}\n";
    let each = bytes / 200;
    let text = source.repeat(each.div_ceil(source.len()))[..each].to_owned();
    let model = hya_proto::ModelRef::new("offline/echo");
    let agent = hya_proto::AgentName::new("build");
    let messages = (0..200)
        .map(|index| {
            let id = hya_proto::MessageId::new();
            let parts = vec![hya_proto::Part::Text {
                id: hya_proto::PartId::new(),
                text: text.clone(),
            }];
            if index % 2 == 0 {
                hya_proto::Message::User { id, parts }
            } else {
                hya_proto::Message::Assistant {
                    id,
                    parts,
                    agent: agent.clone(),
                    model: model.clone(),
                    finish: None,
                    last_step_start: None,
                    last_round: None,
                    tokens: None,
                }
            }
        })
        .collect();
    hya_core::kernel::request::request_with_messages(
        "Measure a streamed coding request.",
        Vec::new(),
        &model,
        messages,
        None,
    )
}

#[test]
#[ignore = "serial release baseline"]
fn read_in_code_canonical_request() {
    for bytes in [1_200_000, 2_400_000] {
        let request = context(bytes);
        for sample in 0..5 {
            let start = Instant::now();
            for _ in 0..64 {
                std::hint::black_box(hya_core::kernel::request::request_sha256(&request).unwrap());
            }
            println!(
                "digest sample={sample} text_bytes={bytes} us={:.3}",
                start.elapsed().as_secs_f64() * 1e6 / 64.
            );
        }
    }
}

#[test]
#[ignore = "serial release baseline"]
fn read_in_code_canonical_path() {
    use hya_engine::catalog_scope::canonical_project_path;
    use std::hint::black_box;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    for sample in 0..5 {
        for (name, path) in [("existing", "src"), ("missing", "src/new/nested/file.rs")] {
            let path = root.join(path);
            let t = Instant::now();
            for _ in 0..1000 {
                assert_eq!(
                    black_box(canonical_project_path(black_box(&path)).unwrap()),
                    path
                );
            }
            println!(
                "path sample={sample} kind={name} us={:.3}",
                t.elapsed().as_secs_f64() * 1e3
            );
        }
    }
}

fn hook_input(
    session: hya_proto::SessionId,
    params: serde_json::Value,
) -> hya_runtime_abi::NativeChatParamsInput {
    hya_runtime_abi::NativeChatParamsInput {
        session,
        root_session: session,
        agent: Some(hya_proto::AgentName::new("build")),
        message: hya_proto::MessageId::new(),
        params,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "serial release baseline; requires HYA_BENCH_WORKSPACE_LIB"]
async fn read_in_code_workspace_chat_params() {
    use crate::host_runtime::AppHostRuntime;
    use hya_engine::{
        AgentSpec, CategoryRegistry, EventBus, HookChain, SessionEngine, chat_params_value,
    };
    use hya_proto::{Event, OwnerRunId, SessionId, SessionKind};
    use hya_tool::{PermissionPlane, PermissionRules};
    use std::hint::black_box;
    use std::path::PathBuf;

    let library = PathBuf::from(std::env::var_os("HYA_BENCH_WORKSPACE_LIB").unwrap());
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    std::fs::write(&config,
        "schema_version = 3\n[references.docs]\npath = './docs'\ndescription = 'Baseline fixture'\n").unwrap();
    let store = hya_store::SessionStore::connect_memory().await.unwrap();
    let session = SessionId::new();
    let agent = AgentSpec {
        name: "build".into(),
        model: "offline/echo".into(),
        system_prompt: String::new(),
        workdir: dir.path().to_path_buf(),
        reasoning: None,
    };
    store
        .append_event(
            session,
            &Event::SessionCreated {
                session,
                parent: None,
                agent: agent.name.clone(),
                model: agent.model.clone(),
                workdir: dir.path().to_string_lossy().into_owned(),
                project: None,
                kind: SessionKind::Temporary,
            },
        )
        .await
        .unwrap();
    let router = Arc::new(hya_provider::ProviderRouter::new());
    let engine = Arc::new(SessionEngine::new(
        store.clone(),
        router.clone(),
        Arc::new(runtime()),
        PermissionPlane::new(PermissionRules::default()).0,
        EventBus::default(),
    ));
    let host = Arc::new(AppHostRuntime::new(
        store,
        OwnerRunId::new(),
        config,
        router,
        agent,
        Arc::new(CategoryRegistry::default()),
    ));
    host.attach_engine(&engine);
    let registrations =
        hya_tool_loader::load_v2_from_path("hya/workspace-files", &library, host).unwrap();
    let chain = Arc::new(HookChain::of_hooks(registrations.hooks));
    assert!(chain.handles(hya_engine::HookPoint::ChatParams));

    for bytes in [1_200_000, 2_400_000] {
        let request = context(bytes);
        let input = hook_input(session, chat_params_value(&request));
        let json_bytes = serde_json::to_vec(&input).unwrap().len();
        let warm = chain.chat_params(input.clone()).await;
        assert!(
            warm["system"]
                .as_str()
                .unwrap()
                .contains("<available_references>")
        );
        for sample in 0..5 {
            let mut prepare = 0.;
            let mut encode = 0.;
            for _ in 0..32 {
                let t = Instant::now();
                let input = hook_input(session, chat_params_value(&request));
                prepare += t.elapsed().as_secs_f64();
                let t = Instant::now();
                black_box(serde_json::to_vec(&input).unwrap());
                encode += t.elapsed().as_secs_f64();
            }
            let us = 1e6 / 32.;
            println!(
                "native sample={sample} text_bytes={bytes} json_bytes={json_bytes} prepare_us={:.3} diagnostic_encode_us={:.3}",
                prepare * us,
                encode * us,
            );

            let input = Arc::new(input.clone());
            for concurrency in [1, 32] {
                const CALLS: usize = 32;
                let ready = Arc::new(tokio::sync::Barrier::new(concurrency + 1));
                let mut workers = Vec::new();
                for _ in 0..concurrency {
                    let ready = Arc::clone(&ready);
                    let chain = Arc::clone(&chain);
                    let input = Arc::clone(&input);
                    workers.push(tokio::spawn(async move {
                        let mut latencies = Vec::with_capacity(CALLS);
                        ready.wait().await;
                        for _ in 0..CALLS {
                            let input = (*input).clone();
                            let start = Instant::now();
                            let reply = chain.chat_params(input).await;
                            latencies.push(start.elapsed().as_secs_f64() * 1e6);
                            assert!(
                                reply["system"]
                                    .as_str()
                                    .unwrap()
                                    .contains("<available_references>")
                            );
                        }
                        latencies
                    }));
                }
                let start = Instant::now();
                ready.wait().await;
                let mut latencies = Vec::new();
                for worker in workers {
                    latencies.extend(worker.await.unwrap());
                }
                let throughput = latencies.len() as f64 / start.elapsed().as_secs_f64();
                latencies.sort_by(f64::total_cmp);
                let at = |percent: usize| latencies[(latencies.len() * percent).div_ceil(100) - 1];
                println!(
                    "native_concurrency sample={sample} text_bytes={bytes} concurrency={concurrency} p50_us={:.3} p99_us={:.3} calls_per_s={throughput:.3}",
                    at(50usize),
                    at(99usize)
                );
            }
        }
    }
}

#[tokio::test]
#[ignore = "serial release baseline; requires python3"]
async fn read_in_code_plugin_chat_params() {
    use crate::plugin_adapter::PluginHostAdapter;
    use hya_engine::{HookChain, chat_params_value};
    use hya_plugin::config::PluginSpec;
    use hya_plugin::messages::{
        ChatParamsOutcomeWire, ChatParamsParams, HookName, HostInfo, PluginKindWire,
        WireCompletionRequest,
    };
    use hya_plugin::protocol::JsonRpcRequest;
    use hya_proto::SessionId;
    use std::hint::black_box;

    // Both adapter kinds use the same typed wire path. The child verifies
    // that shape and returns a full rewritten request over real stdio.
    const PEER: &str = r#"import json, sys
kind, mode = sys.argv[1:]
for line in sys.stdin:
    r = json.loads(line)
    if 'id' not in r:
        continue
    if r['method'] == 'initialize':
        result = {'protocol_version':1,'plugin':{'id':'baseline','version':'1','kind':kind},'hooks':[{'name':'chat.params'}]}
    elif r['method'] == 'hook/chat.params':
        request = r['params']['request']
        assert len(request['messages']) == 200
        request['system'] += '\npeer verified'
        if mode == 'compact':
            request['messages'] = []
        result = {'outcome':'continue', 'request':request}
    else:
        result = {}
    print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':result}, separators=(',',':')), flush=True)
"#;

    let session = SessionId::new();
    for (name, kind) in [
        ("bun", PluginKindWire::Bun),
        ("claude", PluginKindWire::Claude),
    ] {
        let connect = async |mode: &str| {
            let spec = PluginSpec {
                id: "baseline".into(),
                kind,
                command: vec![
                    "python3".into(),
                    "-c".into(),
                    PEER.into(),
                    name.into(),
                    mode.into(),
                ],
                timeout_ms: Some(10000),
                env: Default::default(),
                config: Default::default(),
                plugin_dir: None,
                launch: Default::default(),
            };
            Arc::new(
                hya_plugin::PluginHost::connect(
                    spec,
                    HostInfo {
                        name: "baseline".into(),
                        version: "1".into(),
                    },
                    None,
                )
                .await
                .unwrap(),
            )
        };
        let host = connect("compact").await;
        let adapter: Arc<dyn hya_engine::NativeHook> =
            Arc::new(PluginHostAdapter::new(host.clone()));
        let chain = HookChain::of_hooks([adapter]);
        for bytes in [1_200_000, 2_400_000] {
            let request = context(bytes);
            let input = hook_input(session, chat_params_value(&request));
            let mut rpc_bytes = 0;
            for sample in 0..5 {
                let mut build = 0.;
                let mut encode = 0.;
                let mut roundtrip = 0.;
                for _ in 0..16 {
                    let ctrl = input.clone();
                    let t = Instant::now();
                    let request: WireCompletionRequest =
                        serde_json::from_value(ctrl.params).unwrap();
                    let params = ChatParamsParams {
                        session: ctrl.session,
                        root_session: Some(ctrl.root_session),
                        agent: ctrl.agent,
                        message: ctrl.message,
                        request: request.clone(),
                    };
                    let frame = JsonRpcRequest::new(
                        1,
                        HookName::ChatParams.method(),
                        serde_json::to_value(params).unwrap(),
                    );
                    build += t.elapsed().as_secs_f64();
                    let t = Instant::now();
                    let decoded = black_box(serde_json::to_vec(&frame).unwrap());
                    encode += t.elapsed().as_secs_f64();
                    rpc_bytes = decoded.len() + 1;
                    let next = input.clone();
                    let t = Instant::now();
                    let reply = chain.chat_params(next).await;
                    roundtrip += t.elapsed().as_secs_f64();
                    assert!(reply["system"].as_str().unwrap().ends_with("peer verified"));
                }
                let echo = connect("echo").await;
                let plugin = echo.prepared_plugins().pop().unwrap();
                let params = ChatParamsParams {
                    session,
                    root_session: Some(session),
                    agent: input.agent.clone(),
                    message: input.message,
                    request: serde_json::from_value(input.params.clone()).unwrap(),
                };
                let t = Instant::now();
                let failure = plugin
                    .call_hook::<_, ChatParamsOutcomeWire>(HookName::ChatParams, &params)
                    .await
                    .unwrap_err();
                let oversized_us = t.elapsed().as_secs_f64() * 1e6;
                assert!(failure.contains("1048576"), "{failure}");
                echo.terminate().await.unwrap();
                let us = 1e6 / 16.;
                println!(
                    "plugin_context sample={sample} kind={name} text_bytes={bytes} rpc_bytes={rpc_bytes} build_us={:.3} encode_us={:.3} compact_reply_us={:.3} oversized_reply_us={oversized_us:.3}",
                    build * us,
                    encode * us,
                    roundtrip * us
                );
            }
        }
        host.terminate().await.unwrap();
    }
}
