//! Ordered ingress, scope-indexed fan-out, and stream inboxes.

use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::task::{Poll, Waker};

use futures::Stream;
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

use super::{
    SharedFrame, StreamScope, catalog_updated_frame, counted_stream_event, interaction_frame,
    projects_updated_frame, resync_frame, session_list_frame,
};
use crate::server::{ServerState, pending::PendingEvent};
use hya_api::v2 as pb;
use hya_native_v3_wire::domain::SessionId;

const NOTICE_CAPACITY: usize = 256;
const ENGINE_BATCH: usize = 64;
const SOURCE_COUNT: usize = 7;
const SESSION_GRANTS_SOURCE: usize = 6;
const SESSION_WORKERS: usize = 4;
const GLOBAL_WORKER: usize = SESSION_WORKERS;
const SIDEBAR_WORKER: usize = SESSION_WORKERS + 1;
pub(super) const ENGINE_WORKERS: usize = SESSION_WORKERS + 2;

#[derive(Clone)]
pub(crate) struct FrameHub {
    capacity: usize,
    worker_hash: RandomState,
    sources: Arc<OnceLock<Weak<Sources>>>,
    routes: Arc<RwLock<Routes>>,
    gap_fill_requests: Arc<AtomicU64>,
    parents: Arc<RwLock<HashMap<SessionId, Option<SessionId>>>>,
    #[cfg(test)]
    lookup_gate: Arc<Mutex<Option<tests::LookupGate>>>,
}

impl FrameHub {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.next_power_of_two(),
            worker_hash: RandomState::new(),
            sources: Default::default(),
            routes: Default::default(),
            gap_fill_requests: Arc::default(),
            parents: Arc::default(),
            #[cfg(test)]
            lookup_gate: Arc::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn gap_fill_requests(&self) -> u64 {
        self.gap_fill_requests.load(Ordering::Relaxed)
    }

    fn request_gap_fill(&self, since_seq: u64) -> Arc<SharedFrame> {
        self.gap_fill_requests.fetch_add(1, Ordering::Relaxed);
        SharedFrame::new(resync_frame(since_seq))
    }

    pub(super) fn subscribe(
        &self,
        scope: StreamScope,
        since_seq: u64,
    ) -> impl Stream<Item = Arc<SharedFrame>> + use<> {
        let subscription = self.register(scope, since_seq);
        futures::stream::poll_fn(move |cx| {
            let subscriber = &subscription.subscriber;
            let delivery = {
                let mut inbox = subscriber
                    .inbox
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let frame = if inbox.prefer_notices {
                    inbox.pop_notice().or_else(|| inbox.frames.pop())
                } else {
                    inbox.frames.pop().or_else(|| inbox.pop_notice())
                };
                if frame.is_some() {
                    inbox.prefer_notices = !inbox.prefer_notices;
                } else {
                    let ready = inbox.ready.get_or_insert_with(|| cx.waker().clone());
                    ready.clone_from(cx.waker());
                }
                frame
            };
            match delivery {
                Some(Delivery::Frame(frame)) => Poll::Ready(Some(frame)),
                Some(Delivery::Resync) => {
                    Poll::Ready(Some(subscription.hub.request_gap_fill(since_seq)))
                }
                None => Poll::Pending,
            }
        })
    }

    fn register(&self, scope: StreamScope, since_seq: u64) -> Subscription {
        let mut routes = self
            .routes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Snapshot source positions under the routing lock. An event consumed
        // after a tail snapshot cannot select recipients until insertion finishes.
        let tails = self
            .sources
            .get()
            .and_then(Weak::upgrade)
            .map_or([u64::MAX; SOURCE_COUNT], |sources| sources.tails());
        let subscriber = Arc::new(Subscriber {
            tails,
            since_seq,
            inbox: Mutex::default(),
        });
        routes.change(scope, &subscriber, true);
        Subscription {
            hub: self.clone(),
            scope,
            subscriber,
        }
    }

