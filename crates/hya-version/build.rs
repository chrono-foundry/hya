#![allow(clippy::expect_used)]
use std::{env, fs, process::Command};

fn main() {
    let put = |k, v: &str| println!("cargo:rustc-env={k}={v}");
    let mut c = Command::new(env::var_os("RUSTC").expect("RUSTC"));
    let out = String::from_utf8(c.arg("-V").output().expect("rustc").stdout);
    put("HYA_RUSTC", out.expect("utf8").trim());
    put("HYA_TARGET_TRIPLE", &env::var("TARGET").expect("TARGET"));
    let d = env::var("CARGO_MANIFEST_DIR").expect("dir");
    let p = format!("{d}/../../versions.toml");
    println!("cargo:rerun-if-changed={p}");
    let src = fs::read_to_string(&p).expect("versions.toml");
    let kv = [
        ("version", "HYA_BUILD_VERSION"),
        ("minimum_backend_version", "HYA_MINIMUM_BACKEND_VERSION"),
        ("abi_version", "HYA_ABI_VERSION"),
    ];
    for (k, v) in kv {
        let mut ls = src
            .lines()
            .map(str::trim)
            .take_while(|l| !l.starts_with('['));
        let val = ls.find_map(|l| l.split_once('=').filter(|(a, _)| a.trim() == k));
        put(v, val.expect(k).1.trim().trim_matches('"'));
    }
}
