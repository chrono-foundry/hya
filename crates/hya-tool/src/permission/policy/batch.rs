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
            let (approval, keys) = self.decide_call(call);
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

    fn decide_call(
        &self,
        mut call: ResolvedCall,
    ) -> (CallApproval, SmallVec<[ApprovalGroupKey; 2]>) {
        let additional = std::mem::take(&mut call.additional);
        let mut checks = SmallVec::new();
        let mut keys = SmallVec::new();
        for mut call in std::iter::once(call).chain(additional) {
            let mode = self.decide(&call.primary);
            if mode == Mode::Ask {
                let directory = if call.external.is_some() {
                    call.directory.clone()
                } else {
                    call.directory.take()
                };
                keys.push(group_key(
                    call.tool.as_deref().unwrap_or_default(),
                    &call.primary,
                    directory,
                ));
            }
            checks.push(Check {
                action: call.primary.action,
                resource: call.primary.resource,
                mode,
                resolved_path: call.resolved_path,
            });
            if let Some(external) = call.external {
                let mode = self.decide(&external);
                if mode == Mode::Ask {
                    let mut key = ApprovalGroupKey::new(
                        "ExternalDir",
                        grant_directory(&external.resource.pattern()).to_owned(),
                    );
                    key.directory = call
                        .directory
                        .as_ref()
                        .map(|path| path.as_os_str().to_owned());
                    keys.push(key);
                }
                checks.push(Check {
                    action: external.action,
                    resource: external.resource,
                    mode,
                    resolved_path: call.directory,
                });
            }
            if let Some(bridge) = call.bridge {
                let mode = self.bridge_mode(&bridge);
                if mode == Mode::Ask {
                    keys.push(group_key("", &bridge, None));
                }
                checks.push(Check {
                    action: bridge.action,
                    resource: bridge.resource,
                    mode,
                    resolved_path: None,
                });
            }
        }
        (CallApproval(checks), keys)
    }
}

impl CallApproval {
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
    ) -> Result<Option<PermissionPlane>, PermissionError> {
        for check in &self.0 {
            let accepted = check.mode == Mode::Ask
                && consent.0.iter().any(|prior| {
                    prior.action == check.action
                        && prior.resource == check.resource
                        && prior.resolved_path == check.resolved_path
                });
            if !accepted {
                plane
                    .enforce_policy_decision(
                        model,
                        check.mode,
                        check.action.clone(),
                        check.resource.clone(),
                    )
                    .await?;
                if check.mode == Mode::Ask {
                    consent.0.push(Check {
                        action: check.action.clone(),
                        resource: check.resource.clone(),
                        mode: check.mode,
                        resolved_path: check.resolved_path.clone(),
                    });
                    return Ok(None);
                }
            }
        }
        let approved = std::mem::take(&mut self.0)
            .into_iter()
            .map(|check| (check.action, check.resource))
            .collect();
        let mut plane = plane.authorized();
        plane.invoked_operation = invocation.operation();
        Ok(Some(
            plane.follow_session_checks(generation, current, approved),
        ))
    }
}

impl ApprovalGroupKey {
    fn new(tool: &str, pattern: String) -> Self {
        Self {
            tool: tool.into(),
            pattern,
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
) -> ApprovalGroupKey {
    let action = &primary.action;
    let pattern = || primary.resource.pattern();
    let file_key = |label: &str| {
        let mut key = ApprovalGroupKey::new(
            label,
            directory.as_deref().map_or_else(pattern, directory_pattern),
        );
        key.directory = directory.map(PathBuf::into_os_string);
        key
    };
    match action {
        Action::Bash => {
            let mut key = ApprovalGroupKey::new("Bash", pattern().trim().to_owned());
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
            let origin = url::Url::parse(&pattern)
                .ok()
                .filter(|url| matches!(url.scheme(), "http" | "https"))
                .map(|url| format!("{}/*", url.origin().ascii_serialization()));
            ApprovalGroupKey::new("WebFetch", origin.unwrap_or(pattern))
        }
        Action::WebSearch => ApprovalGroupKey::new("WebSearch", pattern().trim().to_owned()),
        Action::Skill => ApprovalGroupKey::new("Skill", pattern()),
        Action::Mcp => ApprovalGroupKey::new(&pattern(), String::new()),
        _ if action.as_str() == "write" => file_key("Write"),
        _ => {
            let provider = tool
                .strip_prefix("bundle:")
                .and_then(|tool| tool.split_once("/tool/"))
                .or_else(|| tool.split_once("__"));
            let mut key = ApprovalGroupKey::new(
                "Tool",
                provider.map_or_else(pattern, |(plugin, tool)| format!("{plugin}:{tool}")),
            );
            key.operation = provider.map(|_| tool.to_owned());
            key
        }
    }
}

impl ShellCommand {
    fn group_prefix(&self) -> Option<String> {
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
