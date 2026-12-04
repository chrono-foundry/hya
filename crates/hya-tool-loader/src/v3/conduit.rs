use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use hashlink::LinkedHashMap;
use hya_native_v3_wire::domain::SessionId;
use tokio::sync::Notify;
use tokio_util::task::TaskTracker;

use super::ffi::*;
use super::payload::Slab;
use super::rpc::lock;

pub(super) mod abi;

/// One record and its host-owned payload. Header extensions are skipped by the transport.
#[derive(Debug)]
pub(crate) struct ConduitItem {
    /// Record metadata. The transport fills in the size and slab fields.
    pub header: ConduitRecordHeader,
    /// Payload allocation, or no payload for a header-only record.
    pub payload: Option<Slab>,
}

/// The host endpoint of a generation-scoped ABI v3 conduit.
/// Dropping the endpoint, including on unwind, closes it.
pub(crate) struct Conduit {
    pub(super) id: ConduitHandle,
    owner: Arc<Conduits>,
    queue: Arc<ConduitQueue>,
}

impl Conduit {
    /// Generation-local ID passed to the peer for this endpoint.
    pub(crate) fn id(&self) -> ConduitHandle {
        self.id
    }

    /// The configuration selected at open.
    pub(crate) fn config(&self) -> ConduitConfig {
        self.queue.config
    }

