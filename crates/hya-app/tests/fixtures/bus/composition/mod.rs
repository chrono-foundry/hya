//! Conformance with all eight decisions selected for one session tree.
use super::*;
use hya_engine::modules::EngineModules;
use std::fmt::Write as _;

mod binding;
mod edge;
mod recovery;
mod route;

#[derive(Clone, Copy, Debug)]
enum Layout {
    Native,
    Process,
    Mixed,
}
const LAYOUTS: [Layout; 3] = [Layout::Native, Layout::Process, Layout::Mixed];
const SLOTS: [&str; 8] = [
    "model",
    "tools",
    "context",
    "compaction",
    "fallback",
    "reasoning",
    "retry",
    "continuation",
];

impl Layout {
    async fn publish(self, f: &Fixture) -> Arc<InstalledBundleRefresh> {
        let path = f._dir.path().join("registry.sqlite3");
        let registry = test_registry::connect(path.to_str().unwrap())
            .await
            .unwrap();
        install_host_peer(&registry, &agent_only_catalog(), 1).await;
        self.install(f, &registry, false).await;
        let refresh = Arc::new(
            InstalledBundleRefresh::new(test_registry::source(path))
                .with_config_file(f._dir.path().join("config.toml"))
                .with_host_runtime(f.host.clone()),
        );
        refresh
            .refresh_explicit(&f.engine.runtime_registry())
            .await
            .unwrap();
        write(f, &self.config("composed"));
        refresh
    }

    fn provider(self, slot: &str) -> &'static str {
        match self {
            Self::Native => NATIVE,
            Self::Process => PROCESS,
            Self::Mixed => match slot {
                "model" | "tools" | "compaction" | "retry" => NATIVE,
                _ => PROCESS,
            },
        }
    }

    async fn install(self, f: &Fixture, registry: &BundleRegistry, revision: bool) {
        let version = if revision { 4 } else { 2 };
        if !matches!(self, Self::Process) {
            let catalog = prepare_revision(
                "engine",
                "apis, services",
                if revision { "_new" } else { "" },
            );
            if revision {
                registry.uninstall(NATIVE).await.unwrap();
            }
            install_host_peer(registry, &catalog, version).await;
        }
        if !matches!(self, Self::Native) {
            let catalog = process_with_window(f, "pure", if revision { 1 << 20 } else { 2 << 20 });
            if revision {
                registry.uninstall(PROCESS).await.unwrap();
            }
            install_host_peer(registry, &catalog, version + 1).await;
        }
    }

    fn config(self, prefix: &str) -> String {
        let mut config = String::from("schema_version = 3\n[engine.modules]\n");
        for slot in SLOTS {
            writeln!(config, "{slot} = {:?}", self.provider(slot)).unwrap();
        }
        config.push_str("[engine.grants.by_id]\n");
        for id in [NATIVE, PROCESS] {
            let scopes: Vec<_> = [
                ("context", "context"),
                ("compaction", "history"),
                ("continuation", "answer_tail"),
            ]
            .into_iter()
            .filter_map(|(slot, scope)| (self.provider(slot) == id).then_some(scope))
            .collect();
            if !scopes.is_empty() {
                writeln!(config, "{id:?} = {scopes:?}").unwrap();
            }
        }
        writeln!(
            config,
            "[bundles.{:?}.compaction]\nmode='extract'\nprefix={prefix:?}",
            self.provider("compaction")
        )
        .unwrap();
        config
    }

    fn check(self, m: &EngineModules) {
        let policies = [
            m.model.as_ref().unwrap().binding(),
            m.tools.as_ref().unwrap().binding(),
            m.context.as_ref().unwrap().binding(),
            m.compaction.as_ref().unwrap().binding(),
            m.fallback.as_ref().unwrap().binding(),
            m.reasoning.as_ref().unwrap().binding(),
            m.retry.as_ref().unwrap().binding(),
            m.continuation.as_ref().unwrap().policy.binding(),
        ];
        for (slot, binding) in SLOTS.into_iter().zip(policies) {
            let binding = binding.unwrap();
            assert_eq!(binding.provider, self.provider(slot), "{slot}");
            assert!(!binding.revoked.is_cancelled(), "{slot}");
        }
        assert!(m.continuation.as_ref().unwrap().answer_tail);
    }
}

