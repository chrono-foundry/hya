//! Standard `bash` tool for `hya-core`.
//!
//! Executes shell commands in isolated process groups with
//! [`crate::tool::PermissionPlane`] (`Action::Bash`) authorization, run-budget
//! awareness, yielding for long-running commands, and coding output caps.
//! Per ADR-0026, `bash` is exempt from `ProjectScope` path boundaries.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::os::unix::ffi::OsStringExt as _;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::process_group::{BudgetGroup, GroupOutcome};
use crate::core_kernel::output_cap::cap_tool_output_with_policy;
use crate::tool::path::display_path;
use crate::tool::{Action, Resource, Tool, ToolCtx, ToolError, ToolResultPolicy, deadline};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::ToolSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::runtime::Handle;

use super::{check_cancel, closed_obj_schema, workdir_normalized};

/// Seconds a call waits for its command when it names no `timeout`.
const DEFAULT_TIMEOUT_SECS: u64 = 300;

/// Fraction of the run time budget one call may wait by default (`budget / 5`)
/// or with an explicit `timeout` (`budget * 2 / 5`, staying below `deadline.cap`'s
/// `remaining / 2` floor so explicit waits yield cleanly on short budgets).
const BUDGET_WAIT_DENOMINATOR: u32 = 5;
const BUDGET_EXPLICIT_WAIT_NUMERATOR: u32 = 2;

/// Longest `timeout` a call may name: far below the range in which a timer deadline overflows.
const MAX_TIMEOUT_SECS: u64 = 86_400;

/// Most bytes of a command's output one result carries: a result is sent again with every later
/// request. A longer output is shown as its head and its tail; the end gets the larger share
/// because results and errors are printed last.
const MAX_OUTPUT_BYTES: u64 = 30_000;
const HEAD_OUTPUT_BYTES: u64 = 10_000;
const TAIL_OUTPUT_BYTES: u64 = MAX_OUTPUT_BYTES - HEAD_OUTPUT_BYTES;

/// `bash` when one is on `PATH`, else `sh`; resolved once per process.
static SHELL: LazyLock<PathBuf> = LazyLock::new(|| {
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join("bash"))
                .find(|bash| bash.is_file())
        })
        .unwrap_or_else(|| PathBuf::from("sh"))
});

pub(super) fn call_effects(_: &Value, _: &Path) -> crate::tool::effects::ToolCallEffects {
    use crate::tool::effects::{EffectClass, Exclusivity, ToolCallEffects};

    // The executable and its startup behavior come from the host environment.
    ToolCallEffects::new(EffectClass::ProcessExec, Exclusivity::Exclusive)
}

pub(super) struct Bash;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    command: String,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    cwd: Option<String>,
}

impl Tool for Bash {
    fn name(&self) -> &str {
        "bash"
    }

