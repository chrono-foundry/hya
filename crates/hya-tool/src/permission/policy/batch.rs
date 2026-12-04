//! Step-local permission inputs and approval groups. Keys are identities, not glob rules.

use smallvec::SmallVec;

use crate::project_scope::{direct_leaves, resolve_leaf};

use super::snapshot::CompiledPermissionSnapshot;
use super::*;
use crate::permission::{PermissionError, PermissionPlane};
use crate::{ToolPermission, permission_batch::*};

impl BatchSnapshot for CompiledPermissionSnapshot {
    fn generation(&self) -> u64 {
        self.generation
    }

    fn mode(&self) -> PermissionModel {
        self.mode
    }

    fn grep_path_mode(
        &self,
        path: &Path,
        canonical: Option<&Path>,
        workdir: &Path,
        canonical_workdir: Option<&Path>,
    ) -> Mode {
        let resource = Resource::Path(path.to_string_lossy().into_owned());
        let mut resolve = |candidate: &Path| {
            let resolved = if candidate == workdir {
                canonical_workdir
            } else {
                canonical
            };
            resolved.map(Path::to_path_buf).ok_or(Unresolved::Other)
        };
        let subject =
            ResolvedSubject::resource(&Action::Grep, &resource, Some(workdir), &mut resolve);
        self.decide(&subject)
    }

    fn external_directory_mode(&self, directory: &Path) -> Mode {
        self.decide(&ResolvedSubject::canonical_directory(
            Resource::Path(directory_pattern(directory)),
            directory,
        ))
    }

    fn denies_grep_subtree(&self, directory: &Path, workdir: &Path) -> bool {
        if self.mode == PermissionModel::Danger
            || (self.mode == PermissionModel::Bypass && self.bypass_ignores_deny)
        {
            return false;
        }
        self.policy
            .deny
            .for_action(&Action::Read)
            .iter()
            .chain(self.policy.deny.for_action(&Action::Grep))
            .any(|rule| {
                let Pattern::Glob(glob) = &rule.pattern else {
                    return false;
                };
                let Some(prefix) = glob.pattern.strip_suffix("/**") else {
                    return false;
                };
                if prefix.is_empty() || prefix.contains('*') {
                    return false;
                }
                // Compare the same textual spellings as the glob matcher.
                // Path::starts_with would normalize separators in the rule.
                let target = if glob.absolute {
                    directory
                } else if let Ok(relative) = directory.strip_prefix(workdir) {
                    relative
                } else {
                    return false;
                };
                let target = target.to_string_lossy();
                target == prefix
                    || target
                        .strip_prefix(prefix)
                        .is_some_and(|tail| tail.starts_with('/'))
            })
    }

