//! The string contracts between `hya/multi-agent` and `hya/agent-channels`
//! (plan section 3.6), pinned with both bundles loaded: the `/send` and
//! `/members/revive` endpoints and the transient keys each side reads.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use hya_multi_agent::model::{AgentRestarted, Fact, SubagentReported};
use hya_runtime_abi::NativeBundleApiHandler as _;
use serde_json::{Value, json};

use crate::support::lifecycle::{BOUND, Gate, Harness, Round, output};
use crate::support::{self, facts, team};

/// Each key or path the callers name as a literal is the owner's constant,
/// and each called endpoint is served by its owner.
#[test]
fn string_contracts_match_between_the_bundles() {
    use hya_agent_channels::contract as channels;
    use hya_multi_agent::contract as multi;
    assert_eq!(
        channels::MULTI_AGENT_BUNDLE_ID,
        hya_multi_agent::model::BUNDLE_ID
    );
    assert_eq!(
        hya_multi_agent::model::CHANNELS_BUNDLE_ID,
        hya_agent_channels::AGENT_CHANNELS_BUNDLE_ID
    );
    assert_eq!(channels::USER_STOPPED_KEY, multi::USER_STOPPED_KEY);
    assert_eq!(channels::MAIL_MARK_KEY, multi::MAIL_MARK_KEY);
    assert_eq!(channels::MAIL_CONSUMED_KEY, multi::MAIL_CONSUMED_KEY);
    assert_eq!(channels::CHANNEL_POLICY_KEY, multi::CHANNEL_POLICY_KEY);

    let revive =
        hya_multi_agent::SupervisorApiHandler::new(hya_multi_agent::supervisor::Supervisor::new());
    assert!(
        revive
            .endpoints()
            .iter()
            .any(|endpoint| endpoint.path == channels::REVIVE_PATH),
        "hya/multi-agent does not serve `{}`",
        channels::REVIVE_PATH
    );
    let send = hya_agent_channels::send::SendApiHandler::new(Arc::new(
        hya_agent_channels::AgentChannelsService::new(),
    ));
    for path in [multi::SEND_PATH, multi::SEND_PREPARE_PATH] {
        assert!(
            send.endpoints()
                .iter()
                .any(|endpoint| endpoint.path == path),
            "hya/agent-channels does not serve `{path}`"
        );
    }
    assert_eq!(channels::SEND_PREPARE_PATH, multi::SEND_PREPARE_PATH);
}

async fn transient(
    h: &Harness,
    bundle: &str,
    session: hya_proto::SessionId,
    key: &str,
) -> Option<Value> {
    h.built
        .host_runtime()
        .bundle_storage()
        .get_transient_state(bundle, session, key)
        .unwrap()
}

/// `/send` to an archived member revives it through `/members/revive`; the
/// revived member wakes on the mail, has its channel policy published, and
/// the lead's mail mark is published for the channels side.
#[tokio::test]
async fn send_to_an_archived_member_revives_it_through_the_supervisor() {
    let mut h = Harness::new().await;
    let (child, handle) = h.spawn(vec![Round::unfinished("first episode")]).await;
    h.idle(child, &handle).await;
    output(&h.tool("archive", json!({"target": handle})).await);
    h.archived(&handle).await;

    let marker = h
        .provider
        .script(vec![Round::unfinished("REVIVED_BY_SEND")]);
    let receipt = support::send(&h.engine, h.root, &handle, &marker)
        .await
        .expect("send to an archived direct child");
    // The mail is decided after the revival like any DM: both live members count.
    assert_eq!(receipt["recipients"], 2, "{receipt}");
    h.idle(child, &handle).await;

    let root = h.engine.read_projection(h.root).await.unwrap();
    let events = h.engine.replay(h.root).await.unwrap();
    let policy = transient(&h, "hya/agent-channels", child, "channel_policy").await;
    let mark = transient(&h, "hya/multi-agent", h.root, "mail_mark").await;
    let child_projection = h.engine.read_projection(child).await.unwrap();
    h.shutdown().await;

    let team = team(&root);
    assert!(team.roster.contains_key(&handle), "{team:?}");
    assert!(!team.archived.contains_key(&handle), "{team:?}");
    assert!(facts(&events).iter().any(|fact| matches!(
        fact,
        Fact::AgentRestarted(AgentRestarted { child: revived, .. }) if *revived == child
    )));
    assert!(child_projection.session.messages.iter().any(|m| {
        m.parts.iter().any(|part| {
            matches!(part, hya_proto::PartProjection::Text { text, .. } if text == "REVIVED_BY_SEND")
        })
    }));
    let policy = policy.expect("channel policy of the revived member");
    for bit in ["unit_leader", "unit_member", "dm_parent", "dm_child"] {
        assert!(policy[bit].is_u64(), "{policy}");
    }
    assert!(mark.expect("the lead's mail mark").is_u64());
}

