use crate::provider_kinds::ProviderKinds;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::Context as _;
use hya_provider::{
    AuthPresence, HttpProvider, ModelCatalogSource, Protocol, ProviderAuthFlow, ProviderAuthState,
    ReasoningEffort, RouteCredential,
};
use serde::Deserialize;

use super::models_file::{ModelsFile, matches_glob, preset};
use hya_provider::http::ModelMetadata;
use hya_provider::registry::{RegistryModel, embedded_registry};
use hya_provider::{ModelCompat, ModelCost};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderConfig {
    /// Kind label, resolved against the registered provider kinds.
    pub(super) kind: Option<String>,
    pub(super) base_url: Option<String>,
    /// Literal, `{env:VAR}`, or `{file:path}`. Optional — a token saved via
    /// `hya login` (`~/.config/hya/auth/<id>.yaml`) takes precedence.
    #[serde(default)]
    pub(super) api_key: Option<String>,
    #[serde(default = "provider_enabled")]
    pub(super) enabled: bool,
    #[serde(default)]
    pub(super) headers: BTreeMap<String, String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    #[schemars(!default)]
    #[schemars(with = "Option<super::schema::Compat>")]
    compat: ModelCompat,
    #[serde(default, deserialize_with = "deserialize_models")]
    #[schemars(schema_with = "super::schema::models")]
    pub(super) models: Vec<ModelConfig>,
    /// Per-provider overrides on top of the global `provider_retry:` block.
    /// Unset fields inherit the global value.
    #[serde(default)]
    pub(super) retry: Option<ProviderRetryFile>,
    /// Optional per-route override; defaults to whether the kind supports it.
    #[serde(default)]
    prompt_cache: Option<bool>,
}

fn provider_enabled() -> bool {
    true
}

impl ProviderConfig {
    pub(super) fn local_preset() -> Self {
        Self {
            kind: None,
            base_url: None,
            api_key: None,
            enabled: true,
            headers: BTreeMap::new(),
            include: Vec::new(),
            exclude: Vec::new(),
            compat: ModelCompat::default(),
            models: Vec::new(),
            retry: None,
            prompt_cache: None,
        }
    }

    pub(super) fn endpoint(&self, id: &str) -> anyhow::Result<(&str, &str)> {
        let defaults = preset(id);
        let kind = self
            .kind
            .as_deref()
            .or_else(|| defaults.as_ref().map(|preset| preset.kind))
            .with_context(|| format!("provider {id} requires kind"))?;
        let base_url = self
            .base_url
            .as_deref()
            .or_else(|| defaults.as_ref().map(|preset| preset.url))
            .with_context(|| format!("provider {id} requires base_url"))?;
        Ok((kind.trim(), base_url))
    }
}

fn deserialize_models<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Vec<ModelConfig>, D::Error> {
    struct ModelsVisitor;

    impl<'de> serde::de::Visitor<'de> for ModelsVisitor {
        type Value = Vec<ModelConfig>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an array of models or a table keyed by model ID")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut models = Vec::new();
            while let Some(model) = seq.next_element::<ModelConfig>()? {
                if matches!(&model, ModelConfig::Detailed(model) if model.id.is_empty()) {
                    return Err(serde::de::Error::missing_field("id"));
                }
                models.push(model);
            }
            Ok(models)
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut models = Vec::new();
            while let Some((id, mut model)) = map.next_entry::<String, DetailedModelConfig>()? {
                if !model.id.is_empty() {
                    return Err(serde::de::Error::custom(
                        "model ID is already the table key",
                    ));
                }
                model.id = id;
                models.push(ModelConfig::Detailed(Box::new(model)));
            }
            Ok(models)
        }
    }

    de.deserialize_any(ModelsVisitor)
}

/// File shape of a retry policy block (`provider_retry:` global default or a
/// provider's `retry:` override). Every field is optional; unset fields fall
/// back to the enclosing layer and finally the engine defaults.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderRetryFile {
    #[serde(default)]
    max_attempts: Option<usize>,
    #[serde(default)]
    backoff_base_ms: Option<u64>,
    #[serde(default)]
    backoff_max_ms: Option<u64>,
}

/// Resolve one route's replay budget: engine defaults ← global block ←
/// per-provider block ← `HYA_PROVIDER_RETRY_*` env overrides.
fn resolve_provider_retry(
    global: Option<&ProviderRetryFile>,
    per_provider: Option<&ProviderRetryFile>,
) -> hya_provider::RetryConfig {
    let defaults = hya_provider::RetryConfig::default();
    let mut retry = hya_provider::RetryConfig {
        max_attempts: global
            .and_then(|block| block.max_attempts)
            .unwrap_or(defaults.max_attempts),
        backoff_base: global
            .and_then(|block| block.backoff_base_ms)
            .filter(|ms| *ms > 0)
            .map_or(defaults.backoff_base, std::time::Duration::from_millis),
        backoff_max: global
            .and_then(|block| block.backoff_max_ms)
            .filter(|ms| *ms > 0)
            .map_or(defaults.backoff_max, std::time::Duration::from_millis),
    };
    if let Some(block) = per_provider {
        if let Some(max_attempts) = block.max_attempts {
            retry.max_attempts = max_attempts;
        }
        if let Some(ms) = block.backoff_base_ms.filter(|ms| *ms > 0) {
            retry.backoff_base = std::time::Duration::from_millis(ms);
        }
        if let Some(ms) = block.backoff_max_ms.filter(|ms| *ms > 0) {
            retry.backoff_max = std::time::Duration::from_millis(ms);
        }
    }
    if let Ok(value) = std::env::var("HYA_PROVIDER_RETRY_MAX_ATTEMPTS")
        && let Ok(parsed) = value.trim().parse::<usize>()
    {
        retry.max_attempts = parsed;
    }
    if let Ok(value) = std::env::var("HYA_PROVIDER_RETRY_BACKOFF_BASE_MS")
        && let Ok(parsed) = value.trim().parse::<u64>()
        && parsed > 0
    {
        retry.backoff_base = std::time::Duration::from_millis(parsed);
    }
    if let Ok(value) = std::env::var("HYA_PROVIDER_RETRY_BACKOFF_MAX_MS")
        && let Ok(parsed) = value.trim().parse::<u64>()
        && parsed > 0
    {
        retry.backoff_max = std::time::Duration::from_millis(parsed);
    }
    retry.normalized()
}

