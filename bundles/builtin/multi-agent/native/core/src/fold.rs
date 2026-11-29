//! Projection reducer folding `hya/multi-agent` facts and the observed
//! `hya/agent-channels` mail facts into [`TeamState`].
//!
//! The fold edits the stored JSON in place ([`StateEdit`]): each fact
//! decodes and re-encodes only the roster, inbox, channel, or member row it
//! touches, so its cost does not grow with the team.

use hya_proto::{AgentName, MemberId};
use hya_runtime_abi::{ExtensionEventContext, HostError, ProjectionReducer, StateEdit};
use serde::Deserialize;
use serde_json::Value;

use crate::model::{
    ArchivedEntry, CHANNELS_BUNDLE_ID, ChannelKind, ChannelView, Fact, HandoffProjection,
    MailEndpoint, MailFact, MailMessage, MemberProjection, MemberRunStatus, ReportOutcome,
    ResidentWorkProjection, RosterEntry, RosterStatus, TeamState,
};

/// Reducer for `projection.extensions["hya/multi-agent"]`.
#[derive(Debug, Default)]
pub struct TeamReducer;

const OBSERVED: &[&str] = &[CHANNELS_BUNDLE_ID];

const MEMBERS: &str = "members";
const HANDOFF: &str = "handoff";
const ROSTER: &str = "roster";
const ARCHIVED: &str = "archived";
const CHANNELS: &str = "channels";
const INBOXES: &str = "inboxes";
const CURSORS: &str = "cursors";
/// [`TeamState`]'s fields in declaration order.
const FIELDS: &[&str] = &[
    MEMBERS, HANDOFF, ROSTER, ARCHIVED, CHANNELS, INBOXES, CURSORS,
];

impl ProjectionReducer for TeamReducer {
    fn bundle_id(&self) -> &str {
        crate::model::BUNDLE_ID
    }

    fn initial_state(&self) -> Value {
        serde_json::to_value(TeamState::default()).unwrap_or(Value::Null)
    }

    fn observed_bundles(&self) -> &[&str] {
        OBSERVED
    }

    fn apply(&self, state: &mut Value, event: &ExtensionEventContext) -> Result<(), HostError> {
        let mut team = StateEdit::new(state)?;
        if event.bundle == CHANNELS_BUNDLE_ID || event.kind == "mail_consumed" {
            if let Some(fact) = MailFact::decode(&event.kind, &event.payload) {
                fold_mail(&mut team, fact)?;
            }
        } else if let Some(fact) = Fact::decode(&event.kind, &event.payload) {
            fold_fact(&mut team, fact)?;
        }
        team.finish(FIELDS);
        Ok(())
    }
}

/// The fields of a channel view that select it.
#[derive(Deserialize)]
struct ChannelHead {
    #[serde(default)]
    kind: ChannelKind,
    #[serde(default)]
    unit: Option<String>,
}

/// One inbox's position fields (`Inbox` without decoding its mail).
#[derive(Default, Deserialize)]
struct InboxHead {
    #[serde(default)]
    base: u64,
    #[serde(default)]
    mail: Vec<serde::de::IgnoredAny>,
}

fn inbox_len(team: &StateEdit<'_>, handle: &str) -> Result<u64, HostError> {
    let head: InboxHead = team.get(INBOXES, handle)?.unwrap_or_default();
    Ok(head.base + head.mail.len() as u64)
}

fn push_mail(
    team: &mut StateEdit<'_>,
    handle: &str,
    message: &MailMessage,
) -> Result<(), HostError> {
    let encoded = serde_json::to_value(message)
        .map_err(|error| HostError::Internal(format!("encode mail: {error}")))?;
    match team.raw_mut(INBOXES, handle).and_then(Value::as_object_mut) {
        Some(inbox) => match inbox.get_mut("mail").and_then(Value::as_array_mut) {
            Some(mail) => mail.push(encoded),
            None => {
                inbox.insert("mail".to_owned(), Value::Array(vec![encoded]));
            }
        },
        None => team.put_raw(INBOXES, handle, serde_json::json!({ "mail": [encoded] })),
    }
    Ok(())
}

fn receives_mail(team: &StateEdit<'_>, handle: &str) -> Result<bool, HostError> {
    Ok(team
        .get::<RosterEntry>(ROSTER, handle)?
        .is_none_or(|entry| entry.accepts_mail()))
}

