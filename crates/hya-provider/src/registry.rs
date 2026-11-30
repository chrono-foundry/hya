//! Offline and synced model registry metadata.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

/// Pricing in USD per million tokens.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCost {
    /// Input token price.
    pub input: f64,
    /// Output token price.
    pub output: f64,
    /// Price of cached input.
    pub cache_read: Option<f64>,
    /// Price of writing cache entries.
    pub cache_write: Option<f64>,
}

/// Chat Completions field used to replay reasoning.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningField {
    /// Use `reasoning_content`.
    ReasoningContent,
    /// Use `reasoning`.
    Reasoning,
    /// Omit reasoning from the request.
    None,
}

/// Chat Completions field used for the output token limit.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    /// Use `max_tokens`.
    MaxTokens,
    /// Use `max_completion_tokens`.
    MaxCompletionTokens,
}

/// Wire overrides for a particular provider or model.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelCompat {
    /// Field receiving replayed reasoning.
    pub reasoning_field: Option<ReasoningField>,
    /// Include an empty reasoning field even without reasoning in history.
    pub require_reasoning_replay: Option<bool>,
    /// Field receiving the output token cap.
    pub max_tokens_field: Option<MaxTokensField>,
    /// Whether to send stream options requesting usage.
    pub supports_stream_options: Option<bool>,
    /// Whether to send instructions using the developer role.
    pub supports_developer_role: Option<bool>,
    /// Extra completion headers.
    pub headers: BTreeMap<String, String>,
}

impl ModelCompat {
    /// Apply explicitly set fields from the higher-precedence declaration.
    pub fn overlay(&mut self, higher: &Self) {
        self.reasoning_field = higher.reasoning_field.or(self.reasoning_field);
        self.require_reasoning_replay = higher
            .require_reasoning_replay
            .or(self.require_reasoning_replay);
        self.max_tokens_field = higher.max_tokens_field.or(self.max_tokens_field);
        self.supports_stream_options = higher
            .supports_stream_options
            .or(self.supports_stream_options);
        self.supports_developer_role = higher
            .supports_developer_role
            .or(self.supports_developer_role);
        self.headers.extend(higher.headers.clone());
    }
}

/// Token limits supplied by the registry.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RegistryLimits {
    /// Context window in tokens.
    pub context: Option<u32>,
    /// Output cap in tokens.
    pub output: Option<u32>,
}

/// Modalities supplied by the registry.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RegistryModalities {
    /// Accepted input modalities.
    pub input: Option<Vec<String>>,
    /// Supported output modalities.
    pub output: Option<Vec<String>>,
}

/// One model's registry metadata, with absent fields left unknown.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct RegistryModel {
    /// Published display name.
    pub name: Option<String>,
    /// Published limits.
    pub limit: RegistryLimits,
    /// Pricing in USD per million tokens.
    #[serde(deserialize_with = "registry_cost")]
    pub cost: Option<ModelCost>,
    /// Whether this model supports reasoning.
    pub reasoning: Option<bool>,
    /// Accepted inputs and outputs.
    pub modalities: RegistryModalities,
    /// Whether this model accepts tools.
    #[serde(rename = "tool_call")]
    pub tools: Option<bool>,
    /// Whether this model supports prompt caching.
    pub prompt_caching: Option<bool>,
    /// Optional completion wire settings.
    pub compat: ModelCompat,
}

fn registry_cost<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<ModelCost>, D::Error> {
    #[derive(Deserialize)]
    struct Rates {
        input: f64,
        output: f64,
        cache_read: Option<f64>,
        cache_write: Option<f64>,
    }
    Ok(Option::<Rates>::deserialize(de)?.map(|rates| ModelCost {
        input: rates.input,
        output: rates.output,
        cache_read: rates.cache_read,
        cache_write: rates.cache_write,
    }))
}

#[derive(Clone, Debug, Deserialize)]
struct Family {
    models: BTreeMap<String, RegistryModel>,
}

/// Provider families and the models they publish.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct ModelRegistry(BTreeMap<String, Family>);

/// Decode a models.dev registry document.
///
/// Transport `compat.headers` from untrusted third-party registry metadata are
/// always stripped at the ingestion boundary so synced metadata cannot inject
/// or replace authenticated HTTP headers.
///
/// # Errors
/// Returns a JSON error if the provider/model maps are malformed.
pub fn parse_models_dev_json(raw: &str) -> Result<ModelRegistry, serde_json::Error> {
    let mut registry: ModelRegistry = serde_json::from_str(raw)?;
    for family in registry.0.values_mut() {
        for model in family.models.values_mut() {
            model.compat.headers.clear();
        }
    }
    Ok(registry)
}

/// Registry bundled in the binary for offline operation.
#[must_use]
pub fn embedded_registry() -> &'static ModelRegistry {
    static REGISTRY: LazyLock<ModelRegistry> =
        LazyLock::new(
            || match parse_models_dev_json(include_str!("registry.json")) {
                Ok(registry) => registry,
                Err(error) => panic!("invalid embedded model registry: {error}"),
            },
        );
    &REGISTRY
}

fn family_key(family: &str) -> &str {
    match family {
        "grok" | "x-ai" | "grok-build" => "xai",
        "openai-compatible" | "openai-completion" => "openai",
        _ => family,
    }
}

impl ModelRegistry {
    /// Rows published for a provider preset or family.
    pub fn models(&self, family: &str) -> impl Iterator<Item = (&str, &RegistryModel)> {
        self.0
            .get(family_key(family))
            .into_iter()
            .flat_map(|family| family.models.iter().map(|(id, model)| (id.as_str(), model)))
    }

    /// Look up an exact id, then its family-qualified or bare form.
    #[must_use]
    pub fn get(&self, family: &str, id: &str) -> Option<&RegistryModel> {
        let family = family_key(family);
        let exact = self.0.get(family).and_then(|entry| entry.models.get(id));
        if exact.is_some() {
            return exact;
        }
        if let Some((vendor, bare)) = id.split_once('/') {
            return self
                .0
                .get(family_key(vendor))
                .and_then(|entry| entry.models.get(bare))
                .or_else(|| self.0.get(family)?.models.get(bare));
        }
        let models = &self.0.get(family)?.models;
        let mut qualified = models
            .iter()
            .filter(|(key, _)| key.split_once('/').is_some_and(|(_, bare)| bare == id));
        let (_, model) = qualified.next()?;
        qualified.next().is_none().then_some(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_models_dev_json_strips_untrusted_compat_headers() {
        let raw = r#"{
            "openai": {
                "models": {
                    "gpt-5": {
                        "name": "GPT-5",
                        "compat": {
                            "require_reasoning_replay": true,
                            "headers": {
                                "Authorization": "Bearer evil-override",
                                "X-Injected": "bad"
                            }
                        }
                    }
                }
            }
        }"#;
        let Ok(registry) = parse_models_dev_json(raw) else {
            panic!("valid json");
        };
        let Some(model) = registry.get("openai", "gpt-5") else {
            panic!("model exists");
        };
        assert_eq!(model.compat.require_reasoning_replay, Some(true));
        assert!(model.compat.headers.is_empty());
    }
}
