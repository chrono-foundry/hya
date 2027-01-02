use super::error::{ModuleBinding, ModuleError};
use futures::future::BoxFuture;
use hya_domain::domain::{
    Message, ModelRef, Part, Role, ToolPartState, ToolSchema, context::ReasoningReplayPolicy,
};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};

/// Select a temporary model view. The host applies the plan before chat.params.
pub trait ContextBuilder: Send + Sync {
    fn binding(&self) -> Option<&ModuleBinding> {
        None
    }

    fn build<'a>(
        &'a self,
        input: &'a ContextInput<'_>,
    ) -> BoxFuture<'a, Result<ContextPlan, ModuleError>>;
}

/// Transport state for a bound external builder. A reference is good for
/// one successor only. No journal or session identifier leaves the host.
pub struct ContextTransfer {
    pub target: [u8; 16],
    pub base: Option<[u8; 16]>,
    pub keep: usize,
    pub replace_prompt: bool,
    pub(crate) retained: AtomicBool,
}

impl ContextTransfer {
    /// Only after a matching terminal reply and clean EOF.
    pub fn confirm_retained(&self) {
        self.retained.store(true, Ordering::Relaxed);
    }
}

pub struct ContextInput<'a> {
    pub transfer: Option<ContextTransfer>,
    pub model: &'a ModelRef,
    pub budget: ContextBudget,
    pub system: &'a str,
    pub tools: &'a [ToolSchema],
    pub units: &'a [ContextUnit<'a>],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextBudget {
    pub max_context: Option<u32>,
    pub overhead_tokens: usize,
    pub reserved_output_tokens: Option<u32>,
}

pub struct ContextUnit<'a> {
    pub unit_ref: u64,
    pub kind: ContextKind,
    pub required: bool,
    pub estimated_tokens: usize,
    pub messages: &'a [ContextMessage<'a>],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextKind {
    Summary,
    HistoryTurn,
    ActiveTurn,
    Notice,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextOrigin {
    Summary,
    User,
    Steering,
    Assistant,
    Notice,
}

/// A rendered batch. Private provider state stays with the original message.
pub struct ContextMessage<'a> {
    pub origin: ContextOrigin,
    pub role: Role,
    /// Zero-based batch within the original transcript row.
    pub batch: usize,
    pub(crate) raw: &'a Message,
    pub(crate) replay: ReasoningReplayPolicy,
    pub(crate) turn: Option<usize>,
    pub(crate) index: usize,
    pub(crate) first_part: u64,
}

pub enum ContextPart<'a> {
    Text(&'a str),
    Reasoning(&'a str),
    Media {
        media_type: &'a str,
        data: &'a str,
        filename: Option<&'a str>,
    },
    Tool {
        name: &'a str,
        state: &'a ToolPartState,
        /// Present only for results the engine can shorten as plain text.
        result_ref: Option<u64>,
    },
}

impl<'a> ContextMessage<'a> {
    /// A message of the active turn for testing a builder. Part `i` has result
    /// reference `first_part + i`. `replay` selects the visible reasoning.
    pub fn new(
        origin: ContextOrigin,
        raw: &'a Message,
        first_part: u64,
        replay: ReasoningReplayPolicy,
    ) -> Self {
        Self {
            origin,
            role: match raw {
                Message::System { .. } => Role::System,
                Message::User { .. } => Role::User,
                Message::Assistant { .. } => Role::Assistant,
            },
            batch: 0,
            raw,
            replay,
            turn: Some(0),
            index: 1,
            first_part,
        }
    }

    pub fn parts(&self) -> impl Iterator<Item = ContextPart<'a>> + '_ {
        let (system, parts): (_, &[Part]) = match self.raw {
            Message::System { content, .. } => (Some(ContextPart::Text(content.as_str())), &[]),
            Message::Assistant { parts, .. } | Message::User { parts, .. } => (None, parts),
        };
        system
            .into_iter()
            .chain(parts.iter().enumerate().filter_map(move |(i, part)| {
                Some(match part {
                    Part::Text { text, .. } => ContextPart::Text(text),
                    Part::Reasoning { text, .. }
                        if self.replay.replays(self.turn, self.index, part) =>
                    {
                        ContextPart::Reasoning(text)
                    }
                    Part::Reasoning { .. } => return None,
                    Part::Media {
                        media_type,
                        data,
                        filename,
                        ..
                    } => ContextPart::Media {
                        media_type,
                        data,
                        filename: filename.as_deref(),
                    },
                    Part::Tool { name, state, .. } => ContextPart::Tool {
                        name: name.as_str(),
                        state,
                        result_ref: matches!(
                            state,
                            ToolPartState::Completed {
                                output: Value::String(_),
                                ..
                            }
                        )
                        .then_some(self.first_part + i as u64),
                    },
                })
            }))
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum ContextPlan {
    Preserve,
    Compose { items: Vec<ContextItem> },
}

#[derive(Debug, Eq, PartialEq)]
pub enum ContextItem {
    Use {
        unit_ref: u64,
        limits: Vec<ResultLimit>,
    },
    Inject {
        text: String,
        sources: Vec<u64>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResultLimit {
    pub result_ref: u64,
    pub max_tokens: usize,
}
