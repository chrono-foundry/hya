//! Standard `bash` tool for `hya-core`.

use super::arguments::{args, cap, check_cancel, ensure, resolve, workdir_normalized};
#[cfg(unix)]
use super::process_group::{BudgetGroup, CaptureSummary, GroupOutcome};
#[cfg(not(unix))]
mod fallback {
    pub enum GroupOutcome {
        Finished(std::process::ExitStatus),
        CaptureLimit,
        Stopped,
    }
    pub struct CaptureSummary {
        pub len: u64,
        pub capped: bool,
        pub leftover: bool,
    }
}
use super::pty::Pty;
use crate::tool::jobs;
use crate::tool::output_cap::{BASH_PREVIEW, head_tail_preview};
use crate::tool::{Action, Resource, ToolCtx, ToolError, deadline, path::display_path};
#[cfg(not(unix))]
use fallback::{CaptureSummary, GroupOutcome};
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(unix)]
use std::ffi::{CStr, CString};
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom};
#[cfg(unix)]
use std::os::fd::{AsRawFd as _, FromRawFd as _};
#[cfg(unix)]
use std::os::unix::{fs::OpenOptionsExt as _, process::ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
#[cfg(unix)]
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;

use super::capture::{MAX_OUT, Output, private_tempdir};
use super::standard::DEFAULT_TIMEOUT_SECS;
const HEAD_OUT: u64 = 10_000;
const TAIL_OUT: u64 = MAX_OUT - HEAD_OUT;
/// Foreground output kept on disk; a command that writes more is stopped.
const MAX_CAPTURE: u64 = 64 << 20;
/// Spill files older than this are removed when a new one is written.
const SPILL_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
#[cfg(unix)]
static SHELL: LazyLock<PathBuf> = LazyLock::new(|| {
    std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("bash"))
                .find(|b| b.is_file())
        })
        .unwrap_or_else(|| PathBuf::from("sh"))
});

/// `CREATE_NEW_PROCESS_GROUP` (winbase.h), via tokio's `creation_flags`
/// so no `windows-sys` dependency is needed.
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// The shell program and its arguments for running `command`: Unix keeps
/// `bash -c` (falling back to `sh`); Windows resolves `HYA_SHELL`, then
/// `bash.exe` on `PATH` (Git Bash), then `pwsh.exe` / `powershell.exe`
/// (`-NoProfile -Command`), then `%COMSPEC%` (`/C`).
fn shell_argv(command: &str) -> (PathBuf, Vec<std::ffi::OsString>) {
    #[cfg(unix)]
    {
        (SHELL.clone(), vec!["-c".into(), command.into()])
    }
    #[cfg(windows)]
    {
        windows_shell_argv(command)
    }
    #[cfg(not(any(unix, windows)))]
    {
        (PathBuf::from("sh"), vec!["-c".into(), command.into()])
    }
}

#[cfg(windows)]
fn windows_shell_argv(command: &str) -> (PathBuf, Vec<std::ffi::OsString>) {
    use std::ffi::OsString;
    fn on_path(name: &str) -> Option<PathBuf> {
        std::env::var_os("PATH").and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join(name))
                .find(|b| b.is_file())
        })
    }
    fn flags_for(prog: &Path, command: &str) -> Vec<OsString> {
        let file = prog
            .file_name()
            .map_or(std::ffi::OsStr::new(""), |f| f)
            .to_string_lossy()
            .to_lowercase();
        if file.contains("pwsh") || file.contains("powershell") {
            vec!["-NoProfile".into(), "-Command".into(), command.into()]
        } else if file.starts_with("cmd") {
            vec!["/C".into(), command.into()]
        } else {
            vec!["-c".into(), command.into()]
        }
    }
    if let Some(shell) = std::env::var_os("HYA_SHELL").filter(|s| !s.is_empty()) {
        let prog = PathBuf::from(shell);
        let args = flags_for(&prog, command);
        return (prog, args);
    }
    if let Some(bash) = on_path("bash.exe") {
        return (bash, vec!["-c".into(), command.into()]);
    }
    if let Some(pwsh) = on_path("pwsh.exe").or_else(|| on_path("powershell.exe")) {
        let args = flags_for(&pwsh, command);
        return (pwsh, args);
    }
    let comspec = std::env::var_os("COMSPEC")
        .filter(|s| !s.is_empty())
        .map_or_else(|| PathBuf::from("cmd.exe"), PathBuf::from);
    let args = flags_for(&comspec, command);
    (comspec, args)
}
static NEXT_SPILL: AtomicU64 = AtomicU64::new(0);
tokio::task_local! { static TEST_MAX_CAPTURE: u64; }

