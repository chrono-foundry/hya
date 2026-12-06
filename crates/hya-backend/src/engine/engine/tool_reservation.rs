use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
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
    workdir: Option<PathBuf>,
}

impl From<ToolCallEffects> for Footprint {
    fn from(effects: ToolCallEffects) -> Self {
        Self {
            effects,
            bash: false,
            search_root: None,
            workdir: None,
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
        fp.workdir = Some(wd.to_path_buf());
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

    fn is_writer(&self) -> bool {
        let ef = &self.effects;
        ef.barrier || ef.exclusivity == Ex::Exclusive || !ef.write_set.is_empty()
    }

    fn is_empty(&self) -> bool {
        let ef = &self.effects;
        ef.read_set.is_empty()
            && ef.write_set.is_empty()
            && !ef.barrier
            && ef.exclusivity == Ex::Concurrent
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
    global_epoch: AtomicU64,
    has_scoped_writes: AtomicBool,
    active_writers: AtomicUsize,
    active_waiters: AtomicUsize,
}

struct BlockedWaiter {
    holder: Option<HolderId>,
    blockers: HashSet<HolderId>,
    notify: Arc<Notify>,
    epoch_wd: Option<PathBuf>,
}

#[derive(Default)]
struct State {
    next_id: HolderId,
    readers: HashMap<HolderId, Arc<Active>>,
    writers: HashMap<HolderId, Arc<Active>>,
    blocked: HashMap<u64, BlockedWaiter>,
    next_write_epoch: u64,
    workdir_epochs: HashMap<PathBuf, u64>,
}

struct Active {
    id: HolderId,
    parent: Option<HolderId>,
    writer: bool,
    footprint: Footprint,
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

impl State {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn scoped_epoch_for(&self, wd: &Path) -> u64 {
        let mut best = 0;
        for (k, &v) in &self.workdir_epochs {
            if paths_overlap(wd, k) {
                best = best.max(v);
            }
        }
        best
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
                    self.blocked
                        .values()
                        .filter(|w| w.holder == Some(h))
                        .flat_map(|w| w.blockers.iter().copied()),
                );
                pending.extend(
                    self.writers
                        .values()
                        .chain(self.readers.values())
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
        let to_wake = {
            let mut st = lock(&WORKSPACE.state);
            let mut global_bumped = false;
            let mut scoped_wd: Option<&Path> = None;
            if self.active.writer {
                WORKSPACE.active_writers.fetch_sub(1, Ordering::AcqRel);
                st.writers.remove(&self.active.id);
                let ef = &self.active.footprint.effects;
                let global = ef.barrier
                    || ef.exclusivity == Ex::Exclusive
                    || self.active.footprint.workdir.is_none();
                if global {
                    WORKSPACE.global_epoch.fetch_add(1, Ordering::AcqRel);
                    global_bumped = true;
                } else if let Some(wd) = self.active.footprint.workdir.as_deref() {
                    if st.workdir_epochs.len() >= 256 && !st.workdir_epochs.contains_key(wd) {
                        st.workdir_epochs.clear();
                        WORKSPACE.global_epoch.fetch_add(1, Ordering::AcqRel);
                        global_bumped = true;
                    } else {
                        st.next_write_epoch = st.next_write_epoch.wrapping_add(1);
                        let ep = st.next_write_epoch;
                        st.workdir_epochs.insert(wd.to_path_buf(), ep);
                        WORKSPACE.has_scoped_writes.store(true, Ordering::Release);
                        scoped_wd = Some(wd);
                    }
                }
            } else {
                st.readers.remove(&self.active.id);
            }
            if WORKSPACE.active_waiters.load(Ordering::Acquire) == 0 {
                Vec::new()
            } else {
                let mut wake = Vec::new();
                for w in st.blocked.values_mut() {
                    let removed = w.blockers.remove(&self.active.id);
                    let epoch_stale = w.epoch_wd.as_deref().is_some_and(|wd| {
                        global_bumped || scoped_wd.is_some_and(|sw| paths_overlap(wd, sw))
                    });
                    if (removed && w.blockers.is_empty()) || epoch_stale {
                        wake.push(Arc::clone(&w.notify));
                    }
                }
                wake
            }
        };
        for notify in to_wake {
            notify.notify_one();
        }
    }
}

#[derive(Default)]
struct Waiting(Option<u64>);
impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(id) = self.0
            && lock(&WORKSPACE.state).blocked.remove(&id).is_some()
        {
            WORKSPACE.active_waiters.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

pub(super) enum Reservation {
    Held(Option<Arc<ToolReservation>>),
    Stale,
}

impl ToolReservationRegistry {
    pub(super) fn epoch_for(&self, wd: &Path) -> u64 {
        let g = self.global_epoch.load(Ordering::Acquire);
        if !self.has_scoped_writes.load(Ordering::Acquire) {
            return g;
        }
        let st = lock(&self.state);
        g.wrapping_add(st.scoped_epoch_for(wd))
    }

    pub(super) async fn reserve(
        &self,
        cancel: &CancellationToken,
        classify: impl Fn() -> Footprint,
        parent: Option<Arc<ToolReservation>>,
        epoch: Option<(&Path, u64)>,
    ) -> Result<Reservation, ToolError> {
        let (mut waiting, pid) = (Waiting::default(), parent.as_ref().map(|p| p.active.id));
        // Lock-free fast path for tools with no workspace effects when no epoch check fails.
        let mut precomputed = Some(classify());
        if let Some(fp) = &precomputed
            && fp.is_empty()
        {
            if let Some((wd, expected)) = epoch
                && self.epoch_for(wd) != expected
            {
                return Ok(Reservation::Stale);
            }
            return Ok(Reservation::Held(None));
        }
        let notify = Arc::new(Notify::new());
        loop {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let woken = notify.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            {
                let mut st = lock(&self.state);
                if let Some(id) = waiting.0.take()
                    && st.blocked.remove(&id).is_some()
                {
                    self.active_waiters.fetch_sub(1, Ordering::AcqRel);
                }
                if let Some((wd, expected)) = epoch {
                    let g = self.global_epoch.load(Ordering::Acquire);
                    let cur = if self.has_scoped_writes.load(Ordering::Acquire) {
                        g.wrapping_add(st.scoped_epoch_for(wd))
                    } else {
                        g
                    };
                    if cur != expected {
                        return Ok(Reservation::Stale);
                    }
                }
                let fp = precomputed.take().unwrap_or_else(&classify);
                if fp.is_empty() {
                    return Ok(Reservation::Held(None));
                }
                let is_writer = fp.is_writer();
                let anc = std::iter::successors(parent.as_deref(), |h| h.parent.as_deref());
                // O(1) read-only fast path: readers only ever conflict with active writers.
                let blockers: HashSet<HolderId> =
                    if !is_writer && self.active_writers.load(Ordering::Acquire) == 0 {
                        HashSet::new()
                    } else if !is_writer {
                        st.writers
                            .values()
                            .filter(|h| {
                                !anc.clone().any(|p| p.active.id == h.id)
                                    && h.footprint.conflicts_with(&fp)
                            })
                            .map(|h| h.id)
                            .collect()
                    } else {
                        st.writers
                            .values()
                            .chain(st.readers.values())
                            .filter(|h| {
                                !anc.clone().any(|p| p.active.id == h.id)
                                    && h.footprint.conflicts_with(&fp)
                            })
                            .map(|h| h.id)
                            .collect()
                    };
                if blockers.is_empty() {
                    let active = Arc::new(Active {
                        id: st.next_id(),
                        parent: pid,
                        writer: is_writer,
                        footprint: fp,
                    });
                    if is_writer {
                        self.active_writers.fetch_add(1, Ordering::AcqRel);
                        st.writers.insert(active.id, active.clone());
                    } else {
                        st.readers.insert(active.id, active.clone());
                    }
                    return Ok(Reservation::Held(Some(Arc::new(ToolReservation {
                        active,
                        parent,
                    }))));
                }
                if let Some(holder) = pid
                    && st.reaches(&blockers, holder)
                {
                    return Err(ToolError::Other(
                        "nested tool would deadlock on workspace reservations".into(),
                    ));
                }
                let id = st.next_id();
                st.blocked.insert(
                    id,
                    BlockedWaiter {
                        holder: pid,
                        blockers,
                        notify: Arc::clone(&notify),
                        epoch_wd: epoch.map(|(wd, _)| wd.to_path_buf()),
                    },
                );
                self.active_waiters.fetch_add(1, Ordering::AcqRel);
                waiting.0 = Some(id);
            }
            tokio::select! { biased; () = cancel.cancelled() => return Err(ToolError::Cancelled), () = woken => {} }
        }
    }
}
