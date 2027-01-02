//! Select the second model and the last untried alternative.
use hya_bus::engine::{
    Message,
    routing::{fallback_decision::Decision, *},
};
use hya_bus::{
    CallError,
    status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT},
};

pub(super) fn model(payload: &[u8]) -> Result<Vec<u8>, CallError> {
    let input = ModelSelectionInput::decode(payload).map_err(|_| STATUS_INVALID_ARGUMENT)?;
    let [first, second, ..] = input.candidates.as_slice() else {
        return Err(STATUS_INVALID_ARGUMENT.into());
    };
    if input.encode_to_vec() != payload
        || first.id != input.default_id
        || second.id.len() != 16
        || first.id == second.id
        || input.role == "review"
            && (second.provider_id != "fake"
                || second.model_id != "b"
                || second.config_index != 1
                || second.price.as_ref().and_then(|p| p.cache_read) != Some(0.125)
                || second.image_input.is_some()
                || second.context_tokens != Some(200_000)
                || second.output_tokens.is_some())
    {
        return Err(STATUS_INVALID_ARGUMENT.into());
    }
    let candidate_id = match input.role.as_str() {
        "errmodel" => return Err(STATUS_INTERNAL.into()),
        "invalidmodel" => vec![],
        _ => second.id.clone(),
    };
    Ok(ModelSelection { candidate_id }.encode_to_vec())
}

pub(super) fn fallback(payload: &[u8]) -> Result<Vec<u8>, CallError> {
    let input = FallbackInput::decode(payload).map_err(|_| STATUS_INVALID_ARGUMENT)?;
    let Some(last) = input.available.last() else {
        return Err(STATUS_INVALID_ARGUMENT.into());
    };
    if input.encode_to_vec() != payload
        || input.remaining_attempts as usize != input.available.len()
        || input.tried.is_empty()
        || input
            .tried
            .iter()
            .any(|t| input.available.iter().any(|a| a.id == t.id))
        || input.role.as_deref() == Some("review")
            && (input.failure() != FailureClass::Server || input.http_status != Some(503))
    {
        return Err(STATUS_INVALID_ARGUMENT.into());
    }
    let decision = match input.role.as_deref() {
        Some("errfallback") => return Err(STATUS_INTERNAL.into()),
        Some("invalidfallback") => Decision::CandidateId(input.tried[0].id.clone()),
        Some("stop") => Decision::Stop(fallback_decision::Stop {}),
        _ => Decision::CandidateId(last.id.clone()),
    };
    Ok(FallbackDecision {
        decision: Some(decision),
    }
    .encode_to_vec())
}
