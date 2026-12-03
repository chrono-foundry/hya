//! Independent Native ABI contract lockfile (`abi-contract.lock`) and CI gate.
//!
//! Ensures `hya` host updates never silently drift the Native ABI v2 boundary:
//! any change to cross-boundary source contracts, ABI dependency versions or
//! features, or the pinned Rust toolchain requires bumping the independent ABI
//! version (`versions.toml` `abi_version` + `hya_runtime_abi::ABI_SEMVER`) and
//! refreshing `abi-contract.lock` via `cargo run -p xtask -- update-abi-lock`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result, bail, ensure};
use hya_runtime_abi::{
    ABI_CONTRACT_DEPENDENCIES, ABI_SEMVER, ABI_VERSION_V2, abi_contract_digest_v2_hex,
};
use serde::{Deserialize, Serialize};

pub(crate) const ABI_BOUNDARY_CRATES: [&str; 4] =
    ["hya-proto", "hya-provider", "hya-runtime-abi", "hya-tool"];

const LOCK_FILE: &str = "abi-contract.lock";
const LOCK_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AbiContractLock {
    schema_version: u32,
    abi_version: u32,
    abi_semver: String,
    rust_toolchain: String,
    abi_contract_digest: String,
    abi_dependencies: BTreeMap<String, String>,
}

pub(crate) fn run_check(args: Vec<String>) -> Result<()> {
    ensure!(args.is_empty(), "usage: cargo run -p xtask -- check-abi");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    check(&root)?;
    println!(
        "check-abi: ok — abi_semver {ABI_SEMVER}, contract {}",
        &abi_contract_digest_v2_hex()[..16]
    );
    Ok(())
}

