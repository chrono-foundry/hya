#![allow(clippy::unwrap_used, clippy::expect_used)]

use futures::future::BoxFuture;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::provider::ProviderRouter;
use crate::provider_test_support::{FakeProvider, FakeStep};
use crate::tool::host_runtime::BundleClaimRequest;
use crate::tool::{PermissionPlane, PermissionRules};
use hya_native_v3_wire::domain::{
    ActorClaim, ActorEpoch, AgentName, FinishReason, ModelRef, OwnerRunId, SessionId,
};
use tokio_util::sync::CancellationToken;

use super::{DrivenTurn, DrivenTurnEnd, FencedSidecars};
use crate::core_kernel::CoreError;
use crate::engine::engine::{AgentSpec, SessionEngine};
use crate::engine::sidecar::{
    BoundSidecarFactory, SidecarEnvironment, SidecarHandle, SidecarStart,
};
use crate::engine::{CreateSession, EventBus};

#[derive(Default)]
struct Counts {
    started: AtomicUsize,
    stopped: AtomicUsize,
}

/// Starts sidecars that count their lifecycle; `lose` fires each loss token
/// as soon as the sidecar is ready.
struct FakeSidecars {
    counts: Arc<Counts>,
    lose: bool,
}

struct FakeHandle {
    counts: Arc<Counts>,
    loss: CancellationToken,
    lose: bool,
}

impl SidecarHandle for FakeHandle {
    fn ready<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            if self.lose {
                self.loss.cancel();
            }
            Ok(())
        })
    }

    fn shutdown<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.counts.stopped.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }

    fn loss_token(&self) -> Option<CancellationToken> {
        Some(self.loss.clone())
    }
}

impl BoundSidecarFactory for FakeSidecars {
    fn start<'a>(
        &'a self,
        start: SidecarStart,
    ) -> BoxFuture<'a, Result<Box<dyn SidecarHandle>, CoreError>> {
        Box::pin(async move {
            assert_eq!(
                start.lifecycle,
                crate::engine::sidecar::SidecarLifecycle::Persistent
            );
            self.counts.started.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeHandle {
                counts: Arc::clone(&self.counts),
                loss: CancellationToken::new(),
                lose: self.lose,
            }) as Box<dyn SidecarHandle>)
        })
    }
}

struct FakeEnvironment(Arc<FakeSidecars>);

impl SidecarEnvironment for FakeEnvironment {
    fn factory_for(
        &self,
        _binding: &crate::engine::TurnBinding,
        _stable_id: &str,
    ) -> Result<Option<Arc<dyn BoundSidecarFactory>>, CoreError> {
        Ok(Some(Arc::clone(&self.0) as Arc<dyn BoundSidecarFactory>))
    }
}

struct Fixture {
    engine: SessionEngine,
    child: SessionId,
    claim: ActorClaim,
    agent: AgentSpec,
    counts: Arc<Counts>,
}

async fn fixture(turns: usize, lose: bool) -> Fixture {
    let counts = Arc::new(Counts::default());
    let provider = FakeProvider::scripted_turns(
        (0..turns)
            .map(|_| vec![FakeStep::Text("ok".into())])
            .collect(),
    );
    let engine = SessionEngine::new(
        crate::store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        crate::engine::test_support::runtime(crate::engine::test_support::stand_in_registry()),
        PermissionPlane::new(PermissionRules::default()).0,
        EventBus::default(),
    )
    .with_sidecar_environment(Arc::new(FakeEnvironment(Arc::new(FakeSidecars {
        counts: Arc::clone(&counts),
        lose,
    }))));
    let agent = AgentSpec {
        name: AgentName::new("build"),
        model: ModelRef::new("fake"),
        workdir: ".".into(),
        system_prompt: String::new(),
        reasoning: None,
    };
    let create = |parent| CreateSession {
        parent,
        agent: agent.name.clone(),
        model: agent.model.clone(),
        workdir: ".".into(),
        project: None,
        kind: hya_native_v3_wire::domain::SessionKind::Project,
    };
    let root = engine.create(create(None)).await.unwrap();
    let child = engine.create(create(Some(root))).await.unwrap();
    let owner = OwnerRunId::new();
    let lease = engine
        .host_runtime()
        .acquire_claim(BundleClaimRequest {
            bundle: hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS.into(),
            resource_key: child.to_string(),
            owner_id: owner.as_uuid().to_string(),
            ttl_millis: 60_000,
            metadata: serde_json::json!({ "root_session_id": root.to_string() }),
        })
        .await
        .unwrap();
    let claim = ActorClaim {
        actor_id: child,
        epoch: ActorEpoch::from_storage(lease.epoch),
        owner_run_id: owner,
    };
    Fixture {
        engine,
        child,
        claim,
        agent,
        counts,
    }
}

