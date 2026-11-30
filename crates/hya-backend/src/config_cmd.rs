use std::path::{Path, PathBuf};

use anyhow::Context as _;
use clap::Subcommand;
use hya_app::config::{
    ConfigSource, EffectiveConfigReport, active_config_path, load_effective_config,
    models_path_from_report, profile_path,
    schema::{ConfigSchemaKind, render_schema_json},
    validate_models_file,
};
use serde_json::{Value, json};

#[derive(Subcommand)]
pub(crate) enum ConfigCommand {
    /// Print or write the schema for a declarative TOML file.
    Schema {
        /// Schema name.
        #[arg(default_value = "config", value_parser = ["config", "models", "profile", "tui", "permissions"])]
        kind: String,
        /// Write the schema to this file.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Check configuration files for the selected profile and Project.
    Validate {
        /// Look up the registered Project for this directory.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Emit a JSON result.
        #[arg(long)]
        json: bool,
    },
    /// Show merged configuration with secret values redacted.
    Show {
        /// Include source information in text output.
        #[arg(long)]
        effective: bool,
        /// Emit a JSON object with configuration and provenance.
        #[arg(long)]
        json: bool,
    },
    /// List the resolved configuration, data, state, and cache paths.
    Paths {
        /// Emit paths as JSON.
        #[arg(long)]
        json: bool,
    },
}

pub(crate) async fn run(
    command: ConfigCommand,
    db: &str,
    model: Option<String>,
    bare: bool,
    bundles: Option<&str>,
    yolo: bool,
) -> anyhow::Result<()> {
    if let ConfigCommand::Schema { kind, output } = command {
        let kind = ConfigSchemaKind::parse(&kind).context("unknown configuration schema")?;
        let schema = render_schema_json(kind)?;
        if let Some(path) = output {
            std::fs::write(&path, schema).with_context(|| format!("write {}", path.display()))?;
        } else {
            print!("{schema}");
        }
        return Ok(());
    }

    let paths = hya_paths::HyaPaths::from_env();
    let state = paths
        .state_dir
        .as_deref()
        .unwrap_or(Path::new(".local/state/hya"));
    let db = crate::absolute_db(if db.is_empty() {
        state.join("sessions.db").to_string_lossy().into_owned()
    } else {
        db.to_owned()
    });
    let config = active_config_path();
    let tui = env_path("HYA_TUI_TOML")
        .or_else(|| env_path("HYA_TUI_CONFIG").map(|path| path.with_file_name("tui.toml")))
        .unwrap_or_else(|| {
            paths
                .config_dir
                .as_deref()
                .unwrap_or(Path::new(".config/hya"))
                .join("tui.toml")
        });

    let report = async |dir, show| {
        let roots = registered_roots(&db, dir).await?;
        let result = (|| {
            let policy = hya_app::config::PermissionsStore::open(
                hya_app::config::active_permissions_path()?,
            )?;
            let trust = hya_app::config::runtime_roots_trust(&policy.snapshot(), &roots);
            load_effective_config(&config, &trust.trusted_all_roots)
        })();
        // TOML errors can contain entire source lines, including credentials.
        let report = if show {
            result.map_err(|_| {
                anyhow::anyhow!(
                    "invalid configuration for {}; run hya config validate for diagnostics",
                    config.display()
                )
            })?
        } else {
            result?
        };
        Ok::<_, anyhow::Error>((report, roots))
    };

    match command {
        ConfigCommand::Schema { .. } => unreachable!(),
        ConfigCommand::Validate { dir, json } => {
            let result = async {
                hya_app::config::validate_base_config(&config)?;
                let (report, _) = report(dir, false).await?;
                report.validate(&config)?;
                validate_models_file(&models_path_from_report(&config, &report))?;
                hya_app::config::validate_tui_file(&tui)
            }
            .await;
            match result {
                Ok(()) if json => println!("{}", json!({"ok": true})),
                Ok(()) => println!("Configuration OK"),
                Err(error) if json => {
                    println!("{}", json!({"ok": false, "error": format!("{error:#}")}));
                    std::process::exit(1);
                }
                Err(error) => return Err(error),
            }
        }
        ConfigCommand::Show { effective, json } => {
            let (mut report, _) = report(None, true).await?;
            report
                .apply_cli(model, bare, bundles, yolo)
                .map_err(|_| anyhow::anyhow!("invalid CLI configuration override"))?;
            show(report, effective, json)?;
        }
        ConfigCommand::Paths { json } => {
            let (report, roots) = report(None, false).await?;
            let active_profile = report.settings.active_profile();
            let root = roots.first();
            let values = json!({
                "hya_home": env_path("HYA_HOME"),
                "config_dir": paths.config_dir,
                "data_dir": paths.data_dir,
                "state_dir": state,
                "cache_dir": paths.cache_dir,
                "config_file": config,
                "models_file": models_path_from_report(&config, &report),
                "permissions_file": hya_app::config::permissions_path_from_report(&config, &report),
                "profiles_dir": config.with_file_name("profiles"),
                "active_profile": active_profile,
                "active_profile_file": profile_path(&config, active_profile)?,
                "auth_file": hya_app::auth::auth_file_path(),
                "tui_config_file": tui,
                "tui_state_file": env_path("HYA_TUI_STATE").or_else(|| env_path("HYA_TUI_CONFIG")).unwrap_or_else(|| state.join("tui-state.json")),
                "models_registry_cache": paths.cache_dir.as_ref().map(|path| path.join("models-registry.json")),
                "models_discovered_dir": paths.cache_dir.as_ref().map(|path| path.join("models-discovered")),
                "db_file": db,
                "project_root": root,
                "project_config_file": root.map(|path| path.join(".hya/config.toml")),
                "project_local_config_file": root.map(|path| path.join(".hya/config.local.toml")),
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&values)?);
            } else if let Some(values) = values.as_object() {
                for (name, value) in values {
                    if let Some(value) = value.as_str() {
                        println!("{name} = {value}");
                    }
                }
            }
        }
    }
    Ok(())
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(crate) async fn registered_roots(
    db: &str,
    dir: Option<PathBuf>,
) -> anyhow::Result<Vec<PathBuf>> {
    let dir = match dir {
        Some(dir) => dir
            .canonicalize()
            .with_context(|| format!("resolve {}", dir.display()))?,
        None => std::env::current_dir().context("resolve current directory")?,
    };
    if db == ":memory:" {
        return Ok(Vec::new());
    }
    if !db.starts_with("file:") && !db.starts_with("sqlite:") && !Path::new(db).try_exists()? {
        return Ok(Vec::new());
    }
    let store = hya_store::SessionStore::connect_read_only(db)
        .await
        .with_context(|| format!("open existing database read-only at {db}"))?;
    Ok(hya_engine::catalog_scope::resolve_project(&store, &dir)
        .await?
        .map(|project| project.roots.into_iter().map(PathBuf::from).collect())
        .unwrap_or_default())
}

fn source_label(source: &ConfigSource) -> String {
    match source {
        ConfigSource::Default => "default".into(),
        ConfigSource::Env(name) => format!("env:{name}"),
        ConfigSource::Cli(flag) => format!("cli:{flag}"),
        ConfigSource::Profile { path, .. }
        | ConfigSource::BaseConfig(path)
        | ConfigSource::ProjectShared(path)
        | ConfigSource::ProjectLocal(path)
        | ConfigSource::ExternalBundle(path)
        | ConfigSource::Policy(path) => path.display().to_string(),
    }
}

pub(crate) fn redact_config_json(effective: &mut Value) {
    if let Some(bundles) = effective.get_mut("bundles").and_then(Value::as_object_mut) {
        for (id, settings) in bundles {
            if id != "builtin" {
                redact(settings, true);
            }
        }
    }
    if let Some(plugins) = effective.get_mut("plugins").and_then(Value::as_object_mut) {
        for plugin in plugins.values_mut() {
            if let Some(config) = plugin.get_mut("config") {
                redact(config, true);
            }
        }
    }
    redact(effective, false);
}

fn show(report: EffectiveConfigReport, sources: bool, json: bool) -> anyhow::Result<()> {
    let mut effective = serde_json::to_value(report.table)?;
    redact_config_json(&mut effective);
    let provenance = report
        .provenance
        .into_iter()
        .map(|(key, sources)| (key, sources.iter().map(source_label).collect::<Vec<_>>()))
        .collect::<Vec<_>>();
    if json {
        let provenance = provenance
            .into_iter()
            .map(|(key, sources)| json!({"key": key, "sources": sources}))
            .collect::<Vec<_>>();
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"effective": effective, "provenance": provenance})
            )?
        );
    } else {
        println!("{}", serde_json::to_string_pretty(&effective)?);
        if sources {
            for (key, sources) in provenance {
                println!("# {}: {}", key.join("."), sources.join(" -> "));
            }
        }
    }
    Ok(())
}

fn redact(value: &mut Value, sensitive: bool) {
    match value {
        Value::Object(table) => {
            for (key, value) in table {
                let normalized = key.to_ascii_lowercase().replace(['-', '_'], "");
                let secret = normalized != "tokenaccounting"
                    && ([
                        "apikey",
                        "token",
                        "secret",
                        "password",
                        "authorization",
                        "credential",
                        "privatekey",
                        "cookie",
                    ]
                    .iter()
                    .any(|word| normalized.contains(word))
                        || matches!(
                            normalized.as_str(),
                            "key" | "env" | "headers" | "command" | "url" | "baseurl"
                        ));
                redact(value, sensitive || secret);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| redact(item, sensitive)),
        Value::String(text)
            if text
                .strip_prefix("{env:")
                .and_then(|name| name.strip_suffix('}'))
                .is_some_and(|name| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                }) => {}
        _ if sensitive => *value = json!("<redacted>"),
        _ => {}
    }
}
