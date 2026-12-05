//! Process-wide filesystem reservations and nested wait-cycle detection.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};

use crate::tool::ToolError;
use crate::tool::effects::{Exclusivity, ResourceKey, ToolCallEffects};
use serde_json::Value;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub(super) static WORKSPACE: LazyLock<ToolReservationRegistry> =
    LazyLock::new(ToolReservationRegistry::default);

type HolderId = u64;
type Inode = (u64, u64);

pub(super) struct Footprint {
    effects: ToolCallEffects,
    inodes: BTreeSet<Inode>,
    bash: bool,
    search_root: Option<ResourceKey>,
}

impl From<ToolCallEffects> for Footprint {
    fn from(effects: ToolCallEffects) -> Self {
        Self {
            effects,
            inodes: BTreeSet::new(),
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
        workdir: &Path,
        roots: &[PathBuf],
    ) -> Self {
        let mut footprint = Self::from(effects);
        if tool == "bash" {
            // Keep the model-step barrier, but reserve only the workspace at
            // process scope. An explicit cwd may extend that scope.
            let cwd = input["cwd"]
                .as_str()
                .map(|cwd| crate::tool::path::resolve_file(workdir, cwd));
            let roots = roots
                .iter()
                .map(PathBuf::as_path)
                .chain(std::iter::once(workdir))
                .chain(cwd.as_deref());
            let mut keys = BTreeSet::new();
            let mut inodes = BTreeSet::new();
            for root in roots {
                let Some(key) = root
                    .to_str()
                    .and_then(|root| ResourceKey::for_path(workdir, root))
                else {
                    return footprint;
                };
                inodes.extend(inode(root));
                keys.insert(key);
            }
            footprint.bash = true;
            footprint.effects.exclusivity = Exclusivity::Concurrent;
            footprint.effects.barrier = false;
            footprint.effects.write_set.extend(keys);
            footprint.inodes = inodes;
            return footprint;
        }

        if footprint
            .effects
            .read_set
            .contains(&ResourceKey::WorkspaceTree)
        {
            footprint.search_root =
                ResourceKey::for_path(workdir, input["path"].as_str().unwrap_or("."));
        }
        if footprint
            .effects
            .read_set
            .iter()
            .chain(&footprint.effects.write_set)
            .any(|key| matches!(key, ResourceKey::Path(_)))
        {
            // The protected API exposes opaque canonical keys. Index existing
            // input paths only when their key belongs to this footprint.
            let paths = if matches!(tool, "apply_patch" | "patch") {
                crate::tool::path::patch_input_paths(input).collect()
            } else {
                let mut paths = Vec::new();
                path_selectors(input, &mut paths);
                paths
            };
            for path in paths {
                if let Some(key) = ResourceKey::for_path(workdir, path)
                    && (footprint.effects.read_set.contains(&key)
                        || footprint.effects.write_set.contains(&key))
                {
                    footprint
                        .inodes
                        .extend(inode(&crate::tool::path::resolve_file(workdir, path)));
                }
            }
        }
        footprint
    }

    fn conflicts_with(&self, other: &Self) -> bool {
        if self.bash
            && let Some(root) = &other.search_root
        {
            return self.conflicts_with_search(other, root);
        }
        if other.bash
            && let Some(root) = &self.search_root
        {
            return other.conflicts_with_search(self, root);
        }
        self.effects.conflicts_with(&other.effects)
    }

    fn conflicts_with_search(&self, search: &Self, root: &ResourceKey) -> bool {
        let mut scoped = search.effects.clone();
        scoped.read_set.remove(&ResourceKey::WorkspaceTree);
        scoped.read_set.insert(root.clone());
        self.effects.conflicts_with(&scoped)
    }
}

fn inode(path: &Path) -> Option<Inode> {
    let metadata = path.metadata().ok()?;
    Some((metadata.dev(), metadata.ino()))
}

fn path_selectors<'a>(value: &'a Value, paths: &mut Vec<&'a str>) {
    match value {
        Value::String(path) if path.len() < 4096 && !path.contains(['\n', '\0']) => {
            paths.push(path)
        }
        Value::Array(values) => values.iter().for_each(|value| path_selectors(value, paths)),
        Value::Object(values) => values
            .values()
            .for_each(|value| path_selectors(value, paths)),
        _ => {}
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
    by_inode: HashMap<Inode, Vec<Weak<Active>>>,
    waits: HashMap<u64, Wait>,
}

struct Active {
    id: HolderId,
    parent: Option<HolderId>,
    footprint: Footprint,
}

struct Wait {
    holder: HolderId,
    blockers: HashSet<HolderId>,
}

impl State {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn reaches(&self, blockers: &HashSet<HolderId>, waiter: HolderId) -> bool {
        let mut pending: Vec<_> = blockers.iter().copied().collect();
        let mut visited = HashSet::new();
        while let Some(holder) = pending.pop() {
            if holder == waiter {
                return true;
            }
            if visited.insert(holder) {
                pending.extend(
                    self.waits
                        .values()
                        .filter(|wait| wait.holder == holder)
                        .flat_map(|wait| wait.blockers.iter().copied()),
                );
                pending.extend(
                    self.active
                        .values()
                        .filter(|child| child.parent == Some(holder))
                        .map(|child| child.id),
                );
            }
        }
        false
    }

