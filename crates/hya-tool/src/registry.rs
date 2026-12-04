//! Host-side tool registry, immutable turn snapshots, and invocation resolution.
//!
//! Kept separate from `tool.rs` so host-only catalog logic and metadata do not
//! sit inside the Native ABI v2 source digest.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use hya_native_v3_wire::domain::{ToolName, ToolSchema};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::effects::{EffectSelector, EffectsFn, ToolCallEffects};
use crate::permission::{Action, Invocation, Mode, Resource};
use crate::tool::{Tool, ToolError, is_reserved_kernel_tool};

/// The standard tool no contributed alias may mask, whoever registers it.
const PROTECTED_STANDARD_TOOL: &str = "read";

const BUILTIN_DISPATCH_IDENTITY_DOMAIN_V1: &[u8] =
    b"hya.tool.builtin-dispatch.version-independent/v1";

/// Registry rejected a registration because the name (or alias) is already taken
/// or permanently reserved by the kernel.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
#[error("duplicate or reserved tool name: {name}")]
pub struct DuplicateName {
    /// Conflicting or reserved tool or alias name.
    pub name: String,
}

/// Mutable tool catalog used to assemble a complete runtime candidate.
///
/// A live session engine consumes an immutable [`ToolRegistrySnapshot`] instead.
/// Mutating this builder after snapshotting does not alter an effective runtime
/// view.
#[derive(Default)]
pub struct ToolRegistry {
    inner: std::sync::RwLock<ToolRegistryInner>,
}

/// An alternate exported spelling and whether models see its schema.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AliasVisibility {
    /// Dispatchable compatibility spelling omitted from advertised schemas.
    Hidden,
    /// Dispatchable spelling that is also advertised to models.
    #[deprecated(note = "Register a canonical tool name to advertise an additional spelling")]
    Public,
}

/// How the resource-view compiler places a tool in agent views: the `view`
/// block of the tool's bundle descriptor.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolViewFlags {
    /// Add the tool to views whose `resource_view.allow` does not select it.
    #[serde(default)]
    pub inject: Option<ToolViewInject>,
    /// A `resource_view.deny` that names the tool is a manifest error.
    #[serde(default)]
    pub undeniable: bool,
}

/// Which agent views [`ToolViewFlags::inject`] adds a tool to.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ToolViewInject {
    /// Every agent view.
    Always,
    /// Views of agents that may spawn someone. Other agents never see the
    /// tool, not even through an explicit `allow`.
    SpawnRights,
}

#[derive(Clone, Default)]
struct ToolRegistryInner {
    tools: HashMap<String, ResolvedTool>,
    aliases: HashMap<String, ResolvedTool>,
    dispatch_identities: HashMap<String, [u8; 32]>,
    advertised_aliases: BTreeSet<String>,
    bundle_origins: HashMap<String, &'static str>,
    /// Canonical builtin name → its line in the system prompt's `<tools>` list.
    prompt_lines: HashMap<String, String>,
    /// Canonical builtin name → its non-default [`ToolViewFlags`].
    view_flags: HashMap<String, ToolViewFlags>,
    /// Replacements for the kernel prompt's file-operations rule, in
    /// registration order: the canonical tools that enable one, and its text.
    file_operations_rules: Vec<(Vec<String>, String)>,
    /// Canonical builtins registered as protected: no contributed alias may
    /// mask them.
    protected: BTreeSet<String>,
    /// Canonical builtin name → the bundle whose same-named tool it replaces.
    overrides: HashMap<String, String>,
}

/// Immutable, lock-free tool view retained by an admitted turn.
#[derive(Clone)]
pub struct ToolRegistrySnapshot {
    inner: Arc<ToolRegistryInner>,
}

/// Invocation-level permission class attached at registration time.
///
/// Drives the default mode for [`ResolvedTool::invocation`]: read-only and task
/// default to allow, general tools and MCP default to ask, and commands build a
/// dual tool+command subject from the `command` field.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolPermission {
    /// Local discovery and read tools that default to allow under `default`.
    ReadOnly,
    /// Subagent launch (`task`); defaults to allow at the invocation layer.
    Task,
    /// Mutating or network tools that default to ask.
    Tool,
    /// Shell tools that also subject-match the full command string.
    Command,
    /// MCP-bridged tools; subject is the namespaced MCP name.
    Mcp,
}

