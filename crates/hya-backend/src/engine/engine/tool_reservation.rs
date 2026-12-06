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
use crate::tool::path::absolutize;
use crate::tool::project_scope::resolve_path;

pub(super) static WORKSPACE: LazyLock<ToolReservationRegistry> = LazyLock::new(Default::default);
type HolderId = u64;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct WorkspaceEpoch {
    pub(super) global: u64,
    pub(super) scoped: u64,
}

pub(super) fn normalize_epoch_path(path: &Path) -> PathBuf {
    resolve_path(&absolutize(path)).unwrap_or_else(|_| absolutize(path))
}

pub(super) fn collect_effects_paths(effects: &ToolCallEffects, out: &mut Vec<PathBuf>) {
    for rk in effects.read_set.iter().chain(effects.write_set.iter()) {
        if let RK::Path(pr) = rk {
            let p = pr.path();
            if !out.iter().any(|existing| existing == p) {
                out.push(p.to_path_buf());
            }
        }
    }
}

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
        fp.workdir = Some(normalize_epoch_path(wd));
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

    /// Resolve all paths that this write footprint may mutate. Returns `None`
    /// when the write cannot be bounded to concrete filesystem paths and must
    /// bump the global epoch instead.
    fn write_invalidation_paths(&self) -> Option<Vec<PathBuf>> {
        let ef = &self.effects;
        if ef.barrier || ef.exclusivity == Ex::Exclusive || ef.write_set.is_empty() {
            return None;
        }
        let mut paths = Vec::with_capacity(ef.write_set.len() + 1);
        for rk in &ef.write_set {
            match rk {
                RK::Path(pr) => {
                    let p = pr.path();
                    if !paths.iter().any(|existing: &PathBuf| existing == p) {
                        paths.push(p.to_path_buf());
                    }
                }
                RK::WorkspaceTree | RK::Uri(_) => return None,
            }
        }
        if let Some(wd) = &self.workdir
            && !paths.iter().any(|existing| existing == wd)
        {
            paths.push(wd.clone());
        }
        Some(paths)
    }

    fn append_watch_paths(&self, out: &mut Vec<PathBuf>) {
        if let Some(wd) = &self.workdir
            && !out.iter().any(|existing| existing == wd)
        {
            out.push(wd.clone());
        }
        collect_effects_paths(&self.effects, out);
        if let Some(RK::Path(pr)) = &self.search_root {
            let p = pr.path();
            if !out.iter().any(|existing| existing == p) {
                out.push(p.to_path_buf());
            }
        }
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
    latest_write_seq: AtomicU64,
    has_scoped_writes: AtomicBool,
    active_writers: AtomicUsize,
    active_waiters: AtomicUsize,
}

struct BlockedWaiter {
    holder: Option<HolderId>,
    blockers: HashSet<HolderId>,
    notify: Arc<Notify>,
    epoch_paths: Vec<PathBuf>,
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

