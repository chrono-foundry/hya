//! Deterministic source SDK for matching a released native ABI.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};
use flate2::{Compression, GzBuilder};
use hya_version::TARGET;
use toml::{Table, Value};

const V3_CRATES: &[&str] = &["hya-bundle-sdk", "hya-native-v3-wire"];

pub(crate) fn run(args: Vec<String>) -> Result<()> {
    let [flag, out] = args.as_slice() else {
        bail!("usage: cargo run -p xtask -- package-abi-v3-sdk --out <dir>");
    };
    ensure!(flag == "--out", "expected --out <dir>");
    package(&crate::root(), Path::new(out))?;
    Ok(())
}

pub(crate) fn package(root: &Path, out: &Path) -> Result<PathBuf> {
    let primary = "hya-bundle-sdk";
    let mut sdk_version = String::new();
    let staging = tempfile::tempdir()?;
    let sdk = staging.path();
    let mut deps = BTreeSet::new();
    for &name in V3_CRATES {
        let rel = Path::new("crates").join(name);
        let (src, dst) = (root.join(&rel), sdk.join(&rel));
        fs::create_dir_all(&dst)?;
        let mut table: Table = toml::from_str(&fs::read_to_string(src.join("Cargo.toml"))?)?;
        table.remove("dev-dependencies");
        if name == primary {
            sdk_version = table["package"]["version"]
                .as_str()
                .context("missing Rust SDK version")?
                .to_owned();
        }
        for section in ["dependencies", "build-dependencies"] {
            if let Some(entries) = table.get(section).and_then(Value::as_table) {
                deps.extend(entries.keys().cloned());
            }
        }
        fs::write(dst.join("Cargo.toml"), toml::to_string(&table)?)?;
        for dir in ["src", "examples", "include"] {
            if src.join(dir).is_dir() {
                copy_tree(&src.join(dir), &dst.join(dir))?;
            }
        }
        if src.join("build.rs").is_file() {
            fs::copy(src.join("build.rs"), dst.join("build.rs"))?;
        }
    }

    let mut manifest: Table = toml::from_str(&fs::read_to_string(root.join("Cargo.toml"))?)?;
    manifest.retain(|k, _| k == "workspace");
    let ws = manifest
        .get_mut("workspace")
        .and_then(Value::as_table_mut)
        .context("workspace table is missing")?;
    ws.insert(
        "members".into(),
        Value::Array(
            V3_CRATES
                .iter()
                .map(|n| Value::String(format!("crates/{n}")))
                .collect(),
        ),
    );
    ws.remove("exclude");
    ws.insert(
        "default-members".into(),
        Value::Array(vec![Value::String(format!("crates/{primary}"))]),
    );
    ws.get_mut("dependencies")
        .and_then(Value::as_table_mut)
        .context("workspace dependencies are missing")?
        .retain(|k, _| k == primary || deps.contains(k));
    fs::write(sdk.join("Cargo.toml"), toml::to_string(&manifest)?)?;
    fs::copy(
        root.join("rust-toolchain.toml"),
        sdk.join("rust-toolchain.toml"),
    )?;
    fs::copy(root.join("Cargo.lock"), sdk.join("Cargo.lock"))?;

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .env("CARGO_TERM_COLOR", "never")
        .args([
            "tree",
            "--color",
            "never",
            "--offline",
            "--target",
            TARGET,
            "-p",
            primary,
        ])
        .current_dir(sdk)
        .output()?;
    ensure!(
        output.status.success(),
        "resolve the ABI SDK lockfile: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::rename(sdk.join("Cargo.lock"), sdk.join("Cargo.lock.abi"))?;

    let mut json = serde_json::to_vec_pretty(
        &serde_json::json!({"abi_major": 3, "sdk_version": sdk_version, "target": TARGET}),
    )?;
    json.push(b'\n');
    fs::write(sdk.join("abi-manifest.json"), &json)?;
    fs::create_dir_all(out)?;
    let archive = tempfile::NamedTempFile::new_in(out)?;
    let mut tar =
        tar::Builder::new(GzBuilder::new().write(archive.reopen()?, Compression::default()));
    append_tree(&mut tar, sdk, Path::new(""))?;
    tar.into_inner()?.finish()?;
    let archive_path = out.join(format!("hya-abi-v3-sdk-{sdk_version}-{TARGET}.tar.gz"));
    archive.persist(&archive_path)?;
    Ok(archive_path)
}

fn sorted_entries(path: &Path) -> Result<Vec<PathBuf>> {
    let mut entries: Vec<_> = fs::read_dir(path)?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    entries.sort();
    Ok(entries)
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    if src.is_dir() {
        fs::create_dir(dst)?;
        for p in sorted_entries(src)? {
            copy_tree(&p, &dst.join(p.file_name().context("missing name")?))?;
        }
    } else {
        fs::copy(src, dst)?;
    }
    Ok(())
}

pub(crate) fn append_tree(
    tar: &mut tar::Builder<impl std::io::Write>,
    root: &Path,
    rel: &Path,
) -> Result<()> {
    for p in sorted_entries(&root.join(rel))? {
        let entry = p.strip_prefix(root)?;
        if p.is_dir() {
            append_tree(tar, root, entry)?;
        } else {
            let file = File::open(&p)?;
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o644);
            h.set_size(file.metadata()?.len());
            tar.append_data(&mut h, entry, file)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v3_sdk_contains_only_the_two_v3_crates() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let archive = package(&crate::root(), scratch.path())?;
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
}
