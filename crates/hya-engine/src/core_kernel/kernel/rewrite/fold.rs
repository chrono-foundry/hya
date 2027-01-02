//! Host side of the bounded summary exchange. Only the host can bill a
//! request, commit the marker or translate a cut into durable event ids.
use super::{
    super::round::system_message_events,
    snapshot::{Removal, Snapshot},
};
use crate::{
    modules::{
        BuiltinCompaction, CompactionModule, CompactionWindow, FoldAttempt, FoldCut, FoldDecision,
        FoldInput, FoldTrigger, ModuleBinding, ModuleError,
    },
    tool::rewrite::{ModelHost, Pressure, SessionLog, ToolError},
};
use hya_domain::domain::{
    CompactionStrategy, Event, MessageId, ModelRef, Projection, SessionId, UsagePurpose,
    context_tokens::TokenAccounting,
};
use tokio_util::sync::CancellationToken;

pub(in crate::core_kernel::kernel) struct FoldHost<'a> {
    pub session: SessionId,
    pub model: &'a ModelRef,
    pub window: Option<CompactionWindow>,
    pub pressure: Option<Pressure>,
    pub overhead_tokens: usize,
    pub todo_offered: bool,
    pub trigger: FoldTrigger,
    pub module: Option<&'a CompactionModule>,
    pub models: Option<&'a dyn ModelHost>,
    pub log: &'a dyn SessionLog,
    pub cancel: Option<&'a CancellationToken>,
}

fn problem(error: ModuleError) -> ToolError {
    match error {
        ModuleError::Cancelled => ToolError::Cancelled,
        other => ToolError::Other(format!("compaction plan: {other}")),
    }
}

fn invalid() -> ToolError {
    ToolError::Other("compaction plan: invalid module decision".into())
}

