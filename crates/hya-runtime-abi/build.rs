//! Capture the compiler identity for the lockstep Native ABI digest.

use std::{env, io, process::Command};

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-env-changed=RUSTC");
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
    Ok(())
}
