//! `/v2` interaction domain: the unified permission/question pending plane.

use std::collections::BTreeMap;

use axum::Router;
use axum::extract::{Path as AxumPath, Query, State};
use axum::routing::{delete, get, post};

use super::Json;
use serde_json::{Value, json};

use crate::server::ServerState;
use crate::server::pending::{PermissionRequestView, QuestionRequestView};
use crate::tool::permission_batch::{GrantId, ScopedGrant};
use hya_api::v2 as pb;
use hya_api::v2::respond_interaction_request::Response;
use hya_native_v3_wire::domain::SessionId;

use super::V2Error;

pub(crate) fn router() -> Router<ServerState> {
    Router::new()
        .route("/v2/interactions", get(list_interactions))
        .route("/v2/interactions/{id}/respond", post(respond_interaction))
        .route(
            "/v2/interactions/{id}/members",
            get(list_interaction_members),
        )
        .route("/v2/permissions/grants", get(list_session_grants))
        .route("/v2/permissions/grants/{id}", delete(revoke_session_grant))
}

/// All pending permission and question interactions across every session.
pub(crate) async fn all_interactions(st: &ServerState) -> Vec<pb::Interaction> {
    let mut interactions = Vec::new();
    interactions.extend(
        st.permission_requests
            .list()
            .await
            .into_iter()
            .map(pb::Interaction::from),
    );
    interactions.extend(
        st.question_requests
            .list()
            .await
            .into_iter()
            .map(pb::Interaction::from),
    );
    interactions
}

