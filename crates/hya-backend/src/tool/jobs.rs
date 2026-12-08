//! Session-scoped registry of background `bash` jobs.
//!
//! The registry owns the live process handles; the durable view is the
//! `JobStarted` / `JobFinished` / `JobNotified` events folded into
//! `SessionProjection::jobs`. The [`JobSink`] the engine attaches (passed on
//! `ToolCtx::jobs`) records those events and wakes an idle root session when
//! a job finishes.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{Event, JobEndReason, SessionId, ToolCallId, now_millis};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

/// Running jobs one session may hold at once.
pub const MAX_RUNNING_PER_SESSION: usize = 16;
const NOTICE_TAIL_LINES: usize = 20;
const NOTICE_TAIL_BYTES: u64 = 2_000;
const WAKE_RETRY: Duration = Duration::from_secs(1);
const STOP_WAIT: Duration = Duration::from_secs(5);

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
}

impl JobInfo {
    #[must_use]
    pub fn running(&self) -> bool {
        self.reason.is_none()
    }
    #[must_use]
    pub fn status(&self) -> String {
        match (self.reason, self.exit_code) {
            (None, _) => "running".into(),
            (Some(JobEndReason::Exited), Some(c)) => format!("exited {c}"),
            (Some(r), _) => r.as_str().into(),
        }
    }
}

struct Job {
    command: String,
    cwd: String,
    pgid: u32,
    output_path: PathBuf,
    started: Instant,
    ended: Option<Instant>,
    stop: CancellationToken,
    stop_reason: Option<JobEndReason>,
    end: Option<JobEnd>,
    notified: bool,
}

impl Job {
    fn info(&self, id: &str) -> JobInfo {
        JobInfo {
            id: id.to_owned(),
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            pgid: self.pgid,
            output_path: self.output_path.clone(),
            elapsed: self.ended.unwrap_or_else(Instant::now) - self.started,
            exit_code: self.end.and_then(|e| e.0),
            reason: self.end.map(|e| e.1),
        }
    }
}

#[derive(Default)]
struct SessionJobs {
    root: bool,
    waking: bool,
    sink: Option<Arc<dyn JobSink>>,
    jobs: BTreeMap<String, Job>,
}

/// Process-wide registry of background jobs, keyed by session.
pub struct JobHub {
    sessions: Mutex<HashMap<SessionId, SessionJobs>>,
    next: AtomicU64,
    changed: watch::Sender<u64>,
}

static HUB: LazyLock<JobHub> = LazyLock::new(JobHub::new);

/// The process-wide job registry.
#[must_use]
pub fn hub() -> &'static JobHub {
    &HUB
}

/// How a job ended: the shell's exit code (`128 + signal` for a signal), if
/// known, and the reason.
pub type JobEnd = (Option<i32>, JobEndReason);

/// Parameters of a newly spawned job.
pub struct NewJob {
    pub session: SessionId,
    pub root: bool,
    pub id: String,
    pub call: Option<ToolCallId>,
    pub command: String,
    pub cwd: String,
    pub pgid: u32,
    pub output_path: PathBuf,
    pub stop: CancellationToken,
    pub done: oneshot::Receiver<JobEnd>,
    /// Host sink for this session's events and wakes, if any.
    pub sink: Option<Arc<dyn JobSink>>,
}

