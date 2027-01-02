//! Headless lead continuation loop (`exec`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use hya_domain::domain::{FinishReason, MessageId, PartProjection, Projection, Role, SessionId};
use hya_engine::modules::{EndSignal, Narration, TurnDecision, classify_ending};
use tokio_util::sync::CancellationToken;

use crate::core_kernel::CoreError;
use crate::engine::{AdmittedTurn, AgentSpec, HeadlessLead, HeadlessStatus, SessionEngine};
use crate::tool::deadline::{RunDeadline, Stage};
use crate::tool::host_runtime::{HeadlessRunPhase, TurnStart};

const MAX_IGNORED_NOTICES: u32 = 2;
const MAX_NOTICES_WITHOUT_BUDGET: u32 = 12;
/// The text that opens a run.
pub struct LeadPrompt {
    pub text: String,
    /// Name and arguments of the slash command that `text` was expanded from.
    pub command: Option<(String, String)>,
}

pub async fn run_headless_lead(
    engine: &SessionEngine,
    session: SessionId,
    agent: &AgentSpec,
    cancel: CancellationToken,
    LeadPrompt { text, command }: LeadPrompt,
) -> anyhow::Result<FinishReason> {
    if let Some(sink) = engine.job_sink() {
        sink.set_auto_wake(false);
    }
    let gate = match crate::tool::deadline::current() {
        Some(_) => absent_request_paths(&text),
        None => Vec::new(),
    };
    let id = MessageId::new();
    let Some(prompt) = engine
        .admit_prompt_turn(
            session,
            TurnStart::Always,
            &cancel,
            id,
            false,
            None,
            async {
                match command {
                    Some((name, args)) => {
                        engine
                            .admit_command_prompt_with_id(session, id, name, args, text)
                            .await
                    }
                    None => {
                        engine
                            .admit_user_prompt_with_attachments(session, id, text, Vec::new())
                            .await
                    }
                }
                .map(Some)
            },
        )
        .await
        .context("admit prompt")?
    else {
        return Ok(FinishReason::Cancelled);
    };
    if let Some(d) = crate::tool::deadline::current() {
        engine
            .inject_system_message(session, d.opening())
            .await
            .context("announce the time budget")?;
    }
    run_lead(engine, session, agent, cancel, prompt, &gate)
        .await
        .context("run turn")
}

/// Check for pending notices and wait for the lead's finite jobs until they
/// finish, the run is cancelled, or the budget's final window begins.
async fn await_root_jobs(
    hub: &crate::jobs::JobHub,
    session: SessionId,
    deadline: Option<&RunDeadline>,
    cancel: &CancellationToken,
) -> bool {
    loop {
        // Read running state before readiness so an exit between the two cannot
        // leave a finite job's completion notice behind.
        let running = hub.has_running_finite(session);
        if hub.has_pending(session) {
            return true;
        }
        if !running || cancel.is_cancelled() {
            return false;
        }
        let left = deadline.map_or(Duration::from_secs(1), |d| {
            d.remaining().saturating_sub(d.final_window())
        });
        if left.is_zero() {
            return false;
        }
        tokio::select! {
            () = cancel.cancelled() => return false,
            () = hub.changed(left.min(Duration::from_secs(1))) => {}
        }
    }
}

