use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use hya_api::v2::TurnInfo;
use hya_proto::{MessageId, SessionId};
use tokio::sync::{Notify, broadcast, watch};
use tokio_util::sync::CancellationToken;

/// Process-local registry of server-started runs, one per session. Every
/// router and gRPC binding built from one `AppState` shares it.
#[derive(Clone, Default)]
pub(crate) struct RunRegistry {
    inner: Arc<RunRegistryInner>,
}

struct RunRegistryInner {
    next: AtomicU64,
    state: Mutex<RegistryState>,
    draining: AtomicBool,
    released: Notify,
    /// The session of every run that started or ended (busy re-check signal).
    changes: broadcast::Sender<SessionId>,
}

impl Default for RunRegistryInner {
    fn default() -> Self {
        let (changes, _) = broadcast::channel(256);
        Self {
            next: AtomicU64::default(),
            state: Mutex::default(),
            draining: AtomicBool::default(),
            released: Notify::default(),
            changes,
        }
    }
}

#[derive(Default)]
struct RegistryState {
    runs: HashMap<SessionId, ActiveRun>,
    deleting: HashSet<SessionId>,
    completions: HashMap<SessionId, PendingCompletion>,
}

#[derive(Clone)]
pub(crate) enum CompletionResult {
    Finished(TurnInfo),
    Deleted,
}

struct PendingCompletion {
    turn: MessageId,
    result: watch::Sender<Option<CompletionResult>>,
    deleted: CancellationToken,
    deferred: Option<TurnInfo>,
}

/// Remains registered across a released run slot while continuation work settles.
pub(crate) struct TurnCompletion {
    registry: RunRegistry,
    session: Option<SessionId>,
    deleted: CancellationToken,
}

pub(crate) struct DeleteGuard {
    registry: RunRegistry,
    sessions: Vec<SessionId>,
}

struct ActiveRun {
    turn: Option<hya_proto::MessageId>,
    id: u64,
    token: CancellationToken,
    admission_closed: Arc<AtomicBool>,
    quiet: bool,
}

pub(crate) struct RunGuard {
    registry: RunRegistry,
    session: SessionId,
    id: u64,
    token: CancellationToken,
    admission_closed: Arc<AtomicBool>,
}

impl RunRegistry {
    pub(crate) fn start(&self, session: SessionId) -> Option<RunGuard> {
        self.start_with(session, false)
    }

    /// Like [`Self::start`], without the change signal on start and end, so
    /// no busy notice is published (a reservation that is not a turn).
    pub(crate) fn start_quiet(&self, session: SessionId) -> Option<RunGuard> {
        self.start_with(session, true)
    }

    fn start_with(&self, session: SessionId, quiet: bool) -> Option<RunGuard> {
        let mut state = self.lock_state();
        if self.inner.draining.load(Ordering::Acquire)
            || state.deleting.contains(&session)
            || state.runs.contains_key(&session)
            || state.completions.contains_key(&session)
        {
            return None;
        }
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let token = CancellationToken::new();
        let admission_closed = Arc::new(AtomicBool::new(false));
        state.runs.insert(
            session,
            ActiveRun {
                turn: None,
                id,
                token: token.clone(),
                admission_closed: admission_closed.clone(),
                quiet,
            },
        );
        drop(state);
        if !quiet {
            let _ = self.inner.changes.send(session);
        }
        Some(RunGuard {
            registry: self.clone(),
            session,
            id,
            token,
            admission_closed,
        })
    }

    pub(crate) fn cancel(&self, session: SessionId) -> bool {
        let token = {
            let state = self.lock_state();
            state.runs.get(&session).map(|run| run.token.clone())
        };
        if let Some(token) = token {
            token.cancel();
            true
        } else {
            false
        }
    }

    /// Keep the matching run reserved while cancelling its engine turn and descendants.
    pub(crate) fn cancel_matching(
        &self,
        session: SessionId,
        turn: &str,
        cancel_engine: impl FnOnce(),
    ) -> bool {
        let state = self.lock_state();
        let Some(run) = state.runs.get(&session) else {
            return false;
        };
        if run.turn.is_none_or(|id| id.to_string() != turn) {
            return false;
        }
        cancel_engine();
        run.token.cancel();
        true
    }

