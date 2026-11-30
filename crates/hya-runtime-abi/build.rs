//! Resolve the inputs to the lockstep Native ABI digest.

use std::{collections::BTreeMap, env, fs, io, path::Path, process::Command};

// Resolved features of the SDK contract, also used by Cargo's normalized
// package when its unpublished Hya dependencies are in Cargo's private
// verification registry. Keep these in sync with the workspace ABI graph.
const SDK_FEATURES: [(&str, &str); 5] = [
    ("indexmap", "default,serde,std"),
    (
        "serde_json",
        "alloc,default,float_roundtrip,indexmap,preserve_order,raw_value,std",
    ),
    (
        "tokio",
        "bytes,default,fs,io-std,io-util,libc,macros,mio,net,process,rt,rt-multi-thread,signal,signal-hook-registry,socket2,sync,test-util,time,tokio-macros",
    ),
    ("tokio-util", "codec,default,futures-util,io,libc,rt"),
    ("uuid", "default,rng,serde,sha1,std,v4,v5,v7"),
];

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
    let lock = manifest
        .ancestors()
        .map(|root| root.join("Cargo.lock"))
        .find(|path| path.is_file())
        .map(fs::read_to_string)
        .transpose()?;
    let packages = lock.as_deref().unwrap_or_default().split("[[package]]");
    // Cargo records optional dependencies selected anywhere in the workspace.
    // Check the lock so a sibling cannot silently unify parking_lot.
    for entry in packages.clone() {
        if lock_field(entry, "name = ") == Some("tokio")
            && entry
                .lines()
                .any(|line| line.trim_start().starts_with("\"parking_lot"))
        {
            return Err(io::Error::other("native ABI forbids tokio/parking_lot"));
        }
    }

    let windows = env::var("CARGO_CFG_TARGET_OS").map_err(io::Error::other)? == "windows";
    let entries = if manifest.join("Cargo.toml.orig").is_file() && lock.is_some() {
        SDK_FEATURES
            .into_iter()
            .map(|(name, features)| {
                let mut versions = packages.clone().filter_map(|entry| {
                    (lock_field(entry, "name = ") == Some(name))
                        .then(|| lock_field(entry, "version = "))
                        .flatten()
                });
                let version = versions.next().ok_or_else(|| {
                    io::Error::other(format!("missing ABI dependency in package lock: {name}"))
                })?;
                if versions.next().is_some() {
                    return Err(io::Error::other(format!(
                        "ambiguous ABI dependency in package lock: {name}"
                    )));
                }
                let windows_feature = if windows && name == "tokio" {
                    ",windows-sys"
                } else {
                    ""
                };
                Ok(format!("{name}={version}:{features}{windows_feature}"))
            })
            .collect::<io::Result<Vec<_>>>()?
    } else {
        resolve_dependencies(&target, windows)?
    };
    let contract_entries = entries
        .iter()
        .map(|entry| {
            entry
                .strip_suffix(",windows-sys")
                .unwrap_or(entry.as_str())
                .to_owned()
        })
        .collect::<Vec<_>>();
    let fingerprint = entries.join(";");
    let contract_fingerprint = contract_entries.join(";");
    println!("cargo:rustc-env=HYA_ABI_DEPENDENCIES={fingerprint}");
    println!("cargo:rustc-env=HYA_ABI_CONTRACT_DEPENDENCIES={contract_fingerprint}");
    Ok(())
}

fn lock_field<'a>(entry: &'a str, prefix: &str) -> Option<&'a str> {
    entry.lines().find_map(|line| {
        line.strip_prefix(prefix)?
            .strip_prefix('"')?
            .strip_suffix('"')
    })
}

fn resolve_dependencies(target: &str, windows: bool) -> io::Result<Vec<String>> {
    let cargo = env::var_os("CARGO").ok_or_else(|| io::Error::other("CARGO is not set"))?;
    let output = Command::new(cargo)
        .env("CARGO_TERM_COLOR", "never")
        .args([
            "tree",
            "--color",
            "never",
            "--offline",
            "--target",
            target,
            "--edges",
            "normal",
            "--prefix",
            "none",
            "--format",
            "{p}|{f}",
            "-p",
            "hya-runtime-abi",
        ])
        .output()?;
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
        if let Some((_, path)) = package
            .strip_suffix(')')
            .and_then(|pkg| pkg.rsplit_once(" ("))
        {
            let path = Path::new(path);
            if path.is_absolute() {
                println!(
                    "cargo:rerun-if-changed={}",
                    path.join("Cargo.toml").display()
                );
            }
        }
        let Some((name, version)) = package.split_once(" v") else {
            continue;
        };
        let Some((_, expected_features)) = SDK_FEATURES
            .iter()
            .find(|(dependency, _)| name == *dependency)
        else {
            continue;
        };
        if name == "tokio" && features.split(',').any(|feature| feature == "parking_lot") {
            return Err(io::Error::other("native ABI forbids tokio/parking_lot"));
        }
        let features = features.trim_end_matches(" (*)");
        let expected_for_target = if windows && name == "tokio" {
            format!("{expected_features},windows-sys")
        } else {
            (*expected_features).to_owned()
        };
        if features != expected_for_target {
            return Err(io::Error::other(format!(
                "native ABI dependency feature drift for `{name}`: resolved `{features}`, expected `{expected_for_target}` (update SDK_FEATURES and bump ABI version only for intentional ABI changes)"
            )));
        }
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
    if fingerprint.len() != SDK_FEATURES.len() {
        return Err(io::Error::other(
            "native ABI dependency fingerprint is incomplete",
        ));
    }
    Ok(fingerprint
        .into_iter()
        .map(|(name, entry)| format!("{name}={entry}"))
        .collect())
}
