//! Host-only snapshots behind the existing Native ABI v2 policy evaluator.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hya_native_v3_wire::domain::SessionId;
use smallvec::SmallVec;

use super::*;
use crate::tool::permission::{ExactSubject, PermissionPlane, PermissionRules, PolicyEvaluator};
use crate::tool::{
    ProjectScope,
    permission_batch::{BatchSnapshot, ResolvedSubject},
};

fn next_generation() -> u64 {
    static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
    NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
}

pub(super) type PolicyView = Arc<dyn Fn() -> (u64, PermissionPlane) + Send + Sync>;

/// All matching inputs for a session policy decision. Published by replacing
/// the Arc; a decision never reads mutable state.
pub struct CompiledPermissionSnapshot {
    pub generation: u64,
    pub session: SessionId,
    pub mode: PermissionModel,
    pub approver: Option<(String, String)>,
    pub bypass_ignores_deny: bool,
    pub trust: ProjectTrust,
    pub(super) policy: Arc<PermissionPolicy>,
    pub(super) canonicalize: Arc<Canonicalize>,
    pub(super) scope: Arc<ProjectScope>,
    external_dirs: Arc<[PathBuf]>,
    saved: Arc<SavedGrants>,
    resource_rules: Arc<PermissionRules>,
}

#[derive(Default)]
struct SavedGrants {
    exact: HashSet<ExactSubject>,
    global: PermissionRules,
    scoped: PermissionRules,
    selectors: [PermissionRules; 4],
}

impl SavedGrants {
    fn allows(&self, subject: &ResolvedSubject, matched: &mut impl FnMut(&str, &str)) -> bool {
        if subject
            .exact
            .as_ref()
            .is_some_and(|key| self.exact.contains(key))
        {
            matched(
                "saved",
                &format!(
                    "{}({})",
                    subject.action.as_str(),
                    subject.resource.pattern()
                ),
            );
            return true;
        }
        if let Some(rule) = self
            .global
            .matching_grant(&subject.action, &subject.resource)
            .or_else(|| {
                self.scoped
                    .matching_grant(&subject.action, &subject.resource)
            })
            .or_else(|| self.approved(subject))
        {
            report_resource_rule("saved", rule, matched);
            return true;
        }
        false
    }

    fn approved(&self, subject: &ResolvedSubject) -> Option<&crate::tool::Rule> {
        let (exact, normalized) = self.selectors.split_at(2);
        if let Some(rule) = exact
            .iter()
            .find_map(|rules| rules.matching_grant(&subject.action, &subject.resource))
        {
            return Some(rule);
        }
        if normalized.iter().all(|rules| rules.rules.is_empty()) {
            return None;
        }
        let selector = match subject.action {
            Action::Bash => subject
                .subjects
                .iter()
                .find_map(|subject| match &subject.target {
                    Target::Shell(shell) => Some(shell.group_prefix().map_or_else(
                        || ("bash_exact", shell.full.clone()),
                        |prefix| ("bash_simple", prefix),
                    )),
                    _ => None,
                }),
            Action::WebFetch => super::batch::web_origin(&subject.resource.pattern())
                .map(|origin| ("webfetch_origin", origin)),
            Action::WebSearch => Some((
                "websearch_exact",
                subject.resource.pattern().trim().to_owned(),
            )),
            _ => None,
        }?;
        let (action, pattern) = selector;
        normalized
            .iter()
            .flat_map(|rules| &rules.rules)
            .find(|rule| rule.action.as_str() == action && rule.resource_pattern == pattern)
    }
}

fn report_resource_rule(
    tier: &str,
    rule: &crate::tool::Rule,
    matched: &mut impl FnMut(&str, &str),
) {
    matched(
        tier,
        &format!("{}({})", rule.action.as_str(), rule.resource_pattern),
    );
}

impl ResolvedSubject {
    pub(super) fn resource(
        action: &Action,
        resource: &Resource,
        workdir: Option<&Path>,
        resolve: &mut PathResolver<'_>,
    ) -> Self {
        Self {
            subjects: vec![Subject::resolve(action.clone(), resource, workdir, resolve)],
            action: action.clone(),
            resource: resource.clone(),
            exact: crate::tool::permission::saved_subject(action, &resource.pattern()),
            read_only: matches!(action, Action::Read | Action::Grep | Action::Glob),
            file_edit: *action == Action::Edit || action.as_str() == "write",
            own_call: false,
            resource_check: true,
        }
    }

    pub(super) fn canonical_directory(resource: Resource, directory: &Path) -> Self {
        Self::resource(&Action::ExternalDirectory, &resource, None, &mut |_| {
            Ok(directory.to_path_buf())
        })
    }

    pub(super) fn invocation(
        invocation: &Invocation,
        workdir: Option<&Path>,
        resolve: &mut PathResolver<'_>,
    ) -> Self {
        let (action, resource) = invocation.permission();
        Self {
            subjects: resolved_invocation_subjects(invocation, workdir, resolve),
            read_only: matches!(action, Action::Read | Action::Grep | Action::Glob)
                || (action == Action::Tool && invocation.fallback == Mode::Allow),
            file_edit: invocation
                .operation()
                .is_some_and(|op| op == Action::Edit || op.as_str() == "write"),
            exact: Some(invocation.primary.clone()),
            action,
            resource,
            own_call: false,
            resource_check: false,
        }
    }
}

