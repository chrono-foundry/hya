//! Public policy injection and delegated turns, observed at the provider boundary.
use super::*;
use futures::future::BoxFuture;
use hya_backend::store::OwnerRunId;
use hya_engine::modules::{
    ModuleBinding, ModuleError, ReasoningDecision as Decision, ReasoningInput, ReasoningPolicy,
    ReasoningSource as Source, ReasoningTarget as Target,
};

struct Seen {
    model: String,
    target: Target,
    source: Source,
    suggested: Option<E>,
    allowed: Vec<E>,
    unknown: Vec<E>,
    refused: Vec<E>,
}

#[derive(Default)]
struct Policy {
    decisions: Mutex<VecDeque<Result<Decision, ModuleError>>>,
    seen: Mutex<Vec<Seen>>,
    grant: Option<ModuleBinding>,
}

impl ReasoningPolicy for Policy {
    fn binding(&self) -> Option<&ModuleBinding> {
        self.grant.as_ref()
    }
    fn resolve<'a>(
        &'a self,
        i: &'a ReasoningInput<'_>,
    ) -> BoxFuture<'a, Result<Decision, ModuleError>> {
        Box::pin(async move {
            assert_eq!(i.agent_id, "hya-main");
            assert!(i.allow_omit);
            self.seen.lock().unwrap().push(Seen {
                model: format!("{}/{}", i.provider_id, i.model_id),
                target: i.target,
                source: i.source,
                suggested: i.suggested_effort,
                allowed: i.allowed.to_vec(),
                unknown: i.unknown_support.to_vec(),
                refused: i.refused.to_vec(),
            });
            self.decisions
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected policy invocation")
        })
    }
}

impl Fixture {
    fn inject(&mut self, steps: &[Decision]) -> Arc<Policy> {
        let policy = Arc::new(Policy {
            decisions: Mutex::new(steps.iter().copied().map(Ok).collect()),
            ..Policy::default()
        });
        self.engine = self.engine.clone().with_reasoning_policy(policy.clone());
        policy
    }

    async fn child(&mut self, model: &str, cap: Option<E>) {
        self.session = self
            .engine
            .create(crate::fixtures::project(
                Some(self.session),
                "hya-main",
                model,
                self.agent.workdir.to_string_lossy().into_owned(),
            ))
            .await
            .unwrap();
        self.agent.model = ModelRef::new(model);
        if let Some(cap) = cap {
            self.engine
                .runtime_registry()
                .publish_agent_effort_configuration(BTreeMap::from([("hya-main".into(), cap)]));
        }
    }

    async fn drive(&self, route: Option<ExplicitTurnRoute>) -> Result<(), CoreError> {
        self.drive_with_cancel(route, CancellationToken::new())
            .await
    }

    async fn drive_with_cancel(
        &self,
        route: Option<ExplicitTurnRoute>,
        cancel: CancellationToken,
    ) -> Result<(), CoreError> {
        let prompt = self.engine.admit_ok(self.session, "go".into()).await;
        let binding = self
            .engine
            .bind_session_runtime(self.session, &self.agent.workdir)
            .await?;
        let turn = DrivenTurn {
            explicit_model: route.is_none(),
            agent: self.agent.clone(),
            binding,
            resolved: None,
            claim: None,
            guidance: None,
            route,
            lease: None,
            admitted_prompt: Some(prompt),
        };
        self.engine
            .run_driven_turn(self.session, turn, &FencedSidecars::default(), cancel)
            .await
            .map(|_| ())
    }
}

