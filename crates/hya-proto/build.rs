//! Hash protocol contracts locally so ABI consumers need only the digest.

use std::io::{self, Write as _};
use std::path::PathBuf;

use sha2::{Digest as _, Sha256};

#[allow(dead_code)]
mod abi_norm {
    include!("src/abi_norm.rs");
}

const ABI_SOURCES: &[&str] = &[
    "context.rs",
    "event.rs",
    "ids.rs",
    "message.rs",
    "model.rs",
    "project.rs",
    "projection/mod.rs",
    "projection/session.rs",
    "permission.rs",
    "revert.rs",
    "todo.rs",
    "tokens.rs",
    "usage.rs",
    "bundle/api.rs",
    "bundle/cli.rs",
    "bundle/model.rs",
    "context_tokens.rs",
    "tool_error.rs",
];

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=src/abi_norm.rs");
    let out = PathBuf::from(
        std::env::var_os("OUT_DIR").ok_or_else(|| io::Error::other("OUT_DIR is not set"))?,
    );
    let mut hash = Sha256::new();
    let mut sources = std::fs::File::create(out.join("native_abi_sources.rs"))?;
    write!(sources, "&[")?;
    for source in ABI_SOURCES {
        let path = format!("src/{source}");
        println!("cargo:rerun-if-changed={path}");
        hash.update(source.as_bytes());
        hash.update([0]);
        let raw = std::fs::read(path)?;
        hash.update(abi_norm::normalize_abi_source(&raw));
        hash.update([0xff]);
        write!(sources, "(\"hya-proto\", {source:?}),")?;
    }
    write!(sources, "]")?;
    std::fs::write(
        out.join("native_abi_digest.rs"),
        format!("{:?}", hash.finalize().as_slice()),
    )
}
