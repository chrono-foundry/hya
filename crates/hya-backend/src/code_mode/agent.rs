use crate::tool::{NestedAgentRunOutcome, NestedAgentRunRequest};
use serde_json::{Map, Value, json};

pub(crate) const KEYS: &[&str] = &[
    "agent",
    "prompt",
    "description",
    "result",
    "model",
    "effort",
    "timeout_secs",
];
pub(crate) const REQUIRED: &[&str] = &["agent", "prompt"];

pub(crate) fn nonempty<'a>(value: &'a Value, field: &str) -> Result<&'a str, String> {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| format!("{field} must be a non-empty string"))
}

pub(crate) fn prepare(input: &Value) -> Result<NestedAgentRunRequest, String> {
    let obj = input
        .as_object()
        .ok_or("agents.run requires an argument object")?;
    let original = nonempty(&input["prompt"], "agents.run prompt")?;
    let agent = nonempty(&input["agent"], "agents.run agent")?.to_owned();
    let mut prompt = original.to_owned();
    if let Some(result) = obj.get("result") {
        let fields = result
            .as_object()
            .ok_or("agents.run result must map field names to descriptions")?;
        prompt.push_str("\n\nEnd your report with one final line of the form RESULT: {...} — a single-line JSON object with exactly these fields:");
        for (field, description) in fields {
            let description = nonempty(description, "agents.run result description")?;
            prompt.push_str(&format!("\n- {field}: {description}"));
        }
    }
    let timeout = match obj.get("timeout_secs") {
        None => 600,
        Some(value) => value
            .as_f64()
            .filter(|n| (0.0..=1800.0).contains(n))
            .map(|n| n.ceil() as u64)
            .ok_or("agents.run timeout_secs must be in 0..=1800")?,
    };
    let optional_string = |key: &str| match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("agents.run {key} must be a string")),
    };
    Ok(NestedAgentRunRequest {
        agent,
        prompt,
        description: Some(
            optional_string("description")?
                .unwrap_or_else(|| crate::code_mode::trace::head(original, 80).to_owned()),
        ),
        model: optional_string("model")?,
        effort: optional_string("effort")?,
        timeout_secs: Some(timeout),
    })
}

fn result_fields(report: &str, requested: Option<&Map<String, Value>>) -> Option<Value> {
    let line = report.rsplit('\n').find_map(|line| {
        let stripped = line.strip_prefix('[').and_then(|line| {
            let (tag, rest) = line.split_once(']')?;
            (!tag.is_empty()).then(|| rest.trim_start())
        });
        stripped.unwrap_or(line).strip_prefix("RESULT:")
    })?;
    let result: Value = serde_json::from_str(line.trim()).ok()?;
    let fields = result.as_object()?;
    requested
        .is_none_or(|requested| requested.keys().all(|key| fields.contains_key(key)))
        .then_some(result)
}

pub(crate) fn output(outcome: NestedAgentRunOutcome, input: &Value) -> Value {
    let status = match outcome.status.as_str() {
        status @ ("done" | "failed" | "cancelled" | "timeout") => status,
        _ => "failed",
    };
    json!({
        "handle": outcome.handle, "session": outcome.session, "status": status,
        "report": outcome.report, "result": result_fields(&outcome.report, input["result"].as_object()),
    })
}