    /// Subscribe to the sessions whose run started or ended.
    pub(crate) fn subscribe_changes(&self) -> broadcast::Receiver<SessionId> {
        self.inner.changes.subscribe()
    }

    pub(crate) fn is_busy(&self, session: SessionId) -> bool {
        self.lock_state().runs.contains_key(&session)
    }

    /// Reservations that participate in busy notifications.
    pub(crate) fn active_sessions(&self) -> Vec<SessionId> {
        self.lock_state()
            .runs
            .iter()
            .filter_map(|(&session, run)| (!run.quiet).then_some(session))
            .collect()
    }

    /// The client prompt admitted by the session's current run, if any.
    pub(crate) fn admitted_turn(&self, session: SessionId) -> Option<hya_proto::MessageId> {
        self.lock_state()
            .runs
            .get(&session)
            .and_then(|run| run.turn)
    }

    pub(crate) fn subscribe_completion(
        &self,
        session: SessionId,
        turn: MessageId,
    ) -> Option<watch::Receiver<Option<CompletionResult>>> {
        self.lock_state()
            .completions
            .get(&session)
            .filter(|entry| entry.turn == turn)
            .map(|entry| entry.result.subscribe())
    }

    /// Fence admission while existing writers settle and their rows are deleted.
    pub(crate) fn begin_delete(&self, sessions: Vec<SessionId>) -> Option<DeleteGuard> {
        let mut state = self.lock_state();
        if sessions
            .iter()
            .any(|session| state.deleting.contains(session))
        {
            return None;
        }
        for session in &sessions {
            if let Some(run) = state.runs.get(session) {
                run.admission_closed.store(true, Ordering::Release);
            }
        }
        state.deleting.extend(sessions.iter().copied());
        Some(DeleteGuard {
            registry: self.clone(),
            sessions,
        })
    }

    pub(crate) async fn wait_sessions_idle(&self, sessions: &[SessionId]) {
        loop {
            let released = self.inner.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            let idle = {
                let state = self.lock_state();
                sessions
                    .iter()
                    .all(|session| !state.runs.contains_key(session))
            };
            if idle {
                return;
            }
            released.await;
        }
    }

    /// Refuse every new run from now on (`start` returns `None`).
    pub(crate) fn begin_drain(&self) {
        self.inner.draining.store(true, Ordering::Release);
    }

    /// Whether a drain began. A run reserved before it must not admit work.
    pub(crate) fn draining(&self) -> bool {
        self.inner.draining.load(Ordering::Acquire)
    }

