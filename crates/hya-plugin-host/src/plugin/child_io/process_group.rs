//! Process-group ownership and final cleanup, shared by the CLI and plugin
//! transports. Keeping the registry here makes cleanup independent of RPC.

use std::collections::BTreeSet;
use std::future::{Future, poll_fn};
use std::process::ExitStatus;
use std::sync::Mutex as StdMutex;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::plugin::sync::lock;

#[cfg(unix)]
type Pid = libc::pid_t;
#[cfg(not(unix))]
type Pid = u32;

/// `CREATE_NEW_PROCESS_GROUP` (winbase.h), via tokio's `creation_flags`.
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// A kill-on-close job object owning a spawned child's whole tree.
/// `killpg` has no Windows equivalent; terminating the job is the only
/// way to stop wrapper descendants (shims, shells) together with it.
/// If creation or assignment fails the child keeps plain child-only
/// kill semantics, exactly as before jobs were used.
#[cfg(windows)]
struct Job(windows_sys::Win32::Foundation::HANDLE);

// Job handles are thread-safe kernel objects; the raw HANDLE is not
// automatically Send, so state that ownership explicitly.
#[cfg(windows)]
unsafe impl Send for Job {}

#[cfg(windows)]
impl Job {
    fn assign(pid: u32) -> Option<Self> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return None;
        }
        let job = Self(handle);
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                    .unwrap_or(u32::MAX),
            )
        };
        if ok == 0 {
            return None;
        }
        let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
        if process.is_null() {
            return None;
        }
        let assigned = unsafe { AssignProcessToJobObject(handle, process) };
        unsafe {
            CloseHandle(process);
        }
        if assigned == 0 {
            return None;
        }
        Some(job)
    }

    fn terminate(&self) {
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

static CHILD_GROUPS: StdMutex<BTreeSet<Pid>> = StdMutex::new(BTreeSet::new());

/// Jobs by child pid, so `exit_with_child_cleanup` can terminate every
/// tree even though `process::exit` runs no `GroupChild` drops.
#[cfg(windows)]
static CHILD_JOBS: StdMutex<std::collections::BTreeMap<Pid, Job>> =
    StdMutex::new(std::collections::BTreeMap::new());

pub struct GroupChild(Child, #[cfg(target_os = "macos")] AtomicBool);

impl GroupChild {
    pub fn spawn(cmd: &mut Command) -> std::io::Result<Self> {
        let mut groups = lock(&CHILD_GROUPS);
        #[cfg(unix)]
        // SAFETY: the hook uses only async-signal-safe operations before exec.
        unsafe {
            cmd.pre_exec(|| {
                // Start a new process group and detach from the controlling terminal.
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
        }
        let child = cmd.kill_on_drop(true).spawn()?;
        let Some(pid) = child.id() else {
            unreachable!("a newly spawned child has a PID");
        };
        groups.insert(pid as Pid);
        #[cfg(windows)]
        if let Some(job) = Job::assign(pid) {
            lock(&CHILD_JOBS).insert(pid, job);
        }
        Ok(Self(
            child,
            #[cfg(target_os = "macos")]
            AtomicBool::new(false),
        ))
    }

    pub(super) fn id(&self) -> Option<u32> {
        self.0.id()
    }

    pub fn take_stdio(&mut self) -> (Option<ChildStdout>, Option<ChildStdin>) {
        (self.0.stdout.take(), self.0.stdin.take())
    }

    pub fn kill_group(&mut self) -> std::io::Result<()> {
        // Windows has no killpg: terminate the child's job (its whole
        // tree), falling back to the child alone when no job was assigned.
        #[cfg(windows)]
        {
            let job = self
                .id()
                .and_then(|pid| lock(&CHILD_JOBS).get(&pid).map(|job| job.terminate()));
            if job.is_some() {
                Ok(())
            } else {
                self.0.start_kill()
            }
        }
        #[cfg(not(windows))]
        {
            let Some(pid) = self.id() else {
                return Ok(());
            };
            let result = kill_group(pid as Pid);
            // On Darwin a second killpg can report EPERM for a dying group
            // between stop_now and terminate. Never mask a first signal failure.
            #[cfg(target_os = "macos")]
            match &result {
                Ok(()) => self.1.store(true, Ordering::Relaxed),
                Err(e)
                    if e.raw_os_error() == Some(libc::EPERM) && self.1.load(Ordering::Relaxed) =>
                {
                    return Ok(());
                }
                Err(_) => {}
            }
            result
        }
    }

    pub async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let Some(pid) = self.id() else {
            return self.0.wait().await;
        };
        let mut wait = std::pin::pin!(self.0.wait());
        poll_fn(|cx| {
            // Serialize reaping and removal so a forced exit cannot signal a reused PGID.
            let mut groups = lock(&CHILD_GROUPS);
            let result = wait.as_mut().poll(cx);
            if let std::task::Poll::Ready(Ok(_)) = result {
                groups.remove(&(pid as Pid));
                // Closing the job also ends any descendants that outlived
                // the child (kill-on-close), so drop it once reaped.
                #[cfg(windows)]
                lock(&CHILD_JOBS).remove(&(pid as Pid));
            }
            result
        })
        .await
    }
}

impl Drop for GroupChild {
    fn drop(&mut self) {
        if let Some(pid) = self.id() {
            let mut groups = lock(&CHILD_GROUPS);
            let _ = self.kill_group();
            groups.remove(&(pid as Pid));
            #[cfg(windows)]
            lock(&CHILD_JOBS).remove(&(pid as Pid));
        }
    }
}

pub fn exit_with_child_cleanup(code: i32) -> ! {
    // Hold the lock through exit to prevent another child from spawning after cleanup.
    let groups = lock(&CHILD_GROUPS);
    #[cfg(unix)]
    for &pgid in groups.iter() {
        let _ = kill_group(pgid);
    }
    #[cfg(windows)]
    for job in lock(&CHILD_JOBS).values() {
        job.terminate();
    }
    #[cfg(not(unix))]
    let _ = &groups;
    std::process::exit(code);
}

#[cfg(unix)]
fn kill_group(pgid: Pid) -> std::io::Result<()> {
    // SAFETY: killpg only sends a signal; it has no memory-safety preconditions.
    if unsafe { libc::killpg(pgid, libc::SIGKILL) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
