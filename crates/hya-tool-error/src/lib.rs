//! Shared tool errors used by the tool plane and the native rewrite contract.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Source input for the lockstep native bundle ABI digest.
#[doc(hidden)]
pub const NATIVE_ABI_SOURCE: &[u8] = include_bytes!("lib.rs");

/// Resource operation category used by permission rules and user-facing asks.
///
/// Serialized lowercase in saved-permission rows (`read`, `edit`, …). Bundle-
/// owned capabilities use [`Action::Custom`] (e.g. `Action::custom("lsp")`),
/// preserving exact lowercase wire and saved-grant names.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    /// Invocation-level native tool subject (generic tool call).
    Tool,
    /// Read file/directory contents (`read`, `ls`).
    Read,
    /// Mutate file contents (`write`, `edit`, `apply_patch`).
    Edit,
    /// Path pattern search (`glob`, `find`).
    Glob,
    /// Content regex search (`grep`).
    Grep,
    /// Bash command execution (`bash`).
    Bash,
    /// Agent spawn (`task`).
    Task,
    /// MCP tool call (`mcp__…`).
    Mcp,
    /// HTTP(S) fetch (`webfetch`).
    WebFetch,
    /// Provider-backed web search (`websearch`).
    WebSearch,
    /// Legacy permission action for historical todo tools.
    TodoWrite,
    /// Load a skill by name (`skill`).
    Skill,
    /// Path outside the session workdir trust boundary (never covered by call grant).
    ExternalDirectory,
    /// Extensible bundle-owned action identifier (e.g. `"lsp"`, `"subagent"`).
    Custom(String),
}

impl Action {
    /// Construct an extensible bundle-owned action identifier (normalized to lowercase).
    #[must_use]
    pub fn custom(name: impl Into<String>) -> Self {
        let name = name.into().to_ascii_lowercase();
        match name.as_str() {
            "tool" => Self::Tool,
            "read" => Self::Read,
            "edit" => Self::Edit,
            "glob" => Self::Glob,
            "grep" => Self::Grep,
            "bash" => Self::Bash,
            "task" => Self::Task,
            "mcp" => Self::Mcp,
            "webfetch" => Self::WebFetch,
            "websearch" => Self::WebSearch,
            "todowrite" => Self::TodoWrite,
            "skill" => Self::Skill,
            "externaldirectory" => Self::ExternalDirectory,
            _ => Self::Custom(name),
        }
    }

    /// Canonical lowercase wire and saved-grant identifier for this action.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Tool => "tool",
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Glob => "glob",
            Self::Grep => "grep",
            Self::Bash => "bash",
            Self::Task => "task",
            Self::Mcp => "mcp",
            Self::WebFetch => "webfetch",
            Self::WebSearch => "websearch",
            Self::TodoWrite => "todowrite",
            Self::Skill => "skill",
            Self::ExternalDirectory => "externaldirectory",
            Self::Custom(name) => name.as_str(),
        }
    }
}

impl Serialize for Action {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Action {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if raw.trim().is_empty() {
            return Err(serde::de::Error::custom(
                "permission action identifier must not be empty",
            ));
        }
        Ok(Self::custom(raw))
    }
}

/// Object of a resource-level permission check.
///
/// Flattened via [`Resource::pattern`] for `*` wildcard matching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resource {
    /// Tool name for invocation-level tool subjects.
    Tool(String),
    /// Resolved filesystem path (display form).
    Path(String),
    /// Glob or grep pattern string.
    Glob(String),
    /// Shell command text, or namespaced MCP tool name.
    Command(String),
    /// Agent id (an agent run or spawn target).
    Agent(String),
    /// Fetched URL.
    Url(String),
    /// Web-search query string.
    WebSearch(String),
    /// Skill name.
    Skill(String),
    /// Matches every pattern (`pattern()` → `"*"`); used for whole-action grants.
    Any,
}

impl Resource {
    /// Single string used by the `*` wildcard rule matcher.
    #[must_use]
    pub fn pattern(&self) -> String {
        match self {
            Resource::Tool(s)
            | Resource::Path(s)
            | Resource::Glob(s)
            | Resource::Command(s)
            | Resource::Agent(s)
            | Resource::Url(s)
            | Resource::WebSearch(s)
            | Resource::Skill(s) => s.clone(),
            Resource::Any => "*".to_string(),
        }
    }
}

