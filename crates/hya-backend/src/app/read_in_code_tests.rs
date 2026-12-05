#![allow(clippy::unwrap_used)]

use crate::engine::{AgentCatalog, RuntimeRegistry};
use std::cell::Cell;
use std::sync::Arc;
use std::time::Instant;

pub(super) fn runtime() -> RuntimeRegistry {
    let bundles = crate::bundle::BundleCatalog::from_prepared(&[]).unwrap();
    RuntimeRegistry::new(
        crate::tool::ToolRegistry::default(),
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

pub(super) fn context(bytes: usize) -> crate::provider::CompletionRequest {
    // Code-like history with newlines/quoting and 200 distinct conversation
    // messages. The byte count denotes input text before JSON escaping.
    let source = "pub fn search(path: &str) {\n    println!(\"scan {path}\");\n}\n";
    let each = bytes / 200;
    let text = source.repeat(each.div_ceil(source.len()))[..each].to_owned();
    let model = hya_native_v3_wire::domain::ModelRef::new("offline/echo");
    let agent = hya_native_v3_wire::domain::AgentName::new("build");
    let messages = (0..200)
        .map(|index| {
            let id = hya_native_v3_wire::domain::MessageId::new();
            let parts = vec![hya_native_v3_wire::domain::Part::Text {
                id: hya_native_v3_wire::domain::PartId::new(),
                text: text.clone(),
            }];
            if index % 2 == 0 {
                hya_native_v3_wire::domain::Message::User { id, parts }
            } else {
                hya_native_v3_wire::domain::Message::Assistant {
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
    crate::core_kernel::kernel::request::request_with_messages(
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
                std::hint::black_box(
                    crate::core_kernel::kernel::request::request_sha256(&request).unwrap(),
                );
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
    use crate::engine::catalog_scope::canonical_project_path;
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

fn hook_context(
    session: hya_native_v3_wire::domain::SessionId,
) -> crate::engine::hooks::ChatParamsContext {
    crate::engine::hooks::ChatParamsContext {
        session,
        root_session: session,
        agent: Some(hya_native_v3_wire::domain::AgentName::new("build")),
        message: hya_native_v3_wire::domain::MessageId::new(),
    }
}

#[cfg(unix)]
async fn workspace_chat_params() -> (
    crate::engine::HookChain,
    hya_native_v3_wire::domain::SessionId,
    Arc<crate::engine::SessionEngine>,
    tempfile::TempDir,
    Arc<crate::tool_loader::LoadedV3>,
) {
    use crate::app::host_runtime::AppHostRuntime;
    use crate::engine::{AgentSpec, CategoryRegistry, EventBus, HookChain, SessionEngine};
    use crate::tool::{PermissionPlane, PermissionRules};
    use hya_native_v3_wire::domain::{Event, OwnerRunId, SessionId, SessionKind};
    use std::path::PathBuf;

    let archive = PathBuf::from(std::env::var_os("HYA_BENCH_WORKSPACE_PACKAGE").unwrap());
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    std::fs::write(&config,
        "schema_version = 3\n[references.docs]\npath = './docs'\ndescription = 'Baseline fixture'\n").unwrap();
    let store = crate::store::SessionStore::connect_memory().await.unwrap();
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
    let router = Arc::new(crate::provider::ProviderRouter::new());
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
    let package = crate::bundle::inspect_public_package(&std::fs::read(archive).unwrap()).unwrap();
    let bundle = &package.bundles()[0];
    let (loaded, _, _) = crate::app::native_v3::load(bundle, &host).unwrap();
    let mut chain = HookChain::default();
    for entry in crate::app::native_v3::hooks::entries(bundle, &loaded, &host, false).unwrap() {
        chain.push(entry);
    }
    assert!(chain.handles(crate::engine::HookPoint::ChatParams));
    (chain, session, engine, dir, loaded)
}

#[cfg(unix)]
#[path = "request_setup_perf_tests.rs"]
mod request_setup;

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "serial release baseline; requires HYA_BENCH_WORKSPACE_PACKAGE"]
async fn read_in_code_workspace_chat_params() {
    let (chain, session, _engine, _dir, _loaded) = workspace_chat_params().await;
    let chain = Arc::new(chain);

    for bytes in [1_200_000, 2_400_000] {
        let request = Arc::new(context(bytes));
        let mut warm = (*request).clone();
        chain.chat_params(hook_context(session), &mut warm).await;
        assert!(warm.system.unwrap().contains("<available_references>"));
        for sample in 0..5 {
            for concurrency in [1, 32] {
                const CALLS: usize = 32;
                let ready = Arc::new(tokio::sync::Barrier::new(concurrency + 1));
                let mut workers = Vec::new();
                for _ in 0..concurrency {
                    let ready = Arc::clone(&ready);
                    let chain = Arc::clone(&chain);
                    let mut request = (*request).clone();
                    let system = request.system.clone();
                    workers.push(tokio::spawn(async move {
                        let mut latencies = Vec::with_capacity(CALLS);
                        ready.wait().await;
                        for _ in 0..CALLS {
                            request.system.clone_from(&system);
                            let start = Instant::now();
                            chain.chat_params(hook_context(session), &mut request).await;
                            latencies.push(start.elapsed().as_secs_f64() * 1e6);
                            assert!(
                                request
                                    .system
                                    .as_deref()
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

fn chat_context(bytes: usize) -> crate::provider::CompletionRequest {
    let mut request = context(bytes);
    request.tools.push(hya_native_v3_wire::domain::ToolSchema {
        name: "read".into(),
        description: "Read a file".into(),
        input_schema: serde_json::json!({"type":"object"}),
        output_schema: None,
    });
    request
}

#[tokio::test]
async fn native_params_only_keeps_large_context_in_place() {
    use crate::engine::{HookChain, HookPoint, NativeHook};
    use crate::tool::host_runtime::{HostError, NativeChatParamsInput};
    use futures::future::BoxFuture;
    use serde_json::{Value, json};

    struct References;
    impl NativeHook for References {
        fn id(&self) -> &str {
            "references-test"
        }

        fn hook_points(&self) -> &[HookPoint] {
            &[HookPoint::ChatParams]
        }

        fn chat_params<'a>(
            &'a self,
            mut input: NativeChatParamsInput,
        ) -> BoxFuture<'a, Result<Value, HostError>> {
            Box::pin(async move {
                assert!(input.params.get("messages").is_none());
                assert!(input.params.get("tools").is_none());
                let incoming = serde_json::to_vec(&input.params).unwrap().len();
                // workspace-files uses this ABI pattern, updating system on the input object.
                input.params["system"] = json!("<available_references>docs</available_references>");
                let outgoing = serde_json::to_vec(&input.params).unwrap().len();
                println!("native params_only payload bytes={incoming}/{outgoing}");
                assert!(incoming < 4096 && outgoing < 4096);
                Ok(input.params)
            })
        }
    }

    let chain = HookChain::of_hooks([Arc::new(References) as Arc<dyn NativeHook>]);
    for bytes in [640_000, 1_310_000, 2_410_000] {
        let mut request = chat_context(bytes);
        let messages = request.messages.as_ptr();
        let tools = request.tools.as_ptr();
        print!("transcript_bytes={bytes} ");
        chain
            .chat_params(
                hook_context(hya_native_v3_wire::domain::SessionId::new()),
                &mut request,
            )
            .await;
        assert_eq!(request.messages.as_ptr(), messages);
        assert_eq!(request.tools.as_ptr(), tools);
        assert_eq!(
            request.system.as_deref(),
            Some("<available_references>docs</available_references>")
        );
    }
}

#[tokio::test]
async fn plugin_chat_params_scopes_over_stdio() {
    use crate::app::plugin_adapter::PluginHostAdapter;
    use crate::engine::{HookChain, HookEntry};
    use crate::plugin::config::PluginSpec;
    use crate::plugin::messages::{HostInfo, PluginKindWire};
    use hya_native_v3_wire::domain::{Message, Part, SessionId};

    const PEER: &str = r#"import json, sys
scope = sys.argv[1]
def frame(id, result):
    return json.dumps({'jsonrpc':'2.0','id':id,'result':result}, separators=(',',':')) + '\n'
for line in sys.stdin:
    r = json.loads(line)
    if 'id' not in r:
        continue
    if r['method'] == 'initialize':
        result = {'protocol_version':1,'plugin':{'id':'scoped','version':'1','kind':'rust'},'hooks':[{'name':'chat.params','scope':scope}]}
    elif r['method'] == 'hook/chat.params':
        params = r['params']
        req = params['request']
        assert params['scope'] == scope
        patch = {'system': None, 'extra': {'x-test': 'scoped'}}
        if scope == 'params_only':
            assert 'messages' not in req and 'tools' not in req
        elif scope == 'last_message':
            assert len(req['messages']) == 1 and 'tools' not in req
            patch['messages'] = []
        else:
            assert len(req['messages']) == 200 and len(req['tools']) == 1
            req['messages'][0]['parts'][0]['text'] += ' [rewritten]'
            patch['messages'] = req['messages']
        result = {'outcome':'continue', 'patch':patch}
        incoming, outgoing = len(line.encode()), len(frame(r['id'],result).encode())
        if scope == 'params_only':
            assert incoming < 4096 and outgoing < 4096
        if scope == 'full_history':
            assert incoming >= 2410000 and outgoing >= 2410000
        patch['extra']['x-wire-bytes'] = f'{incoming}/{outgoing}'
        # Count the exact frame, including the diagnostic itself.
        outgoing = len(frame(r['id'],result).encode())
        patch['extra']['x-wire-bytes'] = f'{incoming}/{outgoing}'
    else:
        result = {}
    print(frame(r['id'],result), end='', flush=True)
"#;

    for (scope, sizes) in [
        ("params_only", &[640_000, 1_310_000, 2_410_000][..]),
        ("last_message", &[2_410_000][..]),
        ("full_history", &[2_410_000][..]),
    ] {
        let spec = PluginSpec {
            id: "scoped".into(),
            kind: PluginKindWire::Rust,
            command: vec!["python3".into(), "-c".into(), PEER.into(), scope.into()],
            timeout_ms: Some(10_000),
            env: Default::default(),
            config: Default::default(),
            plugin_dir: None,
            launch: Default::default(),
        };
        let host = Arc::new(
            crate::plugin::PluginHost::connect(
                spec,
                HostInfo {
                    name: "test".into(),
                    version: "1".into(),
                },
                None,
            )
            .await
            .unwrap(),
        );
        let adapter = Arc::new(PluginHostAdapter::new(host.clone()));
        let chain = HookChain::new(vec![HookEntry::retaining(adapter.clone(), adapter)]);
        for &bytes in sizes {
            let mut request = chat_context(bytes);
            let messages = request.messages.as_ptr();
            let tools = request.tools.as_ptr();
            chain
                .chat_params(hook_context(SessionId::new()), &mut request)
                .await;
            assert!(request.system.is_none());
            assert_eq!(request.headers["x-test"], "scoped");
            println!(
                "plugin {scope} transcript_bytes={bytes} frame bytes={}",
                request.headers["x-wire-bytes"]
            );
            assert_eq!(request.tools.as_ptr(), tools);
            if scope == "full_history" {
                let Message::User { parts, .. } = &request.messages[0] else {
                    panic!("first message")
                };
                let Part::Text { text, .. } = &parts[0] else {
                    panic!("first part")
                };
                assert!(text.ends_with(" [rewritten]"));
                assert_eq!(request.messages.len(), 200);
            } else {
                assert_eq!(request.messages.as_ptr(), messages);
                assert_eq!(
                    request.messages.len(),
                    if scope == "last_message" { 199 } else { 200 }
                );
            }
        }
        host.terminate().await.unwrap();
    }
}
