use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::Value;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::tool_completion::lock;
use crate::tool::ToolError;
use crate::tool::effects::{
    EffectClass, Exclusivity as Ex, ResourceKey as RK, ToolCallEffects, is_read_only_shell_command,
};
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
    workspace: Vec<PathBuf>,
}

impl From<ToolCallEffects> for Footprint {
    fn from(effects: ToolCallEffects) -> Self {
        Self {
            effects,
            bash: false,
            search_root: None,
            workspace: Vec::new(),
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
        fp.workspace.push(normalize_epoch_path(wd));
        for root in roots.iter().filter(|root| *root != wd) {
            let path = normalize_epoch_path(&wd.join(root));
            if !fp.workspace.contains(&path) {
                fp.workspace.push(path);
            }
        }
        if tool == "bash" && !fp.effects.is_global_barrier() {
            let read_only = fp.effects.write_set.is_empty()
                && input["command"]
                    .as_str()
                    .is_some_and(is_read_only_shell_command);
            let mut workspace = fp.workspace.clone();
            if let Some(cwd) = input["cwd"].as_str() {
                let cwd = normalize_epoch_path(&crate::tool::path::resolve_file(wd, cwd));
                workspace.retain(|root| *root != cwd && (read_only || paths_overlap(root, &cwd)));
                workspace.insert(0, cwd);
            }
            let keys: Option<BTreeSet<_>> = workspace
                .iter()
                .map(|path| path.to_str().and_then(|s| RK::for_path(wd, s)))
                .collect();
            let Some(keys) = keys else {
                fp.workspace.clear();
                fp.effects.exclusivity = Ex::Exclusive;
                return fp;
            };
            fp.workspace = workspace;
            fp.effects.exclusivity = Ex::Concurrent;
            if read_only {
                fp.effects.effect_class = EffectClass::ReadOnly;
                fp.effects.read_set.extend(keys);
            } else {
                fp.bash = true;
                fp.effects.write_set.extend(keys);
            }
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
        if self.globally_exclusive() {
            return None;
        }
        let mut paths = if ef.exclusivity == Ex::Exclusive {
            self.workspace.clone()
        } else {
            self.workspace.first().cloned().into_iter().collect()
        };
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
        Some(paths)
    }

    fn append_watch_paths(&self, out: &mut Vec<PathBuf>) {
        for path in &self.workspace {
            if !out.contains(path) {
                out.push(path.clone());
            }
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
        ef.is_global_barrier() || ef.exclusivity == Ex::Exclusive || !ef.write_set.is_empty()
    }

    fn is_empty(&self) -> bool {
        let ef = &self.effects;
        ef.read_set.is_empty()
            && ef.write_set.is_empty()
            && !ef.is_global_barrier()
            && ef.exclusivity == Ex::Concurrent
    }

    fn globally_exclusive(&self) -> bool {
        self.effects.is_global_barrier()
            || (self.effects.exclusivity == Ex::Exclusive && self.workspace.is_empty())
    }

    fn excludes_in_workspace(&self, other: &Self) -> bool {
        self.effects.exclusivity == Ex::Exclusive
            && self.effects.exclusivity_applies_to(&other.effects)
            && self.workspace.iter().any(|root| {
                other.workspace.iter().any(|path| paths_overlap(root, path))
                    || other
                        .effects
                        .read_set
                        .iter()
                        .chain(&other.effects.write_set)
                        .any(|key| match key {
                            RK::Path(path) => paths_overlap(root, path.path()),
                            RK::WorkspaceTree => match &other.search_root {
                                Some(RK::Path(path)) => paths_overlap(root, path.path()),
                                _ => true,
                            },
                            RK::Uri(_) => false,
                        })
            })
    }

    fn conflicts_with(&self, other: &Self) -> bool {
        if self.globally_exclusive()
            || other.globally_exclusive()
            || self.excludes_in_workspace(other)
            || other.excludes_in_workspace(self)
        {
            return true;
        }
        let vs = |b: &Self, s: &Self, r: &RK| {
            let mut sc = s.effects.clone();
            sc.read_set.remove(&RK::WorkspaceTree);
            sc.read_set.insert(r.clone());
            b.effects.resource_conflicts_with(&sc)
        };
        match (self.bash, &other.search_root, other.bash, &self.search_root) {
            (true, Some(r), _, _) => vs(self, other, r),
            (_, _, true, Some(r)) => vs(other, self, r),
            _ => self.effects.resource_conflicts_with(&other.effects),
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
    registry: &'static ToolReservationRegistry,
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
        let registry = self.registry;
        let to_wake = {
            let mut st = lock(&registry.state);
            let mut global_bumped = false;
            let mut scoped_paths: Vec<PathBuf> = Vec::new();
            if self.active.writer {
                registry.active_writers.fetch_sub(1, Ordering::AcqRel);
                st.writers.remove(&self.active.id);
            } else {
                st.readers.remove(&self.active.id);
            }
            let fp = &self.active.footprint;
            if self.active.writer && (!fp.effects.is_network_only() || fp.globally_exclusive()) {
                st.next_write_epoch = st.next_write_epoch.wrapping_add(1);
                let ep = st.next_write_epoch;
                registry.latest_write_seq.store(ep, Ordering::Release);
                if let Some(paths) = fp.write_invalidation_paths() {
                    let new_keys = paths
                        .iter()
                        .filter(|p| !st.workdir_epochs.contains_key(p.as_path()))
                        .count();
                    if st.workdir_epochs.len().saturating_add(new_keys) > 256 {
                        st.workdir_epochs.clear();
                        registry.global_epoch.fetch_add(1, Ordering::AcqRel);
                        global_bumped = true;
                    } else {
                        for p in &paths {
                            st.workdir_epochs.insert(p.clone(), ep);
                        }
                        registry.has_scoped_writes.store(true, Ordering::Release);
                        scoped_paths = paths;
                    }
                } else {
                    registry.global_epoch.fetch_add(1, Ordering::AcqRel);
                    global_bumped = true;
                }
            }
            if registry.active_waiters.load(Ordering::Acquire) == 0 {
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

struct Waiting {
    id: Option<u64>,
    registry: &'static ToolReservationRegistry,
}
impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(id) = self.id
            && lock(&self.registry.state).blocked.remove(&id).is_some()
        {
            self.registry.active_waiters.fetch_sub(1, Ordering::AcqRel);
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
        &'static self,
        cancel: &CancellationToken,
        classify: impl Fn() -> Footprint,
        parent: Option<Arc<ToolReservation>>,
        epoch: Option<(&[PathBuf], WorkspaceEpoch)>,
    ) -> Result<Reservation, ToolError> {
        let mut waiting = Waiting {
            id: None,
            registry: self,
        };
        let pid = parent.as_ref().map(|p| p.active.id);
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
                if let Some(id) = waiting.id.take()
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
                        registry: self,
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
                waiting.id = Some(id);
            }
            tokio::select! { biased; () = cancel.cancelled() => return Err(ToolError::Cancelled), () = woken => {} }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::tool::ToolPermission;
    use futures::FutureExt as _;
    use serde_json::json;

    #[tokio::test]
    async fn shell_readers_can_hold_the_same_workspace_without_invalidating_it() {
        let dir = tempfile::tempdir().unwrap();
        let wd = dir.path();
        let bash = |command| {
            Footprint::new(
                ToolCallEffects::for_permission(ToolPermission::Command),
                "bash",
                &json!({"command": command}),
                wd,
                &[],
            )
        };
        static REGISTRY: LazyLock<ToolReservationRegistry> = LazyLock::new(Default::default);
        let cancel = CancellationToken::new();
        let paths = [normalize_epoch_path(wd)];
        let before = REGISTRY.epoch_for_paths(&paths);
        let network = REGISTRY
            .reserve(
                &cancel,
                || {
                    Footprint::new(
                        ToolCallEffects::for_permission(ToolPermission::Mcp),
                        "mcp",
                        &Value::Null,
                        wd,
                        &[],
                    )
                },
                None,
                None,
            )
            .await
            .unwrap();
        let mut readers = Vec::new();
        for command in ["ls -la", "cat README.md | head -n 5"] {
            let Reservation::Held(Some(res)) = REGISTRY
                .reserve(&cancel, || bash(command), None, None)
                .now_or_never()
                .expect("a reader must be ready while another reader holds the workspace")
                .unwrap()
            else {
                panic!("expected a read reservation");
            };
            assert!(!res.active.writer);
            assert!(!res.active.footprint.bash);
            assert_eq!(
                res.active.footprint.effects.effect_class,
                EffectClass::ReadOnly
            );
            readers.push(res);
        }
        let writer = || bash("echo new > README.md");
        let path_write = Footprint::new(
            ToolCallEffects::new(EffectClass::WorkspaceWrite, Ex::Concurrent).with_path(
                wd,
                Some("README.md"),
                false,
                true,
            ),
            "write",
            &Value::Null,
            wd,
            &[],
        );
        assert!(writer().conflicts_with(&path_write));
        assert!(
            REGISTRY
                .reserve(&cancel, writer, None, None)
                .now_or_never()
                .is_none()
        );
        drop(readers);
        drop(network);
        assert_eq!(REGISTRY.epoch_for_paths(&paths), before);
    }

    #[test]
    fn explicit_shell_write_cwd_locks_only_overlapping_roots() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let subdir = b.join("subdir");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir_all(&subdir).unwrap();
        let roots = [a.clone(), b.clone()];
        let bash = Footprint::new(
            ToolCallEffects::for_permission(ToolPermission::Command),
            "bash",
            &json!({"command": "touch file", "cwd": subdir}),
            &a,
            &roots,
        );
        let paths = bash.write_invalidation_paths().unwrap();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&normalize_epoch_path(&b)));
        assert!(paths.contains(&normalize_epoch_path(&subdir)));
        for (wd, expected) in [(&a, false), (&b, true)] {
            let read = Footprint::new(
                ToolCallEffects::read_only().with_path(wd, Some("sibling.txt"), true, false),
                "read",
                &Value::Null,
                wd,
                &[],
            );
            assert_eq!(bash.conflicts_with(&read), expected);
        }
    }

    #[test]
    fn workspace_and_network_exclusivity_leave_unrelated_reservations_compatible() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for wd in [&a, &b] {
            std::fs::create_dir(wd).unwrap();
        }
        let unreported = |perm, wd: &Path| {
            Footprint::new(
                ToolCallEffects::for_permission(perm),
                "custom",
                &Value::Null,
                wd,
                &[],
            )
        };
        let mcp = unreported(ToolPermission::Mcp, &a);
        let process = unreported(ToolPermission::Tool, &a);
        let check = |left: &Footprint, right: &Footprint, expected| {
            assert_eq!(left.conflicts_with(right), expected);
            assert_eq!(right.conflicts_with(left), expected);
        };
        for wd in [&a, &b] {
            for (tool, input, effects) in
                [
                    (
                        "read",
                        Value::Null,
                        ToolCallEffects::read_only().with_path(wd, Some("file"), true, false),
                    ),
                    (
                        "write",
                        Value::Null,
                        ToolCallEffects::new(EffectClass::WorkspaceWrite, Ex::Concurrent)
                            .with_path(wd, Some("file"), false, true),
                    ),
                    (
                        "bash",
                        json!({"command": "ls"}),
                        ToolCallEffects::for_permission(ToolPermission::Command),
                    ),
                    (
                        "bash",
                        json!({"command": "touch file"}),
                        ToolCallEffects::for_permission(ToolPermission::Command),
                    ),
                    (
                        "custom",
                        Value::Null,
                        ToolCallEffects::new(EffectClass::WorkspaceWrite, Ex::Exclusive),
                    ),
                ]
            {
                let local = Footprint::new(effects, tool, &input, wd, &[]);
                check(&mcp, &local, false);
                check(&process, &local, wd == &a);
            }
        }
        let read_in_a = ToolCallEffects::read_only().with_path(&a, Some("file"), true, false);
        check(
            &process,
            &Footprint::new(read_in_a, "read", &Value::Null, &b, &[]),
            true,
        );
        check(
            &process,
            &Footprint::new(
                ToolCallEffects::read_only(),
                "read",
                &Value::Null,
                &b,
                std::slice::from_ref(&a),
            ),
            true,
        );
        check(&mcp, &unreported(ToolPermission::Mcp, &a), true);
        check(&mcp, &unreported(ToolPermission::Mcp, &b), false);
        assert_eq!(
            process.write_invalidation_paths(),
            Some(vec![normalize_epoch_path(&a)])
        );

        let mut barrier = ToolCallEffects::read_only();
        barrier.barrier = true;
        for effects in [
            barrier,
            ToolCallEffects::for_permission(ToolPermission::Task),
            ToolCallEffects::new(EffectClass::Irreversible, Ex::Concurrent),
        ] {
            let fp = Footprint::new(effects, "bash", &json!({"command": "ls"}), &b, &[]);
            check(&fp, &mcp, true);
            check(&fp, &process, true);
        }
        check(
            &Footprint::from(ToolCallEffects::for_permission(ToolPermission::Command)),
            &mcp,
            true,
        );
    }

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
