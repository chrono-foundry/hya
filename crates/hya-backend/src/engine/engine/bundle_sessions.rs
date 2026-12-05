use super::SessionEngine;
use crate::core_kernel::CoreError;
use crate::engine::runtime_registry::BundleSelection;
use hya_native_v3_wire::domain::SessionId;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub(crate) const DEFAULT_IDLE_SECS: u64 = 3600;
#[derive(Default)]
pub(super) struct BundleSessions(Mutex<Sessions>);
#[derive(Default)]
struct Sessions {
    lineage: HashMap<SessionId, SessionId>,
    roots: HashMap<SessionId, Root>,
}
struct Root {
    pin: Option<Arc<BundleSelection>>,
    pending: bool,
    active: usize,
    quiescent_since: Instant,
    admission: Option<(bool, Option<Duration>)>,
}
impl Default for Root {
    fn default() -> Self {
        Self {
            pin: None,
            pending: false,
            active: 0,
            quiescent_since: Instant::now(),
            admission: None,
        }
    }
}

impl BundleSessions {
    fn lock(&self) -> MutexGuard<'_, Sessions> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub(super) fn known_root(&self, s: SessionId) -> Option<SessionId> {
        self.lock().lineage.get(&s).copied()
    }
    pub(super) fn register(&self, s: SessionId, root: SessionId) {
        self.lock().lineage.insert(s, root);
    }
    pub(super) fn pin(&self, root: SessionId) -> Option<Arc<BundleSelection>> {
        self.lock().roots.get(&root)?.pin.clone()
    }
    pub(super) fn forget(&self, sessions: &[SessionId]) {
        let removed: Vec<_> = {
            let mut st = self.lock();
            sessions
                .iter()
                .filter_map(|s| {
                    st.lineage.remove(s);
                    st.roots.remove(s)
                })
                .collect()
        };
        drop(removed);
    }
    pub(super) fn start(self: &Arc<Self>, session: SessionId, turn: bool) -> BundleWork {
        let mut st = self.lock();
        let root = st.lineage.get(&session).copied().unwrap_or(session);
        let root_turn = turn && session == root;
        let entry = st.roots.entry(root).or_default();
        if root_turn {
            entry.admission = Some((
                std::mem::take(&mut entry.pending),
                (entry.active == 0).then(|| entry.quiescent_since.elapsed()),
            ));
        }
        entry.active += 1;
        BundleWork {
            sessions: Arc::clone(self),
            root,
            root_turn,
        }
    }
    pub(super) fn select(
        &self,
        root: SessionId,
        root_turn: bool,
        idle_threshold: Duration,
        latest: impl FnOnce() -> BundleSelection,
    ) -> Arc<BundleSelection> {
        let (pin, retired) = {
            let mut st = self.lock();
            let entry = st.roots.entry(root).or_default();
            let rotate = root_turn
                && entry
                    .admission
                    .take()
                    .is_some_and(|(p, idle)| p || idle.is_some_and(|d| d > idle_threshold));
            if !rotate && let Some(pin) = &entry.pin {
                return Arc::clone(pin);
            }
            let pin = Arc::new(latest());
            let retired = entry.pin.replace(Arc::clone(&pin));
            (pin, retired)
        };
        drop(retired);
        pin
    }
    pub(super) fn request_reload(
        &self,
        root: SessionId,
        latest: impl FnOnce() -> BundleSelection,
    ) -> bool {
        let (rotated, retired) = {
            let mut st = self.lock();
            let entry = st.roots.entry(root).or_default();
            if entry.active == 0 {
                entry.pending = false;
                (true, entry.pin.replace(Arc::new(latest())))
            } else {
                entry.pending = true;
                (false, None)
            }
        };
        drop(retired);
        rotated
    }
}

pub(crate) struct BundleWork {
    sessions: Arc<BundleSessions>,
    root: SessionId,
    root_turn: bool,
}
impl Drop for BundleWork {
    fn drop(&mut self) {
        let mut st = self.sessions.lock();
        if let Some(e) = st.roots.get_mut(&self.root) {
            if self.root_turn
                && let Some((p, _)) = e.admission.take()
            {
                e.pending |= p;
            }
            e.active -= 1;
            if e.active == 0 {
                e.quiescent_since = Instant::now();
            }
        }
    }
}

impl SessionEngine {
    pub(super) async fn bundle_root(&self, s: SessionId) -> Result<SessionId, CoreError> {
        if let Some(r) = self.turn_gate.bundle_sessions.known_root(s) {
            return Ok(r);
        }
        let (r, _) = self.session_lineage(s).await?;
        self.turn_gate.bundle_sessions.register(s, r);
        Ok(r)
    }
    pub fn bundle_session_idle_secs(&self) -> u64 {
        self.bundle_session_idle.as_secs()
    }
    pub fn with_bundle_session_idle(mut self, idle: Duration) -> Self {
        self.bundle_session_idle = idle;
        self
    }
}
