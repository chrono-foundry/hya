use std::path::PathBuf;

use hya_backend::app::agent_model_config::AgentModelConfigFiles;
use hya_backend::app::config::{
    ModelEntryOverride, remove_model_entry, set_model_entry, upsert_provider_entry,
};
use hya_backend::engine::AgentOrigin;
use hya_native_v3_wire::domain::ModelRef;

fn config_path() -> anyhow::Result<PathBuf> {
    let root = std::env::temp_dir().join(format!(
        "hya-config-edit-{}",
        hya_native_v3_wire::domain::SessionId::new()
    ));
    std::fs::create_dir(&root)?;
    Ok(root.join("config.toml"))
}

#[test]
fn provider_model_and_agent_edits_preserve_comments_blank_lines_and_order() -> anyhow::Result<()> {
    let path = config_path()?;
    let original = r#"# My Hya config
schema_version = 3
default_model = "gw/first"

# Agent pins
[agents.hya-main]
model = "gw/first" # pin
reasoning = "high"

# Last comment
"#;
    let models_path = path.with_file_name("models.toml");
    let models = r#"schema_version = 1

# Routes
[providers.gw]
kind = "openai" # protocol
base_url = "https://old.example"
models = [
    "first", # preferred
    { id = "second", name = "Original" }, # backup
]

"#;
    std::fs::write(&models_path, models)?;
    std::fs::write(&path, original)?;
    upsert_provider_entry(&path, "gw", "openai", "https://new.example")?;
    set_model_entry(
        &path,
        "gw",
        "second",
        &ModelEntryOverride {
            display_name: Some("Backup".into()),
            ..Default::default()
        },
    )?;
    let files = AgentModelConfigFiles::new(path.clone());
    files.set_model(
        AgentOrigin::Bundle {
            bundle_id: "hya/core-agents",
        },
        "hya-main",
        Some(&ModelRef::new("gw/second")),
    )?;
    assert_eq!(
        std::fs::read_to_string(&models_path)?,
        models
            .replace("https://old.example", "https://new.example")
            .replace("Original", "Backup")
    );
    let expected = original.replace("model = \"gw/first\" # pin", "model = \"gw/second\" # pin");
    assert_eq!(std::fs::read_to_string(&path)?, expected);
    assert!(remove_model_entry(&path, "gw", "second")?);
    assert!(!remove_model_entry(&path, "gw", "second")?);
    std::fs::remove_dir_all(
        path.parent()
            .ok_or_else(|| anyhow::anyhow!("missing fixture directory"))?,
    )?;
    Ok(())
}

#[test]
fn concurrent_agent_and_provider_edits_update_their_respective_files() -> anyhow::Result<()> {
    let path = config_path()?;
    std::thread::scope(|scope| {
        let provider =
            scope.spawn(|| upsert_provider_entry(&path, "gw", "openai", "https://gw.example"));
        let agent = scope.spawn(|| {
            AgentModelConfigFiles::new(path.clone()).set_model(
                AgentOrigin::Builtin,
                "hya-main",
                Some(&ModelRef::new("gw/model")),
            )
        });
        provider
            .join()
            .map_err(|_| anyhow::anyhow!("provider edit panicked"))??;
        agent
            .join()
            .map_err(|_| anyhow::anyhow!("agent edit panicked"))??;
        Ok::<(), anyhow::Error>(())
    })?;
    let text = std::fs::read_to_string(&path)?;
    assert!(
        std::fs::read_to_string(path.with_file_name("models.toml"))?.contains("[providers.gw]")
    );
    assert!(text.contains("model = \"gw/model\""));
    std::fs::remove_dir_all(
        path.parent()
            .ok_or_else(|| anyhow::anyhow!("missing fixture directory"))?,
    )?;
    Ok(())
}
