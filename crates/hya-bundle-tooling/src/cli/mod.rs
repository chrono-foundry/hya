//! The `hya bundle` command line: install, remove, enable, list, search,
//! inspect, pack, and verify bundles. The `hya` entry dispatches to [`run`].

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use clap::{Args, Subcommand};
use futures::future::BoxFuture;
use hya_app::bundle_registry::{LoadedBundleRegistryRecord, NamespaceInstallPolicy};

use crate::admin as bundle_admin;

mod claude;
mod install;
mod inventory;
mod schema;
mod smoke;
mod strict;
mod verify;

use install::{InstallInput, install_dispatch, remove};
use inventory::{info, info_file, list, search};
use schema::schema;
use verify::{pack, verify};

/// Where a bundle command reads or writes: `--user` (the installed-bundle
/// registry, the default for install/remove/verify) or `--project`
/// (`.hya/bundles` under the current directory). `list` and `info` show every
/// scope unless one is named.
#[derive(Args, Clone, Copy, Debug, Default)]
pub struct ScopeArgs {
    /// Project scope: bundle source directories under `./.hya/bundles`.
    #[arg(long, conflicts_with = "user")]
    project: bool,
    /// User scope: the installed-bundle registry (default).
    #[arg(long)]
    user: bool,
}

/// One concrete bundle scope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Scope {
    User,
    Project,
}

impl Scope {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

impl ScopeArgs {
    /// Scope a write (or verify) targets: user unless `--project`.
    fn target(self) -> Scope {
        if self.project {
            Scope::Project
        } else {
            Scope::User
        }
    }

