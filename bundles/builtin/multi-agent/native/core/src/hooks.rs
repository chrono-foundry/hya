//! The bundle's one `NativeHook`: admission of foreign turns, user stops,
//! the close gate, headless pending work, restore text, recovered episodes,
//! depth-aware tool visibility, the leader-failed broadcast, and the `wait`
//! mail acknowledgement.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use hya_proto::{Envelope, Event, FinishReason, Role, SessionId};
use hya_runtime_abi::{
    HeadlessRunPhase, HookPoint, HostError, HostRuntime, NativeHeadlessRunInput, NativeHook,
    NativeMessageUserBeforeInput, NativeSessionCloseInput, NativeSessionLifecycleInput,
    NativeSessionRestoreInput, NativeStreamPermit, NativeStreamPermitInput, NativeToolAfterInput,
    NativeToolAfterOutcome, NativeToolResult, NativeTurnAdmitInput, NativeTurnAdmitOutcome,
    NativeTurnStopInput, SessionCloseKind, ToolVisibilityInput, ToolVisibilityOutcome,
};

use crate::contract::SPAWN_POINT;
use crate::governor::MAX_SUBAGENT_DEPTH;
use crate::model::{RosterEntry, RosterStatus, TeamState, scope};
use crate::store;
use crate::supervisor::{RootDriverActivity, Supervisor, lineage};

/// Hook id.
pub const HOOK_ID: &str = "multi-agent";

/// Tools hidden at the depth cap: the bottom layer communicates, it does
/// not orchestrate. `workflow` spawns through this bundle.
pub const ORCHESTRATION_TOOLS: &[&str] =
    &["task", "list_agents", "workflow", "search_agent", "archive"];

const POINTS: &[HookPoint] = &[
    HookPoint::TurnAdmit,
    HookPoint::TurnStop,
    HookPoint::SessionClose,
    HookPoint::HeadlessRun,
    HookPoint::SessionRestore,
    HookPoint::RuntimeRestored,
    HookPoint::ToolVisibility,
    HookPoint::MessageUserBefore,
    HookPoint::SessionEnd,
    HookPoint::EventObserve,
    HookPoint::ToolExecuteAfter,
    HookPoint::ModelStreamPermit,
];

/// Text sent to every live member when the lead's turn fails.
#[must_use]
pub fn leader_failed_notice(error: &str) -> String {
    const MAX: usize = 400;
    let error = if error.len() > MAX {
        let mut end = MAX;
        while !error.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &error[..end])
    } else {
        error.to_owned()
    };
    format!(
        "LEADER FAILED: your team lead's turn ended with an error and the lead will not \
         respond ({error}). Wrap up now: finish or commit the unit you are on, send your \
         report, then stop. Do not start new work."
    )
}

fn subagent_line(entry: &RosterEntry) -> String {
    let status = match entry.status {
        RosterStatus::Idle => "idle",
        RosterStatus::Busy => "working",
        RosterStatus::Done => "done",
        RosterStatus::Failed => "failed",
    };
    match &entry.current_task {
        Some(task) => format!("- {} ({status}: {task})", entry.handle),
        None => format!("- {} ({status})", entry.handle),
    }
}

/// The lead's direct subagents still live, minus members Workflow released.
fn live_subagents(team: &TeamState, released: &[String]) -> Vec<RosterEntry> {
    team.roster
        .values()
        .filter(|entry| scope::parent_path(&entry.handle) == Some(scope::ROOT_HANDLE))
        .filter(|entry| !matches!(entry.status, RosterStatus::Done | RosterStatus::Failed))
        .filter(|entry| entry.status != RosterStatus::Idle || !released.contains(&entry.handle))
        .cloned()
        .collect()
}

/// The `run.headless` line for live subagents.
#[must_use]
pub fn live_subagents_line(
    team: &TeamState,
    released: &[String],
    late_stage: bool,
) -> Option<String> {
    let live = live_subagents(team, released);
    if live.is_empty() {
        return None;
    }
    let mut line = String::from(
        "Subagents you started are still live (stopped and their work lost when the run ends):\n",
    );
    for entry in &live {
        line.push_str(&subagent_line(entry));
        line.push('\n');
    }
    line.push_str(if late_stage {
        "  → `archive` the subagents whose work you cannot integrate in the time left; `wait` briefly for the rest."
    } else {
        "  → call `wait` to collect their reports and integrate the results, or `archive` the ones you no longer need."
    });
    Some(line)
}

