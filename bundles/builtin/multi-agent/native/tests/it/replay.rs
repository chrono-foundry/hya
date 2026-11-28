//! Logs written by the core supervisor replay under this bundle's reducer:
//! `fixtures/core_team_log.json` holds the extension events of a real run of
//! the core supervisor (spawn, report, mail both ways, archive, revival) and
//! the team the core reducers folded from them (unread mail for live
//! handles).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use hya_multi_agent::fold::TeamReducer;
use hya_multi_agent::model::TeamState;
use hya_proto::{Envelope, Event};
use hya_runtime_abi::{ExtensionEventContext, ProjectionReducer as _};
use serde_json::{Value, json};

const FIXTURE: &str = include_str!("fixtures/core_team_log.json");

fn fold(events: &[Envelope]) -> TeamState {
    let mut state = TeamReducer.initial_state();
    for envelope in events {
        let Event::Extension {
            session,
            bundle,
            kind,
            payload,
        } = &envelope.event
        else {
            continue;
        };
        if bundle != TeamReducer.bundle_id()
            && !TeamReducer.observed_bundles().contains(&bundle.as_str())
        {
            continue;
        }
        TeamReducer
            .apply(
                &mut state,
                &ExtensionEventContext {
                    session: *session,
                    seq: envelope.seq,
                    ts_millis: envelope.ts_millis,
                    bundle: bundle.clone(),
                    kind: kind.clone(),
                    payload: payload.clone(),
                },
            )
            .unwrap();
    }
    serde_json::from_value(state).unwrap()
}

#[test]
fn core_supervisor_logs_replay_to_the_same_team() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let sessions = fixture["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 3, "root, revived member, reported member");
    for session in sessions {
        let id = &session["session"];
        let events: Vec<Envelope> = serde_json::from_value(session["events"].clone()).unwrap();
        let expected = &session["expected"];
        let team = fold(&events);
        assert_eq!(
            serde_json::to_value(&team.roster).unwrap(),
            expected["roster"],
            "{id} roster"
        );
        assert_eq!(
            serde_json::to_value(&team.archived).unwrap(),
            expected["archived"],
            "{id} archived"
        );
        assert_eq!(
            serde_json::to_value(&team.members).unwrap(),
            expected["members"],
            "{id} members"
        );
        assert_eq!(
            serde_json::to_value(&team.handoff).unwrap(),
            expected["handoff"],
            "{id} handoff"
        );
        for (channel, view) in expected["channels"].as_object().unwrap() {
            let folded = team.channels.get(channel).expect("observed channel");
            assert_eq!(
                json!({"kind": folded.kind, "unit": folded.unit, "members": folded.members}),
                *view,
                "{id} channel {channel}"
            );
        }
        assert_eq!(
            team.channels.len(),
            expected["channels"].as_object().unwrap().len(),
            "{id} channels"
        );
        for (handle, inbox) in expected["inboxes"].as_object().unwrap() {
            assert_eq!(
                team.inbox_len(handle),
                inbox["len"],
                "{id} {handle} inbox length"
            );
            // The core kept no cursor for archived handles; the bundle drops
            // their inboxes. Unread mail is compared for the live roster.
            if !team.roster.contains_key(handle) {
                continue;
            }
            let cursor = team.cursor(handle);
            assert_eq!(cursor, inbox["cursor"], "{id} {handle} cursor");
            let unread: Vec<&str> = team
                .unread(handle, cursor)
                .map(|m| m.body.as_str())
                .collect();
            assert_eq!(json!(unread), inbox["unread"], "{id} {handle} unread");
        }
    }
    let root = &sessions[0]["expected"];
    assert!(
        root["inboxes"]["main"]["unread"]
            .as_array()
            .unwrap()
            .contains(&json!("A_AFTER_REVIVAL")),
        "the fixture covers unread lead mail after a revival: {root}"
    );
}