    /// Remove the consumed prefix, including drops, from a host-to-bundle batch.
    /// A `TRY_AGAIN` result leaves the first backpressured record at the front.
    pub(crate) fn push_batch(
        &self,
        items: &mut VecDeque<ConduitItem>,
    ) -> (StatusCode, ConduitPushBatchResult) {
        let len = items.len();
        let mut result = ConduitPushBatchResult::default();
        let status = self.queue.write(HOST_TO_BUNDLE, &mut result, |state| {
            let candidates = items
                .iter()
                .map(|item| {
                    self.queue.candidate(
                        item.header,
                        item.payload.as_ref().map_or(0, |s| s.data.len()),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(self.queue.push(
                state,
                candidates.into_iter().map(|candidate| (candidate, ())),
                |()| {
                    let Some(mut item) = items.pop_front() else {
                        unreachable!("one candidate per input record");
                    };
                    item.header.header_size = size_of::<ConduitRecordHeader>() as u32;
                    item.header.slab_id = 0;
                    item.header.slab_offset = item.payload.as_ref().map_or(0, |s| s.range.start);
                    item.header.payload_len = item.payload.as_ref().map_or(0, |s| s.range.len());
                    item
                },
            ))
        });
        (
            if status == STATUS_OK && result.consumed != len {
                STATUS_TRY_AGAIN
            } else {
                status
            },
            result,
        )
    }

    /// Enqueue a hook observation directly in its dedicated host-to-bundle queue.
    ///
    /// Route IDs identify pending sessions and are retired when the session's
    /// queue empties. The encoded observation carries the durable session ID.
    pub(crate) fn push_observation(
        &self,
        session: Option<SessionId>,
        interest: u64,
        payload: Slab,
    ) -> StatusCode {
        let mut result = ConduitPushBatchResult::default();
        let status = self.queue.write(HOST_TO_BUNDLE, &mut result, |state| {
            let route = match session {
                None => 1,
                Some(session) => match state.observation_routes.get(&session) {
                    Some(&route) => route,
                    None => state
                        .next_observation_route
                        .checked_add(1)
                        .ok_or(STATUS_RESOURCE_EXHAUSTED)?
                        .max(2),
                },
            };
            let header = ConduitRecordHeader {
                header_size: size_of::<ConduitRecordHeader>() as u32,
                kind: CONDUIT_RECORD_DATA,
                flags: 0,
                session_id: route,
                stream_id: 0,
                conflation_key: interest,
                seq: state.observation_sequence + 1,
                slab_id: 0,
                slab_offset: payload.range.start,
                payload_len: payload.range.len(),
            };
            let candidate = self.queue.candidate(header, payload.data.len())?;
            let result = self
                .queue
                .push(state, [(candidate, payload)], |payload| ConduitItem {
                    header,
                    payload: Some(payload),
                });
            if result.consumed > result.dropped {
                state.observation_sequence = header.seq;
                if let Some(session) = session {
                    let entry = state.observation_routes.entry(session);
                    if let std::collections::hash_map::Entry::Vacant(entry) = entry {
                        entry.insert(route);
                        state.next_observation_route = route;
                        let Some(queue) = state.sessions.get_mut(&route) else {
                            unreachable!("accepted observation has a queue");
                        };
                        queue.observation_session = Some(session);
                    }
                }
            }
            Ok(result)
        });
        if status == STATUS_OK && result.consumed == 0 {
            STATUS_TRY_AGAIN
        } else {
            status
        }
    }

    /// Drain bundle-to-host data. Zero selects all sessions in round-robin order.
    ///
    /// # Errors
    /// Returns `CLOSED` for a closed conduit or `FAILED_PRECONDITION` for the wrong direction.
    pub(crate) fn drain_batch(
        &self,
        session_id: u64,
        capacity: usize,
    ) -> Result<Vec<ConduitItem>, StatusCode> {
        self.queue.drain(BUNDLE_TO_HOST, session_id, capacity)
    }

    /// Wait until data can be drained, even when another session already has data.
    /// Zero selects all sessions.
    ///
    /// # Errors
    /// Returns `CLOSED` for a closed conduit or `FAILED_PRECONDITION` for the wrong direction.
    pub(crate) async fn wait_readable(&self, session_id: u64) -> Result<(), StatusCode> {
        self.queue
            .wait(BUNDLE_TO_HOST, |state| {
                if session_id == 0 {
                    state.records != 0
                } else {
                    state.sessions.contains_key(&session_id)
                }
            })
            .await
    }

    /// Wait for a backpressured item to fit. Another writer may take the space first.
    ///
    /// # Errors
    /// Returns `INVALID_ARGUMENT` for an invalid record, `CLOSED` for a closed conduit
    /// or `FAILED_PRECONDITION` for the wrong direction.
    pub(crate) fn wait_writable(
        &self,
        item: &ConduitItem,
    ) -> impl std::future::Future<Output = Result<(), StatusCode>> + Send + use<'_> {
        let candidate = self.queue.candidate(
            item.header,
            item.payload.as_ref().map_or(0, |s| s.data.len()),
        );
        async move {
            let candidate = candidate?;
            self.queue
                .wait(HOST_TO_BUNDLE, |state| self.queue.fits(state, candidate))
                .await
        }
    }

    pub(super) async fn wait_closed(&self) {
        loop {
            let changed = self.queue.changed.notified();
            if lock(&self.queue.state).closed {
                return;
            }
            changed.await;
        }
    }

    /// Close the conduit and return the number of lossless records still queued.
    pub(crate) fn close(&self) -> u64 {
        self.owner.close(self.id).unwrap_or(0)
    }
}

impl Drop for Conduit {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Clone, Copy)]
struct Peer {
    ctx: usize,
    notify: ConduitNotifyFn,
}

#[derive(Default)]
pub(super) struct Conduits {
    state: Mutex<Registry>,
    workers: TaskTracker,
}

#[derive(Default)]
struct Registry {
    next: ConduitHandle,
    peer: Option<Peer>,
    queues: HashMap<ConduitHandle, Arc<ConduitQueue>>,
}

impl Conduits {
    pub(super) fn activate(&self, table: BundleTable, runtime: &tokio::runtime::Handle) {
        let mut state = lock(&self.state);
        state.peer = table.conduit_notify.map(|notify| Peer {
            ctx: table.ctx as usize,
            notify,
        });
        if let Some(peer) = state.peer {
            for (&id, queue) in &state.queues {
                self.workers
                    .spawn_on(Arc::clone(queue).notify_peer(peer, id), runtime);
            }
        }
    }

    pub(super) fn reserve(&self, config: ConduitConfig) -> Result<ConduitHandle, StatusCode> {
        self.insert(config, None)
    }

    pub(super) fn open(
        &self,
        config: ConduitConfig,
        runtime: &tokio::runtime::Handle,
    ) -> Result<ConduitHandle, StatusCode> {
        self.insert(config, Some(runtime))
    }