pub(crate) fn run_update(args: Vec<String>) -> Result<()> {
    ensure!(
        args.is_empty(),
        "usage: cargo run -p xtask -- update-abi-lock"
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    validate_versions_and_manifests(&root)?;
    let lock = compute_current_lock(&root)?;
    let mut json = serde_json::to_vec_pretty(&lock)?;
    json.push(b'\n');
    fs::write(root.join(LOCK_FILE), json)?;
    println!(
        "update-abi-lock: wrote {LOCK_FILE} for abi_semver {} (contract {})",
        lock.abi_semver,
        &lock.abi_contract_digest[..16]
    );
    Ok(())
}

pub(crate) fn check(root: &Path) -> Result<()> {
    validate_versions_and_manifests(root)?;
    let expected = compute_current_lock(root)?;
    let lock_path = root.join(LOCK_FILE);
    let raw = fs::read_to_string(&lock_path).with_context(|| {
        format!(
            "read {} (run `cargo run -p xtask -- update-abi-lock` to generate it)",
            lock_path.display()
        )
    })?;
    let recorded: AbiContractLock =
        serde_json::from_str(&raw).with_context(|| format!("parse {}", lock_path.display()))?;
    ensure!(
        recorded.schema_version == LOCK_SCHEMA_VERSION,
        "{LOCK_FILE} schema_version is {}, expected {LOCK_SCHEMA_VERSION}",
        recorded.schema_version
    );
    if recorded != expected {
        let mut diffs = Vec::new();
        if recorded.abi_version != expected.abi_version {
            diffs.push(format!(
                "  abi_version: locked {}, current {}",
                recorded.abi_version, expected.abi_version
            ));
        }
        if recorded.abi_semver != expected.abi_semver {
            diffs.push(format!(
                "  abi_semver: locked {}, current {}",
                recorded.abi_semver, expected.abi_semver
            ));
        }
        if recorded.rust_toolchain != expected.rust_toolchain {
            diffs.push(format!(
                "  rust_toolchain: locked {}, current {}",
                recorded.rust_toolchain, expected.rust_toolchain
            ));
        }
        if recorded.abi_dependencies != expected.abi_dependencies {
            diffs.push(format!(
                "  abi_dependencies: locked {:?}, current {:?}",
                recorded.abi_dependencies, expected.abi_dependencies
            ));
        }
        if recorded.abi_contract_digest != expected.abi_contract_digest {
            diffs.push(format!(
                "  abi_contract_digest: locked {}, current {}",
                recorded.abi_contract_digest, expected.abi_contract_digest
            ));
        }
        bail!(
            "Native ABI contract drifted from {LOCK_FILE}:\n{}\n\
             If this change is unintentional, revert edits to the ABI boundary crates.\n\
             If this ABI change is intentional, bump `abi_version` in versions.toml and \
             `ABI_SEMVER` in crates/hya-runtime-abi/src/abi.rs, then run:\n  \
             cargo run -p xtask -- update-abi-lock",
            diffs.join("\n")
        );
    }
    Ok(())
}

pub(crate) fn validate_versions_and_manifests(root: &Path) -> Result<()> {
    let versions_raw = fs::read_to_string(root.join("versions.toml"))?;
    let versions: toml::Value = toml::from_str(&versions_raw).context("parse versions.toml")?;
    let abi_version = versions
        .get("abi_version")
        .and_then(toml::Value::as_str)
        .context("versions.toml `abi_version` is missing")?;
    ensure!(
        abi_version == hya_version::ABI_VERSION,
        "versions.toml abi_version `{abi_version}` disagrees with hya_version::ABI_VERSION `{}`",
        hya_version::ABI_VERSION
    );
    ensure!(
        abi_version == ABI_SEMVER,
        "versions.toml abi_version `{abi_version}` disagrees with hya_runtime_abi::ABI_SEMVER `{ABI_SEMVER}`"
    );
    ensure!(
        !abi_version.contains('+'),
        "versions.toml abi_version `{abi_version}` must not carry `+build` metadata"
    );
    let major = parse_semver_major(abi_version).with_context(|| {
        format!("versions.toml abi_version `{abi_version}` is not valid SemVer")
    })?;
    ensure!(
        major == u64::from(ABI_VERSION_V2),
        "versions.toml abi_version `{abi_version}` major version must equal ABI_VERSION_V2 ({ABI_VERSION_V2})"
    );

    bundle_sdk_version(root)?;
    for name in ABI_BOUNDARY_CRATES {
        let path = root.join("crates").join(name).join("Cargo.toml");
        let raw = fs::read_to_string(&path)?;
        let table: toml::Value = toml::from_str(&raw)?;
        let version = table["package"]["version"].as_str();
        let reference = table["package"]["metadata"]["hya"]["version-reference"].as_str();
        ensure!(
            version == Some("0.0.0"),
            "{} must use placeholder version 0.0.0",
            path.display()
        );
        ensure!(
            reference == Some("abi"),
            "{} must declare `[package.metadata.hya] version-reference = \"abi\"`",
            path.display()
        );
    }
    Ok(())
}

/// The Rust SDK owns its version independently of ABI v2 and host releases.
pub(crate) fn bundle_sdk_version(root: &Path) -> Result<String> {
    let path = root.join("crates/hya-bundle-sdk/Cargo.toml");
    let table: toml::Value = toml::from_str(&fs::read_to_string(&path)?)?;
    let package = &table["package"];
    ensure!(
        package["metadata"]["hya"]["version-reference"].as_str() == Some("bundle-sdk"),
        r#"{} must declare version-reference = "bundle-sdk""#,
        path.display()
    );
    let version = package["version"]
        .as_str()
        .context("missing Rust bundle SDK version")?;
    semver::Version::parse(version)?;
    Ok(version.to_owned())
}

fn parse_semver_major(version: &str) -> Result<u64> {
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    ensure!(parts.len() == 3, "expected major.minor.patch");
    for part in &parts {
        ensure!(
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()),
            "invalid numeric component `{part}`"
        );
        ensure!(
            part.len() == 1 || !part.starts_with('0'),
            "leading zero in `{part}`"
        );
    }
    if let Some(pre) = pre {
        ensure!(
            !pre.is_empty()
                && pre.split('.').all(|id| !id.is_empty()
                    && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
            "invalid prerelease `{pre}`"
        );
    }
    parts[0].parse::<u64>().context("parse major version")
}

fn compute_current_lock(root: &Path) -> Result<AbiContractLock> {
    let rust_toolchain = read_rust_toolchain(root)?;
    let mut abi_dependencies = BTreeMap::new();
    for entry in ABI_CONTRACT_DEPENDENCIES.split(';') {
        let (name, spec) = entry
            .split_once('=')
            .with_context(|| format!("malformed ABI_CONTRACT_DEPENDENCIES entry `{entry}`"))?;
        abi_dependencies.insert(name.to_owned(), spec.to_owned());
    }
    Ok(AbiContractLock {
        schema_version: LOCK_SCHEMA_VERSION,
        abi_version: ABI_VERSION_V2,
        abi_semver: ABI_SEMVER.to_owned(),
        rust_toolchain,
        abi_contract_digest: abi_contract_digest_v2_hex(),
        abi_dependencies,
    })
}

fn read_rust_toolchain(root: &Path) -> Result<String> {
    let raw = fs::read_to_string(root.join("rust-toolchain.toml"))?;
    let table: toml::Value = toml::from_str(&raw).context("parse rust-toolchain.toml")?;
    table["toolchain"]["channel"]
        .as_str()
        .map(str::to_owned)
        .context("rust-toolchain.toml [toolchain].channel is missing")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_contract_lock_matches_workspace() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        check(&root)
    }
}
