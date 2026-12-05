use std::sync::Arc;

use arc_swap::ArcSwapOption;
use hya_native_v3_wire::domain::{ActorClaim, Event, SessionId};

use super::{SessionEngine, events::CachedObserverChains};
use crate::core_kernel::CoreError;
use crate::core_kernel::kernel::Emit;
use crate::engine::hooks::activation_hook_generation;
use crate::engine::store_bridge::SessionStoreExt as _;
use futures::future::BoxFuture;

/// [`Emit`] for one turn's writer: appends under its actor claim.
pub(super) struct TurnEmit<'a> {
    engine: &'a SessionEngine,
    actor_claim: Option<&'a ActorClaim>,
    session: SessionId,
    live_observers: ArcSwapOption<LiveObservers>,
}

struct LiveObservers {
    generation: [u64; 3],
    chains: CachedObserverChains,
}

impl<'a> TurnEmit<'a> {
    pub(super) fn new(
        engine: &'a SessionEngine,
        actor_claim: Option<&'a ActorClaim>,
        session: SessionId,
    ) -> Self {
        Self {
            engine,
            actor_claim,
            session,
            live_observers: ArcSwapOption::empty(),
        }
    }
}

impl Emit for TurnEmit<'_> {
    fn emit<'a>(
        &'a self,
        session: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.engine
                .emit_batch_for_actor(self.actor_claim, session, events)
                .await
        })
    }

    fn emit_before_tools<'a>(
        &'a self,
        session: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            let envelopes = self
                .engine
                .store
                .commit_durable(self.actor_claim, session, events)
                .await?;
            self.engine.emit_committed(envelopes).await;
            Ok(())
        })
    }

    fn live(&self, event: Event) {
        let generation = [
            self.engine.runtime.plugin_hook_generation(),
            activation_hook_generation(self.session),
            self.engine.session_bundle_hooks.generation(),
        ];
        let cached = self.live_observers.load();
        if let Some(observers) = cached
            .as_ref()
            .filter(|cached| cached.generation == generation)
        {
            self.engine
                .publish_turn_live(event, observers.chains.upgrade());
        } else {
            let chains = self.engine.observer_chains(Some(self.session), true);
            // An idle turn must not keep retired hooks or their owners alive.
            self.live_observers.store(Some(Arc::new(LiveObservers {
                generation,
                chains: chains.downgrade(),
            })));
            self.engine.publish_turn_live(event, chains);
        }
    }
}

#[cfg(test)]
#[path = "stream_round_tests.rs"]
mod tests;
