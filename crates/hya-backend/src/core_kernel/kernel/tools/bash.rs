//! Standard `bash` tool for `hya-core`.

use super::process_group::{BudgetGroup, GroupOutcome};
use super::{args, cap, check_cancel, ensure, resolve, workdir_normalized};
use crate::tool::{Action, Resource, ToolCtx, ToolError, deadline, path::display_path};
use serde::Deserialize;
use serde_json::{Value, json};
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

const MAX_OUT: u64 = 30_000;
const HEAD_OUT: u64 = 10_000;
const TAIL_OUT: u64 = MAX_OUT - HEAD_OUT;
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
}

pub(super) async fn exec(ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
    check_cancel(ctx)?;
    let Args {
        command,
        timeout,
        cwd: req_cwd,
    } = args(input)?;
    ensure!(
        timeout.is_none_or(|s| (1..=86_400).contains(&s)),
        "timeout must be between 1 and 86400 seconds"
    );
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
    let requested = Duration::from_secs(timeout.unwrap_or(300));
    let dl = deadline::current();
    let (limit, capped) = match dl {
        Some(d) => {
            let bcap = (d.budget() / 5) * if timeout.is_some() { 2 } else { 1 };
            let (c, f) = d.cap(Some(requested.min(bcap)));
            let left = d.remaining();
            (c.min(left), f || left < c)
        }
        None => (requested, false),
    };
    if limit.is_zero() {
        let note = "The command was not started: the run's time budget has no time left.";
        return cap(
            json!({"title": command, "exit_code": null, "output": format!("[not started: {note}]"), "timed_out": note, "metadata": {"timedOut": true, "cwd": cwd_s, "truncated": false}}),
        );
    }
    let tmp = tempfile::Builder::new().prefix("hya-bash-").tempdir()?;
    let (path, exit) = (tmp.path().join("output"), tmp.path().join("exit_code"));
    let file = OpenOptions::new()
        .append(true)
        .create_new(true)
        .open(&path)?;
    let mut proc = Command::new(SHELL.as_path());
    proc.arg("-c")
        .arg(&command)
        .current_dir(&cwd)
        .env("PYTHONUNBUFFERED", "1")
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file);
    let cancel = ctx.cancel.child_token();
    let guard = cancel.clone().drop_guard();
    let outcome = BudgetGroup::run(
        proc,
        dl,
        &cancel,
        tokio::time::sleep(limit),
        capped,
        exit.clone(),
    )
    .await?;
    let yielded = matches!(outcome, GroupOutcome::Yielded(_));
    let (p, wd_c) = (path.clone(), wd.clone());
    let (output, spilled, trunc) = tokio::task::spawn_blocking(move || {
        let n = std::fs::metadata(&p)?.len();
        let sp = if yielded {
            let _ = tmp.keep();
            None
        } else if n > MAX_OUT {
            Some(spill_output(&p, &wd_c, n).unwrap_or_else(|_| {
                let _ = tmp.keep();
                p.clone()
            }))
        } else {
            None
        };
        Ok::<_, io::Error>((
            read_output(sp.as_deref().unwrap_or(&p), n)?,
            sp,
            n > MAX_OUT,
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
    let mut meta = json!({"cwd": cwd_s, "truncated": trunc});
    if let Some(sp) = spilled {
        meta["outputPath"] = json!(display_path(&sp));
    }
    cap(match outcome {
        GroupOutcome::Finished(st) => {
            let code = json!(st.code().or_else(|| st.signal().map(|s| 128 + s)));
            meta["exit"] = code.clone();
            json!({"title": command, "exit_code": code, "output": fmt_out(output, &format!("exit code: {code}")), "metadata": meta})
        }
        GroupOutcome::Stopped => {
            let note = format!(
                "The command was still running after {limit:?} (the run's time budget capped the timeout). Bash killed its process group."
            );
            meta["timedOut"] = json!(true);
            json!({"title": command, "exit_code": null, "output": fmt_out(output, &format!("stopped: {note}")), "timed_out": note, "metadata": meta})
        }
        GroupOutcome::Yielded(pgid) => {
            let reason = match (limit < requested, timeout.is_some()) {
                (true, true) => {
                    "the run's time budget lets one call with an explicit `timeout` wait at most two fifths of it"
                }
                (true, false) => {
                    "the run's time budget lets a default call wait at most a fifth of it; pass `timeout` in seconds to wait up to two fifths of the budget"
                }
                (false, true) => "the `timeout` this call passed",
                (false, false) => "the default; pass `timeout` in seconds to request a longer wait",
            };
            let (oq, eq) = (quoted(&path), quoted(&exit));
            let note = format!(
                "This call waited {limit:?} ({reason}). The command was still running then and was left running in the background as process group {pgid}; it was not stopped. All its output, what is shown above and whatever it prints from now on, goes to {oq}. Its exit code is written to {eq} when it finishes or the run stops it. To follow it, run for example `tail -n 20 {oq}` and `cat {eq}`. To wait again, sleep briefly in another call before reading the output. To stop it if it is no longer needed, run `kill -- -{pgid}`."
            );
            meta["stillRunning"] = json!(true);
            meta["pgid"] = json!(pgid);
            meta["outputPath"] = json!(display_path(&path));
            meta["exitPath"] = json!(display_path(&exit));
            json!({"title": command, "exit_code": null, "output": fmt_out(output, &format!("still running: {note}")), "still_running": note, "metadata": meta})
        }
    })
}

fn quoted(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
}

fn read_output(path: &Path, len: u64) -> io::Result<String> {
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
        "{head}\n[… {} bytes omitted here. All {len} bytes are in {}. Search it with `grep`, or print a part with `sed -n` or `tail -c`.]\n{}",
        len - MAX_OUT,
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
    Ok(pub_p)
}
