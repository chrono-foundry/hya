//! `/v2` agent-models domain: durable per-agent base-model preferences over
//! the app-owned control handle.

use std::collections::BTreeMap;

use axum::Router;
use axum::extract::{Path as AxumPath, Query, State};
use axum::routing::{get, put};

use super::Json;
use hya_api::v2 as pb;
use hya_native_v3_wire::domain::SessionId;

use crate::app::{AgentModelIdentity, PersistentAgentModelControl};
use crate::server::ServerState;

use super::{V2Error, catalog_scope};

pub(crate) fn router() -> Router<ServerState> {
    Router::new()
        .route("/v2/agent-models", get(list_agent_models))
        .route("/v2/agent-models/{agent_id}", put(set_agent_model))
        .route(
            "/v2/agent-models/{agent_id}/configuration",
            put(save_agent_model_configuration),
        )
        .route(
            "/v2/model-effort-preferences",
            get(list_model_effort_preferences),
        )
        .route(
            "/v2/model-effort-preferences/{provider_id}/{model_id}",
            put(set_model_effort_preference),
        )
        .route("/v2/agent-efforts/{agent_id}", put(set_agent_effort))
}
/// The installed control, or `unavailable` without an application runtime.
fn control(st: &ServerState) -> Result<&PersistentAgentModelControl, V2Error> {
    st.agent_model_control
        .as_deref()
        .ok_or_else(|| V2Error::unavailable("agent model control is unavailable"))
}

/// Parse a `SetAgentModel`/`SaveAgentModelConfiguration` PUT body and bind it.
///
/// `directory` and `session` are body fields of these PUTs (protojson
/// mapping); the query string is not consulted. `field` names the optional
/// `AgentModelSelection` (absent or `null` clears), and `label` words its
/// decode error.
async fn agent_model_body(
    st: &ServerState,
    body: Option<&serde_json::Value>,
    field: &str,
    label: &str,
) -> Result<(crate::engine::TurnBinding, Option<AgentModelIdentity>), V2Error> {
    let body_text = |name: &str| -> Result<String, V2Error> {
        match body.and_then(|value| value.get(name)) {
            None | Some(serde_json::Value::Null) => Ok(String::new()),
            Some(serde_json::Value::String(text)) => Ok(text.clone()),
            Some(_) => Err(V2Error::invalid_argument(format!(
                "invalid request body: `{name}` must be a string"
            ))),
        }
    };
    let directory = body_text("directory")?;
    let session = body_text("session")?;
    let selection = match body.and_then(|value| value.get(field)) {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => {
            let selection: pb::AgentModelSelection = serde_json::from_value(value.clone())
                .map_err(|error| V2Error::invalid_argument(format!("invalid {label}: {error}")))?;
            validate_identity(&selection)?;
            Some(AgentModelIdentity::new(
                selection.provider_id,
                selection.model_id,
            ))
        }
    };
    let session = parse_scope_session(&session).await?;
    let binding = model_binding(st, &directory, session).await?;
    Ok((binding, selection))
}

