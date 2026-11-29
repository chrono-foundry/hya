//! One team's slots, budgets, quiescence, and user stops.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use hya_proto::{ActorClaim, AgentName, FinishCause, SessionId};
use hya_runtime_abi::ResolvedModelRoute;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::ending::Ending;
use super::episode::{Activation, episode_task};
use super::report::PendingReport;
use super::{RootDriver, Supervisor, lock};
use crate::claims::FencedActorLease;
use crate::model::{MailEndpoint, RosterStatus, scope};

/// Minimum spacing between heartbeats of one busy slot.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotStatus {
    Idle,
    Busy,
}

#[derive(Clone)]
pub(crate) enum TeamPhase {
    Live,
    Killed(Ending),
}

impl TeamPhase {
    pub(crate) fn killed(&self) -> bool {
        matches!(self, Self::Killed(_))
    }
}

pub(crate) type EpisodeDone = watch::Receiver<Option<Result<(), hya_runtime_abi::HostError>>>;

/// One member episode (or the lead) inside a team.
pub(crate) struct Slot {
    pub(crate) handle: String,
    pub(crate) agent: AgentName,
    pub(crate) is_main: bool,
    pub(crate) status: SlotStatus,
    /// Mail arrived; a turn is owed.
    pub(crate) pending: bool,
    /// (Lead) a synthesis turn is owed.
    pub(crate) synth_pending: bool,
    /// First directive delivered as the prompt (no `hya/agent-channels`).
    pub(crate) initial: Option<super::episode::Directive>,
    /// Child reports delivered as the prompt (no `hya/agent-channels`).
    pub(crate) reports: Vec<super::episode::Directive>,
    /// The member's fence; the lead has none.
    pub(crate) lease: Option<FencedActorLease>,
    pub(crate) cancel: CancellationToken,
    pub(crate) ending: Option<Ending>,
    pub(crate) done: watch::Sender<Option<Result<(), hya_runtime_abi::HostError>>>,
    /// Accepted report executing at rest.
    pub(crate) report: Option<PendingReport>,
    pub(crate) user_stopped: bool,
    /// Inbox messages already delivered to this slot.
    pub(crate) cursor: u64,
    pub(crate) activation: Option<Activation>,
    pub(crate) guidance: Option<String>,
    pub(crate) route: Option<ResolvedModelRoute>,
    pub(crate) system: Option<String>,
    pub(crate) last_activity: Option<u64>,
    pub(crate) last_heartbeat: Option<Instant>,
    pub(crate) notify: Arc<Notify>,
}