    fn resolve_step(&self, calls: &[BatchInvocation<'_>], workdir: &Path) -> ResolvedStep {
        let mut paths =
            HashMap::<OsString, Result<PathBuf, Unresolved>>::with_capacity(calls.len());
        let direct = batched_leaves(calls, workdir);
        let mut resolve = |path: &Path| {
            if let Some(canonical) = paths.get(path.as_os_str()) {
                return canonical.clone();
            }
            let canonical = match (path.parent(), path.file_name()) {
                (Some(parent), Some(name))
                    if path.as_os_str().len()
                        == parent.as_os_str().len()
                            + name.len()
                            + usize::from(
                                !parent.as_os_str().as_encoded_bytes().ends_with(b"/"),
                            ) =>
                {
                    resolve_once(&mut paths, parent, &resolve_path)
                        .and_then(|canonical| {
                            if direct
                                .get(parent)
                                .is_some_and(|entries| entries.contains(name))
                            {
                                Ok(canonical.join(name))
                            } else {
                                resolve_leaf(path, &canonical, name).ok_or(Unresolved::Other)
                            }
                        })
                        .or_else(|_| resolve_path(path))
                }
                _ => resolve_path(path),
            };
            paths.insert(path.as_os_str().to_owned(), canonical.clone());
            canonical
        };
        ResolvedStep(
            calls
                .iter()
                .map(|call| {
                    if call.tool == "apply_patch"
                        && let Some(input) = call.input
                    {
                        let mut parts = crate::path::patch_input_paths(input).map(|path| {
                            let invocation = call
                                .invocation
                                .clone()
                                .with_resource(Action::Edit, Resource::Path(path.to_owned()));
                            self.resolve_call(call, &invocation, workdir, &mut resolve)
                        });
                        if let Some(mut first) = parts.next() {
                            first.additional.extend(parts);
                            return first;
                        }
                    }
                    self.resolve_call(call, call.invocation, workdir, &mut resolve)
                })
                .collect(),
        )
    }

    fn batch_decide(&self, step: ResolvedStep) -> BatchDecision {
        let mut result = BatchDecision {
            generation: self.generation,
            allowed: Vec::new(),
            denied: Vec::new(),
            needs_approval: Vec::new(),
            groups: Vec::new(),
        };
        let mut indices = HashMap::new();
        let count = step.0.len();
        for call in step.0 {
            let call_id = call.call;
            let effect = call.effect;
            let approval = self.decide_call(call);
            let keys: SmallVec<[ApprovalGroupKey; 2]> = approval
                .0
                .iter()
                .filter(|check| check.mode == Mode::Ask)
                .filter_map(|check| check.key.clone())
                .collect();
            if let Some(check) = approval.0.iter().find(|check| check.mode == Mode::Deny) {
                result.denied.push((
                    call_id,
                    PermissionError::Denied {
                        action: check.action.clone(),
                        resource: check.resource.clone(),
                        feedback: None,
                    },
                    approval,
                ));
            } else if keys.is_empty() {
                result.allowed.push((call_id, approval));
            } else {
                for (check, key) in approval.0.iter().filter(|c| c.mode == Mode::Ask).zip(&keys) {
                    let index = match indices.get(key) {
                        Some(index) => *index,
                        None => {
                            let index = result.groups.len();
                            indices.insert(key.clone(), index);
                            result.groups.push(ApprovalGroup {
                                key: key.clone(),
                                effect,
                                members: Vec::new(),
                                samples: Vec::new(),
                            });
                            index
                        }
                    };
                    let group = &mut result.groups[index];
                    if group.members.last() != Some(&call_id) {
                        group.members.push(call_id);
                    }
                    if group.samples.len() < 8
                        && !group.samples.iter().any(|(action, resource)| {
                            *action == check.action && *resource == check.resource
                        })
                    {
                        group
                            .samples
                            .push((check.action.clone(), check.resource.clone()));
                    }
                }
                if result.needs_approval.is_empty() {
                    result.needs_approval.reserve(count);
                }
                let mut keys = keys;
                if keys.len() > 1 {
                    let mut seen = std::collections::HashSet::new();
                    keys.retain(|key| seen.insert(key.clone()));
                }
                result.needs_approval.push(PendingApproval {
                    call: call_id,
                    groups: keys,
                    approval,
                });
            }
        }
        result
    }
}

// Amortize leaf probes for dense requests without walking large directories
// for a handful of paths. Unseen entries still use the containment resolver.
fn batched_leaves(
    calls: &[BatchInvocation<'_>],
    workdir: &Path,
) -> HashMap<PathBuf, std::collections::HashSet<OsString>> {
    const MIN_LEAVES: usize = 32;
    let mut directories = HashMap::<&Path, std::collections::HashSet<&std::ffi::OsStr>>::new();
    if calls.len() >= MIN_LEAVES {
        for call in calls {
            if let Some((action, Resource::Path(raw))) = &call.invocation.resource
                && is_file_action(action)
                && !raw.contains("://")
                && let path = Path::new(raw)
                && let (Some(parent), Some(name)) = (path.parent(), path.file_name())
            {
                directories.entry(parent).or_default().insert(name);
            }
        }
    }
    directories
        .into_iter()
        .filter_map(|(directory, names)| {
            (names.len() >= MIN_LEAVES).then(|| {
                let directory = workdir.join(directory);
                let leaves = direct_leaves(&directory, names.len() * 2);
                (directory, leaves)
            })
        })
        .collect()
}

impl CompiledPermissionSnapshot {
    fn resolve_call(
        &self,
        call: &BatchInvocation<'_>,
        invocation: &Invocation,
        workdir: &Path,
        resolve: &mut PathResolver<'_>,
    ) -> ResolvedCall {
        let mut primary = ResolvedSubject::invocation(invocation, Some(workdir), resolve);
        primary.own_call = call.own_call;
        let mut external = None;
        let mut resolved_path = None;

        let directory = match &primary.resource {
            Resource::Path(raw) if is_file_action(&primary.action) && !raw.contains("://") => {
                let Some(canonical) = primary.subjects.iter_mut().find_map(|subject| {
                    if let Target::Paths { canonical, .. } = &mut subject.target {
                        Some(std::mem::replace(canonical, Err(Unresolved::Other)))
                    } else {
                        None
                    }
                }) else {
                    unreachable!("file subject has resolved path candidates")
                };
                let lexical;
                let candidate = match &canonical {
                    Ok(path) => path,
                    Err(_) => {
                        lexical = crate::path::resolve_file(workdir, raw);
                        &lexical
                    }
                };
                let inside = self
                    .scope
                    .contains_resolved(candidate, canonical.as_deref());
                let parent = candidate.parent().unwrap_or(Path::new("/")).to_path_buf();
                resolved_path = canonical.ok();
                if !inside {
                    let resource = Resource::Path(directory_pattern(&parent));
                    primary.file_edit = false;
                    external = Some(Box::new(ResolvedSubject::canonical_directory(
                        resource, &parent,
                    )));
                }
                Some(parent)
            }
            _ => None,
        };

        let bridge = if primary.action == Action::Mcp
            && let Resource::Command(name) = &primary.resource
            && !name.starts_with("mcp__")
            && let Some((namespace, local)) = name.split_once("__mcp__")
            && let Some((server, tool)) = local.split_once("__")
        {
            // A bundle export has a public name and the bridge has its own
            // server-qualified capability. Both selectors can deny the call.
            let resource = Resource::Command(format!("mcp__{namespace}_{server}__{tool}"));
            Some(Box::new(ResolvedSubject::resource(
                &Action::Mcp,
                &resource,
                Some(workdir),
                resolve,
            )))
        } else {
            None
        };
        ResolvedCall {
            call: call.call,
            tool: (primary.action == Action::Tool).then(|| call.tool.to_owned()),
            effect: effect(call.tool, call.permission),
            primary,
            external,
            bridge,
            directory,
            resolved_path,
            additional: Vec::new(),
        }
    }

    fn decide_call(&self, mut call: ResolvedCall) -> CallApproval {
        let additional = std::mem::take(&mut call.additional);
        let mut checks = SmallVec::new();
        for call in std::iter::once(call).chain(additional) {
            let mut rules = SmallVec::new();
            let mode = self.decide_with_rules(&call.primary, |tier, selector| {
                rules.push((tier.to_owned(), std::sync::Arc::from(selector)));
            });
            let key = self.grantable(&call.primary, mode).then(|| {
                group_key(
                    call.tool.as_deref().unwrap_or_default(),
                    &call.primary,
                    call.directory.clone(),
                    call.effect,
                )
            });
            let canonical_directory = call.resolved_path.as_ref().and(call.directory.as_ref());
            checks.push(Check {
                action: call.primary.action,
                resource: call.primary.resource,
                mode,
                resolved_path: call.resolved_path,
                key,
                grant: None,
                rules,
                remember: None,
            });
            if let Some(external) = call.external {
                let mut rules = SmallVec::new();
                let mode = self.decide_with_rules(&external, |tier, selector| {
                    rules.push((tier.to_owned(), std::sync::Arc::from(selector)));
                });
                let key = self.grantable(&external, mode).then(|| {
                    let mut key = ApprovalGroupKey::new(
                        "ExternalDir",
                        grant_directory(&external.resource.pattern()).to_owned(),
                        call.effect,
                    );
                    key.directory = canonical_directory.map(|path| path.as_os_str().to_owned());
                    key
                });
                checks.push(Check {
                    action: external.action,
                    resource: external.resource,
                    mode,
                    resolved_path: call.directory,
                    key,
                    grant: None,
                    rules,
                    remember: None,
                });
            }
            if let Some(bridge) = call.bridge {
                let mut rules = SmallVec::new();
                let mode = self.bridge_mode(&bridge, |tier, selector| {
                    rules.push((tier.to_owned(), std::sync::Arc::from(selector)));
                });
                let key = self
                    .grantable(&bridge, mode)
                    .then(|| group_key("", &bridge, None, call.effect));
                checks.push(Check {
                    action: bridge.action,
                    resource: bridge.resource,
                    mode,
                    resolved_path: None,
                    key,
                    grant: None,
                    rules,
                    remember: None,
                });
            }
        }
        CallApproval(checks)
    }
}

impl CallApproval {
    /// Apply scoped grants only to checks that can be satisfied by approval.
    pub fn apply_grants(
        &mut self,
        grant_for: impl Fn(&ApprovalGroupKey, Option<&Path>) -> Option<GrantId>,
    ) {
        for check in &mut self.0 {
            if let Some(key) = &check.key
                && let Some(id) = grant_for(key, check.resolved_path.as_deref())
            {
                check.mode = Mode::Allow;
                check.grant = Some(id);
            }
        }
    }

    /// Whether any capability check rejects the invocation.
    pub fn is_denied(&self) -> bool {
        self.0.iter().any(|check| check.mode == Mode::Deny)
    }

    /// Selectors matched by the current decision, qualified by policy tier.
    pub fn rule_ids(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        self.0.iter().flat_map(|check| {
            check
                .rules
                .iter()
                .map(|(tier, selector)| (tier.as_str(), selector.as_ref()))
        })
    }

    /// Grant ids selected for execution-start charging.
    pub fn grants(&self) -> impl Iterator<Item = GrantId> + '_ {
        self.0.iter().filter_map(|check| check.grant)
    }

    /// Resolve hook answers and construct every outstanding ask before waiting
    /// on any answer. A denied call contributes no asks.
    pub async fn park(
        &self,
        plane: &PermissionPlane,
    ) -> Result<(Vec<GroupedAsk>, ParkedApproval, CallConsent), PermissionError> {
        self.park_with_consent(plane, CallConsent::default()).await
    }

    /// Prepare a fresh prompt for checks that prior replies no longer cover.
    pub async fn park_with_consent(
        &self,
        plane: &PermissionPlane,
        mut consent: CallConsent,
    ) -> Result<(Vec<GroupedAsk>, ParkedApproval, CallConsent), PermissionError> {
        use crate::{AskRequest, RememberScope};
        if self.0.iter().any(|check| check.mode == Mode::Deny) {
            return Ok((Vec::new(), ParkedApproval(Vec::new()), consent));
        }
        let mut asks: Vec<GroupedAsk> = Vec::new();
        let mut waiting: Vec<PendingCheckReply> = Vec::new();
        for check in self.0.iter().filter(|check| check.mode == Mode::Ask) {
            if consent.covers(check) {
                continue;
            }
            let Some(key) = check.key.as_ref() else {
                unreachable!("ask checks are compiled with a grouping identity");
            };
            if let Some(interceptor) = &plane.interceptor
                && let Some(decision) = interceptor
                    .intercept(plane.session, check.action.clone(), &check.resource)
                    .await
            {
                if decision == crate::Decision::AllowAlways
                    && let Some(remember) = &check.remember
                {
                    plane
                        .apply_decision(
                            check.action.clone(),
                            check.resource.clone(),
                            remember.clone(),
                            decision.clone(),
                        )
                        .await?;
                }
                let decision = match decision {
                    crate::Decision::AllowAlways => crate::Decision::AllowOnce,
                    other => other,
                };
                accept(check, decision, &mut consent)?;
                continue;
            }
            if let Some(index) = asks.iter().position(|ask| ask.key == *key) {
                waiting[index].checks.push(check.clone());
                continue;
            }
            let (reply, receiver) = tokio::sync::oneshot::channel();
            let direct = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            asks.push(GroupedAsk {
                key: key.clone(),
                direct: direct.clone(),
                request: AskRequest {
                    id: hya_native_v3_wire::domain::PermissionRequestId::new(),
                    session: plane.session,
                    message_id: plane.message_id,
                    call_id: plane.call_id,
                    action: check.action.clone(),
                    resource: check.resource.clone(),
                    remember: check
                        .remember
                        .clone()
                        .unwrap_or_else(|| RememberScope::Scoped {
                            pattern: check.resource.pattern(),
                            scope: plane.grant_scope(),
                        }),
                    reply,
                },
            });
            waiting.push(PendingCheckReply {
                checks: vec![check.clone()],
                reply: receiver,
                direct,
            });
        }
        Ok((asks, ParkedApproval(waiting), consent))
    }

    /// Canonical file targets used to preserve same-path write order.
    pub fn file_targets(&self) -> impl Iterator<Item = &Path> {
        self.0
            .iter()
            .filter(|check| is_file_action(&check.action))
            .filter_map(|check| check.resolved_path.as_deref())
    }

    /// Lexical and canonical paths whose watch revisions can invalidate this decision.
    pub fn watched_paths(&self, workdir: &Path) -> impl Iterator<Item = PathBuf> + '_ {
        let workdir = workdir.to_path_buf();
        self.0.iter().flat_map(move |check| {
            let lexical = match &check.resource {
                Resource::Path(path)
                    if check.action != Action::ExternalDirectory && !path.contains("://") =>
                {
                    Some(crate::path::resolve_file(&workdir, path))
                }
                _ => None,
            };
            let canonical = check
                .resolved_path
                .as_ref()
                .filter(|path| Some(path.as_path()) != lexical.as_deref())
                .cloned();
            lexical.into_iter().chain(canonical)
        })
    }

