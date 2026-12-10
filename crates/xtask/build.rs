#![allow(clippy::expect_used)]
use std::{env, fs};

// Pin host/proc-macro `syn` feature sets unified with `hya-backend`.
#[cfg(feature = "codegen")]
use syn as _;
use syn3 as _;

fn main() {
    println!(
        "cargo:rustc-env=HYA_TARGET_TRIPLE={}",
        env::var("TARGET").expect("TARGET")
    );
    let p = format!(
        "{}/../../versions.toml",
        env::var("CARGO_MANIFEST_DIR").expect("dir")
    );
    println!("cargo:rerun-if-changed={p}");
    let src = fs::read_to_string(&p).expect("versions.toml");
    let abi = src
        .lines()
        .map(str::trim)
        .take_while(|l| !l.starts_with('['))
        .find_map(|l| l.split_once('=').filter(|(a, _)| a.trim() == "abi_version"))
        .expect("abi_version")
        .1
        .trim()
        .trim_matches('"');
    println!("cargo:rustc-env=HYA_ABI_VERSION={abi}");
}
