//! Benchmark harness for measuring p50/p95 latencies of `acquire_session_catalog`,
//! session bundle API requests, and `hydrate_tui` with 50 fixture `SKILL.md` files
//! across project and user skill directories.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Instant;

use super::journal::Journal;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use hya_app::app::{PreparedServer, RuntimeFlags, resolve_runtime_at};
use hya_domain::domain::{AgentName, ModelRef, SessionKind};
use hya_engine::engine::{ApiMethod, BundleApiCall, BundleApiError};
use hya_server::server::{ServerRuntime, ShutdownReason, router};
use serde_json::json;
use tower::ServiceExt as _;

fn write_skill_fixtures(root: &Path, prefix: &str, count: usize) -> anyhow::Result<()> {
    for i in 0..count {
        let dir = root.join(format!("{prefix}-skill-{i:02}"));
        fs::create_dir_all(&dir)?;
        let content = format!(
            "---\nname: {prefix}-skill-{i:02}\ndescription: Benchmark fixture skill number {i} for testing filesystem skill discovery latency.\nallowed-tools:\n  - read\n  - grep\n---\n\n# {prefix} Skill {i:02}\n\nDetailed instructions for skill {i:02}.\n"
        );
        fs::write(dir.join("SKILL.md"), content)?;
    }
    Ok(())
}

fn percentile_us(samples: &mut [u128], pct: usize) -> u128 {
    samples.sort_unstable();
    let idx = (samples.len().saturating_sub(1) * pct) / 100;
    samples[idx]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "run explicitly with --ignored --nocapture to record before/after latencies"]
async fn benchmark_skill_scans_and_session_binds() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| tmp.path().to_path_buf());
    let project = tmp.path().join("project");
    let proj_skills = project.join(".hya/skills");
    let user_skills = home.join(".claude/skills");
    fs::create_dir_all(&proj_skills)?;
    fs::create_dir_all(&user_skills)?;
    write_skill_fixtures(&proj_skills, "proj", 25)?;
    write_skill_fixtures(&user_skills, "user", 25)?;

    let config_file = home.join(".config/hya/config.toml");
    fs::create_dir_all(config_file.parent().unwrap())?;
    fs::write(&config_file, "schema_version = 3\n")?;
    let canon_project = fs::canonicalize(&project)?;
    fs::write(
        home.join(".config/hya/permissions.toml"),
        format!(
            "schema_version = 1\n\n[projects.{:?}]\ntrust = \"all\"\n",
            canon_project.to_string_lossy()
        ),
    )?;
    let runtime = resolve_runtime_at(
        &config_file,
        None,
        RuntimeFlags {
            pure: false,
            bare: true,
            ..Default::default()
        },
        Default::default(),
    )
    .await?;

    let app = PreparedServer::build(Journal::default(), runtime).await?;
    let mut service = ServerRuntime::assemble(app, |b| b.with_scratch_root(&home))?;
    let state = service.app_state();

    // Verify all 50 fixture skills (25 project + 25 user) are discovered.
    let discovered = state
        .engine
        .runtime_registry()
        .discover_skills(Some(&project), std::slice::from_ref(&project));
    assert!(
        discovered.skills.len() >= 50,
        "expected >= 50 skills, got {}",
        discovered.skills.len()
    );

    let sid = state
        .engine
        .create(hya_engine::engine::CreateSession {
            parent: None,
            agent: AgentName::new("main"),
            model: ModelRef::new("openai/gpt-4o"),
            workdir: project.to_string_lossy().into_owned(),
            additional_roots: vec![],
            project: None,
            kind: SessionKind::Project,
        })
        .await?;

    // Warm up
    let _ = state.engine.acquire_session_catalog(sid).await?;
    let iters = 40;

    let mut acq_samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t = Instant::now();
        let _ = state.engine.acquire_session_catalog(sid).await?;
        acq_samples.push(t.elapsed().as_micros());
    }

    let mut direct_api_samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t = Instant::now();
        let res = state
            .engine
            .invoke_bundle_api(BundleApiCall {
                bundle: "test/ping".into(),
                method: ApiMethod::Get,
                session: Some(sid),
                path: "/ping".into(),
                query: BTreeMap::new(),
                body: serde_json::Value::Null,
            })
            .await;
        assert!(matches!(res, Err(BundleApiError::NotFound { .. })));
        direct_api_samples.push(t.elapsed().as_micros());
    }

    let mut http_api_samples = Vec::with_capacity(iters);
    let bundle_path = format!("/v2/sessions/{sid}/bundles/test%2Fping/ping");
    for _ in 0..iters {
        let t = Instant::now();
        let req = Request::get(&bundle_path)
            .header("host", "localhost")
            .body(Body::empty())?;
        let res = router(state.clone()).oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        http_api_samples.push(t.elapsed().as_micros());
    }

    let mut hydrate_local_samples = Vec::with_capacity(iters);
    let hydrate_local_body = json!({
        "directory": project.to_string_lossy(),
        "remote": false,
        "ensureProject": false,
    })
    .to_string();
    for _ in 0..iters {
        let t = Instant::now();
        let req = Request::post("/v2/tui-hydrate")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(hydrate_local_body.clone()))?;
        let res = router(state.clone()).oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::OK);
        hydrate_local_samples.push(t.elapsed().as_micros());
    }

    let mut hydrate_remote_samples = Vec::with_capacity(iters);
    let hydrate_remote_body = json!({
        "directory": "",
        "remote": true,
        "ensureProject": false,
    })
    .to_string();
    for _ in 0..iters {
        let t = Instant::now();
        let req = Request::post("/v2/tui-hydrate")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(hydrate_remote_body.clone()))?;
        let res = router(state.clone()).oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::OK);
        hydrate_remote_samples.push(t.elapsed().as_micros());
    }

    println!("=== Benchmark (50 SKILL.md fixtures: 25 project + 25 user, {iters} iterations) ===");
    println!(
        "acquire_session_catalog : p50 = {:>6} us, p95 = {:>6} us",
        percentile_us(&mut acq_samples, 50),
        percentile_us(&mut acq_samples, 95),
    );
    println!(
        "invoke_bundle_api (eng) : p50 = {:>6} us, p95 = {:>6} us",
        percentile_us(&mut direct_api_samples, 50),
        percentile_us(&mut direct_api_samples, 95),
    );
    println!(
        "session HTTP bundle api : p50 = {:>6} us, p95 = {:>6} us",
        percentile_us(&mut http_api_samples, 50),
        percentile_us(&mut http_api_samples, 95),
    );
    println!(
        "hydrate_tui (local)     : p50 = {:>6} us, p95 = {:>6} us",
        percentile_us(&mut hydrate_local_samples, 50),
        percentile_us(&mut hydrate_local_samples, 95),
    );
    println!(
        "hydrate_tui (remote)    : p50 = {:>6} us, p95 = {:>6} us",
        percentile_us(&mut hydrate_remote_samples, 50),
        percentile_us(&mut hydrate_remote_samples, 95),
    );

    service.drain(ShutdownReason::Stop, || {}).await;
    service.finish_shutdown().await?;
    Ok(())
}
