//! Repository rules checked by `cargo test -p xtask repo_rules`.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::process::Command;

fn read(path: &str) -> String {
    std::fs::read_to_string(crate::root().join(path)).unwrap()
}
fn toml_file(path: &str) -> toml::Table {
    toml::from_str(&read(path)).unwrap()
}

fn tracked_files() -> Vec<String> {
    let out = Command::new("git")
        .arg("ls-files")
        .current_dir(crate::root())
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
    let mut val = table.get(parts.next()?)?;
    for part in parts {
        val = val.as_table()?.get(part.trim_matches('"'))?;
    }
    Some(val)
}

#[test]
fn foundation_crates_have_no_feature_splits() {
    let m = toml_file("crates/hya-backend/Cargo.toml");
    assert!(
        m.get("features")
            .and_then(toml::Value::as_table)
            .is_none_or(toml::Table::is_empty),
        "hya-backend must not split features"
    );
}

#[test]
fn dev_profile_and_workspace_lints_stay_strict() {
    let cargo = toml_file("Cargo.toml");
    for (k, v) in [
        ("profile.dev.debug", toml::Value::from("line-tables-only")),
        ("profile.dev.codegen-units", toml::Value::from(32)),
        ("profile.dev.package.\"*\".debug", toml::Value::from(0)),
        ("profile.dev.build-override.debug", toml::Value::from(0)),
        ("profile.dev-full.debug", toml::Value::from(2)),
        (
            "profile.dev-full.split-debuginfo",
            toml::Value::from("unpacked"),
        ),
    ] {
        assert_eq!(get(&cargo, k), Some(&v), "Cargo.toml {k}");
    }
    for f in tracked_files().into_iter().filter(|f| {
        f.starts_with("crates/") && f.ends_with("/Cargo.toml") && !f.contains("/tests/fixtures/")
    }) {
        assert_eq!(
            get(&toml_file(&f), "lints.workspace"),
            Some(&toml::Value::from(true)),
            "{f}: add `[lints] workspace = true`"
        );
    }
}

#[test]
fn integration_tests_are_consolidated() {
    let isolated: BTreeSet<&str> = [
        "crates/hya-backend/tests/app/main.rs",
        "crates/hya-backend/tests/bundle_registry_fault_injection.rs",
        "crates/hya-backend/tests/bundle_trust_verification.rs",
        "crates/hya-backend/tests/fault_injection.rs",
        "crates/hya-backend/tests/http_retry_body.rs",
        "crates/hya-backend/tests/update_abi.rs",
        "crates/hya-backend/tests/v2_no_process_cwd.rs",
        "crates/hya-backend/tests/v3_conformance.rs",
        "crates/hya-bundle-sdk/tests/contract.rs",
        "crates/hya-native-v3-wire/tests/protojson.rs",
    ]
    .into();
    let extra: Vec<_> = tracked_files()
        .into_iter()
        .filter(|f| {
            let p: Vec<_> = f.split('/').collect();
            matches!(p.as_slice(), ["crates", _, "tests", file] if file.ends_with(".rs"))
                || matches!(p.as_slice(), ["crates", _, "tests", dir, "main.rs"] if *dir != "it")
        })
        .filter(|f| !isolated.contains(f.as_str()))
        .collect();
    assert!(
        extra.is_empty(),
        "move into tests/it/ as a module: {extra:?}"
    );
}

#[test]
fn single_frontend_js_toolchain_and_no_pixel_baselines() {
    let lock = read("Cargo.lock");
    for banned in ["ratatui", "crossterm", "termion", "cursive"] {
        assert!(
            !lock.contains(&format!("name = \"{banned}\"")),
            "{banned}: TUI lives in packages/hya-tui"
        );
    }
    for f in tracked_files() {
        let name = f.rsplit('/').next().unwrap();
        assert!(
            !matches!(name, "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml")
                || f.starts_with("docs/site/"),
            "{f}: use bun"
        );
        if f.starts_with("packages/") {
            assert!(!f.ends_with(".png"), "{f}: do not commit screenshots");
            if f.ends_with(".ts") || f.ends_with(".tsx") {
                assert!(
                    !read(&f).contains("toHaveScreenshot"),
                    "{f}: assert on buffer, not pixels"
                );
            }
        }
    }
}
