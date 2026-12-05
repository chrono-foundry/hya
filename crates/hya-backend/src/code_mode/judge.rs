use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::code_mode::agent::nonempty;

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

/// Resolves classifier settings when a script invokes the judge; `None` disables it.
pub type JudgeSource = Option<Arc<dyn Fn() -> Result<Option<JudgeConfig>, String> + Send + Sync>>;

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
        .as_ref()
        .map_or(Ok(None), |resolve| resolve())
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
