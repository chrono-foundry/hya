//! Reducer for `hya/agent-channels` that also observes `hya/multi-agent`
//! roster facts: mail reaches only members that still accept it, an
//! archived member leaves its unit group, and a revived one rejoins it.
//!
//! The fold edits the stored JSON in place ([`StateEdit`]): each event
//! decodes and re-encodes only the channel, inbox, or roster entry it
//! touches, so its cost does not grow with the team's mail.

use std::collections::BTreeSet;

use hya_runtime_abi::{ExtensionEventContext, HostError, ProjectionReducer, StateEdit};
use serde::Deserialize;
use serde_json::Value;

use crate::contract::MULTI_AGENT_BUNDLE_ID;
use crate::mail::{ChannelKind, MailEndpoint};
use crate::model::{
    ArchivedEntry, BUNDLE_CHANNELS, ChannelProjection, ExtensionEvent, MailMessage, ResidentWork,
    RosterEntry, RosterStatus, TeamProjection, scope,
};

/// The reducer; observes `hya/multi-agent`.
#[derive(Debug, Default)]
pub struct ChannelsTeamReducer;

const OBSERVED: &[&str] = &[MULTI_AGENT_BUNDLE_ID];

const MAIL: &str = "mail";
const INBOXES: &str = "inboxes";
const CHANNELS: &str = "channels";
const CURSORS: &str = "cursors";
const ROSTER: &str = "roster";
const ARCHIVED: &str = "archived";
/// [`TeamProjection`]'s fields in declaration order.
const FIELDS: &[&str] = &[MAIL, INBOXES, CHANNELS, CURSORS, ROSTER, ARCHIVED];

/// The fields of a channel that select and address it, without its log.
#[derive(Deserialize)]
struct ChannelHead {
    #[serde(default)]
    kind: ChannelKind,
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
    members: BTreeSet<String>,
}

fn inbox_len(state: &StateEdit<'_>, handle: &str) -> u64 {
    state
        .raw(INBOXES, handle)
        .and_then(Value::as_array)
        .map_or(0, |inbox| inbox.len() as u64)
}

fn deliver(state: &mut StateEdit<'_>, handle: &str, index: usize) {
    match state.raw_mut(INBOXES, handle).and_then(Value::as_array_mut) {
        Some(inbox) => inbox.push(Value::from(index)),
        None => state.put_raw(INBOXES, handle, Value::Array(vec![Value::from(index)])),
    }
}

fn recipient_is_live(state: &StateEdit<'_>, handle: &str) -> Result<bool, HostError> {
    Ok(state
        .get::<RosterEntry>(ROSTER, handle)?
        .is_none_or(|entry| entry.accepts_mail()))
}

fn update_roster(
    state: &mut StateEdit<'_>,
    handle: &str,
    update: impl FnOnce(&mut RosterEntry) -> bool,
) -> Result<(), HostError> {
    if let Some(mut entry) = state.get::<RosterEntry>(ROSTER, handle)?
        && update(&mut entry)
    {
        state.put(ROSTER, handle, &entry)?;
    }
    Ok(())
}

/// Group channels in key order, with their unit.
fn groups(state: &StateEdit<'_>) -> Result<Vec<(String, Option<String>)>, HostError> {
    let mut out = Vec::new();
    for key in state.keys(CHANNELS) {
        if let Some(head) = state.get::<ChannelHead>(CHANNELS, &key)?
            && head.kind == ChannelKind::Group
        {
            out.push((key, head.unit));
        }
    }
    Ok(out)
}

fn update_channel(
    state: &mut StateEdit<'_>,
    channel: &str,
    update: impl FnOnce(&mut ChannelProjection) -> bool,
) -> Result<(), HostError> {
    let mut view: ChannelProjection = state.get(CHANNELS, channel)?.unwrap_or_default();
    if update(&mut view) {
        state.put(CHANNELS, channel, &view)?;
    }
    Ok(())
}