    /// Enforce through the first outstanding ask, leaving the checks available
    /// for reuse if policy and filesystem revisions still match after the reply.
    #[allow(clippy::too_many_arguments)]
    pub async fn authorize_next(
        &mut self,
        plane: PermissionPlane,
        invocation: &Invocation,
        model: PermissionModel,
        generation: u64,
        current: super::snapshot::PolicyView,
        consent: &mut CallConsent,
        parked: bool,
    ) -> Result<Option<PermissionPlane>, PermissionError> {
        if parked && let Some(check) = self.0.iter().find(|check| check.mode == Mode::Deny) {
            return Err(PermissionError::Denied {
                action: check.action.clone(),
                resource: check.resource.clone(),
                feedback: None,
            });
        }
        for check in &self.0 {
            let accepted = check.mode == Mode::Ask && consent.covers(check);
            if !accepted {
                if parked && check.mode == Mode::Ask {
                    return Err(PermissionError::Denied {
                        action: check.action.clone(),
                        resource: check.resource.clone(),
                        feedback: Some("The approval no longer covers this call. Submit the request again for review.".into()),
                    });
                }
                plane
                    .enforce_policy_decision(
                        model,
                        check.mode,
                        check.action.clone(),
                        check.resource.clone(),
                    )
                    .await?;
                if check.mode == Mode::Ask {
                    consent.0.push(check.clone());
                    return Ok(None);
                }
            }
        }
        let approved = std::mem::take(&mut self.0)
            .into_iter()
            .map(|check| (check.action, check.resource))
            .collect();
        let mut plane = plane.authorized();
        if plane.current_policy().is_some() {
            plane.invoked_operation = invocation.operation();
        }
        Ok(Some(
            plane.follow_session_checks(generation, current, approved),
        ))
    }
}

