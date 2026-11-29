//! Shared Git subprocess helpers used by server VCS endpoints and native bundles.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// Format a non-zero `git` exit status with trimmed stderr (falling back to stdout).
#[must_use]
pub fn format_error(args: &[&str], output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if !detail.is_empty() {
        return format!("git {args:?} failed: {detail}");
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = stdout.trim();
    if !detail.is_empty() {
        return format!("git {args:?} failed: {detail}");
    }
    format!("git {args:?} failed")
}

/// Run `git -C <workdir> <args...>` synchronously and return stdout UTF-8.
///
/// # Errors
/// Returns an error string when `git` cannot be spawned, exits non-zero, or
/// writes invalid UTF-8 to stdout.
pub fn run_sync(workdir: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(args)
        .output()
        .map_err(|error| format!("git spawn failed: {error}"))?;
    if !output.status.success() {
        return Err(format_error(args, &output));
    }
    String::from_utf8(output.stdout).map_err(|error| format!("git output not UTF-8: {error}"))
}

/// Run `git -C <workdir> <args...>` synchronously and return trimmed non-empty stdout.
#[must_use]
pub fn output_trimmed_sync(workdir: &Path, args: &[&str]) -> Option<String> {
    let text = run_sync(workdir, args).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Whether `workdir` is inside a Git working tree (synchronous check).
#[must_use]
pub fn is_inside_work_tree_sync(workdir: &Path) -> bool {
    workdir.exists()
        && output_trimmed_sync(workdir, &["rev-parse", "--is-inside-work-tree"]).as_deref()
            == Some("true")
}

/// Run `git -C <workdir> <args...>` synchronously with stdin input and return exit success.
///
/// # Errors
/// Returns an error string when spawning, writing stdin, or waiting fails, or
/// when `git` exits non-zero.
pub fn run_sync_with_stdin(
    workdir: &Path,
    args: &[&str],
    stdin_bytes: &[u8],
) -> Result<(), String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("git spawn failed: {error}"))?;
    let Some(mut stdin) = child.stdin.take() else {
        return Err("git stdin pipe unavailable".to_string());
    };
    stdin
        .write_all(stdin_bytes)
        .map_err(|error| format!("git stdin write failed: {error}"))?;
    drop(stdin);
    let output = child
        .wait_with_output()
        .map_err(|error| format!("git wait failed: {error}"))?;
    if !output.status.success() {
        return Err(format_error(args, &output));
    }
    Ok(())
}

/// Run `git -C <workdir> <args...>` asynchronously and return lossy UTF-8 stdout.
///
/// # Errors
/// Returns an error string when `git` cannot be spawned or exits non-zero.
pub async fn run_async(workdir: &Path, args: &[&str]) -> Result<String, String> {
    let output = tokio::process::Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| format!("git spawn failed: {error}"))?;
    if !output.status.success() {
        return Err(format_error(args, &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Run `git -C <workdir> <args...>` asynchronously with a timeout.
///
/// # Errors
/// Returns an error string on timeout, spawn failure, or non-zero exit status.
pub async fn run_async_timeout(
    workdir: &Path,
    args: &[&str],
    limit: Duration,
) -> Result<String, String> {
    tokio::time::timeout(limit, run_async(workdir, args))
        .await
        .map_err(|_| format!("git {args:?} timed out"))?
}

/// Whether `workdir` is inside a Git working tree (asynchronous check).
pub async fn is_inside_work_tree_async(workdir: &Path) -> bool {
    workdir.exists()
        && run_async(workdir, &["rev-parse", "--is-inside-work-tree"])
            .await
            .is_ok_and(|out| out.trim() == "true")
}
