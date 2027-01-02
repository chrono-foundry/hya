//! The kernel has already ruled out tool calls, deadline cuts, failed
//! streams and terminal refusals before asking about a completed step.
use super::{
    CoreError, EngineHarness, FinishReason, Harness, MessageId, PartProjection, Stage, deadline,
    kernel, split_effort,
};
use crate::modules::{
    EndBudget, EndContext, EndSignal, RoundDecision, RoundEndInput, answer_tail, classify_ending,
};

impl EngineHarness<'_> {
    pub(super) fn served_ids(&self) -> Result<(&str, &str), CoreError> {
        let opened = self
            .s
            .opened
            .as_ref()
            .ok_or_else(|| CoreError::Invalid("missing served model".into()))?;
        let route = self
            .routes
            .cached(&opened.model)
            .ok_or_else(|| CoreError::Invalid("missing served route".into()))?;
        let base = split_effort(&opened.model).0;
        let (provider, model) = base.split_once('/').unwrap_or((route.provider_id(), base));
        Ok((provider, model))
    }

    pub(super) fn continuation_revoked(&self) -> bool {
        self.modules
            .continuation
            .as_ref()
            .and_then(|c| c.policy.binding())
            .is_some_and(|b| b.revoked.is_cancelled())
    }

    pub(super) async fn complete_round(&mut self) -> Result<bool, CoreError> {
        let proj = self.engine.store.read_projection_core(self.session).await?;
        let parts = proj
            .session
            .messages
            .iter()
            .rev()
            .find(|r| r.id == self.message)
            .and_then(|r| r.parts.get(r.last_step_start.unwrap_or(0)..))
            .unwrap_or_default();
        let visible = parts
            .iter()
            .any(|p| matches!(p, PartProjection::Text{text,..} if !text.trim().is_empty()));
        let selected = self.tc.modules.continuation.as_ref();
        if selected.is_none() && visible {
            self.s.completions = 0;
            return Ok(false);
        }
        let reasoning = self.s.reasoning_tokens.is_some_and(|n| n > 0)
            || parts.iter().any(
                |p| matches!(p, PartProjection::Reasoning{text,..} if !text.trim().is_empty()),
            );
        let truncated = self.s.last_finish == Some(FinishReason::Length);
        if (!visible && !reasoning && !truncated)
            || self.s.completions >= kernel::EMPTY_TURN_NOTICES
            || self.cancel.is_cancelled()
            || deadline::current().is_some_and(|d| d.stage() >= Stage::Final)
        {
            return Ok(false);
        }
        let mut signal = EndSignal::Empty;
        if let Some(selection) = selected {
            let finish = if truncated {
                FinishReason::Length
            } else {
                FinishReason::Stop
            };
            let Some(kind) = classify_ending(parts, finish) else {
                self.s.completions = 0;
                return Ok(false);
            };
            let Some(budget) = EndBudget::current().filter(|b| *b != EndBudget::Final) else {
                return Ok(false);
            };
            signal = kind.signal();
            // No model or tool is running while the policy is pending.
            self.s.step_permit = None;
            if self.continuation_revoked() {
                return Err(CoreError::Invalid("continuation grant revoked".into()));
            }
            let (provider, model) = self.served_ids()?;
            let input = RoundEndInput {
                context: EndContext {
                    finish,
                    signal,
                    budget,
                    provider,
                    model,
                    agent: &self.stable_id,
                    depth: self.depth,
                    answer_tail: if selection.answer_tail {
                        answer_tail(parts)
                    } else {
                        None
                    },
                },
                has_visible_text: visible,
                has_reasoning: reasoning,
                requests_used: self.s.completions as u32,
                requests_left: (kernel::EMPTY_TURN_NOTICES - self.s.completions) as u32,
            };
            let policy = &selection.policy;
            let preempt = self.sampling_preempt();
            let until_final =
                deadline::current().map(|d| d.remaining().saturating_sub(d.final_window()));
            let choice = tokio::select! {
                biased;
                () = kernel::wait_preempt(preempt.as_ref()) => return Ok(false),
                () = async {
                    if let Some(left) = until_final {tokio::time::sleep(left).await;}
                    else { std::future::pending().await }
                } => return Ok(false),
                result = self.tc.decide(
                    "continuation",
                    policy.binding(),
                    policy.after_round(&input),
                    || input.builtin(),
                ) => result?,
            };
            if choice == RoundDecision::Finish {
                return Ok(false);
            }
            self.validate().await?;
            if self.cancel.is_cancelled()
                || preempt.is_some_and(|t| t.is_cancelled())
                || deadline::current().is_some_and(|d| d.stage() >= Stage::Final)
            {
                return Ok(false);
            }
            if self.continuation_revoked() {
                return Err(CoreError::Invalid("continuation grant revoked".into()));
            }
        }
        let events = if visible {
            let text = match signal {
                EndSignal::Truncated => {
                    "Your previous answer reached its output limit. Continue from where it stopped without repeating completed work."
                }
                EndSignal::MalformedToolMarkup => {
                    "The tool markup in your last answer did not execute. Use the structured tool-calling interface for the intended call."
                }
                _ => {
                    "Continue the remaining work now, or give your final answer if the task is complete."
                }
            };
            kernel::round::system_message_events(self.session, MessageId::new(), text.into())
        } else {
            let todo = kernel::tools::is_offered(self.offered_tools(), kernel::tools::TODO);
            kernel::empty_turn_events(self.session, parts, self.s.output_tokens, todo)
        };
        drop(proj);
        self.emit_batch(events).await?;
        self.s.completions += 1;
        Ok(true)
    }
}
