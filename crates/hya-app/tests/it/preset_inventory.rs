//! Trusted first-party presets are visible without becoming installable bundles.

#![allow(clippy::expect_used)]

use sha2::{Digest, Sha256};

#[test]
fn builtin_skill_catalog_comes_from_prepared_core_skills_bundle() {
    hya_bundle_prepare::install_source_preparer();
    let bytes = hya_engine::skill_catalog::core_skills_preset_bytes();
    let digest = format!("{:x}", Sha256::digest(bytes));
    let catalog = hya_bundle::PreparedCatalog::decode(bytes, &digest).expect("core Skill catalog");
    let bundle = &catalog.bundles()[0];
    let builtins = hya_engine::skill_catalog::builtin_skills();
    assert_eq!(bundle.identity().id, "hya/core-skills");
    assert_eq!(bundle.skills().len(), builtins.len());
    for (resource, builtin) in bundle.skills().iter().zip(builtins) {
        let parsed =
            hya_engine::skill_catalog::parse_skill(&resource.content).expect("valid bundled Skill");
        assert_eq!(resource.local_id, builtin.name);
        assert_eq!(parsed.name, builtin.name);
        assert_eq!(parsed.description, builtin.description);
        assert_eq!(parsed.content, builtin.content);
        assert!(builtin.path.to_string_lossy().contains("hya/core-skills"));
    }
}

#[test]
fn inventory_lists_the_enabled_presets_generically() {
    hya_bundle_prepare::install_source_preparer();
    let inventory = hya_app::trusted_preset_inventory().expect("trusted preset inventory");
    // `hya/goal`, `hya/loop`, `hya/workflow`, `hya/plan`,
    // `hya/basic-tui-components`, and `hya/workspace-files` are not presets:
    // an installed bundle may override them.
    assert_eq!(
        inventory
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        [
            "hya/hashline",
            "hya/coding-extras",
            "hya/multi-agent",
            "hya/network",
            "hya/core-skills",
            "hya/core-commands",
            "hya/core-agents",
            "hya/agent-channels",
            "hya/compaction",
            "hya/session-title",
            "hya/provider-anthropic",
            "hya/provider-google",
            "hya/provider-openai",
            "hya/provider-grok",
            "hya/direct-shell",
        ]
    );
    let preset = |id: &str| {
        inventory
            .iter()
            .find(|item| item.id == id)
            .expect("listed preset")
    };
    // Resource ids are every declared resource and asset local id, sorted.
    assert_eq!(
        preset("hya/agent-channels").resource_ids,
        [
            "list_channel",
            "parent-dm-default",
            "send",
            "tui-main",
            "tui-renderers",
            "tui-status",
            "unit-default",
        ]
    );
    assert_eq!(
        preset("hya/core-commands").resource_ids,
        ["commands", "init", "review"]
    );
    assert_eq!(
        preset("hya/core-skills").resource_ids,
        ["agent-bundle-authoring", "secure-self-update"]
    );
    assert!(
        preset("hya/core-agents")
            .agent_ids
            .contains(&"hya-main".to_string())
    );
    for preset in inventory {
        assert_eq!(preset.kind, "Bundle");
        assert!(preset.immutable);
        assert!(!preset.installable);
        assert_eq!(preset.digest.len(), 64);
        assert_eq!(preset.version, hya_version::BACKEND_VERSION);
        assert!(preset.resource_ids.is_sorted(), "{}", preset.id);
        assert!(
            preset
                .resource_ids
                .windows(2)
                .all(|pair| pair[0] != pair[1]),
            "{}",
            preset.id
        );
    }

    // `hya/core-agents` reaches the roster through the bundle catalog like any
    // agent bundle: its declared default agent is the catalog's default.
    let public = hya_app::builtin_agent_catalog().expect("public catalog");
    assert!(
        public
            .bundles()
            .bundles()
            .iter()
            .any(|bundle| bundle.identity().id == "hya/core-agents")
    );
    assert_eq!(public.default_agent_id(), "hya-main");

    // Bare profile omits all built-in presets cleanly; selective enable/disable filters without panicking.
    let bare = hya_app::trusted_preset_inventory_for(&hya_bundle::BuiltinBundleSelection::bare())
        .expect("bare inventory");
    assert!(bare.is_empty());

    let selective = hya_app::trusted_preset_inventory_for(&hya_bundle::BuiltinBundleSelection {
        enable: vec![
            "hya/coding-extras".to_string(),
            "hya/core-skills".to_string(),
            "hya/unknown-preset".to_string(),
        ],
        disable: vec!["hya/core-skills".to_string()],
        ..hya_bundle::BuiltinBundleSelection::bare()
    })
    .expect("selective inventory");
    assert_eq!(
        selective
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["hya/coding-extras"]
    );
}
