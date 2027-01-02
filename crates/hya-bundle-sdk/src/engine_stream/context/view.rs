//! The authorized view and the builder's decision, independent of transfer state.
use crate::engine::context::{build_request as req, build_response as resp};
use std::sync::Arc;

/// One call. References are valid only until its decision.
pub struct Input {
    /// Model, token budget and counts.
    pub begin: req::Begin,
    /// Complete prompt at build time.
    pub prompt: Arc<Prompt>,
    /// Indivisible groups in transcript order.
    pub units: Vec<Unit>,
}

/// System and tool definitions before chat.params.
pub struct Prompt {
    /// System text including project instructions.
    pub system: String,
    /// Visible tool schemas.
    pub tools: Vec<req::Tool>,
}

/// One group of messages that can only move together.
pub struct Unit {
    /// Reference, kind, requirement and estimated size.
    pub info: req::Unit,
    /// Original rendered batches.
    pub messages: Vec<Batch>,
}

/// A single rendered batch.
pub struct Batch {
    /// Origin, role, batch number and references in text-result order.
    pub layout: req::Layout,
    /// Authorized content, excluding provider-private state.
    pub parts: Arc<[Part]>,
}

/// A complete part. JSON fields retain their encoded representation.
pub enum Part {
    /// Ordinary UTF-8 text.
    Text(String),
    /// Replayable reasoning only.
    Reasoning(String),
    /// MIME type, optional name and original inline data or reference.
    Media(req::Media, String),
    /// Call and its corresponding result.
    Tool(req::Call, Outcome),
}

/// The result as presented on this turn.
pub enum Outcome {
    /// Pending or running.
    Pending,
    /// Eligible for a token limit.
    Text(String),
    /// Structured output.
    Json(Vec<u8>),
    /// Error message. Any structured details are in the call.
    Error(String),
}

/// A temporary context decision.
pub enum Plan {
    /// Keep the original request.
    Preserve,
    /// Reuse or insert material in this order.
    Compose(Vec<Item>),
}

/// One placement in an ordered plan.
pub enum Item {
    /// Keep the original group and optionally limit plain-text tool results.
    Use(resp::Use),
    /// Reference material attributed to this bundle.
    Inject(resp::Inject),
}