impl CompiledPermissionSnapshot {
    /// The three decision outcomes are represented by the existing Mode
    /// discriminants so the ABI plane can enforce them and dispatch asks.
    #[must_use]
    pub(crate) fn decide(&self, subject: &ResolvedSubject) -> Mode {
        self.decide_with_rules(subject, |_, _| {})
    }

    pub(super) fn decide_with_rules(
        &self,
        subject: &ResolvedSubject,
        mut matched: impl FnMut(&str, &str),
    ) -> Mode {
        if self.trust == ProjectTrust::None {
            return Mode::Deny;
        }
        let mode = self.mode;
        if let Some(decision) =
            self.policy
                .decision_with_rules(mode, &subject.subjects, &mut matched)
        {
            if self.grantable(subject, decision) {
                if let Some(rule) = self.saved.approved(subject) {
                    report_resource_rule("saved", rule, &mut matched);
                    return Mode::Allow;
                }
                if let Some(rule) = self.exact_toml_allow(subject) {
                    matched("allow", &rule.selector);
                    return Mode::Allow;
                }
            }
            return self.own_call(subject, decision);
        }
        let fallback = mode.fallback(subject.read_only, subject.file_edit);
        if fallback == Mode::Allow || self.saved.allows(subject, &mut matched) {
            return Mode::Allow;
        }
        if subject.resource_check
            && let Some(rule) = self
                .resource_rules
                .matching_grant(&subject.action, &subject.resource)
        {
            report_resource_rule("resource", rule, &mut matched);
            return Mode::Allow;
        }
        for candidate in &subject.subjects {
            if let Target::Directory {
                canonical: Some(path),
                ..
            } = &candidate.target
                && let Some(directory) = self.external_dirs.iter().find(|dir| path.starts_with(dir))
            {
                matched("additional_directory", &directory.to_string_lossy());
                return Mode::Allow;
            }
        }
        self.own_call(subject, fallback)
    }

    fn exact_toml_allow(&self, subject: &ResolvedSubject) -> Option<&ParsedRule> {
        // The configured permission control writes concrete Tool, Skill and
        // MCP grants to the ordinary TOML allow list so the CLI can revoke them.
        if !matches!(subject.action, Action::Tool | Action::Skill | Action::Mcp) {
            return None;
        }
        self.policy
            .allow
            .for_action(&subject.action)
            .iter()
            .find(|rule| {
                matches!(&rule.pattern, Pattern::Glob(glob) if glob.is_exact())
                    && subject
                        .subjects
                        .iter()
                        .any(|candidate| rule.matches_subject(candidate))
            })
    }

    pub(super) fn grantable(&self, subject: &ResolvedSubject, decision: Mode) -> bool {
        decision == Mode::Ask
            || (decision == Mode::Deny
                && self.mode == PermissionModel::DontAsk
                && self.trust != ProjectTrust::None
                && !self.policy.deny.matches(&subject.subjects))
    }

    pub(super) fn bridge_mode(
        &self,
        bridge: &ResolvedSubject,
        matched: impl FnMut(&str, &str),
    ) -> Mode {
        match self.decide_with_rules(bridge, matched) {
            Mode::Ask if self.policy.decision(self.mode, &bridge.subjects) != Some(Mode::Ask) => {
                Mode::Allow
            }
            mode => mode,
        }
    }

    fn own_call(&self, subject: &ResolvedSubject, decision: Mode) -> Mode {
        if decision == Mode::Ask
            && subject.own_call
            && matches!(subject.action, Action::Bash | Action::Tool)
        {
            Mode::Allow
        } else {
            decision
        }
    }
}

type EffectiveMode =
    dyn Fn(PermissionModel) -> (u64, PermissionModel, Option<(String, String)>) + Send + Sync;

struct Published {
    source: Arc<dyn PolicyEvaluator>,
    mode_revision: u64,
    snapshot: Arc<CompiledPermissionSnapshot>,
}

type BatchView = Arc<dyn Fn() -> (Arc<dyn BatchSnapshot>, PermissionPlane) + Send + Sync>;
type ScanView = Arc<dyn Fn() -> Arc<dyn BatchSnapshot> + Send + Sync>;

type Canonicalize = dyn Fn(&Path) -> Result<PathBuf, Unresolved> + Send + Sync;

struct SessionPolicy {
    session: SessionId,
    source: PermissionPlane,
    mode: Box<EffectiveMode>,
    state: Mutex<Option<Published>>,
    scope: Arc<ProjectScope>,
    attachments: Vec<PathBuf>,
    canonicalize: Arc<Canonicalize>,
}

impl SessionPolicy {
    fn snapshot(&self, scan: bool) -> Arc<CompiledPermissionSnapshot> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(source) = self.source.current_policy() else {
            unreachable!("compiled session has a configured policy");
        };
        let (mode_revision, mode, approver) = (self.mode)(source.default_mode());

