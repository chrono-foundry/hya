//! Repository rules that used to live as prose in `AGENTS.md`, checked by
//! `cargo test -p xtask repo_rules`. Each test names the rule it enforces.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> String {
    std::fs::read_to_string(root().join(path)).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

fn toml_file(path: &str) -> toml::Table {
    toml::from_str(&read(path)).unwrap_or_else(|e| panic!("parse {path}: {e}"))
}

fn tracked_files() -> Vec<String> {
    let out = Command::new("git")
        .arg("ls-files")
        .current_dir(root())
        .output()
        .unwrap();
    assert!(out.status.success(), "git ls-files failed");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn get<'a>(table: &'a toml::Table, dotted: &str) -> Option<&'a toml::Value> {
    let mut parts = dotted.split('.');
    let mut value = table.get(parts.next()?)?;
    for part in parts {
        value = value.as_table()?.get(part.trim_matches('"'))?;
    }
    Some(value)
}

/// Shared foundation crates add no compile-time features, so `build-core`,
/// bundle fixtures and `xtask` share one `.rlib` hash per crate.
#[test]
fn foundation_crates_have_no_feature_splits() {
    let allowed: &[(&str, &[&str])] = &[
        ("hya-proto", &[]),
        ("hya-store", &[]),
        ("hya-bundle", &[]),
        ("hya-tool", &[]),
        ("hya-provider", &["default", "http-client"]),
    ];
    for (krate, expected) in allowed {
        let manifest = toml_file(&format!("crates/{krate}/Cargo.toml"));
        let features: BTreeSet<&str> = manifest
            .get("features")
            .and_then(toml::Value::as_table)
            .map(|t| t.keys().map(String::as_str).collect())
            .unwrap_or_default();
        let expected: BTreeSet<&str> = expected.iter().copied().collect();
        assert_eq!(
            features, expected,
            "{krate}: put test doubles in a dev-only support crate and gate bench hooks at runtime"
        );
    }
}

/// `[profile.dev]` stays slim; full DWARF is opt-in through `dev-full`.
#[test]
fn dev_profile_stays_slim() {
    let cargo = toml_file("Cargo.toml");
    let expect = [
        ("profile.dev.debug", toml::Value::from("line-tables-only")),
        ("profile.dev.split-debuginfo", toml::Value::from("unpacked")),
        ("profile.dev.package.\"*\".debug", toml::Value::from(0)),
        ("profile.dev.build-override.debug", toml::Value::from(0)),
        ("profile.dev-full.debug", toml::Value::from(2)),
    ];
    for (key, value) in expect {
        assert_eq!(get(&cargo, key), Some(&value), "Cargo.toml {key}");
    }
}

/// Every crate inherits the workspace lints (`missing_docs`, `unwrap_used`,
/// `expect_used` deny).
#[test]
fn every_crate_uses_workspace_lints() {
    for file in tracked_files() {
        if !(file.starts_with("crates/") && file.ends_with("/Cargo.toml"))
            || file.contains("/tests/fixtures/")
        {
            continue;
        }
        let manifest = toml_file(&file);
        assert_eq!(
            get(&manifest, "lints.workspace"),
            Some(&toml::Value::from(true)),
            "{file}: add `[lints] workspace = true`"
        );
    }
}

/// Integration tests live in one `tests/it/main.rs` binary per crate. A
/// separate test binary is allowed only when it needs process isolation.
#[test]
fn integration_tests_are_consolidated() {
    // Existing separate binaries (process-global state, fault injection, or a
    // published-contract check); add here only with the same justification.
    let isolated: BTreeSet<&str> = [
        "crates/hya-app/tests/bundle_registry_fault_injection.rs",
        "crates/hya-app/tests/counters/main.rs",
        "crates/hya-backend/tests/update_abi.rs",
        "crates/hya-bundle-sdk/tests/contract.rs",
        "crates/hya-bundle-trust/tests/verification.rs",
        "crates/hya-bundle/tests/prepared_only_runtime.rs",
        "crates/hya-core/tests/perf_request.rs",
        "crates/hya-engine/tests/http_retry_body.rs",
        "crates/hya-migration/tests/integration.rs",
        "crates/hya-native-v3-wire/tests/abi_v3_prototype.rs",
        "crates/hya-native-v3-wire/tests/protojson.rs",
        "crates/hya-server/tests/v2_no_process_cwd.rs",
        "crates/hya-store/tests/fault_injection.rs",
        "crates/hya-tool-loader/tests/v3_conformance.rs",
    ]
    .into();
    let found: BTreeSet<String> = tracked_files()
        .into_iter()
        .filter(|f| {
            let parts: Vec<&str> = f.split('/').collect();
            match parts.as_slice() {
                ["crates", _, "tests", file] => file.ends_with(".rs"),
                ["crates", _, "tests", dir, "main.rs"] => *dir != "it",
                _ => false,
            }
        })
        .collect();
    let extra: Vec<&String> = found
        .iter()
        .filter(|f| !isolated.contains(f.as_str()))
        .collect();
    assert!(
        extra.is_empty(),
        "move into tests/it/ as a module: {extra:?}"
    );
}

/// The Bun/OpenTUI TUI is the only interactive frontend, and Bun the only
/// JavaScript package manager outside the docs site.
#[test]
fn single_frontend_and_js_toolchain() {
    let lock = read("Cargo.lock");
    for banned in ["ratatui", "crossterm", "termion", "cursive"] {
        assert!(
            !lock.contains(&format!("name = \"{banned}\"")),
            "{banned}: the TUI lives in packages/hya-tui"
        );
    }
    for file in tracked_files() {
        let name = file.rsplit('/').next().unwrap();
        let foreign = matches!(name, "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml");
        assert!(
            !foreign || file.starts_with("docs/site/"),
            "{file}: use bun"
        );
    }
}

/// TUI checks assert on the terminal buffer, never on pixels.
#[test]
fn no_pixel_baselines() {
    for file in tracked_files() {
        if !file.starts_with("packages/") {
            continue;
        }
        assert!(
            !file.ends_with(".png"),
            "{file}: do not commit screenshots; assert on the buffer"
        );
        if file.ends_with(".ts") || file.ends_with(".tsx") {
            assert!(
                !read(&file).contains("toHaveScreenshot"),
                "{file}: assert on the buffer, not pixels"
            );
        }
    }
}