    pub(crate) async fn wait_idle(&self, deadline: tokio::time::Instant) -> bool {
        loop {
            let released = self.inner.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if self.lock_state().runs.is_empty() {
                return true;
            }
            if tokio::time::timeout_at(deadline, released).await.is_err() {
                return self.lock_state().runs.is_empty();
            }
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, RegistryState> {
        match self.inner.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl RunGuard {
    pub(crate) fn admitted(&self, turn: MessageId) -> TurnCompletion {
        let mut state = self.registry.lock_state();
        if let Some(run) = state.runs.get_mut(&self.session) {
            run.turn = Some(turn);
        }
        let deleted = CancellationToken::new();
        state.completions.insert(
            self.session,
            PendingCompletion {
                turn,
                result: watch::channel(None).0,
                deleted: deleted.clone(),
                deferred: None,
            },
        );
        TurnCompletion {
            registry: self.registry.clone(),
            session: Some(self.session),
            deleted,
        }
    }

    /// Delete discards a not-yet-admitted prompt; user cancellation still
    /// admits and answers it with UserCancel. Keep this after a delete timeout.
    pub(crate) fn admission_closed(&self) -> bool {
        self.admission_closed.load(Ordering::Acquire)
    }

    pub(crate) fn token(&self) -> CancellationToken {
        self.token.clone()
    }
}

impl TurnCompletion {
    pub(crate) fn publish(mut self, info: TurnInfo) {
        let Some(session) = self.session.take() else {
            return;
        };
        let mut state = self.registry.lock_state();
        if state.deleting.contains(&session) {
            if let Some(pending) = state.completions.get_mut(&session) {
                pending.deferred = Some(info);
            }
        } else if let Some(pending) = state.completions.remove(&session) {
            pending
                .result
                .send_replace(Some(CompletionResult::Finished(info)));
        }
    }

    pub(crate) async fn deleted(&self) {
        self.deleted.cancelled().await;
    }

    #[cfg(test)]
    pub(crate) fn waiter_count(&self) -> usize {
        self.session
            .and_then(|session| {
                self.registry
                    .lock_state()
                    .completions
                    .get(&session)
                    .map(|pending| pending.result.receiver_count())
            })
            .unwrap_or_default()
    }
}

impl Drop for TurnCompletion {
    fn drop(&mut self) {
        if let Some(session) = self.session {
            self.registry.lock_state().completions.remove(&session);
        }
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let removed = {
            let mut state = self.registry.lock_state();
            if matches!(state.runs.get(&self.session), Some(active) if active.id == self.id) {
                state.runs.remove(&self.session)
            } else {
                None
            }
        };
        if let Some(run) = removed {
            self.registry.inner.released.notify_waiters();
            if !run.quiet {
                let _ = self.registry.inner.changes.send(self.session);
            }
        }
    }
}

impl DeleteGuard {
    pub(crate) fn deleted(&self) {
        let mut state = self.registry.lock_state();
        for session in &self.sessions {
            if let Some(pending) = state.completions.remove(session) {
                pending.result.send_replace(Some(CompletionResult::Deleted));
                pending.deleted.cancel();
            }
        }
    }
}

impl Drop for DeleteGuard {
    fn drop(&mut self) {
        let mut state = self.registry.lock_state();
        for session in &self.sessions {
            state.deleting.remove(session);
            // A deletion error releases the fence and delivers any result
            // that finished while we were settling the writers.
            if let Some(info) = state
                .completions
                .get_mut(session)
                .and_then(|pending| pending.deferred.take())
                && let Some(pending) = state.completions.remove(session)
            {
                pending
                    .result
                    .send_replace(Some(CompletionResult::Finished(info)));
            }
        }
    }
}

#[cfg(test)]
mod acp_tests {
    use super::*;
    use hya_proto::MessageId;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn deletion_fence_defers_completion_until_the_store_result() {
        let runs = RunRegistry::default();
        let session = SessionId::new();
        for deleted in [false, true] {
            let run = runs.start(session).unwrap();
            let turn = MessageId::new();
            let completion = run.admitted(turn);
            let waiter = runs.subscribe_completion(session, turn).unwrap();
            let deleting = runs.begin_delete(vec![session]).unwrap();
            drop(run);
            completion.publish(TurnInfo::default());
            assert!(waiter.borrow().is_none());
            if deleted {
                deleting.deleted();
            }
            drop(deleting);
            assert!(runs.subscribe_completion(session, turn).is_none());
            assert!(matches!(
                (&*waiter.borrow(), deleted),
                (Some(CompletionResult::Finished(_)), false)
                    | (Some(CompletionResult::Deleted), true)
            ));
        }
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn stale_cancel_does_not_stop_a_later_turn() {
        let runs = RunRegistry::default();
        let session = SessionId::new();
        let first = MessageId::new();
        let run = runs.start(session).expect("first reservation");
        run.admitted(first);
        drop(run);
        let second = MessageId::new();
        let run = runs.start(session).expect("second reservation");
        run.admitted(second);
        assert!(!runs.cancel_matching(session, &first.to_string(), || panic!("stale cancel")));
        assert!(!run.token().is_cancelled());
        assert!(runs.cancel_matching(session, &second.to_string(), || {}));
        assert!(run.token().is_cancelled());
    }
}