        let current = state.as_ref();
        let saved = read_grants(&self.source, current.map(|current| &current.snapshot.saved));
        // Stable inputs let a scan reuse its compiled policy without resolving selectors.
        if scan
            && let Some(current) = current
            && Arc::ptr_eq(&current.source, &source)
            && current.mode_revision == mode_revision
            && Arc::ptr_eq(&current.snapshot.saved, &saved)
        {
            return current.snapshot.clone();
        }
        let policy = match state
            .as_ref()
            .filter(|current| Arc::ptr_eq(&current.source, &source))
        {
            Some(current) => Arc::clone(&current.snapshot.policy),
            None => {
                // The rules were validated when the session policy was configured.
                let compiled = source
                    .semantic_spec_json()
                    .and_then(|json| serde_json::from_slice(&json).ok())
                    .and_then(|spec| {
                        PermissionPolicy::compile_with_directories(
                            spec,
                            source.additional_directories().to_vec(),
                        )
                        .ok()
                    });
                let Some(compiled) = compiled else {
                    unreachable!("configured permission rules recompile");
                };
                Arc::new(compiled)
            }
        };
        let mut paths = HashMap::new();
        let mut resolve = |path: &Path| resolve_once(&mut paths, path, self.canonicalize.as_ref());
        let policy = refresh_selectors(&policy, &mut resolve).map_or(policy, Arc::new);
        let external_dirs: Arc<[PathBuf]> = policy
            .spec
            .additional_directories
            .iter()
            .chain(&self.attachments)
            .filter_map(|path| resolve(path).ok())
            .collect();
        if let Some(current) = current
            && Arc::ptr_eq(&current.source, &source)
            && current.mode_revision == mode_revision
            && Arc::ptr_eq(&current.snapshot.saved, &saved)
            && Arc::ptr_eq(&current.snapshot.policy, &policy)
            && current.snapshot.external_dirs == external_dirs
        {
            return Arc::clone(&current.snapshot);
        }
        let snapshot = Arc::new(CompiledPermissionSnapshot {
            generation: next_generation(),
            session: self.session,
            mode,
            approver,
            trust: policy.spec.project_trust.unwrap_or(ProjectTrust::All),
            bypass_ignores_deny: policy.spec.bypass_ignores_deny,
            policy,
            canonicalize: Arc::clone(&self.canonicalize),
            scope: Arc::clone(&self.scope),
            external_dirs,
            saved,
            resource_rules: Arc::clone(&self.source.snapshot),
        });
        *state = Some(Published {
            source,
            mode_revision,
            snapshot: Arc::clone(&snapshot),
        });
        snapshot
    }
}

pub(super) fn refresh_selectors(
    policy: &PermissionPolicy,
    resolve: &mut PathResolver<'_>,
) -> Option<PermissionPolicy> {
    let mut updated = None;
    for (index, tier) in [&policy.deny, &policy.ask, &policy.allow]
        .into_iter()
        .enumerate()
    {
        for (position, rule) in tier
            .for_action(&Action::ExternalDirectory)
            .iter()
            .enumerate()
        {
            let Pattern::Directory { raw, canonical, .. } = &rule.pattern else {
                continue;
            };
            let resolved = resolve(raw).ok();
            if *canonical != resolved {
                let next = updated.get_or_insert_with(|| (*policy).clone());
                let tier = &mut [&mut next.deny, &mut next.ask, &mut next.allow][index];
                let Some(Pattern::Directory { canonical, .. }) = tier
                    .0
                    .get_mut(&Action::ExternalDirectory)
                    .and_then(|rules| rules.get_mut(position))
                    .map(|rule| &mut rule.pattern)
                else {
                    unreachable!("cloned directory selector");
                };
                *canonical = resolved;
            }
        }
    }
    updated
}

fn read_grants(plane: &PermissionPlane, previous: Option<&Arc<SavedGrants>>) -> Arc<SavedGrants> {
    // The ABI grant writers perform short in-memory edits under these locks.
    // If an edit overlaps a read, omit the contended grants until the next view.
    let exact = plane.native_grants.try_lock();
    let global = plane.persistent.try_lock();
    let scoped = plane.scoped.try_lock();
    let scope = plane.grant_scope();
    let lookup =
        |scope: &crate::tool::GrantScope| scoped.as_ref().ok().and_then(|rules| rules.get(scope));
    let saved_project = |normalized| match scope.as_ref() {
        Some(crate::tool::GrantScope::Project(project)) => Some(
            crate::tool::permission_batch::saved_selector_scope(project, normalized),
        ),
        _ => None,
    };
    let selectors = [
        lookup(&crate::tool::permission_batch::saved_selector_scope(
            "global", false,
        )),
        saved_project(false).as_ref().and_then(lookup),
        lookup(&crate::tool::permission_batch::saved_selector_scope(
            "global", true,
        )),
        saved_project(true).as_ref().and_then(lookup),
    ];
    let scoped = scope.as_ref().and_then(lookup);
    let global = global.as_deref().ok();
    if let Some(previous) = previous
        && same_grants(previous, exact.as_deref().ok(), global, scoped, selectors)
    {
        return Arc::clone(previous);
    }
    Arc::new(SavedGrants {
        exact: exact.as_deref().ok().cloned().unwrap_or_default(),
        global: global.cloned().unwrap_or_default(),
        scoped: scoped.cloned().unwrap_or_default(),
        selectors: selectors.map(|rules| rules.cloned().unwrap_or_default()),
    })
}

