//! Prepare native test libraries without modifying Cargo's build artifacts.

use std::{io, path::Path, process::Command};

fn run(command: &mut Command) -> io::Result<()> {
    let output = command.output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(io::Error::other(String::from_utf8_lossy(&output.stderr)))
}

pub fn strip(src: &Path, dst: &Path) -> io::Result<()> {
    let strip_to = |flag: &str| run(Command::new("strip").args([flag, "-o"]).arg(dst).arg(src));
    if cfg!(target_os = "macos") {
        strip_to("-x")?;
        sign_macos(dst)
    } else {
        strip_to("--strip-unneeded").or_else(|_| strip_to("--strip-debug"))
    }
}

/// Restore the ad hoc signature after changing a Mach-O test image.
pub fn sign_macos(dst: &Path) -> io::Result<()> {
    run(Command::new("codesign")
        .args(["--force", "--sign", "-", "--timestamp=none"])
        .arg(dst))
}
