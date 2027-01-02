use std::{path::Path, sync::Arc};

use super::ToolContract;
use futures::future::BoxFuture;
use hya_domain::domain::{
    Event, Message, MessageId, ModelRef, Projection, SessionId, TokenUsage,
    context::ReasoningReplayPolicy, context_tokens::TokenAccountingMode,
};

pub use hya_domain::domain::tool_error::ToolError;

pub const DEFAULT_COMPACT_MAX_CONTEXT: u32 = 400_000;

pub const fn effective_compact_window(model: u32, cap: u32) -> u32 {
    if cap == 0 || (model != 0 && model <= cap) {
        model
    } else {
        cap
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ModelWindow {
    pub max_context: u32,
    pub usage_reporting: bool,
    pub reasoning_replay: ReasoningReplayPolicy,
    pub sends_tool_images: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Pressure {
    pub used: u64,
    pub threshold: u64,
}
pub type Contracts<'a> = &'a (dyn Fn(&str) -> Option<Arc<ToolContract>> + Sync);

#[derive(Clone, Copy)]
pub struct RewriteCtx<'a> {
    pub session: SessionId,
    pub message: MessageId,
    pub model: &'a ModelRef,
    pub projection: &'a Projection,
    pub window: Option<ModelWindow>,
    pub overhead_tokens: usize,
    pub pressure: Option<Pressure>,
    pub workdir: &'a Path,
    pub token_accounting: TokenAccountingMode,
    pub log: &'a dyn SessionLog,
    pub transcript: &'a dyn Transcript,
    pub models: Option<&'a dyn ModelHost>,
    pub hooks: Option<&'a dyn CompactionHooks>,
    pub todo_offered: bool,
    /// The contract of the tool that has a name now, to read its past calls.
    pub contracts: Contracts<'a>,
}

impl Pressure {
    pub fn over(self) -> bool {
        self.used > self.threshold
    }
}

pub trait SessionLog: Send + Sync {
    fn projection<'a>(&'a self, s: SessionId) -> BoxFuture<'a, Result<Arc<Projection>, ToolError>>;
    fn append<'a>(&'a self, s: SessionId, e: Vec<Event>) -> BoxFuture<'a, Result<(), ToolError>>;
}
pub trait Transcript: Send + Sync {
    fn messages<'a>(&'a self, p: &'a Projection) -> BoxFuture<'a, Result<Vec<Message>, ToolError>>;
}
pub trait ModelHost: Send + Sync {
    fn compact_window<'a>(
        &'a self,
        m: &'a ModelRef,
        msgs: &'a [Message],
    ) -> BoxFuture<'a, Result<Option<String>, ToolError>>;
    fn model_cost(&self, _model: &ModelRef) -> Option<hya_model::provider::ModelCost> {
        None
    }
    /// Transfer the prompts to the provider. Set reported usage as soon as
    /// it arrives, even if the caller stops waiting before the stream ends.
    fn summarize_window<'a>(
        &'a self,
        _: &'a ModelRef,
        _system: String,
        _user: String,
        _reported: &'a mut Option<TokenUsage>,
    ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
        Box::pin(async { Ok(None) })
    }
}
/// Dropped when the compaction that `CompactionHooks::before` announced ends:
/// before `after` runs, or when the rewrite fails or its future is dropped.
pub type CompactionEnd<'a> = Box<dyn Send + 'a>;
pub trait CompactionHooks: Send + Sync {
    fn before<'a>(
        &'a self,
        s: SessionId,
        tokens: usize,
        manual: bool,
    ) -> BoxFuture<'a, CompactionEnd<'a>>;
    fn after<'a>(&'a self, s: SessionId, summary_tokens: usize) -> BoxFuture<'a, ()>;
}
pub trait Rewriter: Send + Sync {
    fn before_round<'a>(&'a self, cx: RewriteCtx<'a>) -> BoxFuture<'a, Result<bool, ToolError>>;
    fn rewrite_now<'a>(&'a self, cx: RewriteCtx<'a>) -> BoxFuture<'a, Result<bool, ToolError>>;
}
