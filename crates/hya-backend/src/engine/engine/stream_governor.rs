use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use hya_native_v3_wire::domain::SessionId;
use hya_tool::{ResolvedTool, ToolError, ToolPermission};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::SessionEngine;

const DEPTH_COUNT: usize = 3;
// ABI v2 hashline shares an eight-target snapshot cache (HT-17.1).
const HASHLINE_SESSION_READERS: u32 = 8;

/// Process capacity for sessions at one recursion depth.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DepthCapacity {
    /// Concurrent model streams.
    pub streams: u32,
    /// Steps from admission through completion of their tool batch.
    pub steps: u32,
    /// Concurrent leaf tool executions.
    pub tools: u32,
}

/// Host admission policy. The process ceiling is the sum of the depth capacities.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StreamGovernorPolicy {
    /// Capacity indexed by recursion depth (0, 1, 2).
    pub depths: [DepthCapacity; DEPTH_COUNT],
    /// Waiting slots per depth, independently for steps and streams.
    pub queue_capacity: u32,
    /// Maximum time spent waiting for one step or stream permit.
    pub wait_timeout: Duration,
    /// Concurrent leaf executions in one session.
    pub session_tools: u32,
}

impl Default for StreamGovernorPolicy {
    fn default() -> Self {
        Self {
            depths: [
                DepthCapacity {
                    streams: 28,
                    steps: 56,
                    tools: 28,
                },
                DepthCapacity {
                    streams: 50,
                    steps: 100,
                    tools: 50,
                },
                DepthCapacity {
                    streams: 50,
                    steps: 100,
                    tools: 50,
                },
            ],
            queue_capacity: 1024,
            wait_timeout: Duration::from_secs(30),
            session_tools: 8,
        }
    }
}

impl StreamGovernorPolicy {
    /// Validate policy supplied through startup configuration or the host control plane.
    pub(crate) fn validate(&self) -> Result<(), crate::core::CoreError> {
        if self
            .depths
            .iter()
            .any(|d| d.streams == 0 || d.steps == 0 || d.tools == 0)
            || self.session_tools == 0
            || self.wait_timeout.is_zero()
        {
            return Err(crate::core::CoreError::Invalid(
                "stream, step, tool, per-session tool, and wait timeout limits must be positive"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// Counters and current occupancy for one admission pool, since engine creation.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AdmissionMetrics {
    /// Permits granted.
    pub admitted: u64,
    /// Requests that entered the queue, including those later admitted.
    pub queued: u64,
    /// Capacity rejections, including timeouts.
    pub rejected: u64,
    /// Requests that exhausted their queue wait.
    pub timed_out: u64,
    /// Permits held now.
    pub active: u32,
    /// Requests queued now.
    #[cfg(test)]
    pub queue_depth: usize,
    /// Cumulative time in queue, including cancelled and timed-out waits.
    pub wait_micros: u64,
    /// Longest completed time in queue.
    pub max_wait_micros: u64,
}

/// Stream, step and tool metrics at one depth.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DepthAdmissionMetrics {
    /// Stream pool.
    pub streams: AdmissionMetrics,
    /// Step pool.
    pub steps: AdmissionMetrics,
    /// Leaf tool pool.
    pub tools: AdmissionMetrics,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Resource {
    Step,
    Stream,
    Tool,
}

#[derive(Clone, Copy)]
struct PoolKey {
    depth: usize,
    resource: Resource,
}

#[derive(Default)]
struct Pool {
    metrics: AdmissionMetrics,
    waiting: VecDeque<Arc<Notify>>,
    pending: u32,
}

impl Pool {
    fn wake_head(&self) {
        if let Some(waiter) = self.waiting.front() {
            waiter.notify_one();
        }
    }
}

struct State {
    policy: StreamGovernorPolicy,
    pools: [[Pool; 3]; DEPTH_COUNT],
    session_tools: HashMap<SessionId, u32>,
    hashline_readers: HashMap<SessionId, u32>,
}

impl State {
    fn pool(&mut self, key: PoolKey) -> &mut Pool {
        &mut self.pools[key.depth][key.resource as usize]
    }

    fn capacity(&self, key: PoolKey) -> u32 {
        let tier = self.policy.depths[key.depth];
        match key.resource {
            Resource::Step => tier.steps,
            Resource::Stream => tier.streams,
            Resource::Tool => tier.tools,
        }
    }
}

pub(super) struct StreamGovernor {
    state: Mutex<State>,
    host_owned: AtomicBool,
}

impl Default for StreamGovernor {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                policy: StreamGovernorPolicy::default(),
                pools: Default::default(),
                session_tools: HashMap::new(),
                hashline_readers: HashMap::new(),
            }),
            host_owned: AtomicBool::new(false),
        }
    }
}

