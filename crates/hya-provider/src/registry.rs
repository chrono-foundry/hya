//! Offline and synced model registry metadata.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::LazyLock;

use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeStruct};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

pub use crate::compat::{MaxTokensField, ModelCompat, ModelCost, ReasoningField};

/// Token limits supplied by the registry.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct RegistryLimits {
    /// Context window in tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u32>,
    /// Output cap in tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u32>,
}

impl RegistryLimits {
    fn is_empty(&self) -> bool {
        self.context.is_none() && self.output.is_none()
    }
}

/// Modalities supplied by the registry.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct RegistryModalities {
    /// Accepted input modalities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<String>>,
    /// Supported output modalities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Vec<String>>,
}

impl RegistryModalities {
    fn is_empty(&self) -> bool {
        self.input.is_none() && self.output.is_none()
    }
}

fn compat_is_empty(compat: &ModelCompat) -> bool {
    *compat == ModelCompat::default()
}

/// One model's registry metadata, with absent fields left unknown.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct RegistryModel {
    /// Published display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Published limits.
    #[serde(skip_serializing_if = "RegistryLimits::is_empty")]
    pub limit: RegistryLimits,
    /// Pricing in USD per million tokens.
    #[serde(
        deserialize_with = "registry_cost",
        skip_serializing_if = "Option::is_none"
    )]
    pub cost: Option<ModelCost>,
    /// Whether this model supports reasoning.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    /// Accepted inputs and outputs.
    #[serde(skip_serializing_if = "RegistryModalities::is_empty")]
    pub modalities: RegistryModalities,
    /// Whether this model accepts tools.
    #[serde(rename = "tool_call", skip_serializing_if = "Option::is_none")]
    pub tools: Option<bool>,
    /// Whether this model supports prompt caching.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_caching: Option<bool>,
    /// Optional completion wire settings.
    #[serde(skip_serializing_if = "compat_is_empty")]
    pub compat: ModelCompat,
}

fn valid_rate(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}

fn registry_cost<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<ModelCost>, D::Error> {
    #[derive(Deserialize)]
    struct Rates {
        input: f64,
        output: f64,
        cache_read: Option<f64>,
        cache_write: Option<f64>,
    }
    Ok(Option::<Rates>::deserialize(de)?.and_then(|rates| {
        if !valid_rate(rates.input) || !valid_rate(rates.output) {
            return None;
        }
        let cache_read = rates.cache_read.filter(|value| valid_rate(*value));
        let cache_write = rates.cache_write.filter(|value| valid_rate(*value));
        Some(ModelCost {
            input: rates.input,
            output: rates.output,
            cache_read,
            cache_write,
        })
    }))
}

#[derive(Clone, Debug, Deserialize)]
#[serde(from = "FamilyRows")]
struct Family {
    models: Vec<(String, RegistryModel)>,
    exact: HashMap<String, usize>,
    bare: HashMap<String, Option<usize>>,
}

#[derive(Deserialize)]
struct FamilyRows {
    models: BTreeMap<String, RegistryModel>,
}

impl From<FamilyRows> for Family {
    fn from(rows: FamilyRows) -> Self {
        let models: Vec<_> = rows.models.into_iter().collect();
        let exact = models
            .iter()
            .enumerate()
            .map(|(index, (id, _))| (id.clone(), index))
            .collect();
        let mut bare = HashMap::new();
        for (index, (id, _)) in models.iter().enumerate() {
            if let Some((_, id)) = id.split_once('/') {
                bare.entry(id.to_owned())
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(index));
            }
        }
        Self {
            models,
            exact,
            bare,
        }
    }
}

impl Family {
    fn get(&self, id: &str) -> Option<&RegistryModel> {
        Some(&self.models[*self.exact.get(id)?].1)
    }
}

struct FamilyModelsSlice<'a>(&'a [(String, RegistryModel)]);

impl Serialize for FamilyModelsSlice<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (id, model) in self.0 {
            map.serialize_entry(id, model)?;
        }
        map.end()
    }
}

impl Serialize for Family {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("Family", 1)?;
        state.serialize_field("models", &FamilyModelsSlice(&self.models))?;
        state.end()
    }
}

/// Provider families and the models they publish.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct ModelRegistry(HashMap<String, Family>);

fn sanitize_model_name(name: Option<String>) -> Option<String> {
    let mut name = name?;
    name.retain(|ch| !ch.is_control());
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() != name.len() {
        name = trimmed.to_owned();
    }
    Some(name)
}