fn fold(state: &mut StateEdit<'_>, event: ExtensionEvent) -> Result<(), HostError> {
    match event {
        ExtensionEvent::ChannelJoined { .. } => {}
        ExtensionEvent::ChannelCreated {
            channel,
            kind,
            unit,
            members,
            ..
        } => update_channel(state, &channel, |view| {
            view.kind = kind;
            if unit.is_some() {
                view.unit = unit;
            }
            view.members.extend(members);
            true
        })?,
        ExtensionEvent::MailSent {
            from,
            to,
            kind,
            body,
            ..
        } => {
            let index = state.push(
                MAIL,
                &MailMessage {
                    from,
                    to: to.clone(),
                    kind,
                    body,
                },
            )?;
            match to {
                MailEndpoint::Handle(handle) => deliver(state, &handle, index),
                MailEndpoint::Channel(channel) => {
                    let members = match state.get::<ChannelHead>(CHANNELS, &channel)? {
                        Some(head) => {
                            let view = state
                                .raw_mut(CHANNELS, &channel)
                                .and_then(Value::as_object_mut)
                                .ok_or_else(|| HostError::Internal("channel vanished".into()))?;
                            match view.get_mut("log").and_then(Value::as_array_mut) {
                                Some(log) => log.push(Value::from(index)),
                                // `log` is the last field of a channel.
                                None => {
                                    view.insert(
                                        "log".to_owned(),
                                        Value::Array(vec![Value::from(index)]),
                                    );
                                }
                            }
                            head.members
                        }
                        None => {
                            state.put(
                                CHANNELS,
                                &channel,
                                &ChannelProjection {
                                    log: vec![index],
                                    ..ChannelProjection::default()
                                },
                            )?;
                            BTreeSet::new()
                        }
                    };
                    for member in members {
                        if recipient_is_live(state, &member)? {
                            deliver(state, &member, index);
                        }
                    }
                }
            }
        }
        ExtensionEvent::MailConsumed {
            handle, through, ..
        } => {
            let cursor = state
                .get::<u64>(CURSORS, &handle)?
                .unwrap_or(0)
                .max(through);
            state.put(CURSORS, &handle, &cursor)?;
        }
        ExtensionEvent::AgentRegistered {
            agent_session,
            handle,
            parent,
            mode,
            ..
        } => {
            let path = parent.as_deref().map_or_else(
                || handle.clone(),
                |parent| scope::join_path(parent, &handle),
            );
            if state.remove::<ArchivedEntry>(ARCHIVED, &path)?.is_some()
                && let Some(parent) = parent
                && let Some((group, _)) = groups(state)?
                    .into_iter()
                    .find(|(_, unit)| unit.as_ref() == Some(&parent))
            {
                update_channel(state, &group, |view| {
                    view.members.insert(path.clone());
                    true
                })?;
            }
            // A member registers having read the mail it already has.
            let mut entry = match state.get::<RosterEntry>(ROSTER, &path)? {
                Some(entry) => entry,
                None => RosterEntry {
                    handle: path.clone(),
                    session: agent_session,
                    mode,
                    status: RosterStatus::default(),
                    resident_cursor: inbox_len(state, &path),
                    heartbeat_ms: 0,
                    resident_work: None,
                },
            };
            entry.session = agent_session;
            entry.mode = mode;
            state.put(ROSTER, &path, &entry)?;
        }
        ExtensionEvent::AgentActivityChanged { handle, status, .. } => {
            update_roster(state, &handle, |entry| {
                entry.status = status;
                true
            })?;
        }
        ExtensionEvent::ResidentWorkStarted {
            actor_session,
            handle,
            epoch,
            inbox_through,
            ..
        } => update_roster(state, &handle, |entry| {
            if entry.session != actor_session || !entry.mode.is_resident() {
                return false;
            }
            entry.status = RosterStatus::Busy;
            entry.resident_work = Some(ResidentWork {
                epoch,
                inbox_through,
            });
            true
        })?,
        ExtensionEvent::ResidentWorkFinished {
            handle,
            epoch,
            inbox_through,
            ..
        } => update_roster(state, &handle, |entry| {
            if entry.resident_work.is_none_or(|work| work.epoch != epoch) {
                return false;
            }
            entry.resident_work = None;
            entry.resident_cursor = entry.resident_cursor.max(inbox_through);
            true
        })?,
        ExtensionEvent::AgentHeartbeat {
            handle,
            heartbeat_ms,
            ..
        } => update_roster(state, &handle, |entry| {
            entry.heartbeat_ms = entry.heartbeat_ms.max(heartbeat_ms);
            true
        })?,
        ExtensionEvent::AgentArchived { handle, child, .. } => {
            if state.remove::<RosterEntry>(ROSTER, &handle)?.is_some() {
                state.put(
                    ARCHIVED,
                    &handle,
                    &ArchivedEntry {
                        handle: handle.clone(),
                        session: child,
                    },
                )?;
            }
            for (group, _) in groups(state)? {
                update_channel(state, &group, |view| view.members.remove(&handle))?;
            }
        }
        ExtensionEvent::AgentRestarted { handle, .. } => {
            state.remove::<ArchivedEntry>(ARCHIVED, &handle)?;
        }
    }
    Ok(())
}

impl ProjectionReducer for ChannelsTeamReducer {
    fn bundle_id(&self) -> &str {
        BUNDLE_CHANNELS
    }

    fn initial_state(&self) -> Value {
        serde_json::to_value(TeamProjection::default()).unwrap_or(Value::Null)
    }