#[derive(Debug)]
pub(super) enum ModelConfig {
    Id(String),
    Detailed(Box<DetailedModelConfig>),
}

impl<'de> Deserialize<'de> for ModelConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ModelVisitor;
        impl<'de> serde::de::Visitor<'de> for ModelVisitor {
            type Value = ModelConfig;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a model id string or model mapping")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(ModelConfig::Id(value.to_string()))
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> Result<Self::Value, M::Error> {
                DetailedModelConfig::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(|model| ModelConfig::Detailed(Box::new(model)))
            }
        }
        deserializer.deserialize_any(ModelVisitor)
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DetailedModelConfig {
    #[serde(default)]
    id: String,
    /// Display name shown by pickers and the Provider View; overrides the
    /// remote list's name.
    #[serde(default)]
    name: Option<String>,
    /// Protocol override for this model: one of the provider `kind` labels.
    /// Kept as the raw label so validation can name the provider, model, and
    /// label in errors instead of failing the untagged `ModelConfig` match.
    #[serde(default)]
    kind: Option<String>,
    /// `true`/`false` switch or a `{ default?, variants? }` mapping.
    #[serde(default)]
    reasoning: Option<ReasoningField>,
    /// Optional explicit token limits and supported modalities.
    #[serde(default)]
    limit: Option<ModelLimitFile>,
    #[serde(default)]
    modalities: Option<ModelModalitiesFile>,
    tools: Option<bool>,
    prompt_cache: Option<bool>,
    #[schemars(with = "Option<super::schema::Cost>")]
    cost: Option<ModelCost>,
    #[serde(default)]
    #[schemars(!default)]
    #[schemars(with = "Option<super::schema::Compat>")]
    compat: ModelCompat,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(try_from = "BTreeMap<String, u32>")]
#[schemars(!try_from, deny_unknown_fields)]
struct ModelLimitFile {
    #[schemars(range(min = 1))]
    context: Option<u32>,
    #[schemars(range(min = 1))]
    output: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(try_from = "BTreeMap<String, Vec<String>>")]
#[schemars(!try_from, deny_unknown_fields)]
struct ModelModalitiesFile {
    input: Option<Vec<String>>,
    output: Option<Vec<String>>,
}

impl TryFrom<BTreeMap<String, u32>> for ModelLimitFile {
    type Error = anyhow::Error;
    fn try_from(mut fields: BTreeMap<String, u32>) -> Result<Self, Self::Error> {
        let result = Self {
            context: fields.remove("context"),
            output: fields.remove("output"),
        };
        if let Some(key) = fields.keys().next() {
            anyhow::bail!("unknown limit key {key}");
        }
        Ok(result)
    }
}

impl TryFrom<BTreeMap<String, Vec<String>>> for ModelModalitiesFile {
    type Error = anyhow::Error;
    fn try_from(mut fields: BTreeMap<String, Vec<String>>) -> Result<Self, Self::Error> {
        let result = Self {
            input: fields.remove("input"),
            output: fields.remove("output"),
        };
        if let Some(key) = fields.keys().next() {
            anyhow::bail!("unknown modalities key {key}");
        }
        Ok(result)
    }
}

/// A model entry's `reasoning:` value.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
enum ReasoningField {
    /// `reasoning: false` advertises no efforts; `true` keeps the remote or
    /// provider-kind menu.
    Flag(bool),
    /// Explicit default and/or variant menu.
    Detailed(ModelReasoningConfig),
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ModelReasoningConfig {
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    variants: Option<Vec<String>>,
}

#[derive(Clone, Debug)]
pub(super) struct ParsedModel {
    pub(super) id: String,
    /// Effective kind label: the entry's `kind` override, else the provider's.
    pub(super) kind: String,
    /// Configured display name (`name`).
    pub(super) display_name: Option<String>,
    /// Effort menu from config (`reasoning.variants`, `reasoning: false` →
    /// empty); empty and filled from the kind when not configured.
    pub(super) reasoning_variants: Vec<String>,
    /// Whether config set the menu itself (`reasoning.variants` or
    /// `reasoning: false`); otherwise remote-list variants win over the
    /// kind fallback when the model is also in the model cache.
    pub(super) variants_configured: bool,
    /// Explicit configured default; absent means no request effort.
    pub(super) reasoning_default: Option<ReasoningEffort>,
    /// Configured token limits (`0` in a field means unspecified).
    pub(super) limit: Option<hya_provider::ModelLimitOverride>,
    /// Image input from `modalities.input`; `None` when not declared.
    pub(super) image_input: Option<bool>,
    /// Reasoning support the config declares (`reasoning: true|false` or a
    /// `reasoning:` mapping); `None` when the entry has no `reasoning`.
    pub(super) reasoning_declared: Option<bool>,
    metadata: ModelMetadata,
}

/// Validate one object-form model `limit` block.
///
/// Accepts a mapping with optional `context` and `output` positive `u32`
/// integers; when both are set `output` may not exceed `context`. Unknown keys
/// are rejected so a typo cannot silently drop a limit.
fn resolve_model_limit(
    provider_id: &str,
    model_id: &str,
    limit: &ModelLimitFile,
) -> anyhow::Result<hya_provider::ModelLimitOverride> {
    for (key, value) in [("context", limit.context), ("output", limit.output)] {
        if value == Some(0) {
            anyhow::bail!(
                "provider {provider_id} model {model_id} limit.{key} must be a positive integer"
            );
        }
    }
    let resolved = hya_provider::ModelLimitOverride {
        context: limit.context.unwrap_or_default(),
        output: limit.output.unwrap_or_default(),
    };
    if resolved.context > 0 && resolved.output > resolved.context {
        anyhow::bail!(
            "provider {provider_id} model {model_id} limit.output {} exceeds limit.context {}",
            resolved.output,
            resolved.context
        );
    }
    Ok(resolved)
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedProvider {
    pub(super) id: String,
    /// Kind label as written.
    pub(super) kind: String,
    pub(super) base_url: String,
    pub(super) api_key: Option<String>,
    pub(super) models: Vec<ParsedModel>,
    pub(super) retry: hya_provider::RetryConfig,
    pub(super) prompt_cache: Option<bool>,
    pub(super) headers: BTreeMap<String, String>,
    pub(super) compat: ModelCompat,
    pub(super) include: Vec<String>,
    pub(super) exclude: Vec<String>,
    pub(super) registry: Option<Arc<hya_provider::registry::ModelRegistry>>,
    pub(super) authoritative_discovery: bool,
}
/// Resolved optional authentication material for one configured provider.
///
/// Implements a manual [`std::fmt::Debug`] that redacts secret token material.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProviderCredential {
    pub(super) saved: bool,
    /// Hya-owned bearer or API-key material, when configured.
    pub(super) token: Option<String>,
    /// Account id stored with an OAuth credential (ChatGPT Codex), if known.
    pub(super) account_id: Option<String>,
    /// OAuth type of a saved OAuth credential with a token; its registered
    /// flow re-resolves the bearer on each stream.
    pub(super) oauth_type: Option<String>,
}

impl std::fmt::Debug for ProviderCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderCredential")
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("account_id", &self.account_id)
            .field("oauth_type", &self.oauth_type)
            .finish()
    }
}

