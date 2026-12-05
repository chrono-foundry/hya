//! Prepared installable bundle value types and immutable catalog documents.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::domain::AgentName;

/// `can_spawn` entry that grants every non-private agent of the catalog.
pub const SPAWN_ANY_AGENT: &str = "*";

/// Source role controlling selector visibility.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    /// Primary/main agent.
    Main,
    /// Child-only agent (manifest `"subagent"`).
    #[serde(rename = "subagent")]
    Child,
}
impl AgentRole {
    /// Compat/TUI selector mode (`"primary"` or `"subagent"`).
    #[must_use]
    pub const fn selector_mode(self) -> &'static str {
        match self {
            Self::Main => "primary",
            Self::Child => "subagent",
        }
    }
}

/// Harness tool plane requested by a bundle's agents.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleToolPlane {
    /// Internal-public tool plane (default).
    #[default]
    InternalPublic,
    /// Full Harness plane (trusted first-party bundles only).
    Full,
}
impl BundleToolPlane {
    /// Whether this is the default plane.
    #[must_use]
    pub const fn is_internal_public(&self) -> bool {
        matches!(self, Self::InternalPublic)
    }
}

/// How a reported episode's terminal handoff document is written.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffPolicy {
    /// Written by summarizer model.
    #[default]
    Model,
    /// Deterministic projection-derived document.
    Deterministic,
}
impl HandoffPolicy {
    /// Whether this is the default policy.
    #[must_use]
    pub const fn is_model(&self) -> bool {
        matches!(self, Self::Model)
    }
}

str_enum! {
    #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
    PreparedBundleKind { Bundle => "Bundle" };
    #[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)] #[serde(rename_all = "snake_case")]
    PreparedRuntimeKind { #[default] Static => "static", Js => "js", Native => "native" };
    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(rename_all = "snake_case")]
    PreparedJsRuntimeMode { Managed => "managed", Process => "process", Claude => "claude" };
    #[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)] #[serde(rename_all = "snake_case")]
    PreparedNativeCapability { Tools => "tools", Hooks => "hooks", Rewriters => "rewriters", Services => "services", Drivers => "drivers", Schemas => "schemas", Apis => "apis", Providers => "providers" };
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)] #[serde(rename_all = "snake_case")]
    PreparedProcessKind { Rust => "rust", Bun => "bun", Claude => "claude" };
    #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
    ExportKind { Tool => "tool", Skill => "skill", Command => "command", Mcp => "mcp", Hook => "hook", Extension => "extension" };
}
impl std::fmt::Display for PreparedBundleKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub_struct! {
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    BundleIdentity { id: String, version: String, publisher: String };
    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)] #[serde(default, deny_unknown_fields)]
    ModelPolicy { model: Option<String>, category: Option<String>, reasoning: Option<String> };
    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)] #[serde(default, deny_unknown_fields)]
    ResourceView { allow: Vec<String>, deny: Vec<String>, aliases: BTreeMap<String, String>, namespace: Option<String> };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedAgent {
        id: AgentName, description: Option<String>, role: AgentRole, color: Option<String>,
        prompt: Option<String>, prompt_source: Option<String>, prompt_digest: Option<String>,
        model_policy: ModelPolicy, workdir: Option<String>, resource_view: ResourceView,
        can_spawn: Vec<AgentName>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] private: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] advertise: Vec<String>,
        #[serde(default, skip_serializing_if = "HandoffPolicy::is_model")] handoff: HandoffPolicy,
        hook_refs: Vec<String>,
    };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedResource {
        local_id: String, stable_id: String, source_path: String, digest: String, content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")] binary_base64: Option<String>,
        aliases: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] overrides: Option<String>,
    };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedCheck { command: Vec<String>, timeout_secs: u64 };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedNativeArtifact { target: String, abi_version: u32, abi_digest: String, rustc: String, library_sha256: String };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedRuntime {
        kind: PreparedRuntimeKind,
        #[serde(default, skip_serializing_if = "Option::is_none")] mode: Option<PreparedJsRuntimeMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")] entry: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] abi_version: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")] crate_dir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] library: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] native_artifact: Option<PreparedNativeArtifact>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] capabilities: Vec<PreparedNativeCapability>,
    };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedTuiExtension { api_version: u32, entry: String, sdk: String, permissions: Vec<String> };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedSchema { scheme: String, tool: String, writable: bool };
    #[derive(Clone, Debug, Eq, PartialEq)]
    PreparedBundleSchemas { bundle_id: String, schemas: Vec<PreparedSchema> };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedApi {
        id: String, method: super::api::ApiMethod, scope: super::api::ApiScope, path: String, description: String,
        #[serde(default, skip_serializing_if = "Option::is_none")] request_schema: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] response_schema: Option<String>,
    };
    #[derive(Clone, Debug, Eq, PartialEq)]
    PreparedBundleApis { bundle_id: String, apis: Vec<PreparedApi> };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedPermissionMode { id: String, title: String, description: String };
    #[derive(Clone, Debug, Eq, PartialEq)]
    PreparedBundlePermissionModes { bundle_id: String, modes: Vec<PreparedPermissionMode> };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedProcessExtension {
        kind: PreparedProcessKind, command: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] timeout_ms: Option<u64>,
    };
    #[derive(Clone, Debug, Eq, PartialEq)]
    PreparedBundleProcess { bundle_id: String, process: PreparedProcessExtension };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    Bundle {
        format_version: u32, identity: BundleIdentity,
        #[serde(default, skip_serializing_if = "Option::is_none")] check: Option<PreparedCheck>,
        #[serde(default, skip_serializing_if = "Option::is_none")] namespace: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] overrides: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] requires: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] default_agent: Option<AgentName>,
        #[serde(default, skip_serializing_if = "BundleToolPlane::is_internal_public")] tool_plane: BundleToolPlane,
        digest: String, agents: Vec<PreparedAgent>, tools: Vec<PreparedResource>, skills: Vec<PreparedResource>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] commands: Vec<PreparedResource>,
        mcp: Vec<PreparedResource>, hooks: Vec<PreparedResource>, extensions: Vec<PreparedResource>,
        #[serde(default, skip_serializing_if = "Option::is_none")] tui: Option<PreparedTuiExtension>,
        schemas: Vec<PreparedSchema>, process: Option<PreparedProcessExtension>,
        #[serde(default, skip_serializing_if = "Option::is_none")] runtime: Option<PreparedRuntime>,
        apis: Vec<PreparedApi>, permission_modes: Vec<PreparedPermissionMode>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] cli: Vec<super::cli::CliCommand>,
    };
}

