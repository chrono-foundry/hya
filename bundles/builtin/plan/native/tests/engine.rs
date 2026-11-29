//! `hya/plan` through the engine's turn loop: the library's `plan_exit` tool
//! and `tool.visibility` hook offer `plan_exit` to a round only when a human
//! can answer it. The library is the cdylib Cargo builds in this invocation.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use hya_bundle::BundleCatalog;
use hya_engine::{
    AgentCatalog, AgentSpec, CreateSession, EventBus, RuntimeRegistry, SessionEngine,
};
use hya_proto::{AgentName, FinishReason, ModelRef, SessionKind};
use hya_provider::ProviderRouter;
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_store::SessionStore;
use hya_tool::{InteractionPlane, PermissionPlane, PermissionRules};
use tokio_util::sync::CancellationToken;

/// The tool names the first round offers, with or without a live question
/// receiver.
async fn offered_tools(interactive: bool) -> Vec<String> {
    hya_bundle_prepare::install_source_preparer();
    let registry = hya_engine::kernel::tools::standard_registry();
    let mut regs = hya_tool_loader::load_native_bundles(
        &registry,
        &["hya/plan"],
        hya_tool_loader::noop_host_runtime(),
    )
    .unwrap();
    let hooks = regs.pop().unwrap().1.hooks;
    let roster = hya_bundle::first_party_bundle("hya/core-agents").unwrap();
    let catalog = AgentCatalog::new(Arc::new(
        BundleCatalog::from_verified_catalogs(&[roster]).unwrap(),
    ))
    .unwrap();
    let runtime = Arc::new(RuntimeRegistry::new(registry, Arc::new(catalog)));
    let provider = Arc::new(FakeProvider::scripted_turns(vec![vec![
        FakeStep::Text("done".into()),
        FakeStep::Finish(FinishReason::Stop),
    ]]));
    let (interaction, questions) = InteractionPlane::new();
    if !interactive {
        drop(questions);
    }
    let (permission, _asks) = PermissionPlane::new(PermissionRules::default());
    let engine = SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(provider.clone())),
        runtime,
        permission,
        EventBus::default(),
    )
    .with_hook_list(hooks)
    .with_interaction(interaction);
    let workdir = std::env::temp_dir();
    let session = engine
        .create(CreateSession {
            parent: None,
            agent: AgentName::new("hya-main"),
            model: ModelRef::new("fake"),
            workdir: workdir.to_string_lossy().into_owned(),
            project: None,
            kind: SessionKind::Project,
        })
        .await
        .unwrap();
    engine
        .admit_user_prompt(session, "go".into())
        .await
        .unwrap();
    let agent = AgentSpec {
        name: AgentName::new("hya-main"),
        model: ModelRef::new("fake"),
        system_prompt: String::new(),
        workdir,
        reasoning: None,
    };
    engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    provider.requests()[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str().to_owned())
        .collect()
}

#[tokio::test]
async fn plan_exit_is_offered_only_when_a_human_can_answer() {
    for interactive in [false, true] {
        let names = offered_tools(interactive).await;
        assert_eq!(
            names.iter().any(|name| name == "plan_exit"),
            interactive,
            "{names:?}"
        );
        assert!(names.iter().any(|name| name == "read"), "{names:?}");
    }
}
