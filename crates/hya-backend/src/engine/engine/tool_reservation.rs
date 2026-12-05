use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::Value;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::tool_completion::lock;
use crate::tool::ToolError;
use crate::tool::effects::{Exclusivity as Ex, ResourceKey as RK, ToolCallEffects};

pub(super) static WORKSPACE: LazyLock<ToolReservationRegistry> = LazyLock::new(Default::default);
type HolderId = u64;

pub(super) struct Footprint {
    effects: ToolCallEffects,
    bash: bool,
    search_root: Option<RK>,
}

impl From<ToolCallEffects> for Footprint {
    fn from(effects: ToolCallEffects) -> Self {
        Self {
            effects,
            bash: false,
            search_root: None,
        }
    }
}

impl Footprint {
    pub(super) fn new(
        effects: ToolCallEffects,
        tool: &str,
        input: &Value,
        wd: &Path,
        roots: &[PathBuf],
    ) -> Self {
        let mut fp = Self::from(effects);
        if tool == "bash" {
            let cwd = input["cwd"]
                .as_str()
                .map(|c| crate::tool::path::resolve_file(wd, c));
            let mut keys = BTreeSet::new();
            for r in roots
                .iter()
                .map(PathBuf::as_path)
                .chain([wd])
                .chain(cwd.as_deref())
            {
                let Some(k) = r.to_str().and_then(|s| RK::for_path(wd, s)) else {
                    return fp;
                };
                keys.insert(k);
            }
            (fp.bash, fp.effects.exclusivity, fp.effects.barrier) = (true, Ex::Concurrent, false);
            fp.effects.write_set.extend(keys);
            return fp;
        }
        if fp.effects.read_set.contains(&RK::WorkspaceTree) {
            fp.search_root = RK::for_path(wd, input["path"].as_str().unwrap_or("."));
        }
        fp
    }

    fn conflicts_with(&self, other: &Self) -> bool {
        let vs = |b: &Self, s: &Self, r: &RK| {
            let mut sc = s.effects.clone();
            sc.read_set.remove(&RK::WorkspaceTree);
            sc.read_set.insert(r.clone());
            b.effects.conflicts_with(&sc)
        };
        match (self.bash, &other.search_root, other.bash, &self.search_root) {
            (true, Some(r), _, _) => vs(self, other, r),
            (_, _, true, Some(r)) => vs(other, self, r),
            _ => self.effects.conflicts_with(&other.effects),
        }
    }
}

#[derive(Default)]
pub(super) struct ToolReservationRegistry {
    state: Mutex<State>,
    released: Notify,
    epoch: AtomicU64,
}

#[derive(Default)]
struct State {
    next_id: HolderId,
    active: HashMap<HolderId, Arc<Active>>,
    waits: HashMap<u64, (HolderId, HashSet<HolderId>)>,
}

struct Active {
    id: HolderId,
    parent: Option<HolderId>,
    footprint: Footprint,
}

impl State {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn reaches(&self, blockers: &HashSet<HolderId>, waiter: HolderId) -> bool {
        let (mut pending, mut seen): (Vec<_>, HashSet<_>) =
            (blockers.iter().copied().collect(), HashSet::new());
        while let Some(h) = pending.pop() {
            if h == waiter {
                return true;
            }
            if seen.insert(h) {
                pending.extend(
                    self.waits
                        .values()
                        .filter(|(w, _)| *w == h)
                        .flat_map(|(_, b)| b.iter().copied()),
                );
                pending.extend(
                    self.active
                        .values()
                        .filter(|c| c.parent == Some(h))
                        .map(|c| c.id),
                );
            }
        }
        false
    }
}

pub(super) struct ToolReservation {
    active: Arc<Active>,
    parent: Option<Arc<Self>>,
}

impl ToolReservation {
    pub(super) fn covers_file(&self, wd: &Path, path: &Path) -> bool {
        path.to_str()
            .and_then(|p| RK::for_path(wd, p))
            .is_some_and(|k| {
                self.active
                    .footprint
                    .effects
                    .write_set
                    .iter()
                    .any(|e| e.covers_file(&k))
            })
    }
}

impl Drop for ToolReservation {
    fn drop(&mut self) {
        {
            let mut st = lock(&WORKSPACE.state);
            let ef = &self.active.footprint.effects;
            if ef.barrier || ef.exclusivity == Ex::Exclusive || !ef.write_set.is_empty() {
                WORKSPACE.epoch.fetch_add(1, Ordering::AcqRel);
            }
            st.active.remove(&self.active.id);
            for (_, b) in st.waits.values_mut() {
                b.remove(&self.active.id);
            }
        }
        WORKSPACE.released.notify_waiters();
    }
}

#[derive(Default)]
struct Waiting(Option<u64>);
impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            lock(&WORKSPACE.state).waits.remove(&id);
        }
    }
}

pub(super) enum Reservation {
    Held(Option<Arc<ToolReservation>>),
    Stale,
}

impl ToolReservationRegistry {
    pub(super) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub(super) async fn reserve(
        &self,
        cancel: &CancellationToken,
        classify: impl Fn() -> Footprint,
        parent: Option<Arc<ToolReservation>>,
        epoch: Option<u64>,
    ) -> Result<Reservation, ToolError> {
        let (mut waiting, pid) = (Waiting::default(), parent.as_ref().map(|p| p.active.id));
        loop {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let released = self.released.notified();
            {
                let mut st = lock(&self.state);
                if let Some(id) = waiting.0.take() {
                    st.waits.remove(&id);
                }
                if epoch.is_some_and(|e| e != self.epoch()) {
                    return Ok(Reservation::Stale);
                }
                let fp = classify();
                let ef = &fp.effects;
                if ef.read_set.is_empty()
                    && ef.write_set.is_empty()
                    && !ef.barrier
                    && ef.exclusivity == Ex::Concurrent
                {
                    return Ok(Reservation::Held(None));
                }
                let anc = std::iter::successors(parent.as_deref(), |h| h.parent.as_deref());
                let blockers: HashSet<_> = st
                    .active
                    .values()
                    .filter(|h| {
                        !anc.clone().any(|p| p.active.id == h.id) && h.footprint.conflicts_with(&fp)
                    })
                    .map(|h| h.id)
                    .collect();
                if blockers.is_empty() {
                    let active = Arc::new(Active {
                        id: st.next_id(),
                        parent: pid,
                        footprint: fp,
                    });
                    st.active.insert(active.id, active.clone());
                    return Ok(Reservation::Held(Some(Arc::new(ToolReservation {
                        active,
                        parent,
                    }))));
                }
                if let Some(holder) = pid {
                    if st.reaches(&blockers, holder) {
                        return Err(ToolError::Other(
                            "nested tool would deadlock on workspace reservations".into(),
                        ));
                    }
                    let id = st.next_id();
                    st.waits.insert(id, (holder, blockers));
                    waiting.0 = Some(id);
                }
            }
            tokio::select! { biased; () = cancel.cancelled() => return Err(ToolError::Cancelled), () = released => {} }
        }
    }
}