    fn engine_targets(
        &self,
        index: u64,
        session: Option<SessionId>,
        seq: u64,
        list: ListEvent,
    ) -> EngineTargets {
        let routes = self
            .routes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let eligible =
            |sub: &&Arc<Subscriber>| index > sub.tails[0] && (seq == 0 || seq > sub.since_seq);
        EngineTargets {
            local: session
                .and_then(|id| routes.by_session.get(&id))
                .into_iter()
                .flatten()
                .filter(eligible)
                .cloned()
                .collect(),
            global: routes.global_all.iter().filter(eligible).cloned().collect(),
            sidebar: if seq > 0 && !matches!(list, ListEvent::Never) {
                routes
                    .global_list_and_interactions
                    .iter()
                    .filter(eligible)
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            },
        }
    }

    fn parent(&self, session: SessionId) -> Option<Option<SessionId>> {
        self.parents
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&session)
            .copied()
    }

    async fn resolve_parent(
        &self,
        st: &ServerState,
        session: SessionId,
    ) -> Option<Option<SessionId>> {
        if let Some(parent) = self.parent(session) {
            return Some(parent);
        }

        #[cfg(test)]
        {
            let gate = self
                .lookup_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
                .filter(|gate| gate.session == session);
            if let Some(gate) = gate {
                gate.entered.notify_one();
                let _ = gate.release.notified().await;
            }
        }

        let projection = st.engine.read_projection_shared(session).await.ok()?;
        projection.session.id?;
        let parent = projection.session.parent;
        self.parents
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(session)
            .or_insert(parent);
        Some(parent)
    }

    pub(crate) fn forget_sessions(&self, sessions: &[SessionId]) {
        let mut parents = self
            .parents
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for session in sessions {
            parents.remove(session);
        }
    }
}

type Recipients = Vec<Arc<Subscriber>>;

#[derive(Default)]
struct Routes {
    by_session: HashMap<SessionId, Recipients>,
    by_ancestor_interactions: HashMap<SessionId, Recipients>,
    global_list_and_interactions: Recipients,
    global_all: Recipients,
}

impl Routes {
    fn change(&mut self, scope: StreamScope, subscriber: &Arc<Subscriber>, insert: bool) {
        fn change_bucket(bucket: &mut Recipients, subscriber: &Arc<Subscriber>, insert: bool) {
            if insert {
                bucket.push(subscriber.clone());
            } else {
                bucket.retain(|other| !Arc::ptr_eq(other, subscriber));
            }
        }

        fn change_session(
            index: &mut HashMap<SessionId, Recipients>,
            session: SessionId,
            subscriber: &Arc<Subscriber>,
            insert: bool,
        ) {
            if insert {
                index.entry(session).or_default().push(subscriber.clone());
            } else if let std::collections::hash_map::Entry::Occupied(mut entry) =
                index.entry(session)
            {
                change_bucket(entry.get_mut(), subscriber, false);
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }

        match scope {
            StreamScope::Session {
                session,
                descendants,
            } => {
                change_session(&mut self.by_session, session, subscriber, insert);
                if descendants {
                    change_session(
                        &mut self.by_ancestor_interactions,
                        session,
                        subscriber,
                        insert,
                    );
                }
            }
            StreamScope::Global { interactions_only } => {
                let bucket = if interactions_only {
                    &mut self.global_list_and_interactions
                } else {
                    &mut self.global_all
                };
                change_bucket(bucket, subscriber, insert);
            }
        }
    }

    fn globals(&self) -> impl Iterator<Item = &Arc<Subscriber>> {
        self.global_all
            .iter()
            .chain(&self.global_list_and_interactions)
    }
}

struct Subscription {
    hub: FrameHub,
    scope: StreamScope,
    subscriber: Arc<Subscriber>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub
            .routes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .change(self.scope, &self.subscriber, false);
    }
}

struct Subscriber {
    tails: [u64; SOURCE_COUNT],
    since_seq: u64,
    inbox: Mutex<Inbox>,
}