    fn blockers(
        &self,
        footprint: &Footprint,
        parent: Option<&ToolReservation>,
    ) -> HashSet<HolderId> {
        let ancestors = std::iter::successors(parent, |held| held.parent.as_deref());
        let conflicts = |held: &Active| {
            !ancestors.clone().any(|parent| parent.active.id == held.id)
                && held.footprint.conflicts_with(footprint)
        };
        let mut indexed = HashSet::new();
        let mut blockers = HashSet::new();
        for held in footprint
            .inodes
            .iter()
            .filter_map(|key| self.by_inode.get(key))
            .flatten()
            .filter_map(Weak::upgrade)
        {
            if indexed.insert(held.id) && conflicts(&held) {
                blockers.insert(held.id);
            }
        }
        // Canonical paths cover ancestor/subtree matches, missing targets and
        // effect keys whose original selector is private to a contributed tool.
        blockers.extend(
            self.active
                .values()
                .filter(|held| !indexed.contains(&held.id) && conflicts(held))
                .map(|held| held.id),
        );
        blockers
    }
}

pub(super) struct ToolReservation {
    active: Arc<Active>,
    parent: Option<Arc<Self>>,
}

impl ToolReservation {
    pub(super) fn covers_file(&self, workdir: &Path, path: &Path) -> bool {
        let Some(key) = path
            .to_str()
            .and_then(|path| ResourceKey::for_path(workdir, path))
        else {
            return false;
        };
        self.active
            .footprint
            .effects
            .write_set
            .iter()
            .any(|entry| entry.covers_file(&key))
    }
}

impl Drop for ToolReservation {
    fn drop(&mut self) {
        let mut state = WORKSPACE.state();
        let footprint = &self.active.footprint;
        if footprint.effects.barrier
            || footprint.effects.exclusivity == Exclusivity::Exclusive
            || !footprint.effects.write_set.is_empty()
        {
            WORKSPACE.epoch.fetch_add(1, Ordering::AcqRel);
        }
        state.active.remove(&self.active.id);
        let weak = Arc::downgrade(&self.active);
        for key in &footprint.inodes {
            if let Some(bucket) = state.by_inode.get_mut(key) {
                bucket.retain(|entry| !entry.ptr_eq(&weak) && entry.strong_count() > 0);
                if bucket.is_empty() {
                    state.by_inode.remove(key);
                }
            }
        }
        for wait in state.waits.values_mut() {
            wait.blockers.remove(&self.active.id);
        }
        drop(state);
        WORKSPACE.released.notify_waiters();
    }
}

// The edge lives only while the acquire future is waiting, even if dropped.
#[derive(Default)]
struct Waiting(Option<u64>);

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            WORKSPACE.state().waits.remove(&id);
        }
    }
}

