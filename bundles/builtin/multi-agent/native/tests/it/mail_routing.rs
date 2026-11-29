//! Who may mail whom in a two-level team, through `hya/agent-channels`
//! `POST /send`, the one send path.
//!
//! Moved from `crates/hya-engine/src/engine/mailbox/tests/send.rs`
//! (`mail_auth_non_member_rejected_by_engine_and_send_tool`,
//! `parent_sentinel_routes_direct_parent_dm_for_lazy_root_and_depth_two`,
//! `announce_and_group_posts_reach_direct_reports_and_reject_impersonation_or_leaf`,
//! `cross_unit_relay_through_common_ancestor_arrives`), where the team was
//! registered on the core supervisor and mail went through the engine's own
//! send implementation.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use hya_multi_agent::model::{ChannelKind, MailFact};
use hya_proto::SessionId;
use serde_json::json;

use crate::support::lifecycle::{Harness, Round, output};
use crate::support::{members, send, send_body, team};

/// Mail sent on the root's log (heartbeats and activity of the settling
/// members land there too, so whole-log lengths are not compared).
async fn mail_sent(h: &Harness) -> usize {
    h.engine
        .replay(h.root)
        .await
        .unwrap()
        .iter()
        .filter(|e| {
            MailFact::from_event(&e.event)
                .is_some_and(|(_, fact)| !matches!(fact, MailFact::Consumed { .. }))
        })
        .count()
}

struct Member {
    session: SessionId,
    handle: String,
}

/// `main` -> `lead_1` (-> `worker_1`, `worker_2`) and `lead_2` (->
/// `other_worker`), every member idle.
struct Org {
    h: Harness,
    lead_1: Member,
    lead_2: Member,
    worker_1: Member,
    worker_2: Member,
    other_worker: Member,
}

async fn org() -> Org {
    let h = Harness::new().await;
    let idle = |h: &Harness| h.provider.script(vec![Round::unfinished("idle")]);
    let (w1, w2, ow) = (idle(&h), idle(&h), idle(&h));
    let lead_1 = h.provider.script(vec![
        Round::tool(
            "task",
            json!({"tasks": [
                {"description": "w1", "prompt": w1, "model": "fake"},
                {"description": "w2", "prompt": w2, "model": "fake"},
            ]}),
        ),
        Round::unfinished("lead 1 idle"),
    ]);
    let lead_2 = h.provider.script(vec![
        Round::tool(
            "task",
            json!({"description": "ow", "prompt": ow, "model": "fake"}),
        ),
        Round::unfinished("lead 2 idle"),
    ]);
    output(
        &h.tool(
            "task",
            json!({"tasks": [
                {"description": "lead 1", "prompt": lead_1, "model": "fake"},
                {"description": "lead 2", "prompt": lead_2, "model": "fake"},
            ]}),
        )
        .await,
    );
    let root = h.root;
    h.until(root, |p| {
        team(p)
            .roster
            .values()
            .filter(|r| r.session != root)
            .count()
            == 5
    })
    .await;
    let state = team(&h.engine.read_projection(root).await.unwrap());
    let member = |session: SessionId| Member {
        session,
        handle: state
            .roster
            .values()
            .find(|entry| entry.session == session)
            .unwrap()
            .handle
            .clone(),
    };
    let children = |rows: Vec<hya_multi_agent::model::MemberProjection>| -> Vec<SessionId> {
        rows.into_iter().map(|row| row.child.unwrap()).collect()
    };
    let leads = children(members(&h.engine.read_projection(root).await.unwrap()));
    let workers = children(members(&h.engine.read_projection(leads[0]).await.unwrap()));
    let others = children(members(&h.engine.read_projection(leads[1]).await.unwrap()));
    let org = Org {
        lead_1: member(leads[0]),
        lead_2: member(leads[1]),
        worker_1: member(workers[0]),
        worker_2: member(workers[1]),
        other_worker: member(others[0]),
        h,
    };
    for m in [
        &org.lead_1,
        &org.lead_2,
        &org.worker_1,
        &org.worker_2,
        &org.other_worker,
    ] {
        org.h.idle(m.session, &m.handle).await;
    }
    org
}

/// Mail with `body` delivered to `handle`.
async fn received(h: &Harness, handle: &str, body: &str) -> bool {
    team(&h.engine.read_projection(h.root).await.unwrap())
        .inboxes
        .get(handle)
        .is_some_and(|inbox| inbox.mail.iter().any(|mail| mail.body == body))
}

