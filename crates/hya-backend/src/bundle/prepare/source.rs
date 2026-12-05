//! Source-manifest deserialization shapes for hyabundle v2 authoring preparation.

use std::collections::BTreeMap;

use crate::bundle::{
    AgentRole, ApiMethod, ApiScope, BundleError, BundleIdentity, BundleToolPlane, ChatParamsScope,
    CliCommand, HandoffPolicy, ModelPolicy, ResourceView,
};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Value;

/// A bundle-owned argv check run against the source tree before publication.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceCheck {
    pub command: Vec<String>,
    #[serde(default = "default_check_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_check_timeout_secs() -> u64 {
    120
}

impl SourceCheck {
    pub(crate) fn validate(&self, source_name: &str) -> Result<(), BundleError> {
        if self.command.is_empty() || self.command.iter().any(String::is_empty) {
            return Err(BundleError::InvalidManifest {
                source_name: source_name.to_string(),
                detail: "check.command must be non-empty and contain no empty argv entries"
                    .to_string(),
            });
        }
        if self.timeout_secs == 0 || self.timeout_secs > 600 {
            return Err(BundleError::InvalidManifest {
                source_name: source_name.to_string(),
                detail: "check.timeout_secs must be between 1 and 600".to_string(),
            });
        }
        Ok(())
    }
}

/// Strict source manifest shape for a closed Bundle (hyabundle v2).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceManifest {
    pub kind: String,
    /// Required manifest schema version (`2` only).
    #[serde(default)]
    pub schema_version: Option<u32>,
    /// Aggregate release version to resolve for this source manifest.
    #[serde(default)]
    pub version_ref: Option<String>,
    pub identity: BundleIdentity,
    /// Optional standardized runtime declaration (`static` | `js` | `native`).
    #[serde(default)]
    pub runtime: Option<SourceRuntime>,
    /// Optional source-root self-check.
    #[serde(default)]
    pub check: Option<SourceCheck>,
    /// Provider-facing namespace for this bundle's tools and schemas.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Optional bundle identity overridden by this bundle (e.g. `hya/bare`).
    #[serde(default)]
    pub overrides: Option<String>,
    /// Bundles that must be enabled with this one (`<publisher>/<name>`).
    #[serde(default)]
    pub requires: Vec<String>,
    /// This bundle's Agent that becomes the default primary agent.
    #[serde(default)]
    pub default_agent: Option<String>,
    /// Requested tool plane for this bundle's agents (`internal_public` | `full`).
    #[serde(default)]
    pub tool_plane: BundleToolPlane,
    /// External URI-scheme extensions this bundle provides.
    #[serde(default)]
    pub schemas: Vec<SourceSchema>,
    #[serde(default)]
    pub resources: SourceResources,
    /// Runtime data files materialized alongside the bundle.
    #[serde(default)]
    pub assets: Vec<SourceResource>,
    /// HTTP endpoints served by the explicit process runtime.
    #[serde(default)]
    pub apis: Vec<SourceApi>,
    /// Session permission modes approved by the explicit process runtime.
    #[serde(default)]
    pub permission_modes: Vec<SourcePermissionMode>,
    /// Optional bundle-owned frontend extension.
    #[serde(default)]
    pub tui: Option<SourceTuiExtension>,
    /// The complete Agent set this bundle defines (inline or standalone `.md` file references).
    #[serde(default)]
    pub agents: Vec<SourceAgentEntry>,
    /// Removed: templates are `channels/<id>.yaml` assets. Kept only to
    /// reject the key by name.
    #[serde(default, rename = "channels")]
    pub removed_templates: Option<IgnoredAny>,
    /// `hya` CLI commands this bundle contributes.
    #[serde(default)]
    pub cli: Vec<CliCommand>,
}

/// Standardized runtime archetype (`runtime.kind`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SourceRuntimeKind {
    #[default]
    Static,
    Js,
    Native,
}

