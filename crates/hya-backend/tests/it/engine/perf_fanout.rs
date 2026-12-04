//! E1 no-op tool fan-out and E7 bash capture through a file-backed runtime.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Instant;

use hya_backend::engine::AgentSpec;
use hya_native_v3_wire::domain::{
    AgentName, Event, FinishReason, ModelRef, SessionId, SessionKind,
};
use hya_provider::ProviderRouter;
use hya_provider_test_support::{FakeProvider, FakeStep};
use hya_store::SessionStore;
use hya_tool::{Action, Mode, PermissionPlane, PermissionRules, Rule};
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn env_list(name: &str, default: &str) -> Vec<usize> {
    std::env::var(name)
        .unwrap_or_else(|_| default.into())
        .split(',')
        .map(|v| v.trim().parse().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "perf-verify harness"]
async fn perf_fanout() {
    let scratch = crate::engine::support::TestDir::new("perf-fanout");
    let dir = std::env::var_os("PERF_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| scratch.path().to_owned());
    std::fs::create_dir_all(&dir).unwrap();
    let reps = env_list("PERF_REPS", "1")[0];
    // counts: SQLite trace + projection clone counting (slows the run); timing: phase timers only.
    let counts_mode = std::env::var("PERF_MODE").as_deref() == Ok("counts");
    let _bench = counts_mode.then(hya_store::bench::enable);
    hya_native_v3_wire::domain::bench::phase::set_enabled(!counts_mode);
    let bash = std::env::var("PERF_TOOL").as_deref() == Ok("bash");
    let git_fixture = crate::engine::support::TestDir::new("perf-git");
    let gitdir = if bash {
        Some(if let Some(path) = std::env::var_os("PERF_GITDIR") {
            std::path::PathBuf::from(path)
        } else {
            let repo = git_fixture.path();
            std::fs::write(repo.join("README.md"), "# Benchmark fixture\n").unwrap();
            for args in [
                &["init", "--quiet", "--template="][..],
                &["add", "--", "README.md"][..],
                &[
                    "-c",
                    "user.name=Benchmark",
                    "-c",
                    "user.email=bench@example.invalid",
                    "commit",
                    "--quiet",
                    "--no-gpg-sign",
                    "-m",
                    "Benchmark fixture",
                ][..],
            ] {
                let status = std::process::Command::new("git")
                    .args(args)
                    .current_dir(repo)
                    .status()
                    .unwrap();
                assert!(status.success(), "git {args:?} failed");
            }
            repo.to_owned()
        })
    } else {
        None
    };
    let default_n = if bash { "16" } else { "16,64,256,1024,2560" };
    for n in env_list("PERF_N", default_n) {
        for rep in 0..reps {
            let work = dir.join(format!("fanout-{n}-{rep}-{}", SessionId::new()));
            std::fs::create_dir(&work).unwrap();
            let store = SessionStore::connect(work.join("hya.db").to_str().unwrap())
                .await
                .unwrap();
            if counts_mode {
                hya_store::bench::warm(&store).await.unwrap();
            }
            let mut step = (0..n)
                .map(|i| FakeStep::ToolCall {
                    name: if bash { "bash" } else { "noop" }.into(),
                    input: if bash {
                        json!({ "command": "true" })
                    } else {
                        json!({ "i": i })
                    },
                })
                .collect::<Vec<_>>();
            step.push(FakeStep::Finish(FinishReason::ToolCalls));
            let provider = Arc::new(FakeProvider::scripted_turns(vec![
                step,
                vec![
                    FakeStep::Text("done".into()),
                    FakeStep::Finish(FinishReason::Stop),
                ],
            ]));
            let router = Arc::new(ProviderRouter::new().with(provider));
            let (permission, _asks) = PermissionPlane::new(PermissionRules::new(vec![
                Rule::new(Action::Tool, "*", Mode::Allow),
                Rule::new(Action::Bash, "*", Mode::Allow),
            ]));
            let model = ModelRef::new("fake/model");
            let workdir = gitdir.clone().unwrap_or_else(|| work.clone());
            let session = SessionId::new();
            store
                .append_events(
                    session,
                    vec![Event::SessionCreated {
                        session,
                        parent: None,
                        agent: AgentName::new(hya_backend::engine::BARE_AGENT_ID),
                        model: model.clone(),
                        workdir: workdir.display().to_string(),
                        project: None,
                        kind: SessionKind::Project,
                    }],
                )
                .await
                .unwrap();
            let engine = crate::engine::support::kernel_engine(
                store.clone(),
                router,
                permission,
                &[if bash {
                    hya_backend::core::kernel::tools::builtin()
                        .into_iter()
                        .find(|tool| tool.name() == "bash")
                        .unwrap()
                } else {
                    crate::engine::support::MarkerTool::new("noop")
                }],
            );
            engine
                .admit_user_prompt(session, "go".into())
                .await
                .unwrap();
            let agent = AgentSpec {
                name: AgentName::new(hya_backend::engine::BARE_AGENT_ID),
                model,
                system_prompt: String::new(),
                workdir: workdir.clone(),
                reasoning: None,
            };
            let counts0 = hya_store::bench::snapshot();
            let phases0 = hya_native_v3_wire::domain::bench::phase::snapshot();
            let started = Instant::now();
            let finish = engine
                .run_turn(session, &agent, CancellationToken::new())
                .await
                .unwrap();
            let wall = started.elapsed();
            let counts = hya_store::bench::snapshot();
            let phases = hya_native_v3_wire::domain::bench::phase::snapshot();
            assert_eq!(finish, FinishReason::Stop);
            let log = store.replay(session).await.unwrap();
            let requested: Vec<i64> = log
                .iter()
                .filter(|e| matches!(e.event, Event::ToolCallRequested { .. }))
                .map(|e| e.ts_millis)
                .collect();
            let results: Vec<i64> = log
                .iter()
                .filter(|e| matches!(e.event, Event::ToolResult { .. }))
                .map(|e| e.ts_millis)
                .collect();
            assert_eq!(results.len(), n, "every call must have a result");
            let dispatch = *requested.last().unwrap();
            // Completion time of results at quartiles, ms after dispatch: shape within one run.
            let q = |f: f64| results[((n as f64 * f) as usize).min(n - 1)] - dispatch;
            let phase_txt = hya_native_v3_wire::domain::bench::phase::NAMES
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let calls = phases[i].0 - phases0[i].0;
                    let ms = (phases[i].1 - phases0[i].1) as f64 / 1e6;
                    format!("{name}={calls}/{ms:.1}ms")
                })
                .collect::<Vec<_>>()
                .join(" ");
            println!(
                "E1 mode={} n={n} rep={rep} wall_ms={} dispatch_to_last_ms={} q25={} q50={} q75={} \
                 events={} log_events={} transactions={} statements={} bytes={} proj_clones={} \
                 proj_clone_bytes={} {phase_txt}",
                if counts_mode { "counts" } else { "timing" },
                wall.as_millis(),
                results.last().unwrap() - dispatch,
                q(0.25),
                q(0.5),
                q(0.75),
                counts.events - counts0.events,
                log.len(),
                counts.transactions - counts0.transactions,
                counts.statements - counts0.statements,
                counts.bytes - counts0.bytes,
                counts.projection_clones - counts0.projection_clones,
                counts.projection_clone_bytes - counts0.projection_clone_bytes,
            );
            drop(engine);
            drop(store);
            let _ = std::fs::remove_dir_all(&work);
        }
    }
}
