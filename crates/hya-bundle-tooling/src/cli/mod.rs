//! The `hya bundle` command line: install, remove, enable, list, search,
//! inspect, pack, and verify bundles. The `hya` entry dispatches to [`run`].

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use clap::{Subcommand, ValueEnum};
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
pub use verify::conformance as verify_conformance;
use verify::{pack, verify};

/// Target scope for mutating or verifying a bundle (`user` or `project`).
#[derive(ValueEnum, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WriteScope {
    /// User scope: the installed-bundle registry (default).
    #[default]
    User,
    /// Project scope: bundle source directories under `./.hya/bundles`.
    Project,
}

/// Filter scope for read-only bundle inspection (`all`, `builtin`, `user`, `project`).
#[derive(ValueEnum, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReadScope {
    /// Every scope (default).
    #[default]
    All,
    /// Built-in first-party and preset bundles only.
    Builtin,
    /// User-installed bundles only.
    User,
    /// Project bundles under `./.hya/bundles` only.
    Project,
}

/// One concrete writable bundle scope.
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

impl From<WriteScope> for Scope {
    fn from(scope: WriteScope) -> Self {
        match scope {
            WriteScope::User => Self::User,
            WriteScope::Project => Self::Project,
        }
    }
}

/// Concrete read filter for bundle queries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScopeFilter {
    Builtin,
    User,
    Project,
}