impl CompiledPermissionSnapshot {
    fn resolve<R>(&self, apply: impl FnOnce(&mut PathResolver<'_>) -> R) -> R {
        let mut paths = HashMap::new();
        apply(&mut |path| resolve_once(&mut paths, path, self.canonicalize.as_ref()))
    }
}

fn same_grants(
    saved: &SavedGrants,
    exact: Option<&HashSet<ExactSubject>>,
    global: Option<&PermissionRules>,
    scoped: Option<&PermissionRules>,
    selectors: [Option<&PermissionRules>; 4],
) -> bool {
    fn same_rules(a: &PermissionRules, b: Option<&PermissionRules>) -> bool {
        let b = b.map_or(&[][..], |rules| rules.rules.as_slice());
        a.rules.len() == b.len()
            && a.rules.iter().zip(b).all(|(a, b)| {
                a.action == b.action && a.mode == b.mode && a.resource_pattern == b.resource_pattern
            })
    }
    exact.map_or(saved.exact.is_empty(), |exact| *exact == saved.exact)
        && same_rules(&saved.global, global)
        && same_rules(&saved.scoped, scoped)
        && saved
            .selectors
            .iter()
            .zip(selectors)
            .all(|(saved, current)| same_rules(saved, current))
}

impl PolicyEvaluator for CompiledPermissionSnapshot {
    fn default_mode(&self) -> PermissionModel {
        self.mode
    }

    fn invocation_decision(
        &self,
        _model: PermissionModel,
        invocation: &Invocation,
        workdir: Option<&Path>,
    ) -> InvocationDecision {
        let mut subject =
            self.resolve(|resolve| ResolvedSubject::invocation(invocation, workdir, resolve));
        if subject.file_edit
            && self.mode == PermissionModel::AcceptEdits
            && let (Some(workdir), Resource::Path(raw)) = (workdir, &subject.resource)
            && !raw.contains("://")
            && let Some(canonical) = subject.subjects.iter().find_map(|subject| {
                if let Target::Paths { canonical, .. } = &subject.target {
                    Some(canonical)
                } else {
                    None
                }
            })
        {
            let path = crate::tool::path::resolve_file(workdir, raw);
            subject.file_edit = self.scope.contains_resolved(&path, canonical.as_deref());
        }
        InvocationDecision {
            mode: self.decide(&subject),
            subject: invocation.primary.clone(),
        }
    }

    fn resource_rule(
        &self,
        _model: PermissionModel,
        action: &Action,
        resource: &Resource,
        workdir: Option<&Path>,
    ) -> Option<Mode> {
        let subject =
            self.resolve(|resolve| ResolvedSubject::resource(action, resource, workdir, resolve));
        Some(self.decide(&subject))
    }

    fn resource_fallback(
        &self,
        model: PermissionModel,
        action: &Action,
        _resource: &Resource,
    ) -> Mode {
        model.fallback(
            matches!(action, Action::Read | Action::Grep | Action::Glob),
            *action == Action::Edit || action.as_str() == "write",
        )
    }

    fn combined_resource(
        &self,
        _model: PermissionModel,
        action: &Action,
        resource: &Resource,
        invocation: Option<&Invocation>,
        workdir: Option<&Path>,
    ) -> Mode {
        let subject = self.resolve(|resolve| {
            let mut subject = ResolvedSubject::resource(action, resource, workdir, resolve);
            subject.resource_check = false;
            if let Some(invocation) = invocation {
                subject
                    .subjects
                    .extend(resolved_invocation_subjects(invocation, workdir, resolve));
                subject.read_only |=
                    matches!(action, Action::Custom(_)) && invocation.fallback == Mode::Allow;
            }
            subject
        });
        self.decide(&subject)
    }

    fn semantic_spec_json(&self) -> Option<Vec<u8>> {
        serde_json::to_vec(&self.policy.spec).ok()
    }

    fn additional_directories(&self) -> &[PathBuf] {
        &self.external_dirs
    }
}

impl PermissionPolicy {
    /// Resolve a policy path using the underlying Project containment resolver,
    /// including targets reached through dangling symlinks.
    #[must_use]
    pub fn resolve_subject_path(path: &Path) -> Option<PathBuf> {
        canonical_path(path)
    }
}

impl PermissionPlane {
    /// Capture resource checks once for a non-interactive filesystem scan.
    /// Engine callers use the compiled session snapshot when available.
    #[doc(hidden)]
    pub async fn grep_resource_check(&self) -> impl Fn(&Resource) -> Mode + Send + Sync + 'static {
        let plane = self.clone();
        let policy = self.current_policy();
        let grants = if policy.is_none() {
            let global = self.persistent.lock().await.clone();
            let scoped = match self.grant_scope() {
                Some(scope) => self.scoped.lock().await.get(&scope).cloned(),
                None => None,
            };
            Some((global, scoped))
        } else {
            None
        };
        move |resource| {
            if let Some(policy) = plane.current_policy().as_ref() {
                let action = Action::Grep;
                let model = plane.active_model(policy.as_ref());
                let workdir = plane.permission_workdir.as_deref();
                let mode = policy.resource_rule(model, &action, resource, workdir);
                let approved = plane.approved_resource.as_ref().is_some_and(
                    |(approved, approved_action, approved_resource)| {
                        std::ptr::addr_eq(Arc::as_ptr(approved), Arc::as_ptr(policy))
                            && *approved_action == action
                            && (approved_resource == resource
                                || match (approved_resource, resource, workdir) {
                                    (Resource::Path(a), Resource::Path(b), Some(workdir)) => {
                                        crate::tool::path::resolve_file(workdir, a)
                                            == crate::tool::path::resolve_file(workdir, b)
                                    }
                                    _ => false,
                                })
                    },
                );
                return match mode {
                    Some(Mode::Ask) if approved => Mode::Allow,
                    Some(mode) => mode,
                    None if approved || plane.snapshot.grants(action.clone(), resource) => {
                        Mode::Allow
                    }
                    None => policy.resource_fallback(model, &action, resource),
                };
            }
            let model = plane.invocation_policy.as_ref().map(|policy| policy.model);
            if model == Some(PermissionModel::Danger) {
                return Mode::Allow;
            }
            match plane.snapshot.evaluate(Action::Grep, resource) {
                Mode::Ask
                    if model == Some(PermissionModel::Allow)
                        || plane.call_grant
                        || grants.as_ref().is_some_and(|(global, scoped)| {
                            global.grants(Action::Grep, resource)
                                || scoped
                                    .as_ref()
                                    .is_some_and(|rules| rules.grants(Action::Grep, resource))
                        }) =>
                {
                    Mode::Allow
                }
                mode => mode,
            }
        }
    }

