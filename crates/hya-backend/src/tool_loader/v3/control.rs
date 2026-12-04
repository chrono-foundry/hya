//! Host-owned run notices and subprocess registrations.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hya_native_v3_wire::domain::SessionId;
use hya_native_v3_wire::{dispatch, wire};
use hya_tool::deadline::{self, RunDeadline, Stage};
use prost::Message;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::ffi;
use super::rpc::{CallOptions, Incoming, Reply, lock, next_call_id};
use wire::host::DeadlineStage;

pub(super) const INTERFACES: [(&str, u32, u32); 2] = [
    (
        "hya.native.v3.host.DeadlineService",
        dispatch::INTERFACE_DEADLINE_SERVICE,
        dispatch::host::deadline_service::REVISION,
    ),
    (
        "hya.native.v3.host.BackgroundJobs",
        dispatch::INTERFACE_BACKGROUND_JOBS,
        dispatch::host::background_jobs::REVISION,
    ),
];

tokio::task_local! {
    pub(super) static RUN: Option<&'static RunDeadline>;
}

pub(super) fn current_run() -> Option<&'static RunDeadline> {
    RUN.try_with(|run| *run)
        .unwrap_or_else(|_| deadline::current())
}

fn nanos(duration: Duration) -> u64 {
    duration.as_nanos().try_into().unwrap_or(u64::MAX)
}

fn monotonic_ns() -> u64 {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // CLOCK_MONOTONIC is available on the Unix targets that load v3 libraries.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, time.as_mut_ptr()) },
        0
    );
    let time = unsafe { time.assume_init() };
    (time.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(time.tv_nsec as u64)
}

fn deadline_ns(run: &RunDeadline) -> u64 {
    let now = monotonic_ns();
    let elapsed = run.elapsed();
    now.saturating_add(nanos(run.budget().saturating_sub(elapsed)))
        .saturating_sub(nanos(elapsed.saturating_sub(run.budget())))
        .max(1)
}

pub(super) fn apply_run(options: &mut CallOptions, run: Option<&RunDeadline>) {
    if let Some(run) = run
        && options.deadline_mono_ns == 0
        && options.budget_ns == 0
    {
        options.deadline_mono_ns = deadline_ns(run);
        options.budget_ns = nanos(run.budget());
    }
}

#[derive(Clone)]
pub(super) struct Scope {
    pub session: Option<SessionId>,
    pub run: Option<&'static RunDeadline>,
    pub deadline_mono_ns: u64,
    pub stage: Option<Arc<super::rpc::EventStager>>,
    pub tool: Option<Arc<super::tool::ToolScope>>,
}

#[derive(Default)]
pub(super) struct Controls {
    pub scopes: Mutex<HashMap<u64, Scope>>,
    jobs: Mutex<Jobs>,
    shutdown: CancellationToken,
    changed: Notify,
}

#[derive(Default)]
struct Jobs {
    closed: bool,
    active: HashMap<u64, Job>,
}

struct Job {
    exit: CancellationToken,
    stop: CancellationToken,
    done: CancellationToken,
}

impl Controls {
    pub(super) async fn drain_jobs(&self) {
        lock(&self.jobs).closed = true;
        self.shutdown.cancel();
        loop {
            let changed = self.changed.notified();
            if lock(&self.jobs).active.is_empty() {
                return;
            }
            changed.await;
        }
    }

    pub(super) async fn dispatch(self: &Arc<Self>, call: Incoming, message: &[u8]) -> Reply {
        let result = match call.options.interface_id {
            dispatch::INTERFACE_DEADLINE_SERVICE => self.deadline(call, message),
            dispatch::INTERFACE_BACKGROUND_JOBS => self.background(call, message).await,
            _ => unreachable!("only built-in interfaces are routed here"),
        };
        match result {
            Ok(message) => Reply::new(ffi::STATUS_OK, message),
            Err(code) => Reply::new(code, vec![]),
        }
    }

    fn deadline(&self, call: Incoming, message: &[u8]) -> Result<Vec<u8>, ffi::StatusCode> {
        use wire::host::*;
        let encoding = call.options.encoding;
        let scope = lock(&self.scopes)
            .get(&call.options.context_token)
            .cloned()
            .ok_or(ffi::STATUS_PERMISSION_DENIED)?;
        match call.options.method_id {
            dispatch::DEADLINE_SERVICE_GET_WATERMARKS => {
                decode::<wire::Empty>(encoding, message)?;
                let response = scope
                    .run
                    .map_or_else(GetWatermarksResponse::default, |run| {
                        let at = |window| scope.deadline_mono_ns.saturating_sub(nanos(window));
                        GetWatermarksResponse {
                            stage: as_wire(run.stage()) as i32,
                            wrap_up_mono_ns: at(run.wrap_up_window()),
                            final_mono_ns: at(run.final_window()),
                            over_mono_ns: at(run.grace()),
                        }
                    });
                encode(encoding, &response)
            }
            dispatch::DEADLINE_SERVICE_TAKE_NOTICE => {
                decode::<wire::Empty>(encoding, message)?;
                let stage = scope
                    .run
                    .and_then(|run| scope.session.and_then(|session| run.take_notice(session)))
                    .map_or(DeadlineStage::Unspecified, as_wire);
                encode(
                    encoding,
                    &TakeNoticeResponse {
                        stage: stage as i32,
                    },
                )
            }
            dispatch::DEADLINE_SERVICE_MARK_NOTIFIED => {
                let request: MarkNotifiedRequest = decode(encoding, message)?;
                let stage = match request.stage() {
                    DeadlineStage::WrapUp => Stage::WrapUp,
                    DeadlineStage::Final | DeadlineStage::Over => Stage::Final,
                    _ => return Err(ffi::STATUS_INVALID_ARGUMENT),
                };
                if let (Some(run), Some(session)) = (scope.run, scope.session) {
                    run.mark_notified(session, stage);
                }
                encode(encoding, &wire::Empty {})
            }
            _ => Err(ffi::STATUS_UNIMPLEMENTED),
        }
    }