/// The bundle hook over the supervisor.
pub struct MultiAgentHooks {
    supervisor: Arc<Supervisor>,
    declared: OnceLock<Vec<String>>,
    /// Root-driver holds of headless runs, one per unmatched `Start`: the
    /// session-wide run and each lead run nest on the same session.
    headless: std::sync::Mutex<std::collections::HashMap<SessionId, Vec<RootDriverActivity>>>,
    /// Error text of a team lead's failing turn, until its finish arrives.
    failures: std::sync::Mutex<std::collections::HashMap<SessionId, String>>,
}

impl MultiAgentHooks {
    /// The hook over `supervisor`.
    #[must_use]
    pub fn new(supervisor: Arc<Supervisor>) -> Self {
        Self {
            supervisor,
            declared: OnceLock::new(),
            headless: std::sync::Mutex::new(std::collections::HashMap::new()),
            failures: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn host(&self) -> Result<Arc<dyn HostRuntime>, HostError> {
        self.supervisor.host()
    }

    /// Mail every live member of the failed lead's team to wrap up.
    async fn broadcast_leader_failed(host: &dyn HostRuntime, root: SessionId, error: &str) {
        let Ok(team) = store::team(host, root).await else {
            return;
        };
        let body = leader_failed_notice(error);
        for entry in team.roster.values().filter(|entry| {
            entry.session != root
                && entry.mode.is_resident()
                && !matches!(entry.status, RosterStatus::Done | RosterStatus::Failed)
        }) {
            if let Err(error) =
                crate::supervisor::mail::notice(host, root, &entry.handle, &body).await
            {
                tracing::debug!(%root, handle = %entry.handle, %error, "leader-failed notice skipped");
            }
        }
    }
}

#[async_trait]
impl NativeHook for MultiAgentHooks {
    fn id(&self) -> &str {
        HOOK_ID
    }

    fn hook_points(&self) -> &[HookPoint] {
        POINTS
    }

    fn declared_points(&self) -> &[String] {
        self.declared.get_or_init(|| vec![SPAWN_POINT.to_owned()])
    }

    async fn invoke_declared(
        &self,
        _point: &str,
        _input: serde_json::Value,
    ) -> Result<Option<serde_json::Value>, HostError> {
        // Observers of the spawn point answer `None`; this bundle only declares it.
        Ok(None)
    }

    async fn turn_admit(
        &self,
        input: NativeTurnAdmitInput,
    ) -> Result<NativeTurnAdmitOutcome, HostError> {
        if input.actor_claim.is_none() && input.session != input.root {
            let host = self.host()?;
            let team = store::team(host.as_ref(), input.root).await?;
            let registered = team
                .roster
                .values()
                .map(|entry| entry.session)
                .chain(team.archived.values().map(|entry| entry.session))
                .any(|session| session == input.session);
            if registered {
                return Ok(NativeTurnAdmitOutcome::Refuse {
                    reason: "this subagent's episodes own its turns; steer this subagent with mail"
                        .into(),
                });
            }
        }
        self.supervisor
            .on_turn_admitted(input.session, input.actor_claim);
        Ok(NativeTurnAdmitOutcome::Admit)
    }

    async fn turn_stop(&self, input: NativeTurnStopInput) -> Result<(), HostError> {
        self.supervisor.stop_for_user(input.session);
        Ok(())
    }

    async fn message_user_before(
        &self,
        input: NativeMessageUserBeforeInput,
    ) -> Result<String, HostError> {
        // A wake's own text passes these hooks too; only the user resumes.
        if !self.supervisor.is_hook_wake(input.session) {
            self.supervisor.resume_for_user(input.session);
        }
        Ok(input.text)
    }

    async fn session_close(&self, input: NativeSessionCloseInput) -> Result<(), HostError> {
        let host = self.host()?;
        let (root, depth) = lineage(host.as_ref(), input.session).await?;
        if depth == 0 {
            return self.supervisor.teardown_root(root).await;
        }
        let team = store::team(host.as_ref(), root).await?;
        let live = team
            .roster
            .values()
            .any(|entry| entry.session == input.session);
        let registered = live
            || team
                .archived
                .values()
                .any(|entry| entry.session == input.session);
        match input.kind {
            SessionCloseKind::Delete if registered => Err(HostError::InvalidInput(
                "cannot delete a team member session; archive the subagent or delete the root"
                    .into(),
            )),
            SessionCloseKind::Archive if live => self
                .supervisor
                .archive_member_for_user(root, &input.session.to_string())
                .await
                .map(drop),
            _ => Ok(()),
        }
    }

    async fn headless_run(
        &self,
        input: NativeHeadlessRunInput,
    ) -> Result<Option<String>, HostError> {
        match input.phase {
            HeadlessRunPhase::Start => {
                let driver = self.supervisor.root_driver_activity(input.session).await?;
                crate::supervisor::lock(&self.headless)
                    .entry(input.session)
                    .or_default()
                    .push(driver);
                Ok(None)
            }
            HeadlessRunPhase::End => {
                let mut headless = crate::supervisor::lock(&self.headless);
                let driver = headless.get_mut(&input.session).and_then(Vec::pop);
                if headless.get(&input.session).is_some_and(Vec::is_empty) {
                    headless.remove(&input.session);
                }
                drop(headless);
                drop(driver);
                Ok(None)
            }
            HeadlessRunPhase::TurnEnded { .. } => {
                let host = self.host()?;
                let (root, _) = lineage(host.as_ref(), input.session).await?;
                let team = store::team(host.as_ref(), root).await?;
                let late = hya_tool::deadline::current()
                    .is_some_and(|deadline| deadline.stage() >= hya_tool::deadline::Stage::WrapUp);
                Ok(live_subagents_line(
                    &team,
                    &self.supervisor.released(root),
                    late,
                ))
            }
        }
    }

    async fn session_restore(
        &self,
        input: NativeSessionRestoreInput,
    ) -> Result<Option<String>, HostError> {
        self.supervisor.restore_suffix(input.session).await
    }

    async fn runtime_restored(&self) -> Result<(), HostError> {
        self.supervisor.runtime_restored().await.map(drop)
    }

    async fn tool_visibility(
        &self,
        input: ToolVisibilityInput,
    ) -> Result<ToolVisibilityOutcome, HostError> {
        let mut hidden = Vec::new();
        if input.depth == 0 {
            hidden.push("report".to_owned());
        }
        if input.depth >= MAX_SUBAGENT_DEPTH {
            hidden.extend(ORCHESTRATION_TOOLS.iter().map(|tool| (*tool).to_owned()));
        }
        hidden.retain(|tool| input.candidate_tools.contains(tool));
        Ok(if hidden.is_empty() {
            ToolVisibilityOutcome::Preserve
        } else {
            ToolVisibilityOutcome::Hide { tools: hidden }
        })
    }

    async fn model_stream_permit(
        &self,
        input: NativeStreamPermitInput,
    ) -> Result<Option<NativeStreamPermit>, HostError> {
        // The lead draws from the reserved class so members cannot starve it.
        let governor = self.supervisor.governor();
        let permit = if input.depth == 0 {
            governor.acquire_reserved_stream().await
        } else {
            governor.acquire_general_stream().await
        };
        Ok(permit.map(|permit| NativeStreamPermit(Box::new(permit))))
    }

    async fn session_end(&self, input: NativeSessionLifecycleInput) -> Result<(), HostError> {
        self.supervisor.forget_wait_stalls(input.session);
        Ok(())
    }

    async fn tool_execute_after(
        &self,
        input: NativeToolAfterInput,
    ) -> Result<NativeToolAfterOutcome, HostError> {
        // Taken on any result, under whatever name the tool runs: only a
        // successful one commits the acknowledgement.
        if let Some(ack) = self.supervisor.take_wait_ack(input.session, input.call)
            && matches!(input.result, NativeToolResult::Ok { .. })
        {
            let host = self.host()?;
            let supervisor = Arc::downgrade(&self.supervisor);
            let session = input.session;
            let on_commit: Box<dyn FnOnce() + Send> = Box::new(move || {
                if ack.incoming
                    && let Some(supervisor) = supervisor.upgrade()
                {
                    supervisor.on_mail_consumed(session, ack.mark);
                }
            });
            host.session_store().stage_extension_event(
                session,
                ack.root,
                crate::model::CHANNELS_BUNDLE_ID,
                "mail_consumed",
                serde_json::json!({ "handle": ack.handle, "through": ack.through }),
                Some(on_commit),
            )?;
        }
        Ok(NativeToolAfterOutcome::Continue {
            result: input.result,
        })
    }

    fn on_event(&self, envelope: &Envelope) {
        match &envelope.event {
            Event::Error {
                session: Some(session),
                message,
                failed_message: Some(_),
                ..
            } if self.supervisor.team(*session).is_some() => {
                crate::supervisor::lock(&self.failures).insert(*session, message.clone());
            }
            Event::MessageFinished {
                session,
                role: Role::Assistant,
                finish: FinishReason::Error,
                ..
            } => {
                let Some(team) = self.supervisor.team(*session) else {
                    return;
                };
                let Ok(host) = self.host() else { return };
                let session = *session;
                let error = crate::supervisor::lock(&self.failures)
                    .remove(&session)
                    .unwrap_or_else(|| "the turn failed".to_owned());
                team.tasks.spawn(async move {
                    Self::broadcast_leader_failed(host.as_ref(), session, &error).await;
                });
            }
            _ => {}
        }
    }
}