impl StreamGovernor {
    pub(super) fn uses_legacy_permits(&self) -> bool {
        !self.host_owned.load(Ordering::Acquire)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) async fn admit_turn_resource(
        self: &Arc<Self>,
        resource: Resource,
        depth: u32,
        cancel: &CancellationToken,
    ) -> Result<Permit, crate::core::CoreError> {
        self.acquire(resource, depth, cancel)
            .await
            .map_err(|error| match error {
                ToolError::Cancelled => crate::core::CoreError::Cancelled,
                other => other.into(),
            })
    }

    async fn acquire(
        self: &Arc<Self>,
        resource: Resource,
        depth: u32,
        cancel: &CancellationToken,
    ) -> Result<Permit, ToolError> {
        let deadline = self.deadline();
        self.acquire_until(resource, depth, cancel, deadline, false)
            .await
    }

    fn reserve_step(self: &Arc<Self>, depth: u32) -> Result<StepReservation, ToolError> {
        let deadline = self.deadline();
        let entry = self.enter(pool_key(Resource::Step, depth)?, false)?;
        Ok(StepReservation { entry, deadline })
    }

    pub(super) async fn redeem_step(
        self: &Arc<Self>,
        reservation: StepReservation,
        cancel: &CancellationToken,
    ) -> Result<Permit, crate::core::CoreError> {
        let StepReservation { entry, deadline } = reservation;
        match entry {
            Entry::Granted(permit) => Ok(permit),
            Entry::Queued(waiter) => {
                self.wait(waiter, cancel, deadline, false)
                    .await
                    .map_err(|error| match error {
                        ToolError::Cancelled => crate::core::CoreError::Cancelled,
                        other => other.into(),
                    })
            }
        }
    }

    fn deadline(&self) -> tokio::time::Instant {
        tokio::time::Instant::now() + self.state().policy.wait_timeout
    }