    async fn background(
        self: &Arc<Self>,
        call: Incoming,
        message: &[u8],
    ) -> Result<Vec<u8>, ffi::StatusCode> {
        use wire::host::*;
        let encoding = call.options.encoding;
        match call.options.method_id {
            dispatch::BACKGROUND_JOBS_REGISTER => {
                let request: RegisterJobRequest = decode(encoding, message)?;
                if request.program.is_empty() {
                    return Err(ffi::STATUS_INVALID_ARGUMENT);
                }
                let job = next_call_id().ok_or(ffi::STATUS_RESOURCE_EXHAUSTED)?;
                let mut jobs = lock(&self.jobs);
                if jobs.closed {
                    return Err(ffi::STATUS_UNAVAILABLE);
                }
                let (exit, completion) =
                    deadline::register_job(None).map_err(|_| ffi::STATUS_UNAVAILABLE)?;
                let mut child = tokio::process::Command::new(request.program)
                    .args(request.args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|error| match error.kind() {
                        std::io::ErrorKind::NotFound => ffi::STATUS_NOT_FOUND,
                        std::io::ErrorKind::PermissionDenied => ffi::STATUS_PERMISSION_DENIED,
                        std::io::ErrorKind::InvalidInput => ffi::STATUS_INVALID_ARGUMENT,
                        _ => ffi::STATUS_INTERNAL,
                    })?;
                // A just-spawned child has not been reaped, so it still has a PID.
                let pid = child.id().ok_or(ffi::STATUS_INTERNAL)?;
                let stop = CancellationToken::new();
                let done = CancellationToken::new();
                jobs.active.insert(
                    job,
                    Job {
                        exit: exit.clone(),
                        stop: stop.clone(),
                        done: done.clone(),
                    },
                );
                drop(jobs);
                let controls = Arc::clone(self);
                tokio::spawn(async move {
                    let stop_requested = async {
                        tokio::select! {
                            _ = exit.cancelled() => {},
                            _ = stop.cancelled() => {},
                            _ = controls.shutdown.cancelled() => {},
                        }
                    };
                    let result = tokio::select! {
                        biased;
                        _ = stop_requested => child.kill().await,
                        status = child.wait() => status.map(|_| ()),
                    };
                    drop(completion);
                    lock(&controls.jobs).active.remove(&job);
                    done.cancel();
                    controls.changed.notify_waiters();
                    if let Err(error) = result {
                        tracing::error!(job, %error, "reap native background job");
                    }
                });
                encode(encoding, &RegisterJobResponse { job, pid })
            }
            dispatch::BACKGROUND_JOBS_WAIT_FOR_CANCELLATION => {
                let request: JobRef = decode(encoding, message)?;
                let (exit, stop, done) = lock(&self.jobs)
                    .active
                    .get(&request.job)
                    .map(|job| (job.exit.clone(), job.stop.clone(), job.done.clone()))
                    .ok_or(ffi::STATUS_NOT_FOUND)?;
                tokio::select! {
                    _ = exit.cancelled() => {},
                    _ = stop.cancelled() => {},
                    _ = done.cancelled() => {},
                    _ = self.shutdown.cancelled() => {},
                    _ = call.cancelled() => return Err(ffi::STATUS_CANCELLED),
                }
                encode(encoding, &wire::Empty {})
            }
            dispatch::BACKGROUND_JOBS_COMPLETE => {
                let request: JobRef = decode(encoding, message)?;
                let done = lock(&self.jobs)
                    .active
                    .get(&request.job)
                    .map(|job| job.done.clone());
                if let Some(done) = done {
                    tokio::select! {
                        _ = done.cancelled() => {},
                        _ = call.cancelled() => return Err(ffi::STATUS_CANCELLED),
                    }
                }
                encode(encoding, &wire::Empty {})
            }
            dispatch::BACKGROUND_JOBS_CANCEL => {
                let request: CancelRequest = decode(encoding, message)?;
                let stop = lock(&self.jobs)
                    .active
                    .get(&request.job)
                    .map(|job| job.stop.clone());
                if let Some(stop) = &stop {
                    stop.cancel();
                }
                encode(
                    encoding,
                    &CancelResponse {
                        signalled: stop.is_some(),
                    },
                )
            }
            _ => Err(ffi::STATUS_UNIMPLEMENTED),
        }
    }
}

fn as_wire(stage: Stage) -> DeadlineStage {
    match stage {
        Stage::Normal => DeadlineStage::Normal,
        Stage::WrapUp => DeadlineStage::WrapUp,
        Stage::Final => DeadlineStage::Final,
        Stage::Over => DeadlineStage::Over,
    }
}

fn decode<T: Message + Default + serde::de::DeserializeOwned>(
    encoding: u32,
    input: &[u8],
) -> Result<T, ffi::StatusCode> {
    if encoding == ffi::ENCODING_PROTOBUF {
        T::decode(input).map_err(|_| ffi::STATUS_INVALID_ARGUMENT)
    } else {
        serde_json::from_slice(input).map_err(|_| ffi::STATUS_INVALID_ARGUMENT)
    }
}

fn encode<T: Message + serde::Serialize>(
    encoding: u32,
    output: &T,
) -> Result<Vec<u8>, ffi::StatusCode> {
    if encoding == ffi::ENCODING_PROTOBUF {
        Ok(output.encode_to_vec())
    } else {
        serde_json::to_vec(output).map_err(|_| ffi::STATUS_INTERNAL)
    }
}