// Consume values with the wrong shape so the enclosing map can continue.
struct ObjectOrIgnored<V>(V);

impl<'de, V: Visitor<'de>> DeserializeSeed<'de> for ObjectOrIgnored<V>
where
    V::Value: Default,
{
    type Value = V::Value;

    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_any(self)
    }
}

impl<'de, V: Visitor<'de>> Visitor<'de> for ObjectOrIgnored<V>
where
    V::Value: Default,
{
    type Value = V::Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.expecting(f)
    }

    fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
        self.0.visit_map(map)
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Self::Value::default())
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(Self::Value::default())
    }

    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(Self::Value::default())
    }

    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(Self::Value::default())
    }

    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(Self::Value::default())
    }

    fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(Self::Value::default())
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(Self::Value::default())
    }
}

struct RegistryVisitor<'a>(Option<&'a BTreeSet<&'a str>>);

impl<'de> Visitor<'de> for RegistryVisitor<'_> {
    type Value = ModelRegistry;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a model registry object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut families = HashMap::new();
        while let Some(id) = map.next_key::<String>()? {
            if self
                .0
                .is_some_and(|families| !families.contains(id.as_str()))
            {
                map.next_value::<IgnoredAny>()?;
                continue;
            }
            let models = map.next_value_seed(ObjectOrIgnored(FamilyVisitor))?;
            if models.is_empty() {
                families.remove(&id);
            } else {
                families.insert(id, Family::from(FamilyRows { models }));
            }
        }
        Ok(ModelRegistry(families))
    }
}

struct FamilyVisitor;

impl<'de> Visitor<'de> for FamilyVisitor {
    type Value = BTreeMap<String, RegistryModel>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a provider family object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Models,
            #[serde(other)]
            Other,
        }

        let mut models = BTreeMap::new();
        while let Some(field) = map.next_key::<Field>()? {
            match field {
                Field::Models => models = map.next_value_seed(ObjectOrIgnored(ModelsVisitor))?,
                Field::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(models)
    }
}

struct ModelsVisitor;

impl<'de> Visitor<'de> for ModelsVisitor {
    type Value = BTreeMap<String, RegistryModel>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a map of model IDs to metadata")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut models = BTreeMap::new();
        while let Some(id) = map.next_key::<String>()? {
            if let Some(model) = map.next_value_seed(ObjectOrIgnored(ModelVisitor))? {
                models.insert(id, model);
            } else {
                models.remove(&id);
            }
        }
        Ok(models)
    }
}

struct ModelVisitor;

impl<'de> Visitor<'de> for ModelVisitor {
    type Value = Option<RegistryModel>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("model metadata")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Name,
            Limit,
            Cost,
            Reasoning,
            Modalities,
            ToolCall,
            PromptCaching,
            Compat,
            #[serde(other)]
            Other,
        }

        let mut model = RegistryModel::default();
        let RegistryModel {
            name,
            limit,
            cost,
            reasoning,
            modalities,
            tools,
            prompt_caching,
            compat,
        } = &mut model;
        let mut malformed = false;
        while let Some(field) = map.next_key::<Field>()? {
            // Buffer only the recognized field's span. Decode errors drop
            // this model, while unknown fields are scanned just once.
            malformed |= match field {
                Field::Name => !decode_field(&mut map, name)?,
                Field::Limit => !decode_field(&mut map, limit)?,
                Field::Cost => {
                    let raw = map.next_value::<&RawValue>()?.get();
                    registry_cost(&mut serde_json::Deserializer::from_str(raw))
                        .map(|value| *cost = value)
                        .is_err()
                }
                Field::Reasoning => !decode_field(&mut map, reasoning)?,
                Field::Modalities => !decode_field(&mut map, modalities)?,
                Field::ToolCall => !decode_field(&mut map, tools)?,
                Field::PromptCaching => !decode_field(&mut map, prompt_caching)?,
                Field::Compat => !decode_field(&mut map, compat)?,
                Field::Other => {
                    map.next_value::<IgnoredAny>()?;
                    false
                }
            };
        }
        if malformed {
            return Ok(None);
        }
        model.compat.headers.clear();
        model.name = sanitize_model_name(model.name);
        Ok(Some(model))
    }
}

