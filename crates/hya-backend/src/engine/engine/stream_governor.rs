use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hya_native_v3_wire::domain::SessionId;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::{SessionEngine, tool_completion::lock};
use crate::core_kernel::CoreError;
use crate::tool::{ResolvedTool, ToolError, ToolPermission};

const DEPTH_COUNT: usize = 3;
const HASHLINE_READERS: u32 = 32;

#[derive(Clone, Copy, Debug)]
pub struct DepthCapacity {
    pub streams: u32,
    pub steps: u32,
    pub tools: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct StreamGovernorPolicy {
    pub depths: [DepthCapacity; DEPTH_COUNT],
    pub queue_capacity: u32,
    pub wait_timeout: Duration,
    pub session_tools: u32,
}

impl Default for StreamGovernorPolicy {
    fn default() -> Self {
        let cpus = u32::try_from(
            std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(2),
        )
        .unwrap_or(2);
        let d0 = DepthCapacity {
            streams: 64,
            steps: 128,
            tools: 128,
        };
        let d1 = DepthCapacity {
            streams: cpus.saturating_mul(8).clamp(16, 256),
            steps: cpus.saturating_mul(12).clamp(24, 512),
            tools: cpus.saturating_mul(16).clamp(32, 512),
        };
        let d2 = DepthCapacity {
            streams: cpus.saturating_mul(6).clamp(12, 128),
            steps: cpus.saturating_mul(8).clamp(16, 256),
            tools: cpus.saturating_mul(12).clamp(24, 256),
        };
        Self {
            depths: [d0, d1, d2],
            queue_capacity: 4096,
            wait_timeout: Duration::from_secs(30),
            session_tools: 32,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AdmissionMetrics {
    pub admitted: u64,
    pub queued: u64,
    pub rejected: u64,
    pub timed_out: u64,
    pub active: u32,
    pub queue_depth: usize,
    pub wait_micros: u64,
    pub max_wait_micros: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DepthAdmissionMetrics {
    pub streams: AdmissionMetrics,
    pub steps: AdmissionMetrics,
    pub tools: AdmissionMetrics,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Resource {
    Step,
    Stream,
    Tool,
}

#[derive(Default)]
struct Pool {
    metrics: AdmissionMetrics,
    waiting: VecDeque<Arc<Notify>>,
    leaf_waiters: usize,
}

#[derive(Default)]
struct State {
    policy: StreamGovernorPolicy,
    pools: [[Pool; 3]; DEPTH_COUNT],
    session_counts: HashMap<SessionId, (u32, u32)>,
}

impl State {
    fn pool(&mut self, k: (usize, Resource)) -> &mut Pool {
        &mut self.pools[k.0][k.1 as usize]
    }
    fn cap(&self, k: (usize, Resource)) -> u32 {
        let t = self.policy.depths[k.0];
        match k.1 {
            Resource::Step => t.steps,
            Resource::Stream => t.streams,
            Resource::Tool => t.tools,
        }
    }
}

#[derive(Default)]
pub(super) struct StreamGovernor(Mutex<State>, Notify);

impl StreamGovernor {
    pub(super) async fn admit_turn_resource(
        self: &Arc<Self>,
        r: Resource,
        d: u32,
        c: &CancellationToken,
    ) -> Result<Permit, CoreError> {
        self.acquire(r, d, c).await.map_err(map_err)
    }

    async fn acquire(
        self: &Arc<Self>,
        r: Resource,
        d: u32,
        c: &CancellationToken,
    ) -> Result<Permit, ToolError> {
        if c.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let dl = tokio::time::Instant::now() + lock(&self.0).policy.wait_timeout;
        self.redeem(self.enter(pool_key(r, d)?)?, dl, c).await
    }

    pub(super) async fn redeem_step(
        self: &Arc<Self>,
        res: StepReservation,
        c: &CancellationToken,
    ) -> Result<Permit, CoreError> {
        self.redeem(res.entry, res.deadline, c)
            .await
            .map_err(map_err)
    }

    fn enter(self: &Arc<Self>, key: (usize, Resource)) -> Result<Entry, ToolError> {
        let mut st = lock(&self.0);
        let (cap, qcap) = (st.cap(key), st.policy.queue_capacity as usize);
        let pool = st.pool(key);
        if pool.waiting.is_empty() && pool.metrics.active < cap {
            return Ok(Entry::Granted(self.grant(pool, key, None)));
        }
        if pool.waiting.len() >= qcap {
            return Err(reject(pool, key, "queue full"));
        }
        let signal = Arc::new(Notify::new());
        pool.waiting.push_back(signal.clone());
        pool.metrics.queued += 1;
        Ok(Entry::Queued(Waiter {
            gov: self.clone(),
            key,
            signal,
            started: Instant::now(),
        }))
    }

    async fn redeem(
        self: &Arc<Self>,
        entry: Entry,
        dl: tokio::time::Instant,
        c: &CancellationToken,
    ) -> Result<Permit, ToolError> {
        let Entry::Queued(w) = entry else {
            let Entry::Granted(p) = entry else {
                unreachable!()
            };
            return Ok(p);
        };
        let fut = async {
            loop {
                w.signal.notified().await;
                let mut st = lock(&self.0);
                let cap = st.cap(w.key);
                let pool = st.pool(w.key);
                if pool.metrics.active < cap
                    && pool
                        .waiting
                        .front()
                        .is_some_and(|h| Arc::ptr_eq(h, &w.signal))
                {
                    return self.grant(pool, w.key, None);
                }
            }
        };
        tokio::select! {
            biased;
            () = c.cancelled() => Err(ToolError::Cancelled),
            r = tokio::time::timeout_at(dl, fut) => match r {
                Ok(p) => Ok(p),
                Err(_) => {
                    let mut st = lock(&self.0);
                    let p = st.pool(w.key);
                    p.metrics.timed_out += 1;
                    Err(reject(p, w.key, "admission timed out"))
                }
            }
        }
    }

    pub(super) fn step_tool_capacity(&self, d: u32, hr: bool) -> usize {
        let st = lock(&self.0);
        let c = st
            .policy
            .session_tools
            .min(st.policy.depths[d as usize].tools);
        (if hr { c.min(HASHLINE_READERS) } else { c }) as usize
    }

    pub(super) fn orchestrates(t: &ResolvedTool) -> bool {
        !t.is_hashline_reader()
            && (t.permission == ToolPermission::Task
                || matches!(t.tool.name(), "wait" | "workflow" | "code-mode__run"))
    }

    pub(super) fn leaf(
        self: &Arc<Self>,
        tool: &ResolvedTool,
        s: SessionId,
        d: u32,
        take: bool,
    ) -> Result<Option<Permit>, ToolError> {
        if Self::orchestrates(tool) {
            return Ok(None);
        }
        let (key, hr) = (pool_key(Resource::Tool, d)?, tool.is_hashline_reader());
        let mut st = lock(&self.0);
        let (cap, (sc, hc)) = (
            st.cap(key),
            st.session_counts.get(&s).copied().unwrap_or((0, 0)),
        );
        let (sf, hf) = (sc >= st.policy.session_tools, hr && hc >= HASHLINE_READERS);
        let pool = st.pool(key);
        if hf {
            return Err(reject(
                pool,
                key,
                "hashline session reader capacity exhausted",
            ));
        }
        if pool.metrics.active >= cap || sf {
            return Err(reject(pool, key, "leaf execution capacity exhausted"));
        }
        if !take {
            return Ok(None);
        }
        let mut p = self.grant(pool, key, Some(s));
        let c = st.session_counts.entry(s).or_default();
        c.0 += 1;
        if hr {
            c.1 += 1;
            p.hr = true;
        }
        Ok(Some(p))
    }

    pub(super) async fn acquire_leaf(
        self: &Arc<Self>,
        tool: &ResolvedTool,
        s: SessionId,
        d: u32,
        cancel: &CancellationToken,
    ) -> Result<Option<Permit>, ToolError> {
        if Self::orchestrates(tool) {
            return Ok(None);
        }
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let (key, hr) = (pool_key(Resource::Tool, d)?, tool.is_hashline_reader());
        let mut waiting: Option<LeafWaiter> = None;
        let mut deadline: Option<tokio::time::Instant> = None;
        loop {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let notified = self.1.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = lock(&self.0);
                let (cap, qcap, timeout, session_tools) = (
                    st.cap(key),
                    st.policy.queue_capacity as usize,
                    st.policy.wait_timeout,
                    st.policy.session_tools,
                );
                let (sc, hc) = st.session_counts.get(&s).copied().unwrap_or((0, 0));
                let pool = st.pool(key);
                if pool.metrics.active < cap && sc < session_tools && (!hr || hc < HASHLINE_READERS)
                {
                    let mut p = self.grant(pool, key, Some(s));
                    let c = st.session_counts.entry(s).or_default();
                    c.0 += 1;
                    if hr {
                        c.1 += 1;
                        p.hr = true;
                    }
                    return Ok(Some(p));
                }
                if waiting.is_none() {
                    if pool.waiting.len() + pool.leaf_waiters >= qcap {
                        return Err(reject(pool, key, "queue full"));
                    }
                    pool.leaf_waiters += 1;
                    pool.metrics.queued += 1;
                    waiting = Some(LeafWaiter {
                        gov: self.clone(),
                        key,
                        started: Instant::now(),
                    });
                    deadline = Some(tokio::time::Instant::now() + timeout);
                }
            }
            let dl = deadline.unwrap_or_else(tokio::time::Instant::now);
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(ToolError::Cancelled),
                r = tokio::time::timeout_at(dl, notified) => {
                    if r.is_err() {
                        let mut st = lock(&self.0);
                        let p = st.pool(key);
                        p.metrics.timed_out += 1;
                        return Err(reject(p, key, "leaf admission timed out"));
                    }
                }
            }
        }
    }

    fn grant(
        self: &Arc<Self>,
        pool: &mut Pool,
        key: (usize, Resource),
        session: Option<SessionId>,
    ) -> Permit {
        pool.metrics.admitted += 1;
        pool.metrics.active += 1;
        Permit {
            gov: self.clone(),
            key,
            session,
            hr: false,
        }
    }
}

struct LeafWaiter {
    gov: Arc<StreamGovernor>,
    key: (usize, Resource),
    started: Instant,
}

impl Drop for LeafWaiter {
    fn drop(&mut self) {
        let mut st = lock(&self.gov.0);
        let pool = st.pool(self.key);
        pool.leaf_waiters = pool.leaf_waiters.saturating_sub(1);
        let us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        pool.metrics.wait_micros = pool.metrics.wait_micros.saturating_add(us);
        pool.metrics.max_wait_micros = pool.metrics.max_wait_micros.max(us);
    }
}

fn map_err(e: ToolError) -> CoreError {
    match e {
        ToolError::Cancelled => CoreError::Cancelled,
        o => o.into(),
    }
}

fn pool_key(r: Resource, d: u32) -> Result<(usize, Resource), ToolError> {
    ((d as usize) < DEPTH_COUNT)
        .then_some((d as usize, r))
        .ok_or_else(|| ToolError::Overloaded(format!("unsupported admission depth {d}")))
}

fn reject(pool: &mut Pool, k: (usize, Resource), reason: &str) -> ToolError {
    pool.metrics.rejected += 1;
    ToolError::Overloaded(format!("{:?} at depth {}: {reason}", k.1, k.0))
}

pub(super) struct Permit {
    gov: Arc<StreamGovernor>,
    key: (usize, Resource),
    session: Option<SessionId>,
    hr: bool,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let notify_leaf = {
            let mut st = lock(&self.gov.0);
            let pool = st.pool(self.key);
            pool.metrics.active -= 1;
            if let Some(w) = pool.waiting.front() {
                w.notify_one();
            }
            let notify_leaf = self.key.1 == Resource::Tool && pool.leaf_waiters > 0;
            if let Some(s) = self.session
                && let Some(c) = st.session_counts.get_mut(&s)
            {
                c.0 -= 1;
                if self.hr {
                    c.1 -= 1;
                }
                if c.0 == 0 && c.1 == 0 {
                    st.session_counts.remove(&s);
                }
            }
            notify_leaf
        };
        if notify_leaf {
            self.gov.1.notify_waiters();
        }
    }
}

enum Entry {
    Granted(Permit),
    Queued(Waiter),
}

pub struct StepReservation {
    entry: Entry,
    deadline: tokio::time::Instant,
}

impl fmt::Debug for StepReservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.entry {
            Entry::Granted(_) => "StepReservation::Granted",
            Entry::Queued(_) => "StepReservation::Queued",
        })
    }
}

