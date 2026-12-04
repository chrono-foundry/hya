//! JSON Schemas for the declarative TOML files.

#![allow(dead_code)]
use std::collections::BTreeMap;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde_json::{Value, json};

/// The TOML file described by a schema.
#[derive(Clone, Copy, Debug)]
pub enum ConfigSchemaKind {
    /// Main configuration.
    Config,
    /// Models and provider declarations.
    Models,
    /// Standalone profile.
    Profile,
    /// Terminal UI preferences and structure.
    Tui,
    /// User-local permission policy and Project trust.
    Permissions,
}

impl ConfigSchemaKind {
    /// All published schemas.
    pub const ALL: [Self; 5] = [
        Self::Config,
        Self::Models,
        Self::Profile,
        Self::Tui,
        Self::Permissions,
    ];

    /// Parse a lowercase schema name.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }

    /// The lowercase schema name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Models => "models",
            Self::Profile => "profile",
            Self::Tui => "tui",
            Self::Permissions => "permissions",
        }
    }

    /// The published JSON filename.
    pub fn filename(self) -> String {
        format!("{}.json", self.as_str())
    }

    /// The canonical URL used by the TOML schema directive.
    pub fn schema_url(self) -> String {
        format!("https://hya.ed-aisys.com/schema/v3/{}", self.filename())
    }
}

/// Generate the Draft 2020-12 schema for a TOML file.
pub fn generate_schema(kind: ConfigSchemaKind) -> Value {
    let mut schema = match kind {
        ConfigSchemaKind::Config | ConfigSchemaKind::Profile => {
            schemars::schema_for!(super::file::FileConfig)
        }
        ConfigSchemaKind::Models => schemars::schema_for!(super::models_file::ModelsFile),
        ConfigSchemaKind::Tui => schemars::schema_for!(Tui),
        ConfigSchemaKind::Permissions => schemars::schema_for!(PermissionsFile),
    }
    .to_value();
    match kind {
        ConfigSchemaKind::Config => {
            schema["properties"]["schema_version"] = json!({"const": super::CONFIG_SCHEMA_VERSION});
            schema["required"] = json!(["schema_version"]);
            // A standalone profile can instead inherit its key from the base file.
            schema["$defs"]["CodeJudgeConfig"]["oneOf"] = json!([
                {"required": ["api_key"]},
                {"required": ["api_key_file"]}
            ]);
        }
        ConfigSchemaKind::Models | ConfigSchemaKind::Permissions => {
            schema["properties"]["schema_version"] = json!({"const": 1});
        }
        ConfigSchemaKind::Profile => {
            let mut properties = BTreeMap::new();
            if let Some(base) = schema["properties"].as_object() {
                properties.extend(base.clone());
            }
            properties.remove("schema_version");
            properties.remove("profile");
            properties.insert("description".into(), json!({"type": "string"}));
            properties.insert("extends".into(), json!({"type": "string"}));
            schema["properties"] = json!(properties);
            if let Some(root) = schema.as_object_mut() {
                root.remove("required");
            }
            schema["title"] = json!("ProfileConfig");
            schema["description"] =
                json!("Standalone configuration overrides applied through profile inheritance.");
        }
        ConfigSchemaKind::Tui => {}
    }
    schema["$id"] = json!(kind.schema_url());
    schema
}

/// Render deterministic, newline-terminated schema JSON.
pub fn render_schema_json(kind: ConfigSchemaKind) -> anyhow::Result<String> {
    Ok(serde_json::to_string_pretty(&generate_schema(kind))? + "\n")
}

// Schema views for types owned outside the configuration module. They keep
// schema tooling out of runtime and native ABI dependencies.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Agent {
    model: Option<String>,
    reasoning: Option<String>,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Mcp {
    command: Option<Vec<String>>,
    env: Option<BTreeMap<String, String>>,
    url: Option<String>,
    transport: Option<String>,
    enabled: Option<bool>,
    timeout_ms: Option<u64>,
    description: Option<String>,
    exposure: Option<McpExposure>,
    tool_exposure: Option<BTreeMap<String, McpExposure>>,
}

#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum McpExposure {
    Direct,
    Code,
    Hidden,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Plugin {
    kind: Option<PluginKind>,
    command: Option<Vec<String>>,
    enabled: Option<bool>,
    timeout_ms: Option<u64>,
    env: Option<BTreeMap<String, String>>,
    config: Option<BTreeMap<String, Value>>,
    plugin_dir: Option<std::path::PathBuf>,
}

