//! Scope ownership and execution-start charging for host grants.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use super::permissions::LiveParentRoots;
use crate::tool::ProjectScope;
use crate::tool::permission_batch::{
    ApprovalGroupKey, ApprovalScope, CallApproval, GrantId, ScopedGrant,
};
use hya_native_v3_wire::domain::permission::{
    PermissionGrant, PermissionGrantBinding, PermissionGrantRef, PermissionGrantScope,
    PermissionSource,
};
use hya_native_v3_wire::domain::{PermissionRequestId, ProjectId, SessionId, ToolCallId};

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
    pub(super) mutation: Arc<tokio::sync::Mutex<()>>,
    events: tokio::sync::broadcast::Sender<SessionGrantChange>,
}

impl Default for ScopedGrants {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            mutation: Arc::default(),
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
    loaded: HashSet<SessionId>,
    // Consuming session -> root whose grant balances may also have changed.
    pending_budget: HashMap<SessionId, SessionId>,
    steps: HashMap<SessionId, Weak<()>>,
    grants: HashMap<SessionId, Vec<Entry>>,
}

pub(super) struct Entry {
    pub(super) id: GrantId,
    audit_id: String,
    binding: Option<PermissionGrantBinding>,
    budget_dirty: bool,
    grant: ScopedGrant,
    lifetime: Option<Weak<()>>,
    call: Option<ToolCallId>,
    roots: Vec<PathBuf>,
    project: Option<ProjectId>,
}

impl Entry {
    pub(super) fn audit(&self, budget: Option<u32>) -> PermissionGrant {
        PermissionGrant {
            id: self.audit_id.clone(),
            source: PermissionSource::User,
            scope: match self.grant.scope {
                ApprovalScope::Call => PermissionGrantScope::Call,
                ApprovalScope::Step => PermissionGrantScope::Step,
                ApprovalScope::Turn => PermissionGrantScope::Turn,
                ApprovalScope::Session => PermissionGrantScope::Session,
            },
            pattern: self.grant.pattern.clone(),
            snapshot_generation: self.grant.issued_at_generation,
            budget,
            binding: self.binding.clone(),
        }
    }

    pub(super) fn issued(&self) -> PermissionGrant {
        self.audit(self.grant.remaining_budget)
    }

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

    pub(super) fn loaded(&self, session: SessionId) -> bool {
        self.state().loaded.contains(&session)
    }