struct Waiter {
    gov: Arc<StreamGovernor>,
    key: (usize, Resource),
    signal: Arc<Notify>,
    started: Instant,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        let mut st = lock(&self.gov.0);
        let pool = st.pool(self.key);
        let head = pool
            .waiting
            .front()
            .is_some_and(|h| Arc::ptr_eq(h, &self.signal));
        if head {
            pool.waiting.pop_front();
        } else {
            pool.waiting.retain(|s| !Arc::ptr_eq(s, &self.signal));
        }
        let us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        pool.metrics.wait_micros = pool.metrics.wait_micros.saturating_add(us);
        pool.metrics.max_wait_micros = pool.metrics.max_wait_micros.max(us);
        if head && let Some(w) = pool.waiting.front() {
            w.notify_one();
        }
    }
}

impl SessionEngine {
    pub async fn admit_unbound_stream(
        &self,
        c: &CancellationToken,
    ) -> Result<impl Drop + Send + use<>, ToolError> {
        let d = match super::turn_gate::held_session() {
            Some(s) => self
                .session_lineage(s)
                .await
                .map_err(|e| ToolError::Other(e.to_string()))?
                .1
                .max(1),
            None => 1,
        };
        self.stream_governor.acquire(Resource::Stream, d, c).await
    }

    pub async fn reserve_turn_step(&self, s: SessionId) -> Result<StepReservation, CoreError> {
        let d = self.session_lineage(s).await?.1;
        let dl = tokio::time::Instant::now() + lock(&self.stream_governor.0).policy.wait_timeout;
        Ok(StepReservation {
            entry: self.stream_governor.enter(pool_key(Resource::Step, d)?)?,
            deadline: dl,
        })
    }