impl CallConsent {
    /// Whether no concrete checks have received approval.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn covers(&self, check: &Check) -> bool {
        self.0.iter().any(|prior| {
            prior.action == check.action
                && prior.resource == check.resource
                && prior.resolved_path == check.resolved_path
        })
    }
}

impl ParkedApproval {
    /// Whether all permission checks have already been decided.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Bound approval waiting by the execution deadline when a run has one.
    pub async fn wait_until(
        self,
        consent: CallConsent,
        deadline: tokio::time::Instant,
    ) -> Result<CallConsent, PermissionError> {
        let Some(rejected) = self
            .0
            .first()
            .and_then(|entry| entry.checks.first())
            .map(|check| PermissionError::Denied {
                action: check.action.clone(),
                resource: check.resource.clone(),
                feedback: Some("Approval expired at the run deadline.".into()),
            })
        else {
            // Nothing is outstanding, so there is nothing to bound.
            return self.wait(consent).await;
        };
        match tokio::time::timeout_at(deadline, self.wait(consent)).await {
            Ok(result) => result,
            Err(_) => Err(rejected),
        }
    }

    /// Wait for the call’s checks and fail as soon as any is rejected.
    pub async fn wait(self, mut consent: CallConsent) -> Result<CallConsent, PermissionError> {
        use std::future::{Future, poll_fn};
        use std::pin::Pin;
        use std::task::Poll;

        let mut waiting = self.0;
        poll_fn(|cx| {
            let mut index = 0;
            while index < waiting.len() {
                if let Poll::Ready(reply) = Pin::new(&mut waiting[index].reply).poll(cx) {
                    let entry = waiting.swap_remove(index);
                    let decision = match reply.map_err(|_| PermissionError::Unavailable)? {
                        // Direct embedders can grant a concrete call without a
                        // server-owned store that installs durable selectors.
                        crate::Decision::AllowAlways
                            if entry.direct.load(std::sync::atomic::Ordering::Relaxed) =>
                        {
                            crate::Decision::AllowOnce
                        }
                        decision => decision,
                    };
                    for check in entry.checks {
                        accept(&check, decision.clone(), &mut consent)?;
                    }
                } else {
                    index += 1;
                }
            }
            if waiting.is_empty() {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        })
        .await?;
        Ok(consent)
    }
}

fn accept(
    check: &Check,
    decision: crate::Decision,
    consent: &mut CallConsent,
) -> Result<(), PermissionError> {
    match decision {
        crate::Decision::AllowOnce => consent.0.push(check.clone()),
        // A durable reply takes effect only through the live saved selector.
        crate::Decision::AllowAlways => {}
        crate::Decision::Reject { feedback } => {
            return Err(PermissionError::Denied {
                action: check.action.clone(),
                resource: check.resource.clone(),
                feedback,
            });
        }
    }
    Ok(())
}

impl PermissionPlane {
    /// Prepare invocation-policy checks for a plane without a compiled snapshot.
    pub async fn legacy_call_approval(&self, call: &BatchInvocation<'_>) -> CallApproval {
        use crate::RememberScope;

        let Some(policy) = &self.invocation_policy else {
            return CallApproval(SmallVec::new());
        };
        let (decision, selector) = policy.evaluate_with_rule(call.invocation);
        let (action, resource) = decision.subject.permission();
        let remembered = decision.mode == Mode::Ask
            && self.native_grants.lock().await.contains(&decision.subject);
        let mode = if decision.mode == Mode::Ask && (remembered || self.approves_own(&action)) {
            Mode::Allow
        } else {
            decision.mode
        };
        let key = (mode == Mode::Ask).then(|| {
            let mut key = ApprovalGroupKey::exact(&action, &resource);
            key.effect = effect(call.tool, call.permission);
            key
        });
        CallApproval(smallvec::smallvec![Check {
            key,
            action,
            resource,
            mode,
            resolved_path: None,
            grant: None,
            rules: selector
                .into_iter()
                .map(|selector| ("legacy".into(), std::sync::Arc::from(selector)))
                .collect(),
            remember: Some(RememberScope::Exact(decision.subject)),
        }])
    }

