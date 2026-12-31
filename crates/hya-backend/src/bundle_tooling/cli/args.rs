//! Bundle subcommands and scope selectors shared with the top-level parser.
use std::path::PathBuf;

use clap::{Subcommand, ValueEnum};

#[derive(ValueEnum, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum WriteScope {
    #[default]
    User,
    Project,
}
#[derive(ValueEnum, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ReadScope {
    #[default]
    All,
    Builtin,
    User,
    Project,
}
#[derive(Subcommand)]
pub(crate) enum RegistryCommand {
    /// List the registries.
    List {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add a registry.
    Add {
        /// Name to use for it.
        name: String,
        /// URL of the registry.
        url: String,
    },
    /// Remove a registry.
    Remove {
        /// Name of the registry.
        name: String,
    },
    /// Fetch the catalog of a registry again.
    Refresh {
        /// Name of the registry [default: all].
        name: Option<String>,
    },
}
#[derive(Subcommand)]
pub(crate) enum BundleCommand {
    /// Install bundles, a bundle profile or a Claude Code plugin.
    Install {
        /// Bundle files, registry IDs such as publisher/name[@version], or git: sources.
        #[arg(value_name = "TARGET", conflicts_with_all = ["claude", "profile"])]
        packages: Vec<PathBuf>,
        /// Install only the requested targets.
        #[arg(long, conflicts_with = "profile")]
        no_deps: bool,
        /// Convert and install this Claude Code plugin directory or marketplace entry.
        #[arg(long, value_name = "SOURCE", conflicts_with = "profile")]
        claude: Option<PathBuf>,
        /// Install a named set: default, minimal, providers or tui.
        #[arg(long)]
        profile: Option<String>,
        /// Registry name or URL.
        #[arg(long)]
        registry: Option<String>,
        /// Accept only official bundles.
        #[arg(long, conflicts_with_all = ["claude", "sigstore"])]
        require_official: bool,
        /// Build native bundles from source when no compatible one is published.
        #[arg(long, conflicts_with_all = ["claude", "sigstore"])]
        from_source: bool,
        /// Run source builds with the pinned Rust toolchain of rustup.
        #[arg(long, conflicts_with_all = ["claude", "sigstore"])]
        auto_toolchain: bool,
        /// Sigstore bundle that signs the bundle file.
        #[arg(
            long,
            value_name = "PATH",
            requires = "packages",
            conflicts_with = "claude"
        )]
        sigstore: Option<PathBuf>,
        /// Replace an installed bundle.
        #[arg(long)]
        overwrite: bool,
        /// Install for the user or for the project.
        #[arg(long, value_enum, default_value_t = WriteScope::User)]
        scope: WriteScope,
        /// Create the bundle's configuration profile on user-scope installs if it is missing.
        #[arg(long)]
        profile_setup: bool,
        /// Do not ask.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Manage bundle registries.
    #[command(subcommand)]
    Registry(RegistryCommand),
    /// Upgrade one installed bundle or all installed bundles with --all.
    #[command(visible_alias = "update")]
    Upgrade {
        /// Bundle to upgrade.
        #[arg(
            value_name = "BUNDLE_ID",
            required_unless_present = "all",
            conflicts_with = "all"
        )]
        name: Option<String>,
        #[arg(long, hide = true)]
        retired_only: bool,
        /// Upgrade every installed bundle.
        #[arg(long)]
        all: bool,
        /// Registry name or URL.
        #[arg(long)]
        registry: Option<String>,
        /// Do not ask.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Export bundles and their dependencies for offline installation.
    Mirror {
        /// Export this named set of bundles.
        #[arg(
            long,
            required_unless_present = "packages",
            conflicts_with = "packages"
        )]
        profile: Option<String>,
        /// Mirror specific packages from a single registry, including dependencies.
        #[arg(long = "bundle", value_name = "ID[@VERSION]", requires = "registry")]
        packages: Vec<String>,
        /// Target triple, such as x86_64-unknown-linux-gnu.
        #[arg(long)]
        target: String,
        /// Directory to write to.
        #[arg(long)]
        out: PathBuf,
        /// Registry name or URL.
        #[arg(long)]
        registry: Option<String>,
    },
    /// Enable an installed bundle in the active profile.
    Enable {
        /// ID of the bundle.
        name: String,
    },
    /// Disable a bundle in the active profile and keep it installed.
    Disable {
        /// ID of the bundle.
        name: String,
    },
    /// Reload project bundles and bundle settings in the running daemon.
    Refresh,
    /// List the installed bundles and their state.
    List {
        /// Scope to look in.
        #[arg(long, value_enum, default_value_t = ReadScope::All)]
        scope: ReadScope,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Search bundles, agents, skills and tools.
    Search {
        /// Text to find; "" with --remote lists all.
        #[arg(value_name = "QUERY")]
        query: String,
        /// Search the registry.
        #[arg(long)]
        remote: bool,
        /// Search the installed bundles.
        #[arg(long)]
        installed: bool,
        /// Registry name or URL.
        #[arg(long)]
        registry: Option<String>,
        /// Scope to look in.
        #[arg(long, value_enum, default_value_t = ReadScope::All)]
        scope: ReadScope,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove an installed bundle.
    Remove {
        /// ID of the bundle.
        name: String,
        /// Scope to remove it from.
        #[arg(long, value_enum, default_value_t = WriteScope::User)]
        scope: WriteScope,
        /// Do not ask.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Pack a bundle directory into a .hyabundle file.
    Pack {
        /// Directory with bundle.yaml.
        #[arg(value_name = "SOURCE_DIR")]
        source: PathBuf,
        /// File to write.
        #[arg(value_name = "OUTPUT")]
        output: PathBuf,
    },
    /// Check a bundle without installing it.
    Verify {
        /// Bundle file or directory, or a native library with --conformance.
        #[arg(value_name = "PACKAGE_OR_LIBRARY")]
        package: PathBuf,
        /// Run the native ABI v3 conformance suite on a library.
        #[arg(long, conflicts_with_all = ["overwrite", "strict", "protocol_smoke", "scope", "json"])]
        conformance: bool,
        #[arg(long, hide = true, requires = "conformance")]
        conformance_worker: bool,
        /// Allow that the bundle is already installed.
        #[arg(long)]
        overwrite: bool,
        /// Also check schemas and secrets, and fail on warnings.
        #[arg(long)]
        strict: bool,
        /// Also start the JavaScript runtime and check its lifecycle.
        #[arg(long)]
        protocol_smoke: bool,
        /// Scope to check the installation for.
        #[arg(long, value_enum, default_value_t = WriteScope::User)]
        scope: WriteScope,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the manifest and trust tier of a bundle.
    Info {
        /// Installed bundle, bundle file or registry ID.
        #[arg(value_name = "BUNDLE_ID_OR_FILE")]
        target: String,
        /// Registry name or URL.
        #[arg(long)]
        registry: Option<String>,
        /// Scope to look in.
        #[arg(long, value_enum, default_value_t = ReadScope::All)]
        scope: ReadScope,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the URI schemes a bundle declares.
    Schema {
        /// Installed bundle or bundle file.
        #[arg(value_name = "BUNDLE_ID_OR_FILE")]
        target: String,
        /// Scope to look in.
        #[arg(long, value_enum, default_value_t = ReadScope::All)]
        scope: ReadScope,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

impl WriteScope {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}
impl ReadScope {
    pub(super) fn admits(self, s: &str) -> bool {
        matches!(
            (self, s),
            (Self::All, _)
                | (Self::Builtin, "builtin")
                | (Self::User, "user")
                | (Self::Project, "project")
        )
    }
}