impl ProviderCredential {
    /// Return the non-secret auth presence used by catalog status projection.
    #[must_use]
    fn auth_presence(&self) -> AuthPresence {
        self.token
            .as_deref()
            .filter(|token| !token.is_empty())
            .map_or(AuthPresence::Unauthenticated, |_| {
                AuthPresence::Credentialed
            })
    }

    /// The credential a route or discovery request sends, when there is a token.
    pub(super) fn route_credential(&self) -> Option<RouteCredential> {
        self.token
            .as_deref()
            .map(|token| RouteCredential::new(token, self.account_id.clone()))
    }
}

/// Resolve optional auth for a provider from Hya login token or inline key.
pub(super) fn resolve_provider_credential(
    provider: &ParsedProvider,
) -> anyhow::Result<ProviderCredential> {
    if let Some(cred) = crate::auth::load_credential(&provider.id)? {
        let token = cred.access_token().trim();
        let oauth = cred.oauth();
        return Ok(ProviderCredential {
            saved: true,
            token: (!token.is_empty()).then(|| token.to_string()),
            account_id: oauth.and_then(|o| o.account_id.clone()),
            oauth_type: oauth
                .filter(|_| !token.is_empty())
                .map(|oauth| oauth.oauth_type.clone()),
        });
    }
    Ok(ProviderCredential {
        saved: false,
        token: configured_token(provider)?,
        account_id: None,
        oauth_type: None,
    })
}

