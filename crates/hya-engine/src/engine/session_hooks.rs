//! Captured per-session lifecycle/event hook chains and how they follow the
//! session's current catalog scope binding.
//!
//! Outside a turn, a session's bundle and scope-plugin hooks (`session.start`,
//! `session.end`, live events) go to the chain captured from its last bind.
//! During a turn the turn's own activation chain takes precedence for events.
//!
//! **Contract.**
//! - *Own bind swaps.* Every bind of a session through
//!   [`SessionEngine::bind_session_runtime`] (admission, turns and their
//!   round rebinds, shell, summary/title, resident activation, …) and every
//!   explicit capture replaces the session's captured chain with the bound
//!   snapshot's chain for the session's agent. The swap is one map write:
//!   an event published before it goes to the old chain, after it to the new
//!   one, never to both or neither. It happens at bind time, before the turn
//!   (or admission) publishes anything from that binding.
//! - *Identity, not generation, decides.* Entries are compared by the
//!   retained source dispatcher (its process) and the owner-bundle filter.
//!   A rebind whose entries are unchanged (a base-only publish that kept the
//!   processes) does nothing. Otherwise dispatchers new to the session get
//!   `session.start` right after the swap; dispatchers kept across the swap
//!   get nothing; dropped ones get no `session.end` (the session did not end)
//!   and are released, so a retired process exits once no binding or scope
//!   overlay holds it.
//! - *Idle sessions never pin a retired process.* When any bind of scope `K`
//!   yields a new generation, the captured chains of other sessions in `K`
//!   whose entries differ from `K`'s current snapshot are released
//!   (dropped, identities remembered); they recapture at their own next bind,
//!   where only processes new to them get `session.start`.
//! - *Invalidation and eviction release at once.* When scope `K` is
//!   invalidated or evicted, every captured chain from `K` is released
//!   immediately.
//! - A released session's out-of-turn events and lifecycle hooks reach no
//!   bundle/scope hooks until its next bind. Process-wide (config) hooks are
//!   separate and unaffected by all of this.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};

use hya_proto::{ConfigGeneration, SessionId};

use super::SessionEngine;
use crate::catalog_scope::{ScopeKey, ScopePin};
use crate::hooks::{HookChain, NativeHook, activation_hook_for};
use crate::runtime_registry::{BoundAgentHook, TurnBinding};

/// Identity of one captured chain entry. The `Weak` pins the allocation
/// (never the process), so a later dispatcher cannot reuse its address.
struct CapturedIdentity {
    source: Weak<dyn NativeHook>,
    hook_ids: Option<Arc<[String]>>,
}

impl CapturedIdentity {
    fn of(hook: &BoundAgentHook) -> Self {
        Self {
            source: Arc::downgrade(&hook.source),
            hook_ids: hook.hook_ids.clone(),
        }
    }

    fn matches(&self, hook: &BoundAgentHook) -> bool {
        std::ptr::addr_eq(self.source.as_ptr(), Arc::as_ptr(&hook.source))
            && self.hook_ids == hook.hook_ids
    }
}

/// One session's captured hooks and where they came from.
#[derive(Clone)]
struct CapturedSessionHooks {
    /// `None` when there are no entries or the chain was released.
    chain: Option<Arc<HookChain>>,
    /// Identities of the entries last captured (kept after a release).
    members: Arc<[CapturedIdentity]>,
    /// Stable agent id the chain was resolved for.
    agent: String,
    scope: ScopeKey,
    generation: ConfigGeneration,
}

#[derive(Default)]
struct Captures {
    entries: HashMap<SessionId, CapturedSessionHooks>,
    by_scope: HashMap<ScopeKey, HashSet<SessionId>>,
}

impl Captures {
    fn get(&self, session: &SessionId) -> Option<&CapturedSessionHooks> {
        self.entries.get(session)
    }

    fn insert(
        &mut self,
        session: SessionId,
        captured: CapturedSessionHooks,
    ) -> Option<CapturedSessionHooks> {
        self.by_scope
            .entry(captured.scope.clone())
            .or_default()
            .insert(session);
        let scope = captured.scope.clone();
        let previous = self.entries.insert(session, captured);
        if let Some(previous) = &previous
            && previous.scope != scope
        {
            self.remove_member(session, &previous.scope);
        }
        previous
    }

