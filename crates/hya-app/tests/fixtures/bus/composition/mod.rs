//! Conformance with all eight decisions selected for one session tree.
use super::*;
use hya_engine::modules::EngineModules;
use std::fmt::Write as _;

mod binding;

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
