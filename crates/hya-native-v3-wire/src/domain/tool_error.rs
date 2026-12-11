//! Shared tool errors used by the tool plane and native rewrite contract.

use serde::{Deserialize, Serialize};
use thiserror::Error;

macro_rules! action_enum {
    ($($var:ident => $name:literal),+ $(,)?) => {
        /// Resource operation category used by permission rules and asks.
        #[derive(Clone, Debug, PartialEq, Eq, Hash)]
        pub enum Action { $(#[doc = concat!("Action `", $name, "`.")] $var,)+ /// Extensible bundle-owned action identifier.
            Custom(String), }
        impl Action {
            /// Construct an action identifier (normalized to lowercase).
            #[must_use]
            pub fn custom(name: impl Into<String>) -> Self {
                let name = name.into().to_ascii_lowercase();
                match name.as_str() { $($name => Self::$var,)+ _ => Self::Custom(name) }
            }
            /// Canonical lowercase wire and saved-grant identifier.
            #[must_use]
            pub fn as_str(&self) -> &str { match self { $(Self::$var => $name,)+ Self::Custom(n) => n.as_str() } }
        }
    };
}
action_enum! {
    Tool => "tool", Read => "read", Edit => "edit", Glob => "glob", Grep => "grep",
    Bash => "bash", Task => "task", Mcp => "mcp", WebFetch => "webfetch",
    WebSearch => "websearch", TodoWrite => "todowrite", Skill => "skill",
    ExternalDirectory => "externaldirectory",
}
impl Serialize for Action {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}
impl<'de> Deserialize<'de> for Action {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        if raw.trim().is_empty() {
            return Err(serde::de::Error::custom(
                "permission action identifier must not be empty",
            ));
        }
        Ok(Self::custom(raw))
    }
}

macro_rules! resource_enum {
    ($($var:ident),+ $(,)?) => {
        /// Object of a resource-level permission check.
        #[derive(Clone, Debug, PartialEq, Eq)]
        pub enum Resource { $(#[doc = concat!("Resource `", stringify!($var), "`.")] $var(String),)+ /// Matches every pattern (`"*"`).
            Any, }
        impl Resource {
            /// Single string used by the `*` wildcard rule matcher.
            #[must_use]
            pub fn pattern(&self) -> String { match self { $(Self::$var(s) => s.clone(),)+ Self::Any => "*".to_string() } }
        }
    };
}
resource_enum!(Tool, Path, Glob, Command, Agent, Url, WebSearch, Skill);

/// Denial or infrastructure failure from the permission plane.
#[derive(Error, Debug)]
pub enum PermissionError {
    /// Explicit deny or user reject.
    #[error(
        "permission denied: {action:?} on {resource:?}{}{}",
        .reason.as_deref().map_or(String::new(), |r| format!(" — {r}")),
        .feedback.as_deref().map_or(String::new(), |f| format!(" — user says: {f}"))
    )]
    Denied {
        /// Refused action.
        action: Action,
        /// Refused resource.
        resource: Resource,
        /// Optional policy explanation.
        reason: Option<String>,
        /// Optional human feedback.
        feedback: Option<String>,
    },
    /// Ask queue closed or dropped before a reply arrived.
    #[error("permission channel unavailable")]
    Unavailable,
}

/// Failure returned from tool execution.
#[derive(Error, Debug)]
pub enum ToolError {
    /// Invalid arguments.
    #[error("input: {0}")]
    Input(String),
    /// Permission denied or unavailable.
    #[error(transparent)]
    Permission(#[from] PermissionError),
    /// I/O failure.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// JSON failure.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// Cooperative cancellation.
    #[error("cancelled")]
    Cancelled,
    /// Transient capacity pressure.
    #[error("overloaded: {0}")]
    Overloaded(String),
    /// Machine-stable control error.
    #[error("{code}: {message}")]
    Coded {
        /// Machine-stable control code.
        code: String,
        /// Bounded diagnostic.
        message: String,
    },
    /// Unknown agent id.
    #[error("UNKNOWN_AGENT_ID: `{agent_id}`")]
    UnknownAgentId {
        /// Requested agent id.
        agent_id: String,
    },
    /// Caller cannot spawn target agent.
    #[error("AGENT_SPAWN_NOT_ALLOWED: `{caller}` cannot spawn `{agent_id}`")]
    AgentSpawnNotAllowed {
        /// Calling agent id.
        caller: String,
        /// Refused target agent id.
        agent_id: String,
    },
    /// Unsupported inline agent overlay field.
    #[error("UNSUPPORTED_INLINE_AGENT_FIELD: `{field}`")]
    UnsupportedInlineAgentField {
        /// Unsupported field name.
        field: &'static str,
    },
    /// Catch-all message.
    #[error("{0}")]
    Other(String),
}