    /// Use the original ABI channel when no host batch bridge is attached.
    pub fn send_grouped_ask(&self, ask: GroupedAsk) {
        ask.direct.store(true, std::sync::atomic::Ordering::Relaxed);
        let _sent = self.asks.send(ask.request);
    }
}

impl ApprovalGroupKey {
    /// Opaque group identifier exposed on prompts and in durable permission audit events.
    pub fn id(&self) -> String {
        use std::hash::{BuildHasher, RandomState};
        use std::sync::LazyLock;
        static KEYS: LazyLock<RandomState> = LazyLock::new(RandomState::new);
        format!("{:016x}", KEYS.hash_one(self))
    }

    /// Build a conservative identity for an unbatched ABI request.
    pub fn exact(action: &Action, resource: &Resource) -> Self {
        let mut key = Self::new(
            action.as_str(),
            resource.pattern(),
            EffectClass::ProcessExec,
        );
        key.operation = Some("legacy".into());
        key
    }

    /// Whether this identity uses the legacy invocation selector.
    pub fn is_legacy(&self) -> bool {
        self.operation.as_deref() == Some("legacy")
    }

    /// Canonical directory identity for an external-directory request.
    pub fn canonical_directory(&self) -> Option<&Path> {
        (self.tool == "ExternalDir")
            .then(|| self.directory.as_deref().map(Path::new))
            .flatten()
    }

