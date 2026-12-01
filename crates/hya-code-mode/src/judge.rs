use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{agent::nonempty, input::bounded_integer};

pub(crate) const KEYS: &[&str] = &["state", "questions"];

/// Resolved settings for the Jev classification endpoint.
#[derive(Clone, Debug)]
pub struct JudgeConfig {
    /// URL for the Jev POST request.
    pub endpoint: String,
    /// Jev model identifier.
    pub model: String,
    /// Bearer credential for the endpoint.
    pub api_key: SecretString,
    /// Request deadline in milliseconds.
    pub timeout_ms: u64,
}

impl JudgeConfig {
    /// Jev endpoint used when configuration omits the URL.
    pub const DEFAULT_ENDPOINT: &'static str = "https://api.typesafe.ai/v1/systemone";
    /// Jev model used when configuration omits the model.
    pub const DEFAULT_MODEL: &'static str = "jev-1.14.0";
    /// Request deadline used when configuration omits the timeout.
    pub const DEFAULT_TIMEOUT_MS: u64 = 20_000;
}

/// Resolves judge settings when a script invokes the classifier.
pub trait JudgeConfigResolver: Send + Sync {
    /// Return the current settings, absence of settings, or a configuration error.
    fn resolve(&self) -> Result<Option<JudgeConfig>, String>;
}

/// Where Code Mode obtains its optional classifier settings.
#[derive(Clone, Default)]
pub enum JudgeSource {
    /// Classification is disabled.
    #[default]
    None,
    /// Reuse already resolved settings.
    Static(JudgeConfig),
    /// Resolve settings on demand.
    Resolver(Arc<dyn JudgeConfigResolver>),
}

impl JudgeSource {
    fn resolve(&self) -> Result<Option<JudgeConfig>, String> {
        match self {
            Self::None => Ok(None),
            Self::Static(config) => Ok(Some(config.clone())),
            Self::Resolver(resolver) => resolver.resolve(),
        }
    }
}

/// HTTP boundary for the Jev classifier.
#[async_trait]
pub trait JudgeTransport: Send + Sync {
    /// POST a Jev request and return its HTTP status and response body.
    async fn post(
        &self,
        config: &JudgeConfig,
        body: Value,
        cancel: CancellationToken,
    ) -> Result<(u16, String), String>;
}

#[derive(Default)]
pub(crate) struct HttpTransport(OnceLock<Result<reqwest::Client, reqwest::Error>>);

#[async_trait]
impl JudgeTransport for HttpTransport {
    async fn post(
        &self,
        config: &JudgeConfig,
        body: Value,
        _cancel: CancellationToken,
    ) -> Result<(u16, String), String> {
        let client = self
            .0
            .get_or_init(|| reqwest::Client::builder().build())
            .as_ref()
            .map_err(|error| error.to_string())?;
        let response = client
            .post(&config.endpoint)
            .bearer_auth(config.api_key.expose_secret())
            .json(&body)
            .send()
            .await
            .map_err(|error| error.without_url().to_string())?;
        let status = response.status();
        let body = if status.is_success() {
            response
                .text()
                .await
                .map_err(|error| error.without_url().to_string())?
        } else {
            String::new()
        };
        Ok((status.as_u16(), body))
    }
}

/// Parse the legacy code-mode YAML mapping and resolve any absolute key file.
pub fn parse_judge_yaml_str(raw: &str) -> Result<Option<JudgeConfig>, String> {
    let config: Value = serde_norway::from_str(raw).map_err(|error| error.to_string())?;
    let config = config.as_object().ok_or("config must be a mapping")?;
    let Some(judge) = config.get("judge") else {
        return Ok(None);
    };
    let judge = judge.as_object().ok_or("judge must be a mapping")?;
    if let Some(key) = judge.keys().find(|key| {
        !["endpoint", "model", "api_key", "api_key_file", "timeout_ms"].contains(&key.as_str())
    }) {
        return Err(format!("unknown judge key: {key}"));
    }
    let key = match (judge.get("api_key"), judge.get("api_key_file")) {
        (Some(key), None) => key.clone(),
        (None, Some(path)) => {
            let path = Path::new(nonempty(path, "judge.api_key_file")?);
            if !path.is_absolute() {
                return Err("judge.api_key_file must be an absolute path".into());
            }
            Value::String(
                std::fs::read_to_string(path)
                    .map_err(|error| format!("{}: {error}", path.display()))?,
            )
        }
        _ => return Err("set exactly one of judge.api_key or judge.api_key_file".into()),
    };
    let string_setting = |key: &str, default: &str| match judge.get(key) {
        Some(value) => nonempty(value, &format!("judge.{key}")).map(str::to_owned),
        None => Ok(default.to_owned()),
    };
    Ok(Some(JudgeConfig {
        endpoint: string_setting("endpoint", JudgeConfig::DEFAULT_ENDPOINT)?,
        model: string_setting("model", JudgeConfig::DEFAULT_MODEL)?,
        api_key: SecretString::new(nonempty(&key, "judge.api_key")?.trim().to_owned()),
        timeout_ms: match judge.get("timeout_ms") {
            Some(value) => bounded_integer(value, 3_000_000, "judge.timeout_ms")?,
            None => JudgeConfig::DEFAULT_TIMEOUT_MS,
        },
    }))
}

