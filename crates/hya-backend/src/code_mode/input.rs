use crate::tool::ToolError;
use oxc_syntax::identifier::is_white_space;
use serde::Serialize;
use serde_json::{Value, json};

const NAME: &str = "^[a-z0-9][a-z0-9-]{0,63}$";
const FORMS: &str = "{script: string, args?: object, save_as?: string}, {run: string, args?: object}, {list: true}, or {show: string}";

pub(crate) enum Input {
    Inline {
        script: String,
        args: Value,
        save_as: Option<String>,
    },
    Run {
        name: String,
        args: Value,
    },
    List,
    Show(String),
}

impl Input {
    pub(crate) fn parse(input: &Value) -> Result<Self, ToolError> {
        let invalid = || ToolError::Input(format!("run input must be exactly one of {FORMS}"));
        let obj = input.as_object().ok_or_else(invalid)?;
        let keys_are = |allowed: &[&str]| obj.keys().all(|key| allowed.contains(&key.as_str()));
        let args = match obj.get("args") {
            Some(value) if value.is_object() => value.clone(),
            Some(_) => return Err(invalid()),
            None => json!({}),
        };
        let name = |key: &str| {
            obj.get(key)
                .map(|value| {
                    value
                        .as_str()
                        .filter(|name| valid_name(name))
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            ToolError::Input(format!("{key} must match {NAME}; forms: {FORMS}"))
                        })
                })
                .transpose()
        };
        if let Some(script) = input["script"].as_str()
            && keys_are(&["script", "args", "save_as"])
        {
            return Ok(Self::Inline {
                script: script.into(),
                args,
                save_as: name("save_as")?,
            });
        }
        if obj.len() == 1 && input["list"] == true {
            return Ok(Self::List);
        }
        if input["run"].is_string()
            && keys_are(&["run", "args"])
            && let Some(name) = name("run")?
        {
            return Ok(Self::Run { name, args });
        }
        if input["show"].is_string()
            && obj.len() == 1
            && let Some(name) = name("show")?
        {
            return Ok(Self::Show(name));
        }
        Err(invalid())
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    let allowed = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    name.len() <= 64
        && name.bytes().next().is_some_and(allowed)
        && name.bytes().all(|byte| allowed(byte) || byte == b'-')
}

pub(crate) fn schema() -> Value {
    let name = json!({"type": "string", "pattern": NAME});
    json!({
        "type": "object",
        "oneOf": [
            {"type": "object", "properties": {"script": {"type":"string"}, "args": {"type":"object"}, "save_as": name}, "required": ["script"], "additionalProperties": false},
            {"type": "object", "properties": {"run": name, "args": {"type":"object"}}, "required": ["run"], "additionalProperties": false},
            {"type": "object", "properties": {"list": {"const": true}}, "required": ["list"], "additionalProperties": false},
            {"type": "object", "properties": {"show": name}, "required": ["show"], "additionalProperties": false}
        ]
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Options {
    pub(crate) timeout_ms: u64,
    pub(crate) max_output_chars: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            timeout_ms: 1_800_000,
            max_output_chars: 3000,
        }
    }
}

pub(crate) fn options_payload(line: &str) -> Option<&str> {
    let whitespace = |ch| is_white_space(ch) || matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    line.trim_start_matches(whitespace)
        .strip_prefix("//")?
        .trim_start_matches(whitespace)
        .strip_prefix("@options")?
        .trim_start_matches(whitespace)
        .strip_prefix(':')
}

pub(crate) fn bounded_integer(value: &Value, max: u64, field: &str) -> Result<u64, String> {
    value
        .as_f64()
        .filter(|n| n.fract() == 0.0 && *n >= 1.0 && *n <= max as f64)
        .map(|n| n as u64)
        .ok_or_else(|| format!("{field} must be an integer in 1..={max}"))
}

impl Options {
    pub(crate) fn parse(script: &str) -> Result<Self, String> {
        let mut lines = script.split('\n');
        let first = lines.next().and_then(options_payload);
        if lines.any(|line| options_payload(line).is_some()) {
            return Err("@options must appear only on the first line".into());
        }
        let mut options = Self::default();
        if let Some(raw) = first {
            let parsed: Value = serde_json::from_str(raw).map_err(|error| error.to_string())?;
            let obj = parsed.as_object().ok_or("@options must be a JSON object")?;
            if let Some(key) = obj
                .keys()
                .find(|key| !["timeout_ms", "max_output_chars"].contains(&key.as_str()))
            {
                return Err(format!("unknown @options key: {key}"));
            }
            if let Some(value) = obj.get("timeout_ms") {
                options.timeout_ms = bounded_integer(value, 3_000_000, "timeout_ms")?;
            }
            if let Some(value) = obj.get("max_output_chars") {
                options.max_output_chars =
                    bounded_integer(value, 3600, "max_output_chars")? as usize;
            }
        }
        Ok(options)
    }
}
