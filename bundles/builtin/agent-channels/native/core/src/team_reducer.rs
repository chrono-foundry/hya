//! Reducer for `hya/agent-channels` that also observes `hya/multi-agent`
//! roster facts: mail reaches only members that still accept it, an
//! archived member leaves its unit group, and a revived one rejoins it.

use hya_runtime_abi::{ExtensionEventContext, HostError, ProjectionReducer};
use serde_json::Value;

use crate::contract::MULTI_AGENT_BUNDLE_ID;
use crate::mail::{ChannelKind, MailEndpoint};
use crate::model::{
    ArchivedEntry, BUNDLE_CHANNELS, ExtensionEvent, MailMessage, ResidentWork, RosterEntry,
    RosterStatus, TeamProjection, scope,
};

/// The reducer; observes `hya/multi-agent`.
#[derive(Debug, Default)]
pub struct ChannelsTeamReducer;

const OBSERVED: &[&str] = &[MULTI_AGENT_BUNDLE_ID];

fn inbox_len(state: &TeamProjection, handle: &str) -> u64 {
    state
        .inboxes
        .get(handle)
        .map_or(0, |inbox| inbox.len() as u64)
}

fn fold(state: &mut TeamProjection, event: ExtensionEvent) {
    match event {
        ExtensionEvent::ChannelJoined { .. } => {}
        ExtensionEvent::ChannelCreated {
            channel,
            kind,
            unit,
            members,
            ..
        } => {
            let view = state.channels.entry(channel).or_default();
            view.kind = kind;
            if unit.is_some() {
                view.unit = unit;
            }
            view.members.extend(members);
        }
        ExtensionEvent::MailSent {
            from,
            to,
            kind,
            body,
            ..
        } => {
            let index = state.mail.len();
            state.mail.push(MailMessage {
                from,
                to: to.clone(),
                kind,
                body,
            });
            match to {
                MailEndpoint::Handle(handle) => {
                    state.inboxes.entry(handle).or_default().push(index)
                }
                MailEndpoint::Channel(channel) => {
                    let view = state.channels.entry(channel).or_default();
                    view.log.push(index);
                    let members: Vec<String> = view.members.iter().cloned().collect();
                    for member in members {
                        if state.mail_recipient_is_live(&member) {
                            state.inboxes.entry(member).or_default().push(index);
                        }
                    }
                }
            }
        }
        ExtensionEvent::MailConsumed {
            handle, through, ..
        } => {
            let cursor = state.cursors.entry(handle).or_insert(0);
            *cursor = (*cursor).max(through);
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
            if state.archived.remove(&path).is_some()
                && let Some(parent) = parent
                && let Some(view) = state.channels.values_mut().find(|view| {
                    view.kind == ChannelKind::Group && view.unit.as_ref() == Some(&parent)
                })
            {
                view.members.insert(path.clone());
            }
            // A member registers having read the mail it already has.
            let cursor = inbox_len(state, &path);
            let entry = state
                .roster
                .entry(path.clone())
                .or_insert_with(|| RosterEntry {
                    handle: path,
                    session: agent_session,
                    mode,
                    status: RosterStatus::default(),
                    resident_cursor: cursor,
                    heartbeat_ms: 0,
                    resident_work: None,
                });
            entry.session = agent_session;
            entry.mode = mode;
        }
        ExtensionEvent::AgentActivityChanged { handle, status, .. } => {
            if let Some(entry) = state.roster.get_mut(&handle) {
                entry.status = status;
            }
        }
        ExtensionEvent::ResidentWorkStarted {
            actor_session,
            handle,
            epoch,
            inbox_through,
            ..
        } => {
            if let Some(entry) = state
                .roster
                .get_mut(&handle)
                .filter(|entry| entry.session == actor_session && entry.mode.is_resident())
            {
                entry.status = RosterStatus::Busy;
                entry.resident_work = Some(ResidentWork {
                    epoch,
                    inbox_through,
                });
            }
        }
        ExtensionEvent::ResidentWorkFinished {
            handle,
            epoch,
            inbox_through,
            ..
        } => {
            if let Some(entry) = state
                .roster
                .get_mut(&handle)
                .filter(|entry| entry.resident_work.is_some_and(|work| work.epoch == epoch))
            {
                entry.resident_work = None;
                entry.resident_cursor = entry.resident_cursor.max(inbox_through);
            }
        }
        ExtensionEvent::AgentHeartbeat {
            handle,
            heartbeat_ms,
            ..
        } => {
            if let Some(entry) = state.roster.get_mut(&handle) {
                entry.heartbeat_ms = entry.heartbeat_ms.max(heartbeat_ms);
            }
        }
        ExtensionEvent::AgentArchived { handle, child, .. } => {
            if state.roster.remove(&handle).is_some() {
                state.archived.insert(
                    handle.clone(),
                    ArchivedEntry {
                        handle: handle.clone(),
                        session: child,
                    },
                );
            }
            for view in state.channels.values_mut() {
                if view.kind == ChannelKind::Group {
                    view.members.remove(&handle);
                }
            }
        }
        ExtensionEvent::AgentRestarted { handle, .. } => {
            state.archived.remove(&handle);
        }
    }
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
        let mut folded: TeamProjection = if state.is_null() {
            TeamProjection::default()
        } else {
            serde_json::from_value(state.clone())
                .map_err(|error| HostError::Internal(format!("decode channels state: {error}")))?
        };
        fold(&mut folded, fact);
        *state = serde_json::to_value(&folded)
            .map_err(|error| HostError::Internal(format!("encode channels state: {error}")))?;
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
