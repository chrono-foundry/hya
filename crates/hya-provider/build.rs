//! Hash the provider ABI sources once at build time, so a cdylib carries the
//! 32-byte digest input instead of the source text.

use std::io::Write as _;

use sha2::{Digest as _, Sha256};

const ABI_SOURCES: [&str; 5] = [
    "src/lib.rs",
    "src/kinds.rs",
    "src/oauth.rs",
    "src/catalog_discovery.rs",
    "src/registry.rs",
];

fn main() -> std::io::Result<()> {
    let mut hash = Sha256::new();
    for source in ABI_SOURCES {
        println!("cargo:rerun-if-changed={source}");
        hash.update(std::fs::read(source)?);
    }
    let digest = hash.finalize();
    let out = std::path::PathBuf::from(
        std::env::var_os("OUT_DIR").ok_or_else(|| std::io::Error::other("OUT_DIR is not set"))?,
    );
    let mut file = std::fs::File::create(out.join("native_abi_digest.rs"))?;
    write!(file, "{:?}", digest.as_slice())
}
