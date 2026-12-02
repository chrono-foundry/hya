use std::{fs, path::Path};

use anyhow::{Context as _, ensure};
use hya_app::config::schema::{ConfigSchemaKind, render_schema_json};

pub(crate) fn run(args: Vec<String>) -> anyhow::Result<()> {
    let check = match args.as_slice() {
        [] => false,
        [flag] if flag == "--check" => true,
        _ => anyhow::bail!("usage: xtask gen-schemas [--check]"),
    };
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../public/schema/v3");
    if !check {
        fs::create_dir_all(&directory)?;
    }
    for kind in ConfigSchemaKind::ALL {
        let path = directory.join(kind.filename());
        let rendered = render_schema_json(kind)?;
        if check {
            let existing = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
            ensure!(
                existing == rendered.as_bytes(),
                "{} is stale; run cargo run -p xtask -- gen-schemas",
                path.display()
            );
        } else {
            fs::write(&path, rendered).with_context(|| format!("write {}", path.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use hya_app::config::schema::generate_schema;
    use serde_json::Value;

    use super::*;

    #[test]
    fn published_schemas_are_fresh() -> anyhow::Result<()> {
        run(vec!["--check".into()])
    }

    // Covers the structural vocabulary used by the fixtures below.
    fn accepts(root: &Value, schema: &Value, value: &Value) -> bool {
        if let Some(allowed) = schema.as_bool() {
            return allowed;
        }
        if let Some(reference) = schema["$ref"].as_str() {
            let target = reference
                .strip_prefix('#')
                .and_then(|ptr| root.pointer(ptr));
            if !target.is_some_and(|target| accepts(root, target, value)) {
                return false;
            }
        }
        if let Some(constant) = schema.get("const")
            && value != constant
        {
            return false;
        }
        if schema["enum"]
            .as_array()
            .is_some_and(|choices| !choices.contains(value))
        {
            return false;
        }
        let matches_type = |kind: &str| match kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            "number" => value.is_number(),
            "null" => value.is_null(),
            _ => panic!("unsupported type {kind}"),
        };
        if let Some(kind) = schema["type"].as_str()
            && !matches_type(kind)
        {
            return false;
        }
        if let Some(kinds) = schema["type"].as_array()
            && !kinds.iter().filter_map(Value::as_str).any(matches_type)
        {
            return false;
        }
        for keyword in ["anyOf", "oneOf"] {
            if let Some(branches) = schema[keyword].as_array() {
                let matches = branches
                    .iter()
                    .filter(|branch| accepts(root, branch, value))
                    .count();
                if matches == 0 || (keyword == "oneOf" && matches != 1) {
                    return false;
                }
            }
        }
        if let Some(properties) = value.as_object() {
            if let Some(required) = schema["required"].as_array()
                && required
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|key| !properties.contains_key(key))
            {
                return false;
            }
            for (key, value) in properties {
                if let Some(child) = schema["properties"]
                    .get(key)
                    .or_else(|| schema.get("additionalProperties"))
                    && !accepts(root, child, value)
                {
                    return false;
                }
            }
        }
        if let Some(items) = value.as_array() {
            let len = items.len() as u64;
            if schema["minItems"].as_u64().is_some_and(|min| len < min)
                || schema["maxItems"].as_u64().is_some_and(|max| len > max)
            {
                return false;
            }
            if let Some(prefix) = schema["prefixItems"].as_array()
                && !items
                    .iter()
                    .zip(prefix)
                    .all(|(item, prefix)| accepts(root, prefix, item))
            {
                return false;
            }
            if let Some(item_schema) = schema.get("items")
                && !items.iter().all(|item| accepts(root, item_schema, item))
            {
                return false;
            }
        }
        if let Some(number) = value.as_f64()
            && (schema["minimum"].as_f64().is_some_and(|min| number < min)
                || schema["maximum"].as_f64().is_some_and(|max| number > max))
        {
            return false;
        }
        true
    }

    #[test]
    fn validates_toml_fixtures() -> anyhow::Result<()> {
        use ConfigSchemaKind::{Config, Models, Permissions, Profile, Tui};
        let cases = [
            (
                Config,
                "schema_version = 3\ndefault_model = 'hya/offline'\n[bundles.builtin]\nprofile = 'full'",
                r#"
schema_version = 3
default_model = "@fast"
permissions_file = "permissions.toml"
permission_preset = "review"
projection_cache_budget_bytes = 2147483648
[roles]
fast = ["anthropic/claude-sonnet", "openai/gpt-5"]
[agents.main]
model = "@fast"
[mcp.memory]
command = ["memory"]
env = { API_TOKEN = "{env:MEMORY_TOKEN}" }
[plugins.analyzer]
kind = "rust"
config = { filters = [ "rs" ] }
[bundles."hya/network"]
webfetch.enabled = false
[admission]
streams = [1000, 200, 100]
queue_capacity = 0
[tools.code]
mode = "only"
[tools.code.judge]
api_key = "{env:JEV_API_KEY}"
timeout_ms = 20000
"#,
                &[
                    "schema_version = 1",
                    "schema_version = 3\nprojection_cache_budget_bytes = 0",
                    "schema_version = 3\n[admission]\nstreams = [0, 1, 1]",
                    "schema_version = 3\n[admission]\nsteps = [1, 1]",
                    "schema_version = 3\n[admission]\ntools = [1, 1, 1, 1]",
                    "schema_version = 3\n[admission]\nwait_timeout_ms = 0",
                    "schema_version = 3\n[admission]\ntools = [1, 1, 4294967296]",
                    "schema_version = 3\n[admission]\nqueue_capacity = 4294967296",
                    "schema_version = 3\n[admission]\nunknown = 3",
                    "schema_version = 3\n[providers.openai]",
                    "schema_version = 3\n[permission]\nmodel = 'default'",
                    "schema_version = 3\n[tools.code]\nmode = 'typo'",
                    "schema_version = 3\n[tools.code.judge]",
                    "schema_version = 3\n[tools.code.judge]\napi_key = 'key'\napi_key_file = '/key'",
                    "schema_version = 3\n[tools.code.judge]\napi_key = 'key'\ntimeout_ms = 0",
                    "schema_version = 3\n[tools.code.judge]\napi_key = 'key'\ntimeout_ms = 3000001",
                    "schema_version = 3\n[tools.code.judge]\napi_key = 'key'\nunknown = true",
                ][..],
            ),
            (
                Models,
                "schema_version = 1",
                r#"
schema_version = 1
[catalog]
refresh_ttl_hours = 48
[providers.anthropic]
models = ["claude", { id = "custom", reasoning = false }]
[providers.corp]
kind = "openai"
base_url = "https://llm.example.test/v1"
include = ["internal-*"]
exclude = ["*-preview"]
compat = { reasoning_field = "reasoning_content", max_tokens_field = "max_completion_tokens" }
[providers.corp.models.internal]
limit = { context = 131072, output = 16384 }
reasoning = { default = "high", variants = ["low", "high"] }
modalities = { input = ["text"] }
cost = { input = 0.55, output = 2.19 }
"#,
                &[
                    "schema_version = 3",
                    "schema_version = 1\n[providers.openai]\nmodels = [{ reasoning = false }]",
                    "schema_version = 1\n[providers.openai.models.sample]\nlimit = { unknown = 10 }",
                    "schema_version = 1\n[providers.openai]\ncompat = { max_tokens_field = 'typo' }",
                ][..],
            ),
            (
                Profile,
                "description = 'Default profile'",
                r#"
extends = "default"
models_file = "catalog/review.toml"
reasoning = "high"
permissions_file = "permissions/review.toml"
permission_preset = "review"
projection_cache_budget_bytes = 2147483648
[plugins.analyzer.config]
strict = true
[bundles."hya/network"]
webfetch.enabled = false
[tools.code.judge]
model = "profile-judge"
"#,
                &[
                    "schema_version = 3",
                    "extends = 1",
                    "projection_cache_budget_bytes = -1",
                    "[context]\ntoken_accounting = 'typo'",
                ][..],
            ),
            (
                Permissions,
                "schema_version = 1",
                r#"
schema_version = 1
default_mode = "bypass"
bypass_ignores_deny = false
allow = ["Bash(git status)"]
ask = ["Bash(git push *)"]
deny = ["Read(.env)"]
additional_directories = ["/tmp/reference"]
[presets.review]
default_mode = "plan"
deny = ["Edit"]
[projects."/repo"]
trust = "all"
allow = ["mcp__docs__search"]
ask = ["WebFetch"]
deny = ["Write"]
additional_directories = ["/tmp/review"]
[projects."/limited"]
trust = "limited"
[projects."/blocked"]
trust = "none"
"#,
                &[
                    "schema_version = 2",
                    "schema_version = 1\nunknown = true",
                    "schema_version = 1\n[projects.'/repo']\ntrust = 'always'",
                    "schema_version = 1\n[projects.'/repo']\nunknown = true",
                    "schema_version = 1\n[presets.review]\ntrust = 'all'",
                ][..],
            ),
            (
                Tui,
                "version = 2\n[startup]\n[todos]\n[subagents]\n[statusline]\n[composer]\n[composer.paste]\n[sidebar]\n[commands]",
                r#"
version = 2
preset = "focus"
theme = "contrast"
vim = true
notifications = false
permission_mode = "manual"
[keys]
F6 = { command = "/layout focus left", scope = "workspace" }
[panes."hya/multi-agent#subagents"]
enabled = true
[presets.focus]
extends = "dock"
statusline = { placement = "band", segments = ["model", "connection", "ctx"] }
[startup]
sections = ["mcp", "bundles"]
[todos]
max_rows = 6
[composer.paste]
collapse_lines = 0
collapse_chars = 1
"#,
                &[
                    "version = 1",
                    "version = 2\n[todos]\nmax_rows = 7",
                    "version = 2\n[statusline]\nplacement = 'above'",
                    "[transcript]",
                ][..],
            ),
        ];
        for (kind, starter, complex, invalid) in cases {
            let schema = generate_schema(kind);
            assert_eq!(schema["$id"], kind.schema_url());
            for (fixture, expected) in [starter, complex]
                .into_iter()
                .map(|s| (s, true))
                .chain(invalid.iter().map(|s| (*s, false)))
            {
                let value = serde_json::to_value(toml::from_str::<toml::Table>(fixture)?)?;
                assert_eq!(
                    accepts(&schema, &schema, &value),
                    expected,
                    "{} fixture:\n{fixture}",
                    kind.as_str()
                );
            }
        }
        Ok(())
    }
}