/// A registered tool together with its invocation permission class.
#[derive(Clone)]
pub struct ResolvedTool {
    /// Shared tool implementation.
    pub tool: Arc<dyn Tool>,
    /// How the engine builds the pre-execution [`Invocation`].
    pub permission: ToolPermission,
    effects: Option<EffectsFn>,
    /// Host-only pre-dispatch effects provider.
    pub effect_query: Option<Arc<dyn crate::effects::EffectQuery>>,
    /// Optional generation-wide tool admission budget.
    pub bundle_slots: Option<Arc<tokio::sync::Semaphore>>,
    /// Temporary snapshot limit for ABI v2 hashline readers.
    hashline_reader: bool,
    /// Offered to the model only where no Code Mode tool is; else called
    /// from its scripts.
    code_only: bool,
    /// The namespace the tool's source describes.
    namespace: Option<Arc<crate::ToolNamespace>>,
}

impl ResolvedTool {
    /// Create a resolved tool with permission-derived fallback effects.
    #[must_use]
    pub fn new(tool: Arc<dyn Tool>, permission: ToolPermission) -> Self {
        Self {
            tool,
            permission,
            effects: None,
            effect_query: None,
            bundle_slots: None,
            hashline_reader: false,
            code_only: false,
            namespace: None,
        }
    }

    /// Attach a host-provided effects function.
    #[must_use]
    pub fn with_effects(mut self, effects: EffectsFn) -> Self {
        self.effects = Some(effects);
        self
    }

    /// Attach effects declared in a tool descriptor.
    #[must_use]
    pub fn with_effect_selector(self, selector: Option<EffectSelector>) -> Self {
        match selector {
            Some(selector) => self.with_effects(Arc::new(move |input, workdir| {
                ToolCallEffects::from_selector(&selector, input, workdir)
            })),
            None => self,
        }
    }

    /// Whether this registration provides explicit call effects.
    #[must_use]
    pub fn has_declared_effects(&self) -> bool {
        self.effects.is_some()
    }

    /// Mark an ABI v2 hashline reader as sharing the temporary session cap.
    #[doc(hidden)]
    #[must_use]
    pub fn with_hashline_reader(mut self) -> Self {
        self.hashline_reader = true;
        self
    }

    /// Keep the tool from the model's offer while a Code Mode tool is offered.
    #[must_use]
    pub fn with_code_only(mut self, code_only: bool) -> Self {
        self.code_only = code_only;
        self
    }

    /// Whether the tool is called from Code Mode scripts only, when there are any.
    #[must_use]
    pub fn is_code_only(&self) -> bool {
        self.code_only
    }

    /// Attach what the tool's source says about its namespace.
    #[must_use]
    pub fn with_namespace(mut self, namespace: Option<Arc<crate::ToolNamespace>>) -> Self {
        self.namespace = namespace;
        self
    }

    /// What the tool's source says about its namespace.
    #[must_use]
    pub fn namespace(&self) -> Option<&Arc<crate::ToolNamespace>> {
        self.namespace.as_ref()
    }

    /// Whether this tool counts toward the ABI v2 hashline reader limit.
    #[must_use]
    pub fn is_hashline_reader(&self) -> bool {
        self.hashline_reader
    }

    /// Compute effects from the effective arguments of the call.
    #[must_use]
    pub fn call_effects(&self, input: &Value, workdir: &Path) -> ToolCallEffects {
        let mut effects = match &self.effects {
            Some(effects) => effects(input, workdir),
            None => ToolCallEffects::for_permission(self.permission),
        };
        if self.tool.ends_turn() || self.permission == ToolPermission::Task {
            effects.barrier = true;
            effects.exclusivity = crate::effects::Exclusivity::Exclusive;
        }
        effects
    }

