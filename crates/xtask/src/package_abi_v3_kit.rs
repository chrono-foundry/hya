//! Assemble the C header, native v3 schema and target conformance executable.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};
use flate2::{Compression, GzBuilder, read::GzDecoder};
use hya_version::{ABI_VERSION, TARGET};

pub(crate) const RUNNER: &str = "hya-abi-v3-conformance";
pub(crate) const RUST_EXAMPLE: &str = "conformance_v3";

pub(crate) fn rust_fixture_name() -> String {
    format!(
        "{}{}{}",
        std::env::consts::DLL_PREFIX,
        RUST_EXAMPLE,
        std::env::consts::DLL_SUFFIX
    )
}

pub(crate) fn run(args: Vec<String>) -> Result<()> {
    let [out_flag, out, runner_flag, runner, rust_flag, rust] = args.as_slice() else {
        bail!(
            "usage: cargo run -p xtask -- package-abi-v3-kit --out <dir> --runner <path> --rust-fixture <path>"
        );
    };
    ensure!(
        out_flag == "--out" && runner_flag == "--runner" && rust_flag == "--rust-fixture",
        "expected --out <dir> --runner <path> --rust-fixture <path>"
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    println!(
        "{}",
        package(&root, Path::new(out), Path::new(runner), Path::new(rust))?.display()
    );
    Ok(())
}

pub(crate) fn package(root: &Path, out: &Path, runner: &Path, rust: &Path) -> Result<PathBuf> {
    let scratch = tempfile::tempdir()?;
    let header = root.join("crates/hya-native-v3-wire/include/hya_bundle.h");
    let source = root.join("crates/hya-tool-loader/tests/fixtures/conformance.c");
    let c_name = format!("conformance-c{}", std::env::consts::DLL_SUFFIX);
    let rust_name = format!("conformance-rust{}", std::env::consts::DLL_SUFFIX);
    let c = scratch.path().join(&c_name);
    let output = Command::new("cc")
        .args([
            "-std=c11", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-pthread",
        ])
        .arg("-I")
        .arg(root.join("crates/hya-native-v3-wire/include"))
        .arg(&source)
        .arg("-o")
        .arg(&c)
        .output()?;
    ensure!(
        output.status.success(),
        "compile kit C fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::create_dir_all(out)?;
    let archive = tempfile::NamedTempFile::new_in(out)?;
    let encoder = GzBuilder::new().write(archive.reopen()?, Compression::default());
    let mut tar = tar::Builder::new(encoder);
    for (source, entry, mode) in [
        (header, "hya_bundle.h", 0o644),
        (source, "conformance.c", 0o644),
        (c, c_name.as_str(), 0o644),
        (rust.to_owned(), rust_name.as_str(), 0o644),
        (runner.to_owned(), RUNNER, 0o755),
    ] {
        let file = File::open(&source).with_context(|| format!("open {}", source.display()))?;
        let mut header = tar::Header::new_gnu();
        header.set_mode(mode);
        header.set_size(file.metadata()?.len());
        tar.append_data(&mut header, entry, file)?;
    }
    crate::package_abi_v3_sdk::append_tree(&mut tar, root, Path::new("proto/hya/native/v3"))?;
    tar.into_inner()?.finish()?;
    let path = out.join(format!("hya-abi-v3-kit-{ABI_VERSION}-{TARGET}.tar.gz"));
    archive.persist(&path)?;
    Ok(path)
}

/// Compile and run from a new directory that contains only the kit.
pub(crate) fn smoke(archive: &Path, hya: &Path) -> Result<()> {
    let scratch = tempfile::tempdir().context("create standalone ABI v3 kit directory")?;
    tar::Archive::new(GzDecoder::new(File::open(archive)?)).unpack(scratch.path())?;
    let cdylib = format!("conformance{}", std::env::consts::DLL_SUFFIX);
    let checked = |command: &mut Command| -> Result<()> {
        command.current_dir(scratch.path());
        let output = command
            .output()
            .with_context(|| format!("start {command:?}"))?;
        ensure!(
            output.status.success(),
            "{command:?} exited with {}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    checked(Command::new("cc").args([
        "-std=c11",
        "-Wall",
        "-Wextra",
        "-Werror",
        "-shared",
        "-fPIC",
        "-pthread",
        "conformance.c",
        "-o",
        &cdylib,
    ]))?;
    checked(Command::new(scratch.path().join(RUNNER)).arg(&cdylib))?;
    checked(Command::new(hya).args(["bundle", "verify", "--conformance", &cdylib]))?;
    for peer in ["conformance-c", "conformance-rust"] {
        let library = format!("{peer}{}", std::env::consts::DLL_SUFFIX);
        checked(Command::new(scratch.path().join(RUNNER)).arg(library))?;
    }
    println!("ABI v3 kit: standalone C and Rust fixtures and hya CLI passed");
    Ok(())
}
