//! CLI integration tests for `hya loop`, the command the `hya/loop` bundle
//! contributes: it runs the `hya/loop:loop` driver, and does not exist with
//! `--bare` or with `hya/loop` disabled.

use crate::common::{Scratch, TestResult};

#[test]
fn prompt_runs_one_turn_on_the_core() -> TestResult {
    let scratch = Scratch::new("prompt-cli")?;
    let bare = scratch
        .hya()
        .args(["--bare", "--model", "hya/offline", "-p", "say hi"])
        .output()?;
    let stdout = String::from_utf8_lossy(&bare.stdout);
    assert!(
        bare.status.success(),
        "{}",
        String::from_utf8_lossy(&bare.stderr)
    );
    assert!(
        stdout.contains("say hi") && !stdout.contains("goal outcome"),
        "bare -p must print one turn's transcript: {stdout}"
    );

    Ok(())
}