    /// Bind the configured policy to one session and its live mode. The returned
    /// generation accessor runs the same publication check as authorization.
    #[must_use]
    pub fn compile_batch_with_scan(
        &self,
        roots: &[PathBuf],
        attachments: &[PathBuf],
        mode: impl Fn(PermissionModel) -> (u64, PermissionModel, Option<(String, String)>)
        + Send
        + Sync
        + 'static,
        canonicalize: impl Fn(&Path) -> Result<PathBuf, Unresolved> + Send + Sync + 'static,
    ) -> (BatchView, ScanView) {
        let (Some(session), Some(workdir)) = (self.session, self.permission_workdir.as_deref())
        else {
            unreachable!("session permission planes carry a session id and workdir");
        };
        let policy = Arc::new(SessionPolicy {
            session,
            source: self.clone(),
            mode: Box::new(mode),
            state: Mutex::default(),
            scope: Arc::new(ProjectScope::new(workdir, roots)),
            attachments: attachments.to_vec(),
            canonicalize: Arc::new(canonicalize),
        });
        let scan = {
            let policy = policy.clone();
            Arc::new(move || -> Arc<dyn BatchSnapshot> { policy.snapshot(true) })
        };
        let batch = Arc::new(move || -> (Arc<dyn BatchSnapshot>, PermissionPlane) {
            let snapshot = policy.snapshot(false);
            debug_assert_eq!(Some(snapshot.session), policy.source.session);
            debug_assert_eq!(
                snapshot.bypass_ignores_deny,
                snapshot.policy.spec.bypass_ignores_deny
            );
            debug_assert_eq!(snapshot.scope.roots(), policy.scope.roots());
            let _ = &snapshot.approver;
            (
                snapshot.clone(),
                policy.source.with_policy_evaluator(snapshot),
            )
        });
        (batch, scan)
    }

    /// Bind the configured policy to one session and its live mode. The returned
    /// generation accessor runs the same publication check as authorization.
    #[must_use]
    pub fn compile_batch_for_session(
        &self,
        roots: &[PathBuf],
        attachments: &[PathBuf],
        mode: impl Fn(PermissionModel) -> (u64, PermissionModel, Option<(String, String)>)
        + Send
        + Sync
        + 'static,
        canonicalize: impl Fn(&Path) -> Result<PathBuf, Unresolved> + Send + Sync + 'static,
    ) -> BatchView {
        self.compile_batch_with_scan(roots, attachments, mode, canonicalize)
            .0
    }

    /// Bind a session policy and return its live generation and permission plane.
    #[must_use]
    pub fn compile_for_session(
        &self,
        roots: &[PathBuf],
        attachments: &[PathBuf],
        mode: impl Fn(PermissionModel) -> (u64, PermissionModel, Option<(String, String)>)
        + Send
        + Sync
        + 'static,
        canonicalize: impl Fn(&Path) -> Option<PathBuf> + Send + Sync + 'static,
    ) -> PolicyView {
        let view = self.compile_batch_for_session(roots, attachments, mode, move |path| {
            canonicalize(path).ok_or(Unresolved::Other)
        });
        Arc::new(move || {
            let (snapshot, plane) = view();
            (snapshot.generation(), plane)
        })
    }

    /// Track legacy grant mutations while preserving the legacy invocation and ask ABI.
    #[doc(hidden)]
    pub fn track_legacy_grants(
        &self,
        inputs: impl Fn() -> (u64, Vec<PathBuf>, Self) + Send + Sync + 'static,
    ) -> PolicyView {
        let source = self.clone();
        let state = Mutex::new(None);
        Arc::new(move || {
            let mut state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (revision, dirs, plane) = inputs();
            let saved = read_grants(&source, state.as_ref().map(|(_, _, _, saved)| saved));
            if let Some((old, old_dirs, generation, grants)) = &*state
                && *old == revision
                && *old_dirs == dirs
                && Arc::ptr_eq(grants, &saved)
            {
                return (*generation, plane);
            }
            let generation = next_generation();
            *state = Some((revision, dirs, generation, saved));
            (generation, plane)
        })
    }

    /// Bind an invocation approval to its generation for resource checks made
    /// by native tools. The fixed ABI's approval shortcut cannot distinguish a
    /// live forwarding evaluator's generations, so consume its approval here.
    #[doc(hidden)]
    #[must_use]
    pub fn follow_session_approval(mut self, generation: u64, current: PolicyView) -> Self {
        let resources = self
            .approved_resource
            .take()
            .into_iter()
            .map(|(_, action, resource)| (action, resource))
            .collect();
        self.follow_session_checks(generation, current, resources)
    }

