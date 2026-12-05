#![allow(clippy::unwrap_used)]

use futures::future::BoxFuture;

fn no_backend(_db: &str) -> BoxFuture<'_, Option<super::RunningBackend>> {
    Box::pin(async { None })
}

#[tokio::test]
async fn refresh_without_daemon_succeeds_without_starting_one() {
    let root = std::env::temp_dir().join(format!(
        "hya-cli-no-refresh-{}",
        hya_native_v3_wire::domain::SessionId::new()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("hya.db");
    super::run(
        super::BundleCommand::Refresh,
        db.to_str().unwrap().into(),
        &no_backend,
    )
    .await
    .unwrap();
    assert!(!db.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn explicit_refresh_reports_all_sources_but_targeted_changes_only_the_target() {
    let errors = vec![hya_api::v2::BundleRefreshError {
        bundle_id: "other".into(),
        message: "invalid config".into(),
    }];
    assert!(super::report_refresh_errors(None, &[]).is_ok());
    assert!(super::report_refresh_errors(Some("alpha"), &errors).is_ok());
    assert!(
        super::report_refresh_errors(None, &errors)
            .unwrap_err()
            .to_string()
            .contains("other: invalid config")
    );
}

#[tokio::test]
async fn hot_reload_cli_reports_refresh_response_errors() {
    let root = std::env::temp_dir().join(format!(
        "hya-cli-refresh-{}",
        hya_native_v3_wire::domain::SessionId::new()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("hya.db");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().route(
        "/v2/bundles:refresh",
        axum::routing::post(
            |axum::Json(req): axum::Json<serde_json::Value>| async move {
                assert_eq!(
                    req["directory"],
                    std::env::current_dir().unwrap().to_string_lossy().as_ref()
                );
                axum::Json(hya_api::v2::RefreshBundlesResponse {
                    scope: "global".into(),
                    generation: 1,
                    session_idle_secs: None,
                    bundles: Vec::new(),
                    errors: vec![hya_api::v2::BundleRefreshError {
                        bundle_id: "alpha".into(),
                        message: "alpha failed to initialize".into(),
                    }],
                })
            },
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let result = super::run(
        super::BundleCommand::Refresh,
        db.to_str().unwrap().into(),
        &move |_| {
            let url = url.clone();
            Box::pin(async move {
                Some(super::RunningBackend {
                    url,
                    pid: std::process::id(),
                })
            })
        },
    )
    .await;
    server.abort();
    let _ = server.await;
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("alpha failed to initialize")
    );
}

#[tokio::test]
async fn install_dispatch_rejects_missing_or_conflicting_sources() {
    let p = crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts;
    let both = super::install::install_dispatch(
        super::install::InstallInput {
            package: Some("a.hyabundle".into()),
            claude: Some("plugin".into()),
            sigstore: None,
        },
        p,
        super::WriteScope::User,
        true,
        "",
        &no_backend,
    )
    .await
    .unwrap_err()
    .to_string();
    let neither = super::install::install_dispatch(
        super::install::InstallInput {
            package: None,
            claude: None,
            sigstore: None,
        },
        p,
        super::WriteScope::User,
        true,
        "",
        &no_backend,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(both.contains("not both") && neither.contains("requires a bundle package"));
}
