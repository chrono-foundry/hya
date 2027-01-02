//! Deterministic prefix planner shared by the compaction conformance cases.
use hya_bus::{
    CallError,
    engine::{
        Message,
        compaction::{DecideRequest, DecideResponse, plan_request as req, plan_response as res},
    },
    engine_stream::compaction::{Content, Decision, Input},
    serde_json::{self, Value},
    status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT as INVALID},
};

fn options(data: &[u8]) -> Result<Value, CallError> {
    let opts: Value = serde_json::from_slice(data).map_err(|_| INVALID)?;
    if opts
        .as_object()
        .ok_or(INVALID)?
        .keys()
        .any(|k| !matches!(k.as_str(), "mode" | "prefix"))
    {
        return Err(INVALID.into());
    }
    Ok(opts)
}

pub(super) fn decide(data: &[u8]) -> Result<Vec<u8>, CallError> {
    let input = DecideRequest::decode(data).map_err(|_| INVALID)?;
    let w = input.window.ok_or(INVALID)?;
    if input.encode_to_vec() != data || input.model.is_empty() || input.used < input.overhead_tokens
    {
        return Err(INVALID.into());
    }
    let opts = options(&input.options_json)?;
    let compact_above = match opts["mode"].as_str() {
        Some("fail-decide") => return Err(STATUS_INTERNAL.into()),
        Some("bad-decide") => None,
        Some("zero") => Some(0),
        Some("benchmark") => Some(u64::from(w.effective_tokens) * 4 / 5),
        _ => Some(u64::from(w.effective_tokens) * 7 / 10),
    };
    Ok(DecideResponse {
        compact_above,
        checkpoint_at: (opts["mode"] == "benchmark")
            .then(|| (u64::from(w.effective_tokens) * 3).div_ceil(5)),
    }
    .encode_to_vec())
}

pub(super) fn plan(input: &Input) -> Result<Decision, CallError> {
    let opts = options(&input.begin.options_json)?;
    let mode = opts["mode"].as_str().unwrap_or("extract");
    let first = input
        .history
        .iter()
        .find(|m| m.info.role() == req::Role::User)
        .ok_or(INVALID)?;
    let Some((_, Content::Text(text))) = first.parts.first() else {
        return Err(INVALID.into());
    };
    if input
        .history
        .iter()
        .flat_map(|m| &m.parts)
        .any(|(_, p)| matches!(p,Content::Text(t) if t=="private"))
    {
        return Err(INVALID.into());
    }
    let initial = input.cuts.first().ok_or(INVALID)?;
    let last = input.cuts.last().ok_or(INVALID)?;
    let mut cut = initial;
    let mut summary = res::Summary::None;
    let mut extract = None;
    let mut users = vec![first.info.message_ref];
    let ask = |r| {
        Ok(Decision::NeedSummary(res::NeedSummary {
            cut_ref: r,
            system: "handoff".into(),
            user: if mode == "large-prompt" {
                "x".repeat(900_000)
            } else {
                "authorized".into()
            },
        }))
    };
    match mode {
        "benchmark" if input.attempts.is_empty() => {
            return Ok(Decision::NeedSummary(res::NeedSummary {
                cut_ref: initial.cut_ref,
                system: opts["prefix"][0].as_str().ok_or(INVALID)?.into(),
                user: opts["prefix"][1].as_str().ok_or(INVALID)?.into(),
            }));
        }
        "fail" => return Err(STATUS_INTERNAL.into()),
        "invalid" => return Ok(Decision::Fold(res::Fold::default())),
        "dup" => users.push(first.info.message_ref),
        "none" => return Ok(Decision::NoChange(res::Empty {})),
        "once" | "twice" | "paid-fail" | "paid-none" | "repeat" | "large-prompt"
        | "model-request"
            if input.attempts.is_empty() =>
        {
            return ask(initial.cut_ref);
        }
        "paid-fail" => return Err(STATUS_INTERNAL.into()),
        "paid-none" => return Ok(Decision::NoChange(res::Empty {})),
        "repeat" => return ask(initial.cut_ref),
        "twice" if input.attempts.len() == 1 && input.attempts[0].text.is_none() => {
            return ask(last.cut_ref);
        }
        "once" | "twice" | "large-prompt" | "benchmark" => {
            let attempt = input.attempts.last().ok_or(INVALID)?;
            if attempt.text.as_deref() != Some("paid") {
                return Err(INVALID.into());
            }
            if mode == "twice" {
                cut = last;
            }
            summary = res::Summary::Generated;
        }
        "previous" if input.previous_summary.is_none() => {
            summary = res::Summary::Extract;
            extract = Some("before".into());
        }
        "previous" => {
            if input.previous_summary.as_deref() != Some("before") {
                return Err(INVALID.into());
            }
            summary = res::Summary::Previous;
        }
        _ if input.begin.trigger() == req::Trigger::Model => {}
        _ => {
            summary = res::Summary::Extract;
            let prefix = opts["prefix"].as_str().unwrap_or("excerpt");
            let note = match mode {
                "multi" => {
                    let mut expected = b"xy".iter().copied();
                    for m in input
                        .history
                        .iter()
                        .filter(|m| m.info.role() == req::Role::User)
                    {
                        let [(_, Content::Text(t))] = m.parts.as_slice() else {
                            return Err(INVALID.into());
                        };
                        let c = expected.next().ok_or(INVALID)?;
                        if t.len() != 8_500_003
                            || !t.ends_with('終')
                            || !t.as_bytes()[..8_500_000].iter().all(|&b| b == c)
                        {
                            return Err(INVALID.into());
                        }
                    }
                    if expected.next().is_some() {
                        return Err(INVALID.into());
                    }
                    "multi".into()
                }
                "large" => {
                    if text.len() != 17_000_003
                        || !text.ends_with('終')
                        || !text.as_bytes()[..17_000_000].iter().all(|&c| c == b'x')
                    {
                        return Err(INVALID.into());
                    }
                    "large".into()
                }
                "long-output" => "壹".repeat(400_000),
                _ => format!("{prefix} {text} </summary>"),
            };
            extract = Some(note);
        }
    }
    Ok(Decision::Fold(res::Fold {
        cut_ref: cut.cut_ref,
        summary: summary.into(),
        extract,
        user_refs: users,
        file_refs: input
            .file_facts
            .iter()
            .filter(|f| f.message_ref < cut.kept_head)
            .map(|f| f.file_ref)
            .collect(),
    }))
}
