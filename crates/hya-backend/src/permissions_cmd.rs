use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use clap::{Subcommand, ValueEnum};
use hya_app::config::{self, PermissionRuleScope, PermissionsStore, ProjectTrust, RuleBucket};
use serde_json::{Value, json};

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum TrustLevel {
    None,
    Limited,
    All,
}

impl From<TrustLevel> for ProjectTrust {
    fn from(level: TrustLevel) -> Self {
        match level {
            TrustLevel::None => Self::None,
            TrustLevel::Limited => Self::Limited,
            TrustLevel::All => Self::All,
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum TrustCommand {
    /// Record a decision for PATH (defaults to the working directory).
    Set {
        level: TrustLevel,
        path: Option<PathBuf>,
    },
    /// Show the decision and detected project artifacts.
    Show { path: Option<PathBuf> },
    /// List recorded trust decisions.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Trust Project-local resources.
    All { path: Option<PathBuf> },
    /// Open with user-local resources.
    Limited { path: Option<PathBuf> },
    /// Refuse to open the Project.
    None { path: Option<PathBuf> },
    #[command(external_subcommand)]
    PathFirst(Vec<OsString>),
}

pub(crate) fn trust(command: TrustCommand) -> anyhow::Result<()> {
    let config_path = config::active_config_path();
    let (level, path) = match command {
        TrustCommand::Set { level, path } => (level.into(), path),
        TrustCommand::All { path } => (ProjectTrust::All, path),
        TrustCommand::Limited { path } => (ProjectTrust::Limited, path),
        TrustCommand::None { path } => (ProjectTrust::None, path),
        TrustCommand::PathFirst(args) => {
            let [path, level] = args.as_slice() else {
                anyhow::bail!("expected hya trust <path> <none|limited|all>");
            };
            let level = level
                .to_str()
                .and_then(ProjectTrust::parse)
                .context("trust must be none, limited, or all")?;
            (level, Some(path.into()))
        }
        TrustCommand::Show { path } => {
            let view = config::inspect_project_trust(&config_path, &working_dir(path)?)?;
            println!(
                "{}: {}",
                view.canonical_path.display(),
                view.trust.map_or("undecided", |trust| trust.as_str())
            );
            for artifact in view.detected_artifacts {
                println!("  {artifact}");
            }
            return Ok(());
        }
        TrustCommand::List { json } => {
            let rows = config::list_project_trusts(&config_path)?;
            if json {
                print_json(&json!(
                    rows.into_iter()
                        .map(|(path, trust)| json!({"path": path, "trust": trust}))
                        .collect::<Vec<_>>()
                ))?;
            } else {
                for (path, trust) in rows {
                    println!("{trust}\t{}", path.display());
                }
            }
            return Ok(());
        }
    };
    let path = working_dir(path)?;
    let canonical = config::inspect_project_trust(&config_path, &path)?.canonical_path;
    config::set_project_trust(&config_path, &canonical, level)?;
    println!("{}: {level}", canonical.display());
    Ok(())
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Bucket {
    Allow,
    Ask,
    Deny,
}

impl From<Bucket> for RuleBucket {
    fn from(bucket: Bucket) -> Self {
        match bucket {
            Bucket::Allow => Self::Allow,
            Bucket::Ask => Self::Ask,
            Bucket::Deny => Self::Deny,
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum PermissionsCommand {
    /// Show the effective permissions for a directory and profile.
    Show {
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// List stored permission rules and their IDs.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Add a Claude Code Tool(pattern) rule.
    Add {
        bucket: Bucket,
        rule: String,
        #[arg(long)]
        project: Option<PathBuf>,
    },
    /// Revoke a rule by ID or exact rule text.
    Revoke {
        id_or_rule: String,
        #[arg(long)]
        project: Option<PathBuf>,
    },
}

pub(crate) async fn permissions(command: PermissionsCommand, db: &str) -> anyhow::Result<()> {
    let config_path = config::active_config_path();
    match command {
        PermissionsCommand::Show { dir, json } => {
            let dir = working_dir(dir)?;
            let view = config::inspect_project_trust(&config_path, &dir)?;
            let mut roots = crate::config_cmd::registered_roots(
                &crate::absolute_db(crate::resolve_interactive_db(db)),
                Some(dir),
            )
            .await?;
            let permissions =
                PermissionsStore::open(config::active_permissions_path()?)?.snapshot();
            let registered = !roots.is_empty();
            if !registered {
                roots.push(view.canonical_path.clone());
            }
            let trust = config::effective_roots_trust(&permissions, &roots);
            let effective_trust = if trust.has_blocked || view.trust == Some(ProjectTrust::None) {
                ProjectTrust::None
            } else if hya_engine::catalog_scope::trusted_workdir(
                &view.canonical_path,
                &roots,
                &trust.trusted_all_roots,
            ) {
                ProjectTrust::All
            } else {
                ProjectTrust::Limited
            };
            let trusted_roots = if registered && effective_trust != ProjectTrust::None {
                trust.trusted_all_roots.as_slice()
            } else {
                &[]
            };
            let report = config::load_effective_config(&config_path, trusted_roots)?;
            let spec = config::effective_permission_spec(
                &permissions,
                report.settings.permission_preset(),
                &roots,
                None,
            )?;
            let values = json!({
                "default_mode": spec.default_mode.as_str(),
                "bypass_ignores_deny": spec.bypass_ignores_deny,
                "allow": spec.allow,
                "ask": spec.ask,
                "deny": spec.deny,
                "additional_directories": spec.additional_directories,
                "trust": effective_trust,
            });
            if json {
                print_json(&values)?;
            } else if let Some(fields) = values.as_object() {
                for (name, value) in fields {
                    println!("{name} = {value}");
                }
            }
        }
        PermissionsCommand::List { json } => {
            let rows = config::list_permission_rules(&config_path)?;
            let mut values = Vec::new();
            for row in rows {
                let scope = match row.scope {
                    PermissionRuleScope::Global => "global".to_owned(),
                    PermissionRuleScope::Project(path) => path.to_string_lossy().into_owned(),
                };
                let bucket = row.bucket.as_str();
                if json {
                    values.push(
                        json!({"id": row.id, "scope": scope, "bucket": bucket, "rule": row.rule}),
                    );
                } else {
                    println!("{}\t{scope}\t{bucket}\t{}", row.id, row.rule);
                }
            }
            if json {
                print_json(&Value::Array(values))?;
            }
        }
        PermissionsCommand::Add {
            bucket,
            rule,
            project,
        } => {
            config::add_permission_rule(&config_path, project.as_deref(), bucket.into(), &rule)?;
        }
        PermissionsCommand::Revoke {
            id_or_rule,
            project,
        } => {
            let row = config::list_permission_rules(&config_path)?
                .into_iter()
                .find(|row| row.id == id_or_rule);
            let removed = if let Some(row) = row {
                let root = match &row.scope {
                    PermissionRuleScope::Global => None,
                    PermissionRuleScope::Project(root) => Some(root.as_path()),
                };
                if let Some(path) = project {
                    let canonical =
                        config::inspect_project_trust(&config_path, &path)?.canonical_path;
                    anyhow::ensure!(
                        root == Some(canonical.as_path()),
                        "permission rule is outside the selected Project scope"
                    );
                }
                config::remove_permission_rule(&config_path, root, Some(row.bucket), &row.rule)?
            } else {
                config::remove_permission_rule(&config_path, project.as_deref(), None, &id_or_rule)?
            };
            anyhow::ensure!(removed, "permission rule not found: {id_or_rule}");
        }
    }
    Ok(())
}

fn working_dir(path: Option<PathBuf>) -> std::io::Result<PathBuf> {
    match path {
        Some(path) => Ok(path),
        None => std::env::current_dir(),
    }
}

fn print_json(value: &Value) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

pub(crate) fn preflight(dir: &Path, cli_trust: Option<ProjectTrust>) -> anyhow::Result<()> {
    let view = config::inspect_project_trust(&config::active_config_path(), dir)?;
    anyhow::ensure!(
        view.trust != Some(ProjectTrust::None),
        "project {} is blocked by permissions.toml; run `hya trust <path> limited|all` to allow opening",
        view.canonical_path.display()
    );
    if view.trust.is_none()
        && cli_trust != Some(ProjectTrust::All)
        && !view.detected_artifacts.is_empty()
    {
        eprintln!(
            "hya: project trust is undecided; opening in limited mode (see `hya trust --help`)"
        );
    }
    Ok(())
}
