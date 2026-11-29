//! Install every enabled native bundle's registrations the same way
//! (ADR-0040): one shape, one path, whoever wrote the bundle.

use std::collections::BTreeMap;
use std::sync::Arc;

use hya_engine::SessionEngine;
use hya_runtime_abi::{
    HostRuntime, NativeBundleApiHandler, NativeRegistrations, NativeService, ProjectionReducer,
    ScopedHostRuntime,
};

use crate::host_runtime::AppHostRuntime;

/// Registrations collected from the loaded native bundles, before the engine
/// exists. Tools are already in the tool registry.
#[derive(Default)]
pub(crate) struct NativeInstall {
    pub(crate) registrations: NativeRegistrations,
    apis: BTreeMap<String, Vec<Arc<dyn NativeBundleApiHandler>>>,
    reducers: Vec<(String, Arc<dyn ProjectionReducer>)>,
    services: Vec<(String, Arc<dyn NativeService>)>,
}

impl NativeInstall {
    /// Take one bundle's registrations. Drivers and declared hook points are
    /// registered with the host runtime now, namespaced by `bundle_id`.
    pub(crate) fn add(
        &mut self,
        host: &AppHostRuntime,
        bundle_id: &str,
        regs: NativeRegistrations,
    ) {
        let NativeRegistrations {
            tools: _,
            rewriters,
            services,
            hooks,
            api_handlers,
            projection_reducers,
            uri_schema_handlers,
            hook_points,
            drivers,
            // Provider kinds register at config resolution; the engine never
            // routes by kind.
            providers: _,
            post_write_normalizers,
        } = regs;
        crate::startup_trace::mark(
            "native_bundle",
            Some(
                &serde_json::json!({
                    "bundle": bundle_id,
                    "hooks": hooks.iter().map(|hook| hook.id()).collect::<Vec<_>>(),
                    "services": services.iter().map(|service| service.id()).collect::<Vec<_>>(),
                })
                .to_string(),
            ),
        );
        self.registrations.rewriters.extend(rewriters);
        self.registrations.hooks.extend(hooks);
        self.registrations
            .uri_schema_handlers
            .extend(uri_schema_handlers);
        for reducer in projection_reducers {
            self.reducers.push((bundle_id.to_string(), reducer));
        }
        if !api_handlers.is_empty() {
            self.apis
                .entry(bundle_id.to_string())
                .or_default()
                .extend(api_handlers);
        }
        for service in services {
            self.services.push((bundle_id.to_string(), service));
        }
        self.registrations
            .post_write_normalizers
            .extend(post_write_normalizers);
        host.register_drivers(bundle_id, drivers);
        host.declare_hook_points(bundle_id, &hook_points);
    }

    /// Register projection reducers and BundleApi handlers with the engine.
    ///
    /// # Errors
    /// A bundle's projection reducer claims a foreign or duplicate owner id, or
    /// its API endpoints are invalid or collide.
    pub(crate) fn register_with(&mut self, engine: &SessionEngine) -> anyhow::Result<()> {
        let mut reducers = Vec::with_capacity(self.reducers.len());
        for (owner_bundle, reducer) in std::mem::take(&mut self.reducers) {
            if reducer.bundle_id() != owner_bundle {
                anyhow::bail!(
                    "bundle `{owner_bundle}` registered projection reducer claiming foreign owner `{}`",
                    reducer.bundle_id()
                );
            }
            reducers.push(reducer);
        }
        engine
            .register_native_projection_reducers(reducers)
            .map_err(|error| anyhow::anyhow!("register native projection reducers: {error}"))?;
        for (bundle_id, handlers) in std::mem::take(&mut self.apis) {
            engine
                .runtime_registry()
                .register_native_bundle_apis(&bundle_id, handlers)
                .map_err(|error| anyhow::anyhow!("register {bundle_id} native APIs: {error}"))?;
        }
        Ok(())
    }

    /// Start every service in load order with a bundle-scoped [`HostRuntime`];
    /// on a failure, stop the ones that started, in reverse.
    ///
    /// # Errors
    /// The failing service's id and error.
    pub(crate) async fn start_services(
        &mut self,
        runtime: &Arc<dyn HostRuntime>,
    ) -> anyhow::Result<Vec<Arc<dyn NativeService>>> {
        let mut started: Vec<Arc<dyn NativeService>> = Vec::new();
        for (bundle_id, service) in std::mem::take(&mut self.services) {
            let scoped = ScopedHostRuntime::for_bundle(&bundle_id, Arc::clone(runtime));
            if let Err(error) = service.start(scoped).await {
                for running in started.into_iter().rev() {
                    let _ = running.stop().await;
                }
                anyhow::bail!("start native bundle service `{}`: {error}", service.id());
            }
            crate::startup_trace::mark("native_service", Some(service.id()));
            started.push(service);
        }
        Ok(started)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use hya_engine::EventBus;
    use hya_provider::ProviderRouter;
    use hya_runtime_abi::{ExtensionEventContext, HostError};
    use hya_store::SessionStore;
    use hya_tool::{PermissionPlane, PermissionRules};
    use serde_json::Value;

    struct DummyReducer(&'static str);

    impl ProjectionReducer for DummyReducer {
        fn bundle_id(&self) -> &str {
            self.0
        }
        fn initial_state(&self) -> Value {
            Value::Null
        }
        fn apply(&self, _: &mut Value, _: &ExtensionEventContext) -> Result<(), HostError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn register_with_rejects_foreign_and_duplicate_reducer_owners() {
        let store = SessionStore::connect_memory().await.unwrap();
        let (perm, _asks) = PermissionPlane::new(PermissionRules::default());
        let catalog = Arc::new(
            hya_engine::AgentCatalog::new(Arc::new(
                hya_bundle::BundleCatalog::from_verified_catalogs(&[]).unwrap(),
            ))
            .unwrap(),
        );
        let runtime = Arc::new(hya_engine::RuntimeRegistry::new(
            hya_engine::kernel::tools::standard_registry(),
            catalog,
        ));
        let engine = SessionEngine::new(
            store,
            Arc::new(ProviderRouter::new()),
            runtime,
            perm,
            EventBus::default(),
        );

        let mut foreign = NativeInstall::default();
        foreign
            .reducers
            .push(("acme/alpha".into(), Arc::new(DummyReducer("acme/beta"))));
        let err = foreign
            .register_with(&engine)
            .expect_err("foreign reducer owner must be rejected");
        assert!(err.to_string().contains("foreign owner"), "{err}");

        let mut duplicate = NativeInstall::default();
        duplicate
            .reducers
            .push(("acme/alpha".into(), Arc::new(DummyReducer("acme/alpha"))));
        duplicate
            .reducers
            .push(("acme/alpha".into(), Arc::new(DummyReducer("acme/alpha"))));
        let err = duplicate
            .register_with(&engine)
            .expect_err("duplicate reducer owner must be rejected");
        assert!(err.to_string().contains("acme/alpha"), "{err}");
    }
}
