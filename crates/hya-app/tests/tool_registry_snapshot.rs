//! Pins the composed built-in tool registry (names, origins, permissions,
//! aliases, view flags, prompt lines, protected names, and the
//! file-operations rule) for the full, bare, and full-without-hashline
//! selections against `snapshots/tool_registry.json`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;

use hya_bundle::BuiltinBundleSelection;
use serde_json::{Value, json};

fn describe(selection: &BuiltinBundleSelection) -> Value {
    hya_bundle_prepare::install_source_preparer();
    let registry = hya_app::compose_builtin_tool_registry(selection).unwrap();
    let snapshot = registry.snapshot();
    // Only the builder's schemas list advertised (public) aliases.
    let advertised = registry
        .schemas()
        .into_iter()
        .map(|schema| schema.name.as_str().to_string())
        .collect::<std::collections::BTreeSet<_>>();
    let mut tools = BTreeMap::new();
    for (name, resolved) in snapshot.canonical_tools() {
        let aliases = snapshot
            .aliases_for_canonical(&name)
            .into_iter()
            .map(|alias| {
                let visibility = if advertised.contains(&alias) {
                    "public"
                } else {
                    "hidden"
                };
                json!({ "name": alias, "visibility": visibility })
            })
            .collect::<Vec<_>>();
        tools.insert(
            name.clone(),
            json!({
                "origin": registry.builtin_bundle_origin(&name),
                "permission": format!("{:?}", resolved.permission),
                "aliases": aliases,
                "view": format!("{:?}", snapshot.view_flags(&name)),
                "prompt": snapshot.prompt_line(&name),
                "protected": snapshot.is_protected(&name),
            }),
        );
    }
    let offered = tools.keys().cloned().collect::<Vec<_>>();
    json!({
        "tools": tools,
        "file_operations_rule": snapshot.file_operations_rule(|tool| offered.iter().any(|name| name == tool)),
    })
}

#[test]
fn composed_tool_registries_match_the_golden() {
    let mut without_hashline = BuiltinBundleSelection::full();
    without_hashline.disable = vec!["hya/hashline".to_string()];
    let actual = json!({
        "full": describe(&BuiltinBundleSelection::full()),
        "bare": describe(&BuiltinBundleSelection::bare()),
        "full_without_hashline": describe(&without_hashline),
    });
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/tool_registry.json");
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(
        actual == golden,
        "{} differs; actual:\n{}",
        path.display(),
        serde_json::to_string_pretty(&actual).unwrap()
    );
}