#[doc(hidden)]
pub async fn with_bash_max_capture<T, F: std::future::Future<Output = T>>(limit: u64, fut: F) -> T {
    TEST_MAX_CAPTURE.scope(limit, fut).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    command: String,
    timeout: Option<u64>,
    cwd: Option<String>,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    service: bool,
    #[serde(default)]
    tty: bool,
    notify: Option<String>,
}

pub(super) async fn exec(ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
    check_cancel(ctx)?;
    let Args {
        command,
        timeout,
        cwd: req_cwd,
        background,
        service,
        tty,
        notify,
    } = args(input)?;
    // An empty `notify` means none: models that fill every tool property send
    // `"notify": ""` with a foreground command.
    let notify = notify.filter(|n| !n.is_empty());
    ensure!(
        timeout.is_none_or(|s| (1..=86_400).contains(&s)),
        "timeout must be between 1 and 86400 seconds"
    );
    ensure!(
        background || (!tty && notify.is_none()),
        "`tty` and `notify` apply only with `background: true`"
    );
    ensure!(
        background || !service,
        "`service` requires `background: true`"
    );
    ensure!(
        !service || !tty,
        "`tty` cannot be combined with `service: true`"
    );
    ensure!(
        !service || timeout.is_none(),
        "`timeout` cannot be combined with `service: true`"
    );
    let notify = match notify.as_deref() {
        Some(n) => Some(
            regex::RegexBuilder::new(n)
                .size_limit(1 << 20)
                .build()
                .map_err(|e| ToolError::Input(format!("invalid `notify` regex: {e}")))?,
        ),
        None => None,
    };
    tokio::select! {
        biased;
        () = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
        r = ctx.permission.assert(Action::Bash, Resource::Command(command.clone())) => r?,
    }
    check_cancel(ctx)?;
    let wd = workdir_normalized(&ctx.workdir);
    let cwd = req_cwd
        .as_deref()
        .map_or_else(|| wd.clone(), |p| resolve(&ctx.workdir, p));
    let cwd_s = display_path(&cwd);
    let requested = Duration::from_secs(timeout.unwrap_or(DEFAULT_TIMEOUT_SECS));
    let deadline = deadline::current();
    let dl = deadline.as_deref();
    let limit = match dl {
        Some(d) => {
            let bcap = (d.budget() / 5) * if timeout.is_some() { 2 } else { 1 };
            let (c, _) = d.cap(Some(requested.min(bcap)));
            c.min(d.remaining())
        }
        None => requested,
    };
    if limit.is_zero() {
        let note = "The command was not started: the run's time budget has no time left.";
        return cap(
            json!({"title": command, "exit_code": null, "output": format!("[not started: {note}]"), "timed_out": note, "metadata": {"timedOut": true, "cwd": cwd_s, "truncated": false}}),
        );
    }
    if background {
        let opts = Background {
            service,
            timeout,
            tty,
            notify,
        };
        return start_background(ctx, command, &cwd, &wd, opts, dl).await;
    }
    let (shell, shell_args) = shell_argv(&command);
    let mut proc = Command::new(shell);
    proc.args(&shell_args)
        .current_dir(&cwd)
        .env("PYTHONUNBUFFERED", "1")
        .stdin(Stdio::null());
    let cancel = ctx.cancel.child_token();
    let guard = cancel.clone().drop_guard();
    let max_capture = TEST_MAX_CAPTURE.try_with(|&v| v).unwrap_or(MAX_CAPTURE);
    #[cfg(unix)]
    let (
        outcome,
        CaptureSummary {
            len,
            capped,
            leftover,
        },
        output,
    ) = BudgetGroup::run_foreground(
        proc,
        dl,
        &cancel,
        tokio::time::sleep(limit),
        (Output::Inline(Vec::new()), max_capture),
    )
    .await?;
    #[cfg(not(unix))]
    let (
        outcome,
        CaptureSummary {
            len,
            capped,
            leftover,
        },
        output,
    ) = run_foreground_windows(proc, &cancel, limit, max_capture).await?;
    let preview = BASH_PREVIEW
        .try_with(Clone::clone)
        .ok()
        .filter(|_| crate::tool::preview::Preview::eligible(len));
    let (mut output, spilled, artifact) = match output {
        Output::Inline(bytes) if preview.is_none() => {
            (String::from_utf8_lossy(&bytes).into_owned(), None, None)
        }
        remaining => tokio::task::spawn_blocking(move || {
            let render = |bytes: &[u8]| {
                preview.as_ref()?;
                let text = String::from_utf8_lossy(bytes);
                head_tail_preview(&text, "artifact://probe")?;
                // `read` opens only UTF-8, so store the decoded text.
                let path = spill_output(text.as_bytes(), &wd, text.len() as u64).ok()?;
                let handle = format!("artifact://{}", path.file_name()?.to_str()?);
                let truncated = head_tail_preview(&text, &handle)?;
                Some((truncated, Some(path), Some(handle)))
            };
            match remaining {
                Output::Inline(bytes) => {
                    Ok::<_, io::Error>(render(&bytes).unwrap_or_else(|| {
                        (String::from_utf8_lossy(&bytes).into_owned(), None, None)
                    }))
                }
                Output::Spill(tmp, file) => {
                    drop(file);
                    let path = tmp.path().join("output");
                    // Preview the private capture, never a path supplied by a tool or a hook.
                    if preview.is_some()
                        && let Ok(bytes) = std::fs::read(&path)
                        && let Some(result) = render(&bytes)
                    {
                        return Ok(result);
                    }
                    let sp = spill_output(File::open(&path)?, &wd, len).unwrap_or_else(|_| {
                        let _ = tmp.keep();
                        path
                    });
                    Ok((read_output(&sp, len, capped)?, Some(sp), None))
                }
                _ => unreachable!("foreground Bash owns its captured output"),
            }
        })
        .await
        .map_err(io::Error::other)??,
    };
    guard.disarm();
    let fmt_out = |mut o: String, st: &str| {
        if !o.is_empty() && !o.ends_with('\n') {
            o.push('\n');
        }
        format!("{o}[{st}]")
    };
    let mut meta = json!({"cwd": cwd_s, "truncated": spilled.is_some()});
    if let Some(sp) = spilled {
        meta["outputPath"] = json!(display_path(&sp));
    }
    if let Some(uri) = artifact {
        meta["artifact"] = json!(uri);
        meta["originalBytes"] = json!(len);
        meta["compressionStrategy"] = json!("head_tail");
    }
    let capture_stopped = matches!(outcome, GroupOutcome::CaptureLimit);
    let status = capped.then(|| {
        let mut note = format!(
            "The command wrote more than {max_capture} bytes of output. Only the first {max_capture} bytes were kept."
        );
        let prefix = if capture_stopped {
            note.push_str(" Bash stopped the process group and closed the capture pipe. Redirect large output to a file and search it with `grep`.");
            "stopped: "
        } else {
            ""
        };
        output.insert_str(0, &format!("[{prefix}{note}]\n"));
        note
    });
    let mut result = match outcome {
        GroupOutcome::Finished(st) => {
            #[cfg(unix)]
            let code = json!(st.code().or_else(|| st.signal().map(|s| 128 + s)));
            #[cfg(not(unix))]
            let code = json!(st.code());
            meta["exit"] = code.clone();
            let mut output = fmt_out(output, &format!("exit code: {code}"));
            if leftover {
                output.push_str("\n[Foreground Bash left processes running. They stop when hya exits. Use `background: true, service: true` for processes that must survive the run.]");
            }
            json!({"title": command, "exit_code": code, "output": output, "metadata": meta})
        }
        GroupOutcome::CaptureLimit => {
            json!({"title": command, "exit_code": null, "output": output, "metadata": meta})
        }
        GroupOutcome::Stopped => {
            let note = if limit < requested {
                format!(
                    "The command timed out after {limit:?} because the run's time budget capped the timeout. Bash killed its process group and closed the capture pipe."
                )
            } else {
                format!(
                    "The command timed out after {limit:?}. Bash killed its process group and closed the capture pipe. If the command needs longer, rerun it with a larger explicit `timeout` in seconds."
                )
            };
            meta["timedOut"] = json!(true);
            json!({"title": command, "exit_code": null, "output": fmt_out(output, &format!("stopped: {note}")), "timed_out": note, "metadata": meta})
        }
    };
    if let Some(note) = status {
        result["status"] = json!(note);
    }
    if result["metadata"]["artifact"].is_string() {
        result["metadata"]["returnedBytes"] = json!(result["output"].as_str().map_or(0, str::len));
    }
    cap(result)
}