    pub(super) fn follow_session_checks(
        mut self,
        generation: u64,
        current: PolicyView,
        resources: SmallVec<[(Action, Resource); 2]>,
    ) -> Self {
        self.policy = Some(Arc::new(std::sync::RwLock::new(Arc::new(LiveApproval {
            current,
            generation,
            resources,
            legacy_call_grant: self.call_grant && self.policy.is_none(),
        }))));
        self
    }
}

struct LiveApproval {
    current: PolicyView,
    generation: u64,
    resources: SmallVec<[(Action, Resource); 2]>,
    legacy_call_grant: bool,
}

impl PolicyEvaluator for LiveApproval {
    fn default_mode(&self) -> PermissionModel {
        (self.current)().1.invocation_model().unwrap_or_default()
    }

    fn invocation_decision(
        &self,
        _: PermissionModel,
        invocation: &Invocation,
        _workdir: Option<&Path>,
    ) -> InvocationDecision {
        (self.current)().1.evaluate_invocation(invocation)
    }

    fn resource_rule(
        &self,
        _: PermissionModel,
        action: &Action,
        resource: &Resource,
        workdir: Option<&Path>,
    ) -> Option<Mode> {
        let (generation, plane) = (self.current)();
        let Some(policy) = plane.current_policy() else {
            let model = plane.invocation_model();
            if model == Some(PermissionModel::Danger) {
                return Some(Mode::Allow);
            }
            let rule = plane.snapshot.evaluate(action.clone(), resource);
            if rule != Mode::Ask {
                return Some(rule);
            }
            let grants = read_grants(&plane, None);
            let allowed = model == Some(PermissionModel::Allow)
                || (generation == self.generation
                    && self.legacy_call_grant
                    && *action != Action::ExternalDirectory)
                || grants.global.grants(action.clone(), resource)
                || grants.scoped.grants(action.clone(), resource);
            return Some(if allowed { Mode::Allow } else { Mode::Ask });
        };
        let mode = plane.active_model(policy.as_ref());
        let result = policy.resource_rule(mode, action, resource, workdir);
        if result == Some(Mode::Ask)
            && self.generation == generation
            && self.resources.iter().any(|(approved_action, approved)| {
                approved_action == action
                    && (approved == resource
                        || match (approved, resource, workdir) {
                            (Resource::Path(a), Resource::Path(b), Some(workdir)) => {
                                crate::tool::path::resolve_file(workdir, a)
                                    == crate::tool::path::resolve_file(workdir, b)
                            }
                            _ => false,
                        })
            })
        {
            return Some(Mode::Allow);
        }
        result
    }

    fn resource_fallback(&self, _: PermissionModel, action: &Action, resource: &Resource) -> Mode {
        let (_, plane) = (self.current)();
        plane.current_policy().map_or(Mode::Ask, |policy| {
            policy.resource_fallback(plane.active_model(policy.as_ref()), action, resource)
        })
    }

    fn combined_resource(
        &self,
        _: PermissionModel,
        action: &Action,
        resource: &Resource,
        invocation: Option<&Invocation>,
        workdir: Option<&Path>,
    ) -> Mode {
        let (_, plane) = (self.current)();
        if let Some(policy) = plane.current_policy() {
            return policy.combined_resource(
                plane.active_model(policy.as_ref()),
                action,
                resource,
                invocation,
                workdir,
            );
        }
        if plane.invocation_model() == Some(PermissionModel::Danger) {
            return Mode::Allow;
        }
        let rule = plane.snapshot.evaluate(action.clone(), resource);
        if rule != Mode::Ask {
            return rule;
        }
        let grants = read_grants(&plane, None);
        if let Some(invocation) = invocation
            && plane.invocation_policy.is_some()
        {
            let decision = plane.evaluate_invocation(invocation);
            if decision.mode != Mode::Ask {
                return decision.mode;
            }
            if grants.exact.contains(&decision.subject) {
                return Mode::Allow;
            }
        }
        if plane.invocation_model() == Some(PermissionModel::Allow)
            || grants.global.grants(action.clone(), resource)
        {
            Mode::Allow
        } else {
            Mode::Deny
        }
    }

    fn semantic_spec_json(&self) -> Option<Vec<u8>> {
        (self.current)().1.current_policy()?.semantic_spec_json()
    }

