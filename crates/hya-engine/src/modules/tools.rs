//! A selector may keep or remove optional declarations for one turn.
use super::error::{ModuleBinding, ModuleError};
use futures::future::BoxFuture;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolRef(pub u32);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolCodeMode {
    Disabled,
    Shared,
    Exclusive,
}

pub struct ToolCandidate<'a> {
    pub tool_ref: ToolRef,
    pub name: &'a str,
    pub description: &'a str,
    pub estimated_tokens: u64,
}

pub struct ToolSelectionInput<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub agent: &'a str,
    pub depth: u32,
    pub interactive: bool,
    pub actions: bool,
    pub code_mode: ToolCodeMode,
    pub window_tokens: Option<u64>,
    pub candidates: &'a [ToolCandidate<'a>],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolSelection {
    Preserve,
    Select(Vec<ToolRef>),
}

pub trait ToolSelector: Send + Sync {
    fn binding(&self) -> Option<&ModuleBinding> {
        None
    }
    fn select<'a>(
        &'a self,
        input: &'a ToolSelectionInput<'_>,
    ) -> BoxFuture<'a, Result<ToolSelection, ModuleError>>;
}