/// Drop `handle`'s mail before its acknowledged cursor (roster cursor and
/// `mail_consumed`).
fn acknowledge(team: &mut StateEdit<'_>, handle: &str) -> Result<(), HostError> {
    let roster = team
        .get::<RosterEntry>(ROSTER, handle)?
        .map_or(0, |entry| entry.resident_cursor);
    let cursor = roster.max(team.get::<u64>(CURSORS, handle)?.unwrap_or(0));
    let Some(head) = team.get::<InboxHead>(INBOXES, handle)? else {
        return Ok(());
    };
    let target = cursor.min(head.base + head.mail.len() as u64);
    if target <= head.base {
        return Ok(());
    }
    let Some(inbox) = team.raw_mut(INBOXES, handle).and_then(Value::as_object_mut) else {
        return Ok(());
    };
    let drop = usize::try_from(target - head.base).unwrap_or(usize::MAX);
    let emptied = match inbox.get_mut("mail").and_then(Value::as_array_mut) {
        Some(mail) => {
            mail.drain(..drop.min(mail.len()));
            mail.is_empty()
        }
        None => true,
    };
    if emptied {
        inbox.shift_remove("mail");
    }
    // `base` comes first in an inbox; it is never zero here.
    inbox.shift_insert(0, "base".to_owned(), Value::from(target));
    Ok(())
}

fn update_roster(
    team: &mut StateEdit<'_>,
    handle: &str,
    update: impl FnOnce(&mut RosterEntry) -> bool,
) -> Result<bool, HostError> {
    let Some(mut entry) = team.get::<RosterEntry>(ROSTER, handle)? else {
        return Ok(false);
    };
    if !update(&mut entry) {
        return Ok(false);
    }
    team.put(ROSTER, handle, &entry)?;
    Ok(true)
}

/// Fold one observed mail fact.
///
/// # Errors
/// [`HostError::Internal`] when the stored state does not decode.
pub fn fold_mail(team: &mut StateEdit<'_>, fact: MailFact) -> Result<(), HostError> {
    match fact {
        MailFact::ChannelCreated {
            channel,
            kind,
            unit,
            members,
        } => {
            let mut view: ChannelView = team.get(CHANNELS, &channel)?.unwrap_or_default();
            view.kind = kind;
            if unit.is_some() {
                view.unit = unit;
            }
            view.members.extend(members);
            team.put(CHANNELS, &channel, &view)?;
        }
        MailFact::Sent(message) => match &message.to {
            MailEndpoint::Handle(handle) => push_mail(team, handle, &message)?,
            MailEndpoint::Channel(channel) => {
                let members = team
                    .get::<ChannelView>(CHANNELS, channel)?
                    .map(|view| view.members)
                    .unwrap_or_default();
                for member in members {
                    if receives_mail(team, &member)? {
                        push_mail(team, &member, &message)?;
                    }
                }
            }
        },
        MailFact::Consumed { handle, through } => {
            let cursor = team.get::<u64>(CURSORS, &handle)?.unwrap_or(0).max(through);
            team.put(CURSORS, &handle, &cursor)?;
            update_roster(team, &handle, |entry| {
                entry.resident_cursor = entry.resident_cursor.max(through);
                true
            })?;
            acknowledge(team, &handle)?;
        }
    }
    Ok(())
}

/// Update `member`'s row (created on first sight) on the members list.
fn update_member(
    team: &mut StateEdit<'_>,
    member: MemberId,
    update: impl FnOnce(&mut MemberProjection),
) -> Result<(), HostError> {
    let id = serde_json::to_value(member)
        .map_err(|error| HostError::Internal(format!("encode member id: {error}")))?;
    let index = team
        .items(MEMBERS)
        .iter()
        .position(|row| row.get("member") == Some(&id));
    let mut row = match index {
        Some(index) => team
            .item::<MemberProjection>(MEMBERS, index)?
            .ok_or_else(|| HostError::Internal("member row vanished".into()))?,
        None => MemberProjection {
            member,
            child: None,
            subagent_type: AgentName::new(""),
            description: String::new(),
            depth: 0,
            status: MemberRunStatus::Spawning,
            summary: String::new(),
            directive: String::new(),
            tool_call: None,
        },
    };
    update(&mut row);
    team.set_item(MEMBERS, index.unwrap_or(usize::MAX), &row)
}

/// The first group channel (in key order) whose unit is `unit`.
fn unit_group(team: &StateEdit<'_>, unit: &str) -> Result<Option<String>, HostError> {
    for key in team.keys(CHANNELS) {
        if let Some(head) = team.get::<ChannelHead>(CHANNELS, &key)?
            && head.kind == ChannelKind::Group
            && head.unit.as_deref() == Some(unit)
        {
            return Ok(Some(key));
        }
    }
    Ok(None)
}