#[tokio::test]
async fn defaults_are_decided_once_per_actual_candidate_before_finite_rejections() {
    let mut fx = Rig::default()
        .model("pa/a", ALL, ALL, Refusal::Status, &[Reply::Down])
        .model("pb/b", ALL, UP_TO_HIGH, Refusal::Mixed, &[])
        .model("pc/c", ALL, ALL, Refusal::Status, &[])
        .chain("pa/a", &["pb/b", "pc/c"])
        .global(E::Medium)
        .start("hya-main", "pa/a")
        .await;
    let policy = fx.inject(&[Decision::Use(E::Low), Decision::Use(E::Max)]);
    assert_eq!(
        fx.calls().await,
        ["pa/a@low", "pb/b@max", "pb/b@xhigh", "pb/b@high"]
    );
    // The first stream opens at xhigh before it rejects that level.
    assert_eq!(fx.warnings().await, ["pb/b max->xhigh", "pb/b max->high"]);
    assert_eq!(fx.model().await, "pa/a");
    let seen = policy.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].target, Target::PrimaryAgent);
    assert_eq!(seen[0].source, Source::GlobalDefault);
    assert_eq!(seen[1].source, Source::InheritedRequest);
    assert_eq!(seen[1].model, "pb/b");
    assert_eq!(seen[1].suggested, Some(E::Medium));
    assert!(seen[0].allowed.contains(&E::Off));
}

#[tokio::test]
async fn no_default_omit_off_unknown_support_and_invalid_choice_are_distinct() {
    let mut fx = Rig::default()
        .model("pa/a", ALL, &[E::Off], Refusal::Status, &[])
        .start("hya-main", "pa/a")
        .await;
    let policy = fx.inject(&[
        Decision::Use(E::Off),
        Decision::Omit,
        Decision::Use(E::Ultra),
    ]);
    assert_eq!(fx.calls().await, ["pa/a@none"]);
    assert_eq!(fx.calls().await, ["pa/a@-"]);
    let (end, calls) = fx.turn().await;
    assert!(
        end.unwrap_err()
            .to_string()
            .contains("invalid module decision")
    );
    assert!(calls.is_empty());
    assert!(fx.warnings().await.is_empty());
    assert_eq!(policy.seen.lock().unwrap()[0].source, Source::NoDefault);
    let mut fx = Rig::default()
        .model("pa/a", ALL, ALL, Refusal::Unknown, &[])
        .start("hya-main", "pa/a")
        .await;
    let policy = fx.inject(&[Decision::Use(E::Medium)]);
    assert_eq!(fx.calls().await, ["pa/a@medium"]);
    let seen = policy.seen.lock().unwrap();
    assert_eq!(seen[0].unknown.len(), 9);
    assert!(!seen[0].allowed.contains(&E::Off));
}

