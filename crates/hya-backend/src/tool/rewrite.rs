//! The rewrite contract between the host and a native bundle (ADR-0033): the
//! bundle-implemented [`Rewriter`] and the host services it calls.
//!
//! A rewriter changes the live Context only by appending events through
//! [`SessionLog`]; the host rebuilds the next request from the projection.

use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;
use hya_native_v3_wire::domain::context::ReasoningReplayPolicy;
use hya_native_v3_wire::domain::{Event, Message, MessageId, ModelRef, Projection, SessionId};

use hya_native_v3_wire::domain::context_tokens::TokenAccountingMode;

pub use hya_native_v3_wire::domain::tool_error::ToolError;

/// A session's event log: the projection and batch appends.
pub trait SessionLog: Send + Sync {
    /// The session's current projection.
    fn projection<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Arc<Projection>, ToolError>>;
    /// Append `events` as one batch; the host applies its actor claim and
    /// publishes them.
    fn append<'a>(
        &'a self,
        session: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<(), ToolError>>;
}

/// The messages a round sends for a projection. Only the host can build them:
/// they depend on the turn's agent and on prompt images in its blob store.
pub trait Transcript: Send + Sync {
    /// The request messages `projection` yields for the turn's model.
    fn messages<'a>(
        &'a self,
        projection: &'a Projection,
    ) -> BoxFuture<'a, Result<Vec<Message>, ToolError>>;
}

/// Default effective context window cap (in tokens) for compaction thresholds
/// (`60%` Goal checkpoint = 240K, `80%` automatic rewrite = 320K). Matches the
/// frontier model context sweet spot while leaving hard prompt admission on
/// the model's real `max_context`.
pub const DEFAULT_COMPACT_MAX_CONTEXT: u32 = 400_000;

/// Effective context window (in tokens) used for compaction thresholds.
///
/// - `compact_max_context == 0`: disable the cap and use raw `model_max_context`.
/// - `model_max_context == 0`: fall back to `compact_max_context` (default 400K)
///   so unknown/local models still trigger auto-compaction.
/// - Otherwise: `model_max_context.min(compact_max_context)`.
#[must_use]
pub const fn effective_compact_window(model_max_context: u32, compact_max_context: u32) -> u32 {
    if compact_max_context == 0 {
        model_max_context
    } else if model_max_context == 0 || model_max_context > compact_max_context {
        compact_max_context
    } else {
        model_max_context
    }
}

/// The window of the model a round runs on.
#[derive(Clone, Copy, Debug)]
pub struct ModelWindow {
    /// Context window in tokens.
    pub max_context: u32,
    /// Whether the route reports usage that may anchor token counts.
    pub usage_reporting: bool,
    /// Which reasoning parts the route resends.
    pub reasoning_replay: ReasoningReplayPolicy,
    /// Whether the route encodes tool-result attachments as images.
    pub sends_tool_images: bool,
}

/// Model calls a rewriter makes through the host.
pub trait ModelHost: Send + Sync {
    /// Compact `messages` with `model`'s route-native compaction
    /// (`/responses/compact`), as the marker body to commit; `None` when the
    /// route has none.
    fn compact_window<'a>(
        &'a self,
        model: &'a ModelRef,
        messages: &'a [Message],
    ) -> BoxFuture<'a, Result<Option<String>, ToolError>>;

    /// Summarize folded history into a structured handoff using `model` with
    /// tools disabled. Fail-open: returns `Ok(None)` when summarization is
    /// unavailable or produces no usable handoff.
    fn summarize_window<'a>(
        &'a self,
        _model: &'a ModelRef,
        _system: &'a str,
        _user: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
        Box::pin(async { Ok(None) })
    }
}

/// The two compaction hook points of the host's hook chain.
pub trait CompactionHooks: Send + Sync {
    /// `compaction.before` for an overflow at `tokens`.
    fn before<'a>(&'a self, session: SessionId, tokens: usize) -> BoxFuture<'a, ()>;
    /// `compaction.after` with the committed marker's estimated size.
    fn after<'a>(&'a self, session: SessionId, summary_tokens: usize) -> BoxFuture<'a, ()>;
}

/// The size of the request a round would send against the rewrite threshold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Pressure {
    /// Tokens the request occupies: the larger of the last recorded round's
    /// `prompt + output` and an estimate of the request.
    pub used: u64,
    /// Tokens above which the context is reduced (80% of the window); `0`
    /// for a reduction on request.
    pub threshold: u64,
}

impl Pressure {
    /// Whether the request is over the threshold.
    #[must_use]
    pub fn over(self) -> bool {
        self.used > self.threshold
    }
}

/// What a rewriter sees of the round it runs before.
#[derive(Clone, Copy)]
pub struct RewriteCtx<'a> {
    /// Session being rewritten.
    pub session: SessionId,
    /// The turn's assistant message; for [`Rewriter::rewrite_now`], the
    /// session's newest message.
    pub message: MessageId,
    /// The round's model.
    pub model: &'a ModelRef,
    /// The projection the round would send.
    pub projection: &'a Projection,
    /// The round model's window, when its route advertises one.
    pub window: Option<ModelWindow>,
    /// Estimated tokens of the system prompt and offered tool schemas.
    pub overhead_tokens: usize,
    /// The request's size against the threshold, set by the kernel; `None`
    /// without a window.
    pub pressure: Option<Pressure>,
    /// The session's working directory (spill target).
    pub workdir: &'a Path,
    /// How the host measures window occupancy (`config.yaml`
    /// `context.token_accounting`).
    pub token_accounting: TokenAccountingMode,
    /// The session log.
    pub log: &'a dyn SessionLog,
    /// The turn's transcript builder.
    pub transcript: &'a dyn Transcript,
    /// Side model calls; `None` when the host offers none.
    pub models: Option<&'a dyn ModelHost>,
    /// Compaction hooks; `None` when no hook is active.
    pub hooks: Option<&'a dyn CompactionHooks>,
    /// Whether the `todo` tool is offered in this round; gates the Goal
    /// checkpoint notice.
    pub todo_offered: bool,
}

/// A context-reduction extension a native bundle registers. The kernel calls
/// every extension, in registration order, before its own rewrite.
/// Stateless: everything it needs is in the log or the context.
pub trait Rewriter: Send + Sync {
    /// Runs before every round; reduces only when `cx.pressure` is over the
    /// threshold. `true` when the log changed.
    fn before_round<'a>(&'a self, cx: RewriteCtx<'a>) -> BoxFuture<'a, Result<bool, ToolError>>;
    /// Reduce now, on request (`/summarize`); `true` when the log changed.
    fn rewrite_now<'a>(&'a self, cx: RewriteCtx<'a>) -> BoxFuture<'a, Result<bool, ToolError>>;
}