    fn remove_member(&mut self, session: SessionId, scope: &ScopeKey) {
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.by_scope.entry(scope.clone())
        {
            entry.get_mut().remove(&session);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }

    fn remove(&mut self, session: &SessionId) -> Option<CapturedSessionHooks> {
        let removed = self.entries.remove(session)?;
        self.remove_member(*session, &removed.scope);
        Some(removed)
    }
}

#[derive(Default)]
pub(super) struct SessionHookMap {
    // Serialize edits independently so a bulk refresh can resolve hooks while
    // event publishers continue reading the current map.
    edits: Mutex<()>,
    captures: RwLock<Captures>,
    generation: AtomicU64,
}

impl SessionHookMap {
    fn read(&self) -> std::sync::RwLockReadGuard<'_, Captures> {
        self.captures.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn publish<R>(&self, edit: impl FnOnce(&mut Captures) -> R) -> R {
        let mut captures = self
            .captures
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let result = edit(&mut captures);
        self.generation.fetch_add(1, Ordering::Release);
        result
    }

    fn edit_scope<R>(
        &self,
        prepare: impl FnOnce(&Captures) -> (Vec<(SessionId, CapturedSessionHooks)>, R),
    ) -> (Vec<CapturedSessionHooks>, R) {
        let edit = self.edits.lock().unwrap_or_else(PoisonError::into_inner);
        let (replacement, result) = prepare(&self.read());
        let retired = if replacement.is_empty() {
            Vec::new()
        } else {
            self.publish(|captures| {
                replacement
                    .into_iter()
                    .filter_map(|(session, value)| captures.insert(session, value))
                    .collect()
            })
        };
        drop(edit);
        (retired, result)
    }
}

fn same_members(members: &[CapturedIdentity], hooks: &[BoundAgentHook]) -> bool {
    members.len() == hooks.len()
        && members
            .iter()
            .zip(hooks)
            .all(|(member, hook)| member.matches(hook))
}

impl SessionEngine {
    /// Capture the current chain and pin its scope for the duration of dispatch.
    pub(crate) fn captured_session_hooks(
        &self,
        session: SessionId,
    ) -> Option<(Arc<HookChain>, Option<ScopePin>)> {
        #[cfg(test)]
        crate::hooks::publish_counts::CAPTURE_LOCKS.with(|n| n.set(n.get() + 1));
        let cache = &self.runtime.scope_cache;
        let admission = cache.admit();
        let captures = self.session_bundle_hooks.read();
        let captured = captures.get(&session)?;
        let chain = captured.chain.clone()?;
        Some((chain, cache.pin(captured.scope.clone(), &admission)))
    }

    /// Forget the session's captured hooks and pin them through `session.end`.
    fn remove_captured_session_hooks(
        &self,
        session: SessionId,
    ) -> Option<(Arc<HookChain>, Option<ScopePin>)> {
        let cache = &self.runtime.scope_cache;
        let admission = cache.admit();
        let map = &self.session_bundle_hooks;
        let edit = map.edits.lock().unwrap_or_else(PoisonError::into_inner);
        let removed = map.publish(|captures| captures.remove(&session))?;
        drop(edit);
        Some((removed.chain?, cache.pin(removed.scope, &admission)))
    }

    /// Replace `session`'s captured chain with `binding`'s chain for
    /// `stable_agent_id` (see the module contract), starting dispatchers new
    /// to the session.
    pub(crate) async fn swap_session_hooks(
        &self,
        session: SessionId,
        binding: &TurnBinding,
        stable_agent_id: &str,
    ) {
        self.replace_session_hooks(session, binding, stable_agent_id)
            .session_start(session)
            .await;
    }

    /// Swap the maps synchronously so a resident can hold its slot's claim
    /// check through the write, then notify the returned hooks outside the lock.
    #[expect(clippy::nonminimal_bool, reason = "preserve the upstream predicate")]
    pub(crate) fn replace_session_hooks(
        &self,
        session: SessionId,
        binding: &TurnBinding,
        stable_agent_id: &str,
    ) -> HookChain {
        let hooks = binding.scope_hooks_for_agent(stable_agent_id);
        let scope = binding.scope().key();
        let generation = binding.generation();
        let map = &self.session_bundle_hooks;
        let edit = map.edits.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = map.read().get(&session).cloned();
        if let Some(previous) = &previous
            && previous.chain.is_some() == !hooks.is_empty()
            && previous.agent == stable_agent_id
            && same_members(&previous.members, &hooks)
        {
            if previous.scope != scope || previous.generation != generation {
                map.publish(|captures| {
                    captures.insert(
                        session,
                        CapturedSessionHooks {
                            scope,
                            generation,
                            ..previous.clone()
                        },
                    );
                });
            }
            return HookChain::default();
        }
        let fresh = hooks
            .iter()
            .filter(|hook| {
                previous.as_ref().is_none_or(|previous| {
                    !previous.members.iter().any(|member| member.matches(hook))
                })
            })
            .map(|hook| hook.dispatcher.clone())
            .collect::<Vec<_>>();
        let chain = (!hooks.is_empty()).then(|| {
            Arc::new(HookChain::new(
                hooks.iter().map(|hook| hook.dispatcher.clone()).collect(),
            ))
        });
        let captured = CapturedSessionHooks {
            chain,
            members: hooks.iter().map(CapturedIdentity::of).collect(),
            agent: stable_agent_id.to_string(),
            scope,
            generation,
        };
        let retired = map.publish(|captures| captures.insert(session, captured));
        drop(edit);
        drop(retired);
        HookChain::new(fresh)
    }

