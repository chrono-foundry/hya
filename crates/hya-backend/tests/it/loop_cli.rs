//! CLI integration tests for `hya loop`, the command the `hya/loop` bundle
//! contributes: it runs the `hya/loop:loop` driver, and does not exist with
//! `--bare` or with `hya/loop` disabled.

use crate::common::{Scratch, TestResult};

#[test]
fn prompt_runs_one_turn_on_the_core() -> TestResult {
    let scratch = Scratch::new("prompt-cli")?;
    for bare in [true, false] {
        let mut cmd = scratch.hya();
        if bare {
            cmd.arg("--bare");
        }
        let out = cmd
            .args(["--model", "hya/offline", "-p", "say hi"])
            .output()?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "bare={bare}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            stdout.contains("say hi") && !stdout.contains("goal outcome"),
            "-p must always print one turn's transcript (bare={bare}): {stdout}"
        );
    }

    Ok(())
}