#[derive(Default)]
struct Inbox {
    frames: Queue,
    notices: Queue,
    prefer_notices: bool,
    ready: Option<Waker>,
    engine_cut: u64,
    tree_cuts: [u64; 2],
    catalog_refresh: Option<Delivery>,
    projects_refresh: Option<Delivery>,
}

impl Inbox {
    fn pop_notice(&mut self) -> Option<Delivery> {
        self.catalog_refresh
            .take()
            .or_else(|| self.projects_refresh.take())
            .or_else(|| self.notices.pop())
    }
}

#[derive(Default)]
struct Queue {
    entries: VecDeque<Delivery>,
    lagged: bool,
}

impl Queue {
    fn pop(&mut self) -> Option<Delivery> {
        if std::mem::take(&mut self.lagged) {
            Some(Delivery::Resync)
        } else {
            self.entries.pop_front()
        }
    }
}

#[derive(Clone)]
enum Delivery {
    Frame(Arc<SharedFrame>),
    Resync,
}

#[derive(Clone, Copy)]
enum Route {
    Engine(u64),
    Tree { source: usize, index: u64 },
    Notice,
    CatalogRefresh,
    ProjectsRefresh,
}

fn deliver(recipients: Recipients, frame: &Delivery, route: Route, capacity: usize) {
    for subscriber in recipients {
        let ready = {
            let mut inbox = subscriber
                .inbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !inbox.push(frame, route, capacity) {
                continue;
            }
            inbox.ready.take()
        };
        if let Some(ready) = ready {
            ready.wake();
        }
    }
}

impl Inbox {
    fn push(&mut self, frame: &Delivery, route: Route, capacity: usize) -> bool {
        let gap = matches!(frame, Delivery::Resync);
        let queue = match route {
            Route::Engine(index) => {
                if index <= self.engine_cut {
                    return false;
                }
                if gap {
                    self.engine_cut = index;
                }
                &mut self.frames
            }
            Route::Tree { source, index } => {
                let cut = &mut self.tree_cuts[source - 1];
                if index <= *cut {
                    return false;
                }
                if gap {
                    *cut = index;
                }
                &mut self.notices
            }
            Route::Notice => &mut self.notices,
            Route::CatalogRefresh => {
                self.catalog_refresh = Some(frame.clone());
                return true;
            }
            Route::ProjectsRefresh => {
                self.projects_refresh = Some(frame.clone());
                return true;
            }
        };
        if gap || queue.entries.len() == capacity {
            // Buffered asks can contradict the snapshot fetched on resync.
            if gap || !matches!(route, Route::Engine(_)) {
                queue.entries.clear();
            } else {
                queue.entries.pop_front();
            }
            queue.lagged = true;
        }
        if !gap {
            queue.entries.push_back(frame.clone());
        }
        true
    }
}

/// The source cursor and receive are advanced under the same lock as a
/// subscriber's tail snapshot. Wake receivers carry no event data into fan-out.
struct Source<T: Clone> {
    cursor: Mutex<SourceCursor<T>>,
}

struct SourceCursor<T> {
    receiver: tokio::sync::broadcast::Receiver<T>,
    consumed: u64,
}

impl<T: Clone> Source<T> {
    fn new(
        receiver: tokio::sync::broadcast::Receiver<T>,
    ) -> (Self, tokio::sync::broadcast::Receiver<T>) {
        let wake = receiver.resubscribe();
        (
            Self {
                cursor: Mutex::new(SourceCursor {
                    receiver,
                    consumed: 0,
                }),
            },
            wake,
        )
    }

    fn tail(&self) -> u64 {
        let cursor = self
            .cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cursor.consumed + cursor.receiver.len() as u64
    }

    fn try_recv(&self) -> Option<(u64, Result<T, tokio::sync::broadcast::error::RecvError>)> {
        use tokio::sync::broadcast::error::{RecvError, TryRecvError};
        let mut cursor = self
            .cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = cursor.receiver.try_recv();
        let value = match result {
            Ok(value) => {
                cursor.consumed += 1;
                Ok(value)
            }
            Err(TryRecvError::Lagged(skipped)) => {
                cursor.consumed += skipped;
                Err(RecvError::Lagged(skipped))
            }
            Err(TryRecvError::Closed) => Err(RecvError::Closed),
            Err(TryRecvError::Empty) => return None,
        };
        Some((cursor.consumed, value))
    }