pub(super) enum Reservation {
    Held(Option<Arc<ToolReservation>>),
    Stale,
}

impl ToolReservationRegistry {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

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
        let mut waiting = Waiting::default();
        let parent_id = parent.as_ref().map(|parent| parent.active.id);
        loop {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let released = self.released.notified();
            {
                let mut state = self.state();
                if let Some(id) = waiting.0.take() {
                    state.waits.remove(&id);
                }
                if epoch.is_some_and(|epoch| epoch != self.epoch()) {
                    return Ok(Reservation::Stale);
                }
                let footprint = classify();
                let effects = &footprint.effects;
                if effects.read_set.is_empty()
                    && effects.write_set.is_empty()
                    && !effects.barrier
                    && effects.exclusivity == Exclusivity::Concurrent
                {
                    return Ok(Reservation::Held(None));
                }
                let blockers = state.blockers(&footprint, parent.as_deref());
                if blockers.is_empty() {
                    let active = Arc::new(Active {
                        id: state.next_id(),
                        parent: parent_id,
                        footprint,
                    });
                    for key in &active.footprint.inodes {
                        state
                            .by_inode
                            .entry(*key)
                            .or_default()
                            .push(Arc::downgrade(&active));
                    }
                    state.active.insert(active.id, active.clone());
                    return Ok(Reservation::Held(Some(Arc::new(ToolReservation {
                        active,
                        parent,
                    }))));
                }
                if let Some(holder) = parent_id {
                    if state.reaches(&blockers, holder) {
                        return Err(ToolError::Other(
                            "nested tool would deadlock on workspace reservations".into(),
                        ));
                    }
                    let id = state.next_id();
                    state.waits.insert(id, Wait { holder, blockers });
                    waiting.0 = Some(id);
                }
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(ToolError::Cancelled),
                () = released => {}
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::tool::effects::EffectClass;

    #[tokio::test]
    async fn weak_inode_index_matches_hardlinks_and_prunes_released_holders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let original = root.join("original");
        std::fs::write(&original, "shared").unwrap();
        std::fs::hard_link(&original, root.join("alias")).unwrap();
        let key = inode(&original).unwrap();
        let cancel = CancellationToken::new();
        let write = || {
            Footprint::new(
                ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent)
                    .with_path(root, Some("original"), false, true),
                "write",
                &serde_json::json!({"path": "original"}),
                root,
                &[],
            )
        };
        let read = || {
            Footprint::new(
                ToolCallEffects::read_only().with_path(root, Some("alias"), true, false),
                "read",
                &serde_json::json!({"path": "alias"}),
                root,
                &[],
            )
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let Reservation::Held(Some(writer)) =
                WORKSPACE.reserve(&cancel, write, None, None).await.unwrap()
            else {
                panic!("write should reserve its inode");
            };
            let indexed = WORKSPACE.state().by_inode[&key][0].clone();
            assert!(indexed.ptr_eq(&Arc::downgrade(&writer.active)));
            let mut reader = std::pin::pin!(WORKSPACE.reserve(&cancel, read, None, None));
            assert!(futures::poll!(&mut reader).is_pending());
            drop(writer);
            assert!(indexed.upgrade().is_none());
            assert!(!WORKSPACE.state().by_inode.contains_key(&key));
            let Reservation::Held(Some(reader)) = reader.await.unwrap() else {
                panic!("released inode should admit the alias");
            };
            assert!(WORKSPACE.state().by_inode[&key][0].ptr_eq(&Arc::downgrade(&reader.active)));
        })
        .await
        .unwrap();
    }
}
