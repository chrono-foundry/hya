//! The `hya bundle` command line: install, remove, enable, list, search,
//! inspect, pack, and verify bundles. The `hya` entry dispatches to [`run`].

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use clap::{Args, Subcommand};
use futures::future::BoxFuture;
use hya_app::bundle_registry::{LoadedBundleRegistryRecord, NamespaceInstallPolicy};

use crate::admin as bundle_admin;

mod claude;
pub(crate) mod install;
mod inventory;
mod registry;
pub use registry::RegistryCommand;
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
        /// Local package, registry bundle ID with optional @version, or git:<url>#<ref>.
        #[arg(value_name = "TARGET", conflicts_with_all = ["claude", "profile"])]
        package: Option<PathBuf>,
        /// Claude Code plugin source: a local directory or
        /// `<marketplace-root>#<entry>` translated into a standard bundle.
        #[arg(long, value_name = "SOURCE", conflicts_with_all = ["profile", "registry"])]
        claude: Option<PathBuf>,
        /// Install all bundles from a named registry profile.
        #[arg(long)]
        profile: Option<String>,
        /// Registry name or direct HTTPS, loopback HTTP, or file:// URL.
        #[arg(long)]
        registry: Option<String>,
        /// Require verified official provenance for every registry bundle in the dependency closure.
        #[arg(long, conflicts_with_all = ["claude", "sigstore"])]
        require_official: bool,
        /// Build native bundles from their pinned source when no prebuilt archive matches.
        #[arg(long, conflicts_with_all = ["claude", "sigstore"])]
        from_source: bool,
        /// Install and select the exact Rust toolchain for a native source build.
        #[arg(long, conflicts_with_all = ["claude", "sigstore"])]
        auto_toolchain: bool,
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
    /// Manage the configured static registries.
    #[command(subcommand)]
    Registry(registry::RegistryCommand),
    /// Upgrade installed user bundles from the configured registries.
    Upgrade {
        /// Qualified bundle ID.
        #[arg(
            value_name = "BUNDLE_ID",
            required_unless_present = "all",
            conflicts_with = "all"
        )]
        name: Option<String>,
        /// Check every installed user bundle.
        #[arg(long)]
        all: bool,
        /// Registry name or direct HTTPS, loopback HTTP, or file:// URL.
        #[arg(long)]
        registry: Option<String>,
        /// Install without asking for confirmation.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Export a registry profile for offline installation.
    Mirror {
        /// Profile to export.
        #[arg(long)]
        profile: String,
        /// Rust target triple.
        #[arg(long)]
        target: String,
        /// Native ABI digest (defaults to the running host's digest).
        #[arg(long)]
        abi_digest: Option<String>,
        /// Output directory.
        #[arg(long)]
        out: PathBuf,
        /// Registry name or direct HTTPS, loopback HTTP, or file:// URL.
        #[arg(long)]
        registry: Option<String>,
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
        /// (case-insensitive). Pass an empty string to list a remote catalog.
        #[arg(value_name = "QUERY")]
        query: String,
        /// Search the configured remote registries.
        #[arg(long)]
        remote: bool,
        /// Only include installed user or project bundles.
        #[arg(long)]
        installed: bool,
        /// Search a single registry or direct file:// mirror URL.
        #[arg(long)]
        registry: Option<String>,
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
        /// Read the manifest from a named registry or direct file:// mirror URL.
        #[arg(long, conflicts_with = "file")]
        registry: Option<String>,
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
            profile,
            registry,
            sigstore,
            require_official,
            from_source,
            auto_toolchain,
            overwrite,
            scope,
            yes,
        } => {
            let install = registry::InstallOptions {
                policy: policy(overwrite),
                scope: scope.target(),
                require_official,
                yes,
                db: &db,
                find_backend,
            };
            if let Some(git) = package
                .as_deref()
                .and_then(Path::to_str)
                .filter(|value| value.starts_with("git:"))
            {
                anyhow::ensure!(sigstore.is_none(), "--sigstore requires a local .hyabundle");
                anyhow::ensure!(
                    !require_official,
                    "--require-official requires a registry archive"
                );
                return registry::install_git(git, registry.as_deref(), auto_toolchain, &install)
                    .await;
            }
            let remote = package
                .as_deref()
                .and_then(Path::to_str)
                .filter(|target| {
                    registry.is_some()
                        || (!target.ends_with(".hyabundle") && !Path::new(target).exists())
                })
                .and_then(|target| target.parse::<crate::registry::BundleSpec>().ok());
            if profile.is_some() || remote.is_some() || registry.is_some() {
                anyhow::ensure!(sigstore.is_none(), "--sigstore requires a local .hyabundle");
                anyhow::ensure!(
                    profile.is_some() || remote.is_some(),
                    "expected a bundle ID or --profile"
                );
                return registry::install(
                    remote,
                    profile.as_deref(),
                    registry.as_deref(),
                    (from_source, auto_toolchain),
                    &install,
                )
                .await;
            }
            anyhow::ensure!(
                !from_source && !auto_toolchain,
                "source build flags require a registry or Git source"
            );
            anyhow::ensure!(
                !require_official,
                "--require-official requires a registry archive"
            );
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
        BundleCommand::Registry(command) => registry::manage(command).await,
        BundleCommand::Upgrade {
            name,
            all: _,
            registry,
            yes,
        } => {
            let options = registry::InstallOptions {
                policy: policy(false),
                scope: Scope::User,
                require_official: false,
                yes,
                db: &db,
                find_backend,
            };
            registry::upgrade(name.as_deref(), registry.as_deref(), &options).await
        }
        BundleCommand::Mirror {
            profile,
            target,
            abi_digest,
            out,
            registry,
        } => {
            let mut selection = crate::registry::ArtifactTarget::current()?;
            selection.target = target;
            if let Some(abi_digest) = abi_digest {
                selection.abi_digest = abi_digest;
            }
            let clients = crate::registry::RegistryConfig::load()?.clients(registry.as_deref())?;
            crate::registry::mirror_profile(&clients, &profile, &selection, &out).await
        }
        BundleCommand::Enable { name } => set_enabled(&name, true, &db, find_backend).await,
        BundleCommand::Disable { name } => set_enabled(&name, false, &db, find_backend).await,
        BundleCommand::Refresh => refresh_daemon(&db, None, find_backend).await,
        BundleCommand::List { scope } => list(scope.filter(), selection).await,
        BundleCommand::Search {
            query,
            scope,
            remote,
            installed,
            registry: selected,
        } => {
            if remote || selected.is_some() {
                registry::search(&query, selected.as_deref(), installed, scope.filter()).await
            } else {
                search(&query, scope.filter(), selection, installed).await
            }
        }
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
            registry: selected,
            scope,
        } => {
            let as_file = Path::new(&name);
            if selected.is_some() {
                registry::info(&name, selected.as_deref()).await
            } else if name.ends_with(".hyabundle") && as_file.is_file() {
                info_file(as_file)
            } else {
                match info(&name, scope.filter()).await {
                    Err(err)
                        if scope.filter().is_none()
                            && crate::registry::qualified_id(&name).is_ok()
                            && matches!(
                                err.downcast_ref(),
                                Some(
                                    hya_app::bundle_registry::BundleRegistryError::BundleNotFound { .. }
                                )
                            ) =>
                    {
                        registry::info(&name, None).await
                    }
                    other => other,
                }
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