impl ScopeFilter {
    fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

impl ReadScope {
    fn filter(self) -> Option<ScopeFilter> {
        match self {
            Self::All => None,
            Self::Builtin => Some(ScopeFilter::Builtin),
            Self::User => Some(ScopeFilter::User),
            Self::Project => Some(ScopeFilter::Project),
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
        #[arg(
            long,
            value_name = "SOURCE",
            conflicts_with_all = ["package", "profile", "registry"]
        )]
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
        /// Target scope (`user` or `project`).
        #[arg(long, value_enum, default_value_t = WriteScope::User)]
        scope: WriteScope,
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
        /// Scope filter (`all`, `builtin`, `user`, `project`).
        #[arg(long, value_enum, default_value_t = ReadScope::All)]
        scope: ReadScope,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Search bundles by a case-insensitive substring over bundle, agent, skill,
    /// and tool ids.
    Search {
        /// Substring matched against bundle, agent, skill, and tool ids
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
        /// Scope filter (`all`, `builtin`, `user`, `project`).
        #[arg(long, value_enum, default_value_t = ReadScope::All)]
        scope: ReadScope,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Remove an installed bundle. Asks for confirmation unless `-y` is given.
    Remove {
        /// Bundle id, for example `acme/tools`.
        name: String,
        /// Target scope (`user` or `project`).
        #[arg(long, value_enum, default_value_t = WriteScope::User)]
        scope: WriteScope,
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
    /// Check installability or run the Native ABI v3 conformance profile.
    Verify {
        /// Bundle package, source directory, or compiled library with --conformance.
        #[arg(value_name = "PACKAGE_OR_LIBRARY")]
        package: PathBuf,
        /// Run the Native ABI v3 conformance profile against a compiled library.
        #[arg(long, conflicts_with_all = ["overwrite", "strict", "protocol_smoke", "scope", "json"])]
        conformance: bool,
        /// Internal worker entry used by the conformance supervisor.
        #[arg(long, hide = true, requires = "conformance")]
        conformance_worker: bool,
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
        /// Target scope (`user` or `project`).
        #[arg(long, value_enum, default_value_t = WriteScope::User)]
        scope: WriteScope,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Show bundle metadata by bundle id or from a `.hyabundle` package file.
    Info {
        /// Bundle id, or a path to a `.hyabundle` package file.
        #[arg(value_name = "BUNDLE_ID_OR_FILE")]
        target: String,
        /// Read the manifest from a named registry or direct file:// mirror URL.
        #[arg(long)]
        registry: Option<String>,
        /// Scope filter (`all`, `builtin`, `user`, `project`).
        #[arg(long, value_enum, default_value_t = ReadScope::All)]
        scope: ReadScope,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Show the URI-scheme extensions one bundle declares.
    Schema {
        /// Bundle id, or a path to a `.hyabundle` package file.
        #[arg(value_name = "BUNDLE_ID_OR_FILE")]
        target: String,
        /// Scope filter (`all`, `builtin`, `user`, `project`).
        #[arg(long, value_enum, default_value_t = ReadScope::All)]
        scope: ReadScope,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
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
    run_inner(command, db, find_backend, None, false).await
}

/// [`run`] evaluated against an explicit built-in bundle selection (from
/// `--bare`, `--bundles`, or `HYA_BUILTIN_BUNDLES`) and optional `--pure`.
///
/// # Errors
/// Propagates bundle command errors.
pub async fn run_with_selection(
    command: BundleCommand,
    db: String,
    find_backend: &FindBackend,
    selection: &hya_bundle::BuiltinBundleSelection,
    pure: bool,
) -> anyhow::Result<()> {
    run_inner(command, db, find_backend, Some(selection), pure).await
}

async fn run_inner(
    command: BundleCommand,
    db: String,
    find_backend: &FindBackend,
    selection: Option<&hya_bundle::BuiltinBundleSelection>,
    pure: bool,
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
                scope: scope.into(),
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
                scope.into(),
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
                policy: NamespaceInstallPolicy::UpgradeNativeAbi,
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
                selection.allow_v3 = false;
            }
            let clients = crate::registry::RegistryConfig::load()?.clients(registry.as_deref())?;
            crate::registry::mirror_profile(&clients, &profile, &selection, &out).await
        }
        BundleCommand::Enable { name } => set_enabled(&name, true, &db, find_backend).await,
        BundleCommand::Disable { name } => set_enabled(&name, false, &db, find_backend).await,
        BundleCommand::Refresh => refresh_daemon(&db, None, find_backend).await,
        BundleCommand::List { scope, json } => list(scope.filter(), selection, pure, json).await,
        BundleCommand::Search {
            query,
            remote,
            installed,
            registry: selected,
            scope,
            json,
        } => {
            if remote || selected.is_some() {
                registry::search(&query, selected.as_deref(), installed, scope.filter(), json).await
            } else {
                search(&query, scope.filter(), selection, installed, pure, json).await
            }
        }
        BundleCommand::Remove { name, scope, yes } => {
            remove(&name, scope.into(), yes, &db, find_backend).await
        }
        BundleCommand::Pack { source, output } => pack(&source, &output),
        BundleCommand::Verify {
            package,
            conformance,
            conformance_worker,
            overwrite,
            strict,
            protocol_smoke,
            scope,
            json,
        } => {
            if conformance {
                return tokio::task::spawn_blocking(move || {
                    verify_conformance(&package, conformance_worker)
                })
                .await?;
            }
            verify(
                &package,
                policy(overwrite),
                scope.into(),
                strict,
                protocol_smoke,
                json,
            )
            .await
        }
        BundleCommand::Info {
            target,
            registry: selected,
            scope,
            json,
        } => {
            let as_file = Path::new(&target);
            if selected.is_some() {
                registry::info(&target, selected.as_deref()).await
            } else if target.ends_with(".hyabundle") && as_file.is_file() {
                info_file(as_file, json)
            } else {
                match info(&target, scope.filter(), json).await {
                    Err(err)
                        if scope.filter().is_none()
                            && crate::registry::qualified_id(&target).is_ok()
                            && matches!(
                                err.downcast_ref(),
                                Some(
                                    hya_app::bundle_registry::BundleRegistryError::BundleNotFound { .. }
                                )
                            ) =>
                    {
                        registry::info(&target, None).await
                    }
                    other => other,
                }
            }
        }
        BundleCommand::Schema {
            target,
            scope,
            json,
        } => schema(&target, scope.filter(), json).await,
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
/// `$CWD/.hya/bundles`. `hya bundle install|remove --scope project` legitimately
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
    project_bundles_dir().context("resolve the current directory for `--scope project`")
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