    fn schema(&self) -> ToolSchema {
        closed_obj_schema(
            "bash",
            "Run a command in the working directory via `bash -c` (or `sh -c` if Bash is unavailable). Combines stdout and stderr with `[exit code: N]`, `[still running: …]`, `[stopped: …]`, or `[not started: …]`. Above 30,000 bytes, shows the first 10,000 and last 20,000 bytes and names the full output file. Returns as soon as the shell exits; jobs started with `&` can outlive the run (redirect their output to keep logs). A command still running at the wait limit yields `still_running` with output and exit-file paths and stays supervised until it exits or run shutdown stops it. Cancellation or the end-of-budget cap stops the process group during the call.",
            json!({
                "command": {"type": "string", "description": "Shell command"},
                "timeout": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_SECS, "description": "Seconds to wait for the command (default 300). With a run time budget, waits are capped at one fifth of the budget by default, or two fifths when `timeout` is explicit. A command still running at that limit continues in the background unless the end-of-budget cap stops it."},
                "cwd": {"type": "string", "description": "Optional working directory relative to the session workdir or absolute"},
            }),
            &["command"],
        )
    }

    fn result_policy(&self) -> ToolResultPolicy {
        ToolResultPolicy::Coding
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            check_cancel(ctx)?;
            let Args {
                command,
                timeout,
                cwd: requested_cwd,
            } = super::args(input)?;
            if timeout.is_some_and(|seconds| !(1..=MAX_TIMEOUT_SECS).contains(&seconds)) {
                return Err(ToolError::Input(format!(
                    "timeout must be between 1 and {MAX_TIMEOUT_SECS} seconds"
                )));
            }

            // Per ADR-0026, Bash is exempt from ProjectScope path boundaries;
            // authorization passes the original command to the `Action::Bash` policy.
            tokio::select! {
                biased;
                () = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
                result = ctx.permission.assert(Action::Bash, Resource::Command(command.clone())) => result?,
            }
            check_cancel(ctx)?;

            let cwd = match requested_cwd.as_deref() {
                Some(path) => super::resolve(&ctx.workdir, path),
                None => workdir_normalized(&ctx.workdir),
            };
            let requested = Duration::from_secs(timeout.unwrap_or(DEFAULT_TIMEOUT_SECS));
            // A private directory per call: a fixed name in a shared temp root could be pre-created by
            // another user. It is created before the budget check so that check covers everything after it.
            let mut template = std::env::temp_dir()
                .join("hya-bash-XXXXXX")
                .into_os_string()
                .into_vec();
            template.push(0);
            // SAFETY: the template is a writable NUL-terminated path ending in XXXXXX, as mkdtemp requires.
            if unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            template.pop();
            let dir = PathBuf::from(OsString::from_vec(template));
            let mut job = Job {
                dir: Some(dir.clone()),
                runtime: Handle::current(),
            };
            let path = dir.join("output");
            // One descriptor for both streams keeps their interleaving.
            let file = std::fs::OpenOptions::new()
                .append(true)
                .create_new(true)
                .open(&path)?;
            // The shared cap has a floor. A call cannot use more than the run has left.
            let deadline = deadline::current();
            let (limit, capped) = match deadline {
                Some(deadline) => {
                    let budget_cap = if timeout.is_some() {
                        (deadline.budget() / BUDGET_WAIT_DENOMINATOR)
                            * BUDGET_EXPLICIT_WAIT_NUMERATOR
                    } else {
                        deadline.budget() / BUDGET_WAIT_DENOMINATOR
                    };
                    let wait = requested.min(budget_cap);
                    let (cap, capped) = deadline.cap(Some(wait));
                    let left = deadline.remaining();
                    (cap.min(left), capped || left < cap)
                }
                None => (requested, false),
            };
            if limit.is_zero() {
                // A command started now could still change files after the budget ended.
                let note = "The command was not started: the run's time budget has no time left.";
                return Ok(cap_tool_output_with_policy(
                    json!({
                        "title": command,
                        "exit_code": null,
                        "output": with_status(String::new(), &format!("not started: {note}")),
                        "timed_out": note,
                        "metadata": {
                            "timedOut": true,
                            "cwd": display_path(&cwd),
                            "truncated": false,
                        },
                    }),
                    ToolResultPolicy::Coding,
                ));
            }
            // Creating the timer here starts the clock before spawning the shell.
            let timer = tokio::time::sleep(limit);
            let mut process = Command::new(SHELL.as_path());
            process
                .arg("-c")
                .arg(&command)
                .current_dir(&cwd)
                .env("PYTHONUNBUFFERED", "1")
                .stdin(Stdio::null())
                .stdout(file.try_clone()?)
                .stderr(file);
            let exit = dir.join("exit_code");
            let cancel = ctx.cancel.child_token();
            let abandoned = cancel.clone().drop_guard();
            let status =
                BudgetGroup::run(process, deadline, &cancel, timer, capped, exit.clone()).await?;
            let pgid = match status {
                GroupOutcome::Yielded(pgid) => pgid,
                GroupOutcome::Finished(_) | GroupOutcome::Stopped => {
                    let workdir = workdir_normalized(&ctx.workdir);
                    let (output, spilled) = tokio::task::spawn_blocking(move || {
                        let printed = std::fs::metadata(&path)?.len();
                        let spilled = if printed > MAX_OUTPUT_BYTES {
                            Some(
                                spill_output_to_workdir(&path, &workdir, printed).unwrap_or_else(
                                    |_| {
                                        job.dir = None;
                                        path.clone()
                                    },
                                ),
                            )
                        } else {
                            None
                        };
                        let output = read_output(spilled.as_deref().unwrap_or(&path), printed)?;
                        job.clean();
                        Ok::<_, io::Error>((output, spilled))
                    })
                    .await
                    .map_err(io::Error::other)??;

                    let mut metadata = json!({
                        "cwd": display_path(&cwd),
                        "truncated": spilled.is_some(),
                    });
                    if let Some(spilled_path) = spilled {
                        metadata["outputPath"] = json!(display_path(&spilled_path));
                    }
                    let result = if let GroupOutcome::Finished(status) = status {
                        let code = json!(exit_code(status));
                        metadata["exit"] = code.clone();
                        json!({
                            "title": command,
                            "exit_code": code,
                            "output": with_status(output, &format!("exit code: {code}")),
                            "metadata": metadata,
                        })
                    } else {
                        let note = format!(
                            "The command was still running after {limit:?} (the run's time budget capped the timeout). Bash killed its process group."
                        );
                        metadata["timedOut"] = json!(true);
                        json!({
                            "title": command,
                            "exit_code": null,
                            "output": with_status(output, &format!("stopped: {note}")),
                            "timed_out": note,
                            "metadata": metadata,
                        })
                    };
                    abandoned.disarm();
                    return Ok(cap_tool_output_with_policy(
                        result,
                        ToolResultPolicy::Coding,
                    ));
                }
            };
            let preview_path = path.clone();
            let (output, truncated, mut job) = tokio::task::spawn_blocking(move || {
                let printed = std::fs::metadata(&preview_path)?.len();
                let output = read_output(&preview_path, printed)?;
                Ok::<_, io::Error>((output, printed > MAX_OUTPUT_BYTES, job))
            })
            .await
            .map_err(io::Error::other)??;
            abandoned.disarm();
            job.dir = None;
            let reason = if limit < requested {
                if timeout.is_some() {
                    "the run's time budget lets one call with an explicit `timeout` wait at most two fifths of it"
                } else {
                    "the run's time budget lets a default call wait at most a fifth of it; pass `timeout` in seconds to wait up to two fifths of the budget"
                }
            } else if timeout.is_some() {
                "the `timeout` this call passed"
            } else {
                "the default; pass `timeout` in seconds to request a longer wait"
            };
            let (out, exit_quoted) = (quoted(&path), quoted(&exit));
            let note = format!(
                "This call waited {limit:?} ({reason}). The command was still running then and was left running in the background as process group {pgid}; it was not stopped. All its output, what is shown above and whatever it prints from now on, goes to {out}. Its exit code is written to {exit_quoted} when it finishes or the run stops it. To follow it, run for example `tail -n 20 {out}` and `cat {exit_quoted}`. To wait again, sleep briefly in another call before reading the output. To stop it if it is no longer needed, run `kill -- -{pgid}`."
            );
            Ok(cap_tool_output_with_policy(
                json!({
                    "title": command,
                    "exit_code": null,
                    "output": with_status(output, &format!("still running: {note}")),
                    "still_running": note,
                    "metadata": {
                        "stillRunning": true,
                        "pgid": pgid,
                        "outputPath": display_path(&path),
                        "exitPath": display_path(&exit),
                        "cwd": display_path(&cwd),
                        "truncated": truncated,
                    },
                }),
                ToolResultPolicy::Coding,
            ))
        })
    }
}

