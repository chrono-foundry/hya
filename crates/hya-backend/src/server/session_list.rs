//! Shared live index for root-session notices and Project busy counts.

use std::collections::HashMap;
use std::sync::Arc;

use crate::engine::{SessionActivity, SessionActivityObserver};
use crate::store::{SessionPlacementChange, SessionPlacementObserver};
use hya_native_v3_wire::domain::{ProjectId, SessionId};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::server::{ApiError, ServerState};

/// A live change of the root-session list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionListNotice {
    Busy { session: SessionId, busy: bool },
    Deleted { session: SessionId },
}

#[derive(Clone)]
pub(crate) struct SessionListHub(broadcast::Sender<SessionListNotice>);

impl Default for SessionListHub {
    fn default() -> Self {
        Self(broadcast::channel(256).0)
    }
}

impl SessionListHub {
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<SessionListNotice> {
        self.0.subscribe()
    }

    fn publish(&self, notice: SessionListNotice) {
        let _ = self.0.send(notice);
    }
}

pub(crate) enum BusyUpdate {
    Engine(SessionActivity),
    Placement(SessionPlacementChange),
    Run(SessionId, bool),
    ProjectBusy(ProjectId, oneshot::Sender<bool>),
    #[cfg(test)]
    Finish(oneshot::Sender<usize>),
}

pub(crate) async fn project_busy(
    state: &ServerState,
    project: ProjectId,
) -> Result<bool, ApiError> {
    let (reply, result) = oneshot::channel();
    let _ = state
        .busy_updates
        .send(BusyUpdate::ProjectBusy(project, reply));
    result
        .await
        .map_err(|_| ApiError::unavailable("session busy tracker unavailable"))
}

#[derive(Default)]
struct SessionMeta {
    is_root: bool,
    project: Option<ProjectId>,
    archived: bool,
}

#[derive(Default)]
struct TrackedSession {
    meta: SessionMeta,
    created: bool,
    archive_seq: u64,
    // The three independent busy references. Quiet server reservations are
    // intentionally absent from the live index.
    run: bool,
    turn: bool,
    service_lease: bool,
}

impl TrackedSession {
    fn busy(&self) -> bool {
        self.run || self.turn || self.service_lease
    }

    fn busy_project(&self) -> Option<ProjectId> {
        self.meta
            .project
            .filter(|_| !self.meta.archived && self.busy())
    }
}

#[derive(Default)]
struct BusyIndex {
    sessions: HashMap<SessionId, TrackedSession>,
    projects: HashMap<ProjectId, usize>,
}

impl BusyIndex {
    fn transition(
        &mut self,
        state: &ServerState,
        session: SessionId,
        change: impl FnOnce(&mut TrackedSession),
    ) {
        let entry = self.sessions.entry(session).or_default();
        let was_root_busy = entry.meta.is_root && entry.busy();
        let old_project = entry.busy_project();
        change(entry);
        let root_busy = entry.meta.is_root && entry.busy();
        let project = entry.busy_project();
        let forget = !entry.created && !entry.busy() && entry.archive_seq == 0;
        if project != old_project {
            let removed = old_project.is_some_and(|id| self.remove_project_ref(id));
            let added = project.is_some_and(|id| {
                let count = self.projects.entry(id).or_default();
                *count += 1;
                *count == 1
            });
            if removed || added {
                state.notify_projects_updated();
            }
        }
        if was_root_busy != root_busy {
            state.session_list.publish(SessionListNotice::Busy {
                session,
                busy: root_busy,
            });
        }
        if forget {
            self.sessions.remove(&session);
        }
    }

    fn remove_project_ref(&mut self, project: ProjectId) -> bool {
        let Some(count) = self.projects.get_mut(&project) else {
            unreachable!("active session references a missing Project count");
        };
        *count -= 1;
        if *count == 0 {
            self.projects.remove(&project);
            return true;
        }
        false
    }

