//! CLI integration tests for `hya loop`, the command the `hya/loop` bundle
//! contributes: it runs the `hya/loop:loop` driver, and does not exist with
//! `--bare` or with `hya/loop` disabled.

use crate::common::{Scratch, TestResult};

#[test]
fn loop_succeeds_with_until_predicate_and_errors_cleanly_when_bare_or_disabled() -> TestResult {
    let scratch = Scratch::new("loop-cli")?;

    // 1. Full mode: `hya loop <target> --until true` succeeds via the `hya/loop:loop` driver.
    let ok = scratch
        .hya()
        .args([
            "--model",
            "hya/offline",
            "loop",
            "verify loop works",
            "--until",
            "true",
            "--max-iterations",
            "2",
        ])
        .output()?;
    let stdout = String::from_utf8_lossy(&ok.stdout);
    let stderr = String::from_utf8_lossy(&ok.stderr);
    assert!(
        ok.status.success(),
        "expected `hya loop --until true` to succeed:\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("loop outcome: Achieved { iterations: 1"),
        "unexpected stdout: {stdout}"
    );

    // 2. `--bare` mode: no built-in bundle contributes `loop`.
    let bare = scratch
        .hya()
        .args([
            "--bare",
            "--model",
            "hya/offline",
            "loop",
            "should fail in bare mode",
            "--until",
            "true",
        ])
        .output()?;
    let bare_stderr = String::from_utf8_lossy(&bare.stderr);
    assert!(
        !bare.status.success(),
        "expected `hya --bare loop` to fail cleanly"
    );
    assert!(
        bare_stderr.contains("unrecognized subcommand 'loop'"),
        "bare `hya loop` must be an unknown command: {bare_stderr}"
    );

    // 3. With `hya/loop` disabled in `config.toml`, `loop` is unknown too.
    let cfg_dir = scratch.0.join("config/hya");
    std::fs::create_dir_all(&cfg_dir)?;
    std::fs::write(
        cfg_dir.join("config.toml"),
        "schema_version = 3\n\n[bundles.builtin]\nprofile = \"full\"\ndisable = [\"hya/loop\"]\n",
    )?;
    let disabled = scratch
        .hya()
        .args([
            "--model",
            "hya/offline",
            "loop",
            "should fail when hya/loop disabled",
            "--until",
            "true",
        ])
        .output()?;
    let disabled_stderr = String::from_utf8_lossy(&disabled.stderr);
    assert!(
        !disabled.status.success(),
        "expected `hya loop` to fail when hya/loop is disabled"
    );
    assert!(
        disabled_stderr.contains("unrecognized subcommand 'loop'"),
        "disabled `hya loop` must be an unknown command: {disabled_stderr}"
    );

    Ok(())
}

/// Root `-p / --print` ALWAYS runs one headless turn (never hijacked by bundles),
/// while `hya goal` runs the `hya/goal` driver and is absent under `--bare`.
#[test]
fn print_runs_one_turn_and_goal_runs_goal_mode() -> TestResult {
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

    let goal_full = scratch
        .hya()
        .args([
            "--model",
            "hya/offline",
            "goal",
            "say hi",
            "--max-iterations",
            "1",
        ])
        .output()?;
    let stdout = String::from_utf8_lossy(&goal_full.stdout);
    assert!(
        stdout.contains("goal outcome:"),
        "`hya goal` must run goal mode: {stdout}\n{}",
        String::from_utf8_lossy(&goal_full.stderr)
    );

    let goal_bare = scratch
        .hya()
        .args(["--bare", "--model", "hya/offline", "goal", "say hi"])
        .output()?;
    assert!(
        !goal_bare.status.success()
            && String::from_utf8_lossy(&goal_bare.stderr)
                .contains("unrecognized subcommand 'goal'"),
        "`hya --bare goal` must be unknown"
    );
    Ok(())
}