fn with_status(mut output: String, status: &str) -> String {
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    output.push('[');
    output.push_str(status);
    output.push(']');
    output
}

/// The first `len` bytes the command printed: a file that keeps growing is read only that far.
/// Over [`MAX_OUTPUT_BYTES`], their head and tail around a marker that names the file.
fn read_output(path: &Path, len: u64) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut bytes = Vec::new();
    if len <= MAX_OUTPUT_BYTES {
        file.take(len).read_to_end(&mut bytes)?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }

    (&mut file)
        .take(HEAD_OUTPUT_BYTES)
        .read_to_end(&mut bytes)?;
    let head = String::from_utf8_lossy(&bytes).into_owned();
    bytes.clear();
    file.seek(SeekFrom::Start(len - TAIL_OUTPUT_BYTES))?;
    file.take(TAIL_OUTPUT_BYTES).read_to_end(&mut bytes)?;
    let tail = String::from_utf8_lossy(&bytes);
    let omitted = len - MAX_OUTPUT_BYTES;
    let path = quoted(path);
    Ok(format!(
        "{head}\n[… {omitted} bytes omitted here. All {len} bytes are in {path}. Search it with `grep`, or print a part with `sed -n` or `tail -c`.]\n{tail}"
    ))
}

/// `path` single-quoted for a shell command line.
fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

/// Exit code, or `128 + signal` for a command killed by a signal.
fn exit_code(status: ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt as _;
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
}

/// Removes the temporary directory unless the result gives it to the caller.
struct Job {
    dir: Option<PathBuf>,
    runtime: Handle,
}

impl Job {
    fn clean(&mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            // Early exits can drop the guard on an async worker.
            self.runtime.spawn_blocking(move || {
                let _ = std::fs::remove_dir_all(dir);
            });
        }
    }
}

static NEXT_SPILL_ID: AtomicU64 = AtomicU64::new(0);

/// Atomically publish the sampled prefix of a finished/stopped output file into
/// `<workdir>/.hya/tool-output/tool_<millis>_<pid>_<id>.txt` with mode `0o600`.
fn spill_output_to_workdir(source: &Path, workdir: &Path, len: u64) -> io::Result<PathBuf> {
    let artifact_root = workdir.join(".hya/tool-output");
    std::fs::create_dir_all(&artifact_root)?;
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let id = NEXT_SPILL_ID.fetch_add(1, Ordering::Relaxed);
    let name = format!("tool_{millis}_{}_{id}.txt", std::process::id());
    let published = artifact_root.join(&name);
    let staged_path = artifact_root.join(format!(".{name}.tmp"));

    struct StagedGuard {
        path: PathBuf,
        armed: bool,
    }
    impl Drop for StagedGuard {
        fn drop(&mut self) {
            if self.armed {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut dest = options.open(&staged_path)?;
    let mut guard = StagedGuard {
        path: staged_path,
        armed: true,
    };
    let src = File::open(source)?;
    io::copy(&mut src.take(len), &mut dest)?;
    // The rename publishes a complete scratch file without requiring crash durability.
    drop(dest);
    std::fs::rename(&guard.path, &published)?;
    guard.armed = false;
    Ok(published)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spill_copies_only_the_sampled_prefix() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("output");
        let mut bytes = vec![b'a'; 32_000];
        bytes.extend([b'b'; 4_000]);
        std::fs::write(&source, &bytes)?;

        let published = spill_output_to_workdir(&source, dir.path(), 32_000)?;
        assert_eq!(std::fs::read(published)?, bytes[..32_000]);
        Ok(())
    }
}
