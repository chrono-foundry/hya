//! Behaviour the deleted core mailbox and channel-policy tests pinned, on
//! this bundle's own policy, `/send`, channel read and steer paths (CHR-43).

use hya_bundle::{BundleSource, SourceFile};
use hya_bundle_prepare::prepare_package;

use super::*;
use crate::send::{SendRequest, send};
use crate::service::AgentChannelsService as Service;
use crate::{ChannelParticipant, ChannelRetention, ChannelScope, ChannelTemplateKind};

fn mail(to: &str, body: &str) -> SendRequest {
    SendRequest {
        to: to.to_string(),
        kind: MailKind::Message,
        body: body.to_string(),
        user_steer: false,
        harness: false,
    }
}

/// A catalog of one bundle `identity` with agent `reviewer` and one
/// `channels/<id>.yaml` asset per `(id, template)`, the template's own `id`
/// being `id`.
fn restriction_catalog(identity: &str, templates: &[(&str, &str)]) -> BundleCatalog {
    let assets = templates
        .iter()
        .map(|(id, _)| format!("{{ id: {id}, path: channels/{id}.yaml }}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut files = vec![SourceFile::new(
        "bundle.yaml",
        format!(
            "schema_version: 2\nkind: Bundle\nidentity: {{ id: {identity}, version: 1.0.0, publisher: acme }}\nagents: [{{id: reviewer, role: subagent}}]\nassets: [{assets}]\n"
        ),
    )];
    files.extend(templates.iter().map(|(id, template)| {
        SourceFile::new(
            format!("channels/{id}.yaml"),
            format!("id: {id}\n{template}\n"),
        )
    }));
    let prepared = prepare_package(BundleSource::new("restriction", files)).unwrap();
    BundleCatalog::from_prepared(prepared.bundles()).unwrap()
}

/// The trusted first-party preset grants the defaults; an installed bundle
/// can only narrow them, for the agents or roles it names, and reusing the
/// preset's identity does not make its declaration trusted.
/// (`channel_policy_defaults_bundle_restrictions_and_trust_isolation`.)
#[test]
fn installed_channel_declarations_only_narrow_the_trusted_defaults() {
    let defaults =
        ChannelPolicy::from_bundle_catalog(&BundleCatalog::from_prepared(&[]).unwrap()).unwrap();
    assert!(defaults.allows_unit(
        ChannelCapability::Send,
        "anything",
        ChannelParticipantRole::UnitLeader
    ));
    assert!(defaults.allows_parent_dm(
        ChannelCapability::Report,
        "anything",
        ChannelParticipantRole::Child
    ));

    let restricted = ChannelPolicy::from_bundle_catalog(&restriction_catalog(
        "acme/restrict",
        &[
            ("unit", "kind: unit\nparticipants: [{kind: agent, agent: reviewer}]\ncapabilities: [send]\nscope: unit\nretention: team_session"),
            ("dm", "kind: parent_dm\nparticipants: [{kind: role, role: child}]\ncapabilities: []\nscope: vertical\nretention: team_session"),
        ],
    ))
    .unwrap();
    assert!(restricted.allows_unit(
        ChannelCapability::Send,
        "reviewer",
        ChannelParticipantRole::DirectReports
    ));
    assert!(!restricted.allows_unit(
        ChannelCapability::Steer,
        "reviewer",
        ChannelParticipantRole::DirectReports
    ));
    assert!(restricted.allows_unit(
        ChannelCapability::Steer,
        "other",
        ChannelParticipantRole::DirectReports
    ));
    assert!(!restricted.allows_parent_dm(
        ChannelCapability::Report,
        "other",
        ChannelParticipantRole::Child
    ));
    assert!(restricted.allows_parent_dm(
        ChannelCapability::Report,
        "other",
        ChannelParticipantRole::Parent
    ));

    let spoofed = ChannelPolicy::from_bundle_catalog(&restriction_catalog(
        crate::policy::AGENT_CHANNELS_PRESET_ID,
        &[("dm", "kind: parent_dm\nparticipants: [{kind: role, role: child}]\ncapabilities: []\nscope: vertical\nretention: team_session")],
    ))
    .unwrap();
    assert!(!spoofed.allows_parent_dm(
        ChannelCapability::Report,
        "reviewer",
        ChannelParticipantRole::Child
    ));
}