#[tokio::test]
async fn a_user_pick_or_saved_preference_is_never_offered_to_the_policy() {
    let mut fx = Rig::default()
        .model("pa/a", ALL, ALL, Refusal::Status, &[])
        .start("hya-main", "pa/a#low")
        .await;
    let owner = OwnerRunId::new();
    fx.store.claim_runtime_owner(owner).unwrap();
    fx.store
        .upsert_model_effort_preference(owner, "pa", "a", "medium", 1)
        .await
        .unwrap();
    let policy = fx.inject(&[]);
    assert_eq!(fx.calls().await, ["pa/a@low"]);
    fx.engine
        .switch_model(fx.session, ModelRef::new("pa/a"))
        .await
        .unwrap();
    assert_eq!(fx.calls().await, ["pa/a@medium"]);
    fx.store
        .upsert_agent_effort_preference(owner, "hya-main", "high", 2)
        .await
        .unwrap();
    assert_eq!(fx.calls().await, ["pa/a@high"]);
    assert!(policy.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn provider_refusal_is_visible_next_turn_without_changing_the_default() {
    let mut fx = Rig::default()
        .model("pa/a", ALL, UP_TO_HIGH, Refusal::Status, &[])
        .global(E::Medium)
        .start("hya-main", "pa/a")
        .await;
    let policy = fx.inject(&[Decision::Use(E::Max), Decision::Use(E::Low)]);
    assert_eq!(fx.calls().await, ["pa/a@max", "pa/a@xhigh", "pa/a@high"]);
    assert_eq!(fx.calls().await, ["pa/a@low"]);
    assert_eq!(fx.warnings().await, ["pa/a max->high"]);
    let seen = policy.seen.lock().unwrap();
    assert_eq!(seen[1].suggested, Some(E::Medium));
    assert_eq!(seen[1].refused, [E::XHigh, E::Max]);
    assert!(!seen[1].allowed.contains(&E::Max));
}

#[tokio::test]
async fn parent_requests_intersect_user_limits_and_verified_support_without_writing_preferences() {
    for (model, cap, levels, sent, adjusted) in [
        (
            "pa/a#high",
            E::Medium,
            &[E::Low, E::High][..],
            "pa/a@low",
            true,
        ),
        ("pa/a#persistent", E::Ultra, WITH_PRESETS, "pa/a@max", true),
        ("pa/a#ultra", E::Persistent, WITH_PRESETS, "pa/a@max", true),
        ("pa/a#low", E::High, ALL, "pa/a@low", false),
        ("pa/a", E::Medium, ALL, "pa/a@medium", false),
        ("pa/a#high", E::Off, &[E::Off][..], "pa/a@none", true),
        ("pa/a#none", E::Medium, &[E::Off][..], "pa/a@none", false),
    ] {
        let mut fx = Rig::default()
            .model("pa/a", levels, levels, Refusal::Status, &[Reply::Tool])
            .start("hya-main", "pa/a#max")
            .await;
        let policy = fx.inject(&[]);
        fx.child(model, Some(cap)).await;
        fx.drive(None).await.unwrap();
        assert_eq!(*fx.calls.lock().unwrap(), [sent, sent], "{model}");
        assert!(policy.seen.lock().unwrap().is_empty());
        assert!(fx.warnings().await.is_empty());
        assert_eq!(fx.model().await, model);
        let replay = fx.engine.read_projection(fx.session).await.unwrap();
        let events = replay
            .extensions
            .get("hya/engine")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter(|v| v["kind"] == "effort_adjusted")
            .collect::<Vec<_>>();
        assert_eq!(events.len(), usize::from(adjusted));
        if adjusted {
            let payload = &events[0]["payload"];
            assert_eq!(payload["effective_effort"], sent.split_once('@').unwrap().1);
            assert!(
                hya_engine::modules::engine_notice_summary(
                    "hya/engine",
                    "effort_adjusted",
                    payload
                )
                .unwrap()
                .contains(&format!("agent={}", cap.as_str()))
            );
        }
    }
}

#[tokio::test]
async fn impossible_child_requests_are_not_raised_omitted_or_replaced_by_a_policy() {
    for (model, cap, levels, refusal) in [
        ("pa/a#minimal", E::Max, &[E::Low][..], Refusal::Status),
        ("pa/a#high", E::Minimal, &[E::Low][..], Refusal::Status),
        ("pa/a#none", E::Medium, ALL, Refusal::Unknown),
        ("pa/a#high", E::High, ALL, Refusal::Unknown),
        ("pa/a#unrecognized", E::High, ALL, Refusal::Status),
    ] {
        let mut fx = Rig::default()
            .model("pa/a", levels, levels, refusal, &[])
            .start("hya-main", "pa/a")
            .await;
        let policy = fx.inject(&[]);
        fx.child(model, Some(cap)).await;
        let error = fx.drive(None).await.unwrap_err().to_string();
        assert!(error.contains("reasoning effort"), "{error}");
        assert!(fx.calls.lock().unwrap().is_empty());
        assert!(policy.seen.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn bounded_refusals_stop_at_minimal_or_off_even_in_stream() {
    for (model, levels, accepts, expected, ok) in [
        (
            "pa/a#high",
            &[E::High, E::Low, E::Minimal][..],
            &[E::Minimal][..],
            vec!["pa/a@high", "pa/a@low", "pa/a@minimal"],
            true,
        ),
        (
            "pa/a#low",
            ALL,
            &[E::Minimal][..],
            vec!["pa/a@low", "pa/a@minimal"],
            true,
        ),
        (
            "pa/a#minimal",
            ALL,
            &[E::Low][..],
            vec!["pa/a@minimal"],
            false,
        ),
        ("pa/a#none", ALL, ALL, vec!["pa/a@none"], false),
    ] {
        let mut fx = Rig::default()
            .model("pa/a", levels, accepts, Refusal::InStream, &[])
            .start("hya-main", "pa/a")
            .await;
        fx.child(model, None).await;
        let result = fx.drive(None).await;
        assert_eq!(result.is_ok(), ok, "{model}: {result:?}");
        assert_eq!(*fx.calls.lock().unwrap(), expected);
        if ok {
            fx.calls.lock().unwrap().clear();
            fx.drive(None).await.unwrap();
            assert_eq!(*fx.calls.lock().unwrap(), ["pa/a@minimal"]);
        }
    }
}

#[tokio::test]
async fn delegated_route_and_alternate_each_check_their_own_model_limit() {
    for fixed in [true, false] {
        let mut fx = Rig::default()
            .model("pa/a", ALL, ALL, Refusal::Status, &[Reply::Down])
            .model("pb/b", ALL, ALL, Refusal::Status, &[])
            .chain("pa/a", &["pb/b#max"])
            .start("hya-main", "pa/a")
            .await;
        let owner = OwnerRunId::new();
        fx.store.claim_runtime_owner(owner).unwrap();
        fx.store
            .upsert_model_effort_preference(owner, "pb", "b", "low", 1)
            .await
            .unwrap();
        fx.store
            .upsert_agent_effort_preference(owner, "hya-main", "medium", 2)
            .await
            .unwrap();
        let policy = fx.inject(&[]);
        fx.child("pa/a#high", None).await;
        let route = fixed.then(|| {
            ExplicitTurnRoute::new(ExplicitModelRoute {
                selected_index: 0,
                candidates: ["pa/a", "pb/b"]
                    .map(|m| ExplicitModelRouteCandidate {
                        model: ModelRef::new(m),
                        reasoning: E::Max,
                    })
                    .into(),
            })
        });
        fx.drive(route).await.unwrap();
        assert_eq!(*fx.calls.lock().unwrap(), ["pa/a@medium", "pb/b@low"]);
        assert!(fx.warnings().await.is_empty());
        assert!(policy.seen.lock().unwrap().is_empty());
    }
}

struct ChangeModel;

impl hya_backend::engine::NativeHook for ChangeModel {
    crate::doubles::hook!("change-model", ChatParams);
    fn chat_params<'a>(
        &'a self,
        input: hya_backend::engine::hooks::NativeChatParamsInput,
    ) -> BoxFuture<'a, Result<serde_json::Value, hya_backend::tool::host_runtime::HostError>> {
        Box::pin(async move {
            assert_eq!(input.params["reasoning_effort"], "medium");
            Ok(json!({"model":"pb/b#max","reasoning_effort":"ultra","temperature":0.5}))
        })
    }
}

fn grant() -> ModuleBinding {
    ModuleBinding {
        provider: "acme/thinking".into(),
        timeout: Duration::from_secs(5),
        max_output_bytes: 1024,
        fallback: true,
        revoked: CancellationToken::new(),
    }
}

#[tokio::test]
async fn hook_selects_the_base_only_even_when_the_policy_falls_back() {
    for (result, sent) in [
        (Ok(Decision::Use(E::Low)), "pb/b@low"),
        (Err(ModuleError::ExecutionFailed), "pb/b@medium"),
    ] {
        let mut fx = Rig::default()
            .model("pa/a", ALL, ALL, Refusal::Status, &[])
            .model("pb/b", ALL, ALL, Refusal::Status, &[])
            .global(E::Medium)
            .start("hya-main", "pa/a")
            .await;
        let policy = Arc::new(Policy {
            decisions: Mutex::new(VecDeque::from([result])),
            grant: Some(grant()),
            ..Policy::default()
        });
        fx.engine = fx
            .engine
            .with_hooks(Arc::new(ChangeModel))
            .with_reasoning_policy(policy.clone());
        assert_eq!(fx.calls().await, [sent]);
        let proj = fx.engine.read_projection(fx.session).await.unwrap();
        let fallback = proj
            .extensions
            .get("hya/engine")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter(|v| v["kind"] == "module_fallback" && v["payload"]["slot"] == "reasoning")
            .count();
        assert_eq!(fallback, usize::from(result.is_err()));
        let seen = policy.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].model, "pb/b");
        assert_eq!(seen[0].suggested, Some(E::Medium));
    }
}

struct Held {
    binding: ModuleBinding,
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

impl ReasoningPolicy for Held {
    fn binding(&self) -> Option<&ModuleBinding> {
        Some(&self.binding)
    }
    fn resolve<'a>(
        &'a self,
        input: &'a ReasoningInput<'_>,
    ) -> BoxFuture<'a, Result<Decision, ModuleError>> {
        Box::pin(async move {
            assert_eq!(input.target, Target::ChildAgent);
            self.entered.notify_one();
            self.resume.notified().await;
            Ok(Decision::Use(E::High))
        })
    }
}