    /// Scope a read is narrowed to, or `None` for every scope.
    fn filter(self) -> Option<Scope> {
        if self.project {
            Some(Scope::Project)
        } else if self.user {
            Some(Scope::User)
        } else {
            None
        }
    }
}

/// `hya bundle` subcommands.
#[derive(Subcommand)]
pub enum BundleCommand {
    /// Install a bundle package or a Claude Code plugin source. Asks for
    /// confirmation unless `-y` is given.
    Install {
        /// Bundle package (`.hyabundle`); conflicts with `--claude`.
        #[arg(value_name = "PACKAGE")]
        package: Option<PathBuf>,
        /// Claude Code plugin source: a local directory or
        /// `<marketplace-root>#<entry>` translated into a standard bundle.
        #[arg(long, value_name = "SOURCE")]
        claude: Option<PathBuf>,
        /// Detached Sigstore bundle JSON for a user-scope package install.
        #[arg(
            long,
            value_name = "PATH",
            requires = "package",
            conflicts_with = "claude"
        )]
        sigstore: Option<PathBuf>,
        /// Accept a namespace conflict (replacing the incumbent bundle) and
        /// same-bundle downgrades instead of failing.
        #[arg(long)]
        overwrite: bool,
        /// Scope selection.
        #[command(flatten)]
        scope: ScopeArgs,
        /// Install without asking for confirmation.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Enable a bundle globally.
    Enable {
        /// Bundle id, for example `acme/tools`.
        name: String,
    },
    /// Disable a bundle globally; disabled bundles publish no components.
    Disable {
        /// Bundle id, for example `acme/tools`.
        name: String,
    },
    /// Refresh edited bundles and config in the running backend.
    Refresh,
    /// List bundles with their scope (builtin, user, project).
    List {
        /// Scope selection.
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Search bundles in every scope by a case-insensitive substring over
    /// bundle ids, agent ids, and skill ids.
    Search {
        /// Substring matched against bundle ids, agent ids, and skill ids
        /// (case-insensitive).
        #[arg(value_name = "QUERY", value_parser = parse_search_query)]
        query: String,
        /// Scope selection.
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Remove an installed bundle. Asks for confirmation unless `-y` is given.
    #[command(visible_alias = "uninstall")]
    Remove {
        /// Bundle id, for example `acme/tools`.
        name: String,
        /// Scope selection.
        #[command(flatten)]
        scope: ScopeArgs,
        /// Remove without asking for confirmation.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Deterministically pack a bundle source directory into a `.hyabundle` archive.
    Pack {
        /// Bundle source directory containing `bundle.yaml` or `bundle.hya.md`.
        #[arg(value_name = "SOURCE_DIR")]
        source: PathBuf,
        /// Output `.hyabundle` package path.
        #[arg(value_name = "OUTPUT")]
        output: PathBuf,
    },
    /// Check that a package (`.hyabundle`) or source directory is valid and
    /// would install into a scope, without installing it.
    Verify {
        /// Bundle package (`.hyabundle`) or source directory.
        #[arg(value_name = "PACKAGE")]
        package: PathBuf,
        /// Check as `install --overwrite` would.
        #[arg(long)]
        overwrite: bool,
        /// Validate strict schema, descriptors, determinism, and secret hygiene.
        #[arg(long)]
        strict: bool,
        /// Spawn a process bundle in an isolated copy and verify JSON-RPC 2.0
        /// `initialize` (matching declared tools/hooks/apis) and `shutdown`.
        #[arg(long)]
        protocol_smoke: bool,
        /// Scope selection.
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Show bundle metadata by bundle id or from a package file.
    Info {
        /// Bundle id, or a path to a `.hyabundle` package file.
        #[arg(required_unless_present = "file", conflicts_with = "file")]
        name: Option<String>,
        /// Package file to read.
        #[arg(
            short = 'f',
            long,
            value_name = "FILE",
            required_unless_present = "name",
            conflicts_with = "name"
        )]
        file: Option<PathBuf>,
        /// Scope selection.
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Show the URI-scheme extensions one bundle declares.
    Schema {
        /// Bundle id, or a path to a `.hyabundle` package file.
        name: String,
        /// Scope selection.
        #[command(flatten)]
        scope: ScopeArgs,
    },
}

/// clap value parser for `bundle search <QUERY>`: a query of only whitespace
/// cannot meaningfully substring-match, so reject it at parse time.
fn parse_search_query(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        Err("QUERY must contain at least one non-whitespace character".to_string())
    } else {
        Ok(value.to_string())
    }
}

/// The backend serving a database, as the `hya` entry discovers it.
#[derive(Clone, Debug)]
pub struct RunningBackend {
    /// Base URL a local client connects to.
    pub url: String,
    /// Server process id.
    pub pid: u32,
}

/// Find the running backend of a database (`db`), if one answers.
pub type FindBackend = dyn for<'a> Fn(&'a str) -> BoxFuture<'a, Option<RunningBackend>> + Sync;

/// Run one `hya bundle` subcommand.
///
/// `db`: the backend database whose running daemon (found by `find_backend`)
/// `install` activates the bundle in and `enable`, `disable`, `remove`, and
/// `refresh` refresh.
///
/// # Errors
/// The subcommand fails; the message says why.
pub async fn run(
    command: BundleCommand,
    db: String,
    find_backend: &FindBackend,
) -> anyhow::Result<()> {
    run_inner(command, db, find_backend, None).await
}

/// [`run`] evaluated against an explicit built-in bundle selection (from
/// `--bare`, `--bundles`, or `HYA_BUILTIN_BUNDLES`).
///
/// # Errors
/// Propagates bundle command errors.
pub async fn run_with_selection(
    command: BundleCommand,
    db: String,
    find_backend: &FindBackend,
    selection: &hya_bundle::BuiltinBundleSelection,
) -> anyhow::Result<()> {
    run_inner(command, db, find_backend, Some(selection)).await
}

async fn run_inner(
    command: BundleCommand,
    db: String,
    find_backend: &FindBackend,
    selection: Option<&hya_bundle::BuiltinBundleSelection>,
) -> anyhow::Result<()> {
    crate::install_source_preparer();
    match command {
        BundleCommand::Install {
            package,
            claude,
            sigstore,
            overwrite,
            scope,
            yes,
        } => {
            install_dispatch(
                InstallInput {
                    package,
                    claude,
                    sigstore,
                },
                policy(overwrite),
                scope.target(),
                yes,
                &db,
                find_backend,
            )
            .await
        }
        BundleCommand::Enable { name } => set_enabled(&name, true, &db, find_backend).await,
        BundleCommand::Disable { name } => set_enabled(&name, false, &db, find_backend).await,
        BundleCommand::Refresh => refresh_daemon(&db, None, find_backend).await,
        BundleCommand::List { scope } => list(scope.filter(), selection).await,
        BundleCommand::Search { query, scope } => search(&query, scope.filter(), selection).await,
        BundleCommand::Remove { name, scope, yes } => {
            remove(&name, scope.target(), yes, &db, find_backend).await
        }
        BundleCommand::Pack { source, output } => pack(&source, &output),
        BundleCommand::Verify {
            package,
            overwrite,
            strict,
            protocol_smoke,
            scope,
        } => {
            verify(
                &package,
                policy(overwrite),
                scope.target(),
                strict,
                protocol_smoke,
            )
            .await
        }
        BundleCommand::Info {
            name: Some(name),
            file: None,
            scope,
        } => {
            let as_file = Path::new(&name);
            if name.ends_with(".hyabundle") && as_file.is_file() {
                info_file(as_file)
            } else {
                info(&name, scope.filter()).await
            }
        }
        BundleCommand::Info {
            file: Some(package),
            ..
        } => info_file(&package),
        BundleCommand::Info { .. } => anyhow::bail!("bundle info requires a bundle name"),
        BundleCommand::Schema { name, scope } => schema(&name, scope.filter()).await,
    }
}

async fn set_enabled(
    bundle_id: &str,
    enabled: bool,
    db: &str,
    find_backend: &FindBackend,
) -> anyhow::Result<()> {
    bundle_admin::set_enabled(bundle_id, enabled).await?;
    println!(
        "{} {bundle_id}",
        if enabled { "enabled" } else { "disabled" }
    );
    refresh_daemon(db, Some(bundle_id), find_backend).await
}

/// Ask the running backend to refresh the base and the current Project now.
async fn refresh_daemon(
    db: &str,
    bundle_id: Option<&str>,
    find_backend: &FindBackend,
) -> anyhow::Result<()> {
    if let Some(found) = find_backend(db).await {
        let refreshed = reqwest::Client::new()
            .post(format!("{}/v2/bundles:refresh", found.url))
            .json(&serde_json::json!({ "directory": std::env::current_dir()
                .context("read the current directory")?.to_string_lossy() }))
            .send()
            .await
            .context("ask the backend to refresh its bundles")?
            .error_for_status()
            .context("backend rejected the bundle refresh")?
            .json::<hya_api::v2::RefreshBundlesResponse>()
            .await
            .context("read the backend bundle refresh response")?;
        report_refresh_errors(bundle_id, &refreshed.errors)?;
        if bundle_id.is_none() {
            println!("refreshed bundles: generation={}", refreshed.generation);
        }
    } else if bundle_id.is_none() {
        println!("no backend runs for {db}; nothing to refresh");
    }
    Ok(())
}

fn report_refresh_errors(
    id: Option<&str>,
    errors: &[hya_api::v2::BundleRefreshError],
) -> anyhow::Result<()> {
    let mut failures = Vec::new();
    for error in errors {
        let message = format!("{}: {}", error.bundle_id, error.message);
        if id.is_none_or(|id| error.bundle_id == id) {
            failures.push(message);
        } else {
            eprintln!("warning: {message}");
        }
    }
    anyhow::ensure!(
        failures.is_empty(),
        "backend bundle refresh failed:\n  {}",
        failures.join("\n  ")
    );
    Ok(())
}

fn policy(overwrite: bool) -> NamespaceInstallPolicy {
    if overwrite {
        NamespaceInstallPolicy::OverwriteConflicts
    } else {
        NamespaceInstallPolicy::DenyConflicts
    }
}

/// Project bundle directory of the current working directory:
/// `$CWD/.hya/bundles`. `hya bundle install|remove --project` legitimately
/// uses the caller's cwd directly (unlike the runtime, which loads project
/// bundles per registered Project from every Project root — see
/// `hya_app::ProjectScopeRefresh`).
fn project_bundles_dir() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    Some(cwd.join(".hya/bundles"))
}

/// Project scope root: `.hya/bundles` under the current directory, the same
/// directory the runtime loads project bundles from.
fn project_dir() -> anyhow::Result<PathBuf> {
    project_bundles_dir().context("resolve the current directory for --project")
}

async fn installed_record_if_exists(
    id: &str,
) -> anyhow::Result<Option<(LoadedBundleRegistryRecord, bool)>> {
    let Some(registry) = bundle_admin::existing_registry().await? else {
        return Ok(None);
    };
    let snapshot = registry
        .snapshot_with_catalogs()
        .await
        .map_err(bundle_admin::store_error)?;
    let enabled = !registry.disabled_bundle_ids().await?.contains(id);
    if let Some(row) = snapshot.unreadable.iter().find(|row| row.bundle_id == id) {
        anyhow::bail!(
            "installed bundle {id} is unreadable{}: {}",
            if enabled { "" } else { " (disabled)" },
            row.error
        );
    }
    Ok(snapshot
        .bundles
        .into_iter()
        .find(|loaded| loaded.record.bundle_id == id)
        .map(|loaded| (loaded, enabled)))
}

fn hex_digest(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

#[cfg(test)]
mod tests;