    pub(super) fn restore(
        &self,
        session: SessionId,
        records: impl IntoIterator<Item = PermissionGrant>,
    ) -> Result<(), crate::core_kernel::CoreError> {
        let mut entries = Vec::new();
        for record in records {
            if record.scope != PermissionGrantScope::Session || record.budget == Some(0) {
                continue;
            }
            let Some(binding) = record.binding else {
                continue;
            };
            let selector = serde_json::from_value(binding.selector.clone()).map_err(|error| {
                crate::core_kernel::CoreError::Invalid(format!(
                    "grant {} has an invalid selector: {error}",
                    record.id
                ))
            })?;
            let uuid = record.id.parse::<PermissionRequestId>().map_err(|error| {
                crate::core_kernel::CoreError::Invalid(format!(
                    "grant {} has an invalid ID: {error}",
                    record.id
                ))
            })?;
            let roots = binding
                .roots
                .iter()
                .map(|root| {
                    serde_json::from_value::<std::ffi::OsString>(root.clone()).map(PathBuf::from)
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| {
                    crate::core_kernel::CoreError::Invalid(format!(
                        "grant {} has an invalid root: {error}",
                        record.id
                    ))
                })?;
            entries.push(Entry {
                id: GrantId(uuid.as_uuid().as_u128() as u64),
                audit_id: record.id,
                grant: ScopedGrant::new(
                    selector,
                    ApprovalScope::Session,
                    record.budget,
                    record.snapshot_generation,
                ),
                lifetime: None,
                call: None,
                roots,
                project: binding.project,
                binding: Some(binding),
                budget_dirty: false,
            });
        }
        let mut state = self.state();
        state.loaded.insert(session);
        state.grants.entry(session).or_default().extend(entries);
        Ok(())
    }

    pub(super) fn begin_step(self: &Arc<Self>, session: SessionId) -> GrantLifetime {
        let lifetime = self.lifetime(session);
        let mut state = self.state();
        state.steps.insert(session, lifetime.weak());
        if let Some(grants) = state.grants.get_mut(&session) {
            grants.retain(Entry::active);
        }
        lifetime
    }

    pub(super) fn prepare_issue(
        &self,
        session: SessionId,
        grant: ScopedGrant,
        call: Option<ToolCallId>,
        turn: Weak<()>,
        roots: Vec<PathBuf>,
        project: Option<ProjectId>,
    ) -> Option<Entry> {
        let state = self.state();
        let lifetime = match grant.scope {
            ApprovalScope::Call if call.is_none() => return None,
            ApprovalScope::Call | ApprovalScope::Step => Some(state.steps.get(&session)?.clone()),
            ApprovalScope::Turn => Some(turn),
            ApprovalScope::Session => None,
        };
        let audit_id = PermissionRequestId::new();
        // Preserve the numeric v2 RPC ID while the log uses the full UUID.
        let id = GrantId(audit_id.as_uuid().as_u128() as u64);
        let binding = if grant.scope == ApprovalScope::Session {
            Some(PermissionGrantBinding {
                selector: serde_json::to_value(grant.selector()).unwrap_or_else(|error| {
                    unreachable!("approval selector must serialize: {error}")
                }),
                roots: roots
                    .iter()
                    .map(|root| {
                        serde_json::to_value(root.as_os_str()).unwrap_or_else(|error| {
                            unreachable!("OS string must serialize: {error}")
                        })
                    })
                    .collect(),
                project,
            })
        } else {
            None
        };
        let entry = Entry {
            id,
            audit_id: audit_id.to_string(),
            binding,
            budget_dirty: false,
            grant,
            lifetime,
            call,
            roots,
            project,
        };
        entry.active().then_some(entry)
    }

    pub(super) fn commit_issue(&self, session: SessionId, entry: Entry) {
        let mut state = self.state();
        let grants = state.grants.entry(session).or_default();
        self.publish(session, &entry, SessionGrantChangeKind::Created);
        grants.push(entry);
    }

    #[cfg(test)]
    fn issue(
        &self,
        session: SessionId,
        grant: ScopedGrant,
        call: Option<ToolCallId>,
        turn: Weak<()>,
        roots: Vec<PathBuf>,
        project: Option<ProjectId>,
    ) -> Option<GrantId> {
        let entry = self.prepare_issue(session, grant, call, turn, roots, project)?;
        let id = entry.id;
        self.commit_issue(session, entry);
        Some(id)
    }

    pub(super) fn audit_refs(
        &self,
        ids: impl Iterator<Item = GrantId>,
        session: SessionId,
        root: SessionId,
    ) -> Vec<PermissionGrantRef> {
        let mut ids = ids.peekable();
        if ids.peek().is_none() {
            return Vec::new();
        }
        let state = self.state();
        let owners = [Some(session), (root != session).then_some(root)];
        let mut refs: Vec<_> = ids
            .filter_map(|id| {
                owners.into_iter().flatten().find_map(|owner| {
                    let entry = state
                        .grants
                        .get(&owner)?
                        .iter()
                        .find(|entry| entry.id == id)?;
                    Some(PermissionGrantRef {
                        session: owner,
                        id: entry.audit_id.clone(),
                    })
                })
            })
            .collect();
        refs.sort_unstable();
        refs.dedup();
        refs
    }

    pub(super) fn revocation(
        &self,
        session: SessionId,
        id: GrantId,
        session_only: bool,
    ) -> Option<PermissionGrant> {
        Some(
            self.state()
                .grants
                .get(&session)?
                .iter()
                .find(|entry| {
                    entry.id == id && (!session_only || entry.grant.scope == ApprovalScope::Session)
                })?
                .issued(),
        )
    }

    pub(super) fn charge_plan(
        &self,
        ids: &[GrantId],
        session: SessionId,
        root: SessionId,
    ) -> Option<Vec<hya_native_v3_wire::domain::Event>> {
        let state = self.state();
        let owners = [Some(session), (root != session).then_some(root)];
        let mut available = 0;
        let mut events = Vec::new();
        for owner in owners.into_iter().flatten() {
            for entry in state.grants.get(&owner).into_iter().flatten() {
                if !entry.active() || !ids.contains(&entry.id) {
                    continue;
                }
                available += 1;
                if entry.grant.remaining_budget == Some(1)
                    || entry.grant.scope == ApprovalScope::Call
                {
                    events.push(hya_native_v3_wire::domain::Event::PermissionGrantRevoked {
                        session: owner,
                        grant: entry.audit(Some(0)),
                        reason:
                            hya_native_v3_wire::domain::permission::PermissionRevocation::Exhausted,
                    });
                }
            }
        }
        (available == ids.len()).then_some(events)
    }

    pub(super) fn has_pending_budget(&self, session: SessionId) -> bool {
        self.state().pending_budget.contains_key(&session)
    }

    pub(super) fn budget_checkpoint(
        &self,
        session: SessionId,
    ) -> (SessionId, Vec<hya_native_v3_wire::domain::Event>) {
        let state = self.state();
        let root = state
            .pending_budget
            .get(&session)
            .copied()
            .unwrap_or(session);
        let owners = [Some(session), (session != root).then_some(root)];
        let events = owners
            .into_iter()
            .flatten()
            .flat_map(|owner| {
                state
                    .grants
                    .get(&owner)
                    .into_iter()
                    .flatten()
                    .filter_map(move |entry| {
                        let budget = entry
                            .grant
                            .remaining_budget
                            .filter(|_| entry.budget_dirty)?;
                        Some(
                            hya_native_v3_wire::domain::Event::PermissionGrantBudgetChanged {
                                session: owner,
                                id: entry.audit_id.clone(),
                                budget,
                            },
                        )
                    })
            })
            .collect();
        (root, events)
    }

    pub(super) fn finish_budget_checkpoint(&self, session: SessionId, root: SessionId) {
        let mut state = self.state();
        state.pending_budget.remove(&session);
        for owner in [Some(session), (session != root).then_some(root)]
            .into_iter()
            .flatten()
        {
            if let Some(entries) = state.grants.get_mut(&owner) {
                for entry in entries {
                    entry.budget_dirty = false;
                }
            }
        }
    }

    pub(super) fn has_step_grant(&self, session: SessionId) -> bool {
        self.state()
            .grants
            .get(&session)
            .into_iter()
            .flatten()
            .any(|entry| {
                entry.active()
                    && matches!(entry.grant.scope, ApprovalScope::Step | ApprovalScope::Call)
            })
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
        let mut partial = false;
        for owner in owners.into_iter().flatten() {
            if let Some(grants) = state.grants.get_mut(&owner) {
                grants.retain_mut(|entry| {
                    if ids.contains(&entry.id) {
                        if let Some(budget) = &mut entry.grant.remaining_budget {
                            *budget -= 1;
                            if *budget == 0 {
                                self.publish(owner, entry, SessionGrantChangeKind::Exhausted);
                            } else {
                                self.publish(owner, entry, SessionGrantChangeKind::Updated);
                                if entry.grant.scope != ApprovalScope::Call {
                                    entry.budget_dirty = true;
                                    partial = true;
                                }
                            }
                        }
                        if entry.grant.scope == ApprovalScope::Call {
                            return false;
                        }
                    }
                    entry.active()
                });
            }
        }
        if partial {
            state.pending_budget.insert(session, root);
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
            state.loaded.remove(session);
            state.pending_budget.remove(session);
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

    use crate::tool::permission_batch::BatchInvocation;
    use crate::tool::{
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
                crate::tool::project_scope::resolve_path,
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
                crate::tool::Resource::Path(path.display().to_string()),
            );
            let (key, _) = decide(&workdir, &invocation, "read");
            assert_eq!(key.tool, "ExternalDir");
            key
        };
        let exact = key(outside.join("a"));
        let grant = ScopedGrant::new(exact.clone(), ApprovalScope::Turn, None, 1);
        assert_eq!(
            grant.match_mode,
            crate::tool::permission_batch::MatchMode::ExactDirectory
        );
        assert_eq!(grant.directory(), Some(outside.as_path()));
        assert!(grant.matches(&key(outside.join("b"))));
        assert!(!grant.matches(&key(outside.join("subdir/c"))));
    }
}
