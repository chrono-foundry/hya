#![allow(clippy::unwrap_used, clippy::expect_used)]

use hya_proto::{
    ActorEpoch, AgentName, Envelope, Event, EventSeq, MemberId, Projection, SessionId, SubagentMode,
};
use hya_runtime_abi::{ExtensionEventContext, ProjectionReducer as _};
use hya_tool::extension::{ExtensionEvent, projection_reducers, team_projection};
use hya_tool::{ArchiveReason, ReportOutcome};
use serde_json::Value;

use super::TeamReducer;
use crate::model::TeamState;

fn fold_both(events: &[Event]) -> (Projection, TeamState) {
    let registry = projection_reducers();
    let mut core = Projection::default();
    let mut state = Value::Null;
    for (index, event) in events.iter().enumerate() {
        let envelope = Envelope {
            seq: EventSeq(index as u64 + 1),
            ts_millis: 0,
            event: event.clone(),
        };
        core.apply_with(&envelope, &registry);
        let Event::Extension {
            session,
            bundle,
            kind,
            payload,
        } = event
        else {
            continue;
        };
        TeamReducer
            .apply(
                &mut state,
                &ExtensionEventContext {
                    session: *session,
                    seq: envelope.seq,
                    ts_millis: 0,
                    bundle: bundle.clone(),
                    kind: kind.clone(),
                    payload: payload.clone(),
                },
            )
            .unwrap();
    }
    (core, serde_json::from_value(state).unwrap())
}

/// A log written by the core supervisor folds to the same team under the
/// bundle reducer: roster, archive, members, handoff, cursors, and unread mail.
#[test]
fn core_written_team_log_replays_to_the_same_team() {
    let root = SessionId::new();
    let child = SessionId::new();
    let member = MemberId::new();
    let group = "announce-abcdefgh".to_string();
    let dm = "DM-abcdefgh".to_string();
    let lead = "main".to_string();
    let worker = "main/hya-task-ab".to_string();
    let epoch = ActorEpoch::INITIAL;
    let mail = |from: &str, body: &str| ExtensionEvent::MailSent {
        session: root,
        from: from.into(),
        to: hya_proto::MailEndpoint::Channel(dm.clone()),
        kind: hya_proto::MailKind::Message,
        body: body.into(),
    };
    let events: Vec<Event> = vec![
        ExtensionEvent::AgentRegistered {
            session: root,
            agent_session: root,
            handle: lead.clone(),
            parent: None,
            agent_type: AgentName::new("build"),
            mode: SubagentMode::Transient,
        },
        ExtensionEvent::MemberSpawned {
            session: root,
            member,
            child: Some(child),
            subagent_type: AgentName::new("hya-task"),
            description: "look".into(),
            depth: 1,
            directive: "look around".into(),
            tool_call: None,
        },
        ExtensionEvent::AgentRegistered {
            session: root,
            agent_session: child,
            handle: "hya-task-ab".into(),
            parent: Some(lead.clone()),
            agent_type: AgentName::new("hya-task"),
            mode: SubagentMode::Resident,
        },
        ExtensionEvent::ChannelCreated {
            session: root,
            channel: group.clone(),
            kind: hya_proto::ChannelKind::Group,
            unit: Some(lead.clone()),
            members: vec![lead.clone(), worker.clone()],
        },
        ExtensionEvent::ChannelCreated {
            session: root,
            channel: dm.clone(),
            kind: hya_proto::ChannelKind::Dm,
            unit: None,
            members: vec![lead.clone(), worker.clone()],
        },
        mail("main", "look around"),
        ExtensionEvent::ResidentWorkStarted {
            session: root,
            actor_session: child,
            handle: worker.clone(),
            epoch,
            inbox_through: 1,
        },
        mail("main", "also check docs"),
        ExtensionEvent::ResidentWorkFinished {
            session: root,
            handle: worker.clone(),
            epoch,
            inbox_through: 1,
        },
        mail(&worker, "done: found it"),
        ExtensionEvent::MailConsumed {
            session: root,
            handle: lead.clone(),
            through: 1,
        },
        ExtensionEvent::SubagentReported {
            session: root,
            member,
            child,
            handle: worker.clone(),
            outcome: ReportOutcome::Done,
            report: "found it".into(),
        },
        ExtensionEvent::AgentArchived {
            session: root,
            handle: worker.clone(),
            child,
            reason: ArchiveReason::Reported,
        },
        mail("main", "one more thing"),
        ExtensionEvent::AgentRegistered {
            session: root,
            agent_session: child,
            handle: "hya-task-ab".into(),
            parent: Some(lead.clone()),
            agent_type: AgentName::new("hya-task"),
            mode: SubagentMode::Resident,
        },
        ExtensionEvent::AgentRestarted {
            session: root,
            handle: worker.clone(),
            child,
            epoch: ActorEpoch::from_storage(2),
        },
        mail("main", "after revival"),
    ]
    .into_iter()
    .map(ExtensionEvent::into_event)
    .collect();

    let (core, bundle) = fold_both(&events);
    let core_team = team_projection(&core);
    let core_members = hya_tool::extension::members_projection(&core);

    assert_eq!(
        serde_json::to_value(&core_team.roster).unwrap(),
        serde_json::to_value(&bundle.roster).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&core_team.archived).unwrap(),
        serde_json::to_value(&bundle.archived).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&core_members).unwrap(),
        serde_json::to_value(&bundle.members).unwrap()
    );
    for handle in [lead.as_str(), worker.as_str()] {
        let core_len = core_team.inboxes.get(handle).map_or(0, Vec::len) as u64;
        assert_eq!(core_len, bundle.inbox_len(handle), "{handle} inbox length");
        let cursor = core_team
            .roster
            .get(handle)
            .map_or(0, |e| e.resident_cursor);
        assert_eq!(cursor, bundle.cursor(handle), "{handle} cursor");
        let core_unread: Vec<_> = core_team
            .unread_incoming_mail(handle, cursor)
            .map(|mail| mail.body.clone())
            .collect();
        let unread: Vec<_> = bundle
            .unread(handle, cursor)
            .map(|mail| mail.body.clone())
            .collect();
        assert_eq!(core_unread, unread, "{handle} unread");
    }
    assert_eq!(bundle.unread(&worker, bundle.cursor(&worker)).count(), 1);
    assert!(
        bundle.inboxes[&lead].base >= 1,
        "acknowledged mail is dropped from the folded inbox"
    );
}

#[test]
fn undecodable_team_state_is_an_error_not_an_empty_team() {
    let mut projection = Projection::default();
    assert!(TeamState::of(&projection).unwrap().members.is_empty());
    projection.extensions.insert(
        crate::model::BUNDLE_ID.to_owned(),
        serde_json::json!({ "members": 5 }),
    );
    let error = TeamState::of(&projection).unwrap_err();
    assert!(error.to_string().contains("undecodable"), "{error}");
}
