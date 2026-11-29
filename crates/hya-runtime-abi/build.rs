//! Hash upstream `hya-proto` and `hya-bundle` ABI boundary sources at build
//! time so `abi_digest_v2()` detects layout or contract changes in any type
//! crossing the lockstep Native ABI v2 boundary (`Event`, `Envelope`,
//! `Projection`, `Bundle`, `PreparedAgent`, etc.).

use std::io::Write as _;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut entries = std::fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out)?;
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

fn main() -> std::io::Result<()> {
    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR")
            .ok_or_else(|| std::io::Error::other("CARGO_MANIFEST_DIR is not set"))?,
    );
    let mut hash = Sha256::new();
    for (label, rel_dir) in [
        ("hya-proto", "../hya-proto/src"),
        ("hya-bundle", "../hya-bundle/src"),
    ] {
        let root = manifest_dir.join(rel_dir);
        let mut files = Vec::new();
        collect_rs_files(&root, &mut files)?;
        files.sort();
        hash.update(label.as_bytes());
        hash.update([0u8]);
        for path in files {
            println!("cargo:rerun-if-changed={}", path.display());
            let rel = path.strip_prefix(&root).map_err(std::io::Error::other)?;
            hash.update(rel.to_string_lossy().as_bytes());
            hash.update([0u8]);
            hash.update(std::fs::read(&path)?);
            hash.update([0xffu8]);
        }
    }
    let digest = hash.finalize();
    let out = PathBuf::from(
        std::env::var_os("OUT_DIR").ok_or_else(|| std::io::Error::other("OUT_DIR is not set"))?,
    );
    let mut file = std::fs::File::create(out.join("upstream_abi_digest.rs"))?;
    write!(file, "{:?}", digest.as_slice())
}