impl JobHub {
    fn new() -> Self {
        Self {
            sessions: Mutex::default(),
            next: AtomicU64::new(0),
            changed: watch::channel(0).0,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, SessionJobs>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sink(&self, session: SessionId) -> Option<Arc<dyn JobSink>> {
        self.lock().get(&session).and_then(|s| s.sink.clone())
    }

    /// Reserve a fresh job id for `session`, or explain why no job may start.
    pub fn reserve_id(&self, session: SessionId) -> Result<String, String> {
        let map = self.lock();
        let running = map
            .get(&session)
            .map_or(0, |s| s.jobs.values().filter(|j| j.end.is_none()).count());
        if running >= MAX_RUNNING_PER_SESSION {
            return Err(format!(
                "this session already has {running} running background jobs (the limit is {MAX_RUNNING_PER_SESSION}); stop one with `job` before starting another"
            ));
        }
        loop {
            let n = self.next.fetch_add(1, Ordering::Relaxed);
            let mix = (now_millis() as u64 ^ (u64::from(std::process::id()) << 7))
                .wrapping_add(n.wrapping_mul(0x9E37_79B9))
                & 0xff_ffff;
            let id = format!("j{mix:06x}");
            if !map.values().any(|s| s.jobs.contains_key(&id)) {
                return Ok(id);
            }
        }
    }

    /// Register a spawned job, record `JobStarted`, and supervise its end.
    pub async fn register(&'static self, job: NewJob) -> JobInfo {
        let NewJob {
            session,
            root,
            id,
            call,
            command,
            cwd,
            pgid,
            output_path,
            stop,
            done,
            sink,
        } = job;
        let info = {
            let mut map = self.lock();
            let s = map.entry(session).or_default();
            s.root |= root;
            if sink.is_some() {
                s.sink = sink;
            }
            let j = Job {
                command: command.clone(),
                cwd: cwd.clone(),
                pgid,
                output_path: output_path.clone(),
                started: Instant::now(),
                ended: None,
                stop,
                stop_reason: None,
                end: None,
                notified: false,
            };
            let info = j.info(&id);
            s.jobs.insert(id.clone(), j);
            info
        };
        if let Some(sink) = self.sink(session) {
            sink.record(
                session,
                Event::JobStarted {
                    session,
                    id: id.clone(),
                    command,
                    cwd,
                    pgid,
                    output_path: output_path.display().to_string(),
                    call,
                },
            )
            .await;
        }
        tokio::spawn(async move {
            let end = done.await.unwrap_or((None, JobEndReason::Lost));
            self.finish(session, &id, end).await;
        });
        self.changed.send_modify(|g| *g += 1);
        info
    }

    async fn finish(&'static self, session: SessionId, id: &str, (code, reason): JobEnd) {
        let (reason, wake) = {
            let mut map = self.lock();
            let Some(s) = map.get_mut(&session) else {
                return;
            };
            let Some(j) = s.jobs.get_mut(id) else { return };
            let reason = match (reason, j.stop_reason) {
                (JobEndReason::Stopped, Some(r)) => r,
                (r, _) => r,
            };
            j.end = Some((code, reason));
            j.ended = Some(Instant::now());
            // A job stopped on request (by the model, an archive, a
            // subagent's turn end, or shutdown) needs no completion notice.
            j.notified |= j.stop_reason.is_some();
            let wake = s.root
                && !j.notified
                && !s.waking
                && s.sink.as_ref().is_some_and(|k| k.auto_wake());
            s.waking |= wake;
            (reason, wake)
        };
        if let Some(sink) = self.sink(session) {
            sink.record(
                session,
                Event::JobFinished {
                    session,
                    id: id.to_owned(),
                    exit_code: code,
                    reason,
                },
            )
            .await;
        }
        self.changed.send_modify(|g| *g += 1);
        if wake {
            tokio::spawn(self.wake_loop(session));
        }
    }

    async fn wake_loop(&'static self, session: SessionId) {
        let Some(sink) = self.sink(session) else {
            self.end_wake(session);
            return;
        };
        loop {
            if !self.has_pending(session) || !sink.auto_wake() {
                break;
            }
            if sink.busy(session).await {
                tokio::time::sleep(WAKE_RETRY).await;
                continue;
            }
            let Some((ids, text)) = self.take_pending(session) else {
                break;
            };
            match sink.wake(session, text).await {
                WakeOutcome::Ran => self.record_notified(session, ids).await,
                WakeOutcome::Busy => {
                    self.restore_pending(session, &ids);
                    tokio::time::sleep(WAKE_RETRY).await;
                }
                WakeOutcome::Failed => {
                    self.restore_pending(session, &ids);
                    break;
                }
            }
        }
        self.end_wake(session);
    }

    fn end_wake(&self, session: SessionId) {
        if let Some(s) = self.lock().get_mut(&session) {
            s.waking = false;
        }
    }

    fn has_pending(&self, session: SessionId) -> bool {
        self.lock()
            .get(&session)
            .is_some_and(|s| s.jobs.values().any(|j| j.end.is_some() && !j.notified))
    }

    fn take_pending(&self, session: SessionId) -> Option<(Vec<String>, String)> {
        let infos: Vec<JobInfo> = {
            let mut map = self.lock();
            let s = map.get_mut(&session)?;
            s.jobs
                .iter_mut()
                .filter(|(_, j)| j.end.is_some() && !j.notified)
                .map(|(id, j)| {
                    j.notified = true;
                    j.info(id)
                })
                .collect()
        };
        if infos.is_empty() {
            return None;
        }
        let text = infos
            .iter()
            .map(finished_notice)
            .collect::<Vec<_>>()
            .join("\n\n");
        Some((infos.into_iter().map(|i| i.id).collect(), text))
    }

    fn restore_pending(&self, session: SessionId, ids: &[String]) {
        if let Some(s) = self.lock().get_mut(&session) {
            for id in ids {
                if let Some(j) = s.jobs.get_mut(id) {
                    j.notified = false;
                }
            }
        }
    }

    async fn record_notified(&self, session: SessionId, ids: Vec<String>) {
        if let Some(sink) = self.sink(session) {
            for id in ids {
                sink.record(session, Event::JobNotified { session, id })
                    .await;
            }
        }
    }

    /// Take the completion notices not yet delivered for `session` and
    /// record them as delivered. Used to steer them into a tool result.
    pub async fn take_notices(&self, session: SessionId) -> Option<String> {
        let (ids, text) = self.take_pending(session)?;
        self.record_notified(session, ids).await;
        Some(text)
    }

    /// Jobs of `session`, oldest first.
    #[must_use]
    pub fn list(&self, session: SessionId) -> Vec<JobInfo> {
        let map = self.lock();
        let mut v: Vec<(Instant, JobInfo)> = map
            .get(&session)
            .map(|s| {
                s.jobs
                    .iter()
                    .map(|(id, j)| (j.started, j.info(id)))
                    .collect()
            })
            .unwrap_or_default();
        v.sort_by_key(|(t, _)| *t);
        v.into_iter().map(|(_, i)| i).collect()
    }

    /// Number of running jobs of `session`.
    #[must_use]
    pub fn running(&self, session: SessionId) -> usize {
        self.lock()
            .get(&session)
            .map_or(0, |s| s.jobs.values().filter(|j| j.end.is_none()).count())
    }

    /// Whether `session` has running jobs or undelivered completion notices.
    #[must_use]
    pub fn outstanding(&self, session: SessionId) -> bool {
        self.running(session) > 0 || self.has_pending(session)
    }

    /// Whether `id` names a job of `session`.
    #[must_use]
    pub fn owns(&self, session: SessionId, id: &str) -> bool {
        self.lock()
            .get(&session)
            .is_some_and(|s| s.jobs.contains_key(id))
    }

    /// Stop the named running jobs of `session` (all running jobs for
    /// `None`) and wait briefly for their process groups to end.
    pub async fn stop(
        &self,
        session: SessionId,
        ids: Option<&[String]>,
        reason: JobEndReason,
    ) -> Vec<JobInfo> {
        let targets: Vec<String> = {
            let mut map = self.lock();
            let Some(s) = map.get_mut(&session) else {
                return Vec::new();
            };
            s.jobs
                .iter_mut()
                .filter(|(id, j)| j.end.is_none() && ids.is_none_or(|w| w.contains(id)))
                .map(|(id, j)| {
                    j.stop_reason = Some(reason);
                    j.stop.cancel();
                    id.clone()
                })
                .collect()
        };
        if targets.is_empty() {
            return Vec::new();
        }
        let _ = self
            .wait_until(STOP_WAIT, &CancellationToken::new(), || {
                let map = self.lock();
                map.get(&session).is_none_or(|s| {
                    targets
                        .iter()
                        .all(|id| s.jobs.get(id).is_none_or(|j| j.end.is_some()))
                })
            })
            .await;
        let map = self.lock();
        let Some(s) = map.get(&session) else {
            return Vec::new();
        };
        targets
            .iter()
            .filter_map(|id| s.jobs.get(id).map(|j| j.info(id)))
            .collect()
    }

    /// A non-root session's turn ended: stop the jobs it started.
    pub async fn turn_ended(&self, session: SessionId) {
        let child = self.lock().get(&session).is_some_and(|s| !s.root);
        if child {
            self.stop(session, None, JobEndReason::Stopped).await;
        }
    }

    /// Stop every running job of every session.
    pub async fn stop_all(&self, reason: JobEndReason) {
        let sessions: Vec<SessionId> = self.lock().keys().copied().collect();
        futures::future::join_all(sessions.into_iter().map(|s| self.stop(s, None, reason))).await;
    }

    /// Wait until any of `ids` (every running job for `None`) of `session`
    /// finishes, `timeout` passes, or `cancel` fires. Returns the finished
    /// jobs among them whose notices were not yet delivered, and marks
    /// them delivered.
    pub async fn wait(
        &self,
        session: SessionId,
        ids: Option<&[String]>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Vec<JobInfo> {
        let watched: Vec<String> = {
            let map = self.lock();
            map.get(&session)
                .map(|s| {
                    s.jobs
                        .iter()
                        .filter(|(id, j)| match ids {
                            Some(w) => w.contains(id),
                            None => j.end.is_none() || !j.notified,
                        })
                        .map(|(id, _)| id.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        let ready = || {
            let map = self.lock();
            map.get(&session).is_none_or(|s| {
                watched.iter().any(|id| {
                    s.jobs
                        .get(id)
                        .is_some_and(|j| j.end.is_some() && !j.notified)
                }) || watched
                    .iter()
                    .all(|id| s.jobs.get(id).is_none_or(|j| j.end.is_some()))
            })
        };
        if !watched.is_empty() {
            let _ = self.wait_until(timeout, cancel, ready).await;
        }
        let infos: Vec<JobInfo> = {
            let mut map = self.lock();
            let Some(s) = map.get_mut(&session) else {
                return Vec::new();
            };
            watched
                .iter()
                .filter_map(|id| {
                    let j = s.jobs.get_mut(id)?;
                    (j.end.is_some() && !j.notified).then(|| {
                        j.notified = true;
                        j.info(id)
                    })
                })
                .collect()
        };
        self.record_notified(session, infos.iter().map(|i| i.id.clone()).collect())
            .await;
        infos
    }

    /// Wait for any change to the registry, up to `timeout`.
    pub async fn changed(&self, timeout: Duration) {
        let mut rx = self.changed.subscribe();
        let _ = tokio::time::timeout(timeout, rx.changed()).await;
    }

    async fn wait_until(
        &self,
        timeout: Duration,
        cancel: &CancellationToken,
        mut done: impl FnMut() -> bool,
    ) -> bool {
        let mut rx = self.changed.subscribe();
        let until = tokio::time::Instant::now() + timeout;
        loop {
            if done() {
                return true;
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return false,
                () = tokio::time::sleep_until(until) => return done(),
                r = rx.changed() => if r.is_err() { return done() },
            }
        }
    }
}

/// A turn of `session` ended. A subagent's jobs end with its turn.
pub fn turn_released(session: SessionId) {
    let child = hub()
        .lock()
        .get(&session)
        .is_some_and(|s| !s.root && s.jobs.values().any(|j| j.end.is_none()));
    if child && let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(hub().turn_ended(session));
    }
}

/// Stop the jobs of an archived session in the background.
pub fn stop_archived(session: SessionId) {
    if hub().running(session) > 0
        && let Ok(rt) = tokio::runtime::Handle::try_current()
    {
        rt.spawn(hub().stop(session, None, JobEndReason::Shutdown));
    }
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

fn one_line(cmd: &str) -> String {
    let first = cmd.lines().next().unwrap_or_default();
    let mut s: String = first.chars().take(200).collect();
    if s.len() < first.len() || cmd.lines().nth(1).is_some() {
        s.push_str(" …");
    }
    s
}

/// The completion notice for a finished job, with the end of its output.
#[must_use]
pub fn finished_notice(i: &JobInfo) -> String {
    let mut out = format!(
        "[BACKGROUND JOB {} FINISHED · {} · after {} · `{}`]\nFull output: {}",
        i.id,
        i.status(),
        fmt_elapsed(i.elapsed),
        one_line(&i.command),
        i.output_path.display()
    );
    if let Some(tail) = output_tail(&i.output_path) {
        if tail.trim().is_empty() {
            out.push_str(" (no output)");
        } else {
            let _ = write!(out, "\nLast lines:\n{}", tail.trim_end());
        }
    }
    out
}

/// The last lines of a job's output, bounded for notices.
#[must_use]
pub fn output_tail(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(NOTICE_TAIL_BYTES);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.take(NOTICE_TAIL_BYTES).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.lines().collect();
    let skip = lines.len().saturating_sub(NOTICE_TAIL_LINES)
        + usize::from(start > 0 && lines.len() <= NOTICE_TAIL_LINES);
    Some(lines[skip.min(lines.len())..].join("\n"))
}
