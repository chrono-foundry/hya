//! Standard `bash` tool for `hya-core`.

use super::process_group::{BudgetGroup, CaptureSummary, GroupOutcome};
use super::pty::Pty;
use super::{args, cap, check_cancel, ensure, resolve, workdir_normalized};
use crate::tool::jobs;
use crate::tool::{Action, Resource, ToolCtx, ToolError, deadline, path::display_path};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::os::unix::{fs::OpenOptionsExt as _, process::ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    LazyLock,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;

pub(super) const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_OUT: u64 = 30_000;
const HEAD_OUT: u64 = 10_000;
const TAIL_OUT: u64 = MAX_OUT - HEAD_OUT;
/// Foreground output kept on disk; a command that writes more is stopped.
const MAX_CAPTURE: u64 = 64 << 20;
/// Spill files older than this are removed when a new one is written.
const SPILL_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
static SHELL: LazyLock<PathBuf> = LazyLock::new(|| {
    std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("bash"))
                .find(|b| b.is_file())
        })
        .unwrap_or_else(|| PathBuf::from("sh"))
});
static NEXT_SPILL: AtomicU64 = AtomicU64::new(0);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    command: String,
    timeout: Option<u64>,
    cwd: Option<String>,
    #[serde(default)]
    background: bool,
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
        tty,
        notify,
    } = args(input)?;
    ensure!(
        timeout.is_none_or(|s| (1..=86_400).contains(&s)),
        "timeout must be between 1 and 86400 seconds"
    );
    ensure!(
        background || (!tty && notify.is_none()),
        "`tty` and `notify` apply only with `background: true`"
    );
    let notify = match notify.as_deref().filter(|n| !n.is_empty()) {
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
    let dl = deadline::current();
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
            timeout,
            tty,
            notify,
        };
        return start_background(ctx, command, &cwd, &wd, opts, dl).await;
    }
    let tmp = tempfile::Builder::new().prefix("hya-bash-").tempdir()?;
    let path = tmp.path().join("output");
    let file = OpenOptions::new()
        .append(true)
        .create_new(true)
        .open(&path)?;
    let mut proc = Command::new(SHELL.as_path());
    proc.arg("-c")
        .arg(&command)
        .current_dir(&cwd)
        .env("PYTHONUNBUFFERED", "1")
        .stdin(Stdio::null());
    let cancel = ctx.cancel.child_token();
    let guard = cancel.clone().drop_guard();
    let (outcome, CaptureSummary { len, capped }) = BudgetGroup::run(
        proc,
        dl,
        &cancel,
        tokio::time::sleep(limit),
        (file, MAX_CAPTURE),
    )
    .await?;
    let (mut output, spilled) = tokio::task::spawn_blocking(move || {
        let sp = if len > MAX_OUT {
            Some(spill_output(&path, &wd, len).unwrap_or_else(|_| {
                let _ = tmp.keep();
                path.clone()
            }))
        } else {
            None
        };
        Ok::<_, io::Error>((
            read_output(sp.as_deref().unwrap_or(&path), len, capped)?,
            sp,
        ))
    })
    .await
    .map_err(io::Error::other)??;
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
    let capture_stopped = matches!(outcome, GroupOutcome::CaptureLimit);
    let status = capped.then(|| {
        let mut note = format!(
            "The command wrote more than {MAX_CAPTURE} bytes of output. Only the first {MAX_CAPTURE} bytes were kept."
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
            let code = json!(st.code().or_else(|| st.signal().map(|s| 128 + s)));
            meta["exit"] = code.clone();
            json!({"title": command, "exit_code": code, "output": fmt_out(output, &format!("exit code: {code}")), "metadata": meta})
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
    cap(result)
}

struct Background {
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
        timeout,
        tty,
        notify,
    }: Background,
    dl: Option<&'static deadline::RunDeadline>,
) -> Result<Value, ToolError> {
    let session = ctx.session.ok_or_else(|| {
        ToolError::Input("background jobs need a session; run the command in the foreground".into())
    })?;
    let hub = jobs::hub();
    let id = hub.reserve_id(session).map_err(ToolError::Input)?;
    let dir = wd.join(".hya/jobs");
    let log = dir.join(format!("{id}.log"));
    let file = {
        let log = log.clone();
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&dir)?;
            OpenOptions::new()
                .append(true)
                .create_new(true)
                .mode(0o600)
                .open(&log)
        })
        .await
        .map_err(io::Error::other)??
    };
    let mut proc = Command::new(SHELL.as_path());
    proc.arg("-c")
        .arg(&command)
        .current_dir(cwd)
        .env("PYTHONUNBUFFERED", "1")
        .env("HYA_JOB_ID", &id);
    let pty = if tty {
        drop(file);
        Some(Pty::attach(&mut proc)?)
    } else {
        proc.process_group(0)
            .stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .stderr(file);
        None
    };
    let stop = tokio_util::sync::CancellationToken::new();
    let lifetime = timeout.map(Duration::from_secs);
    let (pgid, done) = BudgetGroup::spawn_background(proc, dl, stop.clone(), lifetime)?;
    let input = pty.map(|p| p.pump(&log)).transpose()?;
    let pattern = notify.as_ref().map(|r| r.as_str().to_owned());
    let cwd_s = display_path(cwd);
    let info = hub
        .register(jobs::NewJob {
            session,
            root: ctx.parent_session.is_none(),
            id: id.clone(),
            call: Some(ctx.operation.source_tool_call_id()),
            command: command.clone(),
            cwd: cwd_s.clone(),
            pgid,
            output_path: log.clone(),
            stop,
            done,
            sink: ctx.jobs.clone(),
            input,
            notify,
        })
        .await;
    let limit = match lifetime {
        Some(l) => format!("it is stopped after {l:?}"),
        None => "it runs until it exits or is stopped".into(),
    };
    let wake = if ctx.parent_session.is_none() {
        "a notice with its exit code and last output lines reaches you when it finishes, even after this turn ends"
    } else {
        "a notice with its exit code and last output lines reaches you when it finishes; jobs of a subagent are stopped when its turn ends"
    };
    let lp = display_path(&log);
    let mut note = format!(
        "[background job {id} started · process group {pgid} · output: {lp}]\nThe command runs in the background and {limit}; {wake}. Do not poll it. Read or grep its output file when you need it, call `job` with op `wait` only when you cannot continue without the result, and `job` with op `stop` when it is no longer needed."
    );
    if let Some(p) = &pattern {
        let _ = write!(
            note,
            "\nOutput lines matching `{p}` also reach you as notices while it runs."
        );
    }
    if tty {
        note.push_str(
            "\nIt runs in a terminal (TERM=dumb); send it keystrokes with `job` op `input`.",
        );
    }
    cap(json!({
        "title": command,
        "exit_code": null,
        "job_id": info.id,
        "output": note,
        "metadata": {"cwd": cwd_s, "truncated": false, "background": true, "jobId": id, "pgid": pgid, "logPath": lp, "tty": tty, "notify": pattern},
    }))
}

