//! Unix process group supervision for Bash calls.

use std::io;
use std::os::unix::process::ExitStatusExt as _;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use hya_tool::ToolError;
use hya_tool::deadline::{self, RunDeadline};

const POLL_INTERVAL: Duration = Duration::from_millis(15);

/// Result of the foreground wait for a file-backed shell.
pub enum GroupOutcome {
    /// The shell completed within the foreground wait.
    Finished(ExitStatus),
    /// The run budget stopped the command.
    Stopped,
    /// The supervisor still owns this process group and its exit file.
    Yielded(u32),
}

#[cfg(target_os = "linux")]
struct ProcessGroup {
    pgid: u32,
    quiet_scan: Option<(Vec<(u32, u64)>, std::time::Instant)>,
}

#[cfg(target_os = "linux")]
impl ProcessGroup {
    fn members_quiet(&mut self) -> io::Result<bool> {
        // A fork can move the last live member past a directory iterator.
        // Keep the leader waitable until two polls agree on the identities left behind.
        let Some(zombies) = group_zombies(std::path::Path::new("/proc"), self.pgid)? else {
            self.quiet_scan = None;
            return Ok(false);
        };
        if let Some((previous, since)) = &self.quiet_scan
            && previous == &zombies
        {
            return Ok(since.elapsed() >= POLL_INTERVAL);
        }
        self.quiet_scan = Some((zombies, std::time::Instant::now()));
        Ok(false)
    }
}

/// A shell in its own process group. Normal completion follows the shell leader.
/// Forced stops retain the leader's PID until process group termination.
pub struct BudgetGroup {
    child: Child,
    pgid: u32,
    kill_on_drop: bool,
}

impl BudgetGroup {
    fn spawn(mut command: Command) -> io::Result<Self> {
        let child = command.process_group(0).spawn()?;
        let pgid = child
            .id()
            .ok_or_else(|| io::Error::other("spawned Bash has no PID"))?;
        Ok(Self {
            child,
            pgid,
            kill_on_drop: true,
        })
    }

    /// Run the shell and supervise it through any yield and exit-file rename.
    pub async fn run(
        command: Command,
        deadline: Option<&RunDeadline>,
        cancel: &CancellationToken,
        timer: tokio::time::Sleep,
        stop_on_timeout: bool,
        exit: PathBuf,
    ) -> Result<GroupOutcome, ToolError> {
        let (shutdown, registration) = deadline::register_job(deadline)?;
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let mut group = Self::spawn(command)?;
        let end = deadline.map(|d| tokio::time::Instant::now() + d.remaining());
        let cancel = cancel.child_token();
        let abandoned = cancel.clone().drop_guard();
        let (reply, result) = oneshot::channel();
        tokio::spawn(async move {
            let _registration = registration;
            let foreground = async {
                let status = tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        group.stop().await?;
                        return Err(ToolError::Cancelled);
                    }
                    () = shutdown.cancelled() => {
                        let status = group.try_wait()?;
                        if status.is_none() {
                            group.stop().await?;
                            return Err(ToolError::Cancelled);
                        }
                        status
                    }
                    status = group.wait_for_shell() => Some(status?),
                    () = timer => group.try_wait()?,
                };
                if let Some(status) = status {
                    Ok(GroupOutcome::Finished(status))
                } else if stop_on_timeout {
                    group.stop().await?;
                    Ok(GroupOutcome::Stopped)
                } else {
                    Ok(GroupOutcome::Yielded(group.pgid))
                }
            }
            .await;
            let yielded = matches!(foreground, Ok(GroupOutcome::Yielded(_)));
            let _ = reply.send(foreground);
            if yielded && let Err(error) = group.supervise(exit, cancel, shutdown, end).await {
                eprintln!("record Bash exit for group {}: {error}", group.pgid);
            }
        });
        let outcome = result.await.map_err(io::Error::other)?;
        abandoned.disarm();
        outcome
    }

    async fn wait_for_shell(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        self.kill_on_drop = false;
        Ok(status)
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.kill_on_drop = false;
        }
        Ok(status)
    }

    /// Kill group members and reap the shell. A writer outside the group can stay open.
    async fn stop(&mut self) -> io::Result<()> {
        if let Some(pgid) = self.child.id() {
            tokio::task::spawn_blocking(move || finish_group_termination(pgid))
                .await
                .map_err(io::Error::other)??;
            self.child.wait().await?;
        }
        self.kill_on_drop = false;
        Ok(())
    }

    async fn supervise(
        &mut self,
        path: PathBuf,
        cancel: CancellationToken,
        shutdown: CancellationToken,
        end: Option<tokio::time::Instant>,
    ) -> io::Result<()> {
        let timeout = async {
            match end {
                Some(end) => tokio::time::sleep_until(end).await,
                None => std::future::pending().await,
            }
        };
        let status = tokio::select! {
            biased;
            () = cancel.cancelled() => self.try_wait()?,
            () = shutdown.cancelled() => self.try_wait()?,
            () = timeout => self.try_wait()?,
            status = self.wait_for_shell() => Some(status?),
        };
        let code = if let Some(status) = status {
            status.code().or_else(|| status.signal().map(|s| 128 + s))
        } else {
            self.stop().await?;
            Some(128 + libc::SIGKILL)
        };
        let tmp = path.with_extension("tmp");
        tokio::fs::write(&tmp, format!("{}\n", serde_json::json!(code))).await?;
        tokio::fs::rename(tmp, path).await
    }
}