/// Execution mode for `runtime.kind: js`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SourceJsRuntimeMode {
    Managed,
    Process,
    Claude,
}

/// Native dynamic library capability declared in `runtime.capabilities`.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SourceNativeCapability {
    Tools,
    Hooks,
    Rewriters,
    Services,
    Drivers,
    Schemas,
    Apis,
    Providers,
}

/// Top-level `runtime:` block in `bundle.yaml`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceRuntime {
    #[serde(default)]
    pub kind: SourceRuntimeKind,
    #[serde(default)]
    pub mode: Option<SourceJsRuntimeMode>,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub abi_version: Option<u32>,
    #[serde(default)]
    pub encoding: Option<crate::bundle::NativeV3Encoding>,
    #[serde(default)]
    pub required_interfaces: Vec<crate::bundle::NativeV3Interface>,
    #[serde(default)]
    pub optional_interfaces: Vec<crate::bundle::NativeV3Interface>,
    #[serde(default)]
    pub crate_dir: Option<String>,
    #[serde(default)]
    pub library: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<SourceNativeCapability>,
}

/// One `apis:` entry: an HTTP endpoint the bundle's explicit
/// `extensions.process` answers through the plugin `api/request` request.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceApi {
    pub id: String,
    pub method: ApiMethod,
    pub scope: ApiScope,
    pub path: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub request_schema: Option<String>,
    #[serde(default)]
    pub response_schema: Option<String>,
}

/// One `permission_modes:` entry: a session permission mode whose asks the
/// bundle's explicit `extensions.process` answers through `permission.approve`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourcePermissionMode {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
}

/// One `schemas:` entry: an external URI scheme served by a bundle-local tool.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceSchema {
    pub scheme: String,
    pub tool: String,
    #[serde(default)]
    pub writable: bool,
}

fn deserialize_present_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

/// Either an inline agent declaration in `bundle.yaml` or a reference to a
/// standalone Markdown frontmatter file (`- path: agents/<id>.md`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceAgentEntry {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_string")]
    pub id: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub role: Option<AgentRole>,
    pub color: Option<String>,
    pub prompt: Option<String>,
    #[serde(default)]
    pub model_policy: ModelPolicy,
    pub workdir: Option<String>,
    #[serde(default)]
    pub spawn_lifecycle: Option<IgnoredAny>,
    pub resource_profile: Option<Value>,
    #[serde(default)]
    pub resource_view: ResourceView,
    #[serde(default)]
    pub can_spawn: Vec<String>,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub advertise: Vec<Value>,
    #[serde(default)]
    pub handoff: HandoffPolicy,
    #[serde(default)]
    pub hook_refs: Vec<String>,
    #[serde(default)]
    pub harness_access: Option<IgnoredAny>,
}

/// YAML frontmatter shape of a standalone `agents/<id>.md` file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceAgentFile {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub role: Option<AgentRole>,
    pub color: Option<String>,
    pub prompt: Option<String>,
    #[serde(default)]
    pub model_policy: ModelPolicy,
    pub workdir: Option<String>,
    #[serde(default)]
    pub spawn_lifecycle: Option<IgnoredAny>,
    pub resource_profile: Option<Value>,
    #[serde(default)]
    pub resource_view: ResourceView,
    #[serde(default)]
    pub can_spawn: Vec<String>,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub advertise: Vec<Value>,
    #[serde(default)]
    pub handoff: HandoffPolicy,
    #[serde(default)]
    pub hook_refs: Vec<String>,
    #[serde(default)]
    pub harness_access: Option<IgnoredAny>,
}

