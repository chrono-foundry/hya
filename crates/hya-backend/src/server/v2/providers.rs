//! `/v2` provider management: upsert a provider, refresh its remote model
//! list, write or remove config model overrides, and test a model.
//!
//! Mutations go through the app-owned [`crate::app::ProviderManager`], which
//! writes `config.yaml` / the auth directory / the model cache, rebuilds the
//! provider's route and the catalog, and publishes them on the engine before
//! returning. The handler then answers from the live catalog and emits
//! `catalog.updated`.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::Json;
use crate::provider::{ProviderError, valid_provider_id};
use axum::extract::{Path as AxumPath, Query, State};
use hya_api::v2 as pb;
use hya_native_v3_wire::domain::{FinishReason, ModelRef};

use crate::app::ProviderManager;
use crate::app::config::ModelEntryOverride;
use crate::app::provider_control::ProviderChange;
use crate::server::ServerState;

use super::V2Error;

/// Wall-clock bound for one model probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// Bound for one probe error message.
const PROBE_MESSAGE_LIMIT: usize = 512;

/// The installed provider manager.
pub(crate) fn control(st: &ServerState) -> Result<&ProviderManager, V2Error> {
    st.provider_control
        .as_deref()
        .ok_or_else(|| V2Error::unavailable("provider control is unavailable"))
}

/// Reject an id that cannot name a provider.
pub(crate) fn check_provider_id(provider_id: &str) -> Result<(), V2Error> {
    if valid_provider_id(provider_id) {
        Ok(())
    } else {
        Err(V2Error::invalid_argument(
            "invalid provider id: use 1-64 ASCII letters, digits, '-' or '_'",
        ))
    }
}

fn check_model_id(model_id: &str) -> Result<String, V2Error> {
    let model_id = model_id.trim();
    if model_id.is_empty() || model_id.len() > 256 || model_id.chars().any(char::is_control) {
        return Err(V2Error::invalid_argument(
            "invalid model id: 1-256 characters without control characters",
        ));
    }
    Ok(model_id.to_owned())
}

/// Answer a mutation from the live catalog and notify catalog subscribers.
async fn update_response(
    st: &ServerState,
    provider_id: &str,
    change: ProviderChange,
) -> pb::ProviderUpdate {
    st.notify_catalog_updated();
    pb::ProviderUpdate {
        provider: super::catalog::provider_info(st, provider_id).await,
        discovery: change.discovery,
    }
}

pub(crate) async fn upsert_provider(
    State(st): State<ServerState>,
    AxumPath(provider_id): AxumPath<String>,
    Json(request): Json<pb::UpsertProviderRequest>,
) -> Result<Json<pb::ProviderUpdate>, V2Error> {
    check_provider_id(&provider_id)?;
    if provider_id == "hya" {
        return Err(V2Error::invalid_argument(
            "provider id `hya` is reserved for the offline provider",
        ));
    }
    let change = control(&st)?
        .upsert_provider(
            &provider_id,
            request.kind.trim(),
            request.base_url.trim(),
            request
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|key| !key.is_empty()),
        )
        .await?;
    Ok(Json(update_response(&st, &provider_id, change).await))
}

pub(crate) async fn refresh_provider(
    State(st): State<ServerState>,
    AxumPath(provider_id): AxumPath<String>,
    body: Option<Json<pb::RefreshProviderRequest>>,
) -> Result<Json<pb::ProviderUpdate>, V2Error> {
    let _ = body;
    check_provider_id(&provider_id)?;
    let change = control(&st)?.refresh_provider(&provider_id).await?;
    Ok(Json(update_response(&st, &provider_id, change).await))
}

pub(crate) async fn set_provider_model(
    State(st): State<ServerState>,
    AxumPath(provider_id): AxumPath<String>,
    Json(request): Json<pb::SetProviderModelRequest>,
) -> Result<Json<pb::ProviderUpdate>, V2Error> {
    check_provider_id(&provider_id)?;
    let model_id = check_model_id(&request.model_id)?;
    // Patch semantics: absent keeps, `""` / `0` clear (see
    // `ModelEntryOverride`).
    let display_name = request.display_name.map(|name| name.trim().to_owned());
    if display_name
        .as_deref()
        .is_some_and(|name| name.len() > 256 || name.chars().any(char::is_control))
    {
        return Err(V2Error::invalid_argument(
            "invalid display name: at most 256 characters without control characters",
        ));
    }
    let context_limit = request.context_limit;
    let output_limit = request.output_limit;
    if let (Some(context), Some(output)) = (context_limit, output_limit)
        && context > 0
        && output > context
    {
        return Err(V2Error::invalid_argument(format!(
            "outputLimit {output} exceeds contextLimit {context}"
        )));
    }
    let change = control(&st)?
        .set_model(
            &provider_id,
            &model_id,
            &ModelEntryOverride {
                display_name,
                context_limit,
                output_limit,
                reasoning: request.reasoning,
            },
        )
        .await?;
    Ok(Json(update_response(&st, &provider_id, change).await))
}

