//! `wait` (0.41.0): block the caller until its subagents finish (report or
//! archive, never merely idle), or — when `hya/agent-channels` is loaded —
//! until mail for the caller arrives, bounded by a timeout.
//!
//! Each call is measured against a baseline taken when it starts: finishes
//! count only when they happen during the call (a revived member's handoff
//! generation tells a fresh finish from the one before), mail is new only
//! past the caller's durable cursor, a stall is reported once per stopped
//! turn, and a user-stopped member is neither a finish nor a stall.

use std::time::{Duration, Instant};

use hya_proto::{ActorClaim, Event, MessageId, SessionId, ToolCallId};
use hya_runtime_abi::{HostError, HostRuntime};

use super::ending::resolve_member;
use super::{Supervisor, handle_in, lineage, lock};
use crate::model::{
    ArchiveReason, Fact, MailFact, MemberRunStatus, RosterStatus, TeamState, scope,
};
use crate::store;
use crate::wait::{
    WaitMail, WaitMember, WaitMemberState, WaitMode, WaitOutcome, WaitSpec, WaitWake,
};

/// Backstop re-evaluation interval when no bus event arrives.
const RECHECK: Duration = Duration::from_secs(5);
/// Bound on mail bodies in the outcome.
const PREVIEW_CHARS: usize = 600;

/// The inbox acknowledgement a `wait` result commits with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitAck {
    /// Team root whose log records it.
    pub root: SessionId,
    /// The caller's handle.
    pub handle: String,
    /// Inbox position delivered through.
    pub through: u64,
    /// The team's work counter before the inbox was read.
    pub mark: u64,
    /// Whether mail from others was consumed.
    pub incoming: bool,
}

struct Target {
    handle: String,
    session: SessionId,
    done_at_start: bool,
    generation: u32,
}

#[derive(Default)]
struct Standing {
    finished: Vec<WaitMember>,
    already: Vec<WaitMember>,
    running: Vec<WaitMember>,
    stalled: Vec<(ActorClaim, Option<MessageId>)>,
    reports: Vec<(String, String)>,
}

fn terminal(status: RosterStatus) -> bool {
    matches!(status, RosterStatus::Done | RosterStatus::Failed)
}

async fn generation(host: &dyn HostRuntime, session: SessionId) -> Result<u32, HostError> {
    Ok(TeamState::of(&*store::projection(host, session).await?)?
        .handoff
        .map_or(0, |handoff| handoff.generation))
}

fn wait_targets(
    team: &TeamState,
    root: SessionId,
    caller: &str,
    requested: &[String],
) -> Result<Vec<(String, SessionId)>, HostError> {
    if requested.is_empty() {
        return Ok(team
            .roster
            .iter()
            .filter(|(path, _)| scope::parent_path(path) == Some(caller))
            .map(|(path, entry)| (path.clone(), entry.session))
            .collect());
    }
    let mut targets: Vec<(String, SessionId)> = Vec::new();
    for raw in requested {
        let (handle, session, _) = resolve_member(team, root, caller, raw)?;
        if session == root || handle == scope::ROOT_HANDLE {
            return Err(HostError::InvalidInput(
                "`main` is the team lead; wait on your subagents, not on the lead".into(),
            ));
        }
        if !scope::is_below(&handle, caller) {
            return Err(HostError::InvalidInput(format!(
                "`{handle}` is not one of your subagents; you can only wait on agents you spawned (or their subagents)"
            )));
        }
        if !targets.iter().any(|(_, known)| *known == session) {
            targets.push((handle, session));
        }
    }
    Ok(targets)
}

fn relevant(event: &Event, root: SessionId, caller: SessionId) -> bool {
    let lifecycle = match Fact::from_event(event) {
        Some((_, fact)) => matches!(
            fact,
            Fact::AgentActivityChanged(_)
                | Fact::AgentArchived(_)
                | Fact::AgentRestarted(_)
                | Fact::AgentRegistered(_)
                | Fact::ResidentWorkStarted(_)
                | Fact::ResidentWorkFinished(_)
                | Fact::SubagentReported(_)
                | Fact::MemberFinished(_)
        ),
        None => matches!(
            MailFact::from_event(event),
            Some((_, MailFact::Sent(_) | MailFact::Consumed { .. }))
        ),
    };
    lifecycle
        && event
            .session()
            .is_some_and(|session| session == root || session == caller)
}

