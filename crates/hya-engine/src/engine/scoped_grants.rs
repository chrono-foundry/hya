//! Scope ownership and execution-start charging for host grants.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use super::permissions::LiveParentRoots;
use hya_proto::{ProjectId, SessionId, ToolCallId};
use hya_tool::ProjectScope;
use hya_tool::permission_batch::{
    ApprovalGroupKey, ApprovalScope, CallApproval, GrantId, ScopedGrant,
};

/// A change to the active temporary grants of one session.
#[derive(Clone, Debug)]
pub struct SessionGrantChange {
    /// Session that issued the grant.
    pub session: SessionId,
    /// Process-local identity.
    pub id: GrantId,
    /// Grant and budget at the time of the change.
    pub grant: ScopedGrant,
    /// What happened to the grant.
    pub kind: SessionGrantChangeKind,
}

/// Lifecycle transition of a temporary grant.
#[derive(Clone, Copy, Debug)]
pub enum SessionGrantChangeKind {
    /// A grant was issued.
    Created,
    /// The grant was revoked, expired, or its issuing session was removed.
    Revoked,
    /// The last permitted execution charged the grant.
    Exhausted,
    /// An execution charged one use and the grant still has budget.
    Updated,
}

pub(super) struct ScopedGrants {
    state: Mutex<State>,
    events: tokio::sync::broadcast::Sender<SessionGrantChange>,
}

impl Default for ScopedGrants {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            events: tokio::sync::broadcast::channel(256).0,
        }
    }
}

/// Owns the token used by step and turn grants to check their lifetime.
pub(super) struct GrantLifetime {
    token: Option<Arc<()>>,
    ledger: Weak<ScopedGrants>,
    session: SessionId,
}

impl GrantLifetime {
    pub(super) fn weak(&self) -> Weak<()> {
        let Some(token) = &self.token else {
            unreachable!("grant token remains live until drop");
        };
        Arc::downgrade(token)
    }
}

impl Drop for GrantLifetime {
    fn drop(&mut self) {
        if let Some(ledger) = self.ledger.upgrade() {
            let mut state = ledger.state();
            drop(self.token.take());
            if let Some(grants) = state.grants.get_mut(&self.session) {
                grants.retain(|entry| {
                    let active = entry.active();
                    if !active {
                        ledger.publish(self.session, entry, SessionGrantChangeKind::Revoked);
                    }
                    active
                });
            }
        }
    }
}

#[derive(Default)]
struct State {
    next_id: u64,
    steps: HashMap<SessionId, Weak<()>>,
    grants: HashMap<SessionId, Vec<Entry>>,
}

struct Entry {
    id: GrantId,
    grant: ScopedGrant,
    lifetime: Option<Weak<()>>,
    call: Option<ToolCallId>,
    roots: Vec<PathBuf>,
    project: Option<ProjectId>,
}

impl Entry {
    fn active(&self) -> bool {
        self.lifetime
            .as_ref()
            .is_none_or(|time| time.strong_count() != 0)
            && self.grant.remaining_budget != Some(0)
    }
}

impl ScopedGrants {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn lifetime(self: &Arc<Self>, session: SessionId) -> GrantLifetime {
        GrantLifetime {
            token: Some(Arc::new(())),
            ledger: Arc::downgrade(self),
            session,
        }
    }

    pub(super) fn begin_step(self: &Arc<Self>, session: SessionId) -> GrantLifetime {
        let lifetime = self.lifetime(session);
        self.state().steps.insert(session, lifetime.weak());
        lifetime
    }

