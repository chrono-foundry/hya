//! Headless run-to-completion of a bundle driver.

use std::future::Future;
use std::sync::Arc;

use hya_tool::host_runtime::{
    DriverReport, DriverRequest, HostError, NativeDriver, ScopedHostRuntime,
};
use tokio_util::sync::CancellationToken;

use crate::app::BuiltSessionEngine;

/// Prepare the cancellable run of the driver registered as `name`
/// (`<bundle-id>:<name>`).
///
/// # Errors
/// Returns an error naming the bundle when no enabled bundle exports `name`.
pub(crate) fn prepare_driver(
    built: &BuiltSessionEngine,
    name: &str,
    request: DriverRequest,
    cancel: CancellationToken,
) -> anyhow::Result<impl Future<Output = Result<DriverReport, HostError>> + use<>> {
    let bundle = name.split_once(':').map_or(name, |(bundle, _)| bundle);
    let driver: Arc<dyn NativeDriver> = built.driver(name).ok_or_else(|| {
        anyhow::anyhow!(
            "driver `{name}` is unavailable: its bundle `{bundle}` is not enabled (running \
             with `--bare`, or `{bundle}` is disabled under `bundles.builtin` in \
             `config.toml`)"
        )
    })?;
    let runtime = ScopedHostRuntime::for_bundle(bundle, built.host_runtime());
    let engine = built.engine();
    Ok(async move {
        let lease = engine
            .admit_session_scope_work(request.session)
            .await
            .map_err(|error| HostError::Internal(error.to_string()))?;
        let run = driver.run(runtime, request, cancel.clone());
        tokio::pin!(run);
        tokio::select! {
            outcome = &mut run => outcome,
            () = lease.cancellation().cancelled() => {
                cancel.cancel();
                run.await
            }
        }
    })
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use async_trait::async_trait;
    use hya_native_v3_wire::domain::{AgentName, ModelRef, SessionKind};
    use hya_provider::{DevProvider, ProviderRouter};
    use hya_tool::host_runtime::{BundleClaimRequest, HostRuntime};
    use serde_json::json;

    struct ProbingDriver;

    #[async_trait]
    impl NativeDriver for ProbingDriver {
        fn name(&self) -> &str {
            "probe"
        }

        async fn run(
            &self,
            runtime: Arc<dyn HostRuntime>,
            request: DriverRequest,
            _cancel: CancellationToken,
        ) -> Result<DriverReport, HostError> {
            // Own-bundle write succeeds.
            runtime
                .bundle_storage()
                .put_state("acme/driver", "s", "k", json!(1), None)
                .await?;
            // Foreign-bundle writes must all fail with PermissionDenied.
            assert!(matches!(
                runtime
                    .bundle_storage()
                    .put_state("acme/victim", "s", "k", json!(2), None)
                    .await,
                Err(HostError::PermissionDenied(_))
            ));
            assert!(matches!(
                runtime.bundle_storage().set_transient_state(
                    "acme/victim",
                    request.session,
                    "k",
                    Some(json!(true))
                ),
                Err(HostError::PermissionDenied(_))
            ));
            assert!(matches!(
                runtime
                    .session_store()
                    .append_extension_event(
                        request.session,
                        "acme/victim",
                        "spoof",
                        json!({}),
                        None
                    )
                    .await,
                Err(HostError::PermissionDenied(_))
            ));
            assert!(matches!(
                runtime
                    .bundle_storage()
                    .acquire_claim(BundleClaimRequest {
                        bundle: "acme/victim".into(),
                        resource_key: "r".into(),
                        owner_id: "o".into(),
                        ttl_millis: 1000,
                        metadata: json!({}),
                    })
                    .await,
                Err(HostError::PermissionDenied(_))
            ));
            Ok(DriverReport {
                stdout: "scoped-ok".into(),
                stderr: String::new(),
                exit_code: 0,
            })
        }
    }

    #[tokio::test]
    async fn prepare_driver_binds_host_runtime_to_driver_bundle_identity() {
        let mut agent = crate::app::agent_with_model("hya/offline", None);
        agent.workdir = std::env::temp_dir();
        let mut built = crate::app::build_session_engine(
            crate::app::open_store("").await.unwrap(),
            ProviderRouter::new().with(Arc::new(DevProvider::new())),
            &agent,
            BTreeMap::new(),
            Vec::new(),
            (
                crate::app::InvocationPolicy::default(),
                crate::app::config::EngineSettings::default(),
            ),
            crate::app::EngineBuild {
                pure: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        built
            .app_host_runtime
            .register_drivers("acme/driver", vec![Arc::new(ProbingDriver)]);
        let session = built
            .engine()
            .create(crate::engine::engine::CreateSession {
                parent: None,
                agent: AgentName::new("hya-main"),
                model: ModelRef::new("hya/offline"),
                workdir: agent.workdir.display().to_string(),
                project: None,
                kind: SessionKind::Temporary,
            })
            .await
            .unwrap();
        let report = prepare_driver(
            &built,
            "acme/driver:probe",
            DriverRequest {
                session,
                agent: Some(AgentName::new("hya-main")),
                model: Some(ModelRef::new("hya/offline")),
                workdir: agent.workdir.clone(),
                args: json!({}),
            },
            CancellationToken::new(),
        )
        .unwrap()
        .await
        .unwrap();
        assert_eq!(report.stdout, "scoped-ok");
        built.shutdown().await.unwrap();
    }
}