/// Write an agent's model into its owning configuration file (live), keeping
/// any distinct session override.
async fn save_agent_model_configuration(
    State(st): State<ServerState>,
    AxumPath(agent_id): AxumPath<String>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<pb::AgentModelState>, V2Error> {
    let control = control(&st)?;
    let body = body.map(|Json(value)| value);
    let (binding, model) = agent_model_body(&st, body.as_ref(), "model", "agent model").await?;
    let row = control
        .save_configuration(&binding, &agent_id, model, &st.agent.model)
        .await?;
    st.notify_catalog_updated();
    Ok(Json(with_agent_effort(&st, &binding, row).await?))
}

/// Fill the row's default effort with the same Agent layer the turn loop
/// uses: runtime choice > `agents.<id>.reasoning` > authored policy.
async fn with_agent_effort(
    st: &ServerState,
    binding: &crate::engine::TurnBinding,
    mut row: pb::AgentModelState,
) -> Result<pb::AgentModelState, V2Error> {
    let authored = binding
        .agent_catalog()
        .resolve(&row.agent_id)
        .and_then(|definition| definition.model_policy.reasoning.clone())
        .and_then(|label| crate::provider::ReasoningEffort::parse(&label));
    if let Some((effort, source)) = st
        .engine
        .agent_effort(&row.agent_id, authored, Some(binding))
        .await?
    {
        row.effort = effort.as_str().to_string();
        row.effort_source = match source {
            crate::engine::AgentEffortSource::Preference => pb::AgentEffortSource::Preference,
            crate::engine::AgentEffortSource::Configured => pb::AgentEffortSource::Configured,
            crate::engine::AgentEffortSource::Authored => pb::AgentEffortSource::Authored,
        } as i32;
    }
    Ok(row)
}

async fn parse_scope_session(session: &str) -> Result<Option<SessionId>, V2Error> {
    if session.trim().is_empty() {
        return Ok(None);
    }
    session
        .parse::<SessionId>()
        .map(Some)
        .map_err(|_| V2Error::invalid_argument(format!("invalid session id: {session}")))
}

/// Bind against the session runtime (at the session's workdir) when a
/// session is supplied, otherwise the request's directory scope (its Project
/// when it lies inside one, [`catalog_scope`]), otherwise the global
/// (project-less) binding.
async fn model_binding(
    st: &ServerState,
    directory: &str,
    session: Option<SessionId>,
) -> Result<crate::engine::TurnBinding, V2Error> {
    match session {
        Some(session) => {
            if !st.engine.session_exists(session).await? {
                return Err(V2Error::session_not_found(&session.to_string()));
            }
            let workdir =
                crate::server::support::session_turn::session_workdir(st, session).await?;
            Ok(st.engine.bind_session_runtime(session, &workdir).await?)
        }
        None => Ok(catalog_scope(st, directory).await?.bind(st).await?),
    }
}

async fn list_agent_models(
    State(st): State<ServerState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::ListAgentModelsResponse>, V2Error> {
    let control = control(&st)?;
    let request: pb::ListAgentModelsRequest = super::query_request(&[], &query)?;
    let session = parse_scope_session(&request.session).await?;
    let binding = model_binding(&st, &request.directory, session).await?;
    let rows = control.states(&binding, &st.agent.model);
    let mut agents = Vec::with_capacity(rows.len());
    for row in rows {
        agents.push(with_agent_effort(&st, &binding, row).await?);
    }
    Ok(Json(pb::ListAgentModelsResponse { agents }))
}

fn validate_identity(selection: &pb::AgentModelSelection) -> Result<(), V2Error> {
    if selection.provider_id.trim().is_empty() || selection.model_id.trim().is_empty() {
        return Err(V2Error::invalid_argument(
            "agent model providerId and modelId must not be empty",
        ));
    }
    if selection.provider_id.chars().count() > 1_024 {
        return Err(V2Error::invalid_argument(
            "agent model providerId is too long",
        ));
    }
    if selection.model_id.chars().count() > 4_096 {
        return Err(V2Error::invalid_argument("agent model modelId is too long"));
    }
    Ok(())
}

async fn set_agent_model(
    State(st): State<ServerState>,
    AxumPath(agent_id): AxumPath<String>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<pb::AgentModelState>, V2Error> {
    let control = control(&st)?;
    let body = body.map(|Json(value)| value);
    let (binding, preference) =
        agent_model_body(&st, body.as_ref(), "preference", "agent model preference").await?;
    let row = control
        .set_state(&binding, &agent_id, preference, &st.agent.model)
        .await?;
    Ok(Json(with_agent_effort(&st, &binding, row).await?))
}

async fn list_model_effort_preferences(
    State(st): State<ServerState>,
) -> Result<Json<pb::ListModelEffortPreferencesResponse>, V2Error> {
    let preferences = control(&st)?.list_model_effort_preferences().await?;
    Ok(Json(pb::ListModelEffortPreferencesResponse {
        preferences: preferences.into_iter().map(effort_preference).collect(),
    }))
}

fn effort_preference(row: crate::store::ModelEffortPreference) -> pb::ModelEffortPreference {
    pb::ModelEffortPreference {
        provider_id: row.provider_id,
        model_id: row.model_id,
        effort: row.effort,
        updated_at: row.updated_at,
    }
}

async fn set_model_effort_preference(
    State(st): State<ServerState>,
    AxumPath((provider_id, model_id)): AxumPath<(String, String)>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<pb::ModelEffortPreference>, V2Error> {
    let control = control(&st)?;
    let effort = body
        .as_ref()
        .and_then(|Json(value)| value.get("effort"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    control
        .set_model_effort_preference(&provider_id, &model_id, effort)
        .await?;
    // Every session on this model may now resolve another effort: clients
    // re-read their session rows on this live frame.
    st.notify_catalog_updated();
    let row = control
        .list_model_effort_preferences()
        .await?
        .into_iter()
        .find(|row| row.provider_id == provider_id && row.model_id == model_id);
    Ok(Json(row.map_or(
        pb::ModelEffortPreference {
            provider_id,
            model_id,
            ..Default::default()
        },
        effort_preference,
    )))
}

async fn set_agent_effort(
    State(st): State<ServerState>,
    AxumPath(agent_id): AxumPath<String>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<pb::AgentEffort>, V2Error> {
    let control = control(&st)?;
    let effort = match body.as_ref().and_then(|Json(value)| value.get("effort")) {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(text)) => text.trim().to_string(),
        Some(_) => {
            return Err(V2Error::invalid_argument(
                "invalid request body: `effort` must be a string",
            ));
        }
    };
    if !effort.is_empty() && crate::provider::ReasoningEffort::parse(&effort).is_none() {
        return Err(V2Error::invalid_argument(format!(
            "unknown thinking effort `{effort}`"
        )));
    }
    let directory = body
        .as_ref()
        .and_then(|Json(value)| value.get("directory"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let binding = catalog_scope(&st, directory).await?.bind(&st).await?;
    if binding.agent_catalog().resolve(&agent_id).is_none() {
        return Err(V2Error::new(
            hya_api::error::Code::NotFound,
            format!("unknown Agent `{agent_id}`"),
        ));
    }
    control
        .set_agent_effort(&agent_id, (!effort.is_empty()).then_some(effort.as_str()))
        .await?;
    st.notify_catalog_updated();
    Ok(Json(pb::AgentEffort { agent_id, effort }))
}