/// A catalog bundle's templates get the checks preparation used to make:
/// participants and capabilities sorted, and an invalid template is refused.
/// A refused template closes its kind instead of being skipped (skipping
/// would widen what it narrows), and the policy still compiles, so turns are
/// still admitted.
#[test]
fn catalog_channel_templates_are_canonicalized_and_validated() {
    let catalog = restriction_catalog(
        "acme/ok",
        &[(
            "dm",
            "kind: parent_dm\nparticipants: [{kind: role, role: child}, {kind: role, role: parent}]\ncapabilities: [steer, send]\nscope: vertical\nretention: team_session",
        )],
    );
    let (templates, refused) = crate::template::bundle_templates(&catalog.bundles()[0]);
    assert!(refused.is_empty(), "{refused:?}");
    assert_eq!(templates.len(), 1);
    assert_eq!(
        templates[0].participants,
        [
            ChannelParticipant::Role {
                role: ChannelParticipantRole::Parent
            },
            ChannelParticipant::Role {
                role: ChannelParticipantRole::Child
            },
        ]
    );
    assert_eq!(
        templates[0].capabilities,
        [ChannelCapability::Send, ChannelCapability::Steer]
    );
    assert_eq!(templates[0].scope, ChannelScope::Vertical);
    assert_eq!(templates[0].retention, ChannelRetention::TeamSession);

    let unit = |rest: &str| {
        format!(
            "kind: unit\nparticipants: [{{kind: role, role: unit_leader}}]\nscope: unit\nretention: team_session\n{rest}"
        )
    };
    let unit_send = |policy: &ChannelPolicy| {
        policy.allows_unit(
            ChannelCapability::Send,
            "reviewer",
            ChannelParticipantRole::UnitLeader,
        )
    };
    let dm_report = |policy: &ChannelPolicy| {
        policy.allows_parent_dm(
            ChannelCapability::Report,
            "reviewer",
            ChannelParticipantRole::Child,
        )
    };
    // Neither the kind nor the template parses: both kinds close.
    for source in [
        unit("").replace("kind: unit", "kind: broadcast"),
        "not: [a, template".to_string(),
    ] {
        let policy = ChannelPolicy::from_bundle_catalog(&restriction_catalog(
            "acme/bad",
            &[("bad", source.as_str())],
        ))
        .unwrap();
        assert!(!unit_send(&policy) && !dm_report(&policy), "{source}");
    }
    for templates in [
        vec![("one", unit("")), ("two", unit(""))],
        vec![("bad", unit("").replace("unit_leader", "parent"))],
        vec![("bad", unit("").replace("scope: unit", "scope: vertical"))],
        vec![("bad", unit("").replace("team_session", "forever"))],
        vec![("bad", unit("capabilities: [send, send]"))],
        vec![("bad", unit("surprise: true"))],
        vec![(
            "bad",
            unit("").replace("[{kind: role, role: unit_leader}]", "[]"),
        )],
        vec![(
            "bad",
            unit("").replace(
                "{kind: role, role: unit_leader}",
                "{kind: agent, agent: missing}",
            ),
        )],
        vec![("Bad", unit(""))],
    ] {
        let templates: Vec<(&str, &str)> = templates
            .iter()
            .map(|(id, template)| (*id, template.as_str()))
            .collect();
        let catalog = restriction_catalog("acme/bad", &templates);
        let (valid, refused) = crate::template::bundle_templates(&catalog.bundles()[0]);
        assert!(valid.is_empty(), "{templates:?}");
        assert!(
            !refused.is_empty()
                && refused
                    .iter()
                    .all(|refused| refused.error.contains("acme/bad")
                        && refused.kind == Some(ChannelTemplateKind::Unit)),
            "{templates:?}: {refused:?}"
        );
        // Only the refused template's kind closes.
        let policy = ChannelPolicy::from_bundle_catalog(&catalog).unwrap();
        assert!(!unit_send(&policy) && dm_report(&policy), "{templates:?}");
    }

    // A template's id is its file name.
    let renamed = prepare_package(BundleSource::new(
        "renamed",
        vec![
            SourceFile::new(
                "bundle.yaml",
                "schema_version: 2\nkind: Bundle\nidentity: { id: acme/renamed, version: 1.0.0, publisher: acme }\nassets: [{ id: unit, path: channels/unit.yaml }]\n",
            ),
            SourceFile::new("channels/unit.yaml", format!("id: other\n{}", unit(""))),
        ],
    ))
    .unwrap();
    let (valid, refused) = crate::template::bundle_templates(&renamed.bundles()[0]);
    assert!(valid.is_empty());
    assert!(refused[0].error.contains("file name"), "{refused:?}");
}

