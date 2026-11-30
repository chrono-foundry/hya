//! Resolve the inputs to the lockstep Native ABI digest.

use std::{collections::BTreeMap, env, fs, io, process::Command};

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-env-changed=RUSTC");
    let manifest = env::current_dir()?;
    for path in manifest
        .ancestors()
        .flat_map(|root| [root.join("Cargo.toml"), root.join("Cargo.lock")])
        .filter(|path| path.is_file())
    {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let compiler = env::var_os("RUSTC").ok_or_else(|| io::Error::other("RUSTC is not set"))?;
    let output = Command::new(compiler).arg("-V").output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "rustc -V failed: {}",
            output.status
        )));
    }
    let version = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    println!("cargo:rustc-env=HYA_RUSTC={}", version.trim());
    let target = env::var("TARGET").map_err(io::Error::other)?;
    println!("cargo:rustc-env=HYA_ABI_TARGET={target}");
    let mut tree =
        Command::new(env::var_os("CARGO").ok_or_else(|| io::Error::other("CARGO is not set"))?);
    tree.args([
        "tree",
        "--offline",
        "--target",
        &target,
        "--edges",
        "normal",
        "--prefix",
        "none",
        "--format",
        "{p}|{f}",
    ]);
    let output = tree.args(["-p", "hya-runtime-abi"]).output()?;
    let fingerprint = dependency_fingerprint(output)?;
    // Cargo records optional dependencies selected anywhere in the workspace.
    // Check the lock as well as the ABI crate's own feature graph so a sibling
    // cannot silently unify parking_lot into this build.
    if let Some(lock) = manifest
        .ancestors()
        .map(|root| root.join("Cargo.lock"))
        .find(|path| path.is_file())
    {
        println!("cargo:rerun-if-changed={}", lock.display());
        let lock = fs::read_to_string(lock)?;
        for entry in lock.split("[[package]]") {
            if entry.lines().any(|line| line == "name = \"tokio\"")
                && entry
                    .lines()
                    .any(|line| line.trim_start().starts_with("\"parking_lot"))
            {
                return Err(io::Error::other("native ABI forbids tokio/parking_lot"));
            }
        }
    }
    println!("cargo:rustc-env=HYA_ABI_DEPENDENCIES={fingerprint}");
    Ok(())
}

fn dependency_fingerprint(output: std::process::Output) -> io::Result<String> {
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "resolve native ABI dependencies: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let tree = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    let mut fingerprint = BTreeMap::new();
    for line in tree.lines() {
        let Some((package, features)) = line.split_once('|') else {
            continue;
        };
        let Some((name, version)) = package.split_once(" v") else {
            continue;
        };
        if !matches!(
            name,
            "tokio" | "tokio-util" | "serde_json" | "indexmap" | "uuid"
        ) {
            continue;
        }
        if name == "tokio" && features.split(',').any(|feature| feature == "parking_lot") {
            return Err(io::Error::other("native ABI forbids tokio/parking_lot"));
        }
        let features = features.trim_end_matches(" (*)");
        let entry = format!("{version}:{features}");
        if fingerprint
            .insert(name, entry.clone())
            .is_some_and(|prior| prior != entry)
        {
            return Err(io::Error::other(format!(
                "ambiguous native ABI dependency: {name}"
            )));
        }
    }
    if fingerprint.len() != 5 {
        return Err(io::Error::other(
            "native ABI dependency fingerprint is incomplete",
        ));
    }
    Ok(fingerprint
        .into_iter()
        .map(|(name, entry)| format!("{name}={entry}"))
        .collect::<Vec<_>>()
        .join(";"))
}