    async fn recv(
        &self,
        wake: &mut tokio::sync::broadcast::Receiver<T>,
    ) -> (u64, Result<T, tokio::sync::broadcast::error::RecvError>) {
        loop {
            if let Some(value) = self.try_recv() {
                return value;
            }
            let _ = wake.recv().await;
        }
    }
}

struct Sources {
    bus: Source<hya_native_v3_wire::domain::Envelope>,
    permissions: Source<PendingEvent>,
    questions: Source<PendingEvent>,
    catalogs: Source<Value>,
    projects: Source<()>,
    sessions: Source<crate::server::session_list::SessionListNotice>,
    session_grants: Source<crate::engine::engine::SessionGrantChange>,
}

impl Sources {
    fn tails(&self) -> [u64; SOURCE_COUNT] {
        [
            self.bus.tail(),
            self.permissions.tail(),
            self.questions.tail(),
            self.catalogs.tail(),
            self.projects.tail(),
            self.sessions.tail(),
            self.session_grants.tail(),
        ]
    }
}

#[derive(Clone, Copy)]
enum ListEvent {
    Always,
    Never,
    Root(SessionId),
}

#[derive(Default)]
struct EngineTargets {
    local: Recipients,
    global: Recipients,
    sidebar: Recipients,
}

struct EngineFrame {
    envelope: hya_native_v3_wire::domain::Envelope,
    encoded: OnceLock<Option<Delivery>>,
}

impl EngineFrame {
    fn encode(&self, st: &ServerState) -> Option<&Delivery> {
        self.encoded
            .get_or_init(|| {
                counted_stream_event(st, &self.envelope).map(|event| {
                    Delivery::Frame(SharedFrame::new(pb::StreamFrame {
                        frame: Some(pb::stream_frame::Frame::Event(event)),
                    }))
                })
            })
            .as_ref()
    }
}

struct EngineWork {
    index: u64,
    recipients: Recipients,
    input: EngineInput,
}

enum EngineInput {
    Frame(Arc<EngineFrame>),
    BeforeRootLookup(Arc<EngineFrame>, oneshot::Sender<()>),
    CheckRoot(Arc<EngineFrame>, SessionId, Option<oneshot::Receiver<()>>),
    Resync,
}