    /// After a bind of `binding`'s scope: swap `own`'s captured chain (when
    /// it has one) and release other sessions' chains in that scope whose
    /// entries the new snapshot retired.
    pub(crate) async fn follow_scope_session_hooks(
        &self,
        binding: &TurnBinding,
        own: Option<SessionId>,
    ) {
        let scope = binding.scope().key();
        let generation = binding.generation();
        let own_agent = self
            .session_bundle_hooks
            .edit_scope(|map| {
                let mut replacement = Vec::new();
                for session in map.by_scope.get(&scope).into_iter().flatten() {
                    let captured = &map.entries[session];
                    if Some(*session) == own
                        || captured.generation == generation
                        || captured.chain.is_none()
                    {
                        continue;
                    }
                    let hooks = binding.scope_hooks_for_agent(&captured.agent);
                    let mut next = captured.clone();
                    if same_members(&captured.members, &hooks) {
                        next.generation = generation;
                    } else {
                        next.chain = None;
                    }
                    replacement.push((*session, next));
                }
                let own_agent = own.and_then(|own| map.get(&own).map(|c| c.agent.clone()));
                (replacement, own_agent)
            })
            .1;
        if let (Some(own), Some(agent)) = (own, own_agent) {
            self.swap_session_hooks(own, binding, &agent).await;
        }
    }

    /// Release every captured chain from scope `key` (invalidated or
    /// evicted) at once.
    pub(super) fn release_scope_session_hooks(&self, key: &ScopeKey) {
        drop(self.detach_scope_session_hooks(key));
    }

    pub(super) fn detach_scope_session_hooks(&self, key: &ScopeKey) -> impl Send + use<> {
        let map = &self.session_bundle_hooks;
        let _edit = map.edits.lock().unwrap_or_else(PoisonError::into_inner);
        if !map.read().by_scope.contains_key(key) {
            return Vec::new();
        }
        map.publish(|captures| {
            let Captures { entries, by_scope } = captures;
            by_scope[key]
                .iter()
                .filter_map(|session| entries.get_mut(session)?.chain.take())
                .collect::<Vec<_>>()
        })
    }
}

impl SessionEngine {
    /// Host hooks and user-global plugins. Session hooks come from the bound source.
    pub(crate) fn global_hooks(&self) -> HookChain {
        HookChain::concat([
            self.hooks.as_ref(),
            &HookChain::new(self.runtime.global_plugin_hooks()),
        ])
    }

    pub(super) fn session_native_hook_chain(&self, session: SessionId) -> Option<Arc<HookChain>> {
        match self.active_turn_binding(session) {
            Some(binding) => binding.stateful_native_hook_chain(),
            None => self.runtime.native_hook_chain(true),
        }
    }

    pub(super) fn idle_hooks(&self, session: SessionId) -> HookChain {
        let global = self.global_hooks();
        let native = self.session_native_hook_chain(session);
        HookChain::concat([Some(&global), native.as_deref()].into_iter().flatten())
    }

    /// Notify session lifecycle hooks. Best-effort by contract: implementors
    /// log their own failures, and the engine never propagates them.
    pub(super) async fn notify_session_lifecycle(&self, session: SessionId, start: bool) {
        let global = self.idle_hooks(session);
        if start {
            global.session_start(session).await;
        } else {
            global.session_end(session).await;
        }
        let bundle_hooks = if start {
            self.captured_session_hooks(session)
        } else {
            self.remove_captured_session_hooks(session)
        };
        if let Some((hooks, _pin)) = bundle_hooks {
            if start {
                hooks.session_start(session).await;
            } else {
                hooks.session_end(session).await;
            }
        }
    }

