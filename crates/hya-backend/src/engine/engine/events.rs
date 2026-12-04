use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock, Weak};
use std::time::Duration;

use tokio::runtime::{Builder, Handle, Id};
use tokio::sync::{OwnedMutexGuard, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use hya_native_v3_wire::domain::{
    ActorClaim, Envelope, Event, EventSeq, Projection, SessionId, now_millis,
};
use hya_store::StoreHealth;
use hya_tool::host_runtime::NativeService;

use super::SessionEngine;
use super::host_runtime::StagedEvent;
use super::tool_reservation::ToolReservation;
use crate::core::error::CoreError;
use crate::engine::catalog_scope::ScopePin;
use crate::engine::hooks::{HookChain, activation_hook_for, scope_optional_activation_hooks};
use crate::engine::store_bridge::{
    SessionStoreExt as _, ToolResultBatch, commit_staged_tool_results,
};
use crate::engine::{EventBus, SessionActivity};

const OBSERVER_QUEUE_CAP: usize = 256;
// An observer can be waiting on the turn lease held by this emitter.
const OBSERVER_BATCH_WAIT: Duration = Duration::from_millis(25);

pub(super) struct ObserverChains {
    chains: [Option<Arc<HookChain>>; 4],
    filtered_live: bool,
    scope_pin: Option<ScopePin>,
}

pub(super) struct CachedObserverChains {
    chains: [Option<Weak<HookChain>>; 4],
    filtered_live: bool,
    scope_pin: Option<ScopePin>,
}

impl CachedObserverChains {
    pub(super) fn upgrade(&self) -> ObserverChains {
        ObserverChains {
            chains: std::array::from_fn(|i| self.chains[i].as_ref().and_then(Weak::upgrade)),
            filtered_live: self.filtered_live,
            scope_pin: self.scope_pin.clone(),
        }
    }
}

impl ObserverChains {
    pub(super) fn downgrade(&self) -> CachedObserverChains {
        CachedObserverChains {
            chains: std::array::from_fn(|i| self.chains[i].as_ref().map(Arc::downgrade)),
            filtered_live: self.filtered_live,
            scope_pin: self.scope_pin.clone(),
        }
    }

    fn enqueue_scoped_events(&mut self, envelope: &Envelope) {
        for chain in &mut self.chains {
            if chain
                .as_ref()
                .is_some_and(|chain| !chain.enqueue_scoped_events(envelope))
            {
                *chain = None;
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.chains.iter().all(Option::is_none)
    }
}

struct ServiceScope {
    pin: ScopePin,
    services: Arc<RwLock<Vec<Arc<dyn NativeService>>>>,
}

enum ObserverTask {
    Deliver(ObserverChains, Box<Envelope>, Option<ServiceScope>),
    Flush(oneshot::Sender<()>),
}

/// Bounded FIFO for sequential callbacks on a dedicated runtime.
pub(super) struct EventObserverDispatcher {
    sender: mpsc::Sender<ObserverTask>,
    runtime_id: Arc<OnceLock<Id>>,
    dropped_live: AtomicU64,
    dropped_durable: AtomicU64,
}

impl EventObserverDispatcher {
    pub(super) fn new(bus: EventBus) -> Self {
        let (sender, mut receiver) = mpsc::channel(OBSERVER_QUEUE_CAP);
        let runtime_id = Arc::new(OnceLock::new());
        let worker_id = Arc::clone(&runtime_id);
        let spawn = std::thread::Builder::new()
            .name("hya-event-observers".to_string())
            .spawn(move || {
                let runtime = match Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        tracing::warn!(%error, "failed to build event observer runtime");
                        return;
                    }
                };
                let _ = worker_id.set(runtime.handle().id());
                runtime.block_on(async {
                    while let Some(task) = receiver.recv().await {
                        match task {
                            ObserverTask::Deliver(chains, envelope, service_scope) => {
                                // A native observer can start background work after
                                // the original turn boundary was published.
                                let probe = match envelope.event {
                                    Event::MessageStarted {
                                        session,
                                        role: hya_native_v3_wire::domain::Role::Assistant,
                                        ..
                                    } => Some(session),
                                    _ => None,
                                };
                                // Keep the runtime driving tasks spawned and awaited by callbacks.
                                let callback = tokio::task::spawn_blocking(move || {
                                    let _pin = chains.scope_pin;
                                    for chain in chains.chains.into_iter().flatten() {
                                        chain.dispatch_legacy_event(&envelope);
                                    }
                                });
                                if let Err(error) = callback.await {
                                    tracing::warn!(%error, "event observer callback failed");
                                }
                                if let Some(session) = probe {
                                    if let Some(ServiceScope { pin, services }) = service_scope {
                                        let services = services
                                            .read()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .clone();
                                        if services.iter().any(|service| service.is_session_busy(session)) {
                                            tokio::spawn(async move {
                                                let _pin = pin;
                                                for service in services {
                                                    if let Err(error) = service.wait_session_idle(session).await {
                                                        tracing::warn!(%session, %error, "could not await scoped service work");
                                                    }
                                                }
                                            });
                                        }
                                    }
                                    bus.publish_activity(SessionActivity::ServiceProbe(session));
                                }
                            }
                            ObserverTask::Flush(done) => {
                                let _ = done.send(());
                            }
                        }
                    }
                });
            });
        if let Err(error) = spawn {
            tracing::warn!(%error, "failed to spawn event observer thread");
        }
        Self {
            sender,
            runtime_id,
            dropped_live: AtomicU64::new(0),
            dropped_durable: AtomicU64::new(0),
        }
    }
}

impl EventObserverDispatcher {
    fn in_callback_context(&self) -> bool {
        self.runtime_id
            .get()
            .is_some_and(|id| Handle::try_current().is_ok_and(|current| current.id() == *id))
    }

    fn dropped(&self, live: bool) {
        let counter = if live {
            &self.dropped_live
        } else {
            &self.dropped_durable
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    async fn flush(&self) {
        // A callback or a task it spawned cannot wait for this FIFO.
        if self.in_callback_context() {
            return;
        }
        let (done, finished) = oneshot::channel();
        if self.sender.send(ObserverTask::Flush(done)).await.is_ok() {
            let _ = finished.await;
        }
    }
}

struct UndeliveredBatch<'a> {
    counter: &'a AtomicU64,
    remaining: u64,
}

impl Drop for UndeliveredBatch<'_> {
    fn drop(&mut self) {
        if self.remaining != 0 {
            self.counter.fetch_add(self.remaining, Ordering::Relaxed);
        }
    }
}

impl SessionEngine {
    /// Replay the full ordered event log for `session`.
    ///
    /// # Errors
    /// Returns store failures as [`CoreError::Store`].
    pub async fn replay(&self, session: SessionId) -> Result<Vec<Envelope>, CoreError> {
        Ok(self.store.replay(session).await?)
    }

    /// Return whether a Session has a durable event log.
    ///
    /// # Errors
    /// Returns store failures as [`CoreError::Store`].
    pub(crate) async fn session_exists(&self, session: SessionId) -> Result<bool, CoreError> {
        Ok(self.store.session_exists(session).await?)
    }

    /// Fold the session log into a projection.
    ///
    /// # Errors
    /// Returns store failures as [`CoreError::Store`].
    pub async fn read_projection(&self, session: SessionId) -> Result<Projection, CoreError> {
        Ok(self.store.read_projection(session).await?)
    }

    /// Shared handle to the session's folded projection, without a deep clone.
    ///
    /// Same fold as [`SessionEngine::read_projection`] (the store's projection
    /// cache); prefer it on hot paths that re-read large team-root logs.
    ///
    /// # Errors
    /// Returns store failures as [`CoreError::Store`].
    pub(crate) async fn read_projection_shared(
        &self,
        session: SessionId,
    ) -> Result<Arc<Projection>, CoreError> {
        Ok(self.store.read_projection_shared(session).await?)
    }

    pub(super) async fn emit(&self, session: SessionId, event: Event) -> Result<(), CoreError> {
        self.emit_batch_for_actor(None, session, vec![event]).await
    }

    pub(super) async fn emit_batch_for_actor(
        &self,
        actor_claim: Option<&ActorClaim>,
        session: SessionId,
        events: Vec<Event>,
    ) -> Result<(), CoreError> {
        let envelopes = self.commit_events(actor_claim, session, events).await?;
        self.emit_committed(envelopes).await;
        Ok(())
    }

    pub(super) async fn commit_events(
        &self,
        actor_claim: Option<&ActorClaim>,
        session: SessionId,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, CoreError> {
        Ok(match actor_claim {
            Some(claim) => self.store.commit_fenced(claim, session, events).await?,
            None => self.store.append_events(session, events).await?,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn emit_tool_result_with_staged(
        &self,
        actor_claim: Option<&ActorClaim>,
        session: SessionId,
        mut result: ToolResultBatch,
        staged: Vec<StagedEvent>,
        on_committed: Option<Box<dyn FnOnce() + Send>>,
        reservation: Option<Arc<ToolReservation>>,
        completion: OwnedMutexGuard<()>,
        cancel: &CancellationToken,
    ) -> Result<(), CoreError> {
        let mut callbacks = Vec::new();
        for staged in staged {
            result.staged.push(staged.event);
            callbacks.extend(staged.on_commit);
        }
        self.publish_tool_results(
            actor_claim,
            session,
            vec![result],
            on_committed.into_iter().collect(),
            callbacks,
            reservation.into_iter().collect(),
            completion,
            cancel,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn publish_tool_results(
        &self,
        actor_claim: Option<&ActorClaim>,
        session: SessionId,
        results: Vec<ToolResultBatch>,
        artifacts: Vec<Box<dyn FnOnce() + Send>>,
        callbacks: Vec<Box<dyn FnOnce() + Send>>,
        reservations: Vec<Arc<ToolReservation>>,
        completion: OwnedMutexGuard<()>,
        cancel: &CancellationToken,
    ) -> Result<(), CoreError> {
        if results.iter().all(|result| result.staged.is_empty()) && artifacts.is_empty() {
            let engine = self.clone();
            let activation = activation_hook_for(session);
            self.store
                .commit_tool_results_then(actor_claim, session, results, move |envelopes| {
                    scope_optional_activation_hooks(session, activation, async move {
                        let deliveries = engine.publish_committed(envelopes);
                        for on_commit in callbacks {
                            on_commit();
                        }
                        drop(completion);
                        drop(reservations);
                        engine.deliver_committed(deliveries).await;
                    })
                })
                .await?;
        } else {
            let engine = self.clone();
            let activation = activation_hook_for(session);
            commit_staged_tool_results(
                &self.store,
                actor_claim,
                session,
                results,
                cancel,
                move |envelopes| async move {
                    for artifact in artifacts {
                        artifact();
                    }
                    scope_optional_activation_hooks(
                        session,
                        activation,
                        engine.emit_committed(envelopes),
                    )
                    .await;
                    for on_commit in callbacks {
                        on_commit();
                    }
                    drop(completion);
                    drop(reservations);
                },
            )
            .await?;
        }
        Ok(())
    }

    /// Publish engine events after releasing store and message locks.
    pub(super) async fn emit_committed(&self, envelopes: Vec<Envelope>) {
        let deliveries = self.publish_committed(envelopes);
        self.deliver_committed(deliveries).await;
    }

    fn publish_committed(&self, envelopes: Vec<Envelope>) -> Vec<(ObserverChains, Envelope)> {
        envelopes
            .into_iter()
            .filter_map(|envelope| {
                if let Event::SessionPermissionModeSet { session, mode } = &envelope.event {
                    self.session_permissions.record_mode(
                        *session,
                        envelope.seq.0,
                        Some(mode.as_str()),
                    );
                }
                let mut chains = self.observer_chains(envelope.event.session(), false);
                chains.enqueue_scoped_events(&envelope);
                if chains.is_empty() {
                    self.bus.publish(envelope);
                    None
                } else {
                    self.bus.publish(envelope.clone());
                    Some((chains, envelope))
                }
            })
            .collect()
    }

    async fn deliver_committed(&self, deliveries: Vec<(ObserverChains, Envelope)>) {
        if deliveries.is_empty() {
            return;
        }

        // Healthy means any RAM-acknowledged prefix has also reached SQLite.
        let wait = !self.in_event_observer_context()
            && matches!(self.store.health(), StoreHealth::Healthy);
        let sender = &self.event_observers.sender;
        let mut undelivered = UndeliveredBatch {
            counter: &self.event_observers.dropped_durable,
            remaining: deliveries.len() as u64,
        };
        let mut until = wait.then(|| tokio::time::Instant::now() + OBSERVER_BATCH_WAIT);
        for (chains, envelope) in deliveries {
            let permit = if let Some(deadline) = until {
                match tokio::time::timeout_at(deadline, sender.reserve()).await {
                    Ok(Ok(permit)) => Some(permit),
                    Ok(Err(_)) => break,
                    Err(_) => {
                        until = None;
                        None
                    }
                }
            } else {
                sender.try_reserve().ok()
            };
            if let Some(permit) = permit {
                permit.send(self.observer_task(chains, envelope));
                undelivered.remaining -= 1;
            }
        }
    }

    /// Whether the current runtime belongs to this engine's observer dispatcher.
    ///
    /// Host adapters preserve this runtime when entering engine calls from callbacks.
    #[must_use]
    pub(crate) fn in_event_observer_context(&self) -> bool {
        self.event_observers.in_callback_context()
    }

    /// Publish onto the live bus immediately and offer best-effort hook delivery.
    ///
    /// Host-store callbacks use this path because an observer can itself append
    /// events while the observer FIFO is full.
    pub fn publish_envelopes(&self, envelopes: Vec<Envelope>) {
        for envelope in envelopes {
            self.publish_envelope(envelope);
        }
    }

    /// Wait until all prior accepted `event` observer deliveries complete.
    ///
    /// A call from an observer or a task on its runtime returns immediately.
    pub async fn flush_event_observers(&self) {
        self.event_observers.flush().await;
    }

    /// Cumulative observer drops as `(live, durable)` for this engine.
    ///
    /// A live envelope filtered from all registered observers counts once.
    /// Envelopes published with no observers registered do not count.
    #[must_use]
    pub fn dropped_observer_events(&self) -> (u64, u64) {
        (
            self.event_observers.dropped_live.load(Ordering::Relaxed),
            self.event_observers.dropped_durable.load(Ordering::Relaxed),
        )
    }

    /// Append and publish one event under an optional actor claim fence.
    ///
    /// # Errors
    /// Returns [`CoreError::StaleActorClaim`] if `claim` was superseded, or a store error.
    pub async fn emit_for_actor(
        &self,
        actor_claim: Option<&ActorClaim>,
        session: SessionId,
        event: Event,
    ) -> Result<(), CoreError> {
        match actor_claim {
            Some(claim) => {
                self.emit_batch_for_actor(Some(claim), session, vec![event])
                    .await
            }
            None => self.emit(session, event).await,
        }
    }

    pub(crate) async fn validate_actor_claim(
        &self,
        actor_claim: Option<&ActorClaim>,
    ) -> Result<(), CoreError> {
        if let Some(claim) = actor_claim {
            self.store.validate_actor_claim(claim).await?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn publish_live(&self, event: Event) {
        let check = read_in_code_tests::start(read_in_code_tests::Phase::Check);
        let chains = self.observer_chains(event.session(), true);
        read_in_code_tests::end(check);
        self.publish_turn_live(event, chains);
    }

    pub(super) fn publish_turn_live(&self, event: Event, chains: ObserverChains) {
        #[cfg(test)]
        crate::engine::hooks::publish_counts::LIVE_CLOCKS.with(|n| n.set(n.get() + 1));
        self.publish_to_observers(
            Envelope {
                seq: EventSeq(0),
                ts_millis: now_millis(),
                event,
            },
            chains,
        );
    }

    pub(crate) fn publish_envelope(&self, envelope: Envelope) {
        if let Event::SessionPermissionModeSet { session, mode } = &envelope.event {
            self.session_permissions
                .record_mode(*session, envelope.seq.0, Some(mode.as_str()));
        }
        #[cfg(test)]
        let check = read_in_code_tests::start(read_in_code_tests::Phase::Check);
        let chains = self.observer_chains(envelope.event.session(), envelope.seq == EventSeq(0));
        #[cfg(test)]
        read_in_code_tests::end(check);
        self.publish_to_observers(envelope, chains);
    }

    fn publish_to_observers(&self, envelope: Envelope, mut chains: ObserverChains) {
        chains.enqueue_scoped_events(&envelope);
        let live = envelope.seq == EventSeq(0);
        if chains.filtered_live {
            self.event_observers.dropped(true);
        }
        if !chains.is_empty() {
            #[cfg(test)]
            let dispatch = read_in_code_tests::start(read_in_code_tests::Phase::Dispatch);
            let permit = self.event_observers.sender.try_reserve();
            #[cfg(test)]
            read_in_code_tests::end(dispatch);
            if let Ok(permit) = permit {
                #[cfg(test)]
                let bus = read_in_code_tests::start(read_in_code_tests::Phase::Bus);
                self.bus.publish(envelope.clone());
                #[cfg(test)]
                read_in_code_tests::end(bus);
                permit.send(self.observer_task(chains, envelope));
                return;
            }
            self.event_observers.dropped(live);
        }
        #[cfg(test)]
        let bus = read_in_code_tests::start(read_in_code_tests::Phase::Bus);
        self.bus.publish(envelope);
        #[cfg(test)]
        read_in_code_tests::end(bus);
    }

    fn observer_task(&self, chains: ObserverChains, envelope: Envelope) -> ObserverTask {
        // A MessageStarted observer can launch a service after the turn has
        // released its binding. Carry the lease through the callback and hand
        // it to the service's idle waiter before releasing it.
        let service_scope = match &envelope.event {
            Event::MessageStarted {
                session,
                role: hya_native_v3_wire::domain::Role::Assistant,
                ..
            } => chains
                .scope_pin
                .clone()
                .or_else(|| self.active_turn_binding(*session)?.scope_pin())
                .map(|pin| ServiceScope {
                    pin,
                    services: Arc::clone(&self.native_services),
                }),
            _ => None,
        };
        ObserverTask::Deliver(chains, Box::new(envelope), service_scope)
    }

    pub(super) fn observer_chains(&self, session: Option<SessionId>, live: bool) -> ObserverChains {
        let activation = session.and_then(activation_hook_for);
        let native = if activation.is_none() {
            match session {
                Some(session) => self.session_native_hook_chain(session),
                None => self.runtime.native_hook_chain(false),
            }
        } else {
            None
        };
        let scoped = match activation {
            Some(chain) => {
                let pin = chain.scope_pin();
                Some((chain, pin))
            }
            None => session.and_then(|session| self.captured_session_hooks(session)),
        };
        let (scoped, pin) = scoped.map_or((None, None), |(chain, pin)| (Some(chain), pin));
        let candidates = [
            Some(Arc::clone(&self.hooks)),
            native,
            self.runtime.global_plugin_chain(),
            scoped,
        ];
        let mut has_observers = false;
        let chains = candidates.map(|chain| {
            chain.filter(|hooks| {
                if live {
                    has_observers |= hooks.observes(false);
                }
                hooks.observes(live)
            })
        });
        ObserverChains {
            scope_pin: chains[3].as_ref().and(pin),
            filtered_live: live && has_observers && chains.iter().all(Option::is_none),
            chains,
        }
    }
}

#[cfg(test)]
#[path = "event_read_in_code_tests.rs"]
mod read_in_code_tests;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::engine::engine::read_in_code_tests::engine;
    use crate::engine::hooks::{HookEntry, HookPoint};
    use hya_tool::host_runtime::NativeHook;
    use std::future::{Future, poll_fn};
    use std::sync::Mutex;
    use std::task::Poll;
    use std::time::Duration;

    const DEADLINE: Duration = Duration::from_secs(5);

    fn title(session: SessionId, text: &str) -> Event {
        Event::SessionTitled {
            session,
            title: text.into(),
        }
    }

    struct HeldObserver {
        entered: Mutex<Option<oneshot::Sender<()>>>,
        resume: Mutex<std::sync::mpsc::Receiver<SessionEngine>>,
        delivered: AtomicU64,
    }

    impl NativeHook for HeldObserver {
        fn id(&self) -> &str {
            "held-observer"
        }

        fn hook_points(&self) -> &[HookPoint] {
            &[HookPoint::EventObserve]
        }

        fn on_event(&self, envelope: &Envelope) {
            self.delivered.fetch_add(1, Ordering::Relaxed);
            if let Some(entered) = self.entered.lock().unwrap().take() {
                entered.send(()).unwrap();
                let engine = self.resume.lock().unwrap().recv_timeout(DEADLINE).unwrap();
                let session = envelope.event.session().unwrap();
                let callback = tokio::spawn(async move {
                    engine
                        .emit(session, title(session, "spawned callback"))
                        .await
                        .unwrap();
                    engine.flush_event_observers().await;
                    let host = engine.host_runtime();
                    host.session_store()
                        .append_events(session, None, vec![title(session, "callback")])
                        .await
                        .unwrap();
                    host.event_bus()
                        .publish(Envelope {
                            seq: EventSeq(0),
                            ts_millis: 0,
                            event: title(session, "callback broadcast"),
                        })
                        .unwrap();
                });
                Handle::current().block_on(callback).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn slow_observer_bounds_ingress_and_allows_reentrant_store_and_flush() {
        tokio::time::timeout(DEADLINE, async {
            let (entered, ready) = oneshot::channel();
            let (resume, wait) = std::sync::mpsc::sync_channel(1);
            let observer = Arc::new(HeldObserver {
                entered: Mutex::new(Some(entered)),
                resume: Mutex::new(wait),
                delivered: AtomicU64::new(0),
            });
            let mut engine = engine().await.with_hooks(observer.clone());
            let session = SessionId::new();

            // A native-only live update never takes a slot in the FIFO.
            engine.publish_live(title(session, "filtered"));
            assert_eq!(engine.event_observers.sender.capacity(), OBSERVER_QUEUE_CAP);
            assert_eq!(engine.dropped_observer_events(), (1, 0));

            let live_observer = Arc::new(read_in_code_tests::Observer::default());
            Arc::make_mut(&mut engine.hooks)
                .push(HookEntry::new(live_observer.clone()).with_live_events());

            engine.emit(session, title(session, "hold")).await.unwrap();
            ready.await.unwrap();
            let durable = OBSERVER_QUEUE_CAP / 2;
            for _ in durable..OBSERVER_QUEUE_CAP {
                engine.publish_live(title(session, "queued live"));
            }
            engine
                .emit_batch_for_actor(
                    None,
                    session,
                    vec![title(session, "queued durable"); durable],
                )
                .await
                .unwrap();
            assert_eq!(engine.event_observers.sender.capacity(), 0);

            let mut bus = engine.bus.subscribe();
            let extra = OBSERVER_QUEUE_CAP * 4;
            for _ in 0..extra {
                engine.publish_live(title(session, "shed live"));
            }
            for _ in 0..extra {
                assert_eq!(bus.try_recv().unwrap().seq, EventSeq(0));
            }
            assert_eq!(engine.dropped_observer_events(), (1 + extra as u64, 0));

            let cancelled_batch = tokio::spawn({
                let engine = engine.clone();
                async move {
                    engine
                        .emit_batch_for_actor(
                            None,
                            session,
                            vec![title(session, "batch first"), title(session, "batch last")],
                        )
                        .await
                }
            });
            assert_eq!(
                bus.recv().await.unwrap().event,
                title(session, "batch first")
            );
            // The full batch has reached the bus while observer capacity is still zero.
            assert_eq!(bus.try_recv().unwrap().event, title(session, "batch last"));
            assert!(!cancelled_batch.is_finished());
            cancelled_batch.abort();
            assert!(cancelled_batch.await.unwrap_err().is_cancelled());
            assert_eq!(engine.dropped_observer_events(), (1 + extra as u64, 2));

            let emitter = tokio::spawn({
                let engine = engine.clone();
                async move {
                    engine
                        .emit(session, title(session, "waiting durable"))
                        .await
                }
            });
            let committed = bus.recv().await.unwrap();
            assert_eq!(committed.event, title(session, "waiting durable"));
            assert!(!emitter.is_finished());

            let mut flush = std::pin::pin!(engine.flush_event_observers());
            poll_fn(|cx| {
                assert!(flush.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;

            resume.send(engine.clone()).unwrap();
            emitter.await.unwrap().unwrap();
            flush.await;
            assert_eq!(
                observer.delivered.load(Ordering::Relaxed),
                (durable + 2) as u64
            );
            assert_eq!(
                live_observer.0.load(Ordering::Relaxed),
                OBSERVER_QUEUE_CAP + 2
            );
            assert_eq!(engine.dropped_observer_events(), (1 + extra as u64, 4));
            let spawned = bus.recv().await.unwrap();
            assert_eq!(spawned.event, title(session, "spawned callback"));
            let callback = bus.recv().await.unwrap();
            assert!(callback.seq.0 > spawned.seq.0 && spawned.seq.0 > committed.seq.0);
            assert_eq!(callback.event, title(session, "callback"));
            assert_eq!(
                bus.recv().await.unwrap().event,
                title(session, "callback broadcast")
            );
            assert!(engine.replay(session).await.unwrap().contains(&callback));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn observer_hands_off_scope_lease_to_native_service() {
        use hya_native_v3_wire::domain::{MessageId, Role};
        use hya_tool::host_runtime::{HostError, HostRuntime, ServiceHealth};
        use tokio_util::sync::CancellationToken;

        #[derive(Default)]
        struct Service {
            started: CancellationToken,
            finish: CancellationToken,
        }

        #[async_trait::async_trait]
        impl NativeService for Service {
            fn id(&self) -> &str {
                "scope-test"
            }

            async fn start(&self, _: Arc<dyn HostRuntime>) -> Result<(), HostError> {
                Ok(())
            }

            async fn stop(&self) -> Result<(), HostError> {
                Ok(())
            }

            async fn health(&self) -> ServiceHealth {
                ServiceHealth::healthy("ready")
            }

            fn is_session_busy(&self, _: SessionId) -> bool {
                self.started.is_cancelled() && !self.finish.is_cancelled()
            }

            async fn wait_session_idle(&self, _: SessionId) -> Result<(), HostError> {
                self.finish.cancelled().await;
                Ok(())
            }
        }

        impl NativeHook for Service {
            fn id(&self) -> &str {
                "scope-test"
            }

            fn hook_points(&self) -> &[HookPoint] {
                &[HookPoint::EventObserve]
            }

            fn on_event(&self, _: &Envelope) {
                self.started.cancel();
            }
        }

        tokio::time::timeout(DEADLINE, async {
            let service = Arc::new(Service::default());
            let engine = engine().await.with_hooks(service.clone());
            engine.register_native_services(vec![service.clone()]);
            engine.set_catalog_scope_cache_config(crate::engine::CatalogScopeCacheConfig {
                idle_ttl: Duration::ZERO,
                ..Default::default()
            });
            let scope = crate::engine::CatalogScope::Directory("service-scope".into());
            let runtime = engine.runtime_registry();
            runtime
                .publish_scope(
                    scope.key(),
                    crate::engine::ScopeOverlay::new(runtime.base_catalog()),
                )
                .unwrap();
            let session = SessionId::new();
            let lease = engine.try_begin_turn(session).unwrap();
            let binding = engine
                .bind_scope_runtime(&scope, std::path::Path::new(""))
                .await
                .unwrap();
            lease.set_binding(binding);
            engine.publish_envelope(Envelope {
                seq: EventSeq(1),
                ts_millis: 0,
                event: Event::MessageStarted {
                    session,
                    message: MessageId::new(),
                    role: Role::Assistant,
                    agent: None,
                    model: None,
                },
            });
            drop(lease);
            service.started.cancelled().await;
            engine.flush_event_observers().await;
            engine.sweep_catalog_scopes();
            assert!(runtime.scope_overlay(&scope.key()).is_some());
            service.finish.cancel();
            while runtime.scope_overlay(&scope.key()).is_some() {
                tokio::task::yield_now().await;
                engine.sweep_catalog_scopes();
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stop_and_drain_close_messages_with_a_full_observer_fifo() {
        use hya_native_v3_wire::domain::{FinishCause, FinishReason, MessageId, Role};

        for drain in [false, true] {
            tokio::time::timeout(DEADLINE, async {
                let (entered, ready) = oneshot::channel();
                let (resume, wait) = std::sync::mpsc::sync_channel(1);
                let engine = engine().await.with_hooks(Arc::new(HeldObserver {
                    entered: Mutex::new(Some(entered)),
                    resume: Mutex::new(wait),
                    delivered: AtomicU64::new(0),
                }));
                let session = SessionId::new();
                let message = MessageId::new();
                let lease = engine.try_begin_turn(session).unwrap();
                let cancel = lease.bind_cancel(&tokio_util::sync::CancellationToken::new());
                // Cover both the registered message and the store-based fallback.
                if !drain {
                    lease.set_message(message, true);
                }
                engine.emit(session, Event::MessageStarted {
                    session,
                    message,
                    role: Role::Assistant,
                    agent: None,
                    model: None,
                }).await.unwrap();
                ready.await.unwrap();
                let queued = engine.store.append_events(
                    session, vec![title(session, "queued"); OBSERVER_QUEUE_CAP]
                ).await.unwrap();
                engine.publish_envelopes(queued);
                assert_eq!(engine.event_observers.sender.capacity(), 0);

                let cause = FinishCause::Shutdown;
                if drain {
                    let report = engine.drain_turns(cause, Duration::ZERO).await;
                    assert_eq!(report.cancelled, vec![session]);
                    assert_eq!(report.stragglers, vec![session]);
                } else {
                    assert!(engine.stop_turn(session, cause, Duration::ZERO).await);
                }
                assert!(cancel.is_cancelled());
                assert_eq!(engine.dropped_observer_events(), (0, 1));
                assert!(engine.replay(session).await.unwrap().iter().any(|envelope| matches!(
                    &envelope.event,
                    Event::MessageFinished {
                        message: id, finish: FinishReason::Cancelled, cause: Some(FinishCause::Shutdown), ..
                    } if *id == message
                )));
                drop(lease);
                resume.send(engine.clone()).unwrap();
                engine.flush_event_observers().await;
            }).await.unwrap();
        }
    }
}
