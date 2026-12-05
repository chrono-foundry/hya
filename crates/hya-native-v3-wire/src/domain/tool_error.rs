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

pub_enum! {
    #[derive(Error, Debug)]
    PermissionError {
        #[error("permission denied: {action:?} on {resource:?}{}", .feedback.as_deref().map_or(String::new(), |f| format!(" — user says: {f}")))]
        Denied { action: Action, resource: Resource, feedback: Option<String> },
        #[error("permission channel unavailable")] Unavailable,
    };
    #[derive(Error, Debug)]
    ToolError {
        #[error("input: {0}")] Input(String),
        #[error(transparent)] Permission(#[from] PermissionError),
        #[error("io: {0}")] Io(#[from] std::io::Error),
        #[error("json: {0}")] Json(#[from] serde_json::Error),
        #[error("cancelled")] Cancelled,
        #[error("overloaded: {0}")] Overloaded(String),
        #[error("{code}: {message}")] Coded { code: String, message: String },
        #[error("UNKNOWN_AGENT_ID: `{agent_id}`")] UnknownAgentId { agent_id: String },
        #[error("AGENT_SPAWN_NOT_ALLOWED: `{caller}` cannot spawn `{agent_id}`")] AgentSpawnNotAllowed { caller: String, agent_id: String },
        #[error("UNSUPPORTED_INLINE_AGENT_FIELD: `{field}`")] UnsupportedInlineAgentField { field: &'static str },
        #[error("{0}")] Other(String),
    };
}