#[derive(Debug)]
pub(crate) struct SourceAgent {
    pub id: String,
    pub description: Option<String>,
    pub role: AgentRole,
    pub color: Option<String>,
    pub prompt: Option<String>,
    pub model_policy: ModelPolicy,
    pub workdir: Option<String>,
    pub spawn_lifecycle: Option<IgnoredAny>,
    pub resource_profile: Option<Value>,
    pub resource_view: ResourceView,
    pub can_spawn: Vec<String>,
    pub private: bool,
    pub advertise: Vec<Value>,
    pub handoff: HandoffPolicy,
    pub hook_refs: Vec<String>,
    pub harness_access: Option<IgnoredAny>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct SourceResources {
    pub tools: Vec<SourceResource>,
    pub skills: Vec<SourceResource>,
    pub mcp: Vec<SourceResource>,
    pub hooks: Vec<SourceResource>,
    pub commands: Vec<SourceResource>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceResource {
    pub id: String,
    pub path: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub overrides: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceMcpServer {
    #[serde(default)]
    pub command: Vec<String>,
    #[allow(dead_code)]
    #[serde(default)]
    pub env: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default)]
    pub transport: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SourceToolPermission {
    ReadOnly,
    Tool,
    Command,
    Task,
    Interactive,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum SourceToolDescriptorAlias {
    Name(String),
    Detailed {
        name: String,
        #[serde(default)]
        visibility: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceToolDescriptorEntrypoint {
    #[serde(default)]
    pub js: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    pub native: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    pub rpc: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceToolDescriptor {
    #[serde(default)]
    pub schema_version: Option<u32>,
    pub name: String,
    pub description: String,
    #[allow(dead_code)]
    #[serde(default)]
    pub permission: Option<SourceToolPermission>,
    #[allow(dead_code)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effects: Option<hya_native_v3_wire::domain::effects::EffectSelector>,
    #[serde(default)]
    pub aliases: Vec<SourceToolDescriptorAlias>,
    #[allow(dead_code)]
    #[serde(default)]
    pub prompt_hint: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    pub protected: bool,
    #[serde(default)]
    pub parameters: Option<Value>,
    #[serde(default)]
    pub entrypoint: Option<SourceToolDescriptorEntrypoint>,
    #[serde(default)]
    pub overrides: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    pub view: Option<SourceToolView>,
    #[allow(dead_code)]
    #[serde(default)]
    pub file_operations_rule: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceToolView {
    #[allow(dead_code)]
    #[serde(default)]
    pub inject: Option<SourceToolInject>,
    #[allow(dead_code)]
    #[serde(default)]
    pub undeniable: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SourceToolInject {
    Always,
    SpawnRights,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceToolDescriptorCollection {
    #[serde(default)]
    pub schema_version: Option<u32>,
    pub tools: Vec<SourceToolDescriptor>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SourceHookFailureMode {
    FailClosed,
    FailOpen,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum SourceHookCommand {
    Shell(String),
    Argv(Vec<String>),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum SourceHookHandler {
    Js { target: String },
    Rpc { method: String },
    Command { command: SourceHookCommand },
    Native { target: String },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceHookEntry {
    pub event: String,
    #[serde(default)]
    pub matcher: Option<String>,
    #[serde(default)]
    pub mode: Option<hya_native_v3_wire::domain::hook_matcher::HookMode>,
    pub handler: SourceHookHandler,
    #[serde(default)]
    pub failure_mode: Option<SourceHookFailureMode>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceHooksDescriptor {
    #[serde(default)]
    pub chat_params_scope: Option<ChatParamsScope>,
    #[serde(default)]
    pub schema_version: Option<u32>,
    pub hooks: Vec<SourceHookEntry>,
}

pub(crate) struct ParsedSource {
    pub files: BTreeMap<String, Vec<u8>>,
    pub manifest: SourceManifest,
    pub markdown_prompt: Option<String>,
}

/// Bundle-owned TUI entrypoint declaration, independent of frontend releases.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceTuiExtension {
    /// Extension API generation (currently 2).
    pub api_version: u32,
    /// Relative TS/JS entrypoint declared in extension resources.
    pub entry: String,
    /// SDK contract version, not the frontend release version.
    pub sdk: String,
    /// Requested frontend capabilities.
    #[serde(default)]
    pub permissions: Vec<String>,
}
