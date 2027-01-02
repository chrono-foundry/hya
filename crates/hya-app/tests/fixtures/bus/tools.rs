//! Real pure mounts, with identical logical input across inline, attachment and stream transports.
use super::*;
use hya_engine::modules::{
    ToolCandidate, ToolCodeMode, ToolRef, ToolSelection, ToolSelectionInput, ToolSelector,
};

async fn configured(
    f: &Fixture,
    catalog: PreparedCatalog,
    id: &str,
) -> Arc<InstalledBundleRefresh> {
    let (refresh, _) = install(f, &catalog).await;
    std::fs::write(refresh.config_file(), format!(
        "schema_version = 3\n[engine.modules]\ntools = {id:?}\n[engine.module_policy.tools]\non_failure = 'builtin'\n"
    )).unwrap();
    refresh
}

async fn select(
    selector: &dyn ToolSelector,
    model: &str,
    size: usize,
) -> Result<ToolSelection, ModuleError> {
    let description = if size == 0 {
        String::new()
    } else {
        format!("{}尾", "x".repeat(size - 3))
    };
    let names: Vec<_> = (0..512).map(|j| format!("tool_{j}")).collect();
    let candidates: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(j, name)| ToolCandidate {
            tool_ref: ToolRef(123 + j as u32),
            name,
            description: &description,
            estimated_tokens: j as u64 + 10,
        })
        .collect();
    selector
        .select(&ToolSelectionInput {
            provider: "p",
            model,
            agent: "a",
            depth: 2,
            interactive: true,
            actions: true,
            code_mode: ToolCodeMode::Shared,
            window_tokens: Some(u64::MAX),
            candidates: &candidates,
        })
        .await
}

async fn exercise(f: &Fixture, catalog: PreparedCatalog, id: &str) {
    let refresh = configured(f, catalog, id).await;
    let table = refresh.bind(f.root, &Arc::default()).await.unwrap();
    let selector = table.tools.as_deref().unwrap();
    let all = ToolSelection::Select((123..635).rev().map(ToolRef).collect());
    for (model, size) in [("small", 0), ("bulk", 1600), ("huge", 33000)] {
        if model == "huge" && id != NATIVE {
            continue;
        }
        assert_eq!(
            select(selector, model, size).await.unwrap(),
            all,
            "{id}/{model}"
        );
    }
    #[cfg(feature = "builtins")]
    for model in [
        "read", "preserve", "empty", "bad", "zero", "unknown", "missing", "fail",
    ] {
        let provider = Arc::new(FakeProvider::scripted_turns(if model == "read" {
            vec![
                FakeStep::tool_round("write", json!({"path":"never","content":"no"})),
                FakeStep::text_round("done"),
            ]
        } else {
            vec![FakeStep::text_round("done")]
        }));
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
        engine
            .admit_user_prompt(s, "private prompt".into())
            .await
            .unwrap();
        let agent = crate::fixtures::agent("build", model, f._dir.path().into());
        let result = engine.run_turn(s, &agent, CancellationToken::new()).await;
        let requests = provider.requests();
        let log = engine.replay(s).await.unwrap();
        let fallback=log.iter().any(|row| matches!(&row.event,Event::Extension{bundle,kind,..} if bundle=="hya/engine" && kind=="module_fallback"));
        assert_eq!(fallback, model == "fail", "{model} {result:?}");
        if matches!(model, "bad" | "zero" | "unknown" | "missing") {
            assert!(result.is_err() && requests.is_empty(), "{model} {result:?}");
            continue;
        }
        assert_eq!(result.unwrap(), FinishReason::Stop);
        assert_eq!(requests.len(), if model == "read" { 2 } else { 1 });
        for r in &requests {
            let names: Vec<_> = r.tools.iter().map(|t| t.name.as_str()).collect();
            assert_eq!(
                names.contains(&"read"),
                model != "empty",
                "{model} {names:?}"
            );
            assert_eq!(
                names.contains(&"write"),
                matches!(model, "preserve" | "fail"),
                "{model} {names:?}"
            );
        }
        if model == "read" {
            assert!(!f._dir.path().join("never").exists());
            assert!(log.iter().any(|r|matches!(&r.event,Event::ToolError{value:Some(v),..} if v["error"]["code"]=="TOOL_UNAVAILABLE")));
        }
    }
    std::fs::write(refresh.config_file(), format!(
        "schema_version = 3\n[engine.modules]\ntools = {id:?}\n[engine.module_policy.tools]\nmax_output_bytes = 512\n"
    )).unwrap();
    let limited = refresh.bind(f.root, &Arc::default()).await.unwrap();
    let limited = limited.tools.as_deref().unwrap();
    for (model, size) in [("small", 0), ("bulk", 1600)] {
        assert_eq!(
            select(limited, model, size).await,
            Err(ModuleError::InvalidDecision)
        );
    }
    selector.binding().unwrap().revoked.cancel();
    assert_eq!(
        select(selector, "small", 0).await,
        Err(ModuleError::Cancelled)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_tools() {
    let f = Fixture::build_without_direct_load().await;
    exercise(&f, prepare("engine", "apis, services"), NATIVE).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_tools() {
    let f = Fixture::build_without_direct_load().await;
    exercise(&f, process(&f, "pure"), PROCESS).await;
}

#[cfg(feature = "builtins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unary_only_binds_and_rejects_oversize_before_dispatch() {
    let f = Fixture::build_without_direct_load().await;
    let refresh = configured(
        &f,
        process_variant(&f, "pure", 2 << 20, "unary tools"),
        PROCESS,
    )
    .await;
    let table = refresh.bind(f.root, &Arc::default()).await.unwrap();
    let selector = table.tools.as_deref().unwrap();
    let marker = f._dir.path().join("started");
    select(selector, "small", 0).await.unwrap();
    assert_eq!(
        select(selector, "bulk", 1600).await,
        Err(ModuleError::StreamRequired)
    );
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "small");
}
