//! `resource_view.deny` of a tool this composition does not register: the
//! deny is satisfied as is when a known bundle declares the tool, whoever
//! publishes it. Known bundles are every first-party manifest (enabled or
//! not), every installed registry row (enabled or not), and the bound
//! catalog. A deny no known bundle declares still fails.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::PathBuf;

use hya_app::bundle_registry::{BundleInstallCandidate, BundleRegistry, NamespaceInstallPolicy};
use hya_bundle::{BuiltinBundleSelection, BundleError, BundleSource, SourceFile};
use hya_bundle_prepare::prepare_package;
use hya_engine::{RuntimeCatalogRefresh, RuntimeRegistry};
use hya_proto::SessionId;

fn temp_path(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "hya-resource-view-deny-{label}-{}",
        SessionId::new()
    ))
}

async fn install(registry: &BundleRegistry, id: &str, manifest: &str, files: &[&str], digest: u8) {
    let mut sources = vec![SourceFile::new("bundle.yaml", manifest)];
    sources.extend(files.iter().map(|file| SourceFile::new(*file, "{}")));
    let prepared = prepare_package(BundleSource::new(id, sources)).unwrap();
    registry
        .install(
            &[],
            NamespaceInstallPolicy::DenyConflicts,
            BundleInstallCandidate {
                source_digest: [digest; 32],
                prepared_digest: prepared.digest().to_owned(),
                prepared_bytes: prepared.bytes().to_vec(),
                installed_at: i64::from(digest),
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_deny_of_a_known_bundles_tool_resolves_and_an_unknown_name_fails() {
    hya_bundle_prepare::install_source_preparer();
    // `hya/multi-agent`'s roster without `hya/coding-extras` (`apply_patch`)
    // and with no tool library loaded: only the standard tools register.
    let selection = BuiltinBundleSelection {
        enable: vec!["hya/multi-agent".to_owned(), "hya/core-agents".to_owned()],
        ..BuiltinBundleSelection::bare()
    };
    let runtime = RuntimeRegistry::new(
        hya_app::bare_tool_registry(),
        hya_app::builtin_agent_catalog_for(&selection).unwrap(),
    );
    let registry_path = temp_path("registry.db");
    let registry = BundleRegistry::connect(registry_path.to_str().unwrap())
        .await
        .unwrap();
    install(
        &registry,
        "acme/linter",
        "schema_version: 2\nkind: Bundle\nidentity: { id: acme/linter, version: 1.0.0, publisher: acme }\nruntime: { kind: js, mode: process, command: [fixture] }\nresources:\n  tools: [{ id: acme_lint, path: acme_lint.json }]\n",
        &["acme_lint.json"],
        0x51,
    )
    .await;
    registry
        .set_bundle_enabled("acme/linter", false)
        .await
        .unwrap();
    install(
        &registry,
        "acme/deny-agents",
        "schema_version: 2\nkind: Bundle\nidentity: { id: acme/deny-agents, version: 1.0.0, publisher: acme }\nagents:\n  - { id: denies-installed, role: main, resource_view: { deny: [harness:tool/acme_lint] } }\n  - { id: denies-first-party, role: main, resource_view: { deny: [harness:tool/apply_patch] } }\n  - { id: denies-unknown, role: main, resource_view: { deny: [harness:tool/never_installed] } }\n",
        &[],
        0x52,
    )
    .await;
    let refresh = hya_app::InstalledBundleRefresh::new(registry_path.clone())
        .with_builtin_selection(selection);
    RuntimeCatalogRefresh::refresh_if_changed(&refresh, &runtime)
        .await
        .unwrap();
    let workdir = temp_path("workdir");
    std::fs::create_dir_all(&workdir).unwrap();
    let binding = runtime.bind_turn(&workdir).unwrap();

    // A first-party tool whose bundle is disabled (`hya-scout` denies
    // `apply_patch`, `task`, and `archive`, none of which registers here).
    binding.agent_resource_policy("hya-scout").unwrap();
    binding.agent_resource_policy("denies-first-party").unwrap();
    // A tool of an installed bundle that is disabled.
    binding.agent_resource_policy("denies-installed").unwrap();
    // A name no known bundle declares.
    let err = binding
        .agent_resource_policy("denies-unknown")
        .err()
        .unwrap();
    assert!(
        matches!(&err, BundleError::UnknownResourceReference { reference, .. } if reference == "harness:tool/never_installed"),
        "{err:?}"
    );

    // Uninstalling the disabled bundle forgets its tools on the next refresh.
    registry.uninstall("acme/linter").await.unwrap();
    RuntimeCatalogRefresh::refresh_if_changed(&refresh, &runtime)
        .await
        .unwrap();
    let err = runtime
        .bind_turn(&workdir)
        .unwrap()
        .agent_resource_policy("denies-installed")
        .err()
        .unwrap();
    assert!(
        matches!(&err, BundleError::UnknownResourceReference { reference, .. } if reference == "harness:tool/acme_lint"),
        "{err:?}"
    );
    let _ = std::fs::remove_dir_all(&workdir);
    let _ = std::fs::remove_file(&registry_path);
}