#[cfg(not(unix))]
async fn drain_pipe<R>(mut pipe: R, tx: tokio::sync::mpsc::Sender<Vec<u8>>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    use tokio::io::AsyncReadExt as _;
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if tx.send(buf[..n].to_vec()).await.is_err() {
                    break;
                }
            }
        }
    }
}

/// Windows foreground run without Unix process-group supervision: the child
/// starts in a new process group, `start_kill` stops it on cancel, timeout,
/// or when the capture limit is exceeded, and output is capped the same way
/// the Unix capture path caps it.
#[cfg(not(unix))]
async fn run_foreground_windows(
    mut cmd: Command,
    cancel: &tokio_util::sync::CancellationToken,
    limit: Duration,
    max_capture: u64,
) -> Result<(GroupOutcome, CaptureSummary, Output), ToolError> {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    if let Some(pipe) = child.stdout.take() {
        tokio::spawn(drain_pipe(pipe, tx.clone()));
    }
    if let Some(pipe) = child.stderr.take() {
        tokio::spawn(drain_pipe(pipe, tx.clone()));
    }
    drop(tx);
    let mut output = Output::Inline(Vec::new());
    let mut total: u64 = 0;
    let mut capped = false;
    let mut readers_done = false;
    let mut status: Option<std::process::ExitStatus> = None;
    let mut outcome: Option<GroupOutcome> = None;
    let mut timed_out = false;
    let mut timeout = std::pin::pin!(tokio::time::sleep(limit));
    let mut grace: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    loop {
        if readers_done && status.is_some() {
            break;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled(), if outcome.is_none() => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Err(ToolError::Cancelled);
            }
            _ = &mut timeout, if !timed_out && status.is_none() => {
                timed_out = true;
                if outcome.is_none() {
                    outcome = Some(GroupOutcome::Stopped);
                }
                let _ = child.start_kill();
            }
            msg = rx.recv(), if !readers_done => {
                match msg {
                    Some(bytes) => {
                        let keep = max_capture
                            .saturating_sub(total)
                            .min(bytes.len() as u64) as usize;
                        output.record(&bytes[..keep])?;
                        total += bytes.len() as u64;
                        if total > max_capture {
                            capped = true;
                            if outcome.is_none() && status.is_none() {
                                outcome = Some(GroupOutcome::CaptureLimit);
                                let _ = child.start_kill();
                            }
                        }
                    }
                    None => readers_done = true,
                }
            }
            s = child.wait(), if status.is_none() => {
                let st = s?;
                status = Some(st);
                if outcome.is_none() {
                    outcome = Some(GroupOutcome::Finished(st));
                }
                grace = Some(Box::pin(tokio::time::sleep(Duration::from_millis(250))));
            }
            _ = async {
                if let Some(g) = grace.as_mut() {
                    g.await
                } else {
                    std::future::pending().await
                }
            }, if status.is_some() && !readers_done => break,
        }
    }
    let leftover = !readers_done;
    let summary = CaptureSummary {
        len: total.min(max_capture),
        capped,
        leftover,
    };
    let outcome = outcome.unwrap_or(GroupOutcome::Stopped);
    Ok((outcome, summary, output))
}

