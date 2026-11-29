//! `hya bundle list` / `ListBundles`: a first-party bundle that is both a
//! trusted preset and a runtime catalog bundle is listed once.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;

use hya_bundle::BuiltinBundleSelection;

#[tokio::test]
async fn each_first_party_bundle_is_listed_once() {
    let data_home = std::env::temp_dir().join(format!(
        "hya-bundle-listing-{}",
        hya_proto::SessionId::new()
    ));
    // SAFETY: the only test in this binary; no other thread reads the environment.
    unsafe { std::env::set_var("XDG_DATA_HOME", &data_home) };

    let rows = hya_bundle_tooling::admin::listings_for(None, &BuiltinBundleSelection::full())
        .await
        .unwrap();
    let mut counts = BTreeMap::<&str, usize>::new();
    for row in &rows {
        *counts.entry(row.id.as_str()).or_default() += 1;
    }
    let repeated: Vec<_> = counts.iter().filter(|(_, count)| **count > 1).collect();
    assert!(repeated.is_empty(), "listed more than once: {repeated:?}");
    for id in ["hya/hashline", "hya/coding-extras", "hya/core-agents"] {
        assert_eq!(counts.get(id), Some(&1), "{id} in {counts:?}");
    }
}
