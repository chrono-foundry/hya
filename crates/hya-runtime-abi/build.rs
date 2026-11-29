//! Hash curated upstream `hya-proto` and `hya-bundle` ABI boundary sources at
//! build time so `abi_digest_v2()` detects layout or contract changes in any
//! type crossing the lockstep Native ABI v2 boundary (`Event`, `Envelope`,
//! `Projection`, `Bundle`, `PreparedAgent`, etc.) without invalidating on
//! host-only files such as `hya-proto/src/bench.rs`,
//! `hya-bundle/src/first_party.rs`, `hya-bundle/src/package.rs`, or tests.

use std::io::Write as _;
use std::path::PathBuf;

use sha2::{Digest as _, Sha256};

/// `crates/hya-proto/src` files defining types that cross Native ABI v2
/// (directly or transitively through `Event`, `Envelope`, `Projection`,
/// `Message`, `ToolSchema`, `ProjectChanges`, `RewriteCtx`, etc.).
const HYA_PROTO_ABI_SOURCES: &[&str] = &[
    "context.rs",
    "event.rs",
    "ids.rs",
    "message.rs",
    "model.rs",
    "project.rs",
    "projection/mod.rs",
    "projection/session.rs",
    "revert.rs",
    "todo.rs",
    "tokens.rs",
    "usage.rs",
];

/// `crates/hya-bundle/src` files defining types that cross Native ABI v2
/// (`Bundle`, `BundleIdentity`, `PreparedAgent`, `ApiMethod`, `ApiScope`,
/// and `CliCommand` embedded in `Bundle::cli`).
const HYA_BUNDLE_ABI_SOURCES: &[&str] = &["api.rs", "cli.rs", "model.rs"];

fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR")
            .ok_or_else(|| std::io::Error::other("CARGO_MANIFEST_DIR is not set"))?,
    );
    let mut hash = Sha256::new();
    let mut tracked: Vec<(&str, &str)> = Vec::new();
    for (label, rel_dir, files) in [
        ("hya-proto", "../hya-proto/src", HYA_PROTO_ABI_SOURCES),
        ("hya-bundle", "../hya-bundle/src", HYA_BUNDLE_ABI_SOURCES),
    ] {
        let root = manifest_dir.join(rel_dir);
        hash.update(label.as_bytes());
        hash.update([0u8]);
        for rel in files {
            let path = root.join(rel);
            println!("cargo:rerun-if-changed={}", path.display());
            hash.update(rel.as_bytes());
            hash.update([0u8]);
            hash.update(std::fs::read(&path)?);
            hash.update([0xffu8]);
            tracked.push((label, rel));
        }
    }
    let digest = hash.finalize();
    let out = PathBuf::from(
        std::env::var_os("OUT_DIR").ok_or_else(|| std::io::Error::other("OUT_DIR is not set"))?,
    );
    let mut file = std::fs::File::create(out.join("upstream_abi_digest.rs"))?;
    write!(file, "{:?}", digest.as_slice())?;

    let mut sources_file = std::fs::File::create(out.join("upstream_abi_sources.rs"))?;
    write!(sources_file, "&[")?;
    for (label, rel) in tracked {
        write!(sources_file, "({label:?}, {rel:?}),")?;
    }
    write!(sources_file, "]")
}
