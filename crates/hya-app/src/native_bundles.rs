//! Install every enabled native bundle's registrations the same way
//! (ADR-0040): one shape, one path, whoever wrote the bundle.

use std::collections::BTreeMap;
use std::sync::Arc;

use hya_engine::SessionEngine;
use hya_engine::hooks::{HookChain, HookEntry, HookMatcher, HookMode, HookPoint, HostToolHook};
use hya_runtime_abi::{
    HostRuntime, NativeBundleApiHandler, NativeRegistrations, NativeService, ProjectionReducer,
    ScopedHostRuntime,
};

use crate::host_runtime::AppHostRuntime;

struct NativeToolHint {
    target: String,
    point: HookPoint,
    mode: HookMode,
    matcher: HookMatcher,
}

fn tool_hook_hints(
    bundle: &hya_bundle::Bundle,
) -> Result<Vec<NativeToolHint>, hya_bundle::BundleError> {
    #[derive(serde::Deserialize)]
    struct Descriptor {
        #[serde(default)]
        hooks: Vec<DescriptorHook>,
    }

    #[derive(serde::Deserialize)]
    struct DescriptorHook {
        event: String,
        mode: Option<HookMode>,
        matcher: Option<String>,
        handler: Handler,
    }

    #[derive(serde::Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum Handler {
        Native {
            target: String,
        },
        #[serde(other)]
        Other,
    }

    let mut hints = Vec::new();
    for resource in bundle.hooks() {
        let Some(point @ (HookPoint::ToolExecuteBefore | HookPoint::ToolExecuteAfter)) =
            HookPoint::from_name(&resource.local_id)
        else {
            continue;
        };
        let invalid = |detail: String| hya_bundle::BundleError::InvalidManifest {
            source_name: bundle.identity().id.clone(),
            detail: format!("hook descriptor `{}`: {detail}", resource.source_path),
        };
        let descriptor: Descriptor = if resource.source_path.ends_with(".json") {
            serde_json::from_str(&resource.content).map_err(|error| invalid(error.to_string()))?
        } else if resource.source_path.ends_with(".yaml") || resource.source_path.ends_with(".yml")
        {
            serde_norway::from_str(&resource.content).map_err(|error| invalid(error.to_string()))?
        } else {
            continue;
        };
        for entry in descriptor.hooks {
            if entry.event != point.name() {
                continue;
            }
            if (entry.mode.is_some() || entry.matcher.is_some())
                && let Handler::Native { target } = entry.handler
            {
                let matcher = HookMatcher::parse(
                    entry.matcher.as_deref().unwrap_or("*"),
                    point == HookPoint::ToolExecuteAfter,
                )
                .map_err(|error| invalid(error.into()))?;
                hints.push(NativeToolHint {
                    target,
                    point,
                    matcher,
                    mode: entry.mode.unwrap_or_default(),
                });
            }
        }
    }
    Ok(hints)
}