pub(crate) async fn remove_provider_model(
    State(st): State<ServerState>,
    AxumPath(provider_id): AxumPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<pb::ProviderUpdate>, V2Error> {
    let request: pb::RemoveProviderModelRequest =
        super::query_request(&[("provider_id", provider_id.as_str())], &query)?;
    check_provider_id(&request.provider_id)?;
    let model_id = check_model_id(&request.model_id)?;
    let change = control(&st)?.remove_model(&provider_id, &model_id).await?;
    Ok(Json(update_response(&st, &provider_id, change).await))
}

fn finish_label(finish: FinishReason) -> &'static str {
    match finish {
        FinishReason::Stop => "stop",
        FinishReason::ToolCalls => "tool_calls",
        FinishReason::Length => "length",
        FinishReason::Cancelled => "cancelled",
        FinishReason::Error => "error",
    }
}

fn probe_error_code(error: &ProviderError) -> String {
    match error {
        ProviderError::HttpStatus { status, .. } => format!("http_{status}"),
        ProviderError::Transport(_) => "transport".to_owned(),
        ProviderError::UnknownModel(_) => "unknown_model".to_owned(),
        ProviderError::Incompatible(_) => "incompatible".to_owned(),
        ProviderError::Decode(_) | ProviderError::Json(_) => "decode".to_owned(),
        ProviderError::AuthExpired { .. } => "auth_expired".to_owned(),
        ProviderError::Http(_) | ProviderError::StreamInterrupted(_) => "provider_error".to_owned(),
    }
}

fn bounded(value: String) -> String {
    match value.char_indices().nth(PROBE_MESSAGE_LIMIT) {
        Some((end, _)) => value[..end].to_owned(),
        None => value,
    }
}

pub(crate) async fn test_provider_model(
    State(st): State<ServerState>,
    AxumPath(provider_id): AxumPath<String>,
    Json(request): Json<pb::TestProviderModelRequest>,
) -> Result<Json<pb::TestProviderModelResponse>, V2Error> {
    check_provider_id(&provider_id)?;
    let model_id = check_model_id(&request.model_id)?;
    let snapshot = st.engine.provider_catalog_snapshot();
    if !snapshot
        .models()
        .iter()
        .any(|row| row.provider_id == provider_id && row.model_id == model_id)
    {
        return Err(V2Error::new(
            hya_api::error::Code::NotFound,
            format!("model not found: {provider_id}/{model_id}"),
        ));
    }
    // The smallest output the kind's upstream accepts (16 on Responses routes).
    let output_tokens = snapshot
        .providers()
        .iter()
        .find(|state| state.provider_id == provider_id)
        .map_or(1, |state| state.min_output_tokens);
    let model = ModelRef::new(format!("{provider_id}/{model_id}"));
    let started = Instant::now();
    let outcome =
        tokio::time::timeout(PROBE_TIMEOUT, st.engine.probe_model(&model, output_tokens)).await;
    let latency_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
    let response = match outcome {
        Ok(Ok(reply)) => pb::TestProviderModelResponse {
            ok: true,
            text: bounded(reply.text),
            finish_reason: reply
                .finish
                .map(finish_label)
                .unwrap_or_default()
                .to_owned(),
            error_code: String::new(),
            error_message: String::new(),
            latency_ms,
        },
        Ok(Err(error)) => pb::TestProviderModelResponse {
            ok: false,
            text: String::new(),
            finish_reason: String::new(),
            error_code: probe_error_code(&error),
            error_message: bounded(error.to_string()),
            latency_ms,
        },
        Err(_) => pb::TestProviderModelResponse {
            ok: false,
            text: String::new(),
            finish_reason: String::new(),
            error_code: "timeout".to_owned(),
            error_message: format!(
                "no complete reply within {} seconds",
                PROBE_TIMEOUT.as_secs()
            ),
            latency_ms,
        },
    };
    Ok(Json(response))
}
