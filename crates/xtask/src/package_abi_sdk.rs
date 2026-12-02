//! Deterministic source SDK for matching a released native ABI.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};
use flate2::{Compression, GzBuilder};
use hya_runtime_abi::{
    ABI_SEMVER, ABI_VERSION_V2, RUSTC_VERSION, TARGET_TRIPLE, abi_contract_digest_v2_hex,
    abi_digest_v2_hex, abi_id_v2,
};
use toml::{Table, Value};

const V3_CRATES: &[&str] = &["hya-bundle-sdk", "hya-native-v3-wire"];
const CRATES: [&str; 4] = ["hya-proto", "hya-provider", "hya-runtime-abi", "hya-tool"];

pub(crate) fn run(args: Vec<String>) -> Result<()> {
    run_for(args, false)
}

pub(crate) fn run_v3(args: Vec<String>) -> Result<()> {
    run_for(args, true)
}

fn run_for(args: Vec<String>, v3: bool) -> Result<()> {
    let [flag, out] = args.as_slice() else {
        bail!(
            "usage: cargo run -p xtask -- package-abi-{}sdk --out <dir>",
            if v3 { "v3-" } else { "" }
        );
    };
    ensure!(flag == "--out", "expected --out <dir>");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    package(&root, Path::new(out), v3)?;
    Ok(())
}

pub(crate) fn package(root: &Path, out: &Path, v3: bool) -> Result<PathBuf> {
    let (crates, primary) = if v3 {
        (V3_CRATES, "hya-bundle-sdk")
    } else {
        (CRATES.as_slice(), "hya-runtime-abi")
    };
    let mut sdk_version = String::new();
    let staging = tempfile::tempdir().context("create SDK staging directory")?;
    let sdk = staging.path();
    let mut dependencies = BTreeSet::new();
    for &name in crates {
        let path = Path::new("crates").join(name);
        let source = root.join(&path);
        let destination = sdk.join(&path);
        fs::create_dir_all(&destination)?;
        let manifest = fs::read_to_string(source.join("Cargo.toml"))?;
        let mut table: Table = toml::from_str(&manifest)?;
        table.remove("dev-dependencies");
        if v3 && name == primary {
            sdk_version = table["package"]["version"]
                .as_str()
                .context("missing Rust SDK version")?
                .to_owned();
        }
        for section in ["dependencies", "build-dependencies"] {
            if let Some(entries) = table.get(section).and_then(Value::as_table) {
                dependencies.extend(entries.keys().cloned());
            }
        }
        fs::write(destination.join("Cargo.toml"), toml::to_string(&table)?)?;
        copy_tree(&source.join("src"), &destination.join("src"))?;
        if v3 && source.join("examples").is_dir() {
            copy_tree(&source.join("examples"), &destination.join("examples"))?;
        }
        if v3 && source.join("include").is_dir() {
            copy_tree(&source.join("include"), &destination.join("include"))?;
        }
        if source.join("build.rs").is_file() {
            fs::copy(source.join("build.rs"), destination.join("build.rs"))?;
        }
    }

    let mut manifest: Table = toml::from_str(&fs::read_to_string(root.join("Cargo.toml"))?)?;
    manifest.retain(|name, _| name == "workspace");
    let workspace = manifest
        .get_mut("workspace")
        .and_then(Value::as_table_mut)
        .context("workspace table is missing")?;
    workspace.insert(
        "members".into(),
        Value::Array(
            crates
                .iter()
                .map(|name| Value::String(format!("crates/{name}")))
                .collect(),
        ),
    );
    workspace.remove("exclude");
    workspace.insert(
        "default-members".into(),
        Value::Array(vec![Value::String(format!("crates/{primary}"))]),
    );
    let workspace_deps = workspace
        .get_mut("dependencies")
        .and_then(Value::as_table_mut)
        .context("workspace dependencies are missing")?;
    workspace_deps.retain(|name, _| name == primary || dependencies.contains(name));
    fs::write(sdk.join("Cargo.toml"), toml::to_string(&manifest)?)?;
    fs::copy(
        root.join("rust-toolchain.toml"),
        sdk.join("rust-toolchain.toml"),
    )?;

    // Seed Cargo with the release's exact resolution and let it prune unrelated packages.
    fs::copy(root.join("Cargo.lock"), sdk.join("Cargo.lock"))?;
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| std::ffi::OsString::from("cargo"));
    let output = Command::new(cargo)
        .env("CARGO_TERM_COLOR", "never")
        .args([
            "tree",
            "--color",
            "never",
            "--offline",
            "--target",
            TARGET_TRIPLE,
            "-p",
            primary,
        ])
        .current_dir(sdk)
        .output()
        .context("resolve the ABI SDK lockfile")?;
    ensure!(
        output.status.success(),
        "resolve the ABI SDK lockfile: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::rename(sdk.join("Cargo.lock"), sdk.join("Cargo.lock.abi"))?;

    let (name, info) = if v3 {
        (
            format!("hya-abi-v3-sdk-{sdk_version}-{TARGET_TRIPLE}.tar.gz"),
            serde_json::json!({
                "abi_major": 3,
                "sdk_version": sdk_version,
                "target": TARGET_TRIPLE,
            }),
        )
    } else {
        let id = abi_id_v2();
        (
            format!("hya-abi-sdk-{id}.tar.gz"),
            serde_json::json!({
                "abi_version": ABI_VERSION_V2,
                "abi_semver": ABI_SEMVER,
                "abi_contract_digest": abi_contract_digest_v2_hex(),
                "target": TARGET_TRIPLE,
                "rustc": RUSTC_VERSION,
                "abi_digest": abi_digest_v2_hex(),
                "abi_id": id,
            }),
        )
    };
    let mut json = serde_json::to_vec_pretty(&info)?;
    json.push(b'\n');
    fs::write(sdk.join("abi-manifest.json"), &json)?;
    fs::create_dir_all(out)?;
    let archive = tempfile::NamedTempFile::new_in(out)?;
    let encoder = GzBuilder::new().write(archive.reopen()?, Compression::default());
    let mut tar = tar::Builder::new(encoder);
    append_tree(&mut tar, sdk, Path::new(""))?;
    tar.into_inner()?.finish()?;
    let archive_path = out.join(name);
    archive.persist(&archive_path)?;
    if !v3 {
        fs::write(out.join("abi-manifest.json"), json)?;
    }
    Ok(archive_path)
}