    fn scoped_epoch_for_paths(&self, paths: &[PathBuf]) -> u64 {
        let mut best = 0;
        for (k, &v) in &self.workdir_epochs {
            if paths.iter().any(|wd| paths_overlap(wd, k)) {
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
            let mut scoped_paths: Vec<PathBuf> = Vec::new();
            if self.active.writer {
                WORKSPACE.active_writers.fetch_sub(1, Ordering::AcqRel);
                st.writers.remove(&self.active.id);
                st.next_write_epoch = st.next_write_epoch.wrapping_add(1);
                let ep = st.next_write_epoch;
                WORKSPACE.latest_write_seq.store(ep, Ordering::Release);
                if let Some(paths) = self.active.footprint.write_invalidation_paths() {
                    let new_keys = paths
                        .iter()
                        .filter(|p| !st.workdir_epochs.contains_key(p.as_path()))
                        .count();
                    if st.workdir_epochs.len().saturating_add(new_keys) > 256 {
                        st.workdir_epochs.clear();
                        WORKSPACE.global_epoch.fetch_add(1, Ordering::AcqRel);
                        global_bumped = true;
                    } else {
                        for p in &paths {
                            st.workdir_epochs.insert(p.clone(), ep);
                        }
                        WORKSPACE.has_scoped_writes.store(true, Ordering::Release);
                        scoped_paths = paths;
                    }
                } else {
                    WORKSPACE.global_epoch.fetch_add(1, Ordering::AcqRel);
                    global_bumped = true;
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
                    let epoch_stale = !w.epoch_paths.is_empty()
                        && (global_bumped
                            || scoped_paths
                                .iter()
                                .any(|sp| w.epoch_paths.iter().any(|wp| paths_overlap(wp, sp))));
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
    pub(super) fn latest_write_seq(&self) -> u64 {
        self.latest_write_seq.load(Ordering::Acquire)
    }

    pub(super) fn epoch_for_paths(&self, paths: &[PathBuf]) -> WorkspaceEpoch {
        let global = self.global_epoch.load(Ordering::Acquire);
        if !self.has_scoped_writes.load(Ordering::Acquire) {
            return WorkspaceEpoch { global, scoped: 0 };
        }
        let st = lock(&self.state);
        WorkspaceEpoch {
            global,
            scoped: st.scoped_epoch_for_paths(paths),
        }
    }

    pub(super) async fn reserve(
        &self,
        cancel: &CancellationToken,
        classify: impl Fn() -> Footprint,
        parent: Option<Arc<ToolReservation>>,
        epoch: Option<(&[PathBuf], WorkspaceEpoch)>,
    ) -> Result<Reservation, ToolError> {
        let (mut waiting, pid) = (Waiting::default(), parent.as_ref().map(|p| p.active.id));
        // Lock-free fast path for tools with no workspace effects when no epoch check fails.
        let mut precomputed = Some(classify());
        if let Some(fp) = &precomputed
            && fp.is_empty()
        {
            if let Some((watch_paths, expected)) = epoch {
                let mut paths = watch_paths.to_vec();
                fp.append_watch_paths(&mut paths);
                if self.epoch_for_paths(&paths) != expected {
                    return Ok(Reservation::Stale);
                }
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
                let fp = precomputed.take().unwrap_or_else(&classify);
                let watch_paths = epoch.map(|(base, _)| {
                    let mut paths = base.to_vec();
                    fp.append_watch_paths(&mut paths);
                    paths
                });
                if let (Some((_, expected)), Some(paths)) = (epoch, watch_paths.as_deref()) {
                    let global = self.global_epoch.load(Ordering::Acquire);
                    let scoped = if self.has_scoped_writes.load(Ordering::Acquire) {
                        st.scoped_epoch_for_paths(paths)
                    } else {
                        0
                    };
                    if (WorkspaceEpoch { global, scoped }) != expected {
                        return Ok(Reservation::Stale);
                    }
                }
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
                        epoch_paths: watch_paths.unwrap_or_default(),
                    },
                );
                self.active_waiters.fetch_add(1, Ordering::AcqRel);
                waiting.0 = Some(id);
            }
            tokio::select! { biased; () = cancel.cancelled() => return Err(ToolError::Cancelled), () = woken => {} }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::tool::effects::EffectClass;
    use serde_json::json;

    #[tokio::test]
    async fn cross_cwd_shared_target_write_invalidates_other_cwd_epoch() {
        let base = std::env::temp_dir().join(format!(
            "hya-res-cross-cwd-{}",
            hya_native_v3_wire::domain::SessionId::new()
        ));
        let dir_a = base.join("a");
        let dir_b = base.join("b");
        let dir_c = base.join("c");
        let dir_shared = base.join("shared");
        for d in [&dir_a, &dir_b, &dir_c, &dir_shared] {
            std::fs::create_dir_all(d).unwrap();
        }
        let shared_file = dir_shared.join("target.txt");
        std::fs::write(&shared_file, "v1").unwrap();

        let watch_b = vec![normalize_epoch_path(&dir_b)];
        let watch_c = vec![normalize_epoch_path(&dir_c)];
        let watch_b_shared = vec![
            normalize_epoch_path(&dir_b),
            normalize_epoch_path(&shared_file),
        ];
        let cancel = CancellationToken::new();

        // 1. Session A (cwd = dir_a) runs `bash` with explicit `cwd = dir_b`.
        let ep_b_before = WORKSPACE.epoch_for_paths(&watch_b);
        let ep_c_before = WORKSPACE.epoch_for_paths(&watch_c);
        let Reservation::Held(Some(res_a)) = WORKSPACE
            .reserve(
                &cancel,
                || {
                    Footprint::new(
                        ToolCallEffects::new(EffectClass::ProcessExec, Ex::Exclusive),
                        "bash",
                        &json!({ "cwd": dir_b.to_str().unwrap() }),
                        &dir_a,
                        std::slice::from_ref(&dir_a),
                    )
                },
                None,
                None,
            )
            .await
            .unwrap()
        else {
            panic!("expected bash reservation");
        };
        drop(res_a);

        // Session B (cwd = dir_b) MUST see a bumped epoch and reject stale reserve.
        assert_ne!(
            WORKSPACE.epoch_for_paths(&watch_b),
            ep_b_before,
            "bash write into explicit cwd B must invalidate dir B epoch"
        );
        let stale = WORKSPACE
            .reserve(
                &cancel,
                || {
                    Footprint::new(
                        ToolCallEffects::read_only(),
                        "read",
                        &json!({}),
                        &dir_b,
                        std::slice::from_ref(&dir_b),
                    )
                },
                None,
                Some((&watch_b, ep_b_before)),
            )
            .await
            .unwrap();
        assert!(matches!(stale, Reservation::Stale));
        // Unrelated dir C remains unaffected.
        assert_eq!(WORKSPACE.epoch_for_paths(&watch_c), ep_c_before);

        // 2. Session A (cwd = dir_a) writes a file in shared dir while Session B
        //    (cwd = dir_b) holds a prepared edit targeting the same shared file.
        let ep_b_shared_before = WORKSPACE.epoch_for_paths(&watch_b_shared);
        let ep_c_before = WORKSPACE.epoch_for_paths(&watch_c);
        let mut write_shared = ToolCallEffects::new(EffectClass::WorkspaceWrite, Ex::Concurrent);
        write_shared
            .write_set
            .insert(RK::for_path(&dir_a, shared_file.to_str().unwrap()).unwrap());
        let Reservation::Held(Some(res_shared)) = WORKSPACE
            .reserve(
                &cancel,
                || {
                    Footprint::new(
                        write_shared.clone(),
                        "write",
                        &json!({ "path": shared_file.to_str().unwrap() }),
                        &dir_a,
                        std::slice::from_ref(&dir_a),
                    )
                },
                None,
                None,
            )
            .await
            .unwrap()
        else {
            panic!("expected shared-file reservation");
        };
        drop(res_shared);

        assert_ne!(
            WORKSPACE.epoch_for_paths(&watch_b_shared),
            ep_b_shared_before,
            "write to shared file must invalidate session B watching that file"
        );
        let mut read_shared = ToolCallEffects::read_only();
        read_shared
            .read_set
            .insert(RK::for_path(&dir_b, shared_file.to_str().unwrap()).unwrap());
        let stale_shared = WORKSPACE
            .reserve(
                &cancel,
                || {
                    Footprint::new(
                        read_shared.clone(),
                        "read",
                        &json!({ "path": shared_file.to_str().unwrap() }),
                        &dir_b,
                        std::slice::from_ref(&dir_b),
                    )
                },
                None,
                Some((&watch_b, ep_b_shared_before)),
            )
            .await
            .unwrap();
        assert!(matches!(stale_shared, Reservation::Stale));
        assert_eq!(WORKSPACE.epoch_for_paths(&watch_c), ep_c_before);

        // 3. Unbounded write (`WorkspaceTree`) bumps global epoch for everyone.
        let ep_c_before = WORKSPACE.epoch_for_paths(&watch_c);
        let mut unbounded = ToolCallEffects::new(EffectClass::WorkspaceWrite, Ex::Concurrent);
        unbounded.write_set.insert(RK::WorkspaceTree);
        let Reservation::Held(Some(res_unbounded)) = WORKSPACE
            .reserve(
                &cancel,
                || {
                    Footprint::new(
                        unbounded.clone(),
                        "custom",
                        &json!({}),
                        &dir_a,
                        std::slice::from_ref(&dir_a),
                    )
                },
                None,
                None,
            )
            .await
            .unwrap()
        else {
            panic!("expected unbounded reservation");
        };
        drop(res_unbounded);
        assert_ne!(
            WORKSPACE.epoch_for_paths(&watch_c),
            ep_c_before,
            "unbounded write must bump global epoch"
        );

        // 4. Scoped write immediately after a global write must advance strictly
        //    past `latest_write_seq` so `execute_step`'s `after_prepare.scoped > prepare_seq`
        //    check never misses a scoped write completing during `prepare()`.
        let seq_before = WORKSPACE.latest_write_seq();
        let Reservation::Held(Some(res_after_global)) = WORKSPACE
            .reserve(
                &cancel,
                || {
                    Footprint::new(
                        write_shared.clone(),
                        "write",
                        &json!({ "path": shared_file.to_str().unwrap() }),
                        &dir_a,
                        std::slice::from_ref(&dir_a),
                    )
                },
                None,
                None,
            )
            .await
            .unwrap()
        else {
            panic!("expected post-global scoped reservation");
        };
        drop(res_after_global);
        assert!(
            WORKSPACE.latest_write_seq() > seq_before,
            "latest_write_seq must advance monotonically after global write"
        );
        assert!(
            WORKSPACE.epoch_for_paths(&watch_b_shared).scoped > seq_before,
            "scoped epoch after global write must exceed pre-write latest_write_seq"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