/// (pid, job-end receiver, released-processes receiver) of a spawned job.
#[cfg(not(unix))]
type SpawnedBackground = (
    u32,
    tokio::sync::oneshot::Receiver<crate::tool::jobs::JobEnd>,
    tokio::sync::oneshot::Receiver<Vec<hya_domain::domain::ResidualProcess>>,
);

/// Windows background spawn: supervision is a plain wait on the child (no
/// process-group kill), stopped by `stop` or `lifetime` via `start_kill`.
#[cfg(not(unix))]
fn spawn_background_windows(
    mut cmd: Command,
    stop: tokio_util::sync::CancellationToken,
    lifetime: Option<Duration>,
) -> Result<SpawnedBackground, ToolError> {
    use hya_domain::domain::JobEndReason;
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    cmd.env_remove(super::tool_owner::OWNER_ENV)
        .env_remove(super::tool_owner::CAPTURE_SCOPE_ENV);
    let mut child = cmd.spawn()?;
    let pgid = child.id().unwrap_or(0);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (released_tx, released) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let life = async move {
            if let Some(l) = lifetime {
                tokio::time::sleep(l).await
            } else {
                std::future::pending().await
            }
        };
        let end = tokio::select! {
            biased;
            _ = stop.cancelled() => {
                let _ = child.start_kill();
                let st = child.wait().await.ok();
                crate::tool::jobs::JobEnd::simple(
                    st.and_then(|s| s.code()),
                    JobEndReason::Stopped,
                )
            }
            _ = life => {
                let _ = child.start_kill();
                let st = child.wait().await.ok();
                crate::tool::jobs::JobEnd::simple(
                    st.and_then(|s| s.code()),
                    JobEndReason::TimedOut,
                )
            }
            s = child.wait() => match s {
                Ok(st) => crate::tool::jobs::JobEnd::simple(st.code(), JobEndReason::Exited),
                Err(_) => crate::tool::jobs::JobEnd::simple(None, JobEndReason::Lost),
            },
        };
        let _ = tx.send(end);
        let _ = released_tx.send(Vec::new());
    });
    Ok((pgid, rx, released))
}