    pub(super) fn issue(
        &self,
        session: SessionId,
        grant: ScopedGrant,
        call: Option<ToolCallId>,
        turn: Weak<()>,
        roots: Vec<PathBuf>,
        project: Option<ProjectId>,
    ) -> Option<GrantId> {
        let mut state = self.state();
        let lifetime = match grant.scope {
            ApprovalScope::Call if call.is_none() => return None,
            ApprovalScope::Call | ApprovalScope::Step => Some(state.steps.get(&session)?.clone()),
            ApprovalScope::Turn => Some(turn),
            ApprovalScope::Session => None,
        };
        let id = GrantId(state.next_id);
        let entry = Entry {
            id,
            grant,
            lifetime,
            call,
            roots,
            project,
        };
        if !entry.active() {
            return None;
        }
        state.next_id += 1;
        let grants = state.grants.entry(session).or_default();
        self.publish(session, &entry, SessionGrantChangeKind::Created);
        grants.push(entry);
        Some(id)
    }

    pub(super) fn inherited_project(&self, root: SessionId) -> Option<ProjectId> {
        self.state()
            .grants
            .get(&root)?
            .iter()
            .filter(|entry| {
                entry.active()
                    && matches!(
                        entry.grant.scope,
                        ApprovalScope::Turn | ApprovalScope::Session
                    )
            })
            .find_map(|entry| entry.project)
    }

    pub(super) fn apply(
        &self,
        session: SessionId,
        root: SessionId,
        scope: &ProjectScope,
        call: ToolCallId,
        approval: &mut CallApproval,
        parent_roots: Option<&LiveParentRoots>,
    ) {
        let state = self.state();
        let own = state.grants.get(&session).into_iter().flatten();
        let inside = |path: &Path, entry: &Entry| {
            within(path, &entry.roots)
                && entry.project.is_none_or(|project| {
                    parent_roots
                        .is_some_and(|live| live.project == project && within(path, &live.roots))
                })
        };
        let inherited = (session != root)
            .then(|| state.grants.get(&root))
            .flatten()
            .into_iter()
            .flatten()
            .filter(|entry| {
                matches!(
                    entry.grant.scope,
                    ApprovalScope::Turn | ApprovalScope::Session
                ) && scope.roots().iter().all(|path| inside(path, entry))
            });
        approval.apply_grants(|key: &ApprovalGroupKey, target| {
            own.clone()
                .find(|entry| {
                    entry.active()
                        && entry.call.is_none_or(|owner| owner == call)
                        && entry.grant.matches(key)
                })
                .or_else(|| {
                    inherited.clone().find(|entry| {
                        entry.active()
                            && entry.grant.matches(key)
                            && target
                                .or_else(|| entry.grant.directory())
                                .is_none_or(|path| inside(path, entry))
                    })
                })
                .map(|entry| entry.id)
        });
    }

    /// Charge all selected grants, or none if any has expired or been revoked.
    pub(super) fn charge(&self, ids: &[GrantId], session: SessionId, root: SessionId) -> bool {
        if ids.is_empty() {
            return true;
        }
        let mut state = self.state();
        let owners = [Some(session), (root != session).then_some(root)];
        let available = owners
            .into_iter()
            .flatten()
            .filter_map(|owner| state.grants.get(&owner))
            .flatten()
            .filter(|entry| entry.active() && ids.contains(&entry.id))
            .count();
        if available != ids.len() {
            return false;
        }
        for owner in owners.into_iter().flatten() {
            if let Some(grants) = state.grants.get_mut(&owner) {
                grants.retain_mut(|entry| {
                    if ids.contains(&entry.id) {
                        if let Some(budget) = &mut entry.grant.remaining_budget {
                            *budget -= 1;
                            let change = if *budget == 0 {
                                SessionGrantChangeKind::Exhausted
                            } else {
                                SessionGrantChangeKind::Updated
                            };
                            self.publish(owner, entry, change);
                        }
                        if entry.grant.scope == ApprovalScope::Call {
                            return false;
                        }
                    }
                    entry.active()
                });
            }
        }
        true
    }

    pub(super) fn revoke(&self, session: SessionId, id: GrantId, include_call: bool) -> bool {
        let mut state = self.state();
        let Some(grants) = state.grants.get_mut(&session) else {
            return false;
        };
        let original = grants.len();
        grants.retain(|entry| {
            if entry.id != id || !include_call && entry.grant.scope == ApprovalScope::Call {
                return true;
            }
            self.publish(session, entry, SessionGrantChangeKind::Revoked);
            false
        });
        grants.len() != original
    }

