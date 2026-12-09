#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Break-glass installer remains the manual recovery path.

use std::path::PathBuf;
use std::process::Command;

fn install_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../install.sh")
        .canonicalize()
        .expect("install.sh must exist at repo root")
}

#[test]
fn install_sh_parses_stages_core_binaries_and_validates_bin_dir() {
    let install = install_script();
    assert!(install.is_file(), "missing {}", install.display());
    let status = Command::new("bash")
        .arg("-n")
        .arg(&install)
        .status()
        .expect("spawn bash -n");
    assert!(status.success(), "install.sh must parse under bash -n");
    let body = std::fs::read_to_string(&install).unwrap();
    assert!(
        body.contains("restore_install"),
        "install.sh must retain restore_install break-glass rollback"
    );

    let prefix = std::env::temp_dir().join(format!("hya-install-dry-run-{}", std::process::id()));
    let output = Command::new("bash")
        .arg(&install)
        .args(["--dry-run", "--prefix"])
        .arg(&prefix)
        .output()
        .expect("run install.sh --dry-run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("-p hya-backend --bin hya"), "{stdout}");
    assert!(stdout.contains("stage-bun-programs"), "{stdout}");
    assert!(!stdout.contains(".hyabundle"), "{stdout}");
    assert!(
        !prefix.exists(),
        "dry run must not create {}",
        prefix.display()
    );

    let bad_bin = Command::new("bash")
        .arg(&install)
        .args(["--dry-run", "--bin-dir", "/tmp/hya-tools"])
        .output()
        .expect("run install.sh");
    assert_eq!(bad_bin.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&bad_bin.stderr).contains("bin"),
        "{}",
        String::from_utf8_lossy(&bad_bin.stderr)
    );
}

/// Drive the real installer with fake cargo, bun, and backend binaries:
/// install layout, failed-dependency preservation, and post-placement rollback.
#[test]
fn install_script_contract_passes() {
    let output = Command::new("bash")
        .arg(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/install_script.sh")
                .canonicalize()
                .expect("tests/install_script.sh must exist"),
        )
        .output()
        .expect("run tests/install_script.sh");
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
