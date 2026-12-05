//! Assemble the C header, native v3 schema and target conformance executable.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};
use flate2::{Compression, GzBuilder};
use hya_version::{ABI_VERSION, TARGET};

const RUNNER: &str = "hya-abi-v3-conformance";

pub(crate) fn run(args: Vec<String>) -> Result<()> {
    let [a, out, b, runner, c, rust] = args.as_slice() else {
        bail!(
            "usage: cargo run -p xtask -- package-abi-v3-kit --out <dir> --runner <path> --rust-fixture <path>"
        );
    };
    ensure!(
        a == "--out" && b == "--runner" && c == "--rust-fixture",
        "expected --out <dir> --runner <path> --rust-fixture <path>"
    );
    println!(
        "{}",
        package(
            &crate::root(),
            Path::new(out),
            Path::new(runner),
            Path::new(rust)
        )?
        .display()
    );
    Ok(())
}

fn package(root: &Path, out: &Path, runner: &Path, rust: &Path) -> Result<PathBuf> {
    let scratch = tempfile::tempdir()?;
    let header = root.join("crates/hya-native-v3-wire/include/hya_bundle.h");
    let source = root.join("crates/hya-tool-loader/tests/fixtures/conformance.c");
    let c_name = format!("conformance-c{}", std::env::consts::DLL_SUFFIX);
    let rust_name = format!("conformance-rust{}", std::env::consts::DLL_SUFFIX);
    let c = scratch.path().join(&c_name);
    let output = Command::new("cc")
        .args([
            "-std=c11", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-pthread", "-I",
        ])
        .arg(root.join("crates/hya-native-v3-wire/include"))
        .arg(&source)
        .args(["-o"])
        .arg(&c)
        .output()?;
    ensure!(
        output.status.success(),
        "compile kit C fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::create_dir_all(out)?;
    let archive = tempfile::NamedTempFile::new_in(out)?;
    let mut tar =
        tar::Builder::new(GzBuilder::new().write(archive.reopen()?, Compression::default()));
    for (src, entry, mode) in [
        (header, "hya_bundle.h", 0o644),
        (source, "conformance.c", 0o644),
        (c, c_name.as_str(), 0o644),
        (rust.to_owned(), rust_name.as_str(), 0o644),
        (runner.to_owned(), RUNNER, 0o755),
    ] {
        let file = File::open(&src).with_context(|| format!("open {}", src.display()))?;
        let mut h = tar::Header::new_gnu();
        h.set_mode(mode);
        h.set_size(file.metadata()?.len());
        tar.append_data(&mut h, entry, file)?;
    }
    crate::package_abi_v3_sdk::append_tree(&mut tar, root, Path::new("proto/hya/native/v3"))?;
    tar.into_inner()?.finish()?;
    let path = out.join(format!("hya-abi-v3-kit-{ABI_VERSION}-{TARGET}.tar.gz"));
    archive.persist(&path)?;
    Ok(path)
}