/// `POST /members/revive` revives an archived member, committing the mail
/// that wakes it with the revival, and replies `{revived: true, sent}`; a
/// live member is not revived again and gets no mail from the call.
#[tokio::test]
async fn members_revive_replies_whether_it_revived() {
    let mut h = Harness::new().await;
    let (child, handle) = h.spawn(vec![Round::unfinished("first episode")]).await;
    h.idle(child, &handle).await;
    output(&h.tool("archive", json!({"target": handle})).await);
    h.archived(&handle).await;
    let channel = team(&h.engine.read_projection(h.root).await.unwrap())
        .dm_between("main", &handle)
        .expect("lead/member DM")
        .to_owned();

    let channels_created = |events: &[hya_proto::Envelope]| {
        events
            .iter()
            .filter(|envelope| {
                matches!(&envelope.event, hya_proto::Event::Extension { kind, .. }
                    if kind == "channel_created")
            })
            .count()
    };
    let created = channels_created(&h.engine.replay(h.root).await.unwrap());
    h.provider.script(vec![Round::unfinished("woken")]);
    let mail = json!({"to": handle, "kind": "message", "body": "wake up"});
    let body = json!({"handle": handle, "channel": channel, "mail": mail});
    let first = support::api(
        &h.engine,
        "hya/multi-agent",
        hya_engine::ApiMethod::Post,
        h.root,
        "/members/revive",
        body.clone(),
    )
    .await;
    let second = support::api(
        &h.engine,
        "hya/multi-agent",
        hya_engine::ApiMethod::Post,
        h.root,
        "/members/revive",
        body,
    )
    .await;
    h.idle(child, &handle).await;
    let root = h.engine.read_projection(h.root).await.unwrap();
    let events = h.engine.replay(h.root).await.unwrap();
    h.shutdown().await;
    assert_eq!(first.0, 200);
    assert_eq!(first.1["revived"], true, "{first:?}");
    assert_eq!(first.1["sent"]["recipients"], 2, "{first:?}");
    assert_eq!(second, (200, json!({"revived": false})));
    assert!(team(&root).roster.contains_key(&handle));
    let woken = events
        .iter()
        .filter(|envelope| {
            matches!(&envelope.event, hya_proto::Event::Extension { kind, payload, .. }
                if kind == "mail_sent" && payload["body"] == "wake up")
        })
        .count();
    assert_eq!(woken, 1, "one wake mail, from the revival");
    assert_eq!(
        channels_created(&events),
        created,
        "the revival's registration puts the member back in its channels"
    );
}

/// A user stop of the lead's turn holds a streaming member: it is listed
/// under `(hya/multi-agent, root, "user_stopped")`, stays on the roster, and
/// reports nothing, even when its sidecar dies after the stop. (Part 1 of the
/// core
/// `sidecar_death_after_user_cancel_keeps_episode_held_and_forced_end_keeps_diagnostic`,
/// with the real activation process killed.)
#[tokio::test]
async fn user_stop_holds_the_member_and_publishes_it_as_user_stopped() {
    let test = "user_stop_holds_the_member_and_publishes_it_as_user_stopped";
    if support::lifecycle::isolated_sidecar_config_in("contract", test) {
        return;
    }
    support::lifecycle::install_sidecar_bundle().await;
    let mut control = support::lifecycle::SidecarControl::new().await;
    let mut h = Harness::new().await;
    let gate = Arc::new(Gate::default());
    let (child, handle) = h
        .spawn_agent(
            "m4-sidecar-worker",
            vec![Round::text("user-cancelled stream").stream_gated(gate.clone())],
        )
        .await;
    control.started().await;
    gate.arrived().await;
    assert!(h.engine.stop_user_turn(h.root).await);
    control.die().await;
    let stopped = tokio::time::timeout(BOUND, async {
        loop {
            if let Some(handles) = transient(&h, "hya/multi-agent", h.root, "user_stopped").await
                && handles
                    .as_array()
                    .is_some_and(|handles| handles.iter().any(|known| known == &json!(handle)))
            {
                break handles;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stopped member was never published as user_stopped");
    gate.release();
    h.until(h.root, |p| {
        let team = team(p);
        team.archived.contains_key(&handle)
            || team
                .roster
                .get(&handle)
                .is_some_and(|entry| entry.status == hya_multi_agent::model::RosterStatus::Idle)
    })
    .await;
    let root = h.engine.read_projection(h.root).await.unwrap();
    let events = h.engine.replay(h.root).await.unwrap();
    h.shutdown().await;
    assert!(stopped.as_array().unwrap().contains(&json!(handle)));
    assert!(!team(&root).archived.contains_key(&handle));
    assert!(!facts(&events).iter().any(|fact| matches!(
        fact,
        Fact::SubagentReported(SubagentReported { child: reported, .. }) if *reported == child
    )));
}