impl Drop for BudgetGroup {
    fn drop(&mut self) {
        if self.kill_on_drop && self.child.id().is_some() {
            let _ = kill_group(self.pgid);
        }
    }
}

/// Send SIGKILL to a shell's process group. Returns false once the group is absent.
pub fn kill_group(pgid: u32) -> io::Result<bool> {
    signal_group(pgid, libc::SIGKILL)
}

fn signal_group(pgid: u32, signal: libc::c_int) -> io::Result<bool> {
    let pgid = libc::pid_t::try_from(pgid)
        .ok()
        .filter(|&id| id > 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid Bash process group"))?;
    // SAFETY: the positive PGID designates the group created for this shell.
    if unsafe { libc::killpg(pgid, signal) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if signal == 0 && error.raw_os_error() == Some(libc::EPERM) {
        Ok(true)
    } else if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(error)
    }
}

#[cfg(not(target_os = "linux"))]
/// Observe the leader's exit without releasing its PID.
fn leader_exited(pgid: u32) -> io::Result<bool> {
    // SAFETY: waitid writes one siginfo_t. WNOWAIT leaves the child waitable;
    // WNOHANG leaves the signal number zero when no exit is available.
    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    if unsafe {
        libc::waitid(
            libc::P_PID,
            pgid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(info.si_signo == libc::SIGCHLD)
}

/// Terminate a group on a blocking worker while its leader still reserves its PGID.
/// A descendant can fork concurrently with SIGKILL.
pub fn finish_group_termination(pgid: u32) -> io::Result<()> {
    let until = std::time::Instant::now() + Duration::from_secs(2);
    #[cfg(target_os = "linux")]
    let mut group = ProcessGroup {
        pgid,
        quiet_scan: None,
    };
    loop {
        kill_group(pgid)?;
        #[cfg(target_os = "linux")]
        if group.members_quiet()? {
            return Ok(());
        }
        #[cfg(not(target_os = "linux"))]
        if leader_exited(pgid)? {
            kill_group(pgid)?;
            return Ok(());
        }
        if std::time::Instant::now() >= until {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Bash process group still present after SIGKILL",
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Return the zombie process identities, or None while any group member is live.
#[cfg(target_os = "linux")]
fn group_zombies(proc_root: &std::path::Path, pgid: u32) -> io::Result<Option<Vec<(u32, u64)>>> {
    let mut zombies = Vec::new();
    for entry in std::fs::read_dir(proc_root)? {
        let Some(entry) = still_present(entry)? else {
            continue;
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let path = entry.path();
        let leader = match proc_stat(&path) {
            Ok(Some(leader)) => leader,
            Ok(None) => continue,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => continue,
            Err(e) => return Err(e),
        };
        if leader.group != pgid {
            continue;
        }
        if !leader.dead {
            return Ok(None);
        }
        match has_live_threads(&path) {
            Ok(false) => {}
            Ok(true) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Ok(None),
            Err(e) => return Err(e),
        }
        zombies.push((pid, leader.start));
    }
    zombies.sort_unstable();
    Ok(Some(zombies))
}

#[cfg(target_os = "linux")]
fn has_live_threads(path: &std::path::Path) -> io::Result<bool> {
    // A worker thread can outlive the main thread.
    let Some(tasks) = ignore_vanished(std::fs::read_dir(path.join("task")))? else {
        return Ok(false);
    };
    for task in tasks {
        let Some(task) = ignore_vanished(task)? else {
            continue;
        };
        let task = task.path();
        if task.file_name() != path.file_name()
            && let Some(stat) = proc_stat(&task)?
            && !stat.dead
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(target_os = "linux")]
struct ProcStat {
    dead: bool,
    group: u32,
    start: u64,
}

#[cfg(target_os = "linux")]
fn proc_stat(path: &std::path::Path) -> io::Result<Option<ProcStat>> {
    let Some(stat) = ignore_vanished(std::fs::read(path.join("stat")))? else {
        return Ok(None);
    };
    // procfs can return EOF if the task exits between open and read.
    if stat.is_empty() {
        return Ok(None);
    }
    // comm may contain spaces, closing parentheses, and non-UTF8 bytes.
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid stat in {}", path.display()),
        )
    };
    let end = stat.iter().rposition(|&b| b == b')').ok_or_else(invalid)?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .map_err(|_| invalid())?
        .split_ascii_whitespace();
    let dead = matches!(fields.next(), Some("Z" | "X" | "x")); // field 3
    let group = fields
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid)?; // field 5
    let start = fields
        .nth(16)
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid)?; // field 22
    Ok(Some(ProcStat { dead, group, start }))
}

#[cfg(target_os = "linux")]
fn still_present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match ignore_vanished(result) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(None),
        result => result,
    }
}

#[cfg(target_os = "linux")]
fn ignore_vanished<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

#[cfg(all(test, target_os = "linux"))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn inaccessible_proc_entries_are_skipped() -> io::Result<()> {
        assert_eq!(
            still_present::<()>(Err(io::ErrorKind::PermissionDenied.into()))?,
            None
        );
        Ok(())
    }

    #[test]
    fn empty_proc_stat_from_a_vanished_task_is_skipped() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("group-scan-{}", hya_proto::SessionId::new()));
        fs::create_dir_all(root.join("42"))?;
        fs::write(root.join("42/stat"), "")?;
        let result = group_zombies(&root, 10);
        fs::remove_dir_all(root)?;
        assert_eq!(result?, Some(vec![]));
        Ok(())
    }

    #[test]
    fn restricted_sibling_does_not_hide_target_zombies() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("group-scan-{}", hya_proto::SessionId::new()));
        fs::create_dir_all(root.join("42/task"))?;
        let stat = |group| format!("42 (shell) Z 1 {group} {} 999 0", "0 ".repeat(16));
        fs::write(root.join("42/stat"), stat(10))?;
        let sibling = root.join("51");
        fs::create_dir(&sibling)?;
        fs::write(sibling.join("stat"), stat(51))?;
        fs::set_permissions(&sibling, fs::Permissions::from_mode(0o000))?;
        let result = group_zombies(&root, 10);
        fs::set_permissions(&sibling, fs::Permissions::from_mode(0o700))?;
        fs::remove_dir_all(root)?;
        assert_eq!(result?, Some(vec![(42, 999)]));
        Ok(())
    }

    #[test]
    fn zombie_process_is_quiet_only_after_its_last_thread_exits() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("group-scan-{}", hya_proto::SessionId::new()));
        let member = root.join("42");
        let worker = member.join("task/43");
        fs::create_dir_all(&worker)?;
        let stat = |state| {
            format!(
                "42 (name ) with spaces) {state} 1 10 {} 999 0",
                "0 ".repeat(16)
            )
        };
        fs::write(member.join("stat"), stat('Z'))?;
        fs::write(worker.join("stat"), stat('S'))?;
        assert_eq!(group_zombies(&root, 10)?, None);
        fs::write(worker.join("stat"), stat('X'))?;
        assert_eq!(group_zombies(&root, 10)?, Some(vec![(42, 999)]));
        fs::remove_dir_all(root)
    }
}
