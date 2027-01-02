//! Two independent choices. The host constructs every prompt, owns the
//! continuation counters and drives the next model request or headless turn.
use super::{
    ending::Narration,
    error::{ModuleBinding, ModuleError},
};
use crate::tool::deadline::{self, Stage};
use futures::future::BoxFuture;
use hya_domain::domain::FinishReason;
use std::sync::Arc;

/// The host supplies the content grant separately from the policy.
#[derive(Clone)]
pub struct Continuation {
    pub policy: Arc<dyn ContinuationPolicy>,
    pub answer_tail: bool,
}

pub trait ContinuationPolicy: Send + Sync {
    fn binding(&self) -> Option<&ModuleBinding> {
        None
    }
    fn after_round<'a>(
        &'a self,
        input: &'a RoundEndInput<'_>,
    ) -> BoxFuture<'a, Result<RoundDecision, ModuleError>>;
    fn after_turn<'a>(
        &'a self,
        input: &'a TurnEndInput<'_>,
    ) -> BoxFuture<'a, Result<TurnDecision, ModuleError>>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RoundDecision {
    Finish,
    RequestCompletion,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TurnDecision {
    Finish,
    CheckCompletion,
    Remind,
    WaitForJobs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EndSignal {
    None,
    Empty,
    Truncated,
    MalformedToolMarkup,
    SpuriousSummary,
    AnnouncesNextStep,
    NoToolRan,
}

impl Narration {
    pub fn signal(&self) -> EndSignal {
        match self {
            Self::Empty => EndSignal::Empty,
            Self::Truncated => EndSignal::Truncated,
            Self::MalformedToolMarkup(_) => EndSignal::MalformedToolMarkup,
            Self::SpuriousSummary => EndSignal::SpuriousSummary,
            Self::Announces(_) => EndSignal::AnnouncesNextStep,
            Self::NoToolRan => EndSignal::NoToolRan,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EndBudget {
    Untimed,
    Normal,
    WrapUp,
    Final,
}

impl EndBudget {
    pub fn current() -> Option<Self> {
        Some(match deadline::current().map(|d| d.stage()) {
            None => Self::Untimed,
            Some(Stage::Normal) => Self::Normal,
            Some(Stage::WrapUp) => Self::WrapUp,
            Some(Stage::Final) => Self::Final,
            Some(Stage::Over) => return None,
        })
    }
}

pub struct EndContext<'a> {
    pub finish: FinishReason,
    pub signal: EndSignal,
    pub budget: EndBudget,
    pub provider: &'a str,
    pub model: &'a str,
    pub agent: &'a str,
    pub depth: u32,
    pub answer_tail: Option<&'a str>,
}

pub struct RoundEndInput<'a> {
    pub context: EndContext<'a>,
    pub has_visible_text: bool,
    pub has_reasoning: bool,
    pub requests_used: u32,
    pub requests_left: u32,
}

impl RoundEndInput<'_> {
    pub(crate) fn builtin(&self) -> RoundDecision {
        if !self.has_visible_text
            && (self.has_reasoning || self.context.finish == FinishReason::Length)
        {
            RoundDecision::RequestCompletion
        } else {
            RoundDecision::Finish
        }
    }
}

pub struct TurnEndInput<'a> {
    pub context: EndContext<'a>,
    pub hook_work: bool,
    pub missing_deliverables: bool,
    pub running_finite_jobs: bool,
    pub known_tool_requested: bool,
    pub reminders_sent: u32,
    pub ignored: u32,
    pub allowed: &'a [TurnDecision],
}