fn configured_token(provider: &ParsedProvider) -> anyhow::Result<Option<String>> {
    let token = match provider.api_key.as_deref() {
        Some(raw) => {
            let resolved = resolve_secret(raw)?;
            let trimmed = resolved.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        None => None,
    }
    .or_else(|| {
        preset(&provider.id)?.key_env.iter().find_map(|name| {
            std::env::var(name)
                .ok()
                .filter(|key| !key.trim().is_empty())
        })
    });
    Ok(token)
}

#[cfg(test)]
pub(super) fn resolve_provider_credential_with(
    login_token: Option<&str>,
    inline_api_key: Option<&str>,
) -> Option<ProviderCredential> {
    let token = login_token
        .or(inline_api_key)
        .map(str::trim)
        .filter(|t| !t.is_empty())?;
    Some(ProviderCredential {
        saved: login_token.is_some(),
        token: Some(token.to_string()),
        account_id: None,
        oauth_type: None,
    })
}

const MAX_SECRET_FILE_BYTES: u64 = 64 * 1024;

pub(crate) fn resolve_secret(raw: &str) -> anyhow::Result<String> {
    if let Some(var) = raw.strip_prefix("{env:").and_then(|s| s.strip_suffix('}')) {
        std::env::var(var).with_context(|| format!("config env var {var} is not set"))
    } else if let Some(path) = raw.strip_prefix("{file:").and_then(|s| s.strip_suffix('}')) {
        use std::io::Read as _;
        let file =
            std::fs::File::open(path).with_context(|| format!("read config value from {path}"))?;
        let meta = file
            .metadata()
            .with_context(|| format!("stat config value file {path}"))?;
        anyhow::ensure!(
            meta.is_file(),
            "config value file {path} must be a regular file"
        );
        anyhow::ensure!(
            meta.len() <= MAX_SECRET_FILE_BYTES,
            "config value file {path} exceeds {MAX_SECRET_FILE_BYTES} bytes"
        );
        let mut buf = Vec::new();
        file.take(MAX_SECRET_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .with_context(|| format!("read config value from {path}"))?;
        anyhow::ensure!(
            (buf.len() as u64) <= MAX_SECRET_FILE_BYTES,
            "config value file {path} exceeds {MAX_SECRET_FILE_BYTES} bytes"
        );
        let text = String::from_utf8(buf)
            .with_context(|| format!("config value file {path} is not valid UTF-8"))?;
        Ok(text.trim().to_string())
    } else {
        Ok(raw.to_string())
    }
}

fn resolve_header_map(
    headers: &BTreeMap<String, String>,
    resolve_secrets: bool,
) -> anyhow::Result<BTreeMap<String, String>> {
    if !resolve_secrets {
        return Ok(headers.clone());
    }
    let mut resolved = BTreeMap::new();
    for (key, value) in headers {
        resolved.insert(key.clone(), resolve_secret(value)?);
    }
    Ok(resolved)
}

fn resolve_compat(compat: &ModelCompat, resolve_secrets: bool) -> anyhow::Result<ModelCompat> {
    let mut resolved = compat.clone();
    resolved.headers = resolve_header_map(&compat.headers, resolve_secrets)?;
    Ok(resolved)
}

/// Resolve selected providers, optionally expanding secret references.
pub(super) fn resolve_providers_filtered(
    file: &ModelsFile,
    global_retry: Option<&ProviderRetryFile>,
    only: Option<&BTreeSet<String>>,
    resolve_secrets: bool,
) -> anyhow::Result<Vec<ParsedProvider>> {
    let mut out = Vec::new();
    for (id, provider) in &file.providers {
        if !provider.enabled || only.is_some_and(|only| !only.contains(id)) {
            continue;
        }
        anyhow::ensure!(
            hya_provider::valid_provider_id(id),
            "invalid provider id: {id}"
        );
        let (kind, base_url) = provider.endpoint(id)?;
        validate_base_url(base_url).map_err(|error| anyhow::anyhow!("provider {id}: {error}"))?;
        let mut seen = BTreeSet::new();
        let mut models = Vec::new();
        for model in &provider.models {
            let (raw_id, detailed) = match model {
                ModelConfig::Id(id) => (id.as_str(), None),
                ModelConfig::Detailed(model) => (model.id.as_str(), Some(model.as_ref())),
            };
            let reasoning_field = detailed.and_then(|model| model.reasoning.as_ref());
            let reasoning_off = matches!(reasoning_field, Some(ReasoningField::Flag(false)));
            let reasoning_declared = match reasoning_field {
                Some(ReasoningField::Flag(flag)) => Some(*flag),
                Some(ReasoningField::Detailed(_)) => Some(true),
                None => None,
            };
            let reasoning = match reasoning_field {
                Some(ReasoningField::Detailed(config)) => Some(config),
                _ => None,
            };
            let model_id = raw_id.trim();
            if model_id.is_empty() || model_id.chars().any(char::is_control) {
                continue;
            }
            if id == "hya" && model_id == "offline" {
                anyhow::bail!("provider hya cannot claim reserved model hya/offline");
            }
            if !seen.insert(model_id.to_string()) {
                continue;
            }
            let effective_kind = detailed
                .and_then(|model| model.kind.as_deref())
                .unwrap_or(kind)
                .trim()
                .to_string();
            let variants_configured =
                reasoning_off || reasoning.is_some_and(|config| config.variants.is_some());
            let configured_variants = reasoning
                .and_then(|config| config.variants.clone())
                .unwrap_or_default();
            let efforts = configured_variants
                .iter()
                .map(|variant| {
                    ReasoningEffort::parse(variant).with_context(|| {
                        format!(
                            "provider {id} model {model_id} has unknown reasoning variant {variant}"
                        )
                    })
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            let variants = efforts
                .iter()
                .map(|effort| effort.as_str().to_string())
                .collect::<Vec<_>>();
            let explicit_default = reasoning
                .and_then(|config| config.default.as_deref())
                .map(|value| {
                    ReasoningEffort::parse(value).with_context(|| {
                        format!(
                            "provider {id} model {model_id} has unknown reasoning default {value}"
                        )
                    })
                })
                .transpose()?;
            // Without configured variants the menu comes from the kind, and
            // `merge_provider_models` checks the default against it.
            if let Some(default) = explicit_default
                && variants_configured
                && default != ReasoningEffort::Off
                && !efforts.contains(&default)
            {
                anyhow::bail!(
                    "provider {id} model {model_id} reasoning default {} is not advertised",
                    default.as_str()
                );
            }
            let limit = detailed
                .and_then(|model| model.limit.as_ref())
                .map(|limit| resolve_model_limit(id, model_id, limit))
                .transpose()?;
            let modalities = detailed.and_then(|model| model.modalities.as_ref());
            let image_input = modalities
                .and_then(|modalities| modalities.input.as_ref())
                .map(|names| {
                    names
                        .iter()
                        .any(|name| name.trim().eq_ignore_ascii_case("image"))
                });
            let display_name = detailed
                .and_then(|model| model.name.as_deref())
                .map(str::trim)
                .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
                .map(str::to_string);
            models.push(ParsedModel {
                id: model_id.to_string(),
                kind: effective_kind,
                display_name,
                reasoning_default: explicit_default,
                reasoning_variants: variants,
                variants_configured,
                limit,
                image_input,
                reasoning_declared,
                metadata: ModelMetadata {
                    modalities_input: modalities.and_then(|modalities| modalities.input.clone()),
                    modalities_output: modalities.and_then(|modalities| modalities.output.clone()),
                    cost: detailed.and_then(|model| model.cost),
                    tools: detailed.and_then(|model| model.tools),
                    prompt_cache: detailed.and_then(|model| model.prompt_cache),
                    compat: match detailed {
                        Some(model) => resolve_compat(&model.compat, resolve_secrets)?,
                        None => ModelCompat::default(),
                    },
                },
            });
        }
        // Keep inline api_key unresolved here so saved credentials in `auth.json`
        // take precedence in `resolve_provider_credential` without failing on an
        // unused `{env:...}` or `{file:...}` reference.
        let api_key = provider.api_key.clone();
        let headers = resolve_header_map(&provider.headers, resolve_secrets)?;
        let compat = resolve_compat(&provider.compat, resolve_secrets)?;
        out.push(ParsedProvider {
            id: id.clone(),
            kind: kind.to_string(),
            base_url: base_url.to_string(),
            api_key,
            models,
            retry: resolve_provider_retry(global_retry, provider.retry.as_ref()),
            prompt_cache: provider.prompt_cache,
            headers,
            compat,
            include: provider.include.clone(),
            exclude: provider.exclude.clone(),
            registry: None,
            authoritative_discovery: false,
        });
    }
    Ok(out)
}

/// Map OAuth failures onto provider errors exactly as the bearer-resolver
/// route already does: re-login/entitlement issues are human actions and stay
/// non-retryable `ProviderError::AuthExpired` for router/engine failover.
fn map_oauth_error(err: crate::oauth::OAuthError) -> hya_provider::ProviderError {
    use hya_provider::ProviderError;

    match err {
        crate::oauth::OAuthError::NeedsLogin {
            provider,
            oauth_type,
            reason,
        } => ProviderError::AuthExpired {
            provider: provider.clone(),
            hint: format!("{reason}. Re-login: hya auth login {provider} --oauth {oauth_type}"),
        },
        crate::oauth::OAuthError::TypeMismatch {
            provider,
            expected,
            actual,
        } => ProviderError::AuthExpired {
            provider,
            hint: format!(
                "saved OAuth credential changed from `{expected}` to `{actual}`; reload provider routes (`hya model list --refresh` or restart the backend) before retrying"
            ),
        },
        crate::oauth::OAuthError::Entitlement { provider, detail } => ProviderError::AuthExpired {
            provider,
            hint: format!(
                "not entitled for API access ({detail}); API key path or subscription upgrade required"
            ),
        },
        other => ProviderError::Http(other.to_string()),
    }
}

pub(super) fn status_auth(credential: &ProviderCredential) -> ProviderAuthState {
    match credential.auth_presence() {
        AuthPresence::Credentialed => ProviderAuthState::Credentialed,
        AuthPresence::Unauthenticated => ProviderAuthState::Unauthenticated,
    }
}

/// One model of a provider's effective list: the model cache row merged
/// with the provider's config `models:` entry of the same id.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct EffectiveModel {
    pub(super) id: String,
    /// Canonical label of the effective kind: the entry's `kind` override,
    /// else the provider's.
    pub(super) kind: String,
    pub(super) display_name: Option<String>,
    pub(super) reasoning_variants: Vec<String>,
    pub(super) reasoning_default: Option<ReasoningEffort>,
    pub(super) limit: hya_provider::ModelLimitOverride,
    /// Declared image input (config `modalities.input`); `None` unknown.
    pub(super) image_input: Option<bool>,
    /// Declared reasoning support (config `reasoning`, else remote-list
    /// effort metadata); `None` unknown.
    pub(super) reasoning_declared: Option<bool>,
    pub(super) source: ModelCatalogSource,
    metadata: ModelMetadata,
}

/// Protocol registered for kind `label` of `provider_id` (`model_id` for an
/// entry's `kind` override).
pub(super) fn kind_protocol(
    kinds: &ProviderKinds,
    provider_id: &str,
    model_id: Option<&str>,
    label: &str,
) -> anyhow::Result<Arc<dyn Protocol>> {
    if label == "openai-codex" {
        anyhow::bail!("{}", crate::oauth::legacy_codex_hint(provider_id));
    }
    kinds.protocol(label).cloned().ok_or_else(|| {
        let owner = model_id.map_or_else(
            || format!("provider {provider_id}"),
            |model_id| format!("provider {provider_id} model {model_id}"),
        );
        anyhow::anyhow!(
            "{owner} has unknown kind {label} (expected one of {})",
            kinds.labels().collect::<Vec<_>>().join(", ")
        )
    })
}

/// What a provider routes with once its kinds and OAuth type are registered.
pub(super) struct ProviderSupport {
    /// Protocol of the provider's own `kind`.
    pub(super) protocol: Arc<dyn Protocol>,
}

/// One model override skipped because no enabled bundle provides its `kind`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SkippedModel {
    pub(super) model_id: String,
    pub(super) kind: String,
    pub(super) reason: String,
}

/// Effective servable models of a provider plus any model overrides skipped
/// due to unavailable provider bundles.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct MergedProviderModels {
    pub(super) models: Vec<EffectiveModel>,
    pub(super) skipped: Vec<SkippedModel>,
}

/// Look up `provider`'s base kind and its saved OAuth type in `kinds`; the
/// error says which one no enabled bundle provides.
///
/// Per-model `kind:` overrides are resolved partition-by-partition in
/// [`merge_provider_models`] so one unavailable model override does not take
/// the provider's other servable models offline.
pub(super) fn provider_support(
    provider: &ParsedProvider,
    credential: &ProviderCredential,
    kinds: &ProviderKinds,
) -> Result<ProviderSupport, String> {
    if provider.kind == "openai-codex" {
        return Err(crate::oauth::legacy_codex_hint(&provider.id));
    }
    let protocol = kinds.protocol(&provider.kind).cloned().ok_or_else(|| {
        missing_kind_reason(&format!("provider {}", provider.id), &provider.kind, kinds)
    })?;
    if let Some(oauth_type) = &credential.oauth_type
        && kinds.auth_flow(oauth_type).is_none()
    {
        return Err(format!(
            "provider {}: OAuth type `{oauth_type}` of its saved credential is not provided by any enabled bundle{}",
            provider.id,
            unavailable_bundles(kinds)
        ));
    }
    Ok(ProviderSupport { protocol })
}

fn missing_kind_reason(owner: &str, label: &str, kinds: &ProviderKinds) -> String {
    format!(
        "{owner}: kind `{label}` is not provided by any enabled bundle (enabled kinds: {}{})",
        kinds.labels().collect::<Vec<_>>().join(", "),
        unavailable_bundles(kinds)
    )
}

/// `; provider bundles not loaded: <id> (<reason>), …` for the kind sources
/// `kinds` could not load, or nothing.
pub(crate) fn unavailable_bundles(kinds: &ProviderKinds) -> String {
    let unavailable = kinds
        .unavailable()
        .map(|(id, reason)| format!("{id} ({reason})"))
        .collect::<Vec<_>>();
    if unavailable.is_empty() {
        return String::new();
    }
    format!("; provider bundles not loaded: {}", unavailable.join(", "))
}

fn variant_labels(kinds: &ProviderKinds, protocol: &dyn Protocol) -> Vec<String> {
    if let Some(codec) = kinds.host_codec(protocol.kind()) {
        return codec.reasoning_variant_labels().to_vec();
    }
    protocol
        .reasoning_variant_labels()
        .iter()
        .map(|label| (*label).to_string())
        .collect()
}

/// Merge cached remote rows with config entries, per model id.
///
/// Remote-only rows keep their cached metadata; config-only entries keep
/// today's configured semantics; a model in both is an override whose config
/// fields win field by field and whose unset config fields fall back to the
/// cached metadata. Cached rows come first (remote order), then config-only
/// entries (config order). Kind labels resolve against `kinds`: an entry
/// without configured variants gets its kind's menu, and its configured
/// default must be on it.
///
/// Configured model entries whose override `kind` is not registered in `kinds`
/// are skipped and reported in [`MergedProviderModels::skipped`] instead of
/// dropping the provider's other servable partitions. Skipped model ids are
/// also excluded from remote cached rows so an explicitly overridden model
/// never silently falls back to the provider's base protocol.
pub(super) fn merge_provider_models(
    provider: &ParsedProvider,
    cached: &[crate::model_cache::CachedModel],
    kinds: &ProviderKinds,
) -> anyhow::Result<MergedProviderModels> {
    let provider_protocol = kind_protocol(kinds, &provider.id, None, &provider.kind)?;
    let mut configured = Vec::with_capacity(provider.models.len());
    let mut skipped = Vec::new();
    let mut skipped_ids = BTreeSet::new();
    for model in &provider.models {
        let Some(protocol) = kinds
            .protocol(&model.kind)
            .cloned()
            .filter(|_| model.kind != "openai-codex")
        else {
            let reason = if model.kind == "openai-codex" {
                crate::oauth::legacy_codex_hint(&provider.id)
            } else {
                missing_kind_reason(
                    &format!("provider {} model {}", provider.id, model.id),
                    &model.kind,
                    kinds,
                )
            };
            skipped_ids.insert(model.id.as_str());
            skipped.push(SkippedModel {
                model_id: model.id.clone(),
                kind: model.kind.clone(),
                reason,
            });
            continue;
        };
        let mut model = model.clone();
        model.kind = protocol.kind().to_string();
        if !model.variants_configured {
            model.reasoning_variants = variant_labels(kinds, protocol.as_ref());
            if let Some(default) = model.reasoning_default
                && default != ReasoningEffort::Off
                && !model
                    .reasoning_variants
                    .iter()
                    .any(|v| v == default.as_str())
            {
                anyhow::bail!(
                    "provider {} model {} reasoning default {} is not advertised",
                    provider.id,
                    model.id,
                    default.as_str()
                );
            }
        }
        configured.push(model);
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for row in cached {
        let id = row.id.trim();
        if id.is_empty()
            || (provider.id == "hya" && id == "offline")
            || skipped_ids.contains(id)
            || !seen.insert(id)
        {
            continue;
        }
        let config = configured.iter().find(|model| model.id == id);
        if config.is_none() && !provider.includes(id) {
            continue;
        }
        out.push(effective_model(
            kinds,
            provider,
            provider_protocol.as_ref(),
            id,
            config,
            Some(row),
        ));
    }
    for model in &configured {
        if seen.insert(model.id.as_str()) {
            out.push(effective_model(
                kinds,
                provider,
                provider_protocol.as_ref(),
                &model.id,
                Some(model),
                None,
            ));
        }
    }
    // Presets can publish a usable list before the first discovery. A cached
    // response, including an authoritative empty response, takes precedence.
    if !provider.authoritative_discovery
        && provider.models.is_empty()
        && cached.is_empty()
        && preset(&provider.id).is_some()
        && !is_local_preset(&provider.id)
    {
        let offline = embedded_registry().models(&provider.id);
        let synced = provider
            .registry
            .iter()
            .flat_map(|registry| registry.models(&provider.id));
        for (id, _) in offline.chain(synced) {
            if provider.includes(id) && seen.insert(id) {
                out.push(effective_model(
                    kinds,
                    provider,
                    provider_protocol.as_ref(),
                    id,
                    None,
                    None,
                ));
            }
        }
    }
    Ok(MergedProviderModels {
        models: out,
        skipped,
    })
}

fn cached_variants(fallback: &[String], row: &crate::model_cache::CachedModel) -> Vec<String> {
    let variants = row
        .reasoning_variants
        .iter()
        .filter_map(|variant| ReasoningEffort::parse(variant))
        .map(|effort| effort.as_str().to_string())
        .collect::<Vec<_>>();
    if variants.is_empty() {
        fallback.to_vec()
    } else {
        variants
    }
}

/// Reasoning support a cached remote row declares: effort metadata means
/// `Some(true)`; a row without any is unknown.
fn cached_reasoning_declared(row: &crate::model_cache::CachedModel) -> Option<bool> {
    let declared = row
        .reasoning_variants
        .iter()
        .any(|variant| ReasoningEffort::parse(variant).is_some())
        || row.reasoning_default.is_some();
    declared.then_some(true)
}

pub(super) fn is_local_preset(id: &str) -> bool {
    matches!(id, "ollama" | "lmstudio")
}

impl ParsedProvider {
    fn includes(&self, id: &str) -> bool {
        (self.include.is_empty() || self.include.iter().any(|glob| matches_glob(glob, id)))
            && !self.exclude.iter().any(|glob| matches_glob(glob, id))
    }

    fn registry_models(&self, id: &str, kind: &str) -> [Option<&RegistryModel>; 2] {
        fn lookup<'a>(
            registry: &'a hya_provider::registry::ModelRegistry,
            family: &str,
            kind: &str,
            id: &str,
        ) -> Option<&'a RegistryModel> {
            registry
                .get(family, id)
                .or_else(|| registry.get(kind, id))
                .or_else(|| registry.get("deepseek", id))
        }
        [
            self.registry
                .as_deref()
                .and_then(|registry| lookup(registry, &self.id, kind, id)),
            lookup(embedded_registry(), &self.id, kind, id),
        ]
    }
}