    pub(super) async fn admit_stream_with<T>(
        self: &Arc<Self>,
        depth: u32,
        cancel: &CancellationToken,
        legacy: impl Future<Output = Result<T, crate::core::CoreError>>,
    ) -> Result<(Permit, T), crate::core::CoreError> {
        let deadline = self.deadline();
        let mut permit = self
            .acquire_until(Resource::Stream, depth, cancel, deadline, true)
            .await
            .map_err(|error| match error {
                ToolError::Cancelled => crate::core::CoreError::Cancelled,
                other => other.into(),
            })?;
        let started = Instant::now();
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(crate::core::CoreError::Cancelled),
            result = tokio::time::timeout_at(deadline, legacy) => match result {
                Ok(result) => result,
                Err(_) => {
                    let mut state = self.state();
                    let pool = state.pool(permit.key);
                    pool.metrics.timed_out += 1;
                    Err(reject(pool, permit.key, "admission timed out waiting for the stream hook").into())
                }
            },
        };
        record_wait(self.state().pool(permit.key), started);
        let legacy = result?;
        {
            let mut state = self.state();
            let pool = state.pool(permit.key);
            pool.pending -= 1;
            pool.metrics.admitted += 1;
            pool.metrics.active += 1;
            permit.pending = false;
        }
        Ok((permit, legacy))
    }

    async fn acquire_until(
        self: &Arc<Self>,
        resource: Resource,
        depth: u32,
        cancel: &CancellationToken,
        deadline: tokio::time::Instant,
        pending: bool,
    ) -> Result<Permit, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        match self.enter(pool_key(resource, depth)?, pending)? {
            Entry::Granted(permit) => Ok(permit),
            Entry::Queued(waiter) => self.wait(waiter, cancel, deadline, pending).await,
        }
    }

    /// Take a free permit or a queue slot without waiting.
    fn enter(self: &Arc<Self>, key: PoolKey, pending: bool) -> Result<Entry, ToolError> {
        let mut state = self.state();
        let capacity = state.capacity(key);
        let policy = state.policy;
        let pool = state.pool(key);
        if pool.waiting.is_empty() && pool.metrics.active + pool.pending < capacity {
            if pending {
                pool.metrics.queued += 1;
            }
            return Ok(Entry::Granted(self.grant(pool, key, None, pending)));
        }
        if pool.waiting.len() >= policy.queue_capacity as usize {
            return Err(reject(pool, key, "queue full"));
        }
        let signal = Arc::new(Notify::new());
        pool.waiting.push_back(signal.clone());
        pool.metrics.queued += 1;
        Ok(Entry::Queued(Waiter {
            governor: self.clone(),
            key,
            signal,
            started: Instant::now(),
        }))
    }

    async fn wait(
        self: &Arc<Self>,
        waiter: Waiter,
        cancel: &CancellationToken,
        deadline: tokio::time::Instant,
        pending: bool,
    ) -> Result<Permit, ToolError> {
        let key = waiter.key;
        let wait = async {
            loop {
                waiter.signal.notified().await;
                let mut state = self.state();
                let capacity = state.capacity(key);
                let pool = state.pool(key);
                if pool.metrics.active + pool.pending < capacity
                    && pool
                        .waiting
                        .front()
                        .is_some_and(|head| Arc::ptr_eq(head, &waiter.signal))
                {
                    // Drop removes this ticket and wakes the next one.
                    return self.grant(pool, key, None, pending);
                }
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(ToolError::Cancelled),
            result = tokio::time::timeout_at(deadline, wait) => match result {
                Ok(permit) => Ok(permit),
                Err(_) => {
                    let mut state = self.state();
                    let pool = state.pool(key);
                    pool.metrics.timed_out += 1;
                    Err(reject(pool, key, "admission timed out"))
                }
            }
        }
    }

    pub(super) fn step_tool_capacity(&self, depth: u32, hashline: bool) -> usize {
        let state = self.state();
        let mut capacity = state
            .policy
            .session_tools
            .min(state.policy.depths[depth as usize].tools);
        if hashline {
            capacity = capacity.min(HASHLINE_SESSION_READERS);
        }
        capacity as usize
    }

    pub(super) fn leaf(
        self: &Arc<Self>,
        tool: &ResolvedTool,
        session: SessionId,
        depth: u32,
    ) -> Result<Option<Permit>, ToolError> {
        if Self::orchestrates(tool) {
            return Ok(None);
        }
        self.try_tool(session, depth, tool.is_hashline_reader())
            .map(Some)
    }

    pub(super) fn orchestrates(tool: &ResolvedTool) -> bool {
        !tool.is_hashline_reader()
            && (tool.permission == ToolPermission::Task
                || matches!(tool.tool.name(), "wait" | "workflow" | "code-mode__run"))
    }

    /// Check before an approval can suspend a step. Admission is checked
    /// again after approval, without reserving execution capacity while waiting.
    pub(super) fn check_leaf(
        &self,
        tool: &ResolvedTool,
        session: SessionId,
        depth: u32,
    ) -> Result<(), ToolError> {
        if Self::orchestrates(tool) {
            return Ok(());
        }
        let key = pool_key(Resource::Tool, depth)?;
        self.available_tool_pool(&mut self.state(), key, session, tool.is_hashline_reader())
            .map(|_| ())
    }

    fn available_tool_pool<'a>(
        &self,
        state: &'a mut State,
        key: PoolKey,
        session: SessionId,
        hashline_reader: bool,
    ) -> Result<&'a mut Pool, ToolError> {
        let capacity = state.capacity(key);
        let session_full = state
            .session_tools
            .get(&session)
            .copied()
            .unwrap_or_default()
            >= state.policy.session_tools;
        let hashline_full = hashline_reader
            && state
                .hashline_readers
                .get(&session)
                .copied()
                .unwrap_or_default()
                >= HASHLINE_SESSION_READERS;
        let pool = state.pool(key);
        if hashline_full {
            return Err(reject(
                pool,
                key,
                "hashline session reader capacity exhausted",
            ));
        }
        if pool.metrics.active >= capacity || session_full {
            return Err(reject(pool, key, "leaf execution capacity exhausted"));
        }
        Ok(pool)
    }

    fn try_tool(
        self: &Arc<Self>,
        session: SessionId,
        depth: u32,
        hashline_reader: bool,
    ) -> Result<Permit, ToolError> {
        let key = pool_key(Resource::Tool, depth)?;
        let mut state = self.state();
        let pool = self.available_tool_pool(&mut state, key, session, hashline_reader)?;
        let mut permit = self.grant(pool, key, Some(session), false);
        *state.session_tools.entry(session).or_default() += 1;
        if hashline_reader {
            *state.hashline_readers.entry(session).or_default() += 1;
            permit.hashline_reader = true;
        }
        Ok(permit)
    }

    fn grant(
        self: &Arc<Self>,
        pool: &mut Pool,
        key: PoolKey,
        session: Option<SessionId>,
        pending: bool,
    ) -> Permit {
        if pending {
            pool.pending += 1;
        } else {
            pool.metrics.admitted += 1;
            pool.metrics.active += 1;
        }
        Permit {
            governor: self.clone(),
            key,
            session,
            pending,
            hashline_reader: false,
        }
    }
}

fn pool_key(resource: Resource, depth: u32) -> Result<PoolKey, ToolError> {
    let depth = depth as usize;
    if depth >= DEPTH_COUNT {
        return Err(ToolError::Overloaded(format!(
            "unsupported admission depth {depth}"
        )));
    }
    Ok(PoolKey { depth, resource })
}

fn reject(pool: &mut Pool, key: PoolKey, reason: &str) -> ToolError {
    pool.metrics.rejected += 1;
    ToolError::Overloaded(format!(
        "{:?} at depth {}: {reason}",
        key.resource, key.depth
    ))
}