fn sorted_entries(path: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = fs::read_dir(path)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort();
    Ok(entries)
}

fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    if source.is_dir() {
        fs::create_dir(destination)?;
        for path in sorted_entries(source)? {
            let name = path.file_name().context("missing SDK entry name")?;
            copy_tree(&path, &destination.join(name))?;
        }
    } else {
        fs::copy(source, destination)?;
    }
    Ok(())
}

pub(crate) fn append_tree(
    tar: &mut tar::Builder<impl std::io::Write>,
    root: &Path,
    relative: &Path,
) -> Result<()> {
    for path in sorted_entries(&root.join(relative))? {
        let entry = path.strip_prefix(root)?;
        if path.is_dir() {
            append_tree(tar, root, entry)?;
        } else {
            let file = File::open(&path)?;
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(file.metadata()?.len());
            tar.append_data(&mut header, entry, file)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v3_sdk_contains_only_the_two_v3_crates() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let scratch = tempfile::tempdir()?;
        let archive = package(&root, scratch.path(), true)?;
        let sdk = tempfile::tempdir()?;
        tar::Archive::new(flate2::read::GzDecoder::new(File::open(archive)?)).unpack(sdk.path())?;
        let info: serde_json::Value =
            serde_json::from_slice(&fs::read(sdk.path().join("abi-manifest.json"))?)?;
        assert_eq!(info["abi_major"], 3);
        assert_eq!(sorted_entries(&sdk.path().join("crates"))?.len(), 2);
        for name in V3_CRATES {
            assert!(
                sdk.path()
                    .join("crates")
                    .join(name)
                    .join("Cargo.toml")
                    .is_file()
            );
        }
        assert!(sdk.path().join("Cargo.lock.abi").is_file());
        Ok(())
    }

    #[test]
    fn sdk_is_deterministic_and_matches_manifest() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let first = tempfile::tempdir()?;
        let second = tempfile::tempdir()?;
        let a = package(&root, first.path(), false)?;
        let b = package(&root, second.path(), false)?;
        assert_eq!(fs::read(&a)?, fs::read(b)?);
        let extracted = tempfile::tempdir()?;
        tar::Archive::new(flate2::read::GzDecoder::new(File::open(a)?)).unpack(extracted.path())?;
        let manifest = fs::read(first.path().join("abi-manifest.json"))?;
        assert_eq!(
            manifest,
            fs::read(extracted.path().join("abi-manifest.json"))?
        );
        let info: serde_json::Value = serde_json::from_slice(&manifest)?;
        assert!(
            info.get("hya_version").is_none(),
            "ABI SDK manifest must remain independent of hya_version"
        );
        assert_eq!(info["abi_semver"], ABI_SEMVER);
        assert_eq!(info["abi_contract_digest"], abi_contract_digest_v2_hex());
        assert_eq!(info["abi_id"], abi_id_v2());
        assert_eq!(info["abi_digest"], abi_digest_v2_hex());
        assert!(extracted.path().join("Cargo.lock.abi").is_file());
        let workspace: Table =
            toml::from_str(&fs::read_to_string(extracted.path().join("Cargo.toml"))?)?;
        assert_eq!(
            workspace["workspace"]["dependencies"]["hya-runtime-abi"]["path"].as_str(),
            Some("crates/hya-runtime-abi")
        );
        for name in CRATES {
            assert!(
                extracted
                    .path()
                    .join("crates")
                    .join(name)
                    .join("Cargo.toml")
                    .is_file()
            );
        }
        Ok(())
    }
}
