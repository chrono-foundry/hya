//! Reducer for `hya/agent-channels` that also observes `hya/multi-agent`
//! roster facts: mail reaches only members that still accept it, an
//! archived member leaves its unit group, and a revived one rejoins it.

use std::collections::{BTreeMap, BTreeSet};

use hya_proto::{ChannelKind, MailEndpoint, RosterStatus, SubagentMode, scope};
use hya_runtime_abi::{ExtensionEventContext, HostError, ProjectionReducer};
use hya_tool::extension::{BUNDLE_CHANNELS, ChannelsExtensionState, ExtensionEvent, MailMessage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::contract::MULTI_AGENT_BUNDLE_ID;

/// Folded state: the channels state plus the roster facts it routes by.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChannelsTeamState {
    /// The channels state (same JSON as before).
    #[serde(flatten)]
    pub channels: ChannelsExtensionState,
    /// Live roster members by handle: `(mode, status)`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub roster: BTreeMap<String, (SubagentMode, RosterStatus)>,
    /// Archived handles.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub archived: BTreeSet<String>,
}

impl ChannelsTeamState {
    fn receives_mail(&self, handle: &str) -> bool {
        self.roster.get(handle).is_none_or(|(mode, status)| {
            !mode.is_resident() || !matches!(status, RosterStatus::Done | RosterStatus::Failed)
        })
    }
}

/// The reducer; observes `hya/multi-agent`.
#[derive(Debug, Default)]
pub struct ChannelsTeamReducer;

const OBSERVED: &[&str] = &[MULTI_AGENT_BUNDLE_ID];

fn fold(state: &mut ChannelsTeamState, event: ExtensionEvent) {
    match event {
        ExtensionEvent::ChannelCreated {
            channel,
            kind,
            unit,
            members,
            ..
        } => {
            let view = state.channels.channels.entry(channel).or_default();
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
            let index = state.channels.mail.len();
            state.channels.mail.push(MailMessage {
                from,
                to: to.clone(),
                kind,
                body,
            });
            match to {
                MailEndpoint::Handle(handle) => state
                    .channels
                    .inboxes
                    .entry(handle)
                    .or_default()
                    .push(index),
                MailEndpoint::Channel(channel) => {
                    let view = state.channels.channels.entry(channel).or_default();
                    view.log.push(index);
                    let members: Vec<String> = view.members.iter().cloned().collect();
                    for member in members {
                        if state.receives_mail(&member) {
                            state
                                .channels
                                .inboxes
                                .entry(member)
                                .or_default()
                                .push(index);
                        }
                    }
                }
            }
        }
        ExtensionEvent::MailConsumed {
            handle, through, ..
        } => {
            let cursor = state.channels.cursors.entry(handle).or_insert(0);
            *cursor = (*cursor).max(through);
        }
        ExtensionEvent::AgentRegistered {
            handle,
            parent,
            mode,
            ..
        } => {
            let path = parent.as_deref().map_or_else(
                || handle.clone(),
                |parent| scope::join_path(parent, &handle),
            );
            if state.archived.remove(&path)
                && let Some(parent) = parent
                && let Some(view) = state.channels.channels.values_mut().find(|view| {
                    view.kind == ChannelKind::Group && view.unit.as_ref() == Some(&parent)
                })
            {
                view.members.insert(path.clone());
            }
            let status = state
                .roster
                .get(&path)
                .map_or(RosterStatus::default(), |(_, status)| *status);
            state.roster.insert(path, (mode, status));
        }
        ExtensionEvent::AgentActivityChanged { handle, status, .. } => {
            if let Some(entry) = state.roster.get_mut(&handle) {
                entry.1 = status;
            }
        }
        ExtensionEvent::AgentArchived { handle, .. } => {
            if state.roster.remove(&handle).is_some() {
                state.archived.insert(handle.clone());
            }
            for view in state.channels.channels.values_mut() {
                if view.kind == ChannelKind::Group {
                    view.members.remove(&handle);
                }
            }
        }
        _ => {}
    }
}

impl ProjectionReducer for ChannelsTeamReducer {
    fn bundle_id(&self) -> &str {
        BUNDLE_CHANNELS
    }

    fn initial_state(&self) -> Value {
        serde_json::to_value(ChannelsTeamState::default()).unwrap_or(Value::Null)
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
        let mut folded: ChannelsTeamState = if state.is_null() {
            ChannelsTeamState::default()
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

    use hya_proto::{AgentName, Envelope, Event, EventSeq, Projection, SessionId};
    use hya_tool::ArchiveReason;
    use hya_tool::extension::{projection_reducers, team_projection};

    use super::*;

    /// A core-written log folds to the same channels state.
    #[test]
    fn core_written_log_replays_to_the_same_channels_state() {
        let root = SessionId::new();
        let child = SessionId::new();
        let group = "announce-abcdefgh".to_owned();
        let dm = "DM-abcdefgh".to_owned();
        let worker = "main/w-ab".to_owned();
        let mail = |to: &str, from: &str| ExtensionEvent::MailSent {
            session: root,
            from: from.into(),
            to: MailEndpoint::Channel(to.into()),
            kind: hya_proto::MailKind::Message,
            body: format!("{from} to {to}"),
        };
        let events: Vec<Event> = vec![
            ExtensionEvent::AgentRegistered {
                session: root,
                agent_session: root,
                handle: "main".into(),
                parent: None,
                agent_type: AgentName::new("build"),
                mode: SubagentMode::Transient,
            },
            ExtensionEvent::AgentRegistered {
                session: root,
                agent_session: child,
                handle: "w-ab".into(),
                parent: Some("main".into()),
                agent_type: AgentName::new("hya-task"),
                mode: SubagentMode::Resident,
            },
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
                reason: ArchiveReason::Reported,
            },
            mail(&group, "main"),
            ExtensionEvent::MailConsumed {
                session: root,
                handle: "main".into(),
                through: 2,
            },
            ExtensionEvent::AgentRegistered {
                session: root,
                agent_session: child,
                handle: "w-ab".into(),
                parent: Some("main".into()),
                agent_type: AgentName::new("hya-task"),
                mode: SubagentMode::Resident,
            },
            mail(&group, "main"),
        ]
        .into_iter()
        .map(ExtensionEvent::into_event)
        .collect();
        let registry = projection_reducers();
        let mut core = Projection::default();
        let mut state = Value::Null;
        for (index, event) in events.iter().enumerate() {
            core.apply_with(
                &Envelope {
                    seq: EventSeq(index as u64 + 1),
                    ts_millis: 0,
                    event: event.clone(),
                },
                &registry,
            );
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
        let folded: ChannelsTeamState = serde_json::from_value(state).unwrap();
        let team = team_projection(&core);
        assert_eq!(folded.channels.mail, team.mail);
        assert_eq!(folded.channels.inboxes, team.inboxes);
        assert_eq!(folded.channels.channels, team.channels);
        assert_eq!(folded.channels.cursors.get("main"), Some(&2));
    }
}