fn preview(text: &str) -> String {
    match text.char_indices().nth(PREVIEW_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

impl Supervisor {
    /// Whether `session` is committing its archive (report or ending pending).
    fn member_archiving(&self, root: SessionId, session: SessionId) -> bool {
        self.team_with_member(session)
            .filter(|team| team.root == root)
            .is_some_and(|team| {
                team.lock()
                    .slots
                    .get(&session)
                    .is_some_and(|slot| slot.ending.is_some() || slot.report.is_some())
            })
    }

    /// Run one `wait` for `caller`; with `wake_on_mail` the returned mail is
    /// acknowledged by the returned [`WaitAck`], which the caller commits
    /// with the tool result.
    ///
    /// # Errors
    /// [`HostError::InvalidInput`] for an unknown, lead, or foreign target.
    pub async fn wait_for_members(
        &self,
        caller: SessionId,
        spec: WaitSpec,
    ) -> Result<(WaitOutcome, Option<WaitAck>), HostError> {
        let started = Instant::now();
        let host = self.host()?;
        let mut bus = host.event_bus().subscribe()?;
        let (root, _) = lineage(host.as_ref(), caller).await?;
        let team = store::team(host.as_ref(), root).await?;
        let caller_path = handle_in(&team, root, caller)?;
        let mut targets = Vec::new();
        for (handle, session) in wait_targets(&team, root, &caller_path, &spec.targets)? {
            let done_at_start = team
                .roster
                .get(&handle)
                .filter(|entry| entry.session == session)
                .is_none_or(|entry| terminal(entry.status));
            targets.push(Target {
                handle,
                session,
                done_at_start,
                generation: generation(host.as_ref(), session).await?,
            });
        }
        let cursor = team.cursor(&caller_path).max(
            team.roster
                .get(&caller_path)
                .map_or(0, crate::model::RosterEntry::read_through),
        );
        let mail_only = targets.is_empty() && spec.wake_on_mail && caller != root;
        let timeout = hya_tool::deadline::current()
            .map_or(spec.timeout, |deadline| deadline.cap(Some(spec.timeout)).0);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let mark = self.mail_mark(caller);
            let team = store::team(host.as_ref(), root).await?;
            let standing = self
                .evaluate(host.as_ref(), root, &team, &caller_path, &targets)
                .await?;
            let (mut mail, mail_positions, mut through) = self.scan_inbox(
                root,
                &team,
                &caller_path,
                cursor,
                &standing,
                spec.wake_on_mail,
            );
            let only_stopped = standing
                .running
                .iter()
                .all(|member| member.state == WaitMemberState::StoppedByUser);
            let members_done = match spec.mode {
                WaitMode::Any => !standing.finished.is_empty(),
                WaitMode::All => !standing.finished.is_empty() && only_stopped,
            };
            let new_stall = standing
                .stalled
                .iter()
                .any(|(member, last)| !self.wait_stall_reported(caller, *member, *last));
            let nothing_left = standing.finished.is_empty() && only_stopped;
            let woke_by = if members_done {
                Some(WaitWake::Members)
            } else if !mail.is_empty() {
                Some(WaitWake::Mail)
            } else if new_stall {
                Some(WaitWake::Stalled)
            } else if nothing_left && !mail_only {
                Some(WaitWake::NothingToWaitFor)
            } else if tokio::time::Instant::now() >= deadline {
                Some(WaitWake::Timeout)
            } else {
                None
            };
            if let Some(woke_by) = woke_by {
                let mut outcome = WaitOutcome {
                    woke_by,
                    finished: standing.finished,
                    already_finished: standing.already,
                    running: standing.running,
                    mail: std::mem::take(&mut mail),
                    more_mail: false,
                    waited_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                };
                if !outcome.direct_mail_all_shown() {
                    outcome.more_mail = true;
                    let all = std::mem::take(&mut outcome.mail);
                    let mut fits = 1;
                    let mut overflow = all.len();
                    while fits + 1 < overflow {
                        let mid = fits + (overflow - fits) / 2;
                        outcome.mail.clear();
                        outcome.mail.extend_from_slice(&all[..mid]);
                        if outcome.direct_mail_all_shown() {
                            fits = mid;
                        } else {
                            overflow = mid;
                        }
                    }
                    outcome.mail = all;
                    outcome.mail.truncate(fits);
                    through = mail_positions[fits];
                }
                let ack = (through > cursor).then(|| WaitAck {
                    root,
                    handle: caller_path.clone(),
                    through,
                    mark: mark.unwrap_or_default(),
                    incoming: mark.is_some()
                        && team.inboxes.get(&caller_path).is_some_and(|inbox| {
                            inbox
                                .after(cursor)
                                .take(usize::try_from(through - cursor).unwrap_or(usize::MAX))
                                .any(|mail| mail.from != caller_path)
                        }),
                });
                for (member, last) in &standing.stalled {
                    self.record_wait_stall(caller, *member, *last);
                }
                return Ok((outcome, ack));
            }
            let recheck = (tokio::time::Instant::now() + RECHECK).min(deadline);
            loop {
                tokio::select! {
                    () = tokio::time::sleep_until(recheck) => break,
                    received = bus.recv() => match received {
                        Ok(envelope) if relevant(&envelope.event, root, caller) => break,
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            return Err(HostError::Unavailable("the event bus closed during wait".into()));
                        }
                    },
                }
            }
        }
    }

    async fn evaluate(
        &self,
        host: &dyn HostRuntime,
        root: SessionId,
        team: &TeamState,
        caller: &str,
        targets: &[Target],
    ) -> Result<Standing, HostError> {
        let mut standing = Standing::default();
        for target in targets {
            let live = team
                .roster
                .get(&target.handle)
                .filter(|entry| entry.session == target.session);
            if let Some(entry) = live.filter(|entry| !terminal(entry.status)) {
                // Mail on the log the bus has not routed to the slot yet is owed work.
                let busy = !entry.mode.is_resident()
                    || self.member_busy(root, target.session).unwrap_or(false)
                    || team
                        .unread(&target.handle, team.cursor(&target.handle))
                        .next()
                        .is_some();
                let leads_live = team
                    .roster
                    .keys()
                    .any(|path| scope::parent_path(path) == Some(target.handle.as_str()));
                let stopped = self.member_stopped_by_user(target.session)
                    && !self.turn_active(target.session);
                let state = if stopped {
                    WaitMemberState::StoppedByUser
                } else if busy || leads_live {
                    WaitMemberState::Working
                } else {
                    if let Some(claim) = self.member_claim(target.session) {
                        let last = super::episode::last_answer(host, target.session).await?;
                        standing.stalled.push((claim, last));
                    }
                    WaitMemberState::Idle
                };
                standing.running.push(WaitMember {
                    handle: target.handle.clone(),
                    session: target.session,
                    state,
                    outcome: None,
                    report: None,
                    channel: None,
                });
                continue;
            }
            let reason = if live.is_some() {
                None
            } else {
                team.archived
                    .get(&target.handle)
                    .filter(|entry| entry.session == target.session)
                    .map(|entry| entry.reason)
            };
            let row = terminal_row(host, target.session).await?;
            let (state, outcome, full) = match (reason, row) {
                (None | Some(ArchiveReason::Reported), Some((MemberRunStatus::Done, summary))) => {
                    (WaitMemberState::Reported, Some("done"), Some(summary))
                }
                (
                    None | Some(ArchiveReason::Reported),
                    Some((MemberRunStatus::Failed, summary)),
                ) => (WaitMemberState::Reported, Some("failed"), Some(summary)),
                (Some(_), Some((MemberRunStatus::Failed, note))) => {
                    (WaitMemberState::Archived, Some("failed"), Some(note))
                }
                (_, Some((MemberRunStatus::Cancelled, note))) => {
                    (WaitMemberState::Archived, Some("cancelled"), Some(note))
                }
                (Some(reason), _) if reason != ArchiveReason::Reported => {
                    (WaitMemberState::Archived, Some("cancelled"), None)
                }
                _ => (WaitMemberState::Archived, None, None),
            };
            let member = WaitMember {
                handle: target.handle.clone(),
                session: target.session,
                state,
                outcome: outcome.map(str::to_owned),
                report: full
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned),
                channel: (scope::parent_path(&target.handle) == Some(caller))
                    .then(|| team.dm_between(&target.handle, caller).map(str::to_owned))
                    .flatten(),
            };
            let fresh = !target.done_at_start
                || generation(host, target.session).await? > target.generation;
            if fresh {
                if state == WaitMemberState::Reported
                    && let Some(body) = full
                {
                    standing.reports.push((target.handle.clone(), body));
                }
                standing.finished.push(member);
            } else {
                standing.already.push(member);
            }
        }
        Ok(standing)
    }

    /// The caller's unread inbox: new mail, report mail of targets
    /// finishing now (their finish), and report mail of targets still
    /// committing their archive (held). Returns the mail, each message's
    /// inbox position, and the position this outcome delivers through.
    fn scan_inbox(
        &self,
        root: SessionId,
        team: &TeamState,
        caller: &str,
        cursor: u64,
        standing: &Standing,
        wake_on_mail: bool,
    ) -> (Vec<WaitMail>, Vec<u64>, u64) {
        let Some(inbox) = team.inboxes.get(caller) else {
            return (Vec::new(), Vec::new(), cursor);
        };
        let mut mail = Vec::new();
        let mut positions = Vec::new();
        let mut through = cursor.min(inbox.len());
        let mut contiguous = true;
        for (offset, message) in inbox.after(cursor).enumerate() {
            let position = cursor.max(inbox.base) + offset as u64;
            let own = message.from == caller;
            let finish_report = standing
                .reports
                .iter()
                .any(|(handle, body)| *handle == message.from && *body == message.body);
            if own || finish_report {
                if contiguous {
                    through = position + 1;
                }
                continue;
            }
            contiguous = false;
            if !wake_on_mail {
                continue;
            }
            through = position + 1;
            let pending_report = standing.running.iter().any(|member| {
                member.handle == message.from && self.member_archiving(root, member.session)
            });
            if pending_report {
                continue;
            }
            positions.push(position);
            mail.push(WaitMail {
                from: message.from.clone(),
                channel: message.channel().map(str::to_owned),
                preview: preview(message.body.trim()),
            });
        }
        if wake_on_mail {
            through = through.max(inbox.len());
        }
        (mail, positions, through)
    }

    /// Keep the acknowledgement of `session`'s `wait` call `call` until its
    /// tool result commits (see the `tool.execute.after` hook). It replaces
    /// one whose call never reached the after-hooks (a cancelled call).
    pub fn stage_wait_ack(&self, session: SessionId, call: ToolCallId, ack: WaitAck) {
        lock(&self.wait_acks).insert(session, (call, ack));
    }

    /// The acknowledgement staged for `session`'s call `call`, removed.
    #[must_use]
    pub fn take_wait_ack(&self, session: SessionId, call: ToolCallId) -> Option<WaitAck> {
        let mut acks = lock(&self.wait_acks);
        match acks.get(&session) {
            Some((staged, _)) if *staged == call => acks.remove(&session).map(|(_, ack)| ack),
            _ => None,
        }
    }
}

async fn terminal_row(
    host: &dyn HostRuntime,
    child: SessionId,
) -> Result<Option<(MemberRunStatus, String)>, HostError> {
    let Some(parent) = store::projection(host, child).await?.session.parent else {
        return Ok(None);
    };
    Ok(TeamState::of(&*store::projection(host, parent).await?)?
        .members
        .into_iter()
        .rev()
        .find(|row| row.child == Some(child))
        .map(|row| (row.status, row.summary)))
}