/// Subscribe to all inputs before returning the router. Only ingress and
/// global streams need total engine order. Session work stays in order within
/// a worker, while different workers can convert and deliver concurrently.
pub(crate) fn spawn_frame_hub(st: &ServerState) {
    let (bus, bus_wake) = Source::new(st.engine.bus().subscribe_stream());
    let (permissions, mut permission_wake) = Source::new(st.permission_requests.subscribe());
    let (questions, mut question_wake) = Source::new(st.question_requests.subscribe());
    let (catalogs, mut catalog_wake) = Source::new(st.catalog_updates.subscribe());
    let (projects, mut project_wake) = Source::new(st.projects_updates.subscribe());
    let (sessions, mut session_wake) = Source::new(st.session_list.subscribe());
    let (session_grants, mut session_grant_wake) =
        Source::new(st.engine.subscribe_session_grants());
    let sources = Arc::new(Sources {
        bus,
        permissions,
        questions,
        catalogs,
        projects,
        sessions,
        session_grants,
    });
    assert!(
        st.frames.sources.set(Arc::downgrade(&sources)).is_ok(),
        "frame hub started twice"
    );

    let capacity = st.frames.capacity;
    let workers = std::array::from_fn(|_| {
        let (work, mut pending) = EngineLane::new(capacity);
        let state = st.clone();
        st.spawn_background(async move {
            while let Some(batch) = pending.recv().await {
                drop(batch.reservation);
                for job in batch.jobs {
                    job.run(&state).await;
                }
            }
        });
        work
    });
    st.spawn_background(route_engine(
        st.frames.clone(),
        sources.clone(),
        bus_wake,
        workers,
    ));

    let (tree, mut ancestry) = mpsc::channel::<TreeWork>(NOTICE_CAPACITY);
    let state = st.clone();
    st.spawn_background(async move {
        while let Some(work) = ancestry.recv().await {
            work.run(&state).await;
        }
    });

    let state = st.clone();
    st.spawn_background(async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            tokio::select! {
                _ = state.streams.closed() => break,
                (index, received) = sources.permissions.recv(&mut permission_wake) => match received {
                    Ok(event) => route_interaction(&state.frames, &tree, 1, index, event),
                    Err(RecvError::Lagged(_)) => state.frames.interaction_gap(1, index),
                    Err(RecvError::Closed) => break,
                },
                (index, received) = sources.questions.recv(&mut question_wake) => match received {
                    Ok(event) => route_interaction(&state.frames, &tree, 2, index, event),
                    Err(RecvError::Lagged(_)) => state.frames.interaction_gap(2, index),
                    Err(RecvError::Closed) => break,
                },
                (index, received) = sources.session_grants.recv(&mut session_grant_wake) => match received {
                    Ok(change) => route_interaction(
                        &state.frames, &tree, SESSION_GRANTS_SOURCE, index, PendingEvent::SessionGrantChanged(change),
                    ),
                    Err(RecvError::Lagged(_)) => state.frames.interaction_gap(SESSION_GRANTS_SOURCE, index),
                    Err(RecvError::Closed) => break,
                },
                (index, received) = sources.catalogs.recv(&mut catalog_wake) => match received {
                    Ok(notice) => state.frames.notice(3, index, true, || catalog_updated_frame(&notice)),
                    Err(RecvError::Lagged(_)) => deliver_notice(
                        state.frames.notice_targets(3, index, true),
                        Route::CatalogRefresh,
                        || catalog_updated_frame(&Value::Null),
                    ),
                    Err(RecvError::Closed) => break,
                },
                (index, received) = sources.projects.recv(&mut project_wake) => match received {
                    Ok(()) => state.frames.notice(4, index, false, projects_updated_frame),
                    Err(RecvError::Lagged(_)) => deliver_notice(
                        state.frames.notice_targets(4, index, false),
                        Route::ProjectsRefresh,
                        projects_updated_frame,
                    ),
                    Err(RecvError::Closed) => break,
                },
                (index, received) = sources.sessions.recv(&mut session_wake) => match received {
                    Ok(notice) => state.frames.notice(5, index, false, || session_list_frame(notice)),
                    Err(RecvError::Lagged(_)) => {
                        let targets = state.frames.notice_targets(5, index, false);
                        deliver(targets, &Delivery::Resync, Route::Notice, NOTICE_CAPACITY);
                    }
                    Err(RecvError::Closed) => break,
                },
            }
        }
    });
}