impl Slot {
    pub(crate) fn new(handle: String, agent: AgentName, lease: Option<FencedActorLease>) -> Self {
        Self {
            handle,
            agent,
            is_main: false,
            status: SlotStatus::Idle,
            pending: false,
            synth_pending: false,
            initial: None,
            reports: Vec::new(),
            lease,
            cancel: CancellationToken::new(),
            ending: None,
            done: watch::channel(None).0,
            report: None,
            user_stopped: false,
            cursor: 0,
            activation: None,
            guidance: None,
            route: None,
            system: None,
            last_activity: None,
            last_heartbeat: None,
            notify: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn claim(&self) -> Option<ActorClaim> {
        self.lease.as_ref().map(|lease| lease.claim)
    }

    /// Whether this slot owes a turn.
    pub(crate) fn has_work(&self) -> bool {
        self.ending.is_none()
            && (self.pending
                || self.synth_pending
                || self.initial.is_some()
                || !self.reports.is_empty())
    }

    /// Request the first ending; later requests only wait.
    pub(crate) fn request_end(
        &mut self,
        team: &Team,
        session: SessionId,
        ending: Ending,
    ) -> EpisodeDone {
        let done = self.done.subscribe();
        if self.ending.is_none() {
            if !self.is_main {
                team.cancel_turn(session, ending.cause());
            }
            self.ending = Some(ending);
            self.report = None;
            self.cancel.cancel();
            self.notify.notify_one();
        }
        done
    }
}

/// Lock-guarded state of one team.
pub(crate) struct TeamCore {
    pub(crate) slots: HashMap<SessionId, Slot>,
    /// Non-idle slots; quiescence is `busy == 0`.
    pub(crate) busy: usize,
    pub(crate) registrations: usize,
    /// Terminal mail seqs keeping the lead alive until routed.
    pub(crate) routing_mail: HashSet<u64>,
    pub(crate) queued_wakes: usize,
    pub(crate) root_driver: Arc<RootDriver>,
    pub(crate) phase: TeamPhase,
    pub(crate) turns_used: u64,
    pub(crate) messages_used: u64,
    /// Bumped for every unit of new work.
    pub(crate) work_seq: u64,
    /// `work_seq` at the last synthesis (`u64::MAX`: none yet).
    pub(crate) last_synth_work_seq: u64,
    pub(crate) lead_failed: bool,
}

pub(crate) enum TeamEvent {
    Mail {
        seq: u64,
        from: String,
        to: MailEndpoint,
    },
    Activity(SessionId),
    Recover,
}

impl TeamEvent {
    fn keeps_team_live(&self) -> bool {
        !matches!(self, Self::Activity(_))
    }
}

/// A team: its root, slots, and cancellation.
pub(crate) struct Team {
    pub(crate) root: SessionId,
    pub(crate) cancel: CancellationToken,
    state: Mutex<TeamCore>,
    pub(crate) supervisor: Weak<Supervisor>,
    pub(crate) tasks: TaskTracker,
    events: tokio::sync::mpsc::UnboundedSender<TeamEvent>,
}

/// Keeps a selected team alive across claim writes and installation.
pub(crate) struct TeamRegistration(Arc<Team>);

impl TeamRegistration {
    pub(crate) fn new(team: Arc<Team>) -> Self {
        team.lock().registrations += 1;
        Self(team)
    }
}

impl std::ops::Deref for TeamRegistration {
    type Target = Arc<Team>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for TeamRegistration {
    fn drop(&mut self) {
        self.0.lock().registrations -= 1;
        if let Some(supervisor) = self.0.supervisor.upgrade() {
            supervisor.retire_team(&self.0);
        }
    }
}

fn now_ms() -> u64 {
    u64::try_from(hya_proto::now_millis()).unwrap_or(0).max(1)
}

impl Team {
    pub(crate) fn new(
        root: SessionId,
        supervisor: Weak<Supervisor>,
        root_driver: Arc<RootDriver>,
        tasks: TaskTracker,
        events: tokio::sync::mpsc::UnboundedSender<TeamEvent>,
    ) -> Self {
        Self {
            root,
            cancel: CancellationToken::new(),
            state: Mutex::new(TeamCore {
                slots: HashMap::new(),
                busy: 0,
                registrations: 0,
                routing_mail: HashSet::new(),
                queued_wakes: 0,
                root_driver,
                phase: TeamPhase::Live,
                turns_used: 0,
                messages_used: 0,
                work_seq: 0,
                last_synth_work_seq: u64::MAX,
                lead_failed: false,
            }),
            supervisor,
            tasks,
            events,
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, TeamCore> {
        lock(&self.state)
    }

    pub(crate) fn supervisor(&self) -> Option<Arc<Supervisor>> {
        self.supervisor.upgrade()
    }

    pub(crate) fn turn_active(&self, session: SessionId) -> bool {
        self.supervisor()
            .is_some_and(|supervisor| supervisor.turn_active(session))
    }

    /// Ask the host to cancel `session`'s turn, without waiting.
    pub(crate) fn cancel_turn(&self, session: SessionId, cause: FinishCause) {
        let Some(host) = self
            .supervisor()
            .and_then(|supervisor| supervisor.host().ok())
        else {
            return;
        };
        self.tasks.spawn(async move {
            let reason = serde_json::to_value(cause)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned));
            if let Err(error) = host.turn_runner().cancel_turn(session, reason).await {
                tracing::warn!(%session, %error, "turn cancel failed");
            }
        });
    }

    /// The lead's slot, installed when the team is created.
    pub(crate) fn install_main(self: &Arc<Self>) {
        let mut slot = Slot::new(scope::ROOT_HANDLE.to_owned(), AgentName::new(""), None);
        slot.is_main = true;
        slot.cancel = self.cancel.child_token();
        let notify = Arc::clone(&slot.notify);
        let cancel = slot.cancel.clone();
        self.lock().slots.insert(self.root, slot);
        self.tasks.spawn(episode_task(
            Arc::clone(self),
            self.root,
            None,
            notify,
            cancel,
        ));
    }

    pub(crate) fn install_episode(self: &Arc<Self>, session: SessionId, mut slot: Slot) {
        let claim = slot.claim();
        slot.cancel = self.cancel.child_token();
        let cancel = slot.cancel.clone();
        let notify = Arc::clone(&slot.notify);
        let pending = slot.has_work();
        {
            let mut state = self.lock();
            assert!(
                !state.slots.contains_key(&session),
                "episode installed twice"
            );
            if let TeamPhase::Killed(ending) = &state.phase {
                let _ = slot.request_end(self, session, ending.clone());
            }
            state.work_seq = state.work_seq.saturating_add(1);
            state.slots.insert(session, slot);
        }
        if let Some(supervisor) = self.supervisor() {
            lock(&supervisor.episodes).insert(session, Arc::clone(self));
        }
        self.tasks.spawn(episode_task(
            Arc::clone(self),
            session,
            claim,
            Arc::clone(&notify),
            cancel,
        ));
        if pending {
            notify.notify_one();
        }
        self.publish_mark();
    }

    /// Publish the work counter as `(hya/multi-agent, root, "mail_mark")`.
    pub(crate) fn publish_mark(&self) {
        let Some(host) = self
            .supervisor()
            .and_then(|supervisor| supervisor.host().ok())
        else {
            return;
        };
        let mark = self.lock().work_seq;
        if let Err(error) = host.bundle_storage().set_transient_state(
            crate::model::BUNDLE_ID,
            self.root,
            crate::contract::MAIL_MARK_KEY,
            Some(serde_json::json!(mark)),
        ) {
            tracing::debug!(root = %self.root, %error, "mail mark not published");
        }
    }

    /// Follow `(hya/agent-channels, root, "mail_consumed")`: the lead read
    /// its mail in-turn as of a published mark.
    pub(crate) fn follow_consumption(self: &Arc<Self>) {
        let Some(host) = self
            .supervisor()
            .and_then(|supervisor| supervisor.host().ok())
        else {
            return;
        };
        let Ok(mut consumed) = host.bundle_storage().subscribe_transient_state(
            crate::model::CHANNELS_BUNDLE_ID,
            self.root,
            crate::contract::MAIL_CONSUMED_KEY,
        ) else {
            return;
        };
        let team = Arc::downgrade(self);
        let cancel = self.cancel.clone();
        self.tasks.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    changed = consumed.changed() => if changed.is_err() { return },
                }
                let value = consumed.borrow_and_update().clone();
                let Some(team) = team.upgrade() else { return };
                if let Some(value) = value
                    && value.get("incoming").and_then(serde_json::Value::as_bool) == Some(true)
                    && let Some(mark) = value.get("mark").and_then(serde_json::Value::as_u64)
                {
                    team.on_mail_consumed(team.root, mark);
                }
            }
        });
    }

    pub(crate) fn enqueue(&self, event: TeamEvent) {
        let mut state = self.lock();
        if self.cancel.is_cancelled() {
            return;
        }
        if event.keeps_team_live() {
            state.queued_wakes += 1;
        }
        let _ = self.events.send(event);
    }

    pub(crate) async fn run_events(
        self: Arc<Self>,
        mut events: tokio::sync::mpsc::UnboundedReceiver<TeamEvent>,
    ) {
        loop {
            let event = tokio::select! {
                biased;
                () = self.cancel.cancelled() => break,
                event = events.recv() => event,
            };
            let Some(event) = event else { break };
            let wake = event.keeps_team_live();
            match event {
                TeamEvent::Mail { seq, from, to } => {
                    self.on_mail(&from, &to).await;
                    self.publish_mark();
                    self.lock().routing_mail.remove(&seq);
                    self.note_activity(self.root).await;
                }
                TeamEvent::Activity(actor) => self.note_activity(actor).await,
                TeamEvent::Recover => self.recover().await,
            }
            if wake {
                self.lock().queued_wakes -= 1;
                if let Some(supervisor) = self.supervisor() {
                    supervisor.retire_team(&self);
                }
            }
        }
    }

    /// Record activity under the slot's fence (best effort).
    pub(crate) async fn record_activity(
        &self,
        claim: Option<ActorClaim>,
        handle: &str,
        status: RosterStatus,
        current_task: Option<String>,
    ) -> Result<(), hya_runtime_abi::HostError> {
        let host = self
            .supervisor()
            .ok_or(hya_runtime_abi::HostError::Cancelled)?
            .host()?;
        crate::store::activity(
            host.as_ref(),
            claim,
            self.root,
            handle,
            status,
            current_task,
        )
        .await
    }

    pub(crate) async fn record_heartbeat(
        &self,
        claim: Option<ActorClaim>,
        handle: &str,
        heartbeat_ms: u64,
    ) {
        let Some(host) = self
            .supervisor()
            .and_then(|supervisor| supervisor.host().ok())
        else {
            return;
        };
        // A lost heartbeat is a dropped liveness hint, never an error.
        let _ = crate::store::commit(
            host.as_ref(),
            claim,
            Vec::new(),
            vec![(self.root, self.heartbeat(handle, heartbeat_ms))],
        )
        .await;
    }

    async fn note_activity(&self, session: SessionId) {
        let due = {
            let mut state = self.lock();
            state.slots.get_mut(&session).and_then(|slot| {
                let heartbeat_ms = now_ms();
                slot.last_activity = Some(heartbeat_ms);
                let due = slot.status == SlotStatus::Busy
                    && slot
                        .last_heartbeat
                        .is_none_or(|last| last.elapsed() >= HEARTBEAT_INTERVAL);
                due.then(|| {
                    slot.last_heartbeat = Some(Instant::now());
                    (slot.handle.clone(), slot.claim(), heartbeat_ms)
                })
            })
        };
        if let Some((handle, claim, heartbeat_ms)) = due {
            self.record_heartbeat(claim, &handle, heartbeat_ms).await;
        }
    }

    /// The `agent_heartbeat` of `handle` at `heartbeat_ms`.
    pub(crate) fn heartbeat(&self, handle: &str, heartbeat_ms: u64) -> hya_proto::Event {
        crate::model::Fact::AgentHeartbeat(crate::model::AgentHeartbeat {
            handle: handle.to_owned(),
            heartbeat_ms,
        })
        .into_event(self.root)
    }

    /// The heartbeat a turn's start records, with the slot marked active
    /// now; `None` when `session`'s slot no longer runs under `claim`.
    pub(crate) fn turn_start_heartbeat(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
    ) -> Option<u64> {
        let heartbeat_ms = now_ms();
        let mut state = self.lock();
        let slot = state
            .slots
            .get_mut(&session)
            .filter(|slot| slot.claim() == claim)?;
        slot.last_activity = Some(heartbeat_ms);
        slot.last_heartbeat = Some(Instant::now());
        Some(heartbeat_ms)
    }

    /// The heartbeat a turn's end records: the slot's last activity.
    pub(crate) fn turn_finish_heartbeat(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
    ) -> Option<u64> {
        let mut state = self.lock();
        let slot = state
            .slots
            .get_mut(&session)
            .filter(|slot| slot.claim() == claim)?;
        slot.last_heartbeat = Some(Instant::now());
        Some(slot.last_activity.unwrap_or_else(now_ms))
    }

    pub(crate) fn owns_slot(&self, session: SessionId, claim: Option<ActorClaim>) -> bool {
        self.lock()
            .slots
            .get(&session)
            .is_some_and(|slot| slot.claim() == claim)
    }

    /// If the team just went idle with new work since the last synthesis,
    /// owe the lead a synthesis turn. Termination: the synthesis itself adds
    /// no work, so the next idle transition finds `work_seq` unchanged.
    pub(crate) fn maybe_fire_quiescence(&self, state: &mut TeamCore) {
        if state.phase.killed()
            || state.busy != 0
            || state
                .slots
                .values()
                .any(|slot| !slot.is_main && slot.has_work())
            || state.lead_failed
            || state.root_driver.runs.load(Ordering::Acquire) != 0
            || !state.root_driver.autonomous.load(Ordering::Acquire)
        {
            return;
        }
        if state
            .slots
            .get(&self.root)
            .is_some_and(|slot| slot.user_stopped)
        {
            return;
        }
        if state.slots.keys().any(|session| self.turn_active(*session)) {
            return;
        }
        if state.work_seq == state.last_synth_work_seq {
            return;
        }
        state.last_synth_work_seq = state.work_seq;
        if let Some(main) = state.slots.get_mut(&self.root) {
            main.synth_pending = true;
            main.pending = true;
            main.notify.notify_one();
        }
    }

    pub(crate) fn finish_run(&self, session: SessionId, claim: Option<ActorClaim>) {
        let mut state = self.lock();
        let has_work = match state
            .slots
            .get_mut(&session)
            .filter(|slot| slot.claim() == claim)
        {
            Some(slot) => {
                slot.status = SlotStatus::Idle;
                slot.has_work()
            }
            None => return,
        };
        state.busy = state.busy.saturating_sub(1);
        if !has_work {
            self.maybe_fire_quiescence(&mut state);
        }
        drop(state);
        if let Some(supervisor) = self.supervisor() {
            supervisor.retire_team(self);
        }
    }

    /// Become idle (`true` when the slot was busy), re-checking quiescence.
    pub(crate) fn go_idle(&self, state: &mut TeamCore, session: SessionId) -> bool {
        let Some(slot) = state.slots.get_mut(&session) else {
            return false;
        };
        let became_idle = slot.status == SlotStatus::Busy;
        if became_idle {
            slot.status = SlotStatus::Idle;
            state.busy = state.busy.saturating_sub(1);
            self.maybe_fire_quiescence(state);
        }
        became_idle
    }

    /// In-turn consumption of the lead's mail as of `mark`: no replay as a
    /// synthesis wake; work counted after `mark` keeps its wake.
    pub(crate) fn on_mail_consumed(&self, session: SessionId, mark: u64) {
        let mut state = self.lock();
        if session != self.root {
            return;
        }
        if state.work_seq == mark
            && let Some(slot) = state.slots.get_mut(&session)
        {
            slot.pending = false;
        }
        if state.last_synth_work_seq == u64::MAX || state.last_synth_work_seq < mark {
            state.last_synth_work_seq = mark;
        }
    }

    /// A turn on `session` ended: deliver deferred work, re-check quiescence.
    pub(crate) fn on_turn_released(&self, session: SessionId) {
        let mut state = self.lock();
        if state.phase.killed() {
            return;
        }
        if let Some(slot) = state.slots.get(&session)
            && slot.has_work()
        {
            slot.notify.notify_one();
        }
        self.maybe_fire_quiescence(&mut state);
        drop(state);
        if let Some(supervisor) = self.supervisor() {
            supervisor.retire_team(self);
        }
    }

    /// The lead's turn failed: no harness-started lead turn until it is resumed.
    pub(crate) fn on_lead_turn_failed(&self, session: SessionId) {
        let mut state = self.lock();
        if session != self.root {
            return;
        }
        state.lead_failed = true;
        if let Some(slot) = state.slots.get_mut(&session) {
            slot.synth_pending = false;
        }
    }

    /// A turn on the lead started from outside: the user resumed it.
    pub(crate) fn on_lead_turn_started(&self, session: SessionId) {
        let mut state = self.lock();
        if session == self.root {
            state.lead_failed = false;
            if state.root_driver.runs.load(Ordering::Acquire) == 0 {
                state.root_driver.autonomous.store(true, Ordering::Release);
            }
        }
    }

    /// `session`'s slot and every slot below it (the whole team for the lead).
    pub(crate) fn subtree(&self, state: &TeamCore, session: SessionId) -> Vec<SessionId> {
        let handle = state
            .slots
            .get(&session)
            .filter(|slot| !slot.is_main && session != self.root)
            .map(|slot| slot.handle.clone());
        if handle.is_none() && session != self.root {
            return Vec::new();
        }
        state
            .slots
            .iter()
            .filter(|(_, slot)| {
                handle.as_deref().is_none_or(|handle| {
                    slot.handle == handle || scope::is_below(&slot.handle, handle)
                })
            })
            .map(|(member, _)| *member)
            .collect()
    }

    /// The user cancelled `session`'s turn: stop it and every slot below it,
    /// unless nothing there runs or owes a turn.
    pub(crate) fn stop_for_user(&self, session: SessionId) -> Vec<SessionId> {
        let mut state = self.lock();
        if state.phase.killed() {
            return Vec::new();
        }
        let stopped = self.subtree(&state, session);
        let running = self.turn_active(session)
            || stopped.iter().any(|member| {
                self.turn_active(*member)
                    || state.slots.get(member).is_some_and(|slot| {
                        slot.status == SlotStatus::Busy || (slot.has_work() && !slot.user_stopped)
                    })
            });
        if !running {
            return Vec::new();
        }
        for member in &stopped {
            if let Some(slot) = state.slots.get_mut(member) {
                slot.user_stopped = true;
                slot.synth_pending = false;
            }
        }
        stopped
    }

    /// The user acted on `session` again: lift the stop, waking owed work.
    pub(crate) fn resume_for_user(&self, session: SessionId) {
        let mut state = self.lock();
        for member in self.subtree(&state, session) {
            if let Some(slot) = state.slots.get_mut(&member)
                && std::mem::take(&mut slot.user_stopped)
                && slot.has_work()
            {
                slot.notify.notify_one();
            }
        }
    }

    /// Wake an activated parent waiting for `child`'s archive.
    pub(crate) fn wake_activated_parent(&self, child: &str) {
        if let Some(parent) = scope::parent_path(child)
            && let Some(slot) = self
                .lock()
                .slots
                .values()
                .find(|slot| slot.handle == parent && slot.activation.is_some())
        {
            slot.notify.notify_one();
        }
    }

    /// Remove `session`'s slot (ended or completed).
    pub(crate) fn take_slot(&self, session: SessionId, claim: Option<ActorClaim>) -> Option<Slot> {
        let slot = {
            let mut state = self.lock();
            let std::collections::hash_map::Entry::Occupied(entry) = state.slots.entry(session)
            else {
                return None;
            };
            if entry.get().claim() != claim {
                return None;
            }
            let slot = entry.remove();
            if slot.status == SlotStatus::Busy {
                state.busy = state.busy.saturating_sub(1);
            }
            self.maybe_fire_quiescence(&mut state);
            slot
        };
        self.wake_activated_parent(&slot.handle);
        if let Some(supervisor) = self.supervisor() {
            {
                let mut episodes = lock(&supervisor.episodes);
                if episodes
                    .get(&session)
                    .is_some_and(|team| std::ptr::eq(team.as_ref(), self))
                {
                    episodes.remove(&session);
                }
            }
            supervisor.forget_wait_stalls(session);
            if claim.is_some() {
                supervisor.retire_team(self);
            }
        }
        Some(slot)
    }

    pub(crate) fn complete_slot(&self, session: SessionId, claim: Option<ActorClaim>) {
        if let Some(slot) = self.take_slot(session, claim) {
            slot.done.send_replace(Some(Ok(())));
        }
    }
}