    /// Build the invocation subject(s) used by [`crate::PermissionPlane::authorize`].
    ///
    /// # Errors
    /// Returns [`ToolError::Input`] when a command tool is missing a string `command`.
    pub fn invocation(&self, input: &Value) -> Result<Invocation, ToolError> {
        let name = self.tool.name();
        let fallback = match self.permission {
            ToolPermission::ReadOnly | ToolPermission::Task => Mode::Allow,
            ToolPermission::Tool => Mode::Ask,
            ToolPermission::Command => {
                return input
                    .get("command")
                    .and_then(Value::as_str)
                    .map(|command| Invocation::command(name, command))
                    .ok_or_else(|| ToolError::Input("command must be a string".to_string()));
            }
            ToolPermission::Mcp => return Ok(Invocation::mcp(name)),
        };
        let invocation = Invocation::tool(name, fallback);
        let (action, field, resource): (Action, &str, fn(String) -> Resource) = match name {
            "read" => (Action::Read, "path", Resource::Path),
            "glob" => (Action::Glob, "path", Resource::Path),
            "grep" => (Action::Grep, "path", Resource::Path),
            "edit" | "apply_patch" => (Action::Edit, "path", Resource::Path),
            "write" => (Action::custom("write"), "path", Resource::Path),
            "skill" => (Action::Skill, "name", Resource::Skill),
            "webfetch" => (Action::WebFetch, "url", Resource::Url),
            "websearch" => (Action::WebSearch, "query", Resource::WebSearch),
            _ => return Ok(invocation),
        };
        Ok(
            if let Some(value) = input.get(field).and_then(Value::as_str) {
                invocation.with_resource(action, resource(value.to_owned()))
            } else {
                invocation
            },
        )
    }
}

impl ToolRegistry {
    fn write(&self) -> std::sync::RwLockWriteGuard<'_, ToolRegistryInner> {
        self.inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, ToolRegistryInner> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Freeze the current builder contents into an immutable runtime view.
    #[must_use]
    pub fn snapshot(&self) -> ToolRegistrySnapshot {
        ToolRegistrySnapshot {
            inner: Arc::new(self.read().clone()),
        }
    }

    /// Start an offline candidate builder from an immutable runtime view.
    #[must_use]
    pub fn from_snapshot(snapshot: &ToolRegistrySnapshot) -> Self {
        Self {
            inner: std::sync::RwLock::new((*snapshot.inner).clone()),
        }
    }

    /// Compare a candidate with a frozen view by names, permission classes,
    /// aliases, executor identity, and prompt text.
    #[must_use]
    pub fn logically_matches(&self, snapshot: &ToolRegistrySnapshot) -> bool {
        let candidate = self.read();
        maps_match(&candidate.tools, &snapshot.inner.tools)
            && maps_match(&candidate.aliases, &snapshot.inner.aliases)
            && candidate.dispatch_identities == snapshot.inner.dispatch_identities
            && candidate.bundle_origins == snapshot.inner.bundle_origins
            && candidate.prompt_lines == snapshot.inner.prompt_lines
            && candidate.view_flags == snapshot.inner.view_flags
            && candidate.file_operations_rules == snapshot.inner.file_operations_rules
            && candidate.protected == snapshot.inner.protected
            && candidate.overrides == snapshot.inner.overrides
    }

    /// Register a tool on this candidate builder through a shared reference.
    pub fn register(&self, tool: Arc<dyn Tool>) -> Result<(), DuplicateName> {
        self.register_with_permission(tool, ToolPermission::Tool)
    }

    /// Register a candidate tool with an explicit permission class.
    pub fn register_with_permission(
        &self,
        tool: Arc<dyn Tool>,
        permission: ToolPermission,
    ) -> Result<(), DuplicateName> {
        self.register_with_permission_and_aliases(tool, permission, &[])
    }

    /// Register one canonical tool plus aliases after validating the entire
    /// name set. Candidate builders use this before an immutable publication.
    pub fn register_with_permission_and_aliases(
        &self,
        tool: Arc<dyn Tool>,
        permission: ToolPermission,
        aliases: &[String],
    ) -> Result<(), DuplicateName> {
        self.register_resolved(ResolvedTool::new(tool, permission), aliases, None)
    }

