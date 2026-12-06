//! Run the published Native ABI v3 conformance entry points against good and faulty peers.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(unix)]

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use hya_abi_v3_conformance::conformance::{RUN_TIMEOUT, supervise_with, supervise_with_env};

fn runner() -> PathBuf {
    // Nextest remaps the path when it runs the prebuilt CI archive.
    std::env::var_os("CARGO_BIN_EXE_hya-abi-v3-conformance")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_hya-abi-v3-conformance").into())
        .into()
}

fn prepare_sources(dir: &Path) -> PathBuf {
    // Embed the sources so this also runs from the archived CI test binary.
    let source = dir.join("conformance.c");
    std::fs::write(&source, include_str!("../fixtures/conformance.c")).unwrap();
    std::fs::write(
        dir.join("hya_bundle.h"),
        include_str!("../../../hya-native-v3-wire/include/hya_bundle.h"),
    )
    .unwrap();
    source
}

fn compile_from(dir: &Path, source: &Path, fault: &str) -> PathBuf {
    let path = dir.join(format!("{fault}{}", std::env::consts::DLL_SUFFIX));
    let output = Command::new("cc")
        .args([
            "-std=c11", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-pthread",
        ])
        .arg(format!("-DCONFORMANCE_FAULT={fault}"))
        .arg(source)
        .arg("-o")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    path
}

fn compile(dir: &Path, fault: &str) -> PathBuf {
    let source = prepare_sources(dir);
    compile_from(dir, &source, fault)
}

fn run_child(path: &Path, timeout: Duration) -> (Output, bool) {
    // The outer process exercises the runner's real supervision code.
    supervise_with(&runner(), &["--worker"], path, timeout).unwrap()
}

fn run_child_with_env(path: &Path, timeout: Duration, envs: &[(&str, &str)]) -> (Output, bool) {
    supervise_with_env(&runner(), &["--worker"], path, timeout, envs).unwrap()
}

fn assert_conforms(path: &Path) {
    let output = Command::new(runner()).arg(path).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn c_fixture_conforms() {
    let dir = tempfile::tempdir().unwrap();
    assert_conforms(&compile(dir.path(), "CLEAN"));
}

#[test]
fn detects_protocol_faults() {
    let dir = tempfile::tempdir().unwrap();
    let source = prepare_sources(dir.path());
    let cases = [
        ("DOUBLE_COMPLETE", "double completion"),
        ("LATE_FRAME", "frame after terminal completion"),
        ("OVER_CREDIT", "frame exceeds granted credits"),
        ("DOUBLE_RELEASE", "double release of host slab handle"),
        ("INVALID_RELEASE", "invalid host slab handle"),
        ("UNDECLARED", "call to undeclared host interface 2"),
        ("UNGRANTED", "call to ungranted host interface 6"),
        (
            "BORROWED_OUTPUT",
            "tool output must transfer a live host slab",
        ),
        ("NO_HANDLE_RELEASE", "returned status 0, expected 5"),
        ("NONEMPTY_TERMINAL", "nonempty stream terminal message"),
        ("MISSING_TERMINAL", "timed out waiting for a callback"),
    ];
    std::thread::scope(|scope| {
        let handles: Vec<_> = cases
            .into_iter()
            .map(|(fault, expected)| {
                let dir_path = dir.path();
                let source_path = source.as_path();
                scope.spawn(move || {
                    let lib = compile_from(dir_path, source_path, fault);
                    let envs: &[(&str, &str)] = if fault == "MISSING_TERMINAL" {
                        &[("HYA_CONFORMANCE_CALLBACK_TIMEOUT_MS", "400")]
                    } else {
                        &[]
                    };
                    let (output, timed_out) = run_child_with_env(&lib, RUN_TIMEOUT, envs);
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    assert!(
                        !timed_out && output.status.code() == Some(101),
                        "{fault}: {output:?}"
                    );
                    assert!(stderr.contains(expected), "{fault}: {stderr}");
                    if fault == "MISSING_TERMINAL" {
                        assert!(stderr.contains("fixture: finish joined worker"), "{stderr}");
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    });
}

#[test]
fn blocking_invoke_is_killed_and_reaped() {
    let dir = tempfile::tempdir().unwrap();
    let path = compile(dir.path(), "BLOCKING_INVOKE");
    let (output, timed_out) = run_child(&path, Duration::from_millis(500));
    assert!(timed_out, "{output:?}");
    assert_eq!(output.status.signal(), Some(libc::SIGKILL));
    assert!(String::from_utf8_lossy(&output.stderr).contains("fixture: blocking inside invoke"));
}

#[test]
fn foreign_free_crashes_only_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let path = compile(dir.path(), "FOREIGN_FREE");
    let (output, timed_out) = run_child(&path, RUN_TIMEOUT);
    assert!(!timed_out, "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fixture: freeing borrowed request"),
        "{output:?}"
    );
    assert!(
        matches!(
            output.status.signal(),
            Some(libc::SIGABRT | libc::SIGSEGV | libc::SIGBUS)
        ),
        "foreign free did not crash: {output:?}"
    );
}

#[test]
fn rust_fixture_conforms() {
    let exe = std::env::current_exe().unwrap();
    let library = exe
        .ancestors()
        .map(|dir| dir.join("examples"))
        .find(|dir| dir.is_dir())
        .expect("Cargo did not build the cdylib examples")
        .join(format!(
            "{}conformance_v3{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX,
        ));
    assert_conforms(&library);
}
