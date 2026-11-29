//! Projection reducer folding `hya/multi-agent` facts and the observed
//! `hya/agent-channels` mail facts into [`TeamState`].

use hya_proto::{AgentName, MemberId};
use hya_runtime_abi::{ExtensionEventContext, HostError, ProjectionReducer};
use serde_json::Value;

use crate::model::{
    ArchivedEntry, CHANNELS_BUNDLE_ID, ChannelKind, Fact, HandoffProjection, MailEndpoint,
    MailFact, MemberProjection, MemberRunStatus, ReportOutcome, ResidentWorkProjection,
    RosterEntry, RosterStatus, TeamState,
};

/// Reducer for `projection.extensions["hya/multi-agent"]`.
#[derive(Debug, Default)]
pub struct TeamReducer;

const OBSERVED: &[&str] = &[CHANNELS_BUNDLE_ID];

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
        let mut team: TeamState = if state.is_null() {
            TeamState::default()
        } else {
            serde_json::from_value(state.clone()).map_err(|error| {
                HostError::Internal(format!("decode multi-agent state: {error}"))
            })?
        };
        let changed = if event.bundle == CHANNELS_BUNDLE_ID {
            MailFact::decode(&event.kind, &event.payload)
                .is_some_and(|fact| fold_mail(&mut team, fact))
        } else {
            Fact::decode(&event.kind, &event.payload).is_some_and(|fact| fold_fact(&mut team, fact))
        };
        if changed {
            *state = serde_json::to_value(&team).map_err(|error| {
                HostError::Internal(format!("encode multi-agent state: {error}"))
            })?;
        }
        Ok(())
    }
}

/// Fold one observed mail fact; `true` when the state changed.
pub fn fold_mail(team: &mut TeamState, fact: MailFact) -> bool {
    match fact {
        MailFact::ChannelCreated {
            channel,
            kind,
            unit,
            members,
        } => {
            let view = team.channels.entry(channel).or_default();
            view.kind = kind;
            if unit.is_some() {
                view.unit = unit;
            }
            view.members.extend(members);
        }
        MailFact::Sent(message) => match &message.to {
            MailEndpoint::Handle(handle) => {
                let handle = handle.clone();
                team.inboxes.entry(handle).or_default().mail.push(message);
            }
            MailEndpoint::Channel(channel) => {
                let members: Vec<String> = team
                    .channels
                    .get(channel)
                    .map(|view| view.members.iter().cloned().collect())
                    .unwrap_or_default();
                for member in members {
                    if team.receives_mail(&member) {
                        team.inboxes
                            .entry(member)
                            .or_default()
                            .mail
                            .push(message.clone());
                    }
                }
            }
        },
        MailFact::Consumed { handle, through } => {
            let cursor = team.cursors.entry(handle.clone()).or_insert(0);
            *cursor = (*cursor).max(through);
            if let Some(entry) = team.roster.get_mut(&handle) {
                entry.resident_cursor = entry.resident_cursor.max(through);
            }
            team.acknowledge(&handle);
        }
    }
    true
}

fn member_mut(members: &mut Vec<MemberProjection>, member: MemberId) -> &mut MemberProjection {
    let index = members
        .iter()
        .position(|row| row.member == member)
        .unwrap_or_else(|| {
            members.push(MemberProjection {
                member,
                child: None,
                subagent_type: AgentName::new(""),
                description: String::new(),
                depth: 0,
                status: MemberRunStatus::Spawning,
                summary: String::new(),
                directive: String::new(),
                tool_call: None,
            });
            members.len() - 1
        });
    &mut members[index]
}