async fn run_lead(
    engine: &SessionEngine,
    session: SessionId,
    agent: &AgentSpec,
    cancel: CancellationToken,
    initial_prompt: AdmittedTurn,
    gate: &[PathBuf],
) -> Result<FinishReason, CoreError> {
    let (mut ignored, mut notices, mut last_notice) = (0u32, 0u32, None::<MessageId>);
    let mut lead = engine.headless_lead(initial_prompt, &cancel);
    let cancel = lead.cancellation().clone();
    let mut completion_checked = false;
    let run_deadline = crate::tool::deadline::current();
    let deadline = run_deadline.as_deref();
    loop {
        let finish = lead.run_turn(agent).await?;
        let ran_known_tool = lead.known_tool_requested();
        let stage = deadline.map_or(Stage::Normal, RunDeadline::stage);
        if !matches!(finish, FinishReason::Stop | FinishReason::Length) || stage == Stage::Over {
            return Ok(finish);
        }
        let mut work = engine
            .headless_run_lines(session, HeadlessRunPhase::TurnEnded { finish })
            .await;
        if cancel.is_cancelled() {
            return Ok(finish);
        }
        let missing = missing_deliverables(gate);
        let proj = engine.read_projection_shared(session).await?;
        let assistant = proj
            .session
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant);
        let narr = assistant
            .and_then(|m| classify_ending(&m.parts[m.last_step_start.unwrap_or(0)..], finish))
            .or_else(|| {
                if ran_known_tool
                    || notices != 0
                    || engine.runtime_registry().switches().leaves_no_tools()
                {
                    return None;
                }
                let offline = assistant
                    .and_then(|m| m.served_model())
                    .is_some_and(|model| model.as_str() == "hya/offline");
                (!offline).then_some(Narration::NoToolRan)
            });
        let unfinished = !work.is_empty() || missing.is_some() || narr.is_some();
        if unfinished && let Some(since) = last_notice {
            ignored = if called_any_tool(&proj, since) {
                0
            } else {
                ignored + 1
            };
        }
        let end = TurnEnd {
            session,
            hub: engine.job_hub(),
            lead: &lead,
            deadline,
            gate,
            status: HeadlessStatus {
                assistant,
                finish,
                signal: narr.as_ref().map_or(EndSignal::None, Narration::signal),
                hook_work: !work.is_empty(),
                missing_deliverables: missing.is_some(),
                reminders_sent: notices,
                ignored,
            },
        };
        let action = match end.next(&proj, completion_checked, unfinished).await {
            Err(CoreError::Cancelled)
                if cancel.is_cancelled() || deadline.is_some_and(|d| d.stage() == Stage::Over) =>
            {
                return Ok(finish);
            }
            result => result?,
        };
        let (prompt, reminder) = match action {
            Next::End => return Ok(finish),
            Next::Deliver => {
                drop(proj);
                if !lead.deliver_jobs().await? {
                    return Ok(finish);
                }
                ignored = 0;
                last_notice = None;
                continue;
            }
            Next::Check => {
                completion_checked = true;
                (crate::core_kernel::kernel::COMPLETION_CHECK.into(), false)
            }
            Next::Remind => {
                work.extend(missing);
                let time = deadline.and_then(|d| d.take_notice(session).map(|s| d.notice(s, None)));
                (format_notice(time.as_deref(), &work, narr.as_ref()), true)
            }
        };
        drop(proj);
        let sent = lead.follow_up(prompt).await?;
        if reminder {
            notices += 1;
            last_notice = Some(sent);
        } else {
            ignored = 0;
            last_notice = None;
        }
    }
}

enum Next {
    End,
    Remind,
    Deliver,
    Check,
}

struct TurnEnd<'a> {
    session: SessionId,
    hub: &'a crate::jobs::JobHub,
    lead: &'a HeadlessLead<'a>,
    deadline: Option<&'a RunDeadline>,
    gate: &'a [PathBuf],
    status: HeadlessStatus<'a>,
}

impl TurnEnd<'_> {
    fn can_remind(&self) -> bool {
        let limit = if self.deadline.is_some_and(|d| d.stage() >= Stage::Final) {
            1
        } else {
            MAX_IGNORED_NOTICES
        };
        self.status.ignored < limit
            && (self.deadline.is_some() || self.status.reminders_sent < MAX_NOTICES_WITHOUT_BUDGET)
    }

    fn has_check_budget(&self) -> bool {
        self.deadline
            .is_some_and(|d| d.remaining() > 2 * d.final_window())
    }

    async fn next(
        &self,
        proj: &Projection,
        checked: bool,
        unfinished: bool,
    ) -> Result<Next, CoreError> {
        use TurnDecision::{CheckCompletion, Finish, Remind, WaitForJobs};
        self.lead.check()?;
        if unfinished && self.can_remind() {
            let running = self.hub.has_running_finite(self.session);
            if self.lead.after_turn(&self.status, running, Remind).await? == Finish {
                return self.finish_early().await;
            }
            if self.can_remind() {
                return Ok(Next::Remind);
            }
        }

        // Check running jobs before delivery. An exit between the two must
        // not strand a ready notice. A ready notice calls for no decision.
        let running = self.hub.has_running_finite(self.session);
        if self.hub.has_pending(self.session) {
            return Ok(Next::Deliver);
        }
        if running && self.deadline.is_none_or(|d| d.stage() < Stage::Final) {
            if self
                .lead
                .after_turn(&self.status, true, WaitForJobs)
                .await?
                == Finish
            {
                return self.finish_early().await;
            }
            let ready = tokio::select! {
                biased;
                () = self.lead.revoked() => return Err(CoreError::Invalid("continuation grant revoked".into())),
                ready = await_root_jobs(self.hub, self.session, self.deadline, self.lead.cancellation()) => ready,
            };
            self.lead.check()?;
            if ready {
                return Ok(Next::Deliver);
            }
        }
        if unfinished
            || checked
            || !self.has_check_budget()
            || !self.lead.known_tool_requested()
            || proj.session.messages.iter().any(|m| {
                m.role == Role::System
                    && m.parts.iter().any(|p| {
                        matches!(p, PartProjection::Text { text, .. }
                        if crate::core_kernel::kernel::is_completion_check(text))
                    })
            })
        {
            return Ok(Next::End);
        }
        let running = self.hub.has_running_finite(self.session);
        if self
            .lead
            .after_turn(&self.status, running, CheckCompletion)
            .await?
            == Finish
        {
            return self.finish_early().await;
        }
        if self.hub.has_pending(self.session) {
            return Ok(Next::Deliver);
        }
        Ok(if self.has_check_budget() {
            Next::Check
        } else {
            Next::End
        })
    }

    async fn finish_early(&self) -> Result<Next, CoreError> {
        self.lead.check()?;
        let running = self.hub.has_running_finite(self.session);
        if self.hub.has_pending(self.session) {
            return Ok(Next::Deliver);
        }
        self.lead.check()?;
        if let Some(report) = early_exit_report(
            self.status.hook_work,
            self.gate.iter().any(|p| !p.exists()),
            running,
            self.status.signal,
        ) {
            eprintln!("hya: {report}");
        }
        Ok(Next::End)
    }
}