async fn route_engine(
    hub: FrameHub,
    sources: Arc<Sources>,
    mut wake: tokio::sync::broadcast::Receiver<hya_native_v3_wire::domain::Envelope>,
    workers: [EngineLane; ENGINE_WORKERS],
) {
    use tokio::sync::broadcast::error::RecvError;
    let hash = &hub.worker_hash;
    let worker_for = |session| session_worker(hash, session);
    let batch_limit = ENGINE_BATCH.min(hub.capacity);
    loop {
        let mut next = Some(sources.bus.recv(&mut wake).await);
        let mut batches: [Vec<EngineWork>; ENGINE_WORKERS] = Default::default();
        let mut closed = false;
        // Drain only work already available, then cross each worker queue
        // once. There is no wait to fill a batch on an idle source.
        for offset in 0..batch_limit {
            let Some((index, result)) = next else { break };
            match result {
                Ok(envelope) => {
                    let session = envelope.event.session();
                    if let hya_native_v3_wire::domain::Event::SessionCreated {
                        session,
                        parent,
                        ..
                    } = &envelope.event
                    {
                        hub.parents
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(*session, *parent);
                    }
                    let list = match session_list_event(&envelope.event) {
                        ListEvent::Root(session) => match hub.parent(session) {
                            Some(None) => ListEvent::Always,
                            Some(Some(_)) => ListEvent::Never,
                            None => ListEvent::Root(session),
                        },
                        list => list,
                    };
                    let targets = hub.engine_targets(index, session, envelope.seq.0, list);
                    EngineWork::schedule(
                        &mut batches,
                        worker_for(session),
                        targets,
                        index,
                        envelope,
                        list,
                    );
                }
                Err(RecvError::Lagged(_)) => {
                    // The missing envelopes could belong to any session.
                    let routes = hub
                        .routes
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let eligible = |sub: &&Arc<Subscriber>| index > sub.tails[0];
                    let mut recipients: [Recipients; ENGINE_WORKERS] = Default::default();
                    for (&session, subscribers) in &routes.by_session {
                        recipients[worker_for(Some(session))]
                            .extend(subscribers.iter().filter(eligible).cloned());
                    }
                    recipients[GLOBAL_WORKER]
                        .extend(routes.global_all.iter().filter(eligible).cloned());
                    recipients[SIDEBAR_WORKER].extend(
                        routes
                            .global_list_and_interactions
                            .iter()
                            .filter(eligible)
                            .cloned(),
                    );
                    for (batch, recipients) in batches.iter_mut().zip(recipients) {
                        if !recipients.is_empty() {
                            batch.push(EngineWork {
                                index,
                                recipients,
                                input: EngineInput::Resync,
                            });
                        }
                    }
                }
                Err(RecvError::Closed) => {
                    closed = true;
                    break;
                }
            }
            next = if offset + 1 < batch_limit {
                sources.bus.try_recv()
            } else {
                None
            };
        }
        for (worker, batch) in workers.iter().zip(batches) {
            worker.submit(batch, hub.capacity);
        }
        if closed {
            return;
        }
    }
}

fn session_worker(hash: &RandomState, session: Option<SessionId>) -> usize {
    hash.hash_one(session) as usize % SESSION_WORKERS
}

struct EngineLane {
    pending: mpsc::UnboundedSender<QueuedBatch>,
    slots: Arc<Semaphore>,
}

struct QueuedBatch {
    jobs: Vec<EngineWork>,
    reservation: OwnedSemaphorePermit,
}

impl EngineLane {
    fn new(capacity: usize) -> (Self, mpsc::UnboundedReceiver<QueuedBatch>) {
        let (pending, receive) = mpsc::unbounded_channel();
        (
            Self {
                pending,
                slots: Arc::new(Semaphore::new(capacity)),
            },
            receive,
        )
    }

    fn submit(&self, jobs: Vec<EngineWork>, capacity: usize) {
        if jobs.is_empty() {
            return;
        }
        // Charge by job, so short ingress batches don't consume more queue
        // space per event. Reserving cannot stall the other lanes.
        match self.slots.clone().try_acquire_many_owned(jobs.len() as u32) {
            Ok(reservation) => {
                let _ = self.pending.send(QueuedBatch { jobs, reservation });
            }
            Err(_) => {
                for job in jobs {
                    deliver(
                        job.recipients,
                        &Delivery::Resync,
                        Route::Engine(job.index),
                        capacity,
                    );
                }
            }
        }
    }
}

