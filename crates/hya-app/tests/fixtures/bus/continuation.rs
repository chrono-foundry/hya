//! Both methods are mounted on one pure instance. The provider rejects any
//! answer bytes outside the granted case and checks the action set on the wire.
use super::*;
use crate::app::{LeadPrompt, run_headless_lead};
use FakeStep as S;
use hya_domain::domain::{Projection, Role, TokenUsage, UsagePurpose};

const ANNOUNCE: &str = "Now let me check the tests.";

fn configure_policy(f: &Fixture, id: &str, grant: &str) {
    let grants = if grant.is_empty() {
        String::new()
    } else {
        format!("[engine.grants.{grant}]\n{id:?}=['answer_tail']\n")
    };
    std::fs::write(f._dir.path().join("config.toml"),format!(
        "schema_version = 3\n[engine.modules]\ncontinuation = {id:?}\n[engine.module_policy.continuation]\non_failure='builtin'\n{grants}"
    )).unwrap();
}

fn response(text: &str, finish: FinishReason) -> Vec<S> {
    vec![
        S::Reasoning("private thoughts".into()),
        S::Text(text.into()),
        S::Usage(TokenUsage {
            input: 9,
            output: 3,
            ..Default::default()
        }),
        S::Finish(finish),
    ]
}

async fn lead(
    f: &Fixture,
    engine: &SessionEngine,
    s: SessionId,
    model: &str,
) -> anyhow::Result<FinishReason> {
    let agent = crate::fixtures::agent("build", model, f._dir.path().into());
    run_headless_lead(
        engine,
        s,
        &agent,
        CancellationToken::new(),
        LeadPrompt {
            text: "private user request".into(),
            command: None,
        },
    )
    .await
}

