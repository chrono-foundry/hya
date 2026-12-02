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

const CRATES: [&str; 4] = ["hya-proto", "hya-provider", "hya-runtime-abi", "hya-tool"];

pub(crate) fn run(args: Vec<String>) -> Result<()> {
    let [flag, out] = args.as_slice() else {
        bail!("usage: cargo run -p xtask -- package-abi-sdk --out <dir>");
    };
    ensure!(flag == "--out", "expected --out <dir>");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    package(&root, Path::new(out))?;
    Ok(())
}

fn package(root: &Path, out: &Path) -> Result<PathBuf> {
    let staging = tempfile::tempdir().context("create SDK staging directory")?;
    let sdk = staging.path();
    let mut dependencies = BTreeSet::new();
    for name in CRATES {
        let path = Path::new("crates").join(name);
        let source = root.join(&path);
        let destination = sdk.join(&path);
        fs::create_dir_all(&destination)?;
        let manifest = fs::read_to_string(source.join("Cargo.toml"))?;
        let mut table: Table = toml::from_str(&manifest)?;
        table.remove("dev-dependencies");
        for section in ["dependencies", "build-dependencies"] {
            if let Some(entries) = table.get(section).and_then(Value::as_table) {
                dependencies.extend(entries.keys().cloned());
            }
        }
        fs::write(destination.join("Cargo.toml"), toml::to_string(&table)?)?;
        copy_tree(&source.join("src"), &destination.join("src"))?;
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
            CRATES
                .iter()
                .map(|name| Value::String(format!("crates/{name}")))
                .collect(),
        ),
    );
    workspace.remove("exclude");
    workspace.insert(
        "default-members".into(),
        Value::Array(vec![Value::String("crates/hya-runtime-abi".into())]),
    );
    let workspace_deps = workspace
        .get_mut("dependencies")
        .and_then(Value::as_table_mut)
        .context("workspace dependencies are missing")?;
    workspace_deps.retain(|name, _| name == "hya-runtime-abi" || dependencies.contains(name));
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
            "hya-runtime-abi",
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

    let id = abi_id_v2();
    let mut json = serde_json::to_vec_pretty(&serde_json::json!({
        "abi_version": ABI_VERSION_V2,
        "abi_semver": ABI_SEMVER,
        "abi_contract_digest": abi_contract_digest_v2_hex(),
        "target": TARGET_TRIPLE,
        "rustc": RUSTC_VERSION,
        "abi_digest": abi_digest_v2_hex(),
        "abi_id": id,
    }))?;
    json.push(b'\n');
    fs::write(sdk.join("abi-manifest.json"), &json)?;
    fs::create_dir_all(out)?;
    let name = format!("hya-abi-sdk-{id}.tar.gz");
    let archive = tempfile::NamedTempFile::new_in(out)?;
    let encoder = GzBuilder::new().write(archive.reopen()?, Compression::default());
    let mut tar = tar::Builder::new(encoder);
    append_tree(&mut tar, sdk, Path::new(""))?;
    tar.into_inner()?.finish()?;
    let archive_path = out.join(name);
    archive.persist(&archive_path)?;
    fs::write(out.join("abi-manifest.json"), json)?;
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
    fn sdk_is_deterministic_and_matches_manifest() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let first = tempfile::tempdir()?;
        let second = tempfile::tempdir()?;
        let a = package(&root, first.path())?;
        let b = package(&root, second.path())?;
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
