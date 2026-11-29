//! Logs written by the core supervisor replay under the bundle reducers of
//! `hya/multi-agent` and `hya/agent-channels`: `fixtures/core_team_log.json`
//! holds the extension events of a real run of the core supervisor (spawn,
//! report, mail both ways, archive, revival) and the projections the core
//! reducers folded from them (its `note` says how).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use hya_agent_channels::team_reducer::ChannelsTeamReducer;
use hya_multi_agent::fold::TeamReducer;
use hya_multi_agent::model::TeamState;
use hya_proto::{Envelope, Event};
use hya_runtime_abi::{ExtensionEventContext, ProjectionReducer};
use serde_json::{Value, json};

const FIXTURE: &str = include_str!("fixtures/core_team_log.json");

fn sessions() -> Vec<Value> {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let sessions = fixture["sessions"].as_array().unwrap().clone();
    assert_eq!(sessions.len(), 3, "root, revived member, reported member");
    sessions
}

fn fold(reducer: &dyn ProjectionReducer, events: &[Envelope]) -> Value {
    let mut state = reducer.initial_state();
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
        if bundle != reducer.bundle_id() && !reducer.observed_bundles().contains(&bundle.as_str()) {
            continue;
        }
        reducer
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
    state
}

#[test]
fn core_supervisor_logs_replay_to_the_same_team() {
    let sessions = sessions();
    for session in &sessions {
        let id = &session["session"];
        let events: Vec<Envelope> = serde_json::from_value(session["events"].clone()).unwrap();
        let expected = &session["expected"];
        let team: TeamState = serde_json::from_value(fold(&TeamReducer, &events)).unwrap();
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
            // The core read an archived handle's cursor as 0 (it applied
            // `mail_consumed` to roster entries only); `TeamState::cursor`
            // also counts `mail_consumed` for archived handles. Cursor and
            // unread mail are compared for the live roster only.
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

/// The same logs under `hya/agent-channels`' roster-observing reducer: the
/// channel views, each inbox's length, and the mail past the core cursor.
/// Only this reducer matches: the core multi-agent reducer removes an
/// archived member from its unit group in the channels state, and the
/// currently registered `AgentChannelsProjectionReducer` does not observe
/// archives, so it keeps archived members in the group.
#[test]
fn core_supervisor_logs_replay_to_the_same_channels() {
    for session in &sessions() {
        let id = &session["session"];
        let events: Vec<Envelope> = serde_json::from_value(session["events"].clone()).unwrap();
        let expected = &session["expected"];
        let state = fold(&ChannelsTeamReducer, &events);
        let field =
            |value: &Value, key: &str, empty: Value| value.get(key).cloned().unwrap_or(empty);
        let channels: serde_json::Map<String, Value> = field(&state, "channels", json!({}))
            .as_object()
            .unwrap()
            .iter()
            .map(|(channel, view)| {
                let view = json!({
                    "kind": view["kind"],
                    "unit": field(view, "unit", Value::Null),
                    "members": field(view, "members", json!([])),
                });
                (channel.clone(), view)
            })
            .collect();
        assert_eq!(
            Value::Object(channels),
            expected["channels"],
            "{id} channels"
        );
        let folded = field(&state, "inboxes", json!({}));
        let mail = field(&state, "mail", json!([]));
        let inboxes = expected["inboxes"].as_object().unwrap();
        assert_eq!(
            folded.as_object().unwrap().len(),
            inboxes.len(),
            "{id} inboxes"
        );
        for (handle, inbox) in inboxes {
            let indices = folded[handle].as_array().unwrap();
            assert_eq!(indices.len(), inbox["len"], "{id} {handle} inbox length");
            let skip = usize::try_from(inbox["cursor"].as_u64().unwrap()).unwrap();
            let unread: Vec<&Value> = indices
                .iter()
                .skip(skip)
                .map(|index| &mail[usize::try_from(index.as_u64().unwrap()).unwrap()])
                .filter(|mail| mail["from"].as_str() != Some(handle))
                .map(|mail| &mail["body"])
                .collect();
            assert_eq!(json!(unread), inbox["unread"], "{id} {handle} unread");
        }
    }
}