/// A member may not post on a DM it is not part of; the refusal names the
/// sender and the channel and writes nothing.
#[tokio::test]
async fn a_member_cannot_post_on_a_dm_it_is_not_part_of() {
    let mut o = org().await;
    let state = team(&o.h.engine.read_projection(o.h.root).await.unwrap());
    let dm = state
        .channels
        .iter()
        .find(|(_, c)| {
            c.kind == ChannelKind::Dm
                && c.members.contains("main")
                && c.members.contains(&o.lead_1.handle)
        })
        .unwrap()
        .0
        .clone();
    let before = mail_sent(&o.h).await;
    let refused = send(
        &o.h.engine,
        o.lead_2.session,
        &format!("#{dm}"),
        "intrusion",
    )
    .await
    .expect_err("a non-member post must be refused");
    let after = mail_sent(&o.h).await;
    o.h.shutdown().await;
    assert!(
        refused.contains(&o.lead_2.handle) && refused.contains(&dm),
        "{refused}"
    );
    assert_eq!(after, before);
}

/// `^` (and `^parent`) addresses the sender's direct parent over their DM.
#[tokio::test]
async fn the_parent_sentinel_reaches_the_direct_parent() {
    let mut o = org().await;
    let reply = send(
        &o.h.engine,
        o.lead_1.session,
        "^parent",
        "report from field",
    )
    .await
    .unwrap();
    assert!(
        reply["to"]["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("DM-")),
        "{reply}"
    );
    send(&o.h.engine, o.worker_1.session, "^", "status up")
        .await
        .unwrap();
    let main_got = received(&o.h, "main", "report from field").await;
    let lead_got = received(&o.h, &o.lead_1.handle, "status up").await;
    let main_got_worker = received(&o.h, "main", "status up").await;
    o.h.shutdown().await;
    assert!(main_got && lead_got && !main_got_worker);
}

/// A unit's group reaches its direct reports only: the root's post reaches
/// both leads and no worker, a lead's announcement on its own unit reaches
/// its workers only, and a lead may not announce on the root's group.
#[tokio::test]
async fn group_posts_reach_direct_reports_and_a_lead_cannot_announce_for_the_root() {
    let mut o = org().await;
    let state = team(&o.h.engine.read_projection(o.h.root).await.unwrap());
    let group = |unit: &str| {
        state
            .channels
            .iter()
            .find(|(_, c)| c.kind == ChannelKind::Group && c.unit.as_deref() == Some(unit))
            .unwrap()
            .0
            .clone()
    };
    let (root_group, lead_group) = (group("main"), group(&o.lead_1.handle));
    let before = mail_sent(&o.h).await;
    let refused = send_body(
        &o.h.engine,
        o.lead_1.session,
        json!({"to": format!("#{root_group}"), "kind": "announcement", "body": "impersonation"}),
    )
    .await
    .expect_err("a lead must not announce on the root's group");
    assert!(refused.contains(&o.lead_1.handle), "{refused}");
    assert_eq!(mail_sent(&o.h).await, before);

    send(
        &o.h.engine,
        o.h.root,
        &format!("#{root_group}"),
        "all hands",
    )
    .await
    .unwrap();
    send_body(
        &o.h.engine,
        o.lead_1.session,
        json!({"to": format!("#{lead_group}"), "kind": "announcement", "body": "unit relay"}),
    )
    .await
    .unwrap();
    let mut got = Vec::new();
    for (m, body) in [
        (&o.lead_1, "all hands"),
        (&o.lead_2, "all hands"),
        (&o.worker_1, "all hands"),
        (&o.worker_2, "all hands"),
        (&o.other_worker, "all hands"),
        (&o.worker_1, "unit relay"),
        (&o.worker_2, "unit relay"),
        (&o.other_worker, "unit relay"),
    ] {
        got.push(received(&o.h, &m.handle, body).await);
    }
    o.h.shutdown().await;
    assert_eq!(got, [true, true, false, false, false, true, true, false]);
}

/// Mail relayed hop by hop through the common ancestor arrives in the other
/// unit.
#[tokio::test]
async fn cross_unit_relay_through_the_common_ancestor_arrives() {
    let mut o = org().await;
    for (from, to) in [
        (o.worker_1.session, "^".to_owned()),
        (o.lead_1.session, "^".to_owned()),
        (o.h.root, o.lead_2.handle.clone()),
        (o.lead_2.session, o.other_worker.handle.clone()),
    ] {
        send(&o.h.engine, from, &to, "relayed payload")
            .await
            .unwrap();
    }
    let arrived = received(&o.h, &o.other_worker.handle, "relayed payload").await;
    o.h.shutdown().await;
    assert!(arrived);
}