/// Fold one `hya/multi-agent` fact; `true` when the state changed.
pub fn fold_fact(team: &mut TeamState, fact: Fact) -> bool {
    match fact {
        Fact::MemberSpawned(spawned) => {
            let row = member_mut(&mut team.members, spawned.member);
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
        }
        Fact::MemberStatusChanged(changed) => {
            member_mut(&mut team.members, changed.member).status = changed.status;
        }
        Fact::MemberFinished(finished) => {
            let row = member_mut(&mut team.members, finished.member);
            row.status = finished.status;
            row.summary = finished.summary;
            if finished.child.is_some() {
                row.child = finished.child;
            }
        }
        Fact::AgentRegistered(registered) => {
            let path = registered.path();
            if team.archived.contains_key(&path)
                && !team.roster.contains_key(&path)
                && let Some(parent) = &registered.parent
                && let Some(view) = team.channels.values_mut().find(|view| {
                    view.kind == ChannelKind::Group && view.unit.as_ref() == Some(parent)
                })
            {
                view.members.insert(path.clone());
            }
            let cursor = team.inbox_len(&path);
            let entry = team
                .roster
                .entry(path.clone())
                .or_insert_with(|| RosterEntry {
                    handle: path,
                    session: registered.agent_session,
                    agent_type: registered.agent_type.clone(),
                    mode: registered.mode,
                    status: RosterStatus::default(),
                    current_task: None,
                    resident_cursor: cursor,
                    heartbeat_ms: 0,
                    resident_work: None,
                });
            entry.session = registered.agent_session;
            entry.agent_type = registered.agent_type;
            entry.mode = registered.mode;
            let handle = entry.handle.clone();
            team.acknowledge(&handle);
        }
        Fact::AgentActivityChanged(changed) => {
            let Some(entry) = team.roster.get_mut(&changed.handle) else {
                return false;
            };
            entry.status = changed.status;
            if changed.current_task.is_some() {
                entry.current_task = changed.current_task;
            }
        }
        Fact::ResidentWorkStarted(started) => {
            let Some(entry) = team
                .roster
                .get_mut(&started.handle)
                .filter(|entry| entry.session == started.actor_session && entry.mode.is_resident())
            else {
                return false;
            };
            entry.status = RosterStatus::Busy;
            entry.resident_work = Some(ResidentWorkProjection {
                epoch: started.epoch,
                inbox_through: started.inbox_through,
            });
        }
        Fact::ResidentWorkFinished(finished) => {
            let Some(entry) = team.roster.get_mut(&finished.handle).filter(|entry| {
                entry
                    .resident_work
                    .is_some_and(|work| work.epoch == finished.epoch)
            }) else {
                return false;
            };
            entry.resident_work = None;
            entry.resident_cursor = entry.resident_cursor.max(finished.inbox_through);
            team.acknowledge(&finished.handle);
        }
        Fact::AgentHeartbeat(heartbeat) => {
            let Some(entry) = team.roster.get_mut(&heartbeat.handle) else {
                return false;
            };
            entry.heartbeat_ms = entry.heartbeat_ms.max(heartbeat.heartbeat_ms);
        }
        Fact::SubagentReported(reported) => {
            let row = member_mut(&mut team.members, reported.member);
            row.status = match reported.outcome {
                ReportOutcome::Done => MemberRunStatus::Done,
                ReportOutcome::Failed => MemberRunStatus::Failed,
            };
            row.summary = reported.report;
        }
        Fact::HandoffCommitted(handoff) => {
            team.handoff = Some(HandoffProjection {
                generation: handoff.generation,
                doc: handoff.doc,
                degraded: handoff.degraded,
            });
        }
        Fact::AgentArchived(archived) => {
            if let Some(entry) = team.roster.remove(&archived.handle) {
                team.archived.insert(
                    archived.handle.clone(),
                    ArchivedEntry {
                        handle: archived.handle.clone(),
                        session: archived.child,
                        agent_type: entry.agent_type,
                        reason: archived.reason,
                    },
                );
            }
            for view in team.channels.values_mut() {
                if view.kind == ChannelKind::Group {
                    view.members.remove(&archived.handle);
                }
            }
        }
        Fact::AgentRestarted(restarted) => {
            team.archived.remove(&restarted.handle);
        }
    }
    true
}

#[cfg(test)]
#[path = "fold_tests.rs"]
mod tests;
