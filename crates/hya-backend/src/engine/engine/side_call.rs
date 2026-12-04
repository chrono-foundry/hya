//! One-off model calls an agent makes outside a turn
//! (`HostCatalogReader::agent_call_options`): its prompt, model, and reasoning.

use hya_native_v3_wire::domain::ModelRef;
use hya_provider::ReasoningEffort;

/// Prompt, model, and reasoning of one side call; `None` fields leave the
/// caller's fallback in place.
#[derive(Clone, Debug, Default)]
pub struct SideCallOptions {
    /// System prompt of the call.
    pub system: Option<String>,
    /// Model of the call; the caller's fallback when `None`.
    pub model: Option<ModelRef>,
    /// Reasoning effort for capable models.
    pub reasoning: Option<ReasoningEffort>,
}