/// The templates compiled in as this bundle's own are exactly the
/// `channels/*.yaml` assets its manifest declares.
#[test]
fn own_templates_are_the_manifests_channel_assets() {
    #[derive(serde::Deserialize)]
    struct Manifest {
        assets: Vec<Asset>,
    }
    #[derive(serde::Deserialize)]
    struct Asset {
        path: String,
    }
    let manifest: Manifest =
        serde_norway::from_str(include_str!("../../../../bundle.yaml")).unwrap();
    let mut declared: Vec<_> = manifest
        .assets
        .into_iter()
        .map(|asset| asset.path)
        .filter(|path| path.starts_with("channels/"))
        .collect();
    declared.sort();
    let mut own: Vec<_> = crate::template::OWN_TEMPLATES
        .iter()
        .map(|(path, _)| (*path).to_string())
        .collect();
    own.sort();
    assert_eq!(own, declared);
}

/// A long multibyte mail is previewed on a character boundary with its
/// channel; mail addressed to a handle shows the DM it went over; a harness
/// notice names no channel.
/// (`steer_notice_multibyte_channel_id_and_harness_notice`.)
#[tokio::test]
async fn steer_notices_cut_multibyte_mail_and_name_the_channel_but_not_for_harness_notices() {
    let (host, root, child, _group, dm) = setup_team();
    send(
        host.as_ref(),
        child,
        mail(&format!("#{dm}"), &"配置很长的中文邮件内容".repeat(120)),
    )
    .await
    .unwrap();
    let prepared = Service::prepare_unread_steer(host.as_ref(), root)
        .await
        .unwrap()
        .unwrap();
    let notice = prepared.notice.unwrap();
    assert!(
        notice.contains(&format!("[mail from main/scout-1 @{dm}] 配置很长"))
            && notice.contains('…'),
        "{notice}"
    );
    host.append_events(root, None, vec![prepared.ack])
        .await
        .unwrap();

    send(
        host.as_ref(),
        child,
        mail("main", "handle-addressed status update"),
    )
    .await
    .unwrap();
    let notice = Service::prepare_unread_steer(host.as_ref(), root)
        .await
        .unwrap()
        .unwrap()
        .notice
        .unwrap();
    assert!(
        notice.contains(&format!(
            "[mail from main/scout-1 @{dm}] handle-addressed status update"
        )) && !notice.contains("配置很长"),
        "{notice}"
    );

    send(
        host.as_ref(),
        root,
        SendRequest {
            harness: true,
            ..mail("main/scout-1", "notice from harness")
        },
    )
    .await
    .unwrap();
    let notice = Service::prepare_unread_steer(host.as_ref(), child)
        .await
        .unwrap()
        .unwrap()
        .notice
        .unwrap();
    assert!(
        notice.contains("[mail from harness] notice from harness") && !notice.contains("@DM-"),
        "{notice}"
    );
}

