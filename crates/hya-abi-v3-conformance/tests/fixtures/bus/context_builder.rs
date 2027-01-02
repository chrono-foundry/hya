//! Same deterministic strategy as the process fixture.
use hya_bus::{
    CallError,
    engine::context::{
        build_request::Kind,
        build_response::{Inject, Use},
    },
    engine_stream::context::{Input, Item, Outcome, Part, Plan, Unit},
    status::STATUS_INTERNAL,
};

fn first(unit: &Unit) -> Option<&str> {
    match unit.messages.first()?.parts.first()? {
        Part::Text(text) => Some(text),
        _ => None,
    }
}

fn keep(unit: &Unit) -> Item {
    Item::Use(Use {
        unit_ref: unit.info.unit_ref,
        limits: vec![],
    })
}

fn note(text: &str, sources: Vec<u64>) -> Item {
    Item::Inject(Inject {
        text: text.into(),
        sources,
    })
}

// A small conformance input, echoed to the test adapter before the hook.
// Keep structured JSON as strings so object order and -0.0 remain observable.
fn echo(input: &Input) -> String {
    use hya_bus::serde_json::json;
    let b = &input.begin;
    assert!(b.sync.is_none());
    let raw = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let tools = input
        .prompt
        .tools
        .iter()
        .map(|t| {
            json!([
                t.name,
                t.description,
                raw(&t.input_schema_json),
                t.output_schema_json.as_deref().map(raw)
            ])
        })
        .collect::<Vec<_>>();
    let units = input
        .units
        .iter()
        .map(|u| {
            let batches = u
                .messages
                .iter()
                .map(|m| {
                    let parts = m
                        .parts
                        .iter()
                        .map(|p| match p {
                            Part::Text(s) => json!(["text", s]),
                            Part::Reasoning(s) => json!(["reasoning", s]),
                            Part::Media(m, s) => json!(["media", m.media_type, m.filename, s]),
                            Part::Tool(c, o) => {
                                let value = match o {
                                    Outcome::Pending => json!(null),
                                    Outcome::Json(b) => json!(["json", raw(b)]),
                                    Outcome::Error(s) => json!(["error", s]),
                                    Outcome::Text(s) => json!(["text", s]),
                                };
                                json!([
                                    "tool",
                                    c.name,
                                    c.state,
                                    raw(&c.input_json),
                                    c.error_value_json.as_deref().map(raw),
                                    c.time_ms,
                                    value
                                ])
                            }
                        })
                        .collect::<Vec<_>>();
                    json!([
                        m.layout.origin,
                        m.layout.role,
                        m.layout.batch,
                        m.layout.result_refs,
                        parts
                    ])
                })
                .collect::<Vec<_>>();
            json!([
                u.info.unit_ref,
                u.info.kind,
                u.info.required,
                u.info.estimated_tokens,
                batches
            ])
        })
        .collect::<Vec<_>>();
    json!([
        b.model,
        b.max_context,
        b.overhead_tokens,
        b.reserved_output_tokens,
        input.prompt.system,
        tools,
        units
    ])
    .to_string()
}

pub(super) fn build(input: &Input) -> Result<Plan, CallError> {
    let Some((active, history)) = input.units.split_last() else {
        return Ok(Plan::Preserve);
    };
    if active.info.kind() != Kind::ActiveTurn
        || !active.info.required
        || input.begin.model.is_empty()
        || input.units.iter().any(|u| u.info.estimated_tokens == 0)
    {
        return Err(STATUS_INTERNAL.into());
    }
    let items = match first(active).unwrap_or_default() {
        "echo context" => vec![note(&echo(input), vec![]), keep(active)],
        "find lime" => {
            let [a, b] = history else {
                return Err(STATUS_INTERNAL.into());
            };
            let (first, second) = if first(a) == Some("lime") {
                (a, b)
            } else {
                (b, a)
            };
            vec![
                keep(first),
                keep(second),
                note("combined", vec![a.info.unit_ref, b.info.unit_ref]),
                note("local", vec![]),
                keep(active),
            ]
        }
        "check media" => {
            let parts = &active.messages[0].parts;
            if !parts.iter().any(|p| {
                matches!(p, Part::Media(m, data)
                if m.media_type == "image/png" && m.filename.as_deref() == Some("sample.png")
                    && data.ends_with("iVBORw0KGgpwMjc="))
            }) {
                return Err(STATUS_INTERNAL.into());
            }
            vec![note("media received", vec![]), keep(active)]
        }
        "verify large" => {
            let large = history.first().and_then(first).ok_or(STATUS_INTERNAL)?;
            if large.len() != 17_000_003
                || !large.ends_with("終")
                || !large.as_bytes()[..17_000_000].iter().all(|b| *b == b'x')
            {
                return Err(STATUS_INTERNAL.into());
            }
            vec![
                note("large received", vec![history[0].info.unit_ref]),
                keep(active),
            ]
        }
        "check tools" => {
            if input.prompt.system.is_empty()
                || input.prompt.tools.is_empty()
                || input.prompt.tools.iter().any(|tool| {
                    tool.name.is_empty()
                        || hya_bus::serde_json::from_slice::<hya_bus::serde_json::Value>(
                            &tool.input_schema_json,
                        )
                        .is_err()
                })
            {
                return Err(STATUS_INTERNAL.into());
            }
            if active.messages.len() == 1 {
                return Ok(Plan::Preserve);
            }
            let tool = active.messages.iter().flat_map(|m| m.parts.iter()).any(|p| {
                matches!(p, Part::Tool(call, Outcome::Error(message)) if call.name == "missing" && call.input_json == br#"{"n":1}"# && !message.is_empty())
            });
            if !tool {
                return Err(STATUS_INTERNAL.into());
            }
            vec![note("tool received", vec![]), keep(active)]
        }
        "bad ref" => vec![Item::Use(Use {
            unit_ref: 0,
            limits: vec![],
        })],
        "duplicate" => vec![keep(active), keep(active)],
        "omit" => vec![],
        "fail build" => return Err(STATUS_INTERNAL.into()),
        "note" => vec![note("extra", vec![]), keep(active)],
        _ => return Ok(Plan::Preserve),
    };
    Ok(Plan::Compose(items))
}