fn effective_model(
    kinds: &ProviderKinds,
    provider: &ParsedProvider,
    protocol: &dyn Protocol,
    id: &str,
    config: Option<&ParsedModel>,
    row: Option<&crate::model_cache::CachedModel>,
) -> EffectiveModel {
    let kind = config.map_or_else(|| protocol.kind(), |model| &model.kind);
    let [synced, offline] = provider.registry_models(id, kind);
    let registry = || synced.into_iter().chain(offline);
    let registry_reasoning = registry().find_map(|model| model.reasoning);
    let reasoning_declared = config
        .and_then(|model| model.reasoning_declared)
        .or_else(|| row.and_then(cached_reasoning_declared))
        .or(registry_reasoning);
    let reasoning_variants = if let Some(model) = config.filter(|model| model.variants_configured) {
        model.reasoning_variants.clone()
    } else if reasoning_declared == Some(false) {
        Vec::new()
    } else {
        let fallback = config.map_or_else(
            || variant_labels(kinds, protocol),
            |model| model.reasoning_variants.clone(),
        );
        row.map_or_else(|| fallback.clone(), |row| cached_variants(&fallback, row))
    };
    let configured = config
        .and_then(|model| model.limit.clone())
        .unwrap_or_default();
    let limits = [
        (configured.context, configured.output),
        row.map_or((0, 0), |row| (row.context_limit, row.output_limit)),
        synced.map_or((0, 0), |model| {
            (
                model.limit.context.unwrap_or(0),
                model.limit.output.unwrap_or(0),
            )
        }),
        offline.map_or((0, 0), |model| {
            (
                model.limit.context.unwrap_or(0),
                model.limit.output.unwrap_or(0),
            )
        }),
    ];
    let mut limit = hya_provider::ModelLimitOverride::default();
    let context = limits.iter().position(|(context, _)| *context > 0);
    let output = limits.iter().position(|(_, output)| *output > 0);
    limit.context = context.map_or(0, |index| limits[index].0);
    limit.output = output.map_or(0, |index| limits[index].1);
    if limit.context > 0 && limit.output > limit.context {
        if output < context {
            limit.context = 0;
        } else {
            limit.output = 0;
        }
    }
    let modalities_input = config
        .and_then(|model| model.metadata.modalities_input.clone())
        .or_else(|| registry().find_map(|model| model.modalities.input.clone()));
    let modalities_output = config
        .and_then(|model| model.metadata.modalities_output.clone())
        .or_else(|| registry().find_map(|model| model.modalities.output.clone()));
    let mut compat = ModelCompat::default();
    for model in offline.into_iter().chain(synced) {
        compat.overlay(&model.compat);
    }
    compat.headers.extend(provider.headers.clone());
    compat.overlay(&provider.compat);
    if let Some(model) = config {
        compat.overlay(&model.metadata.compat);
    }
    let costs = [
        config.and_then(|model| model.metadata.cost),
        row.and_then(|row| row.cost),
        synced.and_then(|model| model.cost),
        offline.and_then(|model| model.cost),
    ];
    let cost = costs.into_iter().flatten().next().map(|cost| ModelCost {
        cache_read: costs
            .into_iter()
            .flatten()
            .find_map(|price| price.cache_read),
        cache_write: costs
            .into_iter()
            .flatten()
            .find_map(|price| price.cache_write),
        ..cost
    });
    EffectiveModel {
        id: id.to_string(),
        kind: kind.to_string(),
        display_name: config
            .and_then(|model| model.display_name.clone())
            .or_else(|| row.and_then(|row| row.display_name.clone()))
            .or_else(|| registry().find_map(|model| model.name.clone())),
        reasoning_variants,
        reasoning_default: config.and_then(|model| model.reasoning_default),
        limit,
        image_input: config
            .and_then(|model| model.image_input)
            .or_else(|| row.and_then(|row| row.image_input))
            .or_else(|| {
                modalities_input.as_ref().map(|inputs| {
                    inputs
                        .iter()
                        .any(|input| input.eq_ignore_ascii_case("image"))
                })
            }),
        reasoning_declared,
        source: match (config, row) {
            (Some(_), Some(_)) => ModelCatalogSource::Overridden,
            (None, Some(_)) => ModelCatalogSource::Discovered,
            _ => ModelCatalogSource::Configured,
        },
        metadata: ModelMetadata {
            cost,
            tools: config
                .and_then(|model| model.metadata.tools)
                .or_else(|| row.and_then(|row| row.tools))
                .or_else(|| registry().find_map(|model| model.tools)),
            prompt_cache: config
                .and_then(|model| model.metadata.prompt_cache)
                .or(provider.prompt_cache)
                .or_else(|| registry().find_map(|model| model.prompt_caching)),
            modalities_input,
            modalities_output,
            compat,
        },
    }
}