#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum PluginKind {
    Rust,
    Bun,
    Claude,
    Other,
}

#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum Accounting {
    Auto,
    Provider,
    Estimate,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Compat {
    reasoning_field: Option<ReasoningField>,
    require_reasoning_replay: Option<bool>,
    max_tokens_field: Option<MaxTokensField>,
    supports_stream_options: Option<bool>,
    supports_developer_role: Option<bool>,
    headers: Option<BTreeMap<String, String>>,
}

#[derive(JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ReasoningField {
    ReasoningContent,
    Reasoning,
    None,
}

#[derive(JsonSchema)]
#[serde(rename_all = "snake_case")]
enum MaxTokensField {
    MaxTokens,
    MaxCompletionTokens,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Cost {
    input: f64,
    output: f64,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

pub(super) fn bundles(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "type": "object",
        "properties": {
            "session_idle_secs": {"type": "integer", "minimum": 0, "default": 3600},
            "builtin": {
                "type": "object",
                "properties": {
                    "profile": {"enum": ["full", "bare"]},
                    "enable": {"type": "array", "items": {"type": "string"}},
                    "disable": {"type": "array", "items": {"type": "string"}}
                },
                "additionalProperties": false
            }
        },
        "propertyNames": {"anyOf": [{"enum": ["builtin", "session_idle_secs"]}, {"pattern": "^[A-Za-z0-9][A-Za-z0-9._-]*/[A-Za-z0-9][A-Za-z0-9._-]*$"}]},
        "additionalProperties": {"type": "object"}
    })
}

pub(super) fn models(generator: &mut SchemaGenerator) -> Schema {
    let mut table = <super::provider::DetailedModelConfig>::json_schema(generator).to_value();
    let mut entry = table.clone();
    // Array entries carry their own ID; table entries take it from the key.
    entry["required"] = json!(["id"]);
    entry["properties"]["id"] = json!({"type": "string", "minLength": 1});
    if let Some(properties) = table["properties"].as_object_mut() {
        properties.remove("id");
    }
    json_schema!({
        "anyOf": [
            {"type": "array", "items": {"anyOf": [{"type": "string", "minLength": 1}, entry]}},
            {"type": "object", "additionalProperties": table}
        ]
    })
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct PermissionsFile {
    schema_version: u32,
    #[serde(flatten)]
    policy: PermissionFields,
    presets: Option<BTreeMap<String, PermissionPresetConfig>>,
    projects: Option<BTreeMap<String, ProjectPermissionsConfig>>,
    remembered: Option<Vec<RememberedRule>>,
}

#[derive(JsonSchema)]
struct PermissionFields {
    #[schemars(default, schema_with = "permission_mode")]
    default_mode: Option<String>,
    bypass_ignores_deny: Option<bool>,
    allow: Option<Vec<String>>,
    ask: Option<Vec<String>>,
    deny: Option<Vec<String>>,
    additional_directories: Option<Vec<std::path::PathBuf>>,
}

fn permission_mode(_: &mut SchemaGenerator) -> Schema {
    let labels = [
        "default",
        "accept_edits",
        "acceptEdits",
        "auto_edits",
        "plan",
        "dont_ask",
        "dontAsk",
        "bypass",
        "bypassPermissions",
        "yolo",
        "allow",
        "strict",
        "danger",
    ];
    json_schema!({"enum": labels})
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct PermissionPresetConfig {
    #[serde(flatten)]
    policy: PermissionFields,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct ProjectPermissionsConfig {
    trust: Option<Trust>,
    updated_at: Option<String>,
    #[serde(flatten)]
    policy: PermissionFields,
    remembered: Option<Vec<RememberedRule>>,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct RememberedRule {
    rule: String,
    action: String,
    pattern: Option<String>,
}

#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Trust {
    None,
    Limited,
    All,
}

// Keep these definitions aligned with the rules in tuiConfig.ts and presets.ts.
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Tui {
    #[schemars(default, schema_with = "tui_version")]
    version: Option<u32>,
    preset: Option<String>,
    theme: Option<Theme>,
    vim: Option<bool>,
    notifications: Option<bool>,
    #[schemars(length(min = 1))]
    permission_mode: Option<String>,
    keys: Option<BTreeMap<String, KeyBinding>>,
    presets: Option<BTreeMap<String, TuiPreset>>,
    #[serde(flatten)]
    components: Components,
}

fn tui_version(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"const": 2})
}

#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Theme {
    Auto,
    Hya,
    Light,
    Contrast,
    Ember,
}

