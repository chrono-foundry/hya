//! Assemble the C header, native v3 schema and target conformance executable.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};
use flate2::{Compression, GzBuilder, read::GzDecoder};
use hya_runtime_abi::{ABI_SEMVER, TARGET_TRIPLE};

pub(crate) const RUNNER: &str = "hya-abi-v3-conformance";

pub(crate) fn run(args: Vec<String>) -> Result<()> {
    let [out_flag, out, runner_flag, runner] = args.as_slice() else {
        bail!("usage: cargo run -p xtask -- package-abi-v3-kit --out <dir> --runner <path>");
    };
    ensure!(
        out_flag == "--out" && runner_flag == "--runner",
        "expected --out <dir> --runner <path>"
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    println!(
        "{}",
        package(&root, Path::new(out), Path::new(runner))?.display()
    );
    Ok(())
}

pub(crate) fn package(root: &Path, out: &Path, runner: &Path) -> Result<PathBuf> {
    fs::create_dir_all(out)?;
    let archive = tempfile::NamedTempFile::new_in(out)?;
    let encoder = GzBuilder::new().write(archive.reopen()?, Compression::default());
    let mut tar = tar::Builder::new(encoder);
    for (source, entry, mode) in [
        (
            root.join("crates/hya-native-v3-wire/include/hya_bundle.h"),
            "hya_bundle.h",
            0o644,
        ),
        (
            root.join("crates/hya-tool-loader/tests/fixtures/conformance.c"),
            "conformance.c",
            0o644,
        ),
        (runner.to_owned(), RUNNER, 0o755),
    ] {
        let file = File::open(&source).with_context(|| format!("open {}", source.display()))?;
        let mut header = tar::Header::new_gnu();
        header.set_mode(mode);
        header.set_size(file.metadata()?.len());
        tar.append_data(&mut header, entry, file)?;
    }
    crate::package_abi_sdk::append_tree(&mut tar, root, Path::new("proto/hya/native/v3"))?;
    tar.into_inner()?.finish()?;
    let path = out.join(format!(
        "hya-abi-v3-kit-{ABI_SEMVER}-{TARGET_TRIPLE}.tar.gz"
    ));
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
    println!("ABI v3 kit: standalone C fixture and hya CLI passed");
    Ok(())
}
