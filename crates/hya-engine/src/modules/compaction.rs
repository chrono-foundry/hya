//! Automatic pressure decisions use token counts only. History stays with
//! the host until the last rewriter has had a chance to relieve pressure.
use super::error::ModuleError;
use futures::future::BoxFuture;
use hya_domain::domain::{
    ModelRef, context::ReasoningReplayPolicy, context_tokens::TokenAccountingMode,
};

pub trait Compaction: Send + Sync {
    fn decide<'a>(
        &'a self,
        input: &'a CompactionInput<'_>,
    ) -> BoxFuture<'a, Result<CompactionDecision, ModuleError>>;
}

pub struct CompactionInput<'a> {
    pub model: &'a ModelRef,
    pub window: CompactionWindow,
    /// Includes overhead and any applicable last reported usage floor.
    pub used: u64,
    pub overhead_tokens: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct CompactionWindow {
    pub effective_tokens: u32,
    pub physical_tokens: Option<u32>,
    pub accounting: TokenAccountingMode,
    pub usage_reporting: bool,
    pub reasoning_replay: ReasoningReplayPolicy,
    pub sends_tool_images: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompactionDecision {
    /// Compact only when usage strictly exceeds this number of tokens.
    pub compact_above: u64,
    /// Allow a goal reminder at or above this point. None disables it.
    pub checkpoint_at: Option<u64>,
}

impl CompactionDecision {
    pub(crate) fn validate(self, window: u32) -> Result<Self, ModuleError> {
        let limit = u64::from(window);
        if self.compact_above > limit || self.checkpoint_at.is_some_and(|n| n > limit) {
            return Err(ModuleError::InvalidDecision);
        }
        Ok(self)
    }
}

pub struct BuiltinCompaction;

impl BuiltinCompaction {
    pub(crate) fn thresholds(effective_tokens: u32) -> CompactionDecision {
        let window = u64::from(effective_tokens);
        CompactionDecision {
            compact_above: window * 4 / 5,
            checkpoint_at: Some((window * 3).div_ceil(5)),
        }
    }
}

impl Compaction for BuiltinCompaction {
    fn decide<'a>(
        &'a self,
        input: &'a CompactionInput<'_>,
    ) -> BoxFuture<'a, Result<CompactionDecision, ModuleError>> {
        Box::pin(async move { Ok(Self::thresholds(input.window.effective_tokens)) })
    }
}