    pub fn configure_stream_governor(&self, policy: StreamGovernorPolicy) -> Result<(), CoreError> {
        if policy
            .depths
            .iter()
            .any(|d| d.streams == 0 || d.steps == 0 || d.tools == 0)
            || policy.session_tools == 0
            || policy.wait_timeout.is_zero()
        {
            return Err(CoreError::Invalid(
                "stream, step, tool, per-session tool, and wait timeout limits must be positive"
                    .into(),
            ));
        }
        {
            let mut st = lock(&self.stream_governor.0);
            st.policy = policy;
            for p in st.pools.iter().flatten() {
                if let Some(w) = p.waiting.front() {
                    w.notify_one();
                }
            }
        }
        self.stream_governor.1.notify_waiters();
        Ok(())
    }

    pub fn stream_governor_metrics(&self) -> [DepthAdmissionMetrics; DEPTH_COUNT] {
        lock(&self.stream_governor.0).pools.each_ref().map(|p| {
            let r = |x: Resource| AdmissionMetrics {
                queue_depth: p[x as usize].waiting.len() + p[x as usize].leaf_waiters,
                ..p[x as usize].metrics
            };
            DepthAdmissionMetrics {
                streams: r(Resource::Stream),
                steps: r(Resource::Step),
                tools: r(Resource::Tool),
            }
        })
    }
}
