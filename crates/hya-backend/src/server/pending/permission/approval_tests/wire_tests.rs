use futures::{Stream, StreamExt};
use hya_api::v2 as pb;
use pb::ApprovalScope::*;
use pb::PermissionGroupDecision::{Allow, DenyGroup, SplitIndividual};
use pb::interactions_client::InteractionsClient;
use pb::stream_event::Payload;
use std::pin::Pin;
use tonic::transport::Channel;

use super::*;

enum Client {
    Http(hya_api::sdk::Sdk),
    Grpc(InteractionsClient<Channel>),
}

impl Client {
    async fn members(
        &mut self,
        id: &str,
        page: pb::PageRequest,
    ) -> pb::ListInteractionMembersResponse {
        match self {
            Self::Http(sdk) => sdk.list_interaction_members(id, &page).await.unwrap(),
            Self::Grpc(grpc) => grpc
                .list_interaction_members(pb::ListInteractionMembersRequest {
                    request: id.into(),
                    page: Some(page),
                })
                .await
                .unwrap()
                .into_inner(),
        }
    }

    async fn respond(
        &mut self,
        interaction: &pb::Interaction,
        response: pb::respond_interaction_request::Response,
    ) -> bool {
        match self {
            Self::Http(sdk) => match response {
                pb::respond_interaction_request::Response::PermissionGroup(group) => sdk
                    .respond_permission_group(interaction, group)
                    .await
                    .unwrap(),
                response => sdk
                    .respond_interaction(&interaction.id, response)
                    .await
                    .unwrap(),
            },
            Self::Grpc(grpc) => {
                grpc.respond_interaction(pb::RespondInteractionRequest {
                    request: interaction.id.clone(),
                    response: Some(response),
                })
                .await
                .unwrap()
                .into_inner()
                .applied
            }
        }
    }

    async fn grants(&mut self, session: &str) -> Vec<pb::SessionGrant> {
        let page = pb::PageRequest {
            limit: 1,
            cursor: String::new(),
        };
        let response = match self {
            Self::Http(sdk) => sdk.list_session_grants(session, &page).await.unwrap(),
            Self::Grpc(grpc) => grpc
                .list_session_grants(pb::ListSessionGrantsRequest {
                    session: session.into(),
                    page: Some(page),
                })
                .await
                .unwrap()
                .into_inner(),
        };
        assert!(!response.page.unwrap().has_more);
        response.grants
    }

    async fn revoke(&mut self, session: &str, grant: &str) -> bool {
        match self {
            Self::Http(sdk) => sdk.revoke_session_grant(session, grant).await.unwrap(),
            Self::Grpc(grpc) => {
                grpc.revoke_session_grant(pb::RevokeSessionGrantRequest {
                    session: session.into(),
                    grant: grant.into(),
                })
                .await
                .unwrap()
                .into_inner()
                .revoked
            }
        }
    }
}

type Frames = Pin<Box<dyn Stream<Item = pb::StreamFrame> + Send>>;