// Keep a driver's early exit out of the assistant answer and JSON output.
fn early_exit_report(
    hook_work: bool,
    missing: bool,
    running: bool,
    signal: EndSignal,
) -> Option<String> {
    let mut reasons = Vec::new();
    if hook_work {
        reasons.push("a bundle reported unfinished work");
    }
    if missing {
        reasons.push("requested deliverables are missing");
    }
    if running {
        reasons.push("finite jobs were still running and the driver did not wait");
    }
    if signal != EndSignal::None {
        reasons.push("the last step may be incomplete");
    }
    (!reasons.is_empty()).then(|| {
        format!(
            "The continuation policy ended the headless run while {}.",
            reasons.join(", ")
        )
    })
}

/// Deliverable gate (on with `--time-budget`): absolute paths the request names that
/// do not exist when the run starts. The run does not end while one is still missing.
/// One-segment paths are skipped: in requests they are mostly URL routes (`/health`).
fn absent_request_paths(request: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for (i, _) in request.match_indices('/') {
        if request[..i]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace() && !"`'\"(<[".contains(c))
        {
            continue;
        }
        let rest = &request[i..];
        let end = rest
            .find(|c: char| !(c.is_alphanumeric() || "/._-".contains(c)))
            .unwrap_or(rest.len());
        let path = rest[..end].trim_end_matches(['.', '/']);
        if path.matches('/').count() > 1 && !path.contains("//") && !Path::new(path).exists() {
            let path = PathBuf::from(path);
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

fn missing_deliverables(gate: &[PathBuf]) -> Option<String> {
    let missing: Vec<_> = gate
        .iter()
        .filter(|p| !p.exists())
        .map(|p| format!("`{}`", p.display()))
        .collect();
    (!missing.is_empty()).then(|| {
        format!(
            "The request names paths that did not exist when the run started and still do not: \
             {}.\n  → Create each one the request asks for; if the request does not ask for one, \
             say so in your final message.",
            missing.join(", ")
        )
    })
}

fn format_notice(time: Option<&str>, work: &[String], narr: Option<&Narration>) -> String {
    let mut out = time.map_or_else(String::new, |t| format!("{t}\n\n"));
    out.push_str("HEADLESS RUN — your turn ended, but the run is not finished:\n");
    for line in work {
        out.push_str(line);
        out.push('\n');
    }
    match narr {
        Some(Narration::Announces(q)) => out.push_str(&format!(
            "Your last message announced a next step without taking it: \"{q}\"\n  → Take that step now with a tool call.\n"
        )),
        Some(Narration::Truncated) => out.push_str(
            "Your last message was cut off at the output limit.\n  → Continue with a tool call.\n",
        ),
        Some(Narration::MalformedToolMarkup(m)) => out.push_str(&format!(
            "Your last message emitted raw tool-call markup ({m}) in plain text instead of a structured tool call, so no tool was executed.\n  → Re-issue the intended tool call now using the tool-calling interface (do not write XML/DSML tags in text).\n"
        )),
        Some(Narration::SpuriousSummary) => out.push_str(
            "Your last message emitted an internal <summary> block instead of executing the next step or delivering a user-facing completion report.\n  → Continue any remaining work with a tool call, or deliver your normal final answer.\n",
        ),
        Some(Narration::Empty) => out.push_str(
            "Your last response was empty: no text and no tool call.\n  → Continue the remaining work with a tool call, or deliver your final answer.\n",
        ),
        Some(Narration::NoToolRan) => out.push_str(
            "No tool has run in this run yet.\n  → If the request needs work, start it now with a tool call.\n",
        ),
        None => {}
    }
    out.push_str("The process exits when a turn ends with none of the above. If the task is complete, say so in one final message and end your turn.");
    out
}

fn called_any_tool(proj: &Projection, since: MessageId) -> bool {
    let msgs = &proj.session.messages;
    msgs.iter().position(|m| m.id == since).is_some_and(|i| {
        msgs[i + 1..].iter().any(|m| {
            m.parts
                .iter()
                .any(|p| matches!(p, PartProjection::Tool { .. }))
        })
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
async fn start_job(
    hub: &std::sync::Arc<crate::jobs::JobHub>,
    session: SessionId,
    dir: &Path,
    service: bool,
) -> (
    String,
    tokio::sync::oneshot::Sender<crate::tool::jobs::JobEnd>,
) {
    use crate::tool::jobs::NewJob;
    let id = hub.reserve_id(session).unwrap();
    let (finish, done) = tokio::sync::oneshot::channel();
    let output_path = dir.join("job.log");
    std::fs::write(&output_path, "done\n").unwrap();
    hub.clone()
        .register(NewJob {
            session,
            root: true,
            service,
            id: id.clone(),
            call: None,
            command: "build".into(),
            cwd: dir.display().to_string(),
            pgid: 0,
            output_path,
            stop: CancellationToken::new(),
            done,
            released: tokio::sync::oneshot::channel().1,
            sink: None,
            input: None,
            notify: None,
        })
        .await;
    (id, finish)
}

#[cfg(test)]
mod continuation;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    async fn offline() -> anyhow::Result<(tempfile::TempDir, SessionEngine, SessionId, AgentSpec)> {
        use crate::engine::{BARE_AGENT_ID, EventBus, RuntimeRegistry};
        use crate::permission::{PermissionPlane, PermissionPolicy};
        use crate::tool::ToolRegistry;
        use hya_store::store::SessionStore;
        use std::sync::Arc;
        let (router, model) = crate::app::offline_router(None);
        let engine = SessionEngine::new(
            SessionStore::connect_memory().await?,
            Arc::new(router),
            Arc::new(RuntimeRegistry::new(
                ToolRegistry::default(),
                crate::app::builtin_agent_catalog()?,
            )),
            PermissionPlane::new(PermissionPolicy::default()).0,
            EventBus::default(),
        );
        let dir = tempfile::tempdir()?;
        let agent = crate::fixtures::agent(BARE_AGENT_ID, model, dir.path().into());
        let session = engine
            .create(crate::fixtures::project(
                None,
                agent.name.clone(),
                agent.model.clone(),
                dir.path().to_string_lossy(),
            ))
            .await?;
        Ok((dir, engine, session, agent))
    }

    #[tokio::test]
    async fn a_stopped_or_superseded_driver_cannot_commit_a_follow_up() -> anyhow::Result<()> {
        for mode in ["stop", "archive", "drain", "replace", "cancel"] {
            let (_dir, engine, session, agent) = offline().await?;
            let cancel = CancellationToken::new();
            let first = engine
                .admit_turn::<CoreError>(session, TurnStart::Always, &cancel, async {
                    engine
                        .admit_user_prompt(session, "hello".into())
                        .await
                        .map(Some)
                })
                .await?
                .unwrap();
            let mut lead = engine.headless_lead(first, &cancel);
            assert_eq!(lead.run_turn(&agent).await?, FinishReason::Stop);
            assert!(!engine.turn_active(session));
            match mode {
                "stop" => assert!(engine.stop_user_turn(session).await),
                "archive" => {
                    engine.archive_session(session).await?;
                    engine.unarchive_session(session).await?;
                }
                "drain" => {
                    engine.begin_drain(hya_domain::domain::FinishCause::Shutdown);
                }
                "replace" => {
                    drop(engine.try_begin_turn(session)?);
                }
                _ => cancel.cancel(),
            }
            assert!(lead.cancellation().is_cancelled(), "{mode}");
            let before = engine.replay(session).await?;
            assert!(
                matches!(
                    lead.follow_up("stale".into()).await,
                    Err(CoreError::Cancelled)
                ),
                "{mode}"
            );
            assert_eq!(engine.replay(session).await?, before);
            assert!(!engine.turn_active(session));
        }
        Ok(())
    }

    #[tokio::test]
    async fn lead_emits_only_turn_ended_for_each_completed_turn() -> anyhow::Result<()> {
        use crate::tool::host_runtime::{HookPoint, HostError, NativeHeadlessRunInput, NativeHook};
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Observer(Mutex<Vec<HeadlessRunPhase>>);
        impl NativeHook for Observer {
            fn id(&self) -> &str {
                "headless-observer"
            }

            fn hook_points(&self) -> &[HookPoint] {
                &[HookPoint::HeadlessRun]
            }

            fn headless_run<'a>(
                &'a self,
                input: NativeHeadlessRunInput,
            ) -> futures::future::BoxFuture<'a, Result<Option<String>, HostError>> {
                Box::pin(async move {
                    let mut phases = self.0.lock().unwrap();
                    let first_turn = matches!(input.phase, HeadlessRunPhase::TurnEnded { .. })
                        && !phases.contains(&input.phase);
                    phases.push(input.phase);
                    Ok(first_turn.then(|| "Continue once".into()))
                })
            }
        }

        let observer = Arc::new(Observer::default());
        let (_dir, engine, session, agent) = offline().await?;
        let engine = engine.with_hooks(observer.clone());
        let finish = run_headless_lead(
            &engine,
            session,
            &agent,
            CancellationToken::new(),
            LeadPrompt {
                text: "hello".into(),
                command: None,
            },
        )
        .await?;
        assert_eq!(finish, FinishReason::Stop);
        assert_eq!(
            *observer.0.lock().unwrap(),
            [HeadlessRunPhase::TurnEnded { finish }; 2]
        );
        Ok(())
    }

    #[test]
    fn no_tool_notice_has_no_time_header_and_allows_completion() {
        let notice = format_notice(None, &[], Some(&Narration::NoToolRan));
        assert!(notice.starts_with("HEADLESS RUN — your turn ended"));
        assert!(notice.contains("No tool has run in this run yet."));
        assert!(notice.ends_with("say so in one final message and end your turn."));
    }

    #[test]
    fn deliverable_gate_tracks_request_paths_absent_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let (have, out) = (dir.path().join("in.xml"), dir.path().join("out.xml"));
        std::fs::write(&have, "").unwrap();
        let (have, out) = (have.display(), out.display());
        let gate = absent_request_paths(&format!(
            "Tune {have} and save it as {out}. Then write `{out}/` (see \
             https://example.com{out}), serve /health and keep rel{out} too."
        ));
        assert_eq!(gate, [PathBuf::from(out.to_string())]);
        let line = missing_deliverables(&gate).unwrap();
        assert!(line.contains(&format!("`{out}`")), "{line}");
        std::fs::write(out.to_string(), "").unwrap();
        assert_eq!(missing_deliverables(&gate), None);
    }

    #[tokio::test(start_paused = true)]
    async fn finite_job_wait_uses_final_window_or_waits_for_completion() {
        use crate::jobs::JobHub;
        use crate::tool::jobs::JobEnd;
        use hya_domain::domain::JobEndReason;

        let session = SessionId::new();
        let hub = std::sync::Arc::new(JobHub::default());
        let dir = tempfile::tempdir().unwrap();
        let (id, finish) = start_job(&hub, session, dir.path(), false).await;

        let cancel = CancellationToken::new();
        let budget = RunDeadline::new(tokio::time::Instant::now(), Duration::from_secs(93));
        assert!(!await_root_jobs(&hub, session, Some(&budget), &cancel).await);
        assert_eq!(budget.remaining(), budget.final_window());
        assert!(hub.has_running_finite(session));

        let waiting = await_root_jobs(&hub, session, None, &cancel);
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        tokio::time::advance(Duration::from_secs(605)).await;
        assert!(futures::poll!(&mut waiting).is_pending());

        finish
            .send(JobEnd::simple(Some(0), JobEndReason::Exited))
            .unwrap();
        assert!(waiting.await);
        let notice = hub.take_notices(session).await.unwrap();
        assert!(notice.contains(&format!("[BACKGROUND JOB {id} FINISHED · exited 0")));
    }
}