impl EngineWork {
    fn schedule(
        batches: &mut [Vec<Self>; ENGINE_WORKERS],
        worker: usize,
        targets: EngineTargets,
        index: u64,
        envelope: hya_native_v3_wire::domain::Envelope,
        list: ListEvent,
    ) {
        let EngineTargets {
            local,
            global,
            sidebar,
        } = targets;
        if local.is_empty() && global.is_empty() && sidebar.is_empty() {
            return;
        }
        let frame = Arc::new(EngineFrame {
            envelope,
            encoded: OnceLock::new(),
        });
        let mut after_local = None;
        if !local.is_empty() {
            let input = if !sidebar.is_empty() && matches!(list, ListEvent::Root(_)) {
                let (done, ready) = oneshot::channel();
                after_local = Some(ready);
                EngineInput::BeforeRootLookup(frame.clone(), done)
            } else {
                EngineInput::Frame(frame.clone())
            };
            batches[worker].push(Self {
                index,
                recipients: local,
                input,
            });
        }
        if !global.is_empty() {
            batches[GLOBAL_WORKER].push(Self {
                index,
                recipients: global,
                input: EngineInput::Frame(frame.clone()),
            });
        }
        if !sidebar.is_empty() {
            let input = match list {
                ListEvent::Root(session) => EngineInput::CheckRoot(frame, session, after_local),
                _ => EngineInput::Frame(frame),
            };
            batches[SIDEBAR_WORKER].push(Self {
                index,
                recipients: sidebar,
                input,
            });
        }
    }

    async fn run(self, st: &ServerState) {
        let Self {
            index,
            recipients,
            input,
        } = self;
        let push = |recipients, delivery: &Delivery| {
            deliver(
                recipients,
                delivery,
                Route::Engine(index),
                st.frames.capacity,
            );
        };
        match input {
            EngineInput::Frame(frame) => {
                if let Some(frame) = frame.encode(st) {
                    push(recipients, frame);
                }
            }
            EngineInput::BeforeRootLookup(frame, done) => {
                if let Some(frame) = frame.encode(st) {
                    push(recipients, frame);
                }
                drop(done);
            }
            EngineInput::CheckRoot(frame, session, local) => {
                // Only the sidebar lane waits for this lookup. If the local
                // batch was dropped, its gap was marked before releasing us.
                if let Some(local) = local {
                    let _ = local.await;
                }
                if st.frames.resolve_parent(st, session).await == Some(None)
                    && let Some(frame) = frame.encode(st)
                {
                    push(recipients, frame);
                }
            }
            EngineInput::Resync => push(recipients, &Delivery::Resync),
        }
    }
}

impl FrameHub {
    fn notice_targets(&self, source: usize, index: u64, include_sessions: bool) -> Recipients {
        let routes = self
            .routes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        routes
            .globals()
            .chain(
                include_sessions
                    .then_some(&routes.by_session)
                    .into_iter()
                    .flat_map(HashMap::values)
                    .flatten(),
            )
            .filter(|sub| index > sub.tails[source])
            .cloned()
            .collect()
    }

    fn notice(
        &self,
        source: usize,
        index: u64,
        include_sessions: bool,
        frame: impl FnOnce() -> pb::StreamFrame,
    ) {
        deliver_notice(
            self.notice_targets(source, index, include_sessions),
            Route::Notice,
            frame,
        );
    }
}

fn deliver_notice(recipients: Recipients, route: Route, frame: impl FnOnce() -> pb::StreamFrame) {
    if !recipients.is_empty() {
        deliver(
            recipients,
            &Delivery::Frame(SharedFrame::new(frame())),
            route,
            NOTICE_CAPACITY,
        );
    }
}

fn session_list_event(event: &hya_native_v3_wire::domain::Event) -> ListEvent {
    match event {
        hya_native_v3_wire::domain::Event::SessionCreated { parent, .. } => {
            if parent.is_none() {
                ListEvent::Always
            } else {
                ListEvent::Never
            }
        }
        // A bundle's facts on a root session (a team's member archived or
        // revived) change what clients show for that session tree.
        hya_native_v3_wire::domain::Event::Extension { session, .. }
        | hya_native_v3_wire::domain::Event::SessionTitled { session, .. }
        | hya_native_v3_wire::domain::Event::AgentSwitched { session, .. }
        | hya_native_v3_wire::domain::Event::ModelSwitched { session, .. }
        | hya_native_v3_wire::domain::Event::SessionPermissionModeSet { session, .. }
        | hya_native_v3_wire::domain::Event::SessionArchived { session, .. }
        | hya_native_v3_wire::domain::Event::SessionUnarchived { session, .. } => {
            ListEvent::Root(*session)
        }
        _ => ListEvent::Never,
    }
}