    /// Register a tool with aliases and an explicit dispatch-identity digest.
    ///
    /// # Errors
    /// Returns [`DuplicateName`] when the canonical name or any alias collides.
    pub fn register_with_permission_and_aliases_and_dispatch_identity(
        &self,
        tool: Arc<dyn Tool>,
        permission: ToolPermission,
        aliases: &[String],
        identity: [u8; 32],
    ) -> Result<(), DuplicateName> {
        self.register_resolved(ResolvedTool::new(tool, permission), aliases, Some(identity))
    }

    /// Register a resolved tool and share its metadata with its aliases.
    pub fn register_resolved(
        &self,
        resolved: ResolvedTool,
        aliases: &[String],
        identity: Option<[u8; 32]>,
    ) -> Result<(), DuplicateName> {
        let name = resolved.tool.name().to_string();
        if is_reserved_kernel_tool(&name) {
            return Err(DuplicateName { name });
        }
        let mut inner = self.write();
        if inner.tools.contains_key(&name) || inner.aliases.contains_key(&name) {
            return Err(DuplicateName { name });
        }
        let mut pending = std::collections::BTreeSet::new();
        for alias in aliases {
            if is_reserved_kernel_tool(alias)
                || alias == &name
                || !pending.insert(alias.as_str())
                || inner.tools.contains_key(alias)
                || inner.aliases.contains_key(alias)
            {
                return Err(DuplicateName {
                    name: alias.clone(),
                });
            }
        }
        inner.tools.insert(name.clone(), resolved.clone());
        for alias in aliases {
            inner.aliases.insert(alias.clone(), resolved.clone());
        }
        if let Some(identity) = identity {
            inner.dispatch_identities.insert(name, identity);
        }
        Ok(())
    }

