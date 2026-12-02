use std::sync::{Arc, Mutex, mpsc};

use hya_proto::{ActorClaim, Envelope, Event, EventSeq, Projection, SessionId, now_millis};

use super::SessionEngine;
use crate::error::CoreError;
use crate::hooks::{HookChain, HookPoint, activation_hook_for};
use crate::store_bridge::SessionStoreExt as _;

enum ObserverTask {
    Deliver {
        chains: Vec<Arc<HookChain>>,
        envelope: Box<Envelope>,
        runtime: Option<tokio::runtime::Handle>,
    },
    Flush(mpsc::SyncSender<()>),
}

/// Off-thread sequential dispatcher for `HookPoint::EventObserve` observers.
///
/// Writers publish to the broadcast bus immediately and enqueue observer
/// delivery onto this FIFO worker so a slow or blocking `on_event` hook never
/// stalls `append_events` / `append_batch` or starves Tokio worker threads.
#[derive(Default)]
pub(super) struct EventObserverDispatcher {
    sender: Mutex<Option<mpsc::Sender<ObserverTask>>>,
}

impl EventObserverDispatcher {
    fn ensure_sender(&self) -> Option<mpsc::Sender<ObserverTask>> {
        let mut guard = self
            .sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(tx) = guard.as_ref() {
            return Some(tx.clone());
        }
        let (tx, rx) = mpsc::channel::<ObserverTask>();
        let spawn = std::thread::Builder::new()
            .name("hya-event-observers".to_string())
            .spawn(move || {
                while let Ok(task) = rx.recv() {
                    match task {
                        ObserverTask::Deliver {
                            chains,
                            envelope,
                            runtime,
                        } => {
                            let _guard = runtime.as_ref().map(tokio::runtime::Handle::enter);
                            for chain in chains {
                                chain.dispatch_event(&envelope);
                            }
                        }
                        ObserverTask::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            });
        match spawn {
            Ok(_handle) => {
                *guard = Some(tx.clone());
                Some(tx)
            }
            Err(error) => {
                tracing::warn!(%error, "failed to spawn event observer thread; dispatching inline");
                None
            }
        }
    }

    fn dispatch(&self, chains: Vec<Arc<HookChain>>, envelope: Envelope) {
        let runtime = tokio::runtime::Handle::try_current().ok();
        if let Some(tx) = self.ensure_sender()
            && tx
                .send(ObserverTask::Deliver {
                    chains,
                    envelope: Box::new(envelope),
                    runtime,
                })
                .is_ok()
        {
            return;
        }
        tracing::warn!("event observer channel closed; dropping event observer delivery");
    }

    /// Block until every previously queued observer delivery has finished.
    pub(super) fn flush(&self) {
        let tx = self
            .sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(tx) = tx {
            let (done_tx, done_rx) = mpsc::sync_channel(1);
            if tx.send(ObserverTask::Flush(done_tx)).is_ok() {
                let _ = done_rx.recv();
            }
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
    pub async fn session_exists(&self, session: SessionId) -> Result<bool, CoreError> {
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
    pub async fn read_projection_shared(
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
        let envelopes = match actor_claim {
            Some(claim) => self.store.commit_fenced(claim, session, events).await?,
            None => self.store.append_events(session, events).await?,
        };
        self.publish_envelopes(envelopes);
        Ok(())
    }

    pub(super) async fn emit_tool_result_with_staged(
        &self,
        actor_claim: Option<&ActorClaim>,
        session: SessionId,
        events: Vec<Event>,
        staged: Vec<Event>,
    ) -> Result<(), CoreError> {
        let envelopes = self
            .store
            .commit_tool_result_with_staged(actor_claim, session, events, staged)
            .await?;
        self.publish_envelopes(envelopes);
        Ok(())
    }

    /// Publish appended envelopes to host and streaming subscribers and dispatch
    /// `event` hook observers asynchronously in commit order.
    pub fn publish_envelopes(&self, envelopes: Vec<Envelope>) {
        for envelope in envelopes {
            self.publish_envelope(envelope);
        }
    }

    /// Wait until all previously published `event` observer deliveries complete.
    pub async fn flush_event_observers(&self) {
        let dispatcher = Arc::clone(&self.event_observers);
        let _ = tokio::task::spawn_blocking(move || dispatcher.flush()).await;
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

    pub(super) fn publish_live(&self, event: Event) {
        self.publish_envelope(Envelope {
            seq: EventSeq(0),
            ts_millis: now_millis(),
            event,
        });
    }

    pub(crate) fn publish_envelope(&self, envelope: Envelope) {
        #[cfg(test)]
        let check_start = read_in_code_tests::start(read_in_code_tests::Phase::Check);
        let mut observer_chains: Vec<Arc<HookChain>> = Vec::new();
        if self.hooks.handles(HookPoint::EventObserve) {
            observer_chains.push(Arc::clone(&self.hooks));
        }
        let global_plugins = self.runtime.global_plugin_hooks();
        if !global_plugins.is_empty() {
            let chain = HookChain::new(global_plugins);
            if chain.handles(HookPoint::EventObserve) {
                observer_chains.push(Arc::new(chain));
            }
        }
        let session = envelope.event.session();
        let session_chain = session
            .and_then(activation_hook_for)
            .or_else(|| session.and_then(|s| self.captured_session_hooks(s)));
        if let Some(hooks) = session_chain
            && hooks.handles(HookPoint::EventObserve)
        {
            observer_chains.push(hooks);
        }
        #[cfg(test)]
        read_in_code_tests::end(check_start);
        if observer_chains.is_empty() {
            #[cfg(test)]
            let bus = read_in_code_tests::start(read_in_code_tests::Phase::Bus);
            self.bus.publish(envelope);
            #[cfg(test)]
            read_in_code_tests::end(bus);
        } else {
            #[cfg(test)]
            let bus = read_in_code_tests::start(read_in_code_tests::Phase::Bus);
            self.bus.publish(envelope.clone());
            #[cfg(test)]
            read_in_code_tests::end(bus);
            #[cfg(test)]
            let dispatch = read_in_code_tests::start(read_in_code_tests::Phase::Dispatch);
            self.event_observers.dispatch(observer_chains, envelope);
            #[cfg(test)]
            read_in_code_tests::end(dispatch);
        }
    }
}

#[cfg(test)]
#[path = "event_read_in_code_tests.rs"]
mod read_in_code_tests;