/// Registrations collected from the loaded native bundles, before the engine
/// exists. Tools are already in the tool registry.
#[derive(Default)]
pub(crate) struct NativeInstall {
    pub(crate) registrations: NativeRegistrations,
    pub(crate) hooks: HookChain,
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
        bundle: &hya_bundle::Bundle,
        regs: NativeRegistrations,
    ) -> Result<(), hya_bundle::BundleError> {
        let bundle_id = bundle.identity().id.as_str();
        let scope = hya_bundle::native_chat_params_scope(bundle)?;
        let hints = tool_hook_hints(bundle)?;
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
        for hint in &hints {
            if !hooks
                .iter()
                .any(|hook| hook.id() == hint.target && hook.hook_points().contains(&hint.point))
            {
                return Err(hya_bundle::BundleError::InvalidManifest {
                    source_name: bundle_id.to_owned(),
                    detail: format!(
                        "hook target `{}` does not register {}",
                        hint.target,
                        hint.point.name()
                    ),
                });
            }
        }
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
        for hook in hooks {
            let entry = HookEntry::new(hook.clone()).with_chat_params_scope(scope);
            if !hints.iter().any(|hint| hint.target == hook.id()) {
                self.hooks.push(entry);
                continue;
            }
            let mut registered = Vec::new();
            for &point in hook.hook_points() {
                if !matches!(
                    point,
                    HookPoint::ToolExecuteBefore | HookPoint::ToolExecuteAfter
                ) {
                    continue;
                }
                let start = registered.len();
                registered.extend(
                    hints
                        .iter()
                        .filter(|hint| hint.target == hook.id() && hint.point == point)
                        .map(|hint| {
                            HostToolHook::native(
                                point,
                                hint.matcher.clone(),
                                hint.mode,
                                hook.clone(),
                            )
                        }),
                );
                if registered.len() == start {
                    registered.push(HostToolHook::native(
                        point,
                        HookMatcher::default(),
                        HookMode::Intercept,
                        hook.clone(),
                    ));
                }
            }
            self.hooks.push(entry.with_tool_hooks(registered.into()));
        }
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
        Ok(())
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

    #[test]
    fn prepared_native_tool_descriptor_preserves_mode_and_predicate() {
        use hya_bundle::{BundleSource, SourceFile};
        let bundle = r#"
kind: Bundle
schema_version: 2
identity: { id: acme/notifier, version: 1.0.0, publisher: acme }
runtime: { kind: native, abi_version: 2, capabilities: [hooks] }
resources:
  hooks: [{ id: tool.execute.after, path: hook.yaml }]
"#;
        let descriptor = r#"
hooks:
  - event: tool.execute.after
    mode: intercept
    matcher: "* && notices == true"
    handler: { kind: native, target: notifier }
"#;
        let prepare = |descriptor: &str| {
            hya_bundle_prepare::prepare_package(BundleSource::new(
                "native-tool-hook",
                vec![
                    SourceFile::new("bundle.yaml", bundle.as_bytes().to_vec()),
                    SourceFile::new("hook.yaml", descriptor.as_bytes().to_vec()),
                ],
            ))
        };
        let catalog = prepare(descriptor).unwrap();
        let hints = tool_hook_hints(&catalog.bundles()[0]).unwrap();
        let [hint] = hints.as_slice() else {
            panic!("expected one tool hook hint")
        };
        assert_eq!(hint.target, "notifier");
        assert_eq!(hint.point, HookPoint::ToolExecuteAfter);
        assert_eq!(hint.mode, HookMode::Intercept);
        assert!(hint.matcher.matches_tool("any_tool", None));
        assert!(hint.matcher.matches_notices(true));
        assert!(!hint.matcher.matches_notices(false));

        assert!(prepare(&descriptor.replace("notices == true", "notices == maybe")).is_err());
        let placeholder = prepare("{}").unwrap();
        assert!(
            tool_hook_hints(&placeholder.bundles()[0])
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn prepared_native_chat_scope_reaches_hook_and_unchanged_arrays_stay_in_place() {
        use hya_bundle::{BundleSource, SourceFile};
        use hya_engine::hooks::{ChatParamsContext, ChatParamsScope};
        use hya_proto::{MessageId, SessionId, ToolSchema};
        use hya_runtime_abi::{HookPoint, NativeChatParamsInput, NativeHook};

        struct Inspect(ChatParamsScope);
        #[async_trait::async_trait]
        impl NativeHook for Inspect {
            fn id(&self) -> &str {
                "inspect-chat"
            }

            fn hook_points(&self) -> &[HookPoint] {
                &[HookPoint::ChatParams]
            }

            async fn chat_params(
                &self,
                mut input: NativeChatParamsInput,
            ) -> Result<Value, HostError> {
                let messages = input
                    .params
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(Vec::len);
                let tools = input
                    .params
                    .get("tools")
                    .and_then(Value::as_array)
                    .map(Vec::len);
                assert_eq!(
                    (messages, tools),
                    match self.0 {
                        ChatParamsScope::ParamsOnly => (None, None),
                        ChatParamsScope::LastMessage => (Some(1), None),
                        ChatParamsScope::FullHistory => (Some(200), Some(1)),
                    }
                );
                input.params["system"] = Value::String("rewritten".into());
                Ok(input.params)
            }
        }

        let store = SessionStore::connect_memory().await.unwrap();
        let host = AppHostRuntime::new(
            store,
            hya_proto::OwnerRunId::new(),
            "config.toml".into(),
            Arc::new(ProviderRouter::new()),
            hya_engine::AgentSpec {
                name: "test".into(),
                model: "offline/echo".into(),
                system_prompt: String::new(),
                workdir: ".".into(),
                reasoning: None,
            },
            Arc::new(hya_engine::CategoryRegistry::default()),
        );
        for (id, path, scope_metadata, scope) in [
            (
                "hya/workspace-files",
                "hook.yaml",
                "",
                ChatParamsScope::ParamsOnly,
            ),
            (
                "acme/last",
                "hook.yaml",
                "chat_params_scope: last_message\n",
                ChatParamsScope::LastMessage,
            ),
            ("acme/full", "hook.json", "", ChatParamsScope::FullHistory),
        ] {
            let manifest = format!(
                "kind: Bundle
schema_version: 2
identity: {{ id: {id}, version: 1.0.0, publisher: {} }}
runtime: {{ kind: native, abi_version: 2, capabilities: [hooks] }}
resources:
  hooks: [{{ id: chat.params, path: {path} }}]
",
                id.split('/').next().unwrap(),
            );
            let descriptor = if path.ends_with(".json") {
                serde_json::json!({
                    "chat_params_scope": "full_history",
                    "hooks": [{"event": "chat.params", "handler": {"kind": "native", "target": "inspect-chat"}}],
                }).to_string()
            } else {
                format!(
                    "{scope_metadata}hooks:\n  - event: chat.params\n    handler: {{ kind: native, target: inspect-chat }}\n"
                )
            };
            let catalog = hya_bundle_prepare::prepare_package(BundleSource::new(
                id,
                vec![
                    SourceFile::new("bundle.yaml", manifest.into_bytes()),
                    SourceFile::new(path, descriptor.into_bytes()),
                ],
            ))
            .unwrap();
            let mut install = NativeInstall::default();
            install
                .add(
                    &host,
                    &catalog.bundles()[0],
                    NativeRegistrations {
                        hooks: vec![Arc::new(Inspect(scope))],
                        ..NativeRegistrations::default()
                    },
                )
                .unwrap();

            let mut request = crate::read_in_code_tests::context(640_000);
            request.tools.push(ToolSchema {
                name: "read".into(),
                description: "Read a file".into(),
                input_schema: serde_json::json!({"type": "object"}),
                output_schema: None,
            });
            let messages = request.messages.as_ptr();
            let tools = request.tools.as_ptr();
            let session = SessionId::new();
            install
                .hooks
                .chat_params(
                    ChatParamsContext {
                        session,
                        root_session: session,
                        agent: None,
                        message: MessageId::new(),
                    },
                    &mut request,
                )
                .await;
            assert_eq!(request.system.as_deref(), Some("rewritten"));
            assert_eq!(request.messages.as_ptr(), messages);
            assert_eq!(request.tools.as_ptr(), tools);
        }
    }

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