    /// Whether a web fetch key has an HTTP(S) origin selector.
    pub fn is_web_origin(&self) -> bool {
        self.tool == "WebFetch"
            && web_origin(&self.pattern).as_deref() == Some(self.pattern.as_str())
    }

    /// Whether the key represents only simple shell commands.
    pub fn is_shell_prefix(&self) -> bool {
        self.shell_prefix
    }

    /// Whether a file capability groups the direct members of a directory.
    pub fn is_file_directory(&self) -> bool {
        self.tool != "ExternalDir" && self.directory.is_some()
    }

    /// Effect class of calls that can share this approval.
    pub fn effect(&self) -> EffectClass {
        self.effect
    }

    fn new(tool: &str, pattern: String, effect: EffectClass) -> Self {
        Self {
            tool: tool.into(),
            pattern,
            effect,
            shell_prefix: false,
            operation: None,
            directory: None,
        }
    }
}

fn effect(tool: &str, permission: ToolPermission) -> EffectClass {
    match (tool, permission) {
        ("edit" | "write" | "apply_patch", _) => EffectClass::WorkspaceWrite,
        ("webfetch" | "websearch", _) | (_, ToolPermission::Mcp) => EffectClass::NetworkExternal,
        (_, ToolPermission::ReadOnly) => EffectClass::ReadOnly,
        (_, ToolPermission::Task) => EffectClass::SessionControl,
        _ => EffectClass::ProcessExec,
    }
}

fn directory_pattern(directory: &Path) -> String {
    let display = directory.to_string_lossy();
    if display.contains('\\') {
        return crate::path::display_path(&directory.join("*"));
    }
    let mut pattern = String::with_capacity(display.len() + 2);
    pattern.push_str(&display);
    if !pattern.ends_with('/') {
        pattern.push('/');
    }
    pattern.push('*');
    pattern
}

fn group_key(
    tool: &str,
    primary: &ResolvedSubject,
    directory: Option<PathBuf>,
    effect: EffectClass,
) -> ApprovalGroupKey {
    let action = &primary.action;
    let pattern = || primary.resource.pattern();
    let file_key = |label: &str| {
        let mut key = ApprovalGroupKey::new(
            label,
            directory.as_deref().map_or_else(pattern, directory_pattern),
            effect,
        );
        key.directory = directory.map(PathBuf::into_os_string);
        key
    };
    match action {
        Action::Bash => {
            let mut key = ApprovalGroupKey::new("Bash", pattern().trim().to_owned(), effect);
            if let Some(prefix) =
                primary
                    .subjects
                    .iter()
                    .find_map(|subject| match &subject.target {
                        Target::Shell(shell) => shell.group_prefix(),
                        _ => None,
                    })
            {
                key.pattern = prefix;
                key.shell_prefix = true;
            }
            key
        }
        Action::Read | Action::Grep | Action::Glob => file_key("Read"),
        Action::Edit => file_key("Edit"),
        Action::WebFetch => {
            let pattern = pattern();
            let origin = web_origin(&pattern);
            ApprovalGroupKey::new("WebFetch", origin.unwrap_or(pattern), effect)
        }
        Action::WebSearch => {
            ApprovalGroupKey::new("WebSearch", pattern().trim().to_owned(), effect)
        }
        Action::Skill => ApprovalGroupKey::new("Skill", pattern(), effect),
        Action::Mcp => ApprovalGroupKey::new(&pattern(), String::new(), effect),
        _ if action.as_str() == "write" => file_key("Write"),
        _ => {
            let provider = tool
                .strip_prefix("bundle:")
                .and_then(|tool| tool.split_once("/tool/"))
                .or_else(|| tool.split_once("__"));
            let mut key = ApprovalGroupKey::new(
                "Tool",
                provider.map_or_else(pattern, |(plugin, tool)| format!("{plugin}:{tool}")),
                effect,
            );
            key.operation = provider.map(|_| tool.to_owned());
            key
        }
    }
}

pub(super) fn web_origin(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    matches!(url.scheme(), "http" | "https")
        .then(|| format!("{}/*", url.origin().ascii_serialization()))
}

impl ShellCommand {
    pub(super) fn group_prefix(&self) -> Option<String> {
        // Keep any shell syntax in the full-text bucket, including a
        // separator at the end that yields only one nonempty parsed unit.
        if self.is_compound()
            || self.units.as_slice() != [self.full.as_str()]
            || self.full.contains([
                '`', '$', '<', '>', '|', ';', '&', '\n', '\r', '\\', '\'', '"', '(', ')', '#', '*',
                '?', '[', ']', '{', '}',
            ])
        {
            return None;
        }
        let mut words = self.full.split_ascii_whitespace();
        let exe = words.next()?;
        if exe.contains('=') {
            return None;
        }
        let subcommand = words.next().filter(|word| {
            word.starts_with(|c: char| c.is_ascii_alphabetic())
                && word
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        });
        Some(match subcommand {
            Some(subcommand) => format!("{exe} {subcommand} *"),
            None => format!("{exe} *"),
        })
    }
}
