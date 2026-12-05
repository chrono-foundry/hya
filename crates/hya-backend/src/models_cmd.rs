//! `hya model list|default`: inspect the effective model catalog and read/set
//! `default_model` in `config.toml`.

use crate::provider::{ProviderCatalogSnapshot, ProviderModel};
use anyhow::Context as _;
use clap::Subcommand;

use crate::app::config;

#[derive(Debug, Subcommand)]
pub(crate) enum ModelCommand {
    /// List the effective model catalog (model cache ∪ config entries).
    List {
        /// Optional provider id filter.
        provider: Option<String>,
        /// Fetch remote model lists into the model cache before listing.
        #[arg(long)]
        refresh: bool,
        /// Emit structured JSON instead of plain lines.
        #[arg(long)]
        json: bool,
    },
    /// Show or set `default_model` in `config.toml`.
    Default {
        /// New default model (`provider/model` or `provider/model#effort`). Omit to display current.
        #[arg(id = "default_model", value_name = "MODEL")]
        model: Option<String>,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
    },
}

pub(crate) fn cmd_models(
    catalog: &ProviderCatalogSnapshot,
    provider: Option<String>,
    json: bool,
) -> anyhow::Result<()> {
    let mut rows: Vec<&ProviderModel> = catalog
        .models()
        .iter()
        .filter(|model| provider.as_deref().is_none_or(|p| model.provider_id == p))
        .collect();
    rows.sort_by(|a, b| (&a.provider_id, &a.model_id).cmp(&(&b.provider_id, &b.model_id)));
    if rows.is_empty() {
        anyhow::bail!("Provider not found: {}", provider.unwrap_or_default());
    }
    if json {
        let items: Vec<serde_json::Value> = rows.into_iter().map(model_json).collect();
        println!("{}", serde_json::to_string_pretty(&items)?);
    } else {
        for model in rows {
            println!("{}/{}", model.provider_id, model.model_id);
        }
    }
    Ok(())
}

pub(crate) fn cmd_default(model: Option<String>, json: bool) -> anyhow::Result<()> {
    let config_path = config::active_config_path();
    match model {
        None => {
            let current =
                config::parse()?.and_then(|parsed| parsed.default_model().map(str::to_string));
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "default_model": current,
                        "config": config_path.display().to_string(),
                    }))?
                );
            } else if let Some(current) = current {
                println!("{current}");
            } else {
                println!("(not set)");
            }
            Ok(())
        }
        Some(value) => {
            let trimmed = value.trim();
            validate_model_ref(trimmed)?;
            config::set_default_model(&config_path, trimmed)
                .map_err(|error| anyhow::anyhow!("{error}"))
                .with_context(|| format!("update {}", config_path.display()))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "default_model": trimmed,
                        "config": config_path.display().to_string(),
                    }))?
                );
            } else {
                println!(
                    "Set default_model to `{trimmed}` in {}",
                    config_path.display()
                );
            }
            Ok(())
        }
    }
}

fn validate_model_ref(value: &str) -> anyhow::Result<()> {
    let (base, effort) = match value.split_once('#') {
        Some((b, e)) => (b, Some(e)),
        None => (value, None),
    };
    let Some((provider, model)) = base.split_once('/') else {
        anyhow::bail!(
            "default model must be `<provider>/<model>` (optionally `#<effort>`), got `{value}`"
        );
    };
    anyhow::ensure!(
        !provider.is_empty() && !model.is_empty() && !value.chars().any(char::is_whitespace),
        "default model must be `<provider>/<model>` without whitespace, got `{value}`"
    );
    if let Some(effort) = effort {
        crate::provider::ReasoningEffort::parse(effort)
            .ok_or_else(|| anyhow::anyhow!("invalid reasoning effort `{effort}` in `{value}`"))?;
    }
    Ok(())
}

fn model_json(model: &ProviderModel) -> serde_json::Value {
    let mut entry = serde_json::json!({
        "ref": format!("{}/{}", model.provider_id, model.model_id),
        "id": model.model_id,
        "provider": model.provider_id,
        "source": model.source.as_str(),
    });
    if let Some(name) = model.display_name.as_deref() {
        entry["name"] = serde_json::json!(name);
    }
    if model.capabilities.max_context > 0 {
        entry["context"] = serde_json::json!(model.capabilities.max_context);
    }
    if model.capabilities.max_output > 0 {
        entry["output"] = serde_json::json!(model.capabilities.max_output);
    }
    if let Some(cost) = model.capabilities.cost {
        entry["cost"] = serde_json::json!(cost);
    }
    if let Some(reasoning) = model.reasoning {
        entry["reasoning"] = serde_json::json!(reasoning);
    }
    entry
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::provider::ModelCatalogSource;

    fn model(provider: &str, id: &str, source: ModelCatalogSource) -> ProviderModel {
        ProviderModel {
            provider_id: provider.to_string(),
            model_id: id.to_string(),
            capabilities: Default::default(),
            reasoning_variants: Vec::new(),
            reasoning_default: None,
            reasoning: None,
            display_name: None,
            source,
        }
    }

    #[test]
    fn model_json_and_default_validation() {
        let mut row = model("gw", "vendor/m", ModelCatalogSource::Overridden);
        row.display_name = Some("Vendor M".to_string());
        row.capabilities.max_context = 64_000;
        row.capabilities.max_output = 4_096;
        row.reasoning = Some(false);
        assert_eq!(
            model_json(&row),
            serde_json::json!({
                "ref": "gw/vendor/m", "id": "vendor/m", "provider": "gw", "source": "override",
                "name": "Vendor M", "context": 64000, "output": 4096, "reasoning": false,
            })
        );
        assert!(validate_model_ref("openai/gpt-5").is_ok());
        assert!(validate_model_ref("openai/gpt-5#high").is_ok());
        assert!(validate_model_ref("gpt-5").is_err());
        assert!(validate_model_ref("openai/gpt-5#bogus").is_err());
        assert!(validate_model_ref("openai/").is_err());
    }
}