fn inbox_bodies(host: &MockHost, root: SessionId, handle: &str) -> Vec<String> {
    let team = team_projection(&host.fold(root)).unwrap();
    team.inboxes
        .get(handle)
        .into_iter()
        .flatten()
        .map(|index| team.mail[*index].body.clone())
        .collect()
}

/// Group mail reaches a resident member whose claim is released, while its
/// DM, by channel or by handle, is refused; a failed member gets no group
/// mail and its DM is refused.
/// (`mail_auth_group_vs_dm_with_released_claim_and_terminal_member`.)
#[tokio::test]
async fn group_mail_skips_terminal_members_and_dm_needs_a_live_claimed_member() {
    let (host, root, _child, group, dm) = setup_team();
    host.claims.lock().unwrap().clear();
    let receipt = send(host.as_ref(), root, mail(&format!("#{group}"), "all hands"))
        .await
        .unwrap();
    assert_eq!(receipt["recipients"], 2);
    assert_eq!(inbox_bodies(&host, root, "main/scout-1"), ["all hands"]);
    for to in [format!("#{dm}"), "scout-1".to_string()] {
        let refused = send(host.as_ref(), root, mail(&to, "private"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains(&format!("`main` on `{dm}`"))
                && refused.contains("no active actor claim"),
            "{to}: {refused}"
        );
    }

    let (host, root, _child, group, dm) = setup_team();
    host.push_extension(
        root,
        ExtensionEvent::AgentActivityChanged {
            session: root,
            handle: "main/scout-1".to_string(),
            status: crate::model::RosterStatus::Failed,
            current_task: None,
        },
    );
    let receipt = send(host.as_ref(), root, mail(&format!("#{group}"), "healthy"))
        .await
        .unwrap();
    assert_eq!(receipt["recipients"], 1);
    assert!(inbox_bodies(&host, root, "main/scout-1").is_empty());
    let refused = send(host.as_ref(), root, mail(&format!("#{dm}"), "private"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains(&format!("`main` on `{dm}`")) && refused.contains("stopped or terminal"),
        "{refused}"
    );
}

/// Mail to a channel or handle that does not exist, mail that skips a level
/// up or down, and mail from a session without a team handle are refused
/// without a write. (`mail_auth_rejects_missing_unknown_skip_level_and_unregistered_senders`.)
#[tokio::test]
async fn send_refuses_unknown_targets_skip_level_and_unregistered_senders() {
    let (host, root, child, _group, _dm) = setup_team();
    let worker = SessionId::new();
    host.register_session(worker, Some(child));
    host.set_policy(worker, allow_all_policy());
    host.set_active_claim(worker);
    host.push_extension(
        root,
        ExtensionEvent::AgentRegistered {
            session: root,
            agent_session: worker,
            handle: "w-1".to_string(),
            parent: Some("main/scout-1".to_string()),
            agent_type: AgentName::new("scout"),
            mode: SubagentMode::Resident,
        },
    );
    send(host.as_ref(), child, mail("main/scout-1/w-1", "unit work"))
        .await
        .unwrap();
    let before = host.events.lock().unwrap()[&root].len();

    for (from, to, sender, channel) in [
        (root, "#DM-missing1", "main", "DM-missing1"),
        (root, "missing-1", "main", "direct:missing-1"),
        (worker, "main", "main/scout-1/w-1", "direct:main"),
        (root, "main/scout-1/w-1", "main", "direct:main/scout-1/w-1"),
    ] {
        let refused = send(host.as_ref(), from, mail(to, "hi"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains(&format!(
                "mail authorization rejected for `{sender}` on `{channel}`"
            )),
            "{to}: {refused}"
        );
    }
    let stranger = SessionId::new();
    host.register_session(stranger, Some(root));
    let refused = send(host.as_ref(), stranger, mail("main", "hi"))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("no team handle"), "{refused}");

    assert_eq!(host.events.lock().unwrap()[&root].len(), before);
    let team = team_projection(&host.fold(root)).unwrap();
    assert!(!team.inboxes.contains_key("missing-1"));
}

/// Reading a channel acknowledges the reader's whole inbox, and tells the
/// supervisor whether the consumed mail held incoming work: the copy of
/// the reader's own outgoing mail is not.
/// (`cursor_cleanup_marks_only_incoming_work_for_wait_and_read`, read path.)
#[tokio::test]
async fn reading_a_channel_acknowledges_the_inbox_and_flags_only_incoming_mail() {
    let (host, root, child, _group, dm) = setup_team();
    host.marks.lock().unwrap().insert(root, 7);
    for (sender, to, incoming) in [(root, "scout-1", false), (child, "^parent", true)] {
        send(host.as_ref(), sender, mail(to, "work")).await.unwrap();
        Service::read_channel_history(host.as_ref(), None, root, &dm, Some(10))
            .await
            .unwrap();
        let team = team_projection(&host.fold(root)).unwrap();
        assert_eq!(
            team.roster["main"].resident_cursor,
            team.inboxes["main"].len() as u64
        );
        assert_eq!(
            host.notified.lock().unwrap().pop(),
            Some((root, 7, incoming))
        );
    }
}

/// An archived member has no steer notice; for a live one the
/// acknowledgement covers its inbox, and counts as incoming only when it
/// holds others' mail, even when the policy shows none of it.
/// (`steer_skips_archived_members_and_acks_incoming_only`.)
#[tokio::test]
async fn steer_skips_archived_members_and_flags_only_incoming_mail() {
    let (host, root, child, group, _dm) = setup_team();
    send(
        host.as_ref(),
        root,
        mail(&format!("#{group}"), "group mail before archive"),
    )
    .await
    .unwrap();
    host.push_extension(
        root,
        ExtensionEvent::AgentArchived {
            session: root,
            handle: "main/scout-1".to_string(),
            child,
        },
    );
    assert_eq!(
        Service::prepare_unread_steer(host.as_ref(), child)
            .await
            .unwrap(),
        None
    );

    let (host, root, child, _group, _dm) = setup_team();
    send(host.as_ref(), root, mail("scout-1", "outgoing directive"))
        .await
        .unwrap();
    for (session, handle, incoming) in [(root, "main", false), (child, "main/scout-1", true)] {
        host.set_policy(session, ChannelPolicySnapshot::default());
        let prepared = Service::prepare_unread_steer(host.as_ref(), session)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prepared.notice, None);
        assert_eq!(
            ExtensionEvent::from_event(&prepared.ack),
            Some(ExtensionEvent::MailConsumed {
                session: root,
                handle: handle.to_string(),
                through: 1,
            })
        );
        assert_eq!(prepared.consumed_incoming, incoming);
    }
}

/// A member archived between a send's decision and its commit moves the
/// root log: the stale decision never commits, and the send decides again,
/// revives the archived child and mails it once.
/// (`resident_stop_commits_before_stale_alias_send_rechecks_the_dm`.)
#[tokio::test]
async fn a_send_racing_an_archive_decides_again_and_revives_the_member() {
    let (host, root, child, _group, _dm) = setup_team();
    host.interleave.lock().unwrap().push((
        root,
        ExtensionEvent::AgentArchived {
            session: root,
            handle: "main/scout-1".to_string(),
            child,
        },
    ));
    send(host.as_ref(), root, mail("scout-1", "stale direct mail"))
        .await
        .unwrap();
    let calls = host.api_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, crate::contract::REVIVE_PATH);
    let log: Vec<_> = host.events.lock().unwrap()[&root]
        .iter()
        .filter_map(|env| ExtensionEvent::from_event(&env.event))
        .collect();
    let position = |pred: &dyn Fn(&ExtensionEvent) -> bool| log.iter().position(pred).unwrap();
    let archived = position(&|e| matches!(e, ExtensionEvent::AgentArchived { .. }));
    let restarted = position(&|e| matches!(e, ExtensionEvent::AgentRestarted { .. }));
    let sent: Vec<_> = log
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e, ExtensionEvent::MailSent { .. }))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(sent.len(), 1, "{log:?}");
    assert!(archived < restarted && restarted < sent[0], "{log:?}");
}