    /// Look up the tool implementation by canonical name or hidden alias.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.resolve(name).map(|resolved| resolved.tool)
    }

    /// Bundle identity that supplies a dynamically loaded builtin tool.
    #[must_use]
    pub fn builtin_bundle_origin(&self, canonical: &str) -> Option<&'static str> {
        self.read().bundle_origins.get(canonical).copied()
    }

    /// The bundle whose same-named tool the registered builtin `canonical`
    /// declares it replaces (its descriptor's `overrides`).
    #[must_use]
    pub fn declared_override(&self, canonical: &str) -> Option<String> {
        self.read().overrides.get(canonical).cloned()
    }

    /// Resolve name or alias to the full [`ResolvedTool`] (tool + permission class).
    #[must_use]
    pub fn resolve(&self, name: &str) -> Option<ResolvedTool> {
        let inner = self.read();
        inner
            .tools
            .get(name)
            .or_else(|| inner.aliases.get(name))
            .cloned()
    }

    /// Whether any registered tool declares `permission`.
    #[must_use]
    pub fn has_permission(&self, permission: ToolPermission) -> bool {
        self.read()
            .tools
            .values()
            .any(|tool| tool.permission == permission)
    }

    /// Remove a canonical tool, every alias that pointed at it, and its name
    /// from the file-operations rules (a rule left naming no tool goes too).
    pub fn remove(&self, name: &str) {
        let mut inner = self.write();
        if inner.tools.remove(name).is_some() {
            inner.dispatch_identities.remove(name);
            inner.bundle_origins.remove(name);
            inner.prompt_lines.remove(name);
            inner.view_flags.remove(name);
            inner.protected.remove(name);
            inner.overrides.remove(name);
            for (tools, _) in &mut inner.file_operations_rules {
                tools.retain(|tool| tool != name);
            }
            inner
                .file_operations_rules
                .retain(|(tools, _)| !tools.is_empty());
        }
        inner
            .aliases
            .retain(|alias, resolved| alias != name && resolved.tool.name() != name);
    }

    /// Collect advertised schemas for every **canonical** tool (aliases excluded).
    #[must_use]
    pub fn schemas(&self) -> Vec<ToolSchema> {
        let inner = self.read();
        let mut schemas = inner
            .tools
            .values()
            .map(|resolved| resolved.tool.schema())
            .collect::<Vec<_>>();
        schemas.extend(inner.advertised_aliases.iter().filter_map(|alias| {
            inner.aliases.get(alias).map(|resolved| {
                let mut schema = resolved.tool.schema();
                schema.name = ToolName::new(alias.clone());
                schema
            })
        }));
        schemas
    }

    /// Register a native builtin with its dispatch identity, origin, aliases,
    /// and the line the system prompt's `<tools>` list shows for it (`prompt`,
    /// the text after `- <name>: `; a tool without one is listed by its
    /// schema only).
    ///
    /// # Panics
    ///
    /// Panics if the canonical name or any alias collides with a registered name.
    #[doc(hidden)]
    #[allow(deprecated, reason = "Preserve advertising for legacy public aliases")]
    pub fn register_builtin<'a>(
        &self,
        tool: Arc<dyn Tool>,
        permission: ToolPermission,
        aliases: impl IntoIterator<Item = (&'a str, AliasVisibility)>,
        origin: &'static str,
        prompt: Option<&str>,
    ) {
        self.register_resolved_builtin(
            ResolvedTool::new(tool, permission),
            aliases,
            origin,
            prompt,
        );
    }

    #[doc(hidden)]
    #[allow(deprecated, reason = "Preserve advertising for legacy public aliases")]
    pub fn register_resolved_builtin<'a>(
        &self,
        resolved: ResolvedTool,
        aliases: impl IntoIterator<Item = (&'a str, AliasVisibility)>,
        origin: &'static str,
        prompt: Option<&str>,
    ) {
        let name = resolved.tool.name().to_string();
        assert!(
            !is_reserved_kernel_tool(&name),
            "built-in tool `{name}` is reserved for the kernel and cannot be registered"
        );
        let mut inner = self.write();
        let replaced = inner.tools.insert(name.clone(), resolved.clone());
        assert!(
            replaced.is_none(),
            "duplicate built-in tool name `{name}` in the fixed builtin list"
        );
        if let Some(identity) = builtin_dispatch_identity(&name) {
            inner.dispatch_identities.insert(name.clone(), identity);
        }
        if let Some(prompt) = prompt {
            inner.prompt_lines.insert(name.clone(), prompt.to_string());
        }
        inner.bundle_origins.insert(name, origin);
        for (alias, visibility) in aliases {
            assert!(
                !is_reserved_kernel_tool(alias),
                "built-in alias `{alias}` is reserved for the kernel and cannot be registered"
            );
            let replaced = inner.aliases.insert(alias.to_string(), resolved.clone());
            assert!(
                replaced.is_none() && !inner.tools.contains_key(alias),
                "duplicate built-in tool alias `{alias}`"
            );
            if visibility == AliasVisibility::Public {
                inner.advertised_aliases.insert(alias.to_string());
            }
        }
    }

    /// Record the [`ToolViewFlags`] of the registered builtin `canonical`.
    #[doc(hidden)]
    pub fn set_view_flags(&self, canonical: &str, flags: ToolViewFlags) {
        let mut inner = self.write();
        if flags == ToolViewFlags::default() {
            inner.view_flags.remove(canonical);
        } else {
            inner.view_flags.insert(canonical.to_string(), flags);
        }
    }

    /// Mark the registered builtin `canonical` as protected: no contributed
    /// alias may mask it.
    #[doc(hidden)]
    pub fn set_protected(&self, canonical: &str) {
        self.write().protected.insert(canonical.to_string());
    }

    /// Record that the registered builtin `canonical` replaces the same-named
    /// tool of bundle `target`.
    #[doc(hidden)]
    pub fn set_overrides(&self, canonical: &str, target: &str) {
        self.write()
            .overrides
            .insert(canonical.to_string(), target.to_string());
    }

    /// Record a loaded bundle's replacement for the kernel prompt's
    /// file-operations rule: `text` applies to a round that offers one of
    /// `tools`. The first recorded rule that applies wins.
    #[doc(hidden)]
    pub fn add_file_operations_rule(&self, tools: Vec<String>, text: &str) {
        self.write()
            .file_operations_rules
            .push((tools, text.to_string()));
    }
}