async fn list_interactions(
    State(st): State<ServerState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::ListInteractionsResponse>, V2Error> {
    let request: pb::ListInteractionsRequest = super::query_request(&[], &query)?;
    let mut interactions = Vec::new();
    let want_session = if request.session.is_empty() {
        None
    } else {
        Some(
            request
                .session
                .parse::<SessionId>()
                .map_err(|_| V2Error::invalid_argument("invalid session id"))?,
        )
    };
    // Unspecified (0) or an unknown value means "every type".
    let want_type = pb::InteractionType::try_from(request.r#type)
        .ok()
        .filter(|kind| *kind != pb::InteractionType::Unspecified);

    if matches_type(want_type, pb::InteractionType::Permission) {
        interactions.extend(
            st.permission_requests
                .list()
                .await
                .into_iter()
                .filter(|view| want_session.is_none_or(|want| view.session == Some(want)))
                .map(pb::Interaction::from),
        );
    }
    if matches_type(want_type, pb::InteractionType::Question) {
        interactions.extend(
            st.question_requests
                .list()
                .await
                .into_iter()
                .filter(|view| want_session.is_none_or(|want| view.session == want))
                .map(pb::Interaction::from),
        );
    }
    let (interactions, page) = super::catalog::paginate(interactions, &request.page)?;
    Ok(Json(pb::ListInteractionsResponse {
        interactions,
        page: Some(page),
    }))
}

fn matches_type(want: Option<pb::InteractionType>, kind: pb::InteractionType) -> bool {
    want.is_none_or(|want| want == kind)
}

async fn respond_interaction(
    State(st): State<ServerState>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<pb::RespondInteractionRequest>,
) -> Result<Json<pb::RespondInteractionResponse>, V2Error> {
    st.interactive(async {
        match request.response {
            Some(Response::Permission(permission)) => {
                let session = st
                    .permission_requests
                    .session_for(&id)
                    .await
                    .ok_or_else(|| interaction_not_found(&id))?;
                let reply = if permission.allowed {
                    if permission.persist {
                        crate::server::pending::PermissionReply::Always
                    } else {
                        crate::server::pending::PermissionReply::Once
                    }
                } else if permission.persist {
                    crate::server::pending::PermissionReply::RejectGroup
                } else {
                    crate::server::pending::PermissionReply::Reject
                };
                let applied = st
                    .permission_requests
                    .reply(session, &id, reply, None, st.permissions_control.as_deref())
                    .await?;
                if applied
                    && permission.allowed
                    && permission.persist
                    && st.permissions_control.is_some()
                {
                    st.notify_catalog_updated();
                }
                Ok(Json(pb::RespondInteractionResponse { applied }))
            }
            Some(Response::PermissionGroup(group)) => {
                let persists = group.scope == pb::ApprovalScope::Always as i32;
                let applied = st
                    .permission_requests
                    .reply_group(&st.engine, &id, group, st.permissions_control.as_deref())
                    .await?;
                if applied && persists && st.permissions_control.is_some() {
                    st.notify_catalog_updated();
                }
                Ok(Json(pb::RespondInteractionResponse { applied }))
            }
            Some(Response::Question(question)) => {
                let session = st
                    .question_requests
                    .session_for(&id)
                    .await
                    .ok_or_else(|| interaction_not_found(&id))?;
                let applied = if question.rejected {
                    st.question_requests.reject(session, &id).await
                } else {
                    st.question_requests
                        .reply(session, &id, vec![vec![question.answer]])
                        .await
                };
                Ok(Json(pb::RespondInteractionResponse { applied }))
            }
            None => Err(V2Error::invalid_argument("missing interaction response")),
        }
    })
    .await
}

fn interaction_not_found(id: &str) -> V2Error {
    V2Error::new(
        hya_api::error::Code::NotFound,
        format!("interaction not found: {id}"),
    )
}

impl From<PermissionRequestView> for pb::Interaction {
    fn from(view: PermissionRequestView) -> Self {
        let title = format!("{} {}", view.action, view.resource)
            .trim()
            .to_owned();
        let mut payload = serde_json::Map::from_iter([
            ("action".into(), Value::String(view.action)),
            ("resource".into(), Value::String(view.resource)),
            ("always".into(), json!(view.always)),
        ]);
        if let Some(message) = view.message_id {
            payload.insert("messageId".into(), Value::String(message.to_string()));
        }
        if let Some(call) = view.call_id {
            payload.insert("callId".into(), Value::String(call.to_string()));
        }
        if let Some(tool) = view.tool {
            if !tool.name.is_empty() {
                payload.insert("tool".into(), Value::String(tool.name));
            }
            payload.insert("input".into(), tool.input);
        }
        Self {
            id: view.id,
            session: view
                .session
                .map(|session| session.to_string())
                .unwrap_or_default(),
            r#type: pb::InteractionType::Permission as i32,
            title,
            payload: Some(super::convert::to_struct(Value::Object(payload))),
            group: view.group,
            ..Self::default()
        }
    }
}

impl From<QuestionRequestView> for pb::Interaction {
    fn from(view: QuestionRequestView) -> Self {
        let (title, detail, options) = view
            .questions
            .first()
            .map(|first| {
                (
                    first.question.clone(),
                    first.header.clone(),
                    first
                        .options
                        .iter()
                        .map(|option| option.label.clone())
                        .collect(),
                )
            })
            .unwrap_or_default();
        Self {
            id: view.id,
            session: view.session.to_string(),
            r#type: pb::InteractionType::Question as i32,
            title,
            detail,
            options,
            payload: Some(super::convert::to_struct(
                json!({ "questions": view.questions }),
            )),
            time_created: None,
            group: None,
        }
    }
}

async fn list_interaction_members(
    State(st): State<ServerState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::ListInteractionMembersResponse>, V2Error> {
    let request: pb::ListInteractionMembersRequest =
        super::query_request(&[("request", &id)], &query)?;
    st.permission_requests
        .list_members(&id, &request.page)
        .await
        .map(Json)
}

async fn list_session_grants(
    State(st): State<ServerState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::ListSessionGrantsResponse>, V2Error> {
    let request: pb::ListSessionGrantsRequest = super::query_request(&[], &query)?;
    let session = grant_session(&request.session)?;
    let (grants, page) =
        super::catalog::paginate(st.engine.list_session_grants(session).await?, &request.page)?;
    Ok(Json(pb::ListSessionGrantsResponse {
        grants: grants
            .into_iter()
            .map(|(id, grant)| session_grant(session, id, grant))
            .collect(),
        page: Some(page),
    }))
}

async fn revoke_session_grant(
    State(st): State<ServerState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::RevokeSessionGrantResponse>, V2Error> {
    let request: pb::RevokeSessionGrantRequest = super::query_request(&[("grant", &id)], &query)?;
    let session = grant_session(&request.session)?;
    let id = id
        .parse()
        .map_err(|_| V2Error::invalid_argument("invalid grant id"))?;
    Ok(Json(pb::RevokeSessionGrantResponse {
        revoked: st.engine.revoke_session_grant(session, GrantId(id)).await?,
    }))
}

fn grant_session(id: &str) -> Result<SessionId, V2Error> {
    id.parse()
        .map_err(|_| V2Error::invalid_argument("invalid session id"))
}

pub(super) fn session_grant(
    session: SessionId,
    id: GrantId,
    grant: ScopedGrant,
) -> pb::SessionGrant {
    pb::SessionGrant {
        id: id.0.to_string(),
        session: session.to_string(),
        tool_or_effect: grant.tool_or_effect,
        pattern: grant.pattern,
        remaining_budget: grant.remaining_budget,
        scope: match grant.scope {
            crate::tool::permission_batch::ApprovalScope::Call => pb::ApprovalScope::Call,
            crate::tool::permission_batch::ApprovalScope::Step => pb::ApprovalScope::Step,
            crate::tool::permission_batch::ApprovalScope::Turn => pb::ApprovalScope::Turn,
            crate::tool::permission_batch::ApprovalScope::Session => pb::ApprovalScope::Session,
        } as i32,
    }
}
