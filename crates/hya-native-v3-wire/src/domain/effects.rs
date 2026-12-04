//! Declared effect classes and selectors for contributed tools. The host
//! resolves selectors against call input; declarations never grant permission.

use serde::{Deserialize, Serialize};

/// Semantic class of a call's effects.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectClass {
    /// Reads without mutating workspace or session state.
    ReadOnly,
    /// Writes files in the workspace.
    WorkspaceWrite,
    /// Runs a program with effects that may extend beyond the workspace.
    ProcessExec,
    /// Communicates with an external service.
    NetworkExternal,
    /// Changes session or turn state.
    SessionControl,
    /// Performs a change that cannot be undone by the host.
    Irreversible,
}

/// Whether a call may overlap other calls with disjoint effects.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Exclusivity {
    /// May overlap calls with compatible resource access.
    Concurrent,
    /// Requires exclusive execution.
    Exclusive,
}

/// Declarative effects for a contributed tool. Selectors are JSON pointers
/// into the call input, each selecting a single filesystem path string.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EffectSelector {
    /// Semantic effect class.
    pub effect_class: EffectClass,
    /// An explicit ordering requirement, subject to the class's safety floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusivity: Option<Exclusivity>,
    /// JSON pointers selecting paths the tool reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_set: Vec<String>,
    /// JSON pointers selecting paths the tool writes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_set: Vec<String>,
}