async fn driven(fx: &Fixture, sidecars: &FencedSidecars) -> Result<DrivenTurnEnd, CoreError> {
    let binding = fx
        .engine
        .bind_session_runtime(fx.child, std::path::Path::new("."))
        .await
        .unwrap();
    let id = binding.agent_catalog().default_agent_id().to_string();
    let agents = fx.engine.agent_roster_for_binding(&binding, &id).unwrap();
    let resources = fx
        .engine
        .agent_resource_policy_for_binding(&binding, &id)
        .unwrap();
    let prompt = fx
        .engine
        .admit_user_prompt_with_binding(None, fx.child, "go".into(), &binding, &id)
        .await
        .unwrap();
    let agent = AgentSpec {
        name: AgentName::new(&id),
        ..fx.agent.clone()
    };
    fx.engine
        .run_driven_turn(
            fx.child,
            DrivenTurn {
                agent,
                binding,
                resolved: Some((agents, resources)),
                claim: Some(fx.claim),
                guidance: None,
                route: None,
                lease: None,
                admitted_prompt: Some(prompt),
            },
            sidecars,
            CancellationToken::new(),
        )
        .await
}

#[tokio::test]
async fn a_fenced_session_keeps_one_sidecar_until_its_fence_is_released() {
    let fx = fixture(3, false).await;
    let sidecars = FencedSidecars::default();
    for _ in 0..2 {
        assert_eq!(
            driven(&fx, &sidecars).await.unwrap(),
            DrivenTurnEnd::Finished(FinishReason::Stop)
        );
    }
    assert_eq!(fx.counts.started.load(Ordering::SeqCst), 1);
    assert_eq!(fx.counts.stopped.load(Ordering::SeqCst), 0);

    sidecars.release(&fx.claim).await;
    assert_eq!(fx.counts.stopped.load(Ordering::SeqCst), 1);
    driven(&fx, &sidecars).await.unwrap();
    assert_eq!(fx.counts.started.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_fenced_sidecar_is_replaced_when_its_bundle_pin_activates() {
    let fx = fixture(3, false).await;
    let sidecars = FencedSidecars::default();
    driven(&fx, &sidecars).await.unwrap();

    let registry = fx.engine.runtime_registry();
    let catalog = registry.base_catalog();
    let id = catalog
        .resolve(catalog.default_agent_id())
        .unwrap()
        .origin
        .bundle_id()
        .unwrap()
        .to_owned();
    registry
        .refresh(|candidate| {
            candidate.upsert_sources(vec![crate::engine::RuntimeSource::new(
                crate::engine::RuntimeSourceId::bundle(id),
                [12; 32],
                Arc::new(()),
                Vec::new(),
            )])
        })
        .unwrap();

    driven(&fx, &sidecars).await.unwrap();
    assert_eq!(fx.counts.started.load(Ordering::SeqCst), 1);
    assert_eq!(fx.counts.stopped.load(Ordering::SeqCst), 0);

    fx.engine.refresh_session_bundles(fx.child).await.unwrap();
    driven(&fx, &sidecars).await.unwrap();
    assert_eq!(fx.counts.started.load(Ordering::SeqCst), 2);
    assert_eq!(fx.counts.stopped.load(Ordering::SeqCst), 1);
    sidecars.release(&fx.claim).await;
}

#[tokio::test]
async fn concurrent_fenced_turns_on_a_session_start_one_sidecar() {
    let fx = fixture(2, false).await;
    let sidecars = FencedSidecars::default();
    let (first, second) = tokio::join!(driven(&fx, &sidecars), driven(&fx, &sidecars));
    for end in [first, second] {
        assert_eq!(end.unwrap(), DrivenTurnEnd::Finished(FinishReason::Stop));
    }
    assert_eq!(fx.counts.started.load(Ordering::SeqCst), 1);
    assert_eq!(fx.counts.stopped.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_lost_sidecar_fails_the_fenced_turn_and_is_replaced() {
    let fx = fixture(2, true).await;
    let sidecars = FencedSidecars::default();
    assert_eq!(
        driven(&fx, &sidecars).await.unwrap(),
        DrivenTurnEnd::SidecarLost
    );
    assert_eq!(
        driven(&fx, &sidecars).await.unwrap(),
        DrivenTurnEnd::SidecarLost
    );
    assert_eq!(fx.counts.started.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_superseded_fence_refuses_the_turn() {
    let mut fx = fixture(1, false).await;
    fx.claim.epoch = ActorEpoch::from_storage(fx.claim.epoch.get() + 1);
    let sidecars = FencedSidecars::default();
    assert!(matches!(
        driven(&fx, &sidecars).await,
        Err(CoreError::Store(
            crate::store::StoreError::StaleBundleClaim { .. }
        ))
    ));
    assert_eq!(fx.counts.started.load(Ordering::SeqCst), 0);
}

/// C9: Releasing a fence while its sidecar is awaiting readiness cancels the
/// startup and never leaves an orphaned live sidecar behind.
#[tokio::test]
async fn releasing_a_fence_during_sidecar_startup_never_orphans_the_sidecar() {
    struct GatedHandle {
        started: Arc<tokio::sync::Notify>,
        ready_gate: Arc<tokio::sync::Notify>,
        terminated: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl SidecarHandle for GatedHandle {
        fn ready<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async move {
                self.started.notify_one();
                self.ready_gate.notified().await;
                Ok(())
            })
        }
        fn shutdown<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async move {
                self.terminated.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
        fn terminate<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async move {
                self.terminated.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    struct GatedEnv {
        started: Arc<tokio::sync::Notify>,
        ready_gate: Arc<tokio::sync::Notify>,
        terminated: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl BoundSidecarFactory for GatedEnv {
        fn start<'a>(
            &'a self,
            _: SidecarStart,
        ) -> BoxFuture<'a, Result<Box<dyn SidecarHandle>, CoreError>> {
            Box::pin(async move {
                Ok(Box::new(GatedHandle {
                    started: Arc::clone(&self.started),
                    ready_gate: Arc::clone(&self.ready_gate),
                    terminated: Arc::clone(&self.terminated),
                }) as Box<dyn SidecarHandle>)
            })
        }
    }

    impl SidecarEnvironment for GatedEnv {
        fn factory_for(
            &self,
            _: &crate::engine::TurnBinding,
            _: &str,
        ) -> Result<Option<Arc<dyn BoundSidecarFactory>>, CoreError> {
            Ok(Some(Arc::new(GatedEnv {
                started: Arc::clone(&self.started),
                ready_gate: Arc::clone(&self.ready_gate),
                terminated: Arc::clone(&self.terminated),
            })))
        }
    }

    let started = Arc::new(tokio::sync::Notify::new());
    let ready_gate = Arc::new(tokio::sync::Notify::new());
    let terminated = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let store = crate::store::SessionStore::connect_memory().await.unwrap();
    let owner = OwnerRunId::new();
    let (permission, _rx) = PermissionPlane::new(PermissionRules::default());
    let engine = Arc::new(
        SessionEngine::new(
            store.clone(),
            Arc::new(
                ProviderRouter::new().with(Arc::new(FakeProvider::scripted(vec![
                    FakeStep::Finish(FinishReason::Stop),
                ]))),
            ),
            crate::engine::test_support::runtime(crate::engine::test_support::stand_in_registry()),
            permission,
            EventBus::default(),
        )
        .with_sidecar_environment(Arc::new(GatedEnv {
            started: Arc::clone(&started),
            ready_gate: Arc::clone(&ready_gate),
            terminated: Arc::clone(&terminated),
        })),
    );
    let agent = AgentSpec {
        name: AgentName::new("build"),
        model: ModelRef::new("fake"),
        system_prompt: String::new(),
        workdir: std::path::PathBuf::from("."),
        reasoning: None,
    };
    let root = engine
        .create(CreateSession {
            parent: None,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: ".".into(),
            project: None,
            kind: hya_native_v3_wire::domain::SessionKind::Project,
        })
        .await
        .unwrap();
    let child = engine
        .create(CreateSession {
            parent: Some(root),
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: ".".into(),
            project: None,
            kind: hya_native_v3_wire::domain::SessionKind::Project,
        })
        .await
        .unwrap();
    let lease = store
        .acquire_bundle_claim(
            hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS,
            &child.to_string(),
            &owner.as_uuid().to_string(),
            None,
            None,
        )
        .await
        .unwrap();
    let claim = ActorClaim {
        actor_id: child,
        owner_run_id: owner,
        epoch: ActorEpoch::from_storage(lease.epoch),
    };
    let binding = engine
        .bind_session_runtime(child, std::path::Path::new("."))
        .await
        .unwrap();
    let id = binding.agent_catalog().default_agent_id().to_string();
    let agents = engine.agent_roster_for_binding(&binding, &id).unwrap();
    let resources = engine
        .agent_resource_policy_for_binding(&binding, &id)
        .unwrap();
    let sidecars = Arc::new(FencedSidecars::default());
    let turn_task = tokio::spawn({
        let engine = Arc::clone(&engine);
        let sidecars = Arc::clone(&sidecars);
        async move {
            engine
                .run_driven_turn_with_admission(
                    child,
                    DrivenTurn {
                        agent,
                        binding,
                        resolved: Some((agents, resources)),
                        claim: Some(claim),
                        guidance: None,
                        route: None,
                        lease: None,
                        admitted_prompt: None,
                    },
                    &sidecars,
                    None,
                    CancellationToken::new(),
                )
                .await
        }
    });
    started.notified().await;
    // Release the durable claim and sidecar while `ready()` is still blocked.
    store.release_bundle_claim(&lease).await.unwrap();
    sidecars.release(&claim).await;
    let outcome = turn_task.await.unwrap();
    assert!(
        outcome.is_err(),
        "released fence must abort in-flight startup: {outcome:?}"
    );
    assert_eq!(
        terminated.load(Ordering::SeqCst),
        1,
        "in-flight sidecar must be terminated, never orphaned"
    );
    assert!(
        sidecars.is_empty(),
        "no sidecar slot may remain after release"
    );
}

/// Records the depth `tool.visibility` sees.
struct DepthProbe(Arc<std::sync::Mutex<Vec<String>>>);

impl crate::tool::host_runtime::NativeHook for DepthProbe {
    fn id(&self) -> &str {
        "depth-probe"
    }

    fn hook_points(&self) -> &[crate::tool::host_runtime::HookPoint] {
        &[crate::tool::host_runtime::HookPoint::ToolVisibility]
    }

    fn tool_visibility<'a>(
        &'a self,
        input: crate::tool::host_runtime::ToolVisibilityInput,
    ) -> BoxFuture<
        'a,
        Result<
            crate::tool::host_runtime::ToolVisibilityOutcome,
            crate::tool::host_runtime::HostError,
        >,
    > {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap()
                .push(format!("visibility depth {}", input.depth));
            Ok(crate::tool::host_runtime::ToolVisibilityOutcome::Preserve)
        })
    }
}

#[tokio::test]
async fn child_turns_report_their_depth() {
    let mut fx = fixture(1, false).await;
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    fx.engine = fx
        .engine
        .clone()
        .with_hooks(Arc::new(DepthProbe(Arc::clone(&seen))));
    driven(&fx, &FencedSidecars::default()).await.unwrap();
    let seen = seen.lock().unwrap();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|line| *line == "visibility depth 1"));
}