    fn insert(
        &self,
        config: ConduitConfig,
        runtime: Option<&tokio::runtime::Handle>,
    ) -> Result<ConduitHandle, StatusCode> {
        if !matches!(config.direction, HOST_TO_BUNDLE | BUNDLE_TO_HOST)
            || !matches!(
                config.delivery_class,
                DELIVERY_LOSSLESS_ORDERED | DELIVERY_CONFLATABLE | DELIVERY_DROPPABLE
            )
            || config.record_kind == 0
            || config.session_byte_cap < size_of::<ConduitRecordHeader>() as u64
            || config.session_byte_cap > config.global_byte_cap / 2
            || config.session_record_cap == 0
            || config.session_record_cap > config.global_record_cap / 2
        {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        let mut state = lock(&self.state);
        let worker = runtime
            .map(|runtime| {
                state
                    .peer
                    .map(|peer| (peer, runtime))
                    .ok_or(if self.workers.is_closed() {
                        STATUS_CLOSED
                    } else {
                        STATUS_FAILED_PRECONDITION
                    })
            })
            .transpose()?;
        let id = state.next.checked_add(1).ok_or(STATUS_RESOURCE_EXHAUSTED)?;
        state.next = id;
        let queue = Arc::new(ConduitQueue {
            config,
            state: Mutex::default(),
            changed: Notify::new(),
            pending: Notify::new(),
        });
        if let Some((peer, runtime)) = worker {
            self.workers
                .spawn_on(Arc::clone(&queue).notify_peer(peer, id), runtime);
        }
        state.queues.insert(id, queue);
        Ok(id)
    }

    pub(super) fn spawn_host<F, Fut>(
        self: &Arc<Self>,
        config: ConduitConfig,
        runtime: &tokio::runtime::Handle,
        produce: F,
    ) -> Result<ConduitHandle, StatusCode>
    where
        F: FnOnce(Conduit) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let id = self.open(config, runtime)?;
        let conduit = self.take(id)?;
        self.workers.spawn_on(produce(conduit), runtime);
        Ok(id)
    }

    fn get(&self, id: ConduitHandle) -> Result<Arc<ConduitQueue>, StatusCode> {
        lock(&self.state)
            .queues
            .get(&id)
            .cloned()
            .ok_or(STATUS_CLOSED)
    }

    pub(super) fn take(self: &Arc<Self>, id: ConduitHandle) -> Result<Conduit, StatusCode> {
        let queue = self.get(id)?;
        let mut state = lock(&queue.state);
        if state.closed {
            return Err(STATUS_CLOSED);
        }
        if state.claimed {
            return Err(STATUS_ALREADY_EXISTS);
        }
        state.claimed = true;
        drop(state);
        Ok(Conduit {
            id,
            owner: Arc::clone(self),
            queue,
        })
    }

    pub(super) fn close(&self, id: ConduitHandle) -> Result<u64, StatusCode> {
        let mut state = lock(&self.state);
        let queue = state.queues.remove(&id).ok_or(STATUS_CLOSED)?;
        Ok(queue.close())
    }

    pub(super) fn close_all(&self) {
        let mut state = lock(&self.state);
        state.peer = None;
        for (_, queue) in state.queues.drain() {
            queue.close();
        }
        self.workers.close();
    }

    pub(super) async fn drained(&self) {
        self.workers.wait().await;
    }
}

struct ConduitQueue {
    config: ConduitConfig,
    state: Mutex<State>,
    changed: Notify,
    pending: Notify,
}

#[derive(Default)]
struct State {
    sessions: LinkedHashMap<u64, Session>,
    observation_routes: HashMap<SessionId, u64>,
    next_observation_route: u64,
    observation_sequence: u64,
    bytes: u64,
    records: usize,
    blocked: HashMap<u64, Candidate>,
    edge: bool,
    closed: bool,
    claimed: bool,
}

struct Session {
    observation_session: Option<SessionId>,
    records: Records,
    bytes: u64,
}

type Buffered = (ConduitItem, u64);

enum Records {
    Ordered(VecDeque<Buffered>),
    Conflatable(LinkedHashMap<u64, Buffered>),
}

impl Records {
    fn len(&self) -> usize {
        match self {
            Self::Ordered(records) => records.len(),
            Self::Conflatable(records) => records.len(),
        }
    }