pub(super) struct Permit {
    governor: Arc<StreamGovernor>,
    key: PoolKey,
    session: Option<SessionId>,
    pending: bool,
    hashline_reader: bool,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.governor.state();
        let pool = state.pool(self.key);
        if self.pending {
            pool.pending -= 1;
        } else {
            pool.metrics.active -= 1;
        }
        pool.wake_head();
        if let Some(session) = self.session {
            release_session_permit(&mut state.session_tools, session);
            if self.hashline_reader {
                release_session_permit(&mut state.hashline_readers, session);
            }
        }
    }
}

fn release_session_permit(counts: &mut HashMap<SessionId, u32>, session: SessionId) {
    let std::collections::hash_map::Entry::Occupied(mut entry) = counts.entry(session) else {
        unreachable!("session counted at admission");
    };
    *entry.get_mut() -= 1;
    if *entry.get() == 0 {
        entry.remove();
    }
}

enum Entry {
    Granted(Permit),
    Queued(Waiter),
}

/// A step permit or queue slot taken when a client submits a turn, redeemed by
/// the turn's first step. Dropping it releases the slot.
pub(crate) struct StepReservation {
    entry: Entry,
    deadline: tokio::time::Instant,
}

impl std::fmt::Debug for StepReservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.entry {
            Entry::Granted(_) => "StepReservation::Granted",
            Entry::Queued(_) => "StepReservation::Queued",
        })
    }
}

struct Waiter {
    governor: Arc<StreamGovernor>,
    key: PoolKey,
    signal: Arc<Notify>,
    started: Instant,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        let mut state = self.governor.state();
        let pool = state.pool(self.key);
        let was_head = pool
            .waiting
            .front()
            .is_some_and(|head| Arc::ptr_eq(head, &self.signal));
        if was_head {
            pool.waiting.pop_front();
        } else {
            pool.waiting
                .retain(|signal| !Arc::ptr_eq(signal, &self.signal));
        }
        record_wait(pool, self.started);
        if was_head {
            pool.wake_head();
        }
    }
}

fn record_wait(pool: &mut Pool, started: Instant) {
    let micros = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    pool.metrics.wait_micros = pool.metrics.wait_micros.saturating_add(micros);
    pool.metrics.max_wait_micros = pool.metrics.max_wait_micros.max(micros);
}

impl SessionEngine {
    /// Reserve a stream for a host side call. An active child keeps its depth.
    /// Calls without child context use depth 1, leaving root capacity for turns.
    /// Keep the returned guard alive until the stream closes.
    pub(crate) async fn admit_unbound_stream(
        &self,
        cancel: &CancellationToken,
    ) -> Result<impl Drop + Send + use<>, ToolError> {
        let depth = match super::turn_gate::held_session() {
            Some(session) => self
                .session_lineage(session)
                .await
                .map_err(|error| ToolError::Other(error.to_string()))?
                .1
                .max(1),
            None => 1,
        };
        self.stream_governor
            .acquire(Resource::Stream, depth, cancel)
            .await
    }

    /// Take `session`'s next step permit, or a queue slot for it, before a
    /// client turn admits its prompt: a full step pool and queue refuse the
    /// submission instead of failing the admitted turn.
    ///
    /// # Errors
    /// [`ToolError::Overloaded`] when the session depth's steps and queue are full.
    pub(crate) async fn reserve_turn_step(
        &self,
        session: SessionId,
    ) -> Result<StepReservation, crate::core::CoreError> {
        let depth = self.session_lineage(session).await?.1;
        Ok(self.stream_governor.reserve_step(depth)?)
    }

    /// Replace the shared host policy in place. Existing permits drain normally.
    pub(crate) fn configure_stream_governor(
        &self,
        policy: StreamGovernorPolicy,
    ) -> Result<(), crate::core::CoreError> {
        policy.validate()?;
        let mut state = self.stream_governor.state();
        state.policy = policy;
        for pool in state.pools.iter().flatten() {
            pool.wake_head();
        }
        Ok(())
    }

    /// Select the host as the sole admission authority for model streams.
    pub(crate) fn configure_host_stream_governor(
        &self,
        policy: StreamGovernorPolicy,
    ) -> Result<(), crate::core::CoreError> {
        self.configure_stream_governor(policy)?;
        self.stream_governor
            .host_owned
            .store(true, Ordering::Release);
        Ok(())
    }

    /// Restore the configured host policy and its stream authority.
    pub(crate) fn reset_stream_governor(
        &self,
        policy: StreamGovernorPolicy,
        host_owned: bool,
    ) -> Result<(), crate::core::CoreError> {
        self.configure_stream_governor(policy)?;
        self.stream_governor
            .host_owned
            .store(host_owned, Ordering::Release);
        Ok(())
    }

