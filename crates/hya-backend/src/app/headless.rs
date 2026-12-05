//! Headless run-to-completion of a bundle driver.

use std::future::Future;
use std::sync::Arc;

use crate::tool::host_runtime::{DriverReport, DriverRequest, HostError, NativeDriver};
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
    let engine = built.engine();
    Ok(async move {
        let lease = engine
            .admit_session_scope_work(request.session)
            .await
            .map_err(|error| HostError::Internal(error.to_string()))?;
        let run = driver.run(request, cancel.clone());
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

    use crate::provider::{DevProvider, ProviderRouter};
    use futures::future::BoxFuture;
    use hya_native_v3_wire::domain::{AgentName, ModelRef, SessionKind};
    use serde_json::json;

    struct ProbingDriver;

    impl NativeDriver for ProbingDriver {
        fn name(&self) -> &str {
            "probe"
        }

        fn run<'a>(
            &'a self,
            _request: DriverRequest,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<DriverReport, HostError>> {
            Box::pin(async move {
                Ok(DriverReport {
                    stdout: "ran".into(),
                    stderr: String::new(),
                    exit_code: 0,
                })
            })
        }
    }

    #[tokio::test]
    async fn prepare_driver_runs_the_named_bundle_driver() {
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
            .create(crate::engine::CreateSession {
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
        assert_eq!(report.stdout, "ran");
        built.shutdown().await.unwrap();
    }
}
