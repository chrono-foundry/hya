//! Exercise authorized reasoning choices and ambiguous or malformed replies.
use hya_bus::engine::{
    Message,
    reasoning::{reasoning_decision::Decision, *},
};
use hya_bus::{
    CallError,
    status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT},
};

pub(super) fn resolve(bytes: &[u8]) -> Result<Vec<u8>, CallError> {
    let input = ReasoningInput::decode(bytes).map_err(|_| STATUS_INVALID_ARGUMENT)?;
    if input.encode_to_vec() != bytes
        || input.agent_id.is_empty()
        || input.provider_id.is_empty()
        || input.target() == Target::Unspecified
        || input.source() == Source::Unspecified
        || !input.allow_omit
        || input.allowed.is_empty()
    {
        return Err(STATUS_INVALID_ARGUMENT.into());
    }
    if input.model_id == "levels"
        && (input.allowed != ["none", "minimal", "low", "medium"]
            || input.supported != ["none", "low", "medium"]
            || input.unknown_support != ["minimal"]
            || !input.refused.is_empty()
            || input.source() != Source::ModelDefault
            || input.suggested_effort.as_deref() != Some("medium")
            || input.target() != Target::PrimaryAgent)
    {
        return Err(STATUS_INVALID_ARGUMENT.into());
    }
    let decision = match input.model_id.as_str() {
        "fail" => return Err(STATUS_INTERNAL.into()),
        "empty" => None,
        "omit" => Some(Decision::Omit(reasoning_decision::Omit {})),
        "off" => Some(Decision::UseEffort("none".into())),
        "bad" => Some(Decision::UseEffort("high".into())),
        "alias" => Some(Decision::UseEffort("med".into())),
        "default" => Some(Decision::UseEffort("default".into())),
        _ => Some(Decision::UseEffort("low".into())),
    };
    Ok(ReasoningDecision { decision }.encode_to_vec())
}
