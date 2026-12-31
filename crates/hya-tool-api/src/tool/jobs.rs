//! What tools see of the background jobs of a session.
//!
//! The engine's registry owns the live process handles; the durable view is the
//! `JobStarted` / `JobFinished` / `JobNotified` events folded into
//! `SessionProjection::jobs`. The [`JobSink`] the engine attaches (passed on
//! `ToolCtx::jobs`) records those events and wakes an idle root session when
//! a job finishes or prints a line matching its `notify` pattern.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use hya_domain::domain::{Event, JobEndReason, ResidualProcess, SessionId, ToolCallId};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// The background jobs that tools start and control. The engine implements it.
pub trait JobRegistry: Send + Sync {
    /// Controls for detached tool calls, if the host has any.
    fn executions(&self) -> Option<&dyn ExecutionControl>;
    /// Reserve a fresh job id for `session`, or explain why no job may start.
    fn reserve_id(&self, session: SessionId) -> Result<String, String>;
    /// Register a spawned job, record `JobStarted`, and supervise its end.
    fn register(self: Arc<Self>, job: NewJob) -> BoxFuture<'static, JobInfo>;
    fn list(&self, session: SessionId) -> Vec<JobInfo>;
    /// Whether `id` names a job of `session`.
    fn owns(&self, session: SessionId, id: &str) -> bool;
    fn is_running(&self, session: SessionId, id: &str) -> bool;
    /// Whether any job of `session` still has processes, even after its shell exited.
    fn has_live_processes(&self, session: SessionId) -> bool;
    fn output_path(&self, session: SessionId, id: &str) -> Option<PathBuf>;
    /// Wait for the named jobs of `session` (by default, finite jobs, services
    /// with a notify pattern, and jobs with pending notices) until one
    /// finishes or prints a line matching its `notify` pattern, `timeout`
    /// passes, or `cancel` fires.
    fn wait<'a>(
        &'a self,
        session: SessionId,
        ids: Option<&'a [String]>,
        timeout: Duration,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, JobWait>;
    /// Type `text` into the terminal of job `id`.
    fn input<'a>(
        &'a self,
        session: SessionId,
        id: &'a str,
        text: String,
    ) -> BoxFuture<'a, Result<(), String>>;
    /// Stop the named jobs of `session` (all jobs for `None`) that still
    /// have processes, and wait briefly for their process groups to end.
    fn stop<'a>(
        &'a self,
        session: SessionId,
        ids: Option<&'a [String]>,
        reason: JobEndReason,
    ) -> BoxFuture<'a, Vec<JobInfo>>;
}

/// The registry of a context whose host runs no background jobs.
pub struct NoJobs;

impl JobRegistry for NoJobs {
    fn executions(&self) -> Option<&dyn ExecutionControl> {
        None
    }
    fn reserve_id(&self, _: SessionId) -> Result<String, String> {
        Err("this host runs no background jobs".into())
    }
    fn register(self: Arc<Self>, _: NewJob) -> BoxFuture<'static, JobInfo> {
        unreachable!("a job needs a reserved id")
    }
    fn list(&self, _: SessionId) -> Vec<JobInfo> {
        Vec::new()
    }
    fn owns(&self, _: SessionId, _: &str) -> bool {
        false
    }
    fn is_running(&self, _: SessionId, _: &str) -> bool {
        false
    }
    fn has_live_processes(&self, _: SessionId) -> bool {
        false
    }
    fn output_path(&self, _: SessionId, _: &str) -> Option<PathBuf> {
        None
    }
    fn wait<'a>(
        &'a self,
        _: SessionId,
        _: Option<&'a [String]>,
        _: Duration,
        _: &'a CancellationToken,
    ) -> BoxFuture<'a, JobWait> {
        Box::pin(async { JobWait::default() })
    }
    fn input<'a>(
        &'a self,
        _: SessionId,
        id: &'a str,
        _: String,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move { Err(format!("unknown job `{id}`")) })
    }
    fn stop<'a>(
        &'a self,
        _: SessionId,
        _: Option<&'a [String]>,
        _: JobEndReason,
    ) -> BoxFuture<'a, Vec<JobInfo>> {
        Box::pin(async { Vec::new() })
    }
}

/// The notices a wait delivered, which are not delivered again, with the
/// finished and still-running jobs it watched.
pub type JobWait = (Vec<String>, Vec<JobInfo>, Vec<JobInfo>);

/// Outcome of [`JobSink::wake`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeOutcome {
    /// A turn ran with the notice as its prompt.
    Ran,
    /// The session had an active turn; try again later.
    Busy,
    /// The turn could not start for another reason.
    Failed,
}