struct Background {
    service: bool,
    timeout: Option<u64>,
    tty: bool,
    notify: Option<regex::Regex>,
}

async fn start_background(
    ctx: &ToolCtx,
    command: String,
    cwd: &Path,
    wd: &Path,
    Background {
        service,
        timeout,
        tty,
        notify,
    }: Background,
    dl: Option<&deadline::RunDeadline>,
) -> Result<Value, ToolError> {
    let session = ctx.session.ok_or_else(|| {
        ToolError::Input("background jobs need a session; run the command in the foreground".into())
    })?;
    let hub = &ctx.job_hub;
    let id = hub.reserve_id(session).map_err(ToolError::Input)?;
    let (log, file) = {
        let (wd, name) = (wd.to_path_buf(), format!("{id}.log"));
        tokio::task::spawn_blocking(move || open_background_log(&wd, &name))
            .await
            .map_err(io::Error::other)??
    };
    let (shell, shell_args) = shell_argv(&command);
    let mut proc = Command::new(shell);
    proc.args(&shell_args)
        .current_dir(cwd)
        .env("PYTHONUNBUFFERED", "1")
        .env("HYA_JOB_ID", &id);
    let pty = if tty {
        drop(file);
        Some(Pty::attach(&mut proc)?)
    } else {
        #[cfg(unix)]
        if service {
            // SAFETY: setsid is async-signal-safe between fork and exec.
            unsafe {
                proc.pre_exec(|| {
                    cvt(libc::setsid())?;
                    Ok(())
                });
            }
        } else {
            proc.process_group(0);
        }
        proc.stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .stderr(file);
        None
    };
    #[cfg(not(unix))]
    let _ = dl;
    let stop = tokio_util::sync::CancellationToken::new();
    let lifetime = timeout.map(Duration::from_secs);
    #[cfg(unix)]
    let (pgid, done, released) =
        BudgetGroup::spawn_background(proc, dl, stop.clone(), lifetime, service)?;
    #[cfg(not(unix))]
    let (pgid, done, released) = spawn_background_windows(proc, stop.clone(), lifetime)?;
    let input = pty.map(|p| p.pump(&log)).transpose()?;
    let pattern = notify.as_ref().map(|r| r.as_str().to_owned());
    let cwd_s = display_path(cwd);
    let info = Arc::clone(hub)
        .register(jobs::NewJob {
            session,
            root: ctx.parent_session.is_none(),
            service,
            id: id.clone(),
            call: Some(ctx.operation.source_tool_call_id()),
            command: command.clone(),
            cwd: cwd_s.clone(),
            pgid,
            output_path: log.clone(),
            stop,
            done,
            released,
            sink: ctx.jobs.clone(),
            input,
            notify,
        })
        .await;
    let limit = match lifetime {
        Some(l) => format!("it is stopped after {l:?}"),
        None => "it runs until it exits or is stopped".into(),
    };
    let wake = if service {
        "it survives headless exit; check readiness in a separate foreground call"
    } else if ctx.parent_session.is_none() {
        "a notice with its exit code and last output lines reaches you when it finishes, even after this turn ends"
    } else {
        "a notice with its exit code and last output lines reaches you when it finishes; jobs of a subagent are stopped when its turn ends"
    };
    let lp = display_path(&log);
    let kind = if service { "service" } else { "background" };
    let mut note = format!(
        "[{kind} job {id} started · process group {pgid} · output: {lp}]\nThe command runs in the background and {limit}; {wake}. Do not poll it. Read or grep its output file when you need it. If you have the `job` tool, call it with op `wait` only when you cannot continue without the result, and with op `stop` when the job is no longer needed."
    );
    if let Some(p) = &pattern {
        let _ = write!(
            note,
            "\nOutput lines matching `{p}` also reach you as notices while it runs."
        );
    }
    if tty {
        note.push_str(
            "\nIt runs in a terminal (TERM=dumb); the `job` tool, if you have it, sends it keystrokes with op `input`.",
        );
    }
    cap(json!({
        "title": command,
        "exit_code": null,
        "job_id": info.id,
        "output": note,
        "metadata": {"cwd": cwd_s, "truncated": false, "background": true, "jobId": id, "pgid": pgid, "logPath": lp, "tty": tty, "service": service, "notify": pattern},
    }))
}