    fn previous_bytes(&self, key: u64) -> Option<u64> {
        match self {
            Self::Ordered(_) => None,
            Self::Conflatable(records) => records.get(&key).map(|(_, bytes)| *bytes),
        }
    }

    fn push(&mut self, key: u64, record: Buffered) -> Option<Buffered> {
        match self {
            Self::Ordered(records) => {
                records.push_back(record);
                None
            }
            // insert moves the latest value to the back, preserving order among survivors.
            Self::Conflatable(records) => records.insert(key, record),
        }
    }

    fn pop(&mut self) -> Option<Buffered> {
        match self {
            Self::Ordered(records) => records.pop_front(),
            Self::Conflatable(records) => records.pop_front().map(|(_, record)| record),
        }
    }
}

#[derive(Clone, Copy)]
struct Candidate {
    session: u64,
    key: u64,
    bytes: u64,
}

impl ConduitQueue {
    fn candidate(
        &self,
        header: ConduitRecordHeader,
        slab_len: usize,
    ) -> Result<Candidate, StatusCode> {
        let bytes = (size_of::<ConduitRecordHeader>() as u64)
            .checked_add(slab_len as u64)
            .ok_or(STATUS_INVALID_ARGUMENT)?;
        if header.session_id == 0 || header.kind == 0 || bytes > self.config.session_byte_cap {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        Ok(Candidate {
            session: header.session_id,
            key: header.conflation_key,
            bytes,
        })
    }

    fn fits(&self, state: &State, next: Candidate) -> bool {
        let session = state.sessions.get(&next.session);
        let (bytes, records, previous) = session.map_or((0, 0, None), |session| {
            (
                session.bytes,
                session.records.len(),
                session.records.previous_bytes(next.key),
            )
        });
        let reclaim = previous.unwrap_or(0);
        next.bytes <= self.config.session_byte_cap - (bytes - reclaim)
            && next.bytes <= self.config.global_byte_cap - (state.bytes - reclaim)
            && (previous.is_some()
                || (records < self.config.session_record_cap
                    && state.records < self.config.global_record_cap))
    }

    fn check(&self, state: &State, direction: u32) -> Result<(), StatusCode> {
        if state.closed {
            Err(STATUS_CLOSED)
        } else if self.config.direction != direction {
            Err(STATUS_FAILED_PRECONDITION)
        } else {
            Ok(())
        }
    }

    fn write(
        &self,
        direction: u32,
        out: &mut ConduitPushBatchResult,
        push: impl FnOnce(&mut State) -> Result<ConduitPushBatchResult, StatusCode>,
    ) -> StatusCode {
        let mut state = lock(&self.state);
        if let Err(code) = self.check(&state, direction) {
            return code;
        }
        let was_empty = state.records == 0;
        match push(&mut state) {
            Ok(result) => {
                *out = result;
                if direction == HOST_TO_BUNDLE && was_empty && state.records != 0 {
                    self.edge(&mut state);
                }
                STATUS_OK
            }
            Err(code) => code,
        }
    }

    fn push<T>(
        &self,
        state: &mut State,
        inputs: impl IntoIterator<Item = (Candidate, T)>,
        mut take: impl FnMut(T) -> ConduitItem,
    ) -> ConduitPushBatchResult {
        let mut result = ConduitPushBatchResult::default();
        let mut session_became_ready = false;
        let mut released_bytes = false;
        let conflatable = self.config.delivery_class == DELIVERY_CONFLATABLE;
        for (next, input) in inputs {
            if !self.fits(state, next) {
                if self.config.delivery_class != DELIVERY_DROPPABLE {
                    if self.config.direction == BUNDLE_TO_HOST {
                        state.blocked.insert(next.session, next);
                    }
                    break;
                }
                drop(take(input));
                result.dropped += 1;
            } else {
                let item = take(input);
                let session = state.sessions.entry(next.session).or_insert_with(|| {
                    session_became_ready = true;
                    Session {
                        observation_session: None,
                        records: if conflatable {
                            Records::Conflatable(LinkedHashMap::new())
                        } else {
                            Records::Ordered(VecDeque::new())
                        },
                        bytes: 0,
                    }
                });
                if let Some((_, old_bytes)) = session.records.push(next.key, (item, next.bytes)) {
                    released_bytes |= next.bytes < old_bytes;
                    session.bytes -= old_bytes;
                    state.bytes -= old_bytes;
                    result.conflated += 1;
                } else {
                    state.records += 1;
                }
                session.bytes += next.bytes;
                state.bytes += next.bytes;
            }
            result.consumed += 1;
        }
        if self.config.direction == BUNDLE_TO_HOST {
            if session_became_ready {
                self.changed.notify_waiters();
            }
            if released_bytes {
                self.capacity_edge(state);
            }
        } else if released_bytes {
            self.changed.notify_waiters();
        }
        result
    }

    fn drain(
        &self,
        direction: u32,
        session_id: u64,
        capacity: usize,
    ) -> Result<Vec<ConduitItem>, StatusCode> {
        let mut state = lock(&self.state);
        self.check(&state, direction)?;
        let mut items = Vec::with_capacity(capacity.min(state.records));
        for _ in 0..capacity {
            let id = if session_id == 0 {
                let Some((&id, _)) = state.sessions.front() else {
                    break;
                };
                id
            } else {
                session_id
            };
            let Some(session) = state.sessions.get_mut(&id) else {
                break;
            };
            let Some((item, bytes)) = session.records.pop() else {
                unreachable!("ready session has a record");
            };
            session.bytes -= bytes;
            if session.records.len() == 0 {
                if let Some(session) = session.observation_session {
                    state.observation_routes.remove(&session);
                }
                state.sessions.remove(&id);
            } else if session_id == 0 {
                state.sessions.to_back(&id);
            }
            state.records -= 1;
            state.bytes -= bytes;
            items.push(item);
        }
        if !items.is_empty() {
            if direction == BUNDLE_TO_HOST {
                self.capacity_edge(&mut state);
            } else {
                self.changed.notify_waiters();
            }
        }
        Ok(items)
    }

    fn capacity_edge(&self, state: &mut State) {
        let mut blocked = std::mem::take(&mut state.blocked);
        let before = blocked.len();
        blocked.retain(|_, next| !self.fits(state, *next));
        if blocked.len() != before {
            self.edge(state);
        }
        state.blocked = blocked;
    }

    fn edge(&self, state: &mut State) {
        if !state.edge {
            state.edge = true;
            self.pending.notify_one();
        }
    }

    async fn wait(&self, direction: u32, ready: impl Fn(&State) -> bool) -> Result<(), StatusCode> {
        loop {
            let changed = self.changed.notified();
            {
                let state = lock(&self.state);
                self.check(&state, direction)?;
                if ready(&state) {
                    return Ok(());
                }
            }
            changed.await;
        }
    }

    fn close(&self) -> u64 {
        let mut state = lock(&self.state);
        let undelivered = if self.config.delivery_class == DELIVERY_LOSSLESS_ORDERED {
            state.records as u64
        } else {
            0
        };
        *state = State {
            closed: true,
            ..State::default()
        };
        self.pending.notify_one();
        self.changed.notify_waiters();
        undelivered
    }

    async fn notify_peer(self: Arc<Self>, peer: Peer, id: ConduitHandle) {
        loop {
            self.pending.notified().await;
            let edge = {
                let mut state = lock(&self.state);
                if state.closed {
                    CONDUIT_CLOSED
                } else if !std::mem::take(&mut state.edge) {
                    continue;
                } else if self.config.direction == HOST_TO_BUNDLE {
                    CONDUIT_READABLE
                } else {
                    CONDUIT_WRITABLE
                }
            };
            // SAFETY: shutdown joins this worker before finishing the peer.
            unsafe { (peer.notify)(peer.ctx as *mut c_void, id, edge) };
            if edge == CONDUIT_CLOSED {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