    pub(super) fn list(&self, session: SessionId) -> Vec<(GrantId, ScopedGrant)> {
        self.state()
            .grants
            .get(&session)
            .into_iter()
            .flatten()
            .filter(|entry| entry.grant.scope != ApprovalScope::Call && entry.active())
            .map(|entry| (entry.id, entry.grant.clone()))
            .collect()
    }

    pub(super) fn subscribe(&self) -> tokio::sync::broadcast::Receiver<SessionGrantChange> {
        self.events.subscribe()
    }

    fn publish(&self, session: SessionId, entry: &Entry, kind: SessionGrantChangeKind) {
        if entry.grant.scope != ApprovalScope::Call {
            let _ = self.events.send(SessionGrantChange {
                session,
                id: entry.id,
                grant: entry.grant.clone(),
                kind,
            });
        }
    }

    pub(super) fn remove(&self, sessions: &[SessionId]) {
        let mut state = self.state();
        for session in sessions {
            state.steps.remove(session);
            if let Some(grants) = state.grants.remove(session) {
                for entry in grants {
                    self.publish(*session, &entry, SessionGrantChangeKind::Revoked);
                }
            }
        }
    }
}

fn within(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use hya_tool::permission_batch::BatchInvocation;
    use hya_tool::{
        Action, Invocation, Mode, PermissionModel, PermissionPlane, PermissionPolicy,
        PermissionRuleSpec, PermissionRules, ToolPermission,
    };

    use super::*;

    fn decide(
        workdir: &Path,
        invocation: &Invocation,
        tool: &str,
    ) -> (ApprovalGroupKey, CallApproval) {
        let (plane, _asks) = PermissionPlane::new(PermissionRules::default());
        let policy = PermissionPolicy::compile(PermissionRuleSpec::default()).unwrap();
        let view = plane
            .with_policy(policy)
            .for_session(SessionId::new())
            .with_permission_workdir(workdir.to_path_buf())
            .compile_batch_for_session(
                &[],
                &[],
                |_| (0, PermissionModel::Default, None),
                hya_tool::project_scope::resolve_path,
            );
        let (snapshot, _) = view();
        let call = BatchInvocation {
            call: ToolCallId::new(),
            invocation,
            tool,
            permission: ToolPermission::Tool,
            own_call: false,
            input: None,
        };
        let mut batch = snapshot.batch_decide(snapshot.resolve_step(&[call], workdir));
        let group = batch.groups.pop().unwrap().key;
        (group, batch.needs_approval.pop().unwrap().approval)
    }

    #[test]
    fn scope_expiry_and_budget_are_enforced_at_start() {
        let ledger = Arc::new(ScopedGrants::default());
        let session = SessionId::new();
        let call = ToolCallId::new();
        let other = ToolCallId::new();
        let cwd = std::env::temp_dir();
        let scope = ProjectScope::new(&cwd, &[]);
        let request = Invocation::tool("probe", Mode::Ask);
        let (key, approval) = decide(&cwd, &request, "probe");
        let turn = Arc::new(());
        let step = ledger.begin_step(session);
        let select = |call| {
            let mut approval = approval.clone();
            ledger.apply(session, session, &scope, call, &mut approval, None);
            approval.grants().next()
        };

        let issue = |level, budget, owner| {
            ledger
                .issue(
                    session,
                    ScopedGrant::new(key.clone(), level, budget, 7),
                    owner,
                    Arc::downgrade(&turn),
                    scope.roots().to_vec(),
                    None,
                )
                .unwrap()
        };

        let id = issue(ApprovalScope::Call, None, Some(call));
        assert_eq!(select(other), None);
        assert_eq!(select(call), Some(id));
        assert!(ledger.charge(&[id], session, session));
        assert_eq!(select(call), None);

        let id = issue(ApprovalScope::Step, Some(2), None);
        assert_eq!(select(call), Some(id));
        assert_eq!(select(other), Some(id));
        assert_eq!(
            ledger.state().grants[&session][0]
                .grant
                .issued_at_generation,
            7
        );
        assert_eq!(
            ledger.state().grants[&session][0].grant.remaining_budget,
            Some(2)
        );
        assert!(ledger.charge(&[id], session, session));
        assert!(ledger.charge(&[id], session, session));
        assert!(!ledger.charge(&[id], session, session));
        assert_eq!(select(call), None);

        let id = issue(ApprovalScope::Step, None, None);
        assert_eq!(select(call), Some(id));
        drop(step);
        assert_eq!(select(call), None);
        assert!(!ledger.charge(&[id], session, session));

        let turn_id = issue(ApprovalScope::Turn, None, None);
        let session_id = issue(ApprovalScope::Session, None, None);
        assert_eq!(select(call), Some(turn_id));
        drop(turn);
        assert!(!ledger.charge(&[turn_id], session, session));
        assert_eq!(select(call), Some(session_id));
        ledger.remove(&[session]);
        assert_eq!(select(call), None);
        assert!(!ledger.charge(&[session_id], session, session));
    }

    #[test]
    fn child_shares_root_budget_only_inside_parent_scope() {
        let ledger = Arc::new(ScopedGrants::default());
        let root = SessionId::new();
        let child = SessionId::new();
        let base = std::env::temp_dir();
        let parent_root = base.join("hya-scope-parent");
        let in_scope = ProjectScope::new(&parent_root.join("child"), &[]);
        let out_of_scope = ProjectScope::new(&base.join("hya-scope-outside"), &[]);
        let call = ToolCallId::new();
        let turn = Arc::new(());
        let _step = ledger.begin_step(root);
        let (key, approval) = decide(&parent_root, &Invocation::tool("probe", Mode::Ask), "probe");
        let issue = |kind, owner| {
            ledger
                .issue(
                    root,
                    ScopedGrant::new(key.clone(), kind, Some(1), 1),
                    owner,
                    Arc::downgrade(&turn),
                    vec![parent_root.clone()],
                    None,
                )
                .unwrap()
        };
        let selected = |session, scope| {
            let mut approval = approval.clone();
            ledger.apply(session, root, scope, call, &mut approval, None);
            approval.grants().next()
        };

        let step = issue(ApprovalScope::Step, None);
        assert_eq!(selected(child, &in_scope), None);
        assert!(ledger.revoke(root, step, true));
        for kind in [ApprovalScope::Turn, ApprovalScope::Session] {
            let inherited = issue(kind, None);
            assert_eq!(selected(child, &out_of_scope), None);
            assert_eq!(selected(child, &in_scope), Some(inherited));
            assert!(ledger.charge(&[inherited], child, root));
            assert!(!ledger.charge(&[inherited], root, root));
        }
    }

    #[test]
    fn an_external_directory_grant_compares_canonical_directories_exactly() {
        let home = std::env::temp_dir().canonicalize().unwrap();
        let base = home.join("hya-exact-directory");
        let workdir = base.join("project");
        let outside = base.join("outside");
        let key = |path: PathBuf| {
            let invocation = Invocation::tool("read", Mode::Allow).with_resource(
                Action::Read,
                hya_tool::Resource::Path(path.display().to_string()),
            );
            let (key, _) = decide(&workdir, &invocation, "read");
            assert_eq!(key.tool, "ExternalDir");
            key
        };
        let exact = key(outside.join("a"));
        let grant = ScopedGrant::new(exact.clone(), ApprovalScope::Turn, None, 1);
        assert_eq!(
            grant.match_mode,
            hya_tool::permission_batch::MatchMode::ExactDirectory
        );
        assert_eq!(grant.directory(), Some(outside.as_path()));
        assert!(grant.matches(&key(outside.join("b"))));
        assert!(!grant.matches(&key(outside.join("subdir/c"))));
    }
}
