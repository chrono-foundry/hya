use std::sync::Arc;

use hya_backend::app::{plugin_adapter::PluginHostAdapter, runtime};
use hya_backend::engine::{
    AgentCatalog, AgentSpec, CreateSession, EventBus, HookChain, HookEntry, RuntimeRegistry,
    SessionEngine,
};
use hya_native_v3_wire::domain::context_tokens::TokenAccounting;
use hya_native_v3_wire::domain::{Event, FinishReason, SessionKind, bench::phase};
use hya_plugin::{PluginHost, config::PluginSpec, messages::PluginKindWire};
use hya_provider::{ProviderRouter, ReasoningReplayPolicy};
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_tool::{PermissionPlane, PermissionRules};
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn params_only_process_plugin_preserves_both_incremental_passes_across_rounds() {
    let _serial = super::serial().await;
    let script = r#"
import json, sys
calls = 0
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    result = {}
    if msg["method"] == "initialize":
        result = {"protocol_version":1, "plugin":{"id":"budget", "version":"1", "kind":"rust"},
                  "hooks":[{"name":"chat.params", "scope":"params_only"}]}
    elif msg["method"] == "hook/chat.params":
        req = msg["params"]["request"]
        assert "messages" not in req and "tools" not in req
        calls += 1
        result = {"outcome":"continue", "patch":{
            "max_output_tokens":100 + calls, "temperature":0.5, "extra":{"x-budget":"tracked"}
        }}
    print(json.dumps({"jsonrpc":"2.0", "id":msg["id"], "result":result}), flush=True)
"#;
    let host = Arc::new(
        PluginHost::connect(
            PluginSpec {
                id: "budget".into(),
                kind: PluginKindWire::Rust,
                command: vec!["python3".into(), "-c".into(), script.into()],
                timeout_ms: Some(4000),
                env: Default::default(),
                config: Default::default(),
                plugin_dir: None,
                launch: Default::default(),
            },
            runtime::host_info(),
            None,
        )
        .await
        .unwrap(),
    );
    let adapter = Arc::new(PluginHostAdapter::new(host.clone()));
    let chain = HookChain::new(vec![HookEntry::retaining(adapter.clone(), adapter)]);
    let tool_round = || {
        vec![
            FakeStep::ToolCall {
                name: "todo".into(),
                input: json!({"ops": []}),
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ]
    };
    let provider = Arc::new(FakeProvider::scripted_turns(vec![
        tool_round(),
        tool_round(),
        vec![
            FakeStep::Text("done".into()),
            FakeStep::Finish(FinishReason::Stop),
        ],
    ]));
    let catalog = hya_bundle::BundleCatalog::from_prepared(&[]).unwrap();
    let registry = RuntimeRegistry::new(
        runtime::bare_tool_registry(),
        Arc::new(AgentCatalog::new(Arc::new(catalog)).unwrap()),
    );
    let engine = SessionEngine::new(
        hya_store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(provider.clone())),
        Arc::new(registry),
        PermissionPlane::new(PermissionRules::default()).0,
        EventBus::default(),
    )
    .with_hook_chain(chain);
    let dir = tempfile::tempdir().unwrap();
    let agent = AgentSpec {
        name: "hya-bare".into(),
        model: "fake/model".into(),
        system_prompt: "Follow the user request.".into(),
        workdir: dir.path().into(),
        reasoning: None,
    };
    let session = engine
        .create(CreateSession {
            parent: None,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: dir.path().to_string_lossy().into_owned(),
            project: None,
            kind: SessionKind::Project,
        })
        .await
        .unwrap();
    engine
        .admit_user_prompt(session, "keep this history ".repeat(16_000))
        .await
        .unwrap();

    let before = phase::counters();
    phase::set_enabled(true);
    let result = engine
        .run_turn(session, &agent, CancellationToken::new())
        .await;
    phase::set_enabled(false);
    assert_eq!(result.unwrap(), FinishReason::Stop);
    let after = phase::counters();
    let counters: [u64; phase::COUNTER_NAMES.len()] =
        std::array::from_fn(|index| after[index] - before[index]);
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(counters[phase::REQUEST_TOKEN_FULL_SCANS], 0);
    assert_eq!(counters[phase::REQUEST_HASH_PREFIX_HITS], 2);
    let accounting = TokenAccounting::default().with_tool_images(false);
    let mut expected_tokens = 0;
    let mut expected_hashes = Vec::new();
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request.max_output_tokens, Some(101 + index as u32));
        assert_eq!(request.temperature, Some(0.5));
        assert_eq!(request.headers["x-budget"], "tracked");
        expected_tokens += accounting.estimate_request(
            &request.messages,
            request.system.as_deref(),
            &request.tools,
            ReasoningReplayPolicy::None,
        );
        expected_hashes.push(hya_backend::core::kernel::request::request_sha256(request).unwrap());
    }
    let hashes: Vec<_> = engine
        .store()
        .replay(session)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|envelope| match envelope.event {
            Event::StepStarted {
                view: Some(view), ..
            } => Some(view.request_sha256),
            _ => None,
        })
        .collect();
    assert_eq!(
        counters[phase::ADMITTED_INPUT_TOKENS],
        expected_tokens as u64
    );
    assert_eq!(hashes, expected_hashes);
    host.terminate().await.unwrap();
}