/// Build one provider's HTTP route over its effective model list.
pub(super) fn route_for_models(
    provider: &ParsedProvider,
    credential: &ProviderCredential,
    protocol: Arc<dyn Protocol>,
    kinds: &ProviderKinds,
    models: &[EffectiveModel],
    session_headers: bool,
) -> anyhow::Result<HttpProvider> {
    let prompt_cache = provider
        .prompt_cache
        .unwrap_or_else(|| protocol.supports_prompt_cache());
    let models_ids = models.iter().map(|model| model.id.clone());
    let mut route = if kinds
        .protocol("openai")
        .is_some_and(|builtin| Arc::ptr_eq(builtin, &protocol))
    {
        HttpProvider::new_openai_chat(
            provider.id.clone(),
            &provider.base_url,
            credential.route_credential(),
            models_ids,
        )
    } else {
        HttpProvider::new(
            provider.id.clone(),
            protocol,
            &provider.base_url,
            credential.route_credential(),
            models_ids,
        )
    }?
    .with_model_metadata(
        models
            .iter()
            .map(|model| (model.id.clone(), model.metadata.clone())),
    )
    .with_prompt_cache(prompt_cache)
    .with_session_headers(session_headers)
    .with_catalog_source(ModelCatalogSource::Configured)
    .with_retry(provider.retry)
    .with_model_sources(models.iter().map(|model| (model.id.clone(), model.source)))
    .with_model_reasoning_variants(
        models
            .iter()
            .map(|model| (model.id.clone(), model.reasoning_variants.clone())),
    )
    .with_model_reasoning_defaults(
        models
            .iter()
            .map(|model| (model.id.clone(), model.reasoning_default)),
    )
    .with_model_limits(
        models
            .iter()
            .filter(|model| model.limit.context > 0 || model.limit.output > 0)
            .map(|model| (model.id.clone(), model.limit.clone())),
    )
    .with_model_display_names(models.iter().filter_map(|model| {
        model
            .display_name
            .clone()
            .map(|name| (model.id.clone(), name))
    }))
    .with_model_image_input(
        models
            .iter()
            .filter_map(|model| model.image_input.map(|image| (model.id.clone(), image))),
    )
    .with_model_reasoning_declared(models.iter().filter_map(|model| {
        model
            .reasoning_declared
            .map(|declared| (model.id.clone(), declared))
    }));
    if let Some(codec) = kinds.host_codec(route.kind()) {
        route = route.with_host_codec(codec.clone());
    }
    let auth = crate::auth::auth_dir()
        .as_deref()
        .map(crate::auth::cached_auth);
    if let Some(auth) = auth {
        let fallback = if credential.saved {
            configured_token(provider)
                .map(|key| key.map(|key| RouteCredential::new(key, None)))
                .map_err(|error| error.to_string())
        } else {
            Ok(credential.route_credential())
        };
        let flows = kinds
            .oauth_types()
            .filter_map(|kind| Some((kind.to_owned(), Arc::clone(kinds.auth_flow(kind)?))))
            .collect();
        let live = Arc::new(LiveAuth {
            auth,
            flows,
            fallback,
            id: provider.id.clone(),
            own_protocol: session_headers,
            protocol: route.kind().to_owned(),
        });
        let resolve = Arc::clone(&live);
        route = route
            .with_credential_resolver(Arc::new(move || {
                let live = Arc::clone(&resolve);
                Box::pin(async move { live.resolve().await })
            }))
            .with_auth_refresher(Arc::new(move |stale| {
                let live = Arc::clone(&live);
                Box::pin(async move { live.refresh(stale).await })
            }));
    }
    Ok(route)
}