/// Denial or infrastructure failure from the permission plane.
#[derive(Error, Debug)]
pub enum PermissionError {
    /// Explicit deny or user reject.
    #[error("permission denied: {action:?} on {resource:?}{}", .feedback.as_deref().map_or(String::new(), |f| format!(" — user says: {f}")))]
    Denied {
        /// Action that was refused.
        action: Action,
        /// Resource that was refused.
        resource: Resource,
        /// Optional human feedback from a reject decision.
        feedback: Option<String>,
    },
    /// Ask channel closed or dropped before a reply arrived.
    #[error("permission channel unavailable")]
    Unavailable,
}

/// Failure returned from tool execution and mapped to wire `error.type` strings by the engine.
#[derive(Error, Debug)]
pub enum ToolError {
    /// Caller-supplied arguments failed validation or schema checks.
    #[error("input: {0}")]
    Input(String),
    /// Permission plane denied the call (or ask channel was unavailable).
    #[error(transparent)]
    Permission(#[from] PermissionError),
    /// Filesystem or process I/O failure during the tool body.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// JSON parse/serialize failure for tool input or output.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// Cooperative cancellation via the tool call’s cancellation token.
    #[error("cancelled")]
    Cancelled,
    /// Transient capacity pressure (for example spawn admission overloaded).
    #[error("overloaded: {0}")]
    Overloaded(String),
    /// A tool rejected the call with its own machine-stable error code.
    #[error("{code}: {message}")]
    Coded {
        /// Machine-stable control code.
        code: String,
        /// Bounded diagnostic.
        message: String,
    },
    /// Requested subagent type is not in the caller's authorized roster.
    #[error("UNKNOWN_AGENT_ID: `{agent_id}`")]
    UnknownAgentId {
        /// Agent id that was requested.
        agent_id: String,
    },
    /// Caller is not allowed to spawn the named agent (`can_spawn` / roster).
    #[error("AGENT_SPAWN_NOT_ALLOWED: `{caller}` cannot spawn `{agent_id}`")]
    AgentSpawnNotAllowed {
        /// Calling agent id.
        caller: String,
        /// Target agent id that was refused.
        agent_id: String,
    },
    /// Inline agent overlay used a field the runtime does not support.
    #[error("UNSUPPORTED_INLINE_AGENT_FIELD: `{field}`")]
    UnsupportedInlineAgentField {
        /// Unsupported field name.
        field: &'static str,
    },
    /// Catch-all message mapped to wire type `unknown`.
    #[error("{0}")]
    Other(String),
}

#[cfg(test)]
mod tests {
    use super::{Action, PermissionError, Resource};

    #[test]
    fn custom_action_preserves_wire_names_for_bundle_actions() {
        for name in ["lsp", "subagent"] {
            let action = Action::custom(name);
            assert_eq!(
                serde_json::to_value(&action).ok(),
                Some(serde_json::json!(name))
            );
            assert_eq!(
                serde_json::from_value::<Action>(serde_json::json!(name)).ok(),
                Some(action.clone())
            );
            assert_eq!(action.as_str(), name);
        }
        assert_eq!(Action::custom("read"), Action::Read);
        assert_eq!(Action::custom("READ"), Action::Read);
        assert_eq!(Action::custom("LSP"), Action::custom("lsp"));
        assert_eq!(Action::custom("LSP").as_str(), "lsp");
        assert_eq!(Action::custom("SubAgent").as_str(), "subagent");
        assert!(serde_json::from_value::<Action>(serde_json::json!("")).is_err());

        let denied = PermissionError::Denied {
            action: Action::custom("lsp"),
            resource: Resource::Path("src/main.rs".to_string()),
            feedback: Some("not now".to_string()),
        };
        assert_eq!(
            denied.to_string(),
            "permission denied: Custom(\"lsp\") on Path(\"src/main.rs\") — user says: not now"
        );
    }
}
