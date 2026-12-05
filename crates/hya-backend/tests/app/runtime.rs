//! Runtime construction through the public application API.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use hya_backend::app::{OfflineNotice, builtin_agent_catalog};
use std::path::PathBuf;

#[test]
fn core_catalog_starts_with_the_bare_agent() {
    let catalog = builtin_agent_catalog().expect("core agent catalog");
    assert!(catalog.bundles().bundles().is_empty());
    assert_eq!(
        catalog.default_agent_id(),
        hya_backend::engine::BARE_AGENT_ID
    );
}

#[test]
fn offline_notice_names_path_offline_mode_and_the_fix() {
    let notice = OfflineNotice {
        config_path: PathBuf::from("/home/u/.config/hya/config.toml"),
    };
    let text = notice.render();
    // (a) where the missing config is expected,
    assert!(text.contains("/home/u/.config/hya/config.toml"));
    // (b) that we are in offline/echo mode,
    assert!(text.contains("OFFLINE"));
    assert!(text.contains("echoes"));
    // (c) how to fix it.
    assert!(text.contains("hya auth login"));
    assert!(text.contains("docs/configuration.md"));
}