#[derive(JsonSchema)]
struct KeyBinding {
    #[schemars(regex(pattern = r"^/[^\s/]+([ \t].*)?$"))]
    command: String,
    scope: KeyScope,
}

#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum KeyScope {
    Workspace,
    Conversation,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct TuiPreset {
    extends: Option<String>,
    #[serde(flatten)]
    components: Components,
}

#[derive(JsonSchema)]
struct Components {
    startup: Option<Startup>,
    todos: Option<Todos>,
    #[serde(rename = "subagents")]
    worker_pane: Option<Switch>,
    statusline: Option<Statusline>,
    composer: Option<Composer>,
    sidebar: Option<Switch>,
    commands: Option<CommandMenu>,
    #[schemars(default, schema_with = "panes")]
    panes: Option<BTreeMap<String, Value>>,
}

fn panes(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "type": "object",
        "propertyNames": {"pattern": "^[A-Za-z0-9][A-Za-z0-9._/-]{0,127}#[a-z0-9][a-z0-9._-]{0,63}$"},
        "additionalProperties": {"type": "object", "properties": {"enabled": {"type": "boolean"}}}
    })
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Startup {
    enabled: Option<bool>,
    resources: Option<ResourceDisplay>,
    sections: Option<Vec<Section>>,
    quiet: Option<bool>,
}
#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum ResourceDisplay {
    Compact,
    Full,
}

#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Section {
    Context,
    Skills,
    Commands,
    Mcp,
    Bundles,
    Extensions,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Todos {
    enabled: Option<bool>,
    #[schemars(range(min = 1, max = 6))]
    max_rows: Option<u8>,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Switch {
    enabled: Option<bool>,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Statusline {
    enabled: Option<bool>,
    segments: Option<Vec<Segment>>,
    placement: Option<Placement>,
}

#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Segment {
    Model,
    Mode,
    Ctx,
    Connection,
    Agent,
    Cwd,
    Git,
    Tokens,
    Session,
}

#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Placement {
    Below,
    Band,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Composer {
    style: Option<ComposerStyle>,
    border_info: Option<Vec<Segment>>,
    paste: Option<Paste>,
}

#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum ComposerStyle {
    Box,
    Band,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct Paste {
    #[schemars(range(max = 9007199254740991_u64))]
    collapse_lines: Option<u64>,
    #[schemars(range(min = 1, max = 9007199254740991_u64))]
    collapse_chars: Option<u64>,
    wrap: Option<bool>,
    image_resize: Option<bool>,
}

#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct CommandMenu {
    skill_commands: Option<bool>,
}

/// Validate the syntax and declared version of an existing TUI configuration.
pub fn validate_tui_file(path: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::{Context as _, ensure};
    if path.try_exists()? {
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let file: toml::Table =
            toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
        ensure!(
            file.get("version")
                .is_none_or(|v| v.as_integer() == Some(2)),
            "{} requires version = 2",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_wire_mirrors_cover_serialized_fields() -> anyhow::Result<()> {
        use hya_provider::registry::{MaxTokensField, ReasoningField};
        let compat = hya_provider::ModelCompat {
            reasoning_field: Some(ReasoningField::ReasoningContent),
            require_reasoning_replay: Some(true),
            max_tokens_field: Some(MaxTokensField::MaxTokens),
            supports_stream_options: Some(true),
            supports_developer_role: Some(false),
            headers: BTreeMap::from([("X-Example".into(), "sample".into())]),
        };
        let cost = hya_provider::ModelCost {
            input: 1.0,
            output: 2.0,
            cache_read: Some(0.5),
            cache_write: Some(0.75),
        };
        for (schema, sample) in [
            (schemars::schema_for!(Compat), serde_json::to_value(compat)?),
            (schemars::schema_for!(Cost), serde_json::to_value(cost)?),
        ] {
            use anyhow::Context as _;
            let schema = schema.to_value();
            let properties = schema["properties"]
                .as_object()
                .context("schema properties")?;
            let fields = sample.as_object().context("serialized sample")?;
            assert_eq!(properties.len(), fields.len());
            assert!(fields.keys().all(|key| properties.contains_key(key)));
        }
        Ok(())
    }
}