fn write(f: &Fixture, config: &str) {
    std::fs::write(f._dir.path().join("config.toml"), config).unwrap();
}

use hya_engine::modules::{
    ContextBuilder, ContextInput, ContextKind, ContextPlan, ModuleBinding, ReasoningDecision,
    ReasoningInput, ReasoningPolicy, ToolSelection, ToolSelectionInput, ToolSelector,
};
use std::sync::Mutex;

#[derive(Debug)]
struct Build {
    model: String,
    base: Option<[u8; 16]>,
    target: [u8; 16],
    keep: usize,
    replace_prompt: bool,
    summary: bool,
}
#[derive(Default)]
struct Calls {
    builds: Mutex<Vec<Build>>,
    tools: Mutex<Vec<String>>,
    effort: Mutex<Vec<String>>,
    end: recovery::Endings,
}

struct Observe {
    layout: Layout,
    refresh: Arc<InstalledBundleRefresh>,
    calls: Arc<Calls>,
}
impl ModuleSource for Observe {
    fn bind<'a>(
        &'a self,
        root: SessionId,
        defaults: &'a Arc<EngineModules>,
    ) -> BoxFuture<'a, Result<Arc<EngineModules>, String>> {
        Box::pin(async move {
            let original = self.refresh.bind(root, defaults).await?;
            self.layout.check(&original);
            let mut table = (*original).clone();
            let observer = Arc::new(Forward {
                original,
                calls: self.calls.clone(),
            });
            table.context = Some(observer.clone());
            table.tools = Some(observer.clone());
            table.reasoning = Some(observer.clone());
            table.continuation.as_mut().unwrap().policy = observer;
            Ok(Arc::new(table))
        })
    }
}

// Count the public trait calls while preserving the real transport, host
// grant, operation budget and context retention acknowledgment.
struct Forward {
    original: Arc<EngineModules>,
    calls: Arc<Calls>,
}
impl ContextBuilder for Forward {
    fn binding(&self) -> Option<&ModuleBinding> {
        self.original.context.as_ref()?.binding()
    }
    fn build<'a>(
        &'a self,
        i: &'a ContextInput<'_>,
    ) -> BoxFuture<'a, Result<ContextPlan, ModuleError>> {
        let t = i.transfer.as_ref().unwrap();
        self.calls.builds.lock().unwrap().push(Build {
            model: i.model.to_string(),
            base: t.base,
            target: t.target,
            keep: t.keep,
            replace_prompt: t.replace_prompt,
            summary: i.units.iter().any(|u| u.kind == ContextKind::Summary),
        });
        self.original.context.as_ref().unwrap().build(i)
    }
}
impl ToolSelector for Forward {
    fn binding(&self) -> Option<&ModuleBinding> {
        self.original.tools.as_ref()?.binding()
    }
    fn select<'a>(
        &'a self,
        i: &'a ToolSelectionInput<'_>,
    ) -> BoxFuture<'a, Result<ToolSelection, ModuleError>> {
        self.calls.tools.lock().unwrap().push(i.model.into());
        self.original.tools.as_ref().unwrap().select(i)
    }
}
impl ReasoningPolicy for Forward {
    fn binding(&self) -> Option<&ModuleBinding> {
        self.original.reasoning.as_ref()?.binding()
    }
    fn resolve<'a>(
        &'a self,
        i: &'a ReasoningInput<'_>,
    ) -> BoxFuture<'a, Result<ReasoningDecision, ModuleError>> {
        self.calls.effort.lock().unwrap().push(i.model_id.into());
        self.original.reasoning.as_ref().unwrap().resolve(i)
    }
}