/// Fold one `hya/multi-agent` fact.
///
/// # Errors
/// [`HostError::Internal`] when the stored state does not decode.
pub fn fold_fact(team: &mut StateEdit<'_>, fact: Fact) -> Result<(), HostError> {
    match fact {
        Fact::MemberSpawned(spawned) => update_member(team, spawned.member, |row| {
            row.child = spawned.child;
            row.subagent_type = spawned.subagent_type;
            row.description = spawned.description;
            row.depth = spawned.depth;
            row.status = MemberRunStatus::Spawning;
            if !spawned.directive.is_empty() {
                row.directive = spawned.directive;
            }
            if spawned.tool_call.is_some() {
                row.tool_call = spawned.tool_call;
            }
        })?,
        Fact::MemberStatusChanged(changed) => {
            update_member(team, changed.member, |row| row.status = changed.status)?;
        }
        Fact::MemberFinished(finished) => update_member(team, finished.member, |row| {
            row.status = finished.status;
            row.summary = finished.summary;
            if finished.child.is_some() {
                row.child = finished.child;
            }
        })?,
        Fact::AgentRegistered(registered) => {
            let path = registered.path();
            if team.contains(ARCHIVED, &path)
                && !team.contains(ROSTER, &path)
                && let Some(parent) = &registered.parent
                && let Some(group) = unit_group(team, parent)?
            {
                let mut view: ChannelView = team.get(CHANNELS, &group)?.unwrap_or_default();
                view.members.insert(path.clone());
                team.put(CHANNELS, &group, &view)?;
            }
            let mut entry = match team.get::<RosterEntry>(ROSTER, &path)? {
                Some(entry) => entry,
                None => RosterEntry {
                    handle: path.clone(),
                    session: registered.agent_session,
                    agent_type: registered.agent_type.clone(),
                    mode: registered.mode,
                    status: RosterStatus::default(),
                    current_task: None,
                    resident_cursor: inbox_len(team, &path)?,
                    heartbeat_ms: 0,
                    resident_work: None,
                },
            };
            entry.session = registered.agent_session;
            entry.agent_type = registered.agent_type;
            entry.mode = registered.mode;
            team.put(ROSTER, &path, &entry)?;
            acknowledge(team, &entry.handle)?;
        }
        Fact::AgentActivityChanged(changed) => {
            update_roster(team, &changed.handle, |entry| {
                entry.status = changed.status;
                if changed.current_task.is_some() {
                    entry.current_task = changed.current_task;
                }
                true
            })?;
        }
        Fact::ResidentWorkStarted(started) => {
            update_roster(team, &started.handle, |entry| {
                if entry.session != started.actor_session || !entry.mode.is_resident() {
                    return false;
                }
                entry.status = RosterStatus::Busy;
                entry.resident_work = Some(ResidentWorkProjection {
                    epoch: started.epoch,
                    inbox_through: started.inbox_through,
                });
                true
            })?;
        }
        Fact::ResidentWorkFinished(finished) => {
            let settled = update_roster(team, &finished.handle, |entry| {
                if entry
                    .resident_work
                    .is_none_or(|work| work.epoch != finished.epoch)
                {
                    return false;
                }
                entry.resident_work = None;
                entry.resident_cursor = entry.resident_cursor.max(finished.inbox_through);
                true
            })?;
            if settled {
                acknowledge(team, &finished.handle)?;
            }
        }
        Fact::AgentHeartbeat(heartbeat) => {
            update_roster(team, &heartbeat.handle, |entry| {
                entry.heartbeat_ms = entry.heartbeat_ms.max(heartbeat.heartbeat_ms);
                true
            })?;
        }
        Fact::SubagentReported(reported) => update_member(team, reported.member, |row| {
            row.status = match reported.outcome {
                ReportOutcome::Done => MemberRunStatus::Done,
                ReportOutcome::Failed => MemberRunStatus::Failed,
            };
            row.summary = reported.report;
        })?,
        Fact::HandoffCommitted(handoff) => team.set_field(
            HANDOFF,
            &HandoffProjection {
                generation: handoff.generation,
                doc: handoff.doc,
                degraded: handoff.degraded,
            },
        )?,
        Fact::AgentArchived(archived) => {
            if let Some(entry) = team.remove::<RosterEntry>(ROSTER, &archived.handle)? {
                team.put(
                    ARCHIVED,
                    &archived.handle,
                    &ArchivedEntry {
                        handle: archived.handle.clone(),
                        session: archived.child,
                        agent_type: entry.agent_type,
                        reason: archived.reason,
                    },
                )?;
            }
            for key in team.keys(CHANNELS) {
                if team
                    .get::<ChannelHead>(CHANNELS, &key)?
                    .is_some_and(|head| head.kind == ChannelKind::Group)
                {
                    let mut view: ChannelView = team.get(CHANNELS, &key)?.unwrap_or_default();
                    if view.members.remove(&archived.handle) {
                        team.put(CHANNELS, &key, &view)?;
                    }
                }
            }
        }
        Fact::AgentRestarted(restarted) => {
            team.remove::<ArchivedEntry>(ARCHIVED, &restarted.handle)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "fold_tests.rs"]
mod tests;