struct LiveAuth {
    auth: Arc<crate::auth::CachedAuth>,
    flows: std::collections::HashMap<String, Arc<dyn ProviderAuthFlow>>,
    fallback: Result<Option<RouteCredential>, String>,
    id: String,
    own_protocol: bool,
    protocol: String,
}

impl LiveAuth {
    fn flow(&self, oauth_type: &str) -> Result<&dyn ProviderAuthFlow, hya_provider::ProviderError> {
        self.flows
            .get(oauth_type)
            .map(AsRef::as_ref)
            .ok_or_else(|| hya_provider::ProviderError::AuthExpired {
                provider: self.id.clone(),
                hint: format!("OAuth type `{oauth_type}` is unavailable in this runtime"),
            })
    }

    async fn resolve(
        &self,
    ) -> Result<(Option<RouteCredential>, bool), hya_provider::ProviderError> {
        use crate::auth::AuthCredential;
        use hya_provider::{ExposeSecret as _, ProviderError};
        let saved = self
            .auth
            .credential(&self.id, false)
            .map_err(|error| self.credential_error(error))?;
        match saved.as_deref().map(|saved| saved.credential()) {
            None => self
                .fallback
                .clone()
                .map(|credential| (credential, self.own_protocol))
                .map_err(ProviderError::Http),
            Some(AuthCredential::SignedOut(_)) => unreachable!("cached usable credential"),
            Some(AuthCredential::Api { token }) => Ok((
                Some(RouteCredential::new(token.clone(), None)),
                self.own_protocol,
            )),
            Some(AuthCredential::OAuth(oauth)) => {
                let flow = self.flow(&oauth.oauth_type)?;
                let token = crate::oauth::ensure_access_token_cached(&self.auth, &self.id, flow)
                    .await
                    .map_err(map_oauth_error)?;
                let current = self
                    .auth
                    .credential(&self.id, false)
                    .map_err(|error| self.credential_error(error))?;
                let current = current.as_deref().map(|entry| entry.credential());
                if current
                    .is_none_or(|credential| credential.access_token() != *token.expose_secret())
                {
                    return Err(ProviderError::AuthExpired {
                        provider: self.id.clone(),
                        hint: "the active credential changed during request preparation; retry the request".into(),
                    });
                }
                let current_oauth = current.and_then(AuthCredential::oauth);
                let session_headers = self.own_protocol
                    || current_oauth.is_some_and(|oauth| oauth.oauth_type == self.protocol);
                Ok((
                    Some(RouteCredential {
                        token,
                        account_id: current_oauth.and_then(|oauth| oauth.account_id.clone()),
                    }),
                    session_headers,
                ))
            }
        }
    }