    /// Snapshot admission counters and occupancy for each depth, starting at root.
    #[cfg(test)]
    pub(crate) fn stream_governor_metrics(&self) -> [DepthAdmissionMetrics; DEPTH_COUNT] {
        self.stream_governor.state().pools.each_ref().map(|pools| {
            let read = |resource: Resource| {
                let pool = &pools[resource as usize];
                AdmissionMetrics {
                    queue_depth: pool.waiting.len() + pool.pending as usize,
                    ..pool.metrics
                }
            };
            DepthAdmissionMetrics {
                streams: read(Resource::Stream),
                steps: read(Resource::Step),
                tools: read(Resource::Tool),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::task::Poll;

    fn governor(streams: u32, queue_capacity: u32) -> Arc<StreamGovernor> {
        let governor = Arc::new(StreamGovernor::default());
        governor.state().policy = StreamGovernorPolicy {
            depths: [DepthCapacity {
                streams,
                steps: 1,
                tools: 1,
            }; 3],
            queue_capacity,
            wait_timeout: Duration::from_millis(100),
            session_tools: 1,
        };
        governor
    }

    #[tokio::test(start_paused = true)]
    async fn three_times_capacity_queues_fifo_rejects_and_times_out() {
        let governor = governor(1, 1);
        let cancel = CancellationToken::new();
        for resource in [Resource::Step, Resource::Stream] {
            let first = governor.acquire(resource, 0, &cancel).await.unwrap();
            let mut second = Box::pin(governor.acquire(resource, 0, &cancel));
            assert!(futures::poll!(&mut second).is_pending());
            assert!(
                matches!(governor.acquire(resource, 0, &cancel).await, Err(ToolError::Overloaded(reason)) if reason.contains("queue full"))
            );
            drop(first);
            let second = second.await.unwrap();
            assert!(
                matches!(governor.acquire(resource, 0, &cancel).await, Err(ToolError::Overloaded(reason)) if reason.contains("timed out"))
            );
            let key = pool_key(resource, 0).unwrap();
            let mut state = governor.state();
            let pool = state.pool(key);
            assert_eq!(pool.metrics.admitted, 2);
            assert_eq!(pool.metrics.queued, 2);
            assert_eq!(pool.metrics.rejected, 2);
            assert_eq!(pool.metrics.timed_out, 1);
            assert!(pool.waiting.is_empty());
            drop(state);
            drop(second);
        }
        let leaf = governor.try_tool(SessionId::new(), 0, false).unwrap();
        for _ in 0..2 {
            assert!(matches!(
                governor.try_tool(SessionId::new(), 0, false),
                Err(ToolError::Overloaded(_))
            ));
        }
        let child = governor.try_tool(SessionId::new(), 1, false).unwrap();
        drop((leaf, child));
        assert_eq!(
            governor.state().pools[0][Resource::Tool as usize]
                .metrics
                .rejected,
            2
        );
    }

    #[tokio::test(start_paused = true)]
    async fn submitted_turns_hold_their_step_slot_until_redeemed_or_dropped() {
        let governor = governor(1, 1);
        let cancel = CancellationToken::new();
        let granted = governor.reserve_step(0).unwrap();
        let queued = governor.reserve_step(0).unwrap();
        // The third submission is refused before its turn could start.
        assert!(
            matches!(governor.reserve_step(0), Err(ToolError::Overloaded(reason)) if reason.contains("queue full"))
        );
        let first = governor.redeem_step(granted, &cancel).await.unwrap();
        let mut second = Box::pin(governor.redeem_step(queued, &cancel));
        assert!(futures::poll!(&mut second).is_pending());
        drop(first);
        let second = second.await.unwrap();
        drop(governor.reserve_step(0).unwrap());
        drop(second);
        let state = governor.state();
        let pool = &state.pools[0][Resource::Step as usize];
        assert_eq!((pool.metrics.active, pool.waiting.len()), (0, 0));
        assert_eq!(pool.metrics.rejected, 1);
    }

    #[tokio::test]
    async fn cancelled_waiter_releases_queue_slot_and_next_waiter_progresses() {
        let governor = governor(1, 2);
        let cancel = CancellationToken::new();
        let first = governor.acquire(Resource::Step, 0, &cancel).await.unwrap();
        let mut abandoned = Box::pin(governor.acquire(Resource::Step, 0, &cancel));
        let mut next = Box::pin(governor.acquire(Resource::Step, 0, &cancel));
        assert!(futures::poll!(&mut abandoned).is_pending());
        assert!(futures::poll!(&mut next).is_pending());
        drop(abandoned);
        drop(first);
        assert!(matches!(futures::poll!(&mut next), Poll::Ready(Ok(_))));
        assert_eq!(
            governor.state().pools[0][Resource::Step as usize]
                .waiting
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn thousand_active_streams_leave_other_depths_available() {
        let governor = governor(1000, 0);
        let cancel = CancellationToken::new();
        let permits = futures::future::join_all(
            (0..1000).map(|_| governor.acquire(Resource::Stream, 0, &cancel)),
        )
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
        assert_eq!(
            governor.state().pools[0][Resource::Stream as usize]
                .metrics
                .active,
            1000
        );
        assert!(matches!(
            governor.acquire(Resource::Stream, 0, &cancel).await,
            Err(ToolError::Overloaded(_))
        ));
        for depth in [1, 2] {
            governor
                .acquire(Resource::Stream, depth, &cancel)
                .await
                .unwrap();
        }
        drop(permits);
        assert_eq!(
            governor.state().pools[0][Resource::Stream as usize]
                .metrics
                .active,
            0
        );
    }

    #[test]
    fn leaf_budget_is_shared_by_all_calls_in_one_session() {
        let governor = governor(1, 0);
        governor.state().policy.depths[0].tools = 2;
        let session = SessionId::new();
        let first = governor.try_tool(session, 0, false).unwrap();
        assert!(matches!(
            governor.try_tool(session, 0, false),
            Err(ToolError::Overloaded(_))
        ));
        let other = governor.try_tool(SessionId::new(), 0, false).unwrap();
        drop(first);
        let next = governor.try_tool(session, 0, false).unwrap();
        drop((other, next));
        assert!(governor.state().session_tools.is_empty());
    }

    #[test]
    fn hashline_read_and_grep_share_an_eight_per_session_limit() {
        let governor = Arc::new(StreamGovernor::default());
        governor.state().policy.session_tools = 16;
        let session = SessionId::new();
        let read = ResolvedTool::new(Arc::new(TestTool("read")), ToolPermission::ReadOnly)
            .with_hashline_reader();
        let grep = ResolvedTool::new(Arc::new(TestTool("grep")), ToolPermission::ReadOnly)
            .with_hashline_reader();
        let other = ResolvedTool::new(Arc::new(TestTool("inspect")), ToolPermission::ReadOnly);
        let mut held: Vec<_> = (0..8)
            .map(|index| {
                governor
                    .leaf(if index % 2 == 0 { &read } else { &grep }, session, 0)
                    .unwrap()
                    .unwrap()
            })
            .collect();
        assert!(matches!(
            governor.check_leaf(&grep, session, 0),
            Err(ToolError::Overloaded(_))
        ));
        assert!(matches!(
            governor.leaf(&read, session, 1),
            Err(ToolError::Overloaded(_))
        ));
        assert!(governor.leaf(&other, session, 0).is_ok());
        assert!(governor.leaf(&read, SessionId::new(), 0).is_ok());
        drop(held.pop());
        assert!(governor.leaf(&grep, session, 0).is_ok());
        drop(held);
        assert!(governor.state().hashline_readers.is_empty());
    }

    struct TestTool(&'static str);

    #[async_trait::async_trait]
    impl hya_tool::Tool for TestTool {
        fn name(&self) -> &str {
            self.0
        }

        fn schema(&self) -> hya_native_v3_wire::domain::ToolSchema {
            hya_native_v3_wire::domain::ToolSchema {
                name: hya_native_v3_wire::domain::ToolName::new(self.0),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
                output_schema: None,
            }
        }

        async fn execute(
            &self,
            ctx: &hya_tool::ToolCtx,
            _input: serde_json::Value,
        ) -> Result<serde_json::Value, ToolError> {
            if self.0 == "code-mode__run" {
                let child = ctx
                    .nested
                    .run_agent(hya_tool::NestedAgentRunRequest {
                        agent: "hya-main".into(),
                        prompt: "descend".into(),
                        description: None,
                        model: None,
                        effort: None,
                        timeout_secs: Some(3),
                    })
                    .await?;
                assert_eq!(child.status, "done", "{child:?}");
            }
            Ok(serde_json::json!({"ok": true}))
        }
    }

    async fn harness(
        provider: Arc<hya_provider_test_support::FakeProvider>,
    ) -> (SessionEngine, SessionId, crate::engine::AgentSpec) {
        let tools = hya_tool::ToolRegistry::default();
        for (name, permission) in [
            ("task", ToolPermission::Task),
            ("code-mode__run", ToolPermission::ReadOnly),
            ("leaf_probe", ToolPermission::ReadOnly),
            ("ask_probe", ToolPermission::Tool),
        ] {
            tools
                .register_with_permission(Arc::new(TestTool(name)), permission)
                .unwrap();
        }
        let rules = hya_tool::PermissionRules::new(vec![hya_tool::Rule {
            action: hya_tool::Action::Task,
            resource_pattern: "*".into(),
            mode: hya_tool::Mode::Allow,
        }]);
        let engine = SessionEngine::new(
            hya_store::SessionStore::connect_memory().await.unwrap(),
            Arc::new(hya_provider::ProviderRouter::new().with(provider)),
            crate::engine::test_support::runtime(tools),
            hya_tool::PermissionPlane::new(rules).0,
            crate::engine::EventBus::default(),
        );
        engine
            .configure_stream_governor(governor(1, 1).state().policy)
            .unwrap();
        let agent = crate::engine::AgentSpec {
            name: hya_native_v3_wire::domain::AgentName::new("hya-main"),
            model: hya_native_v3_wire::domain::ModelRef::new("fake"),
            workdir: std::env::temp_dir(),
            system_prompt: String::new(),
            reasoning: None,
        };
        let session = engine
            .create(crate::engine::CreateSession {
                parent: None,
                agent: agent.name.clone(),
                model: agent.model.clone(),
                workdir: agent.workdir.to_string_lossy().into_owned(),
                project: None,
                kind: hya_native_v3_wire::domain::SessionKind::Project,
            })
            .await
            .unwrap();
        engine
            .admit_user_prompt(session, "go".into())
            .await
            .unwrap();
        (engine, session, agent)
    }

    #[tokio::test]
    async fn reconfiguration_wakes_pending_requests_and_preserves_held_capacity() {
        let (engine, _, _) = harness(Arc::new(hya_provider_test_support::FakeProvider::scripted(
            vec![],
        )))
        .await;
        let cancel = CancellationToken::new();
        let governor = engine.stream_governor.clone();
        let first = governor
            .acquire(Resource::Stream, 0, &cancel)
            .await
            .unwrap();
        let mut second = Box::pin(governor.acquire(Resource::Stream, 0, &cancel));
        assert!(futures::poll!(&mut second).is_pending());

        let mut policy = governor.state().policy;
        policy.depths[0].streams = 2;
        engine.clone().configure_stream_governor(policy).unwrap();
        let second = second.await.unwrap();
        policy.depths[0].streams = 1;
        policy.queue_capacity = 0;
        engine.configure_stream_governor(policy).unwrap();
        assert_eq!(engine.stream_governor_metrics()[0].streams.active, 2);
        drop(first);
        assert!(matches!(
            governor.acquire(Resource::Stream, 0, &cancel).await,
            Err(ToolError::Overloaded(_))
        ));
        drop(second);
        assert!(governor.acquire(Resource::Stream, 0, &cancel).await.is_ok());
    }

    fn call(name: &str) -> Vec<hya_provider_test_support::FakeStep> {
        vec![hya_provider_test_support::FakeStep::ToolCall {
            name: name.into(),
            input: serde_json::json!({}),
        }]
    }

    #[tokio::test]
    async fn nested_turn_reaches_depth_two_with_root_leaf_and_step_full() {
        use hya_provider_test_support::{FakeProvider, FakeStep};
        let provider = Arc::new(FakeProvider::scripted_turns(vec![
            call("code-mode__run"),
            call("code-mode__run"),
            call("leaf_probe"),
            vec![FakeStep::Text("grandchild done".into())],
            vec![FakeStep::Text("child done".into())],
            vec![FakeStep::Text("root done".into())],
        ]));
        let (engine, session, agent) = harness(provider.clone()).await;
        let root_leaf = engine
            .stream_governor
            .try_tool(SessionId::new(), 0, false)
            .unwrap();
        let finish = tokio::time::timeout(
            Duration::from_secs(5),
            engine.run_turn(session, &agent, CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(finish, hya_native_v3_wire::domain::FinishReason::Stop);
        assert_eq!(provider.requests().len(), 6);
        let metrics = engine.stream_governor_metrics();
        assert_eq!(metrics.map(|tier| tier.steps.admitted), [2, 2, 2]);
        assert_eq!(metrics.map(|tier| tier.tools.admitted), [1, 0, 1]);
        assert_eq!(metrics.map(|tier| tier.steps.active), [0, 0, 0]);
        drop(root_leaf);
    }

    #[tokio::test]
    async fn overloaded_leaf_returns_typed_error_and_allows_only_one_recovery_round() {
        use hya_provider_test_support::FakeProvider;
        let provider = Arc::new(FakeProvider::scripted_turns(vec![
            call("ask_probe"),
            call("ask_probe"),
            call("ask_probe"),
        ]));
        let (engine, session, agent) = harness(provider.clone()).await;
        let _leaf = engine
            .stream_governor
            .try_tool(SessionId::new(), 0, false)
            .unwrap();
        let result = engine
            .run_turn(session, &agent, CancellationToken::new())
            .await;
        assert!(
            matches!(result, Err(crate::core::CoreError::Tool(error)) if matches!(&*error, ToolError::Overloaded(_)))
        );
        assert_eq!(provider.requests().len(), 2);
        let metrics = engine.stream_governor_metrics();
        assert_eq!(metrics[0].steps.admitted, 2);
        assert_eq!(metrics[0].tools.rejected, 2);
        let events = engine.replay(session).await.unwrap();
        assert_eq!(events.iter().filter(|envelope| matches!(
            &envelope.event,
            hya_native_v3_wire::domain::Event::ToolError { value, .. }
                if value.as_ref().is_some_and(|value| value["error"]["type"] == "overloaded")
        )).count(), 2);
    }
    #[tokio::test]
    async fn model_side_call_with_child_context_keeps_its_depth() {
        let (engine, root, agent) = harness(Arc::new(
            hya_provider_test_support::FakeProvider::scripted(vec![]),
        ))
        .await;
        let mut parent = root;
        for _ in 0..2 {
            parent = engine
                .create(crate::engine::CreateSession {
                    parent: Some(parent),
                    agent: agent.name.clone(),
                    model: agent.model.clone(),
                    workdir: agent.workdir.to_string_lossy().into_owned(),
                    project: None,
                    kind: hya_native_v3_wire::domain::SessionKind::Project,
                })
                .await
                .unwrap();
        }
        let cancel = CancellationToken::new();
        let _side =
            super::super::turn_gate::scope_held_turn(parent, engine.admit_unbound_stream(&cancel))
                .await
                .unwrap();
        let _root = engine
            .stream_governor
            .acquire(Resource::Stream, 0, &cancel)
            .await
            .unwrap();
        assert_eq!(
            engine
                .stream_governor_metrics()
                .map(|tier| tier.streams.active),
            [1, 0, 1]
        );
    }

    struct PendingHook(tokio::sync::Notify);

    #[async_trait::async_trait]
    impl hya_tool::host_runtime::NativeHook for PendingHook {
        fn id(&self) -> &str {
            "pending-permit"
        }

        fn hook_points(&self) -> &[hya_tool::host_runtime::HookPoint] {
            &[hya_tool::host_runtime::HookPoint::ModelStreamPermit]
        }

        async fn model_stream_permit(
            &self,
            _: hya_tool::host_runtime::NativeStreamPermitInput,
        ) -> Result<
            Option<hya_tool::host_runtime::NativeStreamPermit>,
            hya_tool::host_runtime::HostError,
        > {
            self.0.notify_one();
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn configured_host_governor_starts_stream_without_calling_legacy_hook() {
        use hya_provider_test_support::{FakeProvider, FakeStep};
        let provider = Arc::new(FakeProvider::scripted(vec![FakeStep::Text("ready".into())]));
        let (engine, session, agent) = harness(provider.clone()).await;
        let hook = Arc::new(PendingHook(tokio::sync::Notify::new()));
        let engine = engine.with_hooks(hook.clone());
        let policy = engine.stream_governor.state().policy;
        engine.configure_host_stream_governor(policy).unwrap();

        tokio::select! {
            biased;
            () = hook.0.notified() => panic!("legacy hook called during host-owned admission"),
            result = engine.run_turn(session, &agent, CancellationToken::new()) => { result.unwrap(); }
        }
        assert_eq!(provider.requests().len(), 1);
        assert_eq!(engine.stream_governor_metrics()[0].streams.admitted, 1);
        assert_eq!(engine.stream_governor_metrics()[0].streams.active, 0);
    }

    #[tokio::test]
    async fn legacy_hook_wait_consumes_deadline_without_counting_as_active() {
        let provider = Arc::new(hya_provider_test_support::FakeProvider::scripted(vec![]));
        let (engine, session, agent) = harness(provider.clone()).await;
        let hook = Arc::new(PendingHook(tokio::sync::Notify::new()));
        let engine = engine.with_hooks(hook.clone());
        let mut policy = engine.stream_governor.state().policy;
        policy.wait_timeout = Duration::from_millis(250);
        engine.configure_stream_governor(policy).unwrap();
        let result = tokio::spawn({
            let engine = engine.clone();
            async move {
                engine
                    .run_turn(session, &agent, CancellationToken::new())
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), hook.0.notified())
            .await
            .unwrap();
        let streams = engine.stream_governor_metrics()[0].streams;
        assert_eq!(
            (
                streams.active,
                streams.admitted,
                streams.queued,
                streams.queue_depth
            ),
            (0, 0, 1, 1)
        );
        let result = tokio::time::timeout(Duration::from_secs(2), result)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(result, Err(crate::core::CoreError::Tool(error)) if matches!(&*error, ToolError::Overloaded(reason) if reason.contains("stream hook")))
        );
        let streams = engine.stream_governor_metrics()[0].streams;
        assert_eq!(
            (
                streams.active,
                streams.queue_depth,
                streams.timed_out,
                streams.rejected
            ),
            (0, 0, 1, 1)
        );
        assert!(provider.requests().is_empty());
    }
}