async fn exercise(f: &Fixture, catalog: PreparedCatalog, id: &str) {
    let (refresh, _) = install(f, &catalog).await;
    let ok = FinishReason::Stop;
    let cut = FinishReason::Length;
    for (model, grant, text, finish, requests, turns) in [
        ("omit", "", ANNOUNCE, ok, 3, 2),
        ("omit", "official", ANNOUNCE, ok, 3, 2),
        ("tail", "by_id", ANNOUNCE, ok, 3, 2),
        (
            "private",
            "by_id",
            "<invoke name=\"write\">private</invoke>",
            ok,
            1,
            1,
        ),
        (
            "private",
            "by_id",
            "<analysis>internal</analysis><summary>x</summary>",
            ok,
            1,
            1,
        ),
        ("private", "by_id", "/tmp/private/result", cut, 1, 1),
        ("private", "by_id", "Authorization header secret", cut, 1, 1),
        ("exit", "", ANNOUNCE, ok, 1, 1),
        ("fail-round", "", ANNOUNCE, ok, 2, 2),
        ("fail-turn", "", "Done.", ok, 2, 2),
        ("zero-round", "", ANNOUNCE, ok, 1, 1),
        ("unknown-round", "", ANNOUNCE, ok, 1, 1),
        ("wrong-turn", "", "Done.", ok, 1, 1),
        ("zero-turn", "", "Done.", ok, 1, 1),
        ("unknown-turn", "", "Done.", ok, 1, 1),
    ] {
        configure_policy(f, id, grant);
        let steps = vec![
            response(text, finish),
            response(if requests == 3 { ANNOUNCE } else { "Done." }, ok),
            response("Done.", ok),
        ];
        let provider = Arc::new(FakeProvider::scripted_turns(steps));
        let engine = test_engine(f, provider.clone()).with_module_source(refresh.clone());
        let s = engine
            .create(crate::fixtures::project(
                None,
                "build",
                model,
                f._dir.path().to_string_lossy(),
            ))
            .await
            .unwrap();
        let result = lead(f, &engine, s, model).await;
        assert_eq!(
            provider.requests().len(),
            requests,
            "{id}/{model} {result:?}"
        );
        let invalid =
            model.starts_with("zero") || model.starts_with("unknown") || model == "wrong-turn";
        if invalid {
            let err = format!("{:#}", result.unwrap_err());
            assert!(
                err.contains("invalid module decision"),
                "{id}/{model} {err}"
            );
        } else {
            assert_eq!(result.unwrap(), finish, "{id}/{model}");
        }
        let log = engine.replay(s).await.unwrap();
        let endings: Vec<_> = log
            .iter()
            .filter_map(|r| match r.event {
                Event::MessageFinished {
                    role: Role::Assistant,
                    finish,
                    ..
                } => Some(finish),
                _ => None,
            })
            .collect();
        assert_eq!(endings.len(), turns, "{model}: {endings:?}");
        if model.ends_with("-turn") {
            assert_eq!(endings[0], ok);
        }
        let notices: Vec<_> = log
            .iter()
            .filter_map(|r| match &r.event {
                Event::Extension {
                    bundle,
                    kind,
                    payload,
                    ..
                } if bundle == "hya/engine" && kind == "module_fallback" => Some(payload.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            notices,
            if model.starts_with("fail-") {
                vec![
                    json!({"slot":"continuation","reason":"module execution failed","provider":id,"success":true}),
                ]
            } else {
                vec![]
            },
            "{model}"
        );
        let billed = log
            .iter()
            .filter(|r| {
                matches!(
                    r.event,
                    Event::UsageRecorded {
                        purpose: UsagePurpose::Turn,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(billed, requests, "{id}/{model}");
        assert_eq!(
            Projection::from_events(&log).session.messages,
            engine.read_projection(s).await.unwrap().session.messages
        );
        assert_eq!(provider.requests().len(), requests);
    }
    configure_policy(f, id, "by_id");
    let table = refresh.bind(f.root, &Arc::default()).await.unwrap();
    let selected = table.continuation.as_ref().unwrap();
    let binding = selected.policy.binding().unwrap();
    assert_eq!(binding.timeout, Duration::from_millis(1500));
    assert_eq!(binding.max_output_bytes, 1024);
    assert!(selected.answer_tail);
    configure_policy(f, id, "");
    refresh.refresh_module_grants().await;
    assert!(binding.revoked.is_cancelled());
    let fresh = refresh
        .bind(SessionId::new(), &Arc::default())
        .await
        .unwrap();
    assert!(!fresh.continuation.as_ref().unwrap().answer_tail);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_continuation() {
    let f = Fixture::build_without_direct_load().await;
    exercise(&f, prepare("engine", "apis, services"), NATIVE).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_continuation() {
    let f = Fixture::build_without_direct_load().await;
    exercise(&f, process(&f, "pure"), PROCESS).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_methods_are_required_and_must_be_pure() {
    for (mode, fault, missing) in [
        ("scoped", "", "after_round"),
        ("pure", "wrong round", "after_round"),
        ("pure", "missing turn", "after_turn"),
    ] {
        let f = Fixture::build_without_direct_load().await;
        let (refresh, _) = install(&f, &process_variant(&f, mode, 2 << 20, fault)).await;
        configure_policy(&f, PROCESS, "");
        let err = refresh.bind(f.root, &Arc::default()).await.err().unwrap();
        assert!(err.contains(missing), "{err}");
    }
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoking_granted_answer_content_interrupts_either_method() {
    for model in ["late-round", "late-turn"] {
        let f = Fixture::build_without_direct_load().await;
        let (refresh, _) = install(&f, &process(&f, "pure")).await;
        configure_policy(&f, PROCESS, "by_id");
        let provider = Arc::new(FakeProvider::scripted(response(
            ANNOUNCE,
            FinishReason::Stop,
        )));
        let engine = test_engine(&f, provider.clone()).with_module_source(refresh.clone());
        let s = engine
            .create(crate::fixtures::project(
                None,
                "build",
                model,
                f._dir.path().to_string_lossy(),
            ))
            .await
            .unwrap();
        let (result, ()) = tokio::join!(lead(&f, &engine, s, model), async {
            tokio::time::timeout(Duration::from_secs(4), async {
                while !f._dir.path().join("started").exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            configure_policy(&f, PROCESS, "");
            refresh.refresh_module_grants().await;
        });
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("cancelled") || err.contains("revoked"),
            "{model} {err}"
        );
        assert!(!err.contains(ANNOUNCE));
        assert_eq!(provider.requests().len(), 1);
        let log = engine.replay(s).await.unwrap();
        assert!(
            !log.iter()
                .any(|r| matches!(&r.event,Event::Extension{kind,..} if kind=="module_fallback"))
        );
        assert_eq!(
            log.iter()
                .filter(|r| matches!(
                    r.event,
                    Event::MessageFinished {
                        role: Role::Assistant,
                        ..
                    }
                ))
                .count(),
            1
        );
    }
}
