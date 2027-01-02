//! Validate the bytes a pure provider sees, including optional disclosure.
use hya_bus::engine::{Message, continuation::*};
use hya_bus::{
    CallError,
    status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT},
};

fn context(c: Option<&EndContext>) -> Result<&EndContext, CallError> {
    let c = c.ok_or(STATUS_INVALID_ARGUMENT)?;
    if c.agent.is_empty()
        || c.provider.is_empty()
        || c.model.is_empty()
        || c.finish() == Finish::Unspecified
        || c.budget() == Budget::Unspecified
    {
        return Err(STATUS_INVALID_ARGUMENT.into());
    }
    let expected = match c.model.as_str() {
        "tail" if c.signal() == Signal::AnnouncesNextStep => Some("Now let me check the tests."),
        "late-turn" | "late-round" => Some("Now let me check the tests."),
        _ => None,
    };
    if c.answer_tail.as_deref() != expected {
        return Err(STATUS_INVALID_ARGUMENT.into());
    }
    Ok(c)
}

pub(super) fn round(bytes: &[u8]) -> Result<Vec<u8>, CallError> {
    let r = RoundEndInput::decode(bytes).map_err(|_| STATUS_INVALID_ARGUMENT)?;
    let c = context(r.context.as_ref())?;
    if r.encode_to_vec() != bytes
        || r.requests_left + r.requests_used != 2
        || r.requests_left == 0
        || c.budget() == Budget::Final
        || matches!(c.signal(), Signal::None | Signal::NoToolRan)
        || (c.signal() == Signal::Truncated) != (c.finish() == Finish::Length)
    {
        return Err(STATUS_INVALID_ARGUMENT.into());
    }
    let action = match c.model.as_str() {
        "fail-round" => return Err(STATUS_INTERNAL.into()),
        "zero-round" => 0,
        "unknown-round" => 42,
        "private" | "exit" => RoundAction::RoundFinish as i32,
        _ if r.requests_used == 0 => RoundAction::RequestCompletion as i32,
        _ => RoundAction::RoundFinish as i32,
    };
    Ok(RoundDecision { action }.encode_to_vec())
}

pub(super) fn turn(bytes: &[u8]) -> Result<Vec<u8>, CallError> {
    let t = TurnEndInput::decode(bytes).map_err(|_| STATUS_INVALID_ARGUMENT)?;
    let c = context(t.context.as_ref())?;
    if t.encode_to_vec() != bytes
        || t.allowed.len() != 2
        || t.allowed[1] != TurnAction::TurnFinish as i32
        || !matches!(t.allowed[0], 2..=4)
    {
        return Err(STATUS_INVALID_ARGUMENT.into());
    }
    let action = match c.model.as_str() {
        "fail-turn" => return Err(STATUS_INTERNAL.into()),
        "zero-turn" => 0,
        "unknown-turn" => 42,
        "wrong-turn" => TurnAction::WaitForJobs as i32,
        "tail" if t.hook_work && t.known_tool_requested => TurnAction::TurnFinish as i32,
        "private" | "exit" => TurnAction::TurnFinish as i32,
        _ => t.allowed[0],
    };
    Ok(TurnDecision { action }.encode_to_vec())
}
