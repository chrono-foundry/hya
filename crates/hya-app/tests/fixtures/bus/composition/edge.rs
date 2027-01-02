//! One authorized tool. Both peers verify the multibyte tail and return
//! different selections for unary and stream delivery.
use super::*;
use crate::app::engine_modules::wire::{self, tools};
use crate::plugin::{METHOD_BUS_INVOKE, child_io::codec::MAX_LINE_BYTES, protocol::JsonRpcRequest};
use hya_bus_host::load::process_bus::spec_to_wire;
use hya_domain::domain::bus_mount::CallChainId;
use hya_engine::modules::{ToolCandidate, ToolCodeMode, ToolRef};
use prost::Message as _;

fn capacity(id: &str) -> usize {
    if id == NATIVE {
        return crate::engine::hya_bus::MAX_PAYLOAD;
    }
    // The first calls of a fresh process use single-digit JSON-RPC ids.
    let request = JsonRpcRequest::new(
        1u64,
        METHOD_BUS_INVOKE,
        json!({
            "exact":spec_to_wire(wire::tools_select()),
            "call_chain_id":CallChainId::new(),
            "payload_base64":""
        }),
    );
    let header = serde_json::to_vec(&request).unwrap().len() + 1;
    (MAX_LINE_BYTES - header) / 4 * 3
}

fn description(bytes: usize) -> String {
    let mut msg = tools::ToolSelectionInput {
        provider: "p".into(),
        model: "edge".into(),
        agent: "a".into(),
        candidates: vec![tools::ToolCandidate {
            tool_ref: 31,
            name: "demo".into(),
            description: "x".repeat(bytes),
            estimated_tokens: bytes as u64,
        }],
        ..Default::default()
    };
    let overhead = msg.encoded_len() - bytes;
    let c = &mut msg.candidates[0];
    c.description.replace_range(..4, "edge");
    c.description.truncate(bytes - overhead - '尾'.len_utf8());
    c.description.push('尾');
    c.estimated_tokens = c.description.len() as u64;
    assert_eq!(msg.encoded_len(), bytes);
    msg.candidates.pop().unwrap().description
}

async fn choose(m: &EngineModules, desc: &str) -> Result<ToolSelection, ModuleError> {
    m.tools
        .as_ref()
        .unwrap()
        .select(&ToolSelectionInput {
            provider: "p",
            model: "edge",
            agent: "a",
            depth: 0,
            interactive: false,
            actions: false,
            code_mode: ToolCodeMode::Disabled,
            window_tokens: None,
            candidates: &[ToolCandidate {
                tool_ref: ToolRef(31),
                name: "demo",
                description: desc,
                estimated_tokens: desc.len() as u64,
            }],
        })
        .await
}

fn publish_unary(f: &Fixture, id: &str) {
    let rt = f.engine.runtime_registry();
    let bound = rt.bind_turn(f._dir.path()).unwrap();
    let source = rt
        .published_bundle_sources()
        .into_iter()
        .find(|s| s.provider_label() == id)
        .unwrap();
    let mut mounts = source.mount_nodes().to_vec();
    let mut handlers = Vec::new();
    for mount in &mut mounts {
        if mount.point == "engine.tools/select" {
            assert!(mount.supports_stream);
            mount.supports_stream = false;
        } else if let Some(h) = bound.stream_handler(id, &mount.point, None) {
            handlers.push(h.clone());
        }
    }
    let source = source
        .with_mount_nodes(mounts)
        .with_stream_handlers(handlers);
    rt.refresh(|candidate| candidate.upsert_sources(vec![source]))
        .unwrap();
    assert!(
        rt.active_snapshot()
            .bind_pure_stream(id, &wire::tools_select())
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn unary_capacity_and_next_byte_with_and_without_stream_support() {
    for layout in LAYOUTS {
        let f = Fixture::build_without_direct_load().await;
        let refresh = layout.publish(&f).await;
        let m = refresh.bind(f.root, &Arc::default()).await.unwrap();
        layout.check(&m);
        let id = layout.provider("tools");
        let limit = capacity(id);
        let fits = description(limit);
        let over = description(limit + 1);
        assert_eq!(
            choose(&m, &fits).await,
            Ok(ToolSelection::Select(vec![])),
            "{layout:?} {limit}"
        );
        assert_eq!(
            choose(&m, &over).await,
            Ok(ToolSelection::Select(vec![ToolRef(31)])),
            "{layout:?} {limit}"
        );
        publish_unary(&f, id);
        let next = refresh
            .bind(SessionId::new(), &Arc::default())
            .await
            .unwrap();
        layout.check(&next);
        assert_eq!(
            choose(&next, &over).await,
            Err(ModuleError::StreamRequired),
            "{layout:?}"
        );
        assert_eq!(
            choose(&next, "edge尾").await,
            Ok(ToolSelection::Select(vec![]))
        );
        // The earlier binding still owns its stream. Revoke while it is open.
        let inflight = choose(&m, &over);
        tokio::pin!(inflight);
        assert!(futures::poll!(&mut inflight).is_pending());
        m.tools
            .as_ref()
            .unwrap()
            .binding()
            .unwrap()
            .revoked
            .cancel();
        assert_eq!(inflight.await, Err(ModuleError::Cancelled));
    }
}