    /// `session.end` for a session whose turn is still running (archived
    /// mid-turn): fires the global and captured bundle hooks but keeps the
    /// captured hooks the turn still reads.
    pub(super) async fn notify_session_end_keeping_state(&self, session: SessionId) {
        self.idle_hooks(session).session_end(session).await;
        if let Some((hooks, _pin)) = self.captured_session_hooks(session) {
            hooks.session_end(session).await;
        }
    }

    /// Make `session`'s captured lifecycle/event hooks `binding`'s chain for
    /// `stable_agent_id` (creating the record on a first capture; see
    /// [`self`] for the swap contract).
    pub async fn capture_session_bundle_hooks(
        &self,
        session: SessionId,
        binding: &TurnBinding,
        stable_agent_id: &str,
    ) {
        self.swap_session_hooks(session, binding, stable_agent_id)
            .await;
    }

    /// Hooks for out-of-turn dispatch on `session`: the global chain, then the
    /// session's captured bundle chain.
    pub(crate) fn session_hook_dispatcher(&self, session: SessionId) -> Option<Arc<HookChain>> {
        let (captured, pin) = self
            .captured_session_hooks(session)
            .map_or((None, None), |(chain, pin)| (Some(chain), pin));
        let chain = HookChain::concat(
            [Some(&self.idle_hooks(session)), captured.as_deref()]
                .into_iter()
                .flatten(),
        );
        (!chain.is_empty()).then(|| Arc::new(chain.with_scope_pin(pin)))
    }

    /// Hooks for in-turn dispatch on `session`: the process chain, then the
    /// turn's activation chain.
    pub(crate) fn active_hook_dispatcher(&self, session: SessionId) -> Option<Arc<HookChain>> {
        let activation = activation_hook_for(session);
        let chain = HookChain::concat(
            [Some(self.hooks.as_ref()), activation.as_deref()]
                .into_iter()
                .flatten(),
        );
        (!chain.is_empty()).then(|| Arc::new(chain))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::engine::{read_in_code_tests::engine, stream_round::TurnEmit};
    use crate::hooks::publish_counts::CAPTURE_LOCKS;
    use crate::kernel::Emit;
    use hya_proto::Event;
    use std::time::Duration;

    #[tokio::test]
    async fn publish_reads_current_captures_while_scope_refresh_prepares_replacement() {
        let engine = engine().await;
        let session = SessionId::new();
        let current = Arc::new(HookChain::default());
        engine.session_bundle_hooks.publish(|captures| {
            captures.insert(
                session,
                CapturedSessionHooks {
                    chain: Some(Arc::clone(&current)),
                    members: Arc::from([]),
                    agent: "test".into(),
                    scope: ScopeKey::Global,
                    generation: ConfigGeneration::INITIAL,
                },
            );
        });
        let (editing, ready) = tokio::sync::oneshot::channel();
        let (resume, waiting) = std::sync::mpsc::sync_channel(1);
        let captures = Arc::clone(&engine.session_bundle_hooks);
        let refresh = tokio::task::spawn_blocking(move || {
            captures.edit_scope(|map| {
                let mut replacement = map.get(&session).unwrap().clone();
                replacement.chain = None;
                editing.send(()).unwrap();
                waiting.recv_timeout(Duration::from_secs(5)).unwrap();
                (vec![(session, replacement)], ())
            });
        });
        ready.await.unwrap();

        let mut bus = engine.bus().subscribe();
        let event = Event::SessionTitled {
            session,
            title: "during refresh".into(),
        };
        let emit = TurnEmit::new(&engine, None, session);
        emit.live(event.clone());
        assert_eq!(bus.try_recv().unwrap().event, event);
        let warmed = CAPTURE_LOCKS.get();
        emit.live(event.clone());
        assert_eq!(CAPTURE_LOCKS.get(), warmed);
        assert!(Arc::ptr_eq(
            &engine.captured_session_hooks(session).unwrap().0,
            &current
        ));
        // The publisher read the old snapshot before the refresh could complete.
        resume.send(()).unwrap();
        refresh.await.unwrap();
        let warmed = CAPTURE_LOCKS.get();
        emit.live(event.clone());
        assert_eq!(CAPTURE_LOCKS.get(), warmed + 1);
        emit.live(event);
        assert_eq!(CAPTURE_LOCKS.get(), warmed + 1);
        assert!(engine.captured_session_hooks(session).is_none());
    }
}