    fn delete(&mut self, state: &ServerState, session: SessionId) {
        if let Some(entry) = self.sessions.remove(&session) {
            let became_idle = entry
                .busy_project()
                .is_some_and(|project| self.remove_project_ref(project));
            if became_idle || (entry.meta.is_root && entry.meta.project.is_some()) {
                // Root deletion also changes ProjectInfo.session_count.
                state.notify_projects_updated();
            }
            if entry.meta.is_root {
                state
                    .session_list
                    .publish(SessionListNotice::Deleted { session });
            }
        }
    }
}

pub(crate) fn spawn_busy_tracker(
    state: &ServerState,
    updates: mpsc::UnboundedReceiver<BusyUpdate>,
) {
    let sender = state.busy_updates.clone();
    let placement: Arc<SessionPlacementObserver> = Arc::new(move |change| {
        let _ = sender.send(BusyUpdate::Placement(change));
    });
    state.engine.store().observe_session_placements(&placement);
    let sender = state.busy_updates.clone();
    let observer: Arc<SessionActivityObserver> = Arc::new(move |activity| {
        let _ = sender.send(BusyUpdate::Engine(activity));
    });
    state.engine.observe_session_activity(&observer);
    state.runs.observe_busy(state.busy_updates.clone());
    let tracking = state.clone();
    state.spawn_background(async move {
        let _observers = (placement, observer);
        let placements = match tracking.engine.store().session_placements().await {
            Ok(placements) => placements,
            Err(error) => {
                tracing::error!(%error, "could not initialize session busy tracker");
                return;
            }
        };
        #[cfg(not(test))]
        run_tracker(&tracking, updates, placements).await;
        #[cfg(test)]
        {
            let (reply, reads) =
                crate::store::count_projection_reads(run_tracker(&tracking, updates, placements))
                    .await;
            if let Some(reply) = reply {
                let _ = reply.send(reads);
            }
        }
    });
}

#[cfg(test)]
type TrackerExit = Option<oneshot::Sender<usize>>;
#[cfg(not(test))]
type TrackerExit = ();

async fn run_tracker(
    state: &ServerState,
    mut updates: mpsc::UnboundedReceiver<BusyUpdate>,
    placements: HashMap<SessionId, crate::store::SessionPlacement>,
) -> TrackerExit {
    let mut index = BusyIndex::default();
    for (session, row) in placements {
        index.sessions.insert(
            session,
            TrackedSession {
                meta: SessionMeta {
                    is_root: row.is_root,
                    project: row.project,
                    archived: row.archived,
                },
                created: true,
                archive_seq: row.archive_seq.0,
                ..Default::default()
            },
        );
    }

    loop {
        match updates.recv().await {
            Some(BusyUpdate::Run(session, busy)) => {
                index.transition(state, session, |entry| entry.run = busy);
            }
            Some(BusyUpdate::Engine(SessionActivity::Turn(session, busy))) => {
                index.transition(state, session, |entry| entry.turn = busy);
            }
            Some(BusyUpdate::Engine(SessionActivity::ServiceLease(session, busy))) => {
                index.transition(state, session, |entry| entry.service_lease = busy);
            }
            Some(BusyUpdate::Placement(SessionPlacementChange::Created(
                session,
                parent,
                project,
            ))) => {
                index.transition(state, session, |entry| {
                    entry.created = true;
                    entry.meta.is_root = parent.is_none();
                    entry.meta.project = project;
                });
            }
            Some(BusyUpdate::Placement(SessionPlacementChange::Archived(
                session,
                seq,
                archived,
            ))) => {
                index.transition(state, session, |entry| {
                    if seq.0 > entry.archive_seq {
                        entry.archive_seq = seq.0;
                        entry.meta.archived = archived;
                    }
                });
            }
            Some(BusyUpdate::Placement(SessionPlacementChange::Deleted(session))) => {
                index.delete(state, session);
            }
            Some(BusyUpdate::ProjectBusy(project, reply)) => {
                let _ = reply.send(index.projects.contains_key(&project));
            }
            #[cfg(test)]
            Some(BusyUpdate::Finish(reply)) => return Some(reply),
            None => break,
        }
    }
    #[cfg(test)]
    return None;
}

#[cfg(test)]
#[path = "session_list_tests.rs"]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