    fn additional_directories(&self) -> &[PathBuf] {
        &[]
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::hint::black_box;
    use std::time::Instant;

    use super::*;
    use crate::tool::permission::{GrantScope, PermissionTarget, Rule};

    #[cfg(unix)]
    mod batch_tests {
        include!("batch_tests.rs");
    }

    fn snapshot(spec: PermissionRuleSpec, root: &Path) -> CompiledPermissionSnapshot {
        let policy = Arc::new(PermissionPolicy::compile(spec).unwrap());
        CompiledPermissionSnapshot {
            generation: 1,
            session: SessionId::new(),
            mode: policy.default_mode(),
            approver: None,
            bypass_ignores_deny: policy.spec.bypass_ignores_deny,
            trust: ProjectTrust::All,
            policy,
            canonicalize: Arc::new(resolve_path),
            scope: Arc::new(ProjectScope::new(root, &[])),
            external_dirs: Arc::from([]),
            saved: Arc::default(),
            resource_rules: Arc::default(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn decide_uses_resolved_paths_and_keeps_symlink_boundaries() {
        use std::os::unix::fs::symlink;
        let temp = std::env::temp_dir().join(format!("hya-compiled-policy-{}", SessionId::new()));
        let root = temp.join("repo");
        let ssh = temp.join(".ssh");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir(&ssh).unwrap();
        std::fs::write(ssh.join("id_rsa"), "").unwrap();
        std::fs::write(root.join(".env"), "").unwrap();
        symlink("../.ssh/id_rsa", root.join("safe.txt")).unwrap();
        symlink("../missing/key", root.join("dangling")).unwrap();
        symlink(".env", root.join("cfg")).unwrap();

        let snapshot = snapshot(
            PermissionRuleSpec {
                deny: vec!["Read(.env)".into()],
                ..PermissionRuleSpec::default()
            },
            &root,
        );
        let scope = &snapshot.scope;
        let mut paths = HashMap::new();
        let resolved =
            |action,
             resource: &Resource,
             paths: &mut HashMap<OsString, Result<PathBuf, Unresolved>>| {
                ResolvedSubject::resource(&action, resource, Some(&root), &mut |path| {
                    resolve_once(paths, path, &resolve_path)
                })
            };
        let cfg = resolved(Action::Read, &Resource::Path("cfg".into()), &mut paths);
        let mut external = Vec::new();
        for (path, directory) in [("safe.txt", &ssh), ("dangling", &temp.join("missing"))] {
            assert!(!scope.contains(Path::new(path)));
            let pattern = scope.outside_dir_pattern(Path::new(path));
            assert_eq!(pattern, directory.join("*").to_string_lossy());
            external.push(resolved(
                Action::ExternalDirectory,
                &Resource::Path(pattern),
                &mut paths,
            ));
        }

        let before = crate::tool::project_scope::filesystem_ops();
        assert!(before > 0);
        assert_eq!(snapshot.decide(&cfg), Mode::Deny);
        for external in &external {
            assert_eq!(snapshot.decide(external), Mode::Ask);
        }
        assert_eq!(crate::tool::project_scope::filesystem_ops(), before);
        std::fs::remove_dir_all(&temp).unwrap();
    }

    #[tokio::test]
    async fn live_rule_and_grant_mutations_apply_to_late_checks() {
        let (base, mut requests) = PermissionPlane::new(PermissionRules::default());
        let base =
            base.with_policy(PermissionPolicy::compile(PermissionRuleSpec::default()).unwrap());
        let source = base
            .clone()
            .for_session(SessionId::new())
            .with_permission_workdir(PathBuf::from("/"));
        let scope = GrantScope::Project("project".into());
        let current = source.with_grant_scope(scope.clone()).compile_for_session(
            &[],
            &[],
            |model| (0, model, None),
            canonical_path,
        );
        let outside = Resource::Path("/outside/*".into());
        let (first, _) = current();
        base.grant_scoped(scope.clone(), Action::ExternalDirectory, &outside.pattern())
            .await;
        let (granted, plane) = current();
        assert!(granted > first);
        assert!(
            plane
                .is_resource_allowed(Action::ExternalDirectory, &outside)
                .await
        );
        assert!(
            !plane
                .is_resource_allowed(
                    Action::ExternalDirectory,
                    &Resource::Path("/outside/child/*".into())
                )
                .await
        );

        base.replace_policy(
            PermissionPolicy::compile(PermissionRuleSpec {
                deny: vec!["ExternalDir(/outside)".into()],
                ..PermissionRuleSpec::default()
            })
            .unwrap(),
        );
        let (generation, plane) = current();
        assert!(generation > granted);
        assert!(
            plane
                .assert(Action::ExternalDirectory, outside.clone())
                .await
                .is_err()
        );
        assert!(requests.try_recv().is_err());

        base.revoke_scoped(&scope, Action::ExternalDirectory, &outside.pattern())
            .await;
        base.replace_policy(PermissionPolicy::compile(PermissionRuleSpec::default()).unwrap());
        assert!(
            !current()
                .1
                .is_resource_allowed(Action::ExternalDirectory, &outside)
                .await
        );
    }

    #[tokio::test]
    async fn late_assertion_cannot_reuse_same_resource_approval_after_revocation() {
        let (base, mut asks) = PermissionPlane::new(PermissionRules::default());
        let base =
            base.with_policy(PermissionPolicy::compile(PermissionRuleSpec::default()).unwrap());
        let current = base
            .for_session(SessionId::new())
            .with_permission_workdir("/".into())
            .compile_for_session(&[], &[], |mode| (0, mode, None), canonical_path);
        let command = "git status";
        let invocation = Invocation::command("bash", command);
        let resource = Resource::Command(command.into());
        base.grant_saved(Action::Bash, command).await;
        let (generation, plane) = current();
        let approval = plane
            .authorize(&invocation)
            .await
            .unwrap()
            .follow_session_approval(generation, current.clone());
        assert!(approval.is_resource_allowed(Action::Bash, &resource).await);
        base.revoke_saved(Action::Bash, command).await;
        let (revoked, fresh) = current();
        assert!(revoked > generation);
        assert!(!Arc::ptr_eq(
            &plane.current_policy().unwrap(),
            &fresh.current_policy().unwrap()
        ));
        assert!(!approval.is_resource_allowed(Action::Bash, &resource).await);
        let (result, ()) = tokio::join!(approval.assert(Action::Bash, resource), async {
            let ask = asks.recv().await.unwrap();
            ask.reply
                .send(crate::tool::permission::Decision::Reject { feedback: None })
                .unwrap();
        });
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn directory_selectors_and_attachments_follow_retargeted_symlinks() {
        let root = std::env::temp_dir().join(format!("hya-policy-retarget-{}", SessionId::new()));
        let a = root.join("a");
        let b = root.join("b");
        let allow = root.join("allow");
        let deny = root.join("deny");
        let attachment = root.join("attachment");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let root = root.canonicalize().unwrap();
        let a = root.join("a");
        let b = root.join("b");
        for link in [&allow, &deny, &attachment] {
            std::os::unix::fs::symlink(&a, link).unwrap();
        }
        for (ask, deny_rules, allow_rules, attachments) in [
            (
                false,
                vec![format!("ExternalDir({})", deny.display())],
                vec![],
                vec![],
            ),
            (
                true,
                vec![],
                vec![format!("ExternalDir({})", allow.display())],
                vec![],
            ),
            (true, vec![], vec![], vec![attachment.clone()]),
        ] {
            let (base, _) = PermissionPlane::new(PermissionRules::default());
            let current = base
                .with_policy(
                    PermissionPolicy::compile(PermissionRuleSpec {
                        default_mode: if ask {
                            PermissionModel::Default
                        } else {
                            PermissionModel::Allow
                        },
                        deny: deny_rules,
                        allow: allow_rules,
                        ..PermissionRuleSpec::default()
                    })
                    .unwrap(),
                )
                .for_session(SessionId::new())
                .with_permission_workdir(root.clone())
                .compile_for_session(&[], &attachments, |mode| (0, mode, None), canonical_path);
            let (generation, before) = current();
            let resource =
                |path: &Path| Resource::Path(path.join("*").to_string_lossy().into_owned());
            assert_eq!(
                before
                    .is_resource_allowed(Action::ExternalDirectory, &resource(&a))
                    .await,
                ask
            );
            assert_ne!(
                before
                    .is_resource_allowed(Action::ExternalDirectory, &resource(&b))
                    .await,
                ask
            );
            let link = if !ask {
                &deny
            } else if attachments.is_empty() {
                &allow
            } else {
                &attachment
            };
            std::fs::remove_file(link).unwrap();
            std::os::unix::fs::symlink(&b, link).unwrap();
            let (new, after) = current();
            assert!(new > generation);
            assert_ne!(
                after
                    .is_resource_allowed(Action::ExternalDirectory, &resource(&a))
                    .await,
                ask
            );
            assert_eq!(
                after
                    .is_resource_allowed(Action::ExternalDirectory, &resource(&b))
                    .await,
                ask
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    #[ignore = "release-mode latency check"]
    fn snapshot_decide_p99() {
        let root = Path::new("/");
        let rules = |from, to| {
            (from..to)
                .map(|i| match i % 4 {
                    0 => format!("Read(module{i}/*)"),
                    1 => format!("Edit(module{i}/*)"),
                    2 => format!("Tool(tool_{i}*)"),
                    _ => format!("Bash(git subcommand_{i} *)"),
                })
                .collect()
        };
        let mut snapshot = snapshot(
            PermissionRuleSpec {
                deny: rules(0, 64),
                ask: rules(64, 128),
                allow: rules(128, 200),
                ..PermissionRuleSpec::default()
            },
            root,
        );
        let roots: Vec<_> = (0..4).map(|i| root.join(format!("root{i}"))).collect();
        snapshot.scope = Arc::new(ProjectScope::new(root, &roots));
        snapshot.external_dirs = (0..16).map(|i| root.join(format!("attached{i}"))).collect();
        snapshot.saved = Arc::new(SavedGrants {
            exact: (0..64)
                .map(|i| ExactSubject::new(PermissionTarget::Tool, format!("saved_{i}")))
                .collect(),
            global: PermissionRules::default(),
            scoped: PermissionRules::new(
                (0..32)
                    .map(|i| {
                        Rule::new(
                            Action::ExternalDirectory,
                            format!("/extern{i}/*"),
                            Mode::Allow,
                        )
                    })
                    .collect(),
            ),
            selectors: Default::default(),
        });
        let subjects = [
            ResolvedSubject::invocation(
                &Invocation::tool("read", Mode::Allow)
                    .with_resource(Action::Read, Resource::Path("src/file".into())),
                Some(root),
                &mut resolve_path,
            ),
            ResolvedSubject::invocation(
                &Invocation::tool("edit", Mode::Ask)
                    .with_resource(Action::Edit, Resource::Path("src/file".into())),
                Some(root),
                &mut resolve_path,
            ),
            ResolvedSubject::invocation(
                &Invocation::command("bash", "git status && git diff"),
                Some(root),
                &mut resolve_path,
            ),
            ResolvedSubject::resource(
                &Action::ExternalDirectory,
                &Resource::Path("/external/*".into()),
                Some(root),
                &mut resolve_path,
            ),
        ];
        let mut samples = vec![0; 20_000];
        for sample in 0..5 {
            for (i, elapsed) in samples.iter_mut().enumerate() {
                let subject = &subjects[i % subjects.len()];
                let start = Instant::now();
                black_box(black_box(&snapshot).decide(black_box(subject)));
                *elapsed = start.elapsed().as_nanos();
            }
            samples.sort_unstable();
            let p99 = samples[samples.len() * 99 / 100];
            println!("sample {sample}: {p99} ns p99");
            assert!(p99 < 2_000, "snapshot decision p99 was {p99} ns");
        }
    }
}