#[tokio::test]
async fn child_policy_drops_a_result_after_revocation_cancellation_or_new_user_limit() {
    for reason in ["revoke", "cancel", "preference"] {
        let mut fx = Rig::default()
            .model("pa/a", ALL, ALL, Refusal::Status, &[])
            .start("hya-main", "pa/a")
            .await;
        let policy = Arc::new(Held {
            binding: grant(),
            entered: Default::default(),
            resume: Default::default(),
        });
        fx.engine = fx.engine.with_reasoning_policy(policy.clone());
        fx.child("pa/a", None).await;
        let cancel = CancellationToken::new();
        let run = fx.drive_with_cancel(None, cancel.clone());
        let interrupt = async {
            policy.entered.notified().await;
            match reason {
                "revoke" => policy.binding.revoked.cancel(),
                "cancel" => cancel.cancel(),
                _ => fx
                    .engine
                    .runtime_registry()
                    .publish_agent_effort_configuration(BTreeMap::from([(
                        "hya-main".into(),
                        E::Low,
                    )])),
            }
            policy.resume.notify_one();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(run, interrupt)
        })
        .await
        .unwrap();
        if reason != "cancel" {
            assert!(result.is_err(), "{reason}");
        }
        assert!(fx.calls.lock().unwrap().is_empty(), "{reason}");
        assert!(fx.warnings().await.is_empty());
    }
}