fn maps_match(left: &HashMap<String, ResolvedTool>, right: &HashMap<String, ResolvedTool>) -> bool {
    left.len() == right.len()
        && left.iter().all(|(name, left)| {
            right.get(name).is_some_and(|right| {
                left.permission == right.permission
                    && Arc::ptr_eq(&left.tool, &right.tool)
                    && left.hashline_reader == right.hashline_reader
                    && match (&left.effects, &right.effects) {
                        (None, None) => true,
                        (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                        _ => false,
                    }
            })
        })
}

fn builtin_dispatch_identity(canonical: &str) -> Option<[u8; 32]> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(BUILTIN_DISPATCH_IDENTITY_DOMAIN_V1);
    append_length_prefixed(&mut bytes, canonical.as_bytes())?;
    Some(Sha256::digest(bytes).into())
}

fn append_length_prefixed(bytes: &mut Vec<u8>, value: &[u8]) -> Option<()> {
    let length = u64::try_from(value.len()).ok()?;
    bytes.extend_from_slice(&length.to_be_bytes());
    bytes.extend_from_slice(value);
    Some(())
}

impl ToolRegistrySnapshot {
    /// Domain-separated dispatch identity for a canonical tool, when recorded.
    #[must_use]
    pub fn dispatch_identity_v1(&self, canonical: &str) -> Option<[u8; 32]> {
        self.inner.dispatch_identities.get(canonical).copied()
    }

    /// Resolve a canonical name or hidden alias without locking.
    #[must_use]
    pub fn resolve(&self, name: &str) -> Option<ResolvedTool> {
        self.inner
            .tools
            .get(name)
            .or_else(|| self.inner.aliases.get(name))
            .cloned()
    }

    /// Advertised schemas for canonical tools only (aliases are not listed).
    #[must_use]
    pub fn schemas(&self) -> Vec<ToolSchema> {
        self.inner
            .tools
            .values()
            .map(|resolved| resolved.tool.schema())
            .collect()
    }

    /// Canonical effective tools, excluding alternate registry aliases.
    #[must_use]
    pub fn canonical_tools(&self) -> Vec<(String, ResolvedTool)> {
        self.inner
            .tools
            .iter()
            .map(|(name, resolved)| (name.clone(), resolved.clone()))
            .collect()
    }

    /// The `<tools>` line recorded with `canonical`'s registration.
    #[must_use]
    pub fn prompt_line(&self, canonical: &str) -> Option<&str> {
        self.inner.prompt_lines.get(canonical).map(String::as_str)
    }

    /// The [`ToolViewFlags`] recorded with `canonical`'s registration.
    #[must_use]
    pub fn view_flags(&self, canonical: &str) -> ToolViewFlags {
        self.inner
            .view_flags
            .get(canonical)
            .copied()
            .unwrap_or_default()
    }

    /// Whether a contributed alias may not mask `name`: a kernel-reserved
    /// name, the standard `read`, or a builtin registered as protected.
    #[must_use]
    pub fn is_protected(&self, name: &str) -> bool {
        is_reserved_kernel_tool(name)
            || name == PROTECTED_STANDARD_TOOL
            || self.inner.protected.contains(name)
    }

    /// The first recorded file-operations rule naming a tool `offered` accepts.
    #[must_use]
    pub fn file_operations_rule(&self, offered: impl Fn(&str) -> bool) -> Option<&str> {
        self.inner
            .file_operations_rules
            .iter()
            .find(|(tools, _)| tools.iter().any(|tool| offered(tool)))
            .map(|(_, text)| text.as_str())
    }

    /// Alias spellings whose resolved tool name matches `canonical`.
    /// Narrow seam used by resource-view compilation to project candidate
    /// effective aliases; there is no bulk public alias dump.
    #[must_use]
    pub fn aliases_for_canonical(&self, canonical: &str) -> Vec<String> {
        let mut names = self
            .inner
            .aliases
            .iter()
            .filter(|(_, resolved)| resolved.tool.name() == canonical)
            .map(|(alias, _)| alias.clone())
            .collect::<Vec<_>>();
        names.sort();
        names
    }
}