impl FoldHost<'_> {
    pub(super) fn input<'a>(
        &'a self,
        snapshot: &'a Snapshot<'_>,
        attempts: &'a [FoldAttempt],
    ) -> FoldInput<'a> {
        FoldInput {
            trigger: self.trigger,
            model: self.model,
            window: self.window,
            pressure: self.pressure,
            overhead_tokens: self.overhead_tokens,
            todo_offered: self.todo_offered,
            todos: snapshot
                .projection
                .session
                .todos
                .as_deref()
                .unwrap_or_default(),
            history: &snapshot.history,
            current_ref: snapshot.current_ref,
            cuts: &snapshot.cuts,
            previous_summary: snapshot.previous.as_deref(),
            file_facts: &snapshot.files,
            prior_users: &snapshot.prior_users,
            prior_edits: &snapshot.prior_edits,
            attempts,
        }
    }

    fn active(&self) -> Result<(), ToolError> {
        if self.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(ToolError::Cancelled);
        }
        self.module
            .map_or(Ok(()), CompactionModule::check)
            .map_err(problem)
    }

    async fn check(&self, original: &Projection) -> Result<(), ToolError> {
        self.active()?;
        let live = self.log.projection(self.session).await?;
        // Usage recorded for this fold has no message. It advances last_seq
        // without changing the cut table, transcript, or selected route.
        if !std::ptr::eq(live.as_ref(), original)
            && (live.session.messages != original.session.messages
                || live.session.todos != original.session.todos
                || live.session.revert != original.session.revert
                || live.session.model != original.session.model
                || live.session.agent != original.session.agent
                || live.extensions.get("hya.steer") != original.extensions.get("hya.steer"))
        {
            return Err(ToolError::Other("compaction plan: history changed".into()));
        }
        self.active()
    }

    async fn summarize(&self, system: String, user: String) -> Result<Option<String>, ToolError> {
        if let Some(limit) = self.window.and_then(|w| w.physical_tokens) {
            let accounting = TokenAccounting::default();
            let t = accounting.tokenizer();
            if t.count_text(&system).saturating_add(t.count_text(&user)) >= limit as usize {
                return Err(invalid());
            }
        }
        let Some(models) = self.models else {
            return Ok(None);
        };
        let price = models.model_cost(self.model);
        let mut tokens = None;
        self.active()?;
        // The host bills this request. Losing the planner or its grant must not
        // discard a paid summary, so check them once its usage is recorded.
        let text = tokio::select! {
            biased;
            () = super::super::round::wait_preempt(self.cancel) => Err(ToolError::Cancelled),
            // Starting a request can have effects even before its first poll.
            result = async { models.summarize_window(self.model, system, user, &mut tokens).await } => result,
        };
        if let Some(tokens) = tokens.filter(|t| !t.is_zero()) {
            // A later decision can fail, return NoChange, or never arrive.
            // Settle reported usage before waiting on it.
            self.log
                .append(
                    self.session,
                    vec![Event::UsageRecorded {
                        session: self.session,
                        message: None,
                        step: None,
                        model: self.model.clone(),
                        purpose: UsagePurpose::Compaction,
                        tokens,
                        cost: price.and_then(|p| p.usd_for(tokens)),
                    }],
                )
                .await?;
        }
        self.active()?;
        Ok(text?.filter(|t| !t.trim().is_empty()).map(|t| {
            if t.trim().len() == t.len() {
                t
            } else {
                t.trim().to_owned()
            }
        }))
    }

    pub async fn execute(
        &self,
        snapshot: &Snapshot<'_>,
    ) -> Result<Option<(u32, usize)>, ToolError> {
        let call = self.module.and_then(CompactionModule::binding);
        self.active()?;
        let mut recovered = None;
        let result = self.apply(snapshot, call, &mut recovered).await;
        if let (Some(error), Some(call)) = (recovered, call) {
            let notice = call.notice(self.session, "compaction", error, result.is_ok());
            self.log.append(self.session, vec![notice]).await?;
        }
        result
    }

    async fn apply(
        &self,
        snapshot: &Snapshot<'_>,
        call: Option<&ModuleBinding>,
        recovered: &mut Option<ModuleError>,
    ) -> Result<Option<(u32, usize)>, ToolError> {
        let mut attempts = Vec::new();
        let mut exchange = match self.module {
            Some(CompactionModule::External(m)) => Some(m.open_plan()),
            _ => None,
        };
        loop {
            self.active()?;
            let input = self.input(snapshot, &attempts);
            let planned = {
                let plan = match (&mut exchange, self.module) {
                    (Some(io), _) => Some(io.plan(&input)),
                    (None, Some(CompactionModule::Direct(m))) => Some(m.plan(&input)),
                    // No module, or an external planner that already failed.
                    (None, _) => None,
                };
                match plan {
                    None => None,
                    Some(plan) => Some(tokio::select! {
                        biased;
                        () = super::super::round::wait_preempt(self.cancel) => return Err(ToolError::Cancelled),
                        err = ModuleBinding::interrupted(call) => return Err(problem(err)),
                        result = plan => result,
                    }),
                }
            };
            self.active()?;
            let decision = match planned {
                None => BuiltinCompaction::fold(&input).map_err(|_| invalid())?,
                Some(Ok(decision)) => decision,
                Some(Err(e)) if attempts.is_empty() && call.is_some_and(|c| c.may_fallback(e)) => {
                    exchange = None;
                    self.check(snapshot.projection).await?;
                    *recovered = Some(e);
                    continue;
                }
                Some(Err(e)) => return Err(problem(e)),
            };
            let cut = |r: u64| -> Result<FoldCut, ToolError> {
                input
                    .cuts
                    .iter()
                    .copied()
                    .find(|c| c.cut_ref == r)
                    .ok_or_else(invalid)
            };
            match decision {
                FoldDecision::NoChange => {
                    self.check(snapshot.projection).await?;
                    return Ok(None);
                }
                FoldDecision::NeedSummary {
                    cut_ref,
                    system,
                    user,
                } => {
                    cut(cut_ref)?;
                    if self.trigger == FoldTrigger::Model
                        || attempts.len() >= 2
                        || attempts.last().is_some_and(|a| cut_ref <= a.cut_ref)
                        || user.trim().is_empty()
                    {
                        return Err(invalid());
                    }
                    self.check(snapshot.projection).await?;
                    let text = self.summarize(system, user).await?;
                    attempts.push(FoldAttempt { cut_ref, text });
                }
                FoldDecision::Fold { cut_ref, content } => {
                    let cut = cut(cut_ref)?;
                    let body = input.marker(cut, &content).map_err(|_| invalid())?;
                    let removal = snapshot.removal(cut);
                    let count = removal.count;
                    let tokens = body.len() / 4;
                    self.check(snapshot.projection).await?;
                    self.log
                        .append(
                            self.session,
                            events(self.session, self.pressure, removal, body),
                        )
                        .await?;
                    return Ok(Some((count, tokens)));
                }
            }
        }
    }
}

pub(super) fn events(
    session: SessionId,
    pressure: Option<Pressure>,
    removal: Removal,
    body: String,
) -> Vec<Event> {
    let (input_tokens_est, threshold) = pressure.map_or((0, 0), |p| (p.used, p.threshold));
    let message = MessageId::new();
    let mut events = system_message_events(session, message, body);
    events.push(Event::ContextCompacted {
        session,
        message,
        strategy: CompactionStrategy::Rewrite,
        from_message: removal.from,
        to_message: removal.to,
        folded_count: removal.count,
        input_tokens_est,
        threshold,
        step_cut: removal.step_cut,
    });
    events
}
