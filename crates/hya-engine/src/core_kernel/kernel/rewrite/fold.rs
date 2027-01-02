//! Host side of the bounded summary exchange. Only the host can bill a
//! request, commit the marker or translate a cut into durable event ids.
use super::{
    super::round::system_message_events,
    snapshot::{Removal, Snapshot},
};
use crate::{
    modules::{
        BuiltinCompaction, Compaction, CompactionWindow, FoldAttempt, FoldCut, FoldDecision,
        FoldExchange, FoldInput, FoldTrigger, ModuleBinding, ModuleCall, ModuleError,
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
    pub module: Option<&'a dyn Compaction>,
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

    fn active(&self, call: Option<ModuleCall<'_>>) -> Result<(), ToolError> {
        if self.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(ToolError::Cancelled);
        }
        if let (Some(module), Some(call)) = (self.module, call) {
            call.check()
                .and_then(|()| module.check_live())
                .map_err(problem)?;
        }
        Ok(())
    }

    async fn check(
        &self,
        original: &Projection,
        call: Option<ModuleCall<'_>>,
    ) -> Result<(), ToolError> {
        self.active(call)?;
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
        self.active(call)
    }

    async fn summarize(
        &self,
        system: String,
        user: String,
        call: Option<ModuleCall<'_>>,
        stream: &mut Option<Box<dyn FoldExchange + '_>>,
    ) -> Result<Option<String>, ToolError> {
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
        self.active(call)?;
        let text = tokio::select! {
            biased;
            () = super::super::round::wait_preempt(self.cancel) => Err(ToolError::Cancelled),
            err = ModuleCall::interrupted(call) => Err(problem(err)),
            Some(err) = futures::future::OptionFuture::from(stream.as_mut().map(|io| io.interrupted())) => Err(problem(err)),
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
        self.active(call)?;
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
        let call = self
            .module
            .and_then(Compaction::binding)
            .map(ModuleBinding::start);
        self.active(call)?;
        let mut recovered = None;
        let result = self.apply(snapshot, call, &mut recovered).await;
        if let (Some(error), Some(call)) = (recovered, call) {
            let notice = call
                .binding
                .notice(self.session, "compaction", error, result.is_ok());
            self.log.append(self.session, vec![notice]).await?;
        }
        result
    }

    async fn apply(
        &self,
        snapshot: &Snapshot<'_>,
        call: Option<ModuleCall<'_>>,
        recovered: &mut Option<ModuleError>,
    ) -> Result<Option<(u32, usize)>, ToolError> {
        let mut attempts = Vec::new();
        let mut stream = self
            .module
            .zip(call)
            .map(|(m, c)| m.open_plan(c.deadline))
            .transpose()
            .map_err(problem)?;
        loop {
            self.active(call)?;
            let input = self.input(snapshot, &attempts);
            let decision = if let Some(module) = self.module
                && recovered.is_none()
            {
                let plan = match &mut stream {
                    Some(io) => io.plan(&input),
                    None => module.plan(&input),
                };
                let result = tokio::select! {
                    biased;
                    () = super::super::round::wait_preempt(self.cancel) => return Err(ToolError::Cancelled),
                    err = ModuleCall::interrupted(call) => return Err(problem(err)),
                    result = plan => result,
                };
                self.active(call)?;
                match result {
                    Ok(d) => d,
                    Err(e)
                        if attempts.is_empty()
                            && call.is_some_and(|c| c.binding.may_fallback(e, c.deadline)) =>
                    {
                        stream = None;
                        self.check(snapshot.projection, call).await?;
                        *recovered = Some(e);
                        continue;
                    }
                    Err(e) => return Err(problem(e)),
                }
            } else {
                BuiltinCompaction::fold(&input).map_err(|_| invalid())?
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
                    self.check(snapshot.projection, call).await?;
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
                    self.check(snapshot.projection, call).await?;
                    let text = self.summarize(system, user, call, &mut stream).await?;
                    attempts.push(FoldAttempt { cut_ref, text });
                }
                FoldDecision::Fold { cut_ref, content } => {
                    let cut = cut(cut_ref)?;
                    let body = input.marker(cut, &content).map_err(|_| invalid())?;
                    let removal = snapshot.removal(cut);
                    let count = removal.count;
                    let tokens = body.len() / 4;
                    self.check(snapshot.projection, call).await?;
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