/// Windows fallback: create `.hya/jobs` plainly, log to a kept temporary
/// directory when that fails.
#[cfg(not(unix))]
fn open_background_log(wd: &Path, name: &str) -> io::Result<(PathBuf, File)> {
    let dir = wd.join(".hya").join("jobs");
    let create = |dir: &Path| -> io::Result<(PathBuf, File)> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(name);
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(&path)?;
        Ok((path, file))
    };
    match create(&dir) {
        Ok(v) => Ok(v),
        Err(_) => {
            let tmp = private_tempdir("hya-bash-job-")?;
            let path = tmp.path().join(name);
            let file = OpenOptions::new()
                .append(true)
                .create_new(true)
                .open(&path)?;
            let _ = tmp.keep();
            Ok((path, file))
        }
    }
}

/// Creates `.hya/jobs/<name>` without following a symlink at any level. When
/// `.hya` or `.hya/jobs` cannot be opened that way, the log goes to a kept
/// owner-only temporary directory instead.
#[cfg(unix)]
fn open_background_log(wd: &Path, name: &str) -> io::Result<(PathBuf, File)> {
    let jobs = File::open(wd).and_then(|wd| open_dir_at(&open_dir_at(&wd, c".hya")?, c"jobs"));
    let Ok(dir) = jobs else {
        let tmp = private_tempdir("hya-bash-job-")?;
        let path = tmp.path().join(name);
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let _ = tmp.keep();
        return Ok((path, file));
    };
    let c_name = CString::new(name)?;
    let fd = cvt(unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_WRONLY
                | libc::O_APPEND
                | libc::O_CREAT
                | libc::O_EXCL
                | libc::O_NOFOLLOW
                | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    })?;
    // SAFETY: `fd` was just opened and is owned by nothing else.
    Ok((wd.join(".hya/jobs").join(name), unsafe {
        File::from_raw_fd(fd)
    }))
}

fn quoted(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
}

/// `capped`: the command wrote more than the `len` bytes kept.
fn read_output(path: &Path, len: u64, capped: bool) -> io::Result<String> {
    let (mut f, mut buf) = (File::open(path)?, Vec::new());
    debug_assert!(len > MAX_OUT);
    (&mut f).take(HEAD_OUT).read_to_end(&mut buf)?;
    let head = String::from_utf8_lossy(&buf).into_owned();
    buf.clear();
    f.seek(SeekFrom::Start(len - TAIL_OUT))?;
    f.take(TAIL_OUT).read_to_end(&mut buf)?;
    Ok(format!(
        "{head}\n[… {} bytes omitted here. {} {len} bytes are in {}. Search it with `grep`, or print a part with `sed -n` or `tail -c`.]\n{}",
        len - MAX_OUT,
        if capped { "The first" } else { "All" },
        quoted(path),
        String::from_utf8_lossy(&buf)
    ))
}