fn decode_field<'de, M: MapAccess<'de>, T: Deserialize<'de>>(
    map: &mut M,
    field: &mut T,
) -> Result<bool, M::Error> {
    let raw = map.next_value::<&RawValue>()?;
    match serde_json::from_str(raw.get()) {
        Ok(value) => {
            *field = value;
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

/// Decode a models.dev registry document.
///
/// Transport `compat.headers` from untrusted third-party registry metadata are
/// always stripped at the ingestion boundary so synced metadata cannot inject
/// or replace authenticated HTTP headers. Malformed individual provider or
/// model entries are skipped so upstream schema drift in one entry does not
/// drop the rest of the catalog.
///
/// # Errors
/// Returns a JSON error if the top-level document is not a valid JSON object.
pub fn parse_models_dev_json(raw: &str) -> Result<ModelRegistry, serde_json::Error> {
    parse_registry(raw, None)
}

/// Decode only families used by a host catalog, including known aliases.
///
/// # Errors
/// Returns a JSON error if the top-level document is not a valid JSON object.
#[doc(hidden)]
pub fn parse_models_dev_json_for_families(
    raw: &str,
    families: &BTreeSet<&str>,
) -> Result<ModelRegistry, serde_json::Error> {
    let families = families.iter().map(|family| family_key(family)).collect();
    parse_registry(raw, Some(&families))
}

fn parse_registry(
    raw: &str,
    families: Option<&BTreeSet<&str>>,
) -> Result<ModelRegistry, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(raw);
    let registry = de.deserialize_map(RegistryVisitor(families))?;
    de.end()?;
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

/// Normalize a provider/protocol family alias to its canonical registry key.
#[doc(hidden)]
#[must_use]
pub fn canonical_family_key(family: &str) -> &str {
    family_key(family)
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
        let exact = self.0.get(family).and_then(|entry| entry.get(id));
        if exact.is_some() {
            return exact;
        }
        if let Some((vendor, bare)) = id.split_once('/') {
            return self
                .0
                .get(family_key(vendor))
                .and_then(|entry| entry.get(bare))
                .or_else(|| self.0.get(family)?.get(bare));
        }
        let family = self.0.get(family)?;
        let index = (*family.bare.get(id)?)?;
        Some(&family.models[index].1)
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

    #[test]
    fn parse_models_dev_json_skips_malformed_entries_and_sanitizes_fields() {
        let raw = r#"{
            "broken_provider": "not-an-object",
            "array_provider": [{"models": {}}],
            "broken_models": {"models": [null, 1]},
            "openai": {
                "ignored": {"nested": [true, false, null]},
                "models": {
                    "bad_model": { "limit": { "context": "not-a-number" } },
                    "array_model": ["not-an-object"],
                    "null_model": null,
                    "good_model": {
                        "name": " GPT\u001b[31m-5\n ",
                        "ignored": {"nested": ["unknown", null]},
                        "cost": { "input": -1.0, "output": 2.0 }
                    },
                    "priced_model": {
                        "name": "Priced",
                        "cost": { "input": 1.5, "output": 3.0, "cache_read": -0.5 }
                    }
                }
            }
        }"#;
        let Ok(registry) = parse_models_dev_json(raw) else {
            panic!("valid json");
        };
        for id in ["bad_model", "array_model", "null_model"] {
            assert!(registry.get("openai", id).is_none(), "{id}");
        }
        let Some(good) = registry.get("openai", "good_model") else {
            panic!("good model exists");
        };
        assert_eq!(good.name.as_deref(), Some("GPT[31m-5"));
        assert!(good.cost.is_none());
        let Some(priced) = registry.get("openai", "priced_model") else {
            panic!("priced model exists");
        };
        let Some(cost) = priced.cost else {
            panic!("priced cost exists");
        };
        assert_eq!(cost.input, 1.5);
        assert_eq!(cost.output, 3.0);
        assert!(cost.cache_read.is_none());
    }

    #[test]
    fn parse_models_dev_json_rejects_invalid_documents() {
        for raw in [
            "[]",
            "null",
            "{",
            r#"{"openai":{"models":{"bad":[1,]}}}"#,
            "{} true",
        ] {
            assert!(parse_models_dev_json(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn filtered_registry_keeps_only_requested_families_and_aliases() -> Result<(), serde_json::Error>
    {
        let raw = r#"{
            "openai": {"models": {"gpt": {"name": "GPT"}}},
            "xai": {"models": {"grok": {"name": "Grok"}}},
            "anthropic": {"models": {"claude": {"name": "Claude"}}}
        }"#;
        let registry = parse_models_dev_json_for_families(
            raw,
            &BTreeSet::from(["openai-compatible", "grok-build"]),
        )?;
        assert!(registry.get("openai", "gpt").is_some());
        assert!(registry.get("grok", "grok").is_some());
        assert!(registry.models("anthropic").next().is_none());
        Ok(())
    }
}