impl PreparedResource {
    /// Decode this resource's original source bytes for materialization.
    pub fn source_bytes(&self) -> Result<Vec<u8>, base64::DecodeError> {
        use base64::Engine as _;
        match &self.binary_base64 {
            Some(encoded) => base64::engine::general_purpose::STANDARD.decode(encoded),
            None => Ok(self.content.as_bytes().to_vec()),
        }
    }
}

macro_rules! bundle_getters {
    ($($name:ident -> $ret:ty : |$s:ident| $body:expr;)*) => {
        impl Bundle {
            $(
                #[doc = concat!("Accessor for `", stringify!($name), "`.")]
                #[must_use]
                pub fn $name(&self) -> $ret { let $s = self; $body }
            )*
        }
    };
}

bundle_getters! {
    identity -> &BundleIdentity : |s| &s.identity;
    digest -> &str : |s| &s.digest;
    namespace -> &str : |s| s.namespace.as_deref().unwrap_or_else(|| s.identity.id.rsplit('/').next().unwrap_or_default());
    check -> Option<&PreparedCheck> : |s| s.check.as_ref();
    agents -> &[PreparedAgent] : |s| &s.agents;
    tui -> Option<&PreparedTuiExtension> : |s| s.tui.as_ref();
    tools -> &[PreparedResource] : |s| &s.tools;
    skills -> &[PreparedResource] : |s| &s.skills;
    commands -> &[PreparedResource] : |s| &s.commands;
    mcp -> &[PreparedResource] : |s| &s.mcp;
    hooks -> &[PreparedResource] : |s| &s.hooks;
    extensions -> &[PreparedResource] : |s| &s.extensions;
    runtime -> Option<&PreparedRuntime> : |s| s.runtime.as_ref();
    cli -> &[super::cli::CliCommand] : |s| &s.cli;
    overrides -> Option<&str> : |s| s.overrides.as_deref();
    requires -> &[String] : |s| &s.requires;
    default_agent -> Option<&AgentName> : |s| s.default_agent.as_ref();
}

impl Bundle {
    /// Bundle kind exposed to catalogs.
    pub const fn kind(&self) -> PreparedBundleKind {
        PreparedBundleKind::Bundle
    }
    /// Requested tool plane declared by this bundle's manifest.
    #[must_use]
    pub const fn tool_plane(&self) -> BundleToolPlane {
        self.tool_plane
    }
    /// Resources of a selected family.
    pub fn resources(&self, kind: ExportKind) -> &[PreparedResource] {
        match kind {
            ExportKind::Tool => &self.tools,
            ExportKind::Skill => &self.skills,
            ExportKind::Command => &self.commands,
            ExportKind::Mcp => &self.mcp,
            ExportKind::Hook => &self.hooks,
            ExportKind::Extension => &self.extensions,
        }
    }
}