    fn observed_bundles(&self) -> &[&str] {
        OBSERVED
    }

    fn apply(&self, state: &mut Value, event: &ExtensionEventContext) -> Result<(), HostError> {
        let Some(fact) =
            ExtensionEvent::from_parts(event.session, &event.bundle, &event.kind, &event.payload)
        else {
            return Ok(());
        };
        let mut edit = StateEdit::new(state)?;
        fold(&mut edit, fact)?;
        edit.finish(FIELDS);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use hya_proto::{AgentName, Event, EventSeq, SessionId};

    use super::*;
    use crate::mail::MailKind;
    use crate::model::SubagentMode;

    /// A team log folds mail into the inboxes of members that still take it:
    /// a done member gets no more, an archived one leaves its unit group, and
    /// a revived one rejoins it. Logs the core supervisor wrote are pinned
    /// against its recorded projections by the multi-agent `replay` test.
    #[test]
    fn mail_follows_the_members_that_still_take_it() {
        let root = SessionId::new();
        let child = SessionId::new();
        let group = "announce-abcdefgh".to_owned();
        let dm = "DM-abcdefgh".to_owned();
        let worker = "main/w-ab".to_owned();
        let mail = |to: &str, from: &str| ExtensionEvent::MailSent {
            session: root,
            from: from.into(),
            to: MailEndpoint::Channel(to.into()),
            kind: MailKind::Message,
            body: format!("{from} to {to}"),
        };
        let registered = |agent_session, handle: &str, parent: Option<&str>, mode| {
            ExtensionEvent::AgentRegistered {
                session: root,
                agent_session,
                handle: handle.into(),
                parent: parent.map(str::to_owned),
                agent_type: AgentName::new("hya-task"),
                mode,
            }
        };
        let events: Vec<Event> = vec![
            registered(root, "main", None, SubagentMode::Transient),
            registered(child, "w-ab", Some("main"), SubagentMode::Resident),
            ExtensionEvent::ChannelCreated {
                session: root,
                channel: group.clone(),
                kind: ChannelKind::Group,
                unit: Some("main".into()),
                members: vec!["main".into(), worker.clone()],
            },
            ExtensionEvent::ChannelCreated {
                session: root,
                channel: dm.clone(),
                kind: ChannelKind::Dm,
                unit: None,
                members: vec!["main".into(), worker.clone()],
            },
            mail(&dm, "main"),
            mail(&group, "main"),
            ExtensionEvent::AgentActivityChanged {
                session: root,
                handle: worker.clone(),
                status: RosterStatus::Done,
                current_task: None,
            },
            mail(&dm, "main"),
            ExtensionEvent::AgentArchived {
                session: root,
                handle: worker.clone(),
                child,
            },
            mail(&group, "main"),
            ExtensionEvent::MailConsumed {
                session: root,
                handle: "main".into(),
                through: 2,
            },
            registered(child, "w-ab", Some("main"), SubagentMode::Resident),
            mail(&group, "main"),
        ]
        .into_iter()
        .map(ExtensionEvent::into_event)
        .collect();
        let mut state = Value::Null;
        for event in &events {
            let Event::Extension {
                session,
                bundle,
                kind,
                payload,
            } = event
            else {
                continue;
            };
            ChannelsTeamReducer
                .apply(
                    &mut state,
                    &ExtensionEventContext {
                        session: *session,
                        seq: EventSeq(0),
                        ts_millis: 0,
                        bundle: bundle.clone(),
                        kind: kind.clone(),
                        payload: payload.clone(),
                    },
                )
                .unwrap();
            // The in-place fold stores exactly what encoding the typed state writes.
            let typed: TeamProjection = serde_json::from_value(state.clone()).unwrap();
            assert_eq!(
                serde_json::to_string(&state).unwrap(),
                serde_json::to_string(&typed).unwrap()
            );
        }
        let team: TeamProjection = serde_json::from_value(state).unwrap();
        assert_eq!(team.mail.len(), 5);
        assert_eq!(team.inboxes["main"], [0, 1, 2, 3, 4]);
        assert_eq!(
            team.inboxes[&worker],
            [0, 1, 4],
            "no mail while done or archived"
        );
        assert_eq!(team.channels[&group].log, [1, 3, 4]);
        assert!(
            team.channels[&group].members.contains(&worker),
            "the revived member rejoins its unit group"
        );
        assert_eq!(team.channels[&dm].log, [0, 2]);
        assert_eq!(team.cursors.get("main"), Some(&2));
        assert_eq!(team.roster[&worker].session, child);
        assert_eq!(team.roster[&worker].resident_cursor, 2, "read at revival");
        assert!(team.archived.is_empty());
    }
}
