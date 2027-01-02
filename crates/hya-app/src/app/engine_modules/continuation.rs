//! Both endpoints share the same host grant and serving instance.
use super::{ContinuationRpc, wire::continuation as wire};
use futures::future::BoxFuture;
use hya_domain::domain::FinishReason;
use hya_engine::modules::{
    ContinuationPolicy, EndBudget, EndContext, EndSignal, ModuleBinding, ModuleError,
    RoundDecision, RoundEndInput, TurnDecision, TurnEndInput,
};

fn context(c: &EndContext<'_>) -> Result<wire::EndContext, ModuleError> {
    let finish = match c.finish {
        FinishReason::Stop => wire::Finish::Stop,
        FinishReason::Length => wire::Finish::Length,
        _ => return Err(ModuleError::InvalidDecision),
    };
    let signal = match c.signal {
        EndSignal::None => wire::Signal::None,
        EndSignal::Empty => wire::Signal::Empty,
        EndSignal::Truncated => wire::Signal::Truncated,
        EndSignal::MalformedToolMarkup => wire::Signal::MalformedToolMarkup,
        EndSignal::SpuriousSummary => wire::Signal::SpuriousSummary,
        EndSignal::AnnouncesNextStep => wire::Signal::AnnouncesNextStep,
        EndSignal::NoToolRan => wire::Signal::NoToolRan,
    };
    let budget = match c.budget {
        EndBudget::Untimed => wire::Budget::Untimed,
        EndBudget::Normal => wire::Budget::Normal,
        EndBudget::WrapUp => wire::Budget::WrapUp,
        EndBudget::Final => wire::Budget::Final,
    };
    Ok(wire::EndContext {
        finish: finish as i32,
        signal: signal as i32,
        budget: budget as i32,
        provider: c.provider.into(),
        model: c.model.into(),
        agent: c.agent.into(),
        depth: c.depth,
        answer_tail: c.answer_tail.map(str::to_owned),
    })
}

fn action(d: TurnDecision) -> wire::TurnAction {
    match d {
        TurnDecision::Finish => wire::TurnAction::TurnFinish,
        TurnDecision::CheckCompletion => wire::TurnAction::CheckCompletion,
        TurnDecision::Remind => wire::TurnAction::Remind,
        TurnDecision::WaitForJobs => wire::TurnAction::WaitForJobs,
    }
}

impl ContinuationPolicy for ContinuationRpc {
    fn binding(&self) -> Option<&ModuleBinding> {
        Some(&self.round.binding)
    }

    fn after_round<'a>(
        &'a self,
        input: &'a RoundEndInput<'_>,
    ) -> BoxFuture<'a, Result<RoundDecision, ModuleError>> {
        Box::pin(async move {
            let request = wire::RoundEndInput {
                context: Some(context(&input.context)?),
                has_visible_text: input.has_visible_text,
                has_reasoning: input.has_reasoning,
                requests_used: input.requests_used,
                requests_left: input.requests_left,
            };
            let reply: wire::RoundDecision = self.round.call(request, None).await?;
            match reply.action() {
                wire::RoundAction::RoundFinish => Ok(RoundDecision::Finish),
                wire::RoundAction::RequestCompletion => Ok(RoundDecision::RequestCompletion),
                wire::RoundAction::RoundUnspecified => Err(ModuleError::InvalidDecision),
            }
        })
    }

    fn after_turn<'a>(
        &'a self,
        input: &'a TurnEndInput<'_>,
    ) -> BoxFuture<'a, Result<TurnDecision, ModuleError>> {
        Box::pin(async move {
            let request = wire::TurnEndInput {
                context: Some(context(&input.context)?),
                hook_work: input.hook_work,
                missing_deliverables: input.missing_deliverables,
                running_finite_jobs: input.running_finite_jobs,
                known_tool_requested: input.known_tool_requested,
                reminders_sent: input.reminders_sent,
                ignored: input.ignored,
                allowed: input.allowed.iter().map(|&d| action(d) as i32).collect(),
            };
            let reply: wire::TurnDecision = self.round.call_on(&self.turn, request, None).await?;
            input
                .allowed
                .iter()
                .copied()
                .find(|&d| action(d) as i32 == reply.action)
                .ok_or(ModuleError::InvalidDecision)
        })
    }
}