#[tokio::test]
async fn retries_and_child_defaults_do_not_reschedule_a_decision() {
    let mut fx = Rig::default()
        .model("pa/a", ALL, ALL, Refusal::Status, &[Reply::Down])
        .start("hya-main", "pa/a")
        .await;
    let policy = fx.inject(&[Decision::Use(E::Medium)]);
    fx.child("pa/a", None).await;
    fx.drive(None).await.unwrap();
    assert_eq!(*fx.calls.lock().unwrap(), ["pa/a@medium", "pa/a@medium"]);
    assert_eq!(policy.seen.lock().unwrap()[0].target, Target::ChildAgent);
}

#[tokio::test]
async fn a_child_respects_a_more_restrictive_alternate_suffix() {
    let mut fx = Rig::default()
        .model("pa/a", ALL, ALL, Refusal::Status, &[Reply::Down])
        .model("pb/b", ALL, ALL, Refusal::Status, &[])
        .chain("pa/a", &["pb/b#low"])
        .start("hya-main", "pa/a")
        .await;
    fx.child("pa/a#high", None).await;
    fx.drive(None).await.unwrap();
    assert_eq!(*fx.calls.lock().unwrap(), ["pa/a@high", "pb/b@low"]);
    assert!(fx.warnings().await.is_empty());
}