fn quoted(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
}

/// `capped`: the command wrote more than the `len` bytes kept.
fn read_output(path: &Path, len: u64, capped: bool) -> io::Result<String> {
    let (mut f, mut buf) = (File::open(path)?, Vec::new());
    if len <= MAX_OUT {
        f.take(len).read_to_end(&mut buf)?;
        return Ok(String::from_utf8_lossy(&buf).into_owned());
    }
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

fn spill_output(src: &Path, wd: &Path, len: u64) -> io::Result<PathBuf> {
    let root = wd.join(".hya/tool-output");
    std::fs::create_dir_all(&root)?;
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let name = format!(
        "tool_{ms}_{}_{}.txt",
        std::process::id(),
        NEXT_SPILL.fetch_add(1, Ordering::Relaxed)
    );
    let (pub_p, tmp_p) = (root.join(&name), root.join(format!(".{name}.tmp")));
    let mut dst = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp_p)?;
    if let Err(e) = io::copy(&mut File::open(src)?.take(len), &mut dst).and_then(|_| {
        drop(dst);
        std::fs::rename(&tmp_p, &pub_p)
    }) {
        let _ = std::fs::remove_file(&tmp_p);
        return Err(e);
    }
    if let Err(e) = prune_spills(&root, ms) {
        tracing::warn!("removing old bash output in {}: {e}", root.display());
    }
    Ok(pub_p)
}

/// Removes `tool_<ms>_*.txt` spill files older than `SPILL_RETENTION`.
fn prune_spills(root: &Path, now_ms: u128) -> io::Result<()> {
    let cutoff = now_ms.saturating_sub(SPILL_RETENTION.as_millis());
    for e in std::fs::read_dir(root)? {
        let e = e?;
        let ms = e.file_name().to_str().and_then(|n| {
            n.strip_prefix("tool_")?
                .strip_suffix(".txt")?
                .split('_')
                .next()?
                .parse::<u128>()
                .ok()
        });
        if ms.is_some_and(|ms| ms < cutoff) {
            std::fs::remove_file(e.path())?;
        }
    }
    Ok(())
}