async fn connect(
    app: crate::server::AppState,
    session: &str,
    grpc: bool,
) -> (
    Client,
    Frames,
    CancellationToken,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    let server = crate::server::build(app);
    let task = {
        let shutdown = stop.clone().cancelled_owned();
        tokio::spawn(async move { server.serve(listener, shutdown).await })
    };
    let (client, stream): (_, Frames) = if grpc {
        let channel = Channel::from_shared(url).unwrap().connect().await.unwrap();
        let stream = pb::events_client::EventsClient::new(channel.clone())
            .stream_session_events(pb::StreamSessionEventsRequest {
                session: session.into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner();
        (
            Client::Grpc(InteractionsClient::new(channel)),
            Box::pin(stream.map(Result::unwrap)),
        )
    } else {
        let sdk = hya_api::sdk::Sdk::new(url, "");
        let stream = sdk.stream_session(session, 0).await.unwrap();
        (Client::Http(sdk), Box::pin(stream.map(Result::unwrap)))
    };
    (client, stream, stop, task)
}

async fn next_notice(stream: &mut Frames) -> Payload {
    loop {
        let frame = stream.next().await.unwrap().frame.unwrap();
        match frame {
            pb::stream_frame::Frame::Event(event) => {
                if let notice @ (Payload::PermissionRequested(_)
                | Payload::InteractionResolved(_)
                | Payload::SessionGrantChanged(_)) = event.payload.unwrap()
                {
                    assert_eq!(event.seq, 0);
                    return notice;
                }
            }
            pb::stream_frame::Frame::Resync(_) => panic!("lost live notices"),
        }
    }
}

async fn interaction_notice(stream: &mut Frames) -> Payload {
    loop {
        let notice = next_notice(stream).await;
        if !matches!(&notice, Payload::SessionGrantChanged(_)) {
            return notice;
        }
    }
}

async fn ask(stream: &mut Frames) -> pb::Interaction {
    let Payload::PermissionRequested(asked) = interaction_notice(stream).await else {
        panic!("expected permission request");
    };
    let interaction = asked.interaction.unwrap();
    assert_eq!(interaction.id, asked.request);
    interaction
}

async fn resolution(stream: &mut Frames, id: &str) {
    let Payload::InteractionResolved(resolved) = interaction_notice(stream).await else {
        panic!("expected interaction resolution");
    };
    assert_eq!(resolved.request, id);
}

fn group_reply(
    decision: pb::PermissionGroupDecision,
    scope: pb::ApprovalScope,
    budget: Option<u32>,
) -> pb::respond_interaction_request::Response {
    pb::respond_interaction_request::Response::PermissionGroup(pb::PermissionGroupResponse {
        decision: decision as i32,
        scope: scope as i32,
        budget,
    })
}

async fn wire_case(
    grpc: bool,
    decision: pb::PermissionGroupDecision,
    scope: pb::ApprovalScope,
    budget: Option<u32>,
) {
    let commands = vec!["park sample 0".into(), "park sample 1".into()];
    let (app, engine, agent, session) = fixture(commands, PermissionModel::Default, None).await;
    let session_text = session.to_string();
    let (mut client, mut stream, stop, task) = connect(app, &session_text, grpc).await;
    let mut created = None;
    let mut changes = std::collections::VecDeque::new();
    let observe_lifecycle = scope == Session || matches!(scope, Step | Turn) && budget.is_none();
    let drive = async {
        let interaction = ask(&mut stream).await;
        let group = interaction.group.as_ref().unwrap();
        assert_eq!(group.group_pattern, "park sample *");
        assert_eq!(group.effect_class, "process_exec");
        assert_eq!(group.member_count, 2);
        assert_eq!(
            group.available_scopes,
            [Call, Step, Turn, Session, Always].map(|s| s as i32)
        );
        let first = client
            .members(
                &interaction.id,
                pb::PageRequest {
                    limit: 1,
                    cursor: String::new(),
                },
            )
            .await;
        let page = first.page.unwrap();
        assert!(page.has_more);
        let second = client
            .members(
                &interaction.id,
                pb::PageRequest {
                    limit: 1,
                    cursor: page.next_cursor,
                },
            )
            .await;
        assert!(!second.page.unwrap().has_more);
        let members: Vec<_> = first.members.into_iter().chain(second.members).collect();
        assert_eq!(members, group.sample_members);
        assert_ne!(members[0].call_id, members[1].call_id);
        assert!(
            client
                .respond(&interaction, group_reply(decision, scope, budget))
                .await
        );
        if observe_lifecycle {
            let mut resolved = false;
            while !resolved || created.is_none() {
                match next_notice(&mut stream).await {
                    Payload::InteractionResolved(event) => {
                        assert_eq!(event.request, interaction.id);
                        resolved = true;
                    }
                    Payload::SessionGrantChanged(event) => {
                        let grant = event.grant.unwrap();
                        assert_eq!(grant.session, session_text);
                        assert_eq!(grant.pattern, group.group_pattern);
                        assert_eq!(grant.scope, scope as i32);
                        if event.change == pb::SessionGrantChange::Created as i32 {
                            assert_eq!(grant.remaining_budget, budget);
                            created = Some(grant.id);
                        } else {
                            changes.push_back((event.change, grant));
                        }
                    }
                    other => panic!("unexpected event {other:?}"),
                }
            }
        } else {
            resolution(&mut stream, &interaction.id).await;
        }
        if decision == SplitIndividual {
            let first = ask(&mut stream).await;
            let second = ask(&mut stream).await;
            assert_ne!(first.id, second.id);
            for (prompt, member) in [first, second].into_iter().zip(&members) {
                assert_ne!(prompt.id, interaction.id);
                assert!(prompt.group.is_none());
                assert_eq!(
                    serde_json::to_value(&prompt.payload).unwrap()["callId"],
                    member.call_id
                );
                if let Client::Http(sdk) = &client {
                    assert!(
                        matches!(sdk.respond_permission_group(&prompt, pb::PermissionGroupResponse::default()).await,
                        Err(hya_api::sdk::SdkError::Api { code, .. }) if code == "failed_precondition")
                    );
                }
                assert!(
                    client
                        .respond(
                            &prompt,
                            pb::respond_interaction_request::Response::Permission(
                                pb::PermissionResponse {
                                    allowed: true,
                                    persist: false
                                },
                            )
                        )
                        .await
                );
                resolution(&mut stream, &prompt.id).await;
            }
        } else if scope == Step && budget == Some(1) {
            let next = ask(&mut stream).await;
            assert_ne!(next.id, interaction.id);
            assert_eq!(next.group.as_ref().unwrap().member_count, 1);
            assert!(client.respond(&next, group_reply(Allow, Call, None)).await);
            resolution(&mut stream, &next.id).await;
        } else if scope == Call {
            let next = ask(&mut stream).await;
            assert_ne!(next.id, interaction.id);
            let next_group = next.group.as_ref().unwrap();
            assert_eq!(next_group.group_key, group.group_key);
            assert_eq!(next_group.sample_members, members[1..]);
            assert!(
                client
                    .respond(&next, group_reply(Allow, Call, budget))
                    .await
            );
            resolution(&mut stream, &next.id).await;
        }
    };
    let (result, ()) = tokio::join!(
        engine.run_turn(session, &agent, CancellationToken::new()),
        drive
    );
    result.unwrap();
    let (successes, errors) = outcomes(&engine, session).await;
    assert_eq!(
        (successes, errors.len()),
        if decision == DenyGroup {
            (0, 2)
        } else {
            (2, 0)
        }
    );
    if let Some(id) = created {
        let mut grant_change = async || {
            if let Some(change) = changes.pop_front() {
                return change;
            }
            let Payload::SessionGrantChanged(event) = next_notice(&mut stream).await else {
                panic!("expected grant change");
            };
            (event.change, event.grant.unwrap())
        };
        if let Some(budget) = budget {
            for remaining in (budget - 2..budget).rev() {
                let (change, grant) = grant_change().await;
                let expected = if remaining == 0 {
                    pb::SessionGrantChange::Exhausted
                } else {
                    pb::SessionGrantChange::Updated
                };
                assert_eq!(change, expected as i32);
                assert_eq!(grant.id, id);
                assert_eq!(grant.remaining_budget, Some(remaining));
            }
        }
        if scope == Session && budget == Some(3) {
            let grants = client.grants(&session_text).await;
            assert_eq!(grants.len(), 1);
            assert_eq!(grants[0].id, id);
            assert_eq!(grants[0].remaining_budget, Some(1));
            assert!(!client.revoke(&SessionId::new().to_string(), &id).await);
            assert!(client.revoke(&session_text, &id).await);
            let (change, grant) = grant_change().await;
            assert_eq!(change, pb::SessionGrantChange::Revoked as i32);
            assert_eq!(grant, grants[0]);
        } else if scope != Session {
            let (change, grant) = grant_change().await;
            assert_eq!(change, pb::SessionGrantChange::Revoked as i32);
            assert_eq!(grant.id, id);
            assert_eq!(grant.scope, scope as i32);
        }
        assert!(client.grants(&session_text).await.is_empty());
        assert!(!client.revoke(&session_text, &id).await);
    }
    drop(stream);
    stop.cancel();
    task.await.unwrap();
}

async fn all_group_decisions(grpc: bool) {
    for (decision, scope, budget) in [
        (Allow, Call, Some(1)),
        (Allow, Step, Some(1)),
        (Allow, Step, Some(2)),
        (Allow, Step, None),
        (Allow, Turn, Some(2)),
        (Allow, Turn, None),
        (Allow, Session, Some(2)),
        (Allow, Session, Some(3)),
        (Allow, Always, None),
        (DenyGroup, Unspecified, None),
        (SplitIndividual, Unspecified, None),
    ] {
        tokio::time::timeout(
            Duration::from_secs(10),
            wire_case(grpc, decision, scope, budget),
        )
        .await
        .unwrap_or_else(|_| panic!("timed out for {decision:?} {scope:?} {budget:?}"));
    }
}

#[tokio::test]
async fn grouped_approvals_round_trip_over_http_and_sse() {
    all_group_decisions(false).await;
}

#[tokio::test]
async fn grouped_approvals_round_trip_over_grpc() {
    all_group_decisions(true).await;
}

#[tokio::test]
async fn pages_2560_pending_members_across_exactly_three_groups() {
    let commands = (0..2560)
        .map(|i| format!("park batch{} {i}", i % 3))
        .collect();
    let (app, engine, agent, session) = fixture(commands, PermissionModel::Default, None).await;
    let mut pending = app.server_state().permission_requests.subscribe();
    let (mut client, stream, stop, task) = connect(app, &session.to_string(), false).await;
    // Observe the pending channel so unrelated durable transcript traffic cannot
    // obscure the exact live prompt count.
    drop(stream);
    let cancel = CancellationToken::new();
    let drive = async {
        let mut ids = HashSet::new();
        for group in 0..3 {
            let view = next_ask(&mut pending).await;
            let summary = view.group.unwrap();
            let key = format!("park batch{group} *");
            assert_eq!(summary.group_pattern, key);
            assert_eq!(summary.sample_members.len(), 3);
            let mut cursor = String::new();
            let mut index = group;
            let mut count = 0;
            loop {
                let response = client
                    .members(&view.id, pb::PageRequest { limit: 137, cursor })
                    .await;
                for member in response.members {
                    assert!(ids.insert(member.call_id));
                    assert_eq!(member.resource, format!("park batch{group} {index}"));
                    let input = serde_json::to_value(member.input).unwrap();
                    assert_eq!(input["command"], member.resource);
                    index += 3;
                    count += 1;
                }
                let page = response.page.unwrap();
                if !page.has_more {
                    break;
                }
                cursor = page.next_cursor;
            }
            assert_eq!(count, summary.member_count);
            assert_eq!(count as usize, (group..2560).step_by(3).count());
        }
        assert_eq!(ids.len(), 2560);
        assert!(matches!(
            pending.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        cancel.cancel();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(45), async {
        tokio::join!(engine.run_turn(session, &agent, cancel.clone()), drive)
    })
    .await
    .unwrap();
    result.unwrap();
    stop.cancel();
    task.await.unwrap();
}

fn legacy_allow() -> pb::respond_interaction_request::Response {
    pb::respond_interaction_request::Response::Permission(pb::PermissionResponse {
        allowed: true,
        persist: false,
    })
}

fn payload(interaction: &pb::Interaction) -> Value {
    serde_json::to_value(&interaction.payload).unwrap()
}

#[tokio::test]
async fn legacy_client_rotates_wire_ids_and_completes_grouped_turn() {
    for grpc in [false, true] {
        tokio::time::timeout(Duration::from_secs(10), async {
            let commands = (0..3).map(|i| format!("park sample {i}")).collect();
            let (app, engine, agent, session) =
                fixture(commands, PermissionModel::Default, None).await;
            let (mut client, mut stream, stop, task) =
                connect(app, &session.to_string(), grpc).await;
            let drive = async {
                let mut ids = HashSet::new();
                let mut calls = HashSet::new();
                for index in 0..3 {
                    let prompt = ask(&mut stream).await;
                    assert!(ids.insert(prompt.id.clone()));
                    let data = payload(&prompt);
                    let command = format!("park sample {index}");
                    assert_eq!(data["action"], "bash");
                    assert_eq!(data["resource"], command);
                    assert_eq!(data["input"]["command"], command);
                    assert_eq!(data["tool"], "probe");
                    assert!(!data["messageId"].as_str().unwrap().is_empty());
                    assert!(calls.insert(data["callId"].as_str().unwrap().to_owned()));
                    assert!(client.respond(&prompt, legacy_allow()).await);
                    resolution(&mut stream, &prompt.id).await;
                }
            };
            let (result, ()) = tokio::join!(
                engine.run_turn(session, &agent, CancellationToken::new()),
                drive
            );
            result.unwrap();
            assert_eq!(outcomes(&engine, session).await, (3, Vec::new()));
            drop(stream);
            stop.cancel();
            task.await.unwrap();
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn reparks_keep_advertised_membership_for_deny_and_split() {
    for grpc in [false, true] {
        for decision in [DenyGroup, SplitIndividual] {
            tokio::time::timeout(Duration::from_secs(10), async {
                let commands = (0..3).map(|i| format!("park sample {i}")).collect();
                let (app, engine, agent, session) =
                    fixture(commands, PermissionModel::Default, None).await;
                let (mut client, mut stream, stop, task) =
                    connect(app, &session.to_string(), grpc).await;
                let drive = async {
                    let initial = ask(&mut stream).await;
                    assert_eq!(initial.group.as_ref().unwrap().member_count, 3);
                    assert!(
                        client
                            .respond(&initial, group_reply(Allow, Step, Some(1)))
                            .await
                    );
                    resolution(&mut stream, &initial.id).await;

                    // Wait for both reparks before acting on the earlier offer.
                    let first = ask(&mut stream).await;
                    let second = ask(&mut stream).await;
                    assert_ne!(first.id, second.id);
                    let mut remaining = HashSet::new();
                    for prompt in [first, second] {
                        let summary = prompt.group.as_ref().unwrap();
                        let page = client.members(&prompt.id, pb::PageRequest::default()).await;
                        assert_eq!(summary.member_count, 1);
                        assert_eq!(page.members, summary.sample_members);
                        let call = page.members[0].call_id.as_str();
                        assert!(remaining.insert(call.to_owned()));
                        assert!(
                            client
                                .respond(&prompt, group_reply(decision, Unspecified, None))
                                .await
                        );
                        resolution(&mut stream, &prompt.id).await;
                        if decision == SplitIndividual {
                            let individual = ask(&mut stream).await;
                            assert!(individual.group.is_none());
                            assert_ne!(individual.id, prompt.id);
                            assert_eq!(payload(&individual)["callId"], call);
                            assert!(client.respond(&individual, legacy_allow()).await);
                            resolution(&mut stream, &individual.id).await;
                        }
                    }
                    remaining
                };
                let (result, remaining) = tokio::join!(
                    engine.run_turn(session, &agent, CancellationToken::new()),
                    drive
                );
                result.unwrap();
                let (allowed, errors) = outcomes(&engine, session).await;
                assert_eq!(
                    (allowed, errors.len()),
                    if decision == DenyGroup {
                        (1, 2)
                    } else {
                        (3, 0)
                    }
                );
                if decision == DenyGroup {
                    let denied: HashSet<_> = engine
                        .store()
                        .replay(session)
                        .await
                        .unwrap()
                        .into_iter()
                        .filter_map(|entry| match entry.event {
                            Event::ToolError { call, .. } => Some(call.to_string()),
                            _ => None,
                        })
                        .collect();
                    assert_eq!(denied, remaining);
                }
                drop(stream);
                stop.cancel();
                task.await.unwrap();
            })
            .await
            .unwrap_or_else(|_| panic!("repark timeout for grpc={grpc}, {decision:?}"));
        }
    }
}

#[tokio::test]
async fn external_directory_prompts_and_scoped_grants_distinguish_reads_from_writes() {
    let outside = "/hya-review-outside";
    let (plane, asks) = PermissionPlane::new(PermissionRules::default());
    let plane = plane.with_policy(
        PermissionPolicy::compile(PermissionRuleSpec {
            allow: vec![format!("Read({outside}/*)"), format!("Edit({outside}/*)")],
            ..Default::default()
        })
        .unwrap(),
    );
    let mixed = vec![
        call("read", json!({"path": format!("{outside}/source")})),
        call("edit", json!({"path": format!("{outside}/target")})),
    ];
    let rounds = vec![
        mixed,
        vec![call("edit", json!({"path": format!("{outside}/later")}))],
        vec![FakeStep::Text("done".into())],
    ];
    let (app, engine, agent, session) = approval_fixture(rounds, plane, asks, None).await;
    let (mut client, mut stream, stop, task) = connect(app, &session.to_string(), false).await;
    let drive = async {
        let read = ask(&mut stream).await;
        let write = ask(&mut stream).await;
        let read_group = read.group.as_ref().unwrap();
        let write_group = write.group.as_ref().unwrap();
        assert_eq!(read_group.group_pattern, outside);
        assert_eq!(write_group.group_pattern, outside);
        assert_ne!(read_group.group_key, write_group.group_key);
        assert_eq!(
            (read_group.effect_class.as_str(), read_group.member_count),
            ("read_only", 1)
        );
        assert_eq!(
            (write_group.effect_class.as_str(), write_group.member_count),
            ("workspace_write", 1)
        );
        assert_eq!(read_group.sample_members[0].tool, "read");
        assert_eq!(write_group.sample_members[0].tool, "edit");
        assert!(!read_group.available_scopes.contains(&(Always as i32)));
        assert!(write_group.available_scopes.contains(&(Always as i32)));
        assert_eq!(payload(&read)["always"], json!([]));

        let Client::Http(sdk) = &client else {
            unreachable!()
        };
        assert!(matches!(
            sdk.respond_permission_group(&read, pb::PermissionGroupResponse {
                decision: Allow as i32,
                scope: Always as i32,
                budget: None,
            }).await,
            Err(hya_api::sdk::SdkError::Api { code, .. }) if code == "invalid_argument"
        ));
        assert!(matches!(
            sdk.respond_interaction(&read.id, pb::respond_interaction_request::Response::Permission(
                pb::PermissionResponse { allowed: true, persist: true },
            )).await,
            Err(hya_api::sdk::SdkError::Api { code, .. }) if code == "invalid_argument"
        ));

        assert!(client.respond(&read, group_reply(Allow, Turn, None)).await);
        resolution(&mut stream, &read.id).await;
        assert!(
            client
                .respond(&write, group_reply(DenyGroup, Unspecified, None))
                .await
        );
        resolution(&mut stream, &write.id).await;
        let later_write = ask(&mut stream).await;
        assert_eq!(
            later_write.group.as_ref().unwrap().group_key,
            write_group.group_key
        );
        assert!(client.respond(&later_write, legacy_allow()).await);
        resolution(&mut stream, &later_write.id).await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            drive
        )
    })
    .await
    .unwrap();
    result.unwrap();
    let (allowed, errors) = outcomes(&engine, session).await;
    assert_eq!((allowed, errors.len()), (2, 1));
    drop(stream);
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn malformed_group_requests_match_http_and_grpc() {
    let (app, engine, agent, session) =
        fixture(vec!["park sample 0".into()], PermissionModel::Default, None).await;
    let session_text = session.to_string();
    let http = crate::server::router(app.clone());
    let (Client::Grpc(mut grpc), mut stream, stop, task) = connect(app, &session_text, true).await
    else {
        unreachable!();
    };
    let drive = async {
        let prompt = ask(&mut stream).await;
        let response = pb::PermissionGroupResponse {
            decision: Allow as i32,
            scope: 99,
            budget: None,
        };
        let id = &prompt.id;
        let invalid_page = Some(pb::PageRequest {
            cursor: "0".into(),
            limit: 1,
        });
        for (request, status) in [
            (
                Request::post(format!("/v2/interactions/{id}/respond"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"permissionGroup":{"decision":"PERMISSION_GROUP_DECISION_ALLOW","scope":99}}"#))
                    .unwrap(),
                grpc.respond_interaction(pb::RespondInteractionRequest {
                    request: id.clone(),
                    response: Some(pb::respond_interaction_request::Response::PermissionGroup(response)),
                }).await.unwrap_err(),
            ),
            (
                Request::get(format!("/v2/interactions/{id}/members?page.cursor=0&page.limit=1"))
                    .body(Body::empty()).unwrap(),
                grpc.list_interaction_members(pb::ListInteractionMembersRequest {
                    request: id.clone(), page: invalid_page.clone(),
                }).await.unwrap_err(),
            ),
            (
                Request::get(format!("/v2/permissions/grants?session={session_text}&page.cursor=0&page.limit=1"))
                    .body(Body::empty()).unwrap(),
                grpc.list_session_grants(pb::ListSessionGrantsRequest {
                    session: session_text.clone(), page: invalid_page,
                }).await.unwrap_err(),
            ),
        ] {
            assert_eq!(status.code(), tonic::Code::InvalidArgument);
            let http_response = http.clone().oneshot(request).await.unwrap();
            assert_eq!(http_response.status(), axum::http::StatusCode::BAD_REQUEST);
        }
        assert!(Client::Grpc(grpc).respond(&prompt, legacy_allow()).await);
        resolution(&mut stream, &prompt.id).await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            drive
        )
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(outcomes(&engine, session).await, (1, Vec::new()));
    drop(stream);
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn wire_revocation_reprompts_before_next_matching_dispatch() {
    for grpc in [false, true] {
        tokio::time::timeout(Duration::from_secs(10), async {
            let barrier = Arc::new(Notify::new());
            let (plane, asks) = PermissionPlane::new(PermissionRules::default());
            let plane = plane.with_policy(
                PermissionPolicy::compile(PermissionRuleSpec {
                    allow: vec!["Bash(ready *)".into()],
                    ..Default::default()
                })
                .unwrap(),
            );
            let probe = |command| call("probe", json!({"command": command}));
            let rounds = vec![
                vec![probe("park sample 0")],
                vec![
                    probe("ready barrier"),
                    probe("park sample 1"),
                    probe("park other 2"),
                ],
            ];
            let (app, engine, agent, session) =
                approval_fixture(rounds, plane, asks, Some(barrier.clone())).await;
            let session_text = session.to_string();
            let (mut client, mut stream, stop, task) = connect(app, &session_text, grpc).await;
            let drive = async {
                let first = ask(&mut stream).await;
                assert!(
                    client
                        .respond(&first, group_reply(Allow, Session, Some(2)))
                        .await
                );
                let mut grant_id = None;
                let mut finished_prompt = false;
                let mut barrier_message = None;
                let mut queued_call = None;
                let mut partition_notice = None;
                while grant_id.is_none()
                    || !finished_prompt
                    || barrier_message.is_none()
                    || queued_call.is_none()
                    || partition_notice.is_none()
                {
                    let Some(pb::stream_frame::Frame::Event(event)) =
                        stream.next().await.unwrap().frame
                    else {
                        panic!("lost live frames");
                    };
                    match event.payload.unwrap() {
                        Payload::SessionGrantChanged(change)
                            if change.change == pb::SessionGrantChange::Created as i32 =>
                        {
                            grant_id = Some(change.grant.unwrap().id);
                        }
                        Payload::InteractionResolved(resolved) => {
                            assert_eq!(resolved.request, first.id);
                            finished_prompt = true;
                        }
                        Payload::ToolStateChanged(tool) if !tool.input_json.is_empty() => {
                            let input: Value = serde_json::from_str(&tool.input_json).unwrap();
                            match input["command"].as_str() {
                                Some("ready barrier") => barrier_message = Some(tool.message),
                                Some("park sample 1") => {
                                    queued_call = Some((tool.call_id, tool.message))
                                }
                                _ => {}
                            }
                        }
                        Payload::PermissionRequested(prompt) => {
                            let prompt = prompt.interaction.unwrap();
                            assert_eq!(payload(&prompt)["input"]["command"], "park other 2");
                            partition_notice = Some(prompt);
                        }
                        _ => {}
                    }
                }
                // The unrelated ask is published after partitioning the step.
                // Its message also owns the blocking tool and the ready call.
                let marker = partition_notice.unwrap();
                let (queued_id, queued_message) = queued_call.unwrap();
                assert_eq!(queued_message, barrier_message.unwrap());
                assert_eq!(payload(&marker)["messageId"], queued_message);
                let id = grant_id.unwrap();
                let live = client.grants(&session_text).await;
                assert_eq!(live.len(), 1);
                assert_eq!(live[0].id, id);
                assert_eq!(live[0].remaining_budget, Some(1));
                assert!(client.revoke(&session_text, &id).await);
                loop {
                    let Payload::SessionGrantChanged(change) = next_notice(&mut stream).await
                    else {
                        panic!("expected in-flight grant change");
                    };
                    assert_eq!(change.grant.unwrap().id, id);
                    if change.change == pb::SessionGrantChange::Revoked as i32 {
                        break;
                    }
                    assert_eq!(change.change, pb::SessionGrantChange::Updated as i32);
                }

                barrier.notify_one();
                let next = ask(&mut stream).await;
                assert_eq!(payload(&next)["input"]["command"], "park sample 1");
                assert_eq!(payload(&next)["callId"], queued_id);
                assert_eq!(payload(&next)["messageId"], queued_message);
                assert_eq!(
                    first.group.unwrap().group_key,
                    next.group.as_ref().unwrap().group_key
                );
                assert!(client.respond(&next, legacy_allow()).await);
                resolution(&mut stream, &next.id).await;
                assert!(client.respond(&marker, legacy_allow()).await);
                resolution(&mut stream, &marker.id).await;
            };
            let (result, ()) = tokio::join!(
                engine.run_turn(session, &agent, CancellationToken::new()),
                drive
            );
            result.unwrap();
            assert_eq!(outcomes(&engine, session).await, (4, Vec::new()));
            drop(stream);
            stop.cancel();
            task.await.unwrap();
        })
        .await
        .unwrap_or_else(|_| panic!("revocation timeout for grpc={grpc}"));
    }
}

#[tokio::test]
async fn thirty_four_same_key_calls_can_repark_under_one_cap_slot() {
    let commands = (0..34).map(|i| format!("park sample {i}")).collect();
    let (app, engine, agent, session) = fixture(commands, PermissionModel::Default, None).await;
    let (mut client, mut stream, stop, task) = connect(app, &session.to_string(), false).await;
    let drive = async {
        let initial = ask(&mut stream).await;
        let group = initial.group.as_ref().unwrap();
        assert_eq!(group.member_count, 34);
        assert!(
            client
                .respond(&initial, group_reply(Allow, Step, Some(1)))
                .await
        );
        resolution(&mut stream, &initial.id).await;

        // Hold every repark open so the test exercises the cap at peak occupancy.
        let mut prompts = Vec::new();
        let mut calls = HashSet::new();
        for _ in 0..33 {
            let prompt = ask(&mut stream).await;
            let repark = prompt.group.as_ref().unwrap();
            assert_eq!(repark.group_key, group.group_key);
            assert_eq!(repark.member_count, 1);
            assert!(calls.insert(repark.sample_members[0].call_id.clone()));
            prompts.push(prompt);
        }
        for prompt in prompts {
            assert!(client.respond(&prompt, legacy_allow()).await);
            resolution(&mut stream, &prompt.id).await;
        }
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            drive
        )
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(outcomes(&engine, session).await, (34, Vec::new()));
    drop(stream);
    stop.cancel();
    task.await.unwrap();
}