/// Load the first legacy file containing judge settings and log its deprecation.
pub fn load_legacy_judge_yaml(paths: &[PathBuf]) -> Result<Option<(PathBuf, JudgeConfig)>, String> {
    for path in paths {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        if let Some(config) =
            parse_judge_yaml_str(&raw).map_err(|error| format!("{}: {error}", path.display()))?
        {
            tracing::warn!(path = %path.display(), "Code Mode judge config.yml is deprecated; use [tools.code.judge]");
            return Ok(Some((path.clone(), config)));
        }
    }
    Ok(None)
}

fn request(config: &JudgeConfig, input: &Value) -> Result<Value, String> {
    let error = "models.classify requires state and a non-empty questions mapping";
    let state = input.get("state").ok_or(error)?;
    let questions = input["questions"]
        .as_object()
        .filter(|q| !q.is_empty())
        .ok_or(error)?;
    let mut wire = Map::new();
    for (id, question) in questions {
        let obj = question
            .as_object()
            .ok_or_else(|| format!("question {id} must be an object"))?;
        nonempty(
            &question["instructions"],
            &format!("question {id}.instructions"),
        )?;
        let criteria = &question["criteria"];
        let mut encoded = question.clone();
        match question["type"].as_str() {
            Some("bool") => {
                if obj.contains_key("criteria") {
                    if !criteria.is_object() {
                        return Err(format!(
                            "question {id}.criteria must map true and false to descriptions"
                        ));
                    }
                    for label in ["true", "false"] {
                        nonempty(&criteria[label], &format!("question {id}.criteria.{label}"))?;
                    }
                }
                encoded["type"] = json!("noul");
            }
            Some("choice") => {
                let criteria = criteria
                    .as_object()
                    .filter(|c| !c.is_empty())
                    .ok_or_else(|| format!("question {id}.criteria must be a label mapping"))?;
                for value in criteria.values() {
                    nonempty(value, &format!("question {id}.criteria"))?;
                }
            }
            Some("score") => {
                let criteria = criteria
                    .as_array()
                    .filter(|c| !c.is_empty())
                    .ok_or_else(|| format!("question {id}.criteria must be a non-empty array"))?;
                for value in criteria {
                    nonempty(value, &format!("question {id}.criteria"))?;
                }
            }
            kind => {
                let kind = kind.map_or_else(
                    || obj.get("type").map_or("undefined".into(), Value::to_string),
                    str::to_owned,
                );
                return Err(format!("question {id}: unknown type {kind}"));
            }
        }
        wire.insert(id.clone(), encoded);
    }
    Ok(json!({"model": config.model, "state": state, "questions": wire}))
}

fn answers(body: &Value, questions: &Value) -> Result<Value, String> {
    let supplied = body["answers"]
        .as_object()
        .ok_or("Jev response has no answers mapping")?;
    let mut answers = Map::new();
    for (id, question) in questions.as_object().into_iter().flatten() {
        let answer = supplied
            .get(id)
            .filter(|value| value.is_object())
            .ok_or_else(|| format!("Jev response has no answer for {id}"))?;
        let probability = |value: &Value, field: &str| {
            value
                .as_f64()
                .filter(|n| (0.0..=1.0).contains(n))
                .ok_or_else(|| format!("invalid Jev {id}.{field}"))
        };
        let value = match question["type"].as_str() {
            Some("bool") => {
                if answer["type"] != "noul" {
                    return Err(format!("Jev answer {id} must be noul"));
                }
                probability(&answer["noul"], "noul")?;
                json!({"type":"bool", "probability": answer["noul"]})
            }
            Some("choice") => {
                let error = || format!("invalid Jev choice answer {id}");
                if answer["type"] != "choice"
                    || !answer["choice"]
                        .as_str()
                        .is_some_and(|name| question["criteria"].get(name).is_some())
                {
                    return Err(error());
                }
                for value in answer["probabilities"]
                    .as_object()
                    .ok_or_else(error)?
                    .values()
                {
                    probability(value, "probabilities")?;
                }
                probability(&answer["confidence"], "confidence")?;
                json!({"type":"choice", "choice":answer["choice"], "probabilities":answer["probabilities"], "confidence":answer["confidence"]})
            }
            _ => {
                let max = question["criteria"]
                    .as_array()
                    .map_or(0, |c| c.len().saturating_sub(1));
                if answer["type"] != "score"
                    || !answer["score"]
                        .as_f64()
                        .is_some_and(|n| (0.0..=max as f64).contains(&n))
                {
                    return Err(format!("invalid Jev score answer {id}"));
                }
                probability(&answer["confidence"], "confidence")?;
                json!({"type":"score", "score":answer["score"], "confidence":answer["confidence"]})
            }
        };
        answers.insert(id.clone(), value);
    }
    Ok(json!({"answers": answers}))
}

pub(crate) async fn classify(
    source: &JudgeSource,
    transport: &dyn JudgeTransport,
    input: &Value,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let config = source
        .resolve()
        .map_err(|error| format!("Invalid judge config: {error}"))?
        .ok_or(
            "No judge configured; set api_key or api_key_file under [tools.code.judge] in config.toml",
        )?;
    let body = request(&config, input)?;
    let request_cancel = cancel.child_token();
    let _cancel_on_exit = request_cancel.clone().drop_guard();
    let (status, body) = tokio::time::timeout(
        Duration::from_millis(config.timeout_ms),
        transport.post(&config, body, request_cancel),
    )
    .await
    .map_err(|_| format!("Jev request timed out after {} ms", config.timeout_ms))??;
    if !(200..300).contains(&status) {
        return Err(format!("Jev request failed: HTTP {status}"));
    }
    let body = serde_json::from_str(&body).map_err(|error| error.to_string())?;
    answers(&body, &input["questions"])
}