/// Windows fallback: write through a temporary name in `.hya/tool-output`
/// and rename into place, pruning by the timestamp in the file name.
#[cfg(not(unix))]
fn spill_output(src: impl io::Read, wd: &Path, len: u64) -> io::Result<PathBuf> {
    let dir = wd.join(".hya").join("tool-output");
    std::fs::create_dir_all(&dir)?;
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let name = format!(
        "tool_{ms}_{}_{}.txt",
        std::process::id(),
        NEXT_SPILL.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = dir.join(format!(".{name}.tmp"));
    let published = dir.join(&name);
    {
        let mut dst = File::create(&tmp)?;
        io::copy(&mut src.take(len), &mut dst)?;
    }
    if let Err(e) = std::fs::rename(&tmp, &published) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let cutoff = ms.saturating_sub(SPILL_RETENTION.as_millis());
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let old = name
                .strip_prefix("tool_")
                .and_then(|n| n.strip_suffix(".txt"))
                .and_then(|n| n.split('_').next())
                .and_then(|n| n.parse::<u128>().ok())
                .is_some_and(|t| t < cutoff);
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(published)
}

#[cfg(unix)]
fn spill_output(src: impl io::Read, wd: &Path, len: u64) -> io::Result<PathBuf> {
    // Step through `.hya/tool-output` by descriptor so a symlink at either level
    // cannot redirect the write or the pruning.
    let mut dir = File::open(wd)?;
    for name in [c".hya", c"tool-output"] {
        dir = open_dir_at(&dir, name)?;
    }
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let name = format!(
        "tool_{ms}_{}_{}.txt",
        std::process::id(),
        NEXT_SPILL.fetch_add(1, Ordering::Relaxed)
    );
    let (pub_c, tmp_c) = (
        CString::new(name.as_str())?,
        CString::new(format!(".{name}.tmp"))?,
    );
    let fd = cvt(unsafe {
        libc::openat(
            dir.as_raw_fd(),
            tmp_c.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    })?;
    // SAFETY: `fd` was just opened and is owned by nothing else.
    let mut dst = unsafe { File::from_raw_fd(fd) };
    if let Err(e) = io::copy(&mut src.take(len), &mut dst).and_then(|_| {
        drop(dst);
        cvt(unsafe {
            libc::renameat(
                dir.as_raw_fd(),
                tmp_c.as_ptr(),
                dir.as_raw_fd(),
                pub_c.as_ptr(),
            )
        })
    }) {
        unsafe { libc::unlinkat(dir.as_raw_fd(), tmp_c.as_ptr(), 0) };
        return Err(e);
    }
    let root = wd.join(".hya/tool-output");
    if let Err(e) = prune_spills(&dir, ms) {
        tracing::warn!("removing old bash output in {}: {e}", root.display());
    }
    Ok(root.join(name))
}

/// Opens directory `name` in `parent`, creating it if missing. Refuses a symlink.
#[cfg(unix)]
fn open_dir_at(parent: &File, name: &CStr) -> io::Result<File> {
    let open = || {
        cvt(unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })
    };
    let fd = match open() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Err(e) = cvt(unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o777) })
                && e.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e);
            }
            open()?
        }
        r => r?,
    };
    // SAFETY: `fd` was just opened and is owned by nothing else.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

/// Removes `tool_<ms>_*.txt` spill files in `dir` older than `SPILL_RETENTION`.
#[cfg(unix)]
fn prune_spills(dir: &File, now_ms: u128) -> io::Result<()> {
    let cutoff = now_ms.saturating_sub(SPILL_RETENTION.as_millis());
    let fd = cvt(unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) })?;
    // SAFETY: `fdopendir` takes ownership of `fd`; `closedir` below releases both.
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        let e = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(e);
    }
    let mut old = Vec::new();
    loop {
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        // SAFETY: `d_name` is NUL-terminated and valid until the next `readdir`.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let ms = name.to_str().ok().and_then(|n| {
            n.strip_prefix("tool_")?
                .strip_suffix(".txt")?
                .split('_')
                .next()?
                .parse::<u128>()
                .ok()
        });
        if ms.is_some_and(|ms| ms < cutoff) {
            old.push(name.to_owned());
        }
    }
    unsafe { libc::closedir(stream) };
    for name in old {
        cvt(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) })?;
    }
    Ok(())
}