    fn credential_error(&self, error: std::io::Error) -> hya_provider::ProviderError {
        use hya_provider::ProviderError;
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            ProviderError::AuthExpired {
                provider: self.id.clone(),
                hint: error.to_string(),
            }
        } else {
            ProviderError::Http(error.to_string())
        }
    }

    async fn refresh(
        &self,
        stale: hya_provider::SecretString,
    ) -> Result<(), hya_provider::ProviderError> {
        use hya_provider::ExposeSecret as _;
        let current = self
            .auth
            .credential(&self.id, true)
            .map_err(|error| self.credential_error(error))?;
        if let Some(oauth) = current
            .as_deref()
            .and_then(|entry| entry.credential().oauth())
            && oauth.access_token == *stale.expose_secret()
        {
            crate::oauth::force_refresh_access_token_cached(
                &self.auth,
                &self.id,
                stale.expose_secret(),
                self.flow(&oauth.oauth_type)?,
            )
            .await
            .map_err(map_oauth_error)?;
        }
        Ok(())
    }
}

/// Validate an `http(s)://host…` provider base URL without credentials.
///
/// # Errors
/// Returns a user-facing message naming what is wrong.
pub fn validate_base_url(base_url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(base_url)
        .map_err(|error| format!("invalid base URL `{base_url}`: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!(
            "invalid base URL `{base_url}`: use http:// or https:// with a host"
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(
            "invalid base URL: credentials in the URL are not allowed (save an API key instead)"
                .to_string(),
        );
    }
    Ok(())
}
