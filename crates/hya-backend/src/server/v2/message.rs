//! `/v2` message domain: transcript reads, part deletion, and the todo
//! projection.

use std::collections::BTreeMap;

use axum::Router;
use axum::extract::{Path as AxumPath, Query, State};
use axum::routing::get;

use super::Json;

use crate::server::ServerState;
use hya_api::v2 as pb;

use super::V2Error;
use super::convert::message as message_info;
use super::session::parse_session;

pub(crate) fn router() -> Router<ServerState> {
    Router::new()
        .route("/v2/sessions/{id}/messages", get(list_messages))
        .route("/v2/sessions/{id}/messages/{message}", get(get_message))
        .route(
            "/v2/sessions/{id}/messages/{message}/parts/{part}",
            axum::routing::delete(delete_message_part),
        )
        .route("/v2/sessions/{id}/todo", get(get_session_todo))
}

/// Slice the trailing `limit` (default 50, max 500) messages of `all` in append
/// order, returning `(messages, has_older, older_cursor)`.
pub(crate) fn tail_messages(
    session: hya_native_v3_wire::domain::SessionId,
    all: &[hya_native_v3_wire::domain::MessageProjection],
    limit: u32,
) -> (Vec<pb::MessageInfo>, bool, String) {
    let limit = if limit == 0 {
        50
    } else {
        limit.min(500) as usize
    };
    let total = all.len();
    let start = total.saturating_sub(limit);
    let has_older = start > 0;
    let older_cursor = if has_older {
        hya_api::cursor::encode_offset(start as u64)
    } else {
        String::new()
    };
    let session_str = session.to_string();
    let messages = all[start..total]
        .iter()
        .map(|message| {
            let mut info = message_info(message);
            info.session.clone_from(&session_str);
            info
        })
        .collect();
    (messages, has_older, older_cursor)
}

async fn list_messages(
    State(st): State<ServerState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::ListMessagesResponse>, V2Error> {
    let request: pb::ListMessagesRequest =
        super::query_request(&[("session", id.as_str())], &query)?;
    let session = parse_session(&request.session)?;
    let projection = st.engine.read_projection_shared(session).await?;
    if projection.session.id.is_none() {
        return Err(V2Error::session_not_found(&request.session));
    }
    if !request.before.is_empty() || request.tail > 0 {
        let total = projection.session.messages.len();
        let end = if request.before.is_empty() {
            total
        } else {
            let offset = hya_api::cursor::decode_offset(&request.before)
                .map_err(|_| V2Error::invalid_argument("invalid pagination cursor"))?;
            usize::try_from(offset).unwrap_or(usize::MAX).min(total)
        };
        let requested_limit = if request.tail > 0 {
            request.tail
        } else {
            request.page.as_ref().map_or(0, |page| page.limit)
        };
        let limit = if requested_limit == 0 {
            50
        } else {
            requested_limit.min(500) as usize
        };
        let start = end.saturating_sub(limit);
        let has_more = start > 0;
        let next_cursor = if has_more {
            hya_api::cursor::encode_offset(start as u64)
        } else {
            String::new()
        };
        let session_str = session.to_string();
        let messages = projection.session.messages[start..end]
            .iter()
            .map(|message| {
                let mut info = message_info(message);
                info.session.clone_from(&session_str);
                info
            })
            .collect();
        return Ok(Json(pb::ListMessagesResponse {
            messages,
            page: Some(pb::PageInfo {
                next_cursor,
                has_more,
            }),
        }));
    }
    let (messages, page) =
        super::catalog::paginate(projection.session.messages.iter().collect(), &request.page)?;
    let messages = messages
        .into_iter()
        .map(|message| {
            let mut info = message_info(message);
            info.session = session.to_string();
            info
        })
        .collect();
    Ok(Json(pb::ListMessagesResponse {
        messages,
        page: Some(page),
    }))
}

async fn get_message(
    State(st): State<ServerState>,
    AxumPath((id, message)): AxumPath<(String, String)>,
) -> Result<Json<pb::MessageInfo>, V2Error> {
    let session = parse_session(&id)?;
    let projection = st.engine.read_projection_shared(session).await?;
    let found = projection
        .session
        .messages
        .iter()
        .find(|row| row.id.to_string() == message);
    match found {
        Some(row) => {
            let mut info = message_info(row);
            info.session = session.to_string();
            Ok(Json(info))
        }
        None => Err(V2Error::new(
            hya_api::error::Code::NotFound,
            format!("message not found: {message}"),
        )),
    }
}

async fn delete_message_part(
    State(st): State<ServerState>,
    AxumPath((id, message, part)): AxumPath<(String, String, String)>,
) -> Result<Json<pb::DeleteMessagePartResponse>, V2Error> {
    let session = parse_session(&id)?;
    let message = message
        .parse::<hya_native_v3_wire::domain::MessageId>()
        .map_err(|_| V2Error::invalid_argument(format!("invalid message id: {message}")))?;
    let part = part
        .parse::<hya_native_v3_wire::domain::PartId>()
        .map_err(|_| V2Error::invalid_argument(format!("invalid part id: {part}")))?;
    st.engine
        .delete_part(session, message, part)
        .await
        .map_err(V2Error::from)?;
    Ok(Json(pb::DeleteMessagePartResponse {}))
}

async fn get_session_todo(
    State(st): State<ServerState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<pb::TodoList>, V2Error> {
    let session = parse_session(&id)?;
    let projection = st.engine.read_projection_shared(session).await?;
    if projection.session.id.is_none() {
        return Err(V2Error::session_not_found(&id));
    }
    Ok(Json(todo_list(
        projection.session.todos.as_deref().unwrap_or_default(),
    )))
}

/// Map the session projection's todo rows onto the wire list.
pub(crate) fn todo_list(items: &[hya_native_v3_wire::domain::TodoItem]) -> pb::TodoList {
    pb::TodoList {
        items: items
            .iter()
            .map(|item| pb::TodoItem {
                id: item.id.clone(),
                content: item.content.clone(),
                status: match item.status {
                    hya_native_v3_wire::domain::TodoStatus::Pending => {
                        pb::TodoStatus::Pending as i32
                    }
                    hya_native_v3_wire::domain::TodoStatus::InProgress => {
                        pb::TodoStatus::InProgress as i32
                    }
                    hya_native_v3_wire::domain::TodoStatus::Blocked => {
                        pb::TodoStatus::Blocked as i32
                    }
                    hya_native_v3_wire::domain::TodoStatus::Completed => {
                        pb::TodoStatus::Completed as i32
                    }
                },
            })
            .collect(),
    }
}