/// Bound lineage walks for a descendant interaction.
const MAX_LINEAGE_HOPS: usize = 32;

#[allow(clippy::large_enum_variant)]
enum InteractionDelivery {
    Encoded(Delivery),
    Pending(PendingEvent),
}

struct TreeWork {
    source: usize,
    index: u64,
    session: SessionId,
    frame: InteractionDelivery,
}

impl FrameHub {
    fn interaction_gap(&self, source: usize, index: u64) {
        deliver(
            self.notice_targets(source, index, true),
            &Delivery::Resync,
            Route::Tree { source, index },
            NOTICE_CAPACITY,
        );
    }

    fn tree_gap(&self, source: usize, index: u64, origin: SessionId) {
        let recipients = self
            .routes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_ancestor_interactions
            .iter()
            .filter(|(session, _)| **session != origin)
            .flat_map(|(_, subscribers)| subscribers)
            .filter(|sub| index > sub.tails[source])
            .cloned()
            .collect();
        deliver(
            recipients,
            &Delivery::Resync,
            Route::Tree { source, index },
            NOTICE_CAPACITY,
        );
    }
}

fn route_interaction(
    hub: &FrameHub,
    tree: &mpsc::Sender<TreeWork>,
    source: usize,
    index: u64,
    event: PendingEvent,
) {
    let session = match &event {
        PendingEvent::PermissionRequested(view) => view.session,
        PendingEvent::QuestionRequested(view) => Some(view.session),
        PendingEvent::Resolved { session, .. } => *session,
        PendingEvent::SessionGrantChanged(change) => Some(change.session),
    };
    let Some(session) = session else {
        hub.notice(source, index, true, || interaction_frame(event));
        return;
    };
    let (recipients, walk) = {
        let routes = hub
            .routes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let recipients = routes
            .globals()
            .chain(routes.by_session.get(&session).into_iter().flatten())
            .filter(|sub| index > sub.tails[source])
            .cloned()
            .collect::<Recipients>();
        // A known root has no ancestors to notify.
        let walk = routes.by_ancestor_interactions.len()
            > usize::from(routes.by_ancestor_interactions.contains_key(&session));
        (recipients, walk)
    };
    let frame = if recipients.is_empty() {
        InteractionDelivery::Pending(event)
    } else {
        let frame = Delivery::Frame(SharedFrame::new(interaction_frame(event)));
        deliver(recipients, &frame, Route::Notice, NOTICE_CAPACITY);
        InteractionDelivery::Encoded(frame)
    };
    if walk
        && hub.parent(session) != Some(None)
        && let Err(mpsc::error::TrySendError::Full(_)) = tree.try_send(TreeWork {
            source,
            index,
            session,
            frame,
        })
    {
        hub.tree_gap(source, index, session);
    }
}

impl TreeWork {
    async fn run(self, st: &ServerState) {
        let mut current = self.session;
        let mut recipients = Recipients::new();
        for _ in 0..MAX_LINEAGE_HOPS {
            let Some(Some(parent)) = st.frames.resolve_parent(st, current).await else {
                break;
            };
            let routes = st
                .frames
                .routes
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            recipients.extend(
                routes
                    .by_ancestor_interactions
                    .get(&parent)
                    .into_iter()
                    .flatten()
                    .filter(|sub| self.index > sub.tails[self.source])
                    .cloned(),
            );
            current = parent;
        }
        if !recipients.is_empty() {
            let frame = match self.frame {
                InteractionDelivery::Encoded(frame) => frame,
                InteractionDelivery::Pending(event) => {
                    Delivery::Frame(SharedFrame::new(interaction_frame(event)))
                }
            };
            deliver(
                recipients,
                &frame,
                Route::Tree {
                    source: self.source,
                    index: self.index,
                },
                NOTICE_CAPACITY,
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "hub_tests.rs"]
mod tests;