/// Host side of the job registry: durable events and idle wakes.
pub trait JobSink: Send + Sync {
    /// Append `event` to `session` and publish it.
    fn record(&self, session: SessionId, event: Event) -> BoxFuture<'static, ()>;
    /// Whether `session` has an active turn.
    fn busy(&self, session: SessionId) -> BoxFuture<'static, bool>;
    /// Run a turn on idle `session` with `prompt` as its user message.
    fn wake(&self, session: SessionId, prompt: String) -> BoxFuture<'static, WakeOutcome>;
    /// Whether finished jobs wake idle root sessions. Headless runs deliver
    /// notices themselves and turn this off.
    fn auto_wake(&self) -> bool {
        true
    }
    /// Turn idle wakes on or off where the sink supports it.
    fn set_auto_wake(&self, _on: bool) {}
}

/// Session-local controls for detached calls. Waiting does not consume notices.
pub trait ExecutionControl: Send + Sync {
    fn list_detached(&self, session: SessionId) -> Vec<ExecutionView>;
    fn request_stop(&self, session: SessionId, id: &str) -> bool;
    fn wait_detached<'a>(&'a self, session: SessionId, id: &'a str) -> BoxFuture<'a, ()>;
}

pub struct ExecutionView {
    pub id: String,
    pub tool: String,
    pub status: String,
}

/// A point-in-time view of one job.
#[derive(Clone, Debug)]
pub struct JobInfo {
    pub id: String,
    pub command: String,
    pub cwd: String,
    pub pgid: u32,
    pub output_path: PathBuf,
    pub elapsed: Duration,
    pub exit_code: Option<i32>,
    pub reason: Option<JobEndReason>,
    pub signal: Option<i32>,
    pub oom_killed: bool,
    pub residual_processes: Vec<ResidualProcess>,
    pub tty: bool,
    pub service: bool,
    pub notify: Option<String>,
}

impl JobInfo {
    #[must_use]
    pub fn running(&self) -> bool {
        self.reason.is_none()
    }
    #[must_use]
    pub fn status(&self) -> String {
        match (self.reason, self.exit_code, self.oom_killed) {
            (None, _, _) => "running".into(),
            (Some(JobEndReason::Exited), Some(c), true) => {
                format!("exited {c} (likely out of memory)")
            }
            (Some(JobEndReason::Exited), None, true) => "killed: likely out of memory".into(),
            (Some(JobEndReason::Exited), Some(c), false) => format!("exited {c}"),
            (Some(r), _, true) => format!("{} (likely out of memory)", r.as_str()),
            (Some(r), _, false) => r.as_str().into(),
        }
    }
}
/// How a job ended: the shell's exit code (`128 + signal` for a signal), if
/// known, the end reason, raw signal if terminated by signal, whether the OS
/// likely killed it for memory exhaustion (OOM), and any live residual
/// processes still running after the main shell exited.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobEnd {
    pub exit_code: Option<i32>,
    pub reason: JobEndReason,
    pub signal: Option<i32>,
    pub oom_killed: bool,
    pub residual_processes: Vec<ResidualProcess>,
}

impl JobEnd {
    /// Construct a `JobEnd` with default metadata (no signal, no OOM, no residual processes).
    #[must_use]
    pub fn simple(exit_code: Option<i32>, reason: JobEndReason) -> Self {
        Self {
            exit_code,
            reason,
            signal: None,
            oom_killed: false,
            residual_processes: Vec::new(),
        }
    }
}

/// Parameters of a newly spawned job.
pub struct NewJob {
    pub session: SessionId,
    pub root: bool,
    pub service: bool,
    pub id: String,
    pub call: Option<ToolCallId>,
    pub command: String,
    pub cwd: String,
    pub pgid: u32,
    pub output_path: PathBuf,
    pub stop: CancellationToken,
    /// Resolves when the shell exits or the job is killed.
    pub done: oneshot::Receiver<JobEnd>,
    /// Resolves (or closes) once supervision ends, with any processes that
    /// survived it. Until then `stop` still kills what the shell left behind.
    pub released: oneshot::Receiver<Vec<ResidualProcess>>,
    /// Host sink for this session's events and wakes, if any.
    pub sink: Option<Arc<dyn JobSink>>,
    /// Writer to the job's terminal, for a job started with `tty: true`.
    pub input: Option<std::fs::File>,
    /// Pattern whose matching output lines are delivered as notices.
    pub notify: Option<regex::Regex>,
}

/// Human-readable elapsed time such as `4s`, `2m05s`, or `1h03m`.
#[must_use]
pub fn fmt_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}
