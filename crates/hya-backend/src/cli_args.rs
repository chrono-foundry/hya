use std::ffi::OsString;
use std::path::PathBuf;

use crate::bundle_tooling::cli::BundleCommand;
use crate::relay_net::link::Transport;
use crate::relay_net::proxy::{
    DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_ROOMS, DEFAULT_MAX_STREAMS_PER_ROOM,
    DEFAULT_STREAM_RATE_BYTES_PER_SEC,
};
use crate::relay_net::server::{DEFAULT_DRAIN_TIMEOUT, ForwardedHeader};
use clap::{Args, Parser, Subcommand, ValueEnum};
use hya_domain::domain::SessionId;

pub(crate) mod remote;

pub(crate) use remote::DEFAULT_WEB_PORT;
pub(crate) const DEFAULT_PROXY_BIND: &str = "0.0.0.0:8766";
pub(crate) const DEFAULT_LISTEN: &str = "127.0.0.1:0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FlagCaps(pub(crate) u8);
impl FlagCaps {
    pub(crate) const MODEL: u8 = 1;
    pub(crate) const YOLO: u8 = 2;
    pub(crate) const BUNDLES: u8 = 4;
    pub(crate) const PURE: u8 = 8;
    pub(crate) const DB: u8 = 16;
    pub(crate) const TRUST: u8 = 32;
    pub(crate) const BARE: u8 = 64;
    pub(crate) const NONE: Self = Self(0);
    pub(crate) const DB_ONLY: Self = Self(Self::DB);
    pub(crate) const UPDATE: Self = Self(Self::DB | Self::BUNDLES);
    pub(crate) const BUNDLES_ONLY: Self = Self(Self::BUNDLES | Self::BARE | Self::PURE);
    pub(crate) const BUNDLES_AND_DB: Self =
        Self(Self::BUNDLES | Self::BARE | Self::PURE | Self::DB);
    pub(crate) const FULL_RUNTIME: Self =
        Self(Self::MODEL | Self::YOLO | Self::BUNDLES | Self::BARE | Self::PURE | Self::DB);
    pub(crate) const HEADLESS_RUNTIME: Self = Self(
        Self::MODEL | Self::YOLO | Self::BUNDLES | Self::BARE | Self::PURE | Self::DB | Self::TRUST,
    );
    pub(crate) const DRIVER_RUNTIME: Self =
        Self(Self::MODEL | Self::YOLO | Self::BUNDLES | Self::BARE | Self::PURE | Self::TRUST);
    pub(crate) const ACP: Self =
        Self(Self::MODEL | Self::BUNDLES | Self::BARE | Self::PURE | Self::DB);
    pub(crate) const ATTACH: Self = Self(Self::MODEL);
    pub(crate) const CONFIG_SHOW: Self =
        Self(Self::MODEL | Self::YOLO | Self::BUNDLES | Self::BARE | Self::DB);
}

fn parse_fwd(t: &str) -> Result<ForwardedHeader, String> {
    t.parse()
        .map_err(|e: crate::relay_net::server::UnknownForwardedHeader| e.to_string())
}

macro_rules! cli_structs {
    ($($(#[$sm:meta])* $n:ident $(<$param:ident>)? [$($d:tt)*] { $($(#[$fm:meta])* $f:ident : $ty:ty),* $(,)? })*) => {$(
        #[derive($($d)*)]
        $(#[$sm])*
        pub(crate) struct $n $(<$param: Subcommand>)? { $($(#[$fm])* pub(crate) $f: $ty,)* }
    )*};
}

macro_rules! cli_enums {
    ($($(#[$em:meta])* $n:ident [$($d:tt)*] { $($body:tt)* })*) => {$(
        $(#[$em])*
        #[derive($($d)*)]
        pub(crate) enum $n { $($body)* }
    )*};
}

macro_rules! caps_table {
    ($cmd:expr; $($pat:pat => $lbl:literal : $cap:ident),* $(,)?) => {
        match $cmd {
            $($pat => Some(($lbl, FlagCaps::$cap)),)*
            Command::UpdatePreflight(_) | Command::DetachedRestart(_) => None,
        }
    };
}

cli_structs! {
    #[command(name = "hya", version, about = "hya — a multi-agent coding agent",
        long_about = "hya — a multi-agent coding agent.\n\nRun bare `hya` in a terminal to open the TUI and WebUI (http://127.0.0.1:3250) against the local database's backend daemon. Use `hya attach`, `hya exec` (`-p`), `hya server`, `hya relay`, and `hya auth`/`provider`/`model`/`session`/`bundle`.")]
    #[group(id = "Cli")]
    Root<C> [Parser] {
        /// Use this configuration file instead of `config.toml`
        #[arg(long, global = true, value_name = "PATH")] config: Option<PathBuf>,
        /// Use this standalone profile, `profiles/<NAME>.toml`
        #[arg(long, global = true, env = "HYA_PROFILE", value_name = "NAME")] profile: Option<String>,
        /// Trust the checkout at this level for this headless run only
        #[arg(long, global = true, value_parser = ["all", "limited"])] trust: Option<String>,
        /// Run one prompt, print the reply and exit; `-` reads it from stdin
        #[arg(short = 'p', long = "print", value_name = "PROMPT", conflicts_with_all = ["continue_session", "resume", "web_port", "allow_host"])] print: Option<String>,
        /// Continue the most recent session of this Project that is not archived
        #[arg(short = 'c', long = "continue", conflicts_with = "resume")] continue_session: bool,
        /// Reopen a session by ID, or pick one when no ID is given
        #[arg(short = 'r', long, value_name = "ID", num_args = 0..=1, default_missing_value = "")] resume: Option<String>,
        /// Local WebUI port; 0 picks a free one [default: 3250]
        #[arg(long = "web-port", value_name = "PORT")] web_port: Option<u16>,
        /// Extra Host header an auto-started daemon accepts (repeatable)
        #[arg(long = "allow-host", value_name = "HOST")] allow_host: Vec<String>,
        /// Model to use: provider/model, provider/model#effort or @role
        #[arg(short = 'm', long, global = true, value_name = "MODEL")] model: Option<String>,
        /// Reasoning effort, such as low, medium or high; needs --model
        #[arg(long, global = true, value_name = "EFFORT")] effort: Option<String>,
        #[arg(long, global = true, help = "Explicitly bypass approvals. Fresh local headless runs already bypass unless a mode, allow or ask rule applies")] yolo: bool,
        /// Run without any bundle, with the core tools only
        #[arg(long, global = true, conflicts_with = "bundles")] bare: bool,
        /// Enable only these installed bundles for this run, such as full,-network
        #[arg(long, global = true, conflicts_with = "bare", value_name = "SPEC")] bundles: Option<String>,
        /// Ignore external context: AGENTS.md, MCP, plugins, disk skills, user and project bundles
        #[arg(long, global = true)] pure: bool,
        /// Session database; :memory: keeps nothing [default: the profile's sessions.db]
        #[arg(long, global = true, value_name = "PATH")] db: Option<String>,
        #[command(subcommand)] command: Option<C>,
    }
    JsonFlag [Args, Clone, Copy, Debug, Default, PartialEq, Eq] {
    /// Print the result as JSON
    #[arg(long)] json: bool }
    AttachArgs [Args, Clone, Debug, PartialEq, Eq] {
        /// Server URL or hya:// link; - asks for a link, none reads HYA_RELAY_LINK
        #[arg(value_name = "URL_OR_LINK")] target: Option<String>,
        /// Relay transport (relay links only)
        #[arg(long, value_name = "BINDING", value_parser = ["auto", "grpc", "ws"])] transport: Option<String>,
        /// Extra trusted root CA (relay links only)
        #[arg(long = "ca", value_name = "PEM")] ca: Option<PathBuf>,
        /// Local WebUI port; 0 picks a free one [default: 3250]
        #[arg(long = "web-port", value_name = "PORT")] web_port: Option<u16>,
        /// Continue the most recent session of this Project that is not archived
        #[arg(short = 'c', long = "continue", conflicts_with = "resume")] continue_session: bool,
        /// Reopen a session by ID, or pick one when no ID is given
        #[arg(short = 'r', long, value_name = "ID", num_args = 0..=1, default_missing_value = "")] resume: Option<String>,
    }
    AcpArgs [Args, Clone, Debug, PartialEq, Eq] {
        /// Create temporary sessions that are deleted when closed
        #[arg(long)] temp: bool,
        #[arg(long, value_name = "PROVIDER", help = "Sign in on the terminal instead of serving ACP")] login: Option<String>,
        #[arg(long = "api-key-stdin", requires = "login", help = "With --login, read the API key from stdin without prompting")] api_key_stdin: bool,
    }
    ExecArgs [Args, Clone, Debug, PartialEq, Eq] {
        /// Prompt to run; - reads it from stdin
        prompt: String,
        /// Stream the session events as JSON lines
        #[arg(long)] json: bool,
        /// Include the events of subagents in --json output
        #[arg(long, requires = "json")] include_subagents: bool,
        /// Deadline of the run in seconds
        #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..))] time_budget: Option<u64>,
        /// Continue the latest active session
        #[arg(short = 'c', long = "continue", conflicts_with_all = ["session", "ephemeral"])] continue_session: bool,
        /// Continue this session
        #[arg(short = 's', long, value_name = "SESSION_ID", conflicts_with = "ephemeral")] session: Option<String>,
        /// Keep the session in memory and do not touch --db
        #[arg(long)] ephemeral: bool,
        #[arg(long = "permission-mode", value_name = "ID", help = "Run the session in this permission mode, such as `plan` or `Auto` (requires hya/auto-review). Conflicts with --yolo")] permission_mode: Option<String>,
        #[arg(long, requires = "ephemeral", num_args = 0..=1, require_equals = true, default_missing_value = "json", value_enum, help = "Offer foreground bash and file writing (requires --bare --ephemeral). Use --actions=tables for experimental table packing")] actions: Option<ActionOutput>,
    }
    RelayFlags [Args, Clone, Debug, Default, PartialEq, Eq] {
        /// Connect the server to this relay proxy
        #[arg(long = "relay", value_name = "URL")] relay: Option<String>,
        /// Relay transport
        #[arg(long = "relay-transport", value_name = "BINDING", value_parser = ["auto", "grpc", "ws"], requires = "relay")] relay_transport: Option<String>,
        /// Extra trusted root CA of the relay
        #[arg(long = "relay-ca", value_name = "PEM", requires = "relay")] relay_ca: Option<PathBuf>,
        /// Use a new relay identity and do not save it
        #[arg(long = "relay-ephemeral", requires = "relay")] relay_ephemeral: bool,
        /// Seconds between relay heartbeats
        #[arg(long = "relay-heartbeat", value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))] relay_heartbeat: Option<u64>,
        #[arg(long = "relay-quiet-link", hide = true)] relay_quiet_link: bool,
    }
    ProxyArgs [Args, Debug, Clone, PartialEq, Eq] {
        /// Address to listen on
        #[arg(long, default_value = DEFAULT_PROXY_BIND, value_name = "ADDR")] bind: String,
        /// TLS certificate chain
        #[arg(long, requires = "tls_key", value_name = "PEM")] tls_cert: Option<PathBuf>,
        /// TLS private key
        #[arg(long, requires = "tls_cert", value_name = "PEM")] tls_key: Option<PathBuf>,
        /// Serve the relay under this URL path
        #[arg(long, value_name = "PATH")] path_prefix: Option<String>,
        /// Take the client address from this header of a reverse proxy
        #[arg(long, value_name = "HEADER", value_parser = parse_fwd)] trust_forwarded: Option<ForwardedHeader>,
        /// Most rooms at once
        #[arg(long, default_value_t = DEFAULT_MAX_ROOMS)] max_rooms: usize,
        /// Most streams at once in one room
        #[arg(long, default_value_t = DEFAULT_MAX_STREAMS_PER_ROOM)] max_streams_per_room: usize,
        /// Close a stream after this many idle seconds
        #[arg(long = "idle-timeout", default_value_t = DEFAULT_IDLE_TIMEOUT.as_secs(), value_name = "SECONDS")] idle_timeout: u64,
        /// Rate limit of one stream
        #[arg(long, default_value_t = DEFAULT_STREAM_RATE_BYTES_PER_SEC)] stream_rate_bytes_per_sec: u64,
        /// Seconds to let streams finish on shutdown
        #[arg(long = "drain-timeout", default_value_t = DEFAULT_DRAIN_TIMEOUT.as_secs(), value_name = "SECONDS")] drain_timeout: u64,
    }
    BridgeArgs [Args, Debug, Clone, PartialEq, Eq] {
        /// hya:// link; - asks for it, none reads HYA_RELAY_LINK
        #[arg(value_name = "LINK")] link: Option<String>,
        /// Local address to listen on; port 0 picks a free one
        #[arg(long = "bind", default_value = DEFAULT_LISTEN, value_name = "ADDR")] listen: String,
        /// Extra trusted root CA of the relay
        #[arg(long = "ca", value_name = "PEM")] relay_ca: Option<PathBuf>,
        /// Relay transport
        #[arg(long, value_parser = ["auto", "grpc", "ws"])] transport: Option<String>,
        /// Print the address as JSON
        #[arg(long)] json: bool,
        /// Stop when stdin closes
        #[arg(long)] exit_with_stdin: bool,
    }
    RelayDoctorArgs [Args, Clone, Debug, PartialEq, Eq] {
        /// Relay URL or hya:// link; - reads it from stdin
        target: String,
        /// Extra trusted root CA of the relay
        #[arg(long = "ca", value_name = "PEM")] ca: Option<PathBuf>,
        /// Seconds to wait for each probe
        #[arg(long, default_value_t = 5, value_name = "SECONDS")] timeout: u64,
        /// Find how long an idle tunnel stays open (needs the full link)
        #[arg(long)] measure_idle: bool,
        /// Print the result as JSON
        #[arg(long)] json: bool,
    }
    AddArgs [Args, Debug] {
        /// Name of the provider
        #[arg(long)] name: Option<String>,
        /// Base URL of its API
        #[arg(long, value_name = "URL")] base_url: Option<String>,
        /// Protocol it speaks, such as openai-chat
        #[arg(long, value_name = "KIND")] protocol: Option<String>,
        /// API key; prefer the prompt or --api-key-stdin
        #[arg(long, value_name = "KEY", conflicts_with = "api_key_stdin")] api_key: Option<String>,
        /// Read the API key from stdin
        #[arg(long = "api-key-stdin", conflicts_with = "api_key")] api_key_stdin: bool,
        /// Do not ask; use the given and default values
        #[arg(short = 'y', long)] yes: bool,
        /// Send its requests through this HTTP proxy
        #[arg(long, value_name = "URL")] proxy: Option<String>,
    }
    ReleaseInstallArgs [Args, Clone, Debug, Default] {
        /// Install this version instead of the latest
        #[arg(long, value_name = "VERSION")] version: Option<String>,
        /// Install even when this version is already installed
        #[arg(long)] force: bool,
        /// Installation prefix to update [default: the one of this hya]
        #[arg(long, value_name = "DIR")] prefix: Option<PathBuf>,
        /// Bundle registry for the bundle upgrades
        #[arg(long, value_name = "NAME_OR_URL")] registry: Option<String>,
        /// Build native bundles from source when no compatible one is published
        #[arg(long)] from_source: bool,
        /// Run source builds with the pinned Rust toolchain of rustup
        #[arg(long, requires = "from_source")] auto_toolchain: bool,
        /// Accept the source builds without asking
        #[arg(short = 'y', long, requires = "from_source")] yes: bool,
        #[arg(long, help = "Roll back to the previous installed release with zero-downtime handoff")] rollback: bool,
        #[arg(long, help = "Check for an available release and online-handoff eligibility without installing")] check: bool,
        #[arg(long, help = "Emit machine-readable JSON output (with --check)")] json: bool,
        #[arg(long = "json-progress", help = "Emit NDJSON structured progress events on stdout")] json_progress: bool,
        #[arg(long = "no-bundles", help = "Alias for --bundles=none (skip bundle upgrades; block on ABI-incompatible native bundles)")] no_bundles: bool,
        #[arg(long = "drain-timeout", default_value_t = 30, value_name = "SECONDS", help = "Seconds to wait for active sessions to drain when a release requires drain-then-cutover")] drain_timeout: u64,
        #[arg(long = "allow-restart-in-session", help = "Allow spawning a detached cold-restart helper if a fallback restart is required while running inside an active hya session")] allow_restart_in_session: bool,
    }
    UpdatePreflightArgs [Args, Clone, Debug, Default] {
        #[arg(value_name = "SOCKET")] socket: Option<PathBuf>,
        #[arg(long, value_name = "FILE")] plan: Option<PathBuf>,
        #[arg(long, value_name = "FILE")] commit: Option<PathBuf>,
        #[arg(long, value_name = "FILE")] rollback: Option<PathBuf>,
        #[arg(long = "rollback-out", value_name = "FILE")] rollback_out: Option<PathBuf>,
        #[arg(long = "staging-dir", value_name = "DIR")] staging_dir: Option<PathBuf>,
        #[arg(long, value_name = "FILE")] manifest: Option<PathBuf>,
        #[arg(long = "defer-archive-gc")] defer_archive_gc: bool,
        #[arg(long = "no-bundles")] no_bundles: bool,
        #[arg(long, value_name = "NAME_OR_URL")] registry: Option<String>,
        #[arg(long)] from_source: bool,
        #[arg(long, requires = "from_source")] auto_toolchain: bool,
        #[arg(short = 'y', long)] yes: bool,
    }
    DetachedRestartArgs [Args, Clone, Debug] {
        #[arg(long, value_name = "PATH")] exe: PathBuf,
        #[arg(long = "target-db", value_name = "DB")] target_db: String,
        #[arg(long = "config-file", value_name = "PATH")] config_file: Option<PathBuf>,
        #[arg(long = "profile-name", value_name = "NAME")] profile_name: Option<String>,
        #[arg(long = "profile-via-env")] profile_via_env: bool,
        #[arg(long = "delay-ms", default_value_t = 500)] delay_ms: u64,
    }
    MigrateArgs [Args, Clone, Debug, Default, PartialEq, Eq] {
        /// Tools to import from [default: all that are found]
        #[arg(long, value_enum, value_name = "SOURCE", value_delimiter = ',')] from: Vec<MigrateSource>,
        /// Show what would be imported and change nothing
        #[arg(long = "dry-run")] dry_run: bool,
        /// Replace settings that hya already has
        #[arg(long)] force: bool,
        /// Project directory [default: current directory]
        #[arg(long, value_name = "DIR")] dir: Option<PathBuf>,
        /// Import user settings, project settings or both
        #[arg(long, value_enum, default_value_t = MigrateScope::All, value_name = "SCOPE")] scope: MigrateScope,
        /// Print the result as JSON
        #[arg(long)] json: bool,
    }
}

cli_enums! {
    ActionOutput [Clone, Copy, Debug, PartialEq, Eq, ValueEnum] { Json, Tables }
    LinkSource [Clone, Debug, PartialEq, Eq] { Arg(String), Stdin, Env }
    Resume [Clone, Debug, PartialEq, Eq] { Continue, Pick, Session(String) }
    ServerCommand [Subcommand, Clone, Debug, PartialEq, Eq] {
        /// Run the server in the foreground
        Run {
        /// Address to listen on
        #[arg(long, default_value = "127.0.0.1:8080", value_name = "ADDR")] bind: String, #[arg(long = "allow-host", value_name = "HOST", help = "Extra Host header the daemon accepts (repeatable)")] allow_host: Vec<String>,
        /// Keep all sessions in memory
        #[arg(long)] ephemeral: bool, #[arg(long = "upgrade-from", hide = true, value_name = "SOCK")] upgrade_from: Option<PathBuf>, #[command(flatten)] relay: RelayFlags },
        /// Start the background daemon if it is not running
        Start { #[arg(long, help = "Print the result as JSON")] json: bool, #[arg(long = "allow-host", value_name = "HOST", help = "Extra Host header the daemon accepts (repeatable)")] allow_host: Vec<String>, #[command(flatten)] relay: RelayFlags },
        /// Finish active turns and stop the daemon
        Stop { #[arg(long, help = "Kill the daemon if it does not stop in time")] force: bool, #[arg(long, default_value_t = 45, value_name = "SECONDS", help = "Seconds to wait for active turns")] timeout: u64 },
        /// Stop the daemon, start a new one and restore interrupted sessions
        Restart { #[arg(long, help = "Print the result as JSON")] json: bool, #[arg(long, help = "Kill the daemon if it does not stop in time")] force: bool, #[arg(long, default_value_t = 45, value_name = "SECONDS", help = "Seconds to wait for active turns")] timeout: u64, #[arg(long = "allow-host", value_name = "HOST", help = "Extra Host header the daemon accepts (repeatable)")] allow_host: Vec<String>, #[command(flatten)] relay: RelayFlags },
        /// Reload configuration, providers, MCP servers and bundles without a restart
        Reload { #[arg(long, help = "Print the result as JSON")] json: bool,
        /// Hand off to the installed hya binary instead of reloading in place
        #[arg(long)] binary: bool,
        /// Directory whose project configuration to reload
        #[arg(long, value_name = "DIR")] directory: Option<PathBuf> },
        /// Hand off to a new hya binary while active sessions finish on the old one
        Upgrade { #[arg(long, help = "Print the result as JSON")] json: bool,
        /// Binary to hand off to [default: this one]
        #[arg(long, value_name = "PATH")] exe: Option<PathBuf>, #[arg(long, default_value_t = 45, value_name = "SECONDS", help = "Seconds to wait for active turns")] timeout: u64, #[arg(long = "allow-host", value_name = "HOST", help = "Extra Host header the daemon accepts (repeatable)")] allow_host: Vec<String>, #[command(flatten)] relay: RelayFlags },
        /// Show the URL, PID, version, database and relay state of the daemon
        Status(JsonFlag),
        /// List the running daemons of all profiles
        List(JsonFlag),
        /// Print the log of the daemon
        Logs {
        /// Keep printing new lines
        #[arg(short = 'f', long)] follow: bool,
        /// Print this many last lines
        #[arg(short = 'n', long, default_value_t = 100, value_name = "N")] lines: usize },
    }
    RelayCommand [Subcommand, Clone, Debug, PartialEq, Eq] {
        /// Host a relay proxy
        Proxy(ProxyArgs),
        /// Open a local bridge to a remote daemon
        Bridge(BridgeArgs),
        /// Test the paths to a relay and recommend a transport
        Doctor(RelayDoctorArgs),
        /// Connect the running daemon to a relay and print its secret link
        Connect {
        /// URL of the relay proxy
        proxy_url: String,
        /// Relay transport
        #[arg(long, value_name = "BINDING", value_parser = ["auto", "grpc", "ws"], default_value = "auto")] transport: String,
        /// Extra trusted root CA of the relay
        #[arg(long = "ca", value_name = "PEM")] ca: Option<PathBuf>,
        /// Use a new relay identity and do not save it
        #[arg(long)] ephemeral: bool,
        /// Print the result as JSON
        #[arg(long)] json: bool },
        /// Disconnect the running daemon from its relay
        Disconnect(JsonFlag),
        /// Show the relay connection, with the link redacted
        Status(JsonFlag),
        /// Print the full secret link
        Link(JsonFlag),
        /// Replace the secret link; all earlier links stop working
        Rotate(JsonFlag),
    }
    AuthCommand [Subcommand, Debug] {
        #[command(about = "Choose browser sign-in, a provider CLI, or a custom API")]
        Login {
            #[arg(help = "Skip the menu and save a key for this provider, or use --oauth")]
            provider: Option<String>,
            /// OAuth type, such as claude-plan
            #[arg(long = "oauth", value_name = "TYPE", requires = "provider", conflicts_with = "api_key_stdin")]
            oauth_type: Option<String>,
            /// Sign in to this saved account again
            #[arg(long, value_name = "ID", requires = "oauth_type", conflicts_with = "new_account")]
            account: Option<u32>,
            /// Add a separate account
            #[arg(long = "new", requires = "provider")]
            new_account: bool,
            /// Label of the account
            #[arg(long, value_name = "NAME", requires = "provider")]
            label: Option<String>,
            /// Receive the browser callback on a loopback port
            #[arg(long, requires = "oauth_type")]
            loopback: bool,
            /// Do not open a browser; paste the code instead
            #[arg(long, requires = "oauth_type", conflicts_with = "browser")]
            no_browser: bool,
            /// Open the browser
            #[arg(long, requires = "oauth_type", conflicts_with = "no_browser")]
            browser: bool,
            /// Also add this model to the provider
            #[arg(long = "register-model", value_name = "MODEL_ID", requires = "oauth_type")]
            register_model: Option<String>,
            /// Base URL of the provider
            #[arg(long, value_name = "URL", requires = "provider")]
            base_url: Option<String>,
            /// Read the API key from stdin
            #[arg(long = "api-key-stdin", requires = "provider", conflicts_with = "oauth_type")]
            api_key_stdin: bool,
        },
        /// Remove the saved credentials of an account
        Logout { #[arg(help = "ID of the provider")] provider: String, #[arg(help = "ID of the account [default: the active one]")] account: Option<u32>,
        /// Also delete the saved OAuth client registration
        #[arg(long)] forget: bool },
        /// Switch the active account of a provider
        Use { #[arg(help = "ID of the provider")] provider: String,
        /// ID of the account
        #[arg(value_name = "ACCOUNT")] account: String },
        /// List saved accounts and their sign-in state
        #[command(visible_alias = "status")] List { #[arg(help = "Only the accounts of this provider")] provider: Option<String>,
        /// Print the result as JSON
        #[arg(long)] json: bool },
    }
    ProviderCommand [Debug, Subcommand] {
        /// Add a provider, fetch its models and apply it to a running daemon
        Add(AddArgs),
        /// List the configured providers
        List { #[arg(long, help = "Fetch the model lists again")] refresh: bool, #[arg(long, help = "Print the result as JSON")] json: bool },
        /// Remove a provider with its credentials and cached models
        Remove { #[arg(help = "ID of the provider")] id: String, #[arg(short = 'y', long, help = "Do not ask")] yes: bool },
    }
    ModelCommand [Debug, Subcommand] {
        /// List the available models
        List { #[arg(help = "Only the models of this provider")] provider: Option<String>, #[arg(long, help = "Fetch the model lists again")] refresh: bool, #[arg(long, help = "Print the result as JSON")] json: bool },
        /// Print or set the default model
        Default { #[arg(id = "default_model", value_name = "MODEL", help = "New default: provider/model or provider/model#effort")] model: Option<String>, #[arg(long, help = "Print the result as JSON")] json: bool },
    }
    SessionCommand [Subcommand, Clone, Debug, PartialEq, Eq] {
        /// List sessions, newest first
        List { #[arg(long, conflicts_with = "archived", help = "Include subagents and archived sessions")] all: bool, #[arg(long, help = "Only archived sessions")] archived: bool, #[arg(long, help = "Read the databases of every profile")] all_profiles: bool, #[arg(long, help = "Print the result as JSON")] json: bool },
        /// Archive a root session
        Archive { #[arg(help = "Session ID")] id: String },
        /// Unarchive a root session
        Unarchive { #[arg(help = "Session ID")] id: String },
        /// Print the full event log of a session as JSON lines
        Events { #[arg(help = "Session ID")] id: String },
    }
    AgentCommand [Subcommand] {
        /// List the selectable agents and roles
        List(JsonFlag),
    }
    ConfigCommand [Subcommand] {
        /// Print the JSON Schema of a configuration file
        Schema { #[arg(default_value = "config", value_parser = ["config", "models", "profile", "tui", "permissions"], help = "File to describe")] kind: String, #[arg(short, long, help = "Write to this file instead of stdout")] output: Option<PathBuf> },
        /// Check all configuration files
        Validate { #[arg(long, help = "Project directory to check [default: current directory]")] dir: Option<PathBuf>, #[arg(long, help = "Print the result as JSON")] json: bool },
        /// Print the merged configuration with secrets masked
        Show { #[arg(long, help = "Name the source of each key")] effective: bool, #[arg(long, help = "Print the result as JSON")] json: bool },
        /// Print the configuration, data, state and cache paths in use
        Paths(JsonFlag),
    }
    TrustLevel [Clone, Copy, ValueEnum] { None, Limited, All }
    TrustCommand [Subcommand] {
        /// Save the trust level of a directory
        Set { #[arg(help = "Trust level")] level: TrustLevel, #[arg(help = "Directory [default: current directory]")] path: Option<PathBuf> },
        /// Show the saved trust level of a directory and what its checkout contains
        Show { #[arg(help = "Directory [default: current directory]")] path: Option<PathBuf> },
        /// List the saved trust levels
        List(JsonFlag),
        /// Load the configuration, bundles and commands of a checkout; short for `set all`
        All { #[arg(help = "Directory [default: current directory]")] path: Option<PathBuf> },
        /// Work in a checkout without loading what its .hya directory adds; short for `set limited`
        Limited { #[arg(help = "Directory [default: current directory]")] path: Option<PathBuf> },
        /// Refuse to work in a checkout; short for `set none`
        None { #[arg(help = "Directory [default: current directory]")] path: Option<PathBuf> },
        #[command(external_subcommand)] PathFirst(Vec<OsString>),
    }
    Bucket [Clone, Copy, ValueEnum] { Allow, Ask, Deny }
    PermissionsCommand [Subcommand] {
        /// Show the permission settings in effect for a directory
        Show { #[arg(long, help = "Directory [default: current directory]")] dir: Option<PathBuf>, #[arg(long, help = "Print the result as JSON")] json: bool, #[arg(long, value_name = "ID", help = "Also show the active grants of this session")] session: Option<SessionId>, #[arg(long, requires = "session", value_name = "URL", help = "Server that runs the session")] backend: Option<String> },
        /// List the saved rules
        List(JsonFlag),
        /// Save a rule
        Add { #[arg(help = "What the rule does")] bucket: Bucket, #[arg(help = "Rule, such as 'Bash(git status)'")] rule: String, #[arg(long, help = "Save it for this project only")] project: Option<PathBuf> },
        /// Delete a saved rule
        Revoke { #[arg(help = "ID from `permissions list`, or the exact rule")] id_or_rule: String, #[arg(long, help = "Delete it from this project")] project: Option<PathBuf> },
    }
    ProfileCommand [Subcommand] {
        /// List the profiles
        List,
        /// Print the path, base profiles and settings of a profile
        Show { #[arg(help = "Name of the profile")] name: String },
        /// Create an empty profile
        Create { #[arg(help = "Name of the profile")] name: String },
    }
    AbiCommand [Debug, Subcommand] {
        /// Show the native ABI version, target and interfaces of this hya
        Info(JsonFlag),
    }
    BusCommand [Subcommand, Clone, Debug, PartialEq, Eq] {
        #[command(about = "Show the unified mount tree grouped by domain")]
        Tree {
            #[arg(long, value_name = "ID", help = "Use the bundles of this session")] session: Option<String>,
            #[arg(long, value_name = "DIR", help = "Use the bundles of this directory [default: current directory]")] directory: Option<PathBuf>,
            #[arg(long, value_name = "KIND", help = "Only this kind, or domain such as hya.tool: tool, hook, api, provider, oauth, uri, driver, reducer, rewriter, post_write, skill, agent, command, events or contract")] kind: Option<String>,
            #[arg(long, help = "Only mounts with a conflict")] conflicts: bool,
            #[arg(long, help = "Print the result as JSON")] json: bool,
        },
        #[command(about = "Inspect one mount point in full detail")]
        Inspect {
            #[arg(help = "Mount point, such as hya.tool/read")] point: String,
            #[arg(long, value_name = "ID", help = "Use the bundles of this session")] session: Option<String>,
            #[arg(long, value_name = "DIR", help = "Use the bundles of this directory [default: current directory]")] directory: Option<PathBuf>,
            #[arg(long, help = "Print the result as JSON")] json: bool,
        },
        #[command(about = "Show or change the order of the providers of a tool", after_help = "Providers are bundle ids, plugin:<id> or builtin. Those you leave out follow in the default order. With --project, they follow in the order that applies without the project's entry.")]
        Priority {
            #[arg(help = "Tool name, such as grep")] tool: String,
            #[arg(value_name = "PROVIDER", help = "New order, highest first")] providers: Vec<String>,
            #[arg(long, conflicts_with = "providers", help = "Return the tool to hya, which uses the default order")] auto: bool,
            #[arg(long, help = "Change the order of the project instead of yours (needs full trust)")] project: bool,
            #[arg(long, value_name = "DIR", help = "Directory whose order is shown or whose project is changed [default: current directory]")] directory: Option<PathBuf>,
            #[arg(long, help = "Print the result as JSON")] json: bool,
        },
        #[command(about = "List mount conflicts, tools with several providers, and diagnostics")]
        Conflicts {
            #[arg(long, value_name = "ID", help = "Use the bundles of this session")] session: Option<String>,
            #[arg(long, value_name = "DIR", help = "Use the bundles of this directory [default: current directory]")] directory: Option<PathBuf>,
            #[arg(long, help = "Print the result as JSON")] json: bool,
        },
    }
    MigrateSource [ValueEnum, Clone, Copy, Debug, PartialEq, Eq] { Pi, Codex, Claude }
    MigrateScope [ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq] { #[default] All, User, Project }
    CompletionShell [ValueEnum, Clone, Copy, Debug, PartialEq, Eq] { Bash, Zsh, Fish, Powershell }
    AttachTarget [Clone, Debug, PartialEq, Eq] { Http(String), Relay { source: LinkSource, ca: Option<PathBuf>, transport: Option<Transport> } }
}

pub(crate) type Cli = Root<Command>;

impl Cli {
    pub(crate) fn trust_override(&self) -> hya_app::app::config::ProjectTrustStatus {
        self.trust
            .as_deref()
            .and_then(hya_app::app::config::ProjectTrust::parse)
    }
    pub(crate) fn run_flags(&self) -> anyhow::Result<hya_app::app::RunFlags> {
        Ok(hya_app::app::RunFlags {
            model: merge_model_effort(self.model.clone(), self.effort.clone())?,
            yolo: self.yolo,
            runtime: hya_app::app::RuntimeFlags {
                trust: self.trust_override(),
                bare: self.bare,
                bundles: self.bundles.clone(),
                pure: self.pure,
            },
        })
    }
}

macro_rules! root_commands {
    ($( $(#[$attr:meta])* $variant:ident $(($args:ty))? $({ $field:ident: $nested:ty })?, )* ; $($other:tt)*) => {
        cli_enums! {
            #[allow(clippy::large_enum_variant)]
            Command [Subcommand] {
                $($(#[$attr])* $variant $(($args))? $({ #[command(subcommand)] $field: $nested })?,)*
                $($other)*
            }
        }

        // The initial flag scan walks unbuilt subcommands, including their local
        // overrides of global flags. Populate those names eagerly. Clap can
        // still load any other branch for help and spelling suggestions.
        pub(crate) fn core_command(argv: &[OsString]) -> clap::Command {
            use clap::CommandFactory as _;
            #[derive(Subcommand)]
            #[allow(dead_code)]
            enum Outline {
                $($(#[$attr])* $variant $({ #[command(subcommand)] $field: std::convert::Infallible })?,)*
                $($other)*
            }
            Root::<Outline>::command().mut_subcommands(|cmd| {
                let name = cmd.get_name();
                let expand: fn(clap::Command) -> clap::Command = $(
                    if name.eq_ignore_ascii_case(stringify!($variant)) {
                        $(<$nested>::augment_subcommands)?
                        $(<$args>::augment_args)?
                    } else
                )* { return cmd };
                if argv.iter().skip(1).any(|a| a == name) {
                    expand(cmd)
                } else {
                    cmd.defer(expand)
                }
            })
        }
    };
}

root_commands! {
        /// Check, show and describe configuration files
        Config { command: ConfigCommand },
        /// Set or show how far hya trusts a checkout
        Trust { command: TrustCommand },
        /// Show and edit saved permission rules
        Permissions { command: PermissionsCommand },
        /// List, show and create configuration profiles
        Profile { command: ProfileCommand },
        #[command(about="Pair devices and share remote sessions or projects")]
        Remote(remote::Args),
        /// Run and control the hya server
        Server { action: ServerCommand },
        /// Host a relay or connect the daemon through one with a secret link
        Relay { command: RelayCommand },
        /// Sign in to providers and manage saved accounts
        Auth { command: AuthCommand },
        /// Add, list and remove model providers
        Provider { command: ProviderCommand },
        /// List models and set the default one
        Model { command: ModelCommand },
        /// List, archive and export sessions
        Session { command: SessionCommand },
        /// List the available agents
        Agent { command: AgentCommand },
        /// Install, inspect and publish bundles
        Bundle { command: BundleCommand },
        #[command(about = "Inspect the unified hya-bus mount table")]
        Bus { command: BusCommand },
        /// Show the native ABI this hya supports
        Abi { command: AbiCommand },
        /// Import settings from Claude Code, Codex and Pi
        Migrate(MigrateArgs),
        /// Open the TUI and WebUI on another server or a relay link
        Attach(AttachArgs),
        /// Run one prompt without the TUI and print the reply
        Exec(ExecArgs),
        /// Serve the Agent Client Protocol on stdio for editors
        Acp(AcpArgs),
        /// Check the configuration, database, daemon, bundles and TUI files
        Doctor(JsonFlag),
        /// Check for a new hya release and install it
        #[command(after_help = "Bundle co-upgrade policy: pass --bundles <profile|compat|all|none> or --no-bundles. The default, profile, upgrades every installed official bundle.")]
        Update(ReleaseInstallArgs),
    ;
        #[command(hide = true)] UpdatePreflight(UpdatePreflightArgs),
        #[command(name = "__detached-restart", hide = true)] DetachedRestart(DetachedRestartArgs),
        /// Print a shell completion script
        Completions { #[arg(value_enum, help = "Shell to complete in")] shell: CompletionShell },
}

impl From<TrustLevel> for hya_app::app::config::ProjectTrust {
    fn from(l: TrustLevel) -> Self {
        match l {
            TrustLevel::None => Self::None,
            TrustLevel::Limited => Self::Limited,
            TrustLevel::All => Self::All,
        }
    }
}
impl From<Bucket> for hya_app::app::config::RuleBucket {
    fn from(b: Bucket) -> Self {
        match b {
            Bucket::Allow => Self::Allow,
            Bucket::Ask => Self::Ask,
            Bucket::Deny => Self::Deny,
        }
    }
}

pub(crate) fn command_caps(cmd: &Command) -> Option<(&'static str, FlagCaps)> {
    use {
        AuthCommand as A, BundleCommand as B, ConfigCommand as C, ModelCommand as M,
        ProviderCommand as P, RelayCommand as R, ServerCommand as S,
    };
    caps_table! { cmd;
        Command::Trust { .. } => "hya trust": NONE, Command::Profile { .. } => "hya profile": NONE,
        Command::Abi { .. } => "hya abi info": NONE, Command::Permissions { .. } => "hya permissions": DB_ONLY,
        Command::Config { command: C::Schema { .. } } => "hya config": NONE, Command::Config { command: C::Show { .. } } => "hya config": CONFIG_SHOW, Command::Config { .. } => "hya config": DB_ONLY,
        Command::Attach(_) => "hya attach": ATTACH, Command::Exec(_) => "hya exec": HEADLESS_RUNTIME, Command::Acp(_) => "hya acp": ACP,
        Command::Server { action: S::Run { .. } } => "hya server run": FULL_RUNTIME, Command::Server { action: S::Start { .. } } => "hya server start": FULL_RUNTIME,
        Command::Server { action: S::Restart { .. } } => "hya server restart": FULL_RUNTIME, Command::Server { action: S::Upgrade { .. } } => "hya server upgrade": FULL_RUNTIME,
        Command::Server { action: S::Reload { .. } } => "hya server reload": DB_ONLY, Command::Server { action: S::Stop { .. } } => "hya server stop": DB_ONLY,
        Command::Server { action: S::Status(_) } => "hya server status": DB_ONLY, Command::Server { action: S::Logs { .. } } => "hya server logs": DB_ONLY,
        Command::Server { action: S::List(_) } => "hya server list": NONE,
        Command::Remote(_) => "hya remote": DB_ONLY,
        Command::Relay { command: R::Proxy(_) } => "hya relay proxy": NONE, Command::Relay { command: R::Bridge(_) } => "hya relay bridge": NONE,
        Command::Relay { command: R::Doctor(_) } => "hya relay doctor": NONE, Command::Relay { .. } => "hya relay": DB_ONLY,
        Command::Auth { command: A::Login { .. } } => "hya auth login": BUNDLES_AND_DB, Command::Auth { command: A::Logout { .. } } => "hya auth logout": BUNDLES_AND_DB,
        Command::Auth { command: A::Use { .. } } => "hya auth use": DB_ONLY, Command::Auth { command: A::List { .. } } => "hya auth list": NONE,
        Command::Provider { command: P::Add(_) } => "hya provider add": BUNDLES_AND_DB, Command::Provider { command: P::List { .. } } => "hya provider list": BUNDLES_AND_DB,
        Command::Provider { command: P::Remove { .. } } => "hya provider remove": DB_ONLY,
        Command::Model { command: M::Default { .. } } => "hya model default": NONE, Command::Model { command: M::List { .. } } => "hya model list": BUNDLES_AND_DB,
        Command::Session { .. } => "hya session": DB_ONLY, Command::Agent { .. } => "hya agent list": BUNDLES_ONLY,
        Command::Bus { .. } => "hya bus": DB_ONLY,
        Command::Bundle { command: B::List { .. } } => "hya bundle list": BUNDLES_AND_DB, Command::Bundle { command: B::Search { .. } } => "hya bundle search": BUNDLES_ONLY,
        Command::Bundle { command: B::Install { .. } } => "hya bundle install": DB_ONLY, Command::Bundle { command: B::Upgrade { .. } } => "hya bundle upgrade": DB_ONLY,
        Command::Bundle { command: B::Remove { .. } } => "hya bundle remove": DB_ONLY, Command::Bundle { command: B::Enable { .. } } => "hya bundle enable": DB_ONLY,
        Command::Bundle { command: B::Disable { .. } } => "hya bundle disable": DB_ONLY, Command::Bundle { command: B::Refresh } => "hya bundle refresh": DB_ONLY,
        Command::Bundle { command: B::Registry(_) } => "hya bundle registry": NONE, Command::Bundle { command: B::Mirror { .. } } => "hya bundle mirror": NONE,
        Command::Bundle { command: B::Info { .. } } => "hya bundle info": NONE, Command::Bundle { command: B::Schema { .. } } => "hya bundle schema": NONE,
        Command::Bundle { command: B::Pack { .. } } => "hya bundle pack": NONE, Command::Bundle { command: B::Verify { .. } } => "hya bundle verify": NONE,
        Command::Doctor(_) => "hya doctor": BUNDLES_AND_DB, Command::Update(_) => "hya update": UPDATE,
        Command::Migrate(_) => "hya migrate": NONE,
        Command::Completions { .. } => "hya completions": BUNDLES_ONLY,
    }
}

pub(crate) fn validate_flag_caps(cli: &Cli, label: &str, caps: FlagCaps) -> anyhow::Result<()> {
    for (bit, set, flag) in [
        (FlagCaps::MODEL, cli.model.is_some(), "--model"),
        (FlagCaps::MODEL, cli.effort.is_some(), "--effort"),
        (FlagCaps::YOLO, cli.yolo, "--yolo"),
        (FlagCaps::BARE, cli.bare, "--bare"),
        (FlagCaps::BUNDLES, cli.bundles.is_some(), "--bundles"),
        (FlagCaps::PURE, cli.pure, "--pure"),
        (FlagCaps::DB, cli.db.is_some(), "--db"),
    ] {
        anyhow::ensure!(
            (caps.0 & bit) != 0 || !set,
            "{flag} does not apply to `{label}`"
        );
    }
    anyhow::ensure!(
        (caps.0 & FlagCaps::TRUST) != 0 || cli.trust.is_none(),
        "--trust does not apply to `{label}` (use `hya trust` to set the Project decision)"
    );
    Ok(())
}

pub(crate) fn reject_bare_only_flags(cli: &Cli) -> anyhow::Result<()> {
    for (bad, msg) in [
        (
            cli.web_port.is_some(),
            "--web-port only applies to bare `hya` (or `hya attach --web-port`); use `hya server run --bind` for the server",
        ),
        (
            cli.continue_session,
            "--continue at the root only applies to bare `hya`; pass it after `exec` or `attach`",
        ),
        (
            cli.resume.is_some(),
            "--resume at the root only applies to bare `hya`; pass it after `attach`",
        ),
        (
            !cli.allow_host.is_empty(),
            "--allow-host at the root only applies to bare `hya`; pass it after `server run|start|restart`",
        ),
    ] {
        anyhow::ensure!(!bad, "{msg}");
    }
    Ok(())
}

pub(crate) fn allow_host_names(names: &[String]) -> anyhow::Result<Vec<String>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    hya_server::server::HostPolicy::with_hosts(names)
        .map(|p| p.extra_hosts())
        .map_err(anyhow::Error::msg)
}

pub(crate) fn serve_host_policy(
    bind: &str,
    allow_hosts: &[String],
) -> anyhow::Result<hya_server::server::HostPolicy> {
    let h = bind.rsplit_once(':').map_or(bind, |(h, _)| h).trim();
    let b = h
        .strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .unwrap_or(h);
    let wild = b.is_empty()
        || b == "*"
        || b.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_unspecified());
    let mut names = allow_hosts.to_vec();
    if !wild && hya_server::server::HostPolicy::with_hosts([b]).is_ok() {
        names.push(b.to_owned());
    }
    hya_server::server::HostPolicy::with_hosts(&names).map_err(anyhow::Error::msg)
}

pub(crate) fn resolve_resume(cont: bool, resume: Option<&str>) -> Option<Resume> {
    if cont {
        return Some(Resume::Continue);
    }
    let id = resume?.trim();
    Some(if id.is_empty() {
        Resume::Pick
    } else {
        Resume::Session(id.to_owned())
    })
}

impl LinkSource {
    pub(crate) fn from_arg(arg: Option<&str>) -> Self {
        match arg.map(str::trim) {
            Some("-") => Self::Stdin,
            None | Some("") => Self::Env,
            Some(l) => Self::Arg(l.to_owned()),
        }
    }

    pub(crate) fn exposed_in_argv(&self) -> bool {
        matches!(self, Self::Arg(_))
    }
}

pub(crate) fn parse_transport(t: &str) -> anyhow::Result<Transport> {
    t.parse()
        .map_err(|_| anyhow::anyhow!("--transport {t:?}: expected auto, grpc, or ws"))
}

pub(crate) fn resolve_attach_target(a: &AttachArgs) -> anyhow::Result<AttachTarget> {
    let t = a.target.as_deref().map(str::trim);
    if let Some(u) = t
        && (u.starts_with("http://") || u.starts_with("https://"))
    {
        anyhow::ensure!(
            !u.contains(char::is_whitespace),
            "attach URL must not contain whitespace: {u:?}"
        );
        anyhow::ensure!(
            a.transport.is_none(),
            "--transport only applies to relay links (`hya://…`), not HTTP URLs"
        );
        anyhow::ensure!(
            a.ca.is_none(),
            "--ca only applies to relay links (`hya://…`), not HTTP URLs"
        );
        return Ok(AttachTarget::Http(u.trim_end_matches('/').to_owned()));
    }
    Ok(AttachTarget::Relay {
        source: LinkSource::from_arg(t),
        ca: a.ca.clone(),
        transport: a.transport.as_deref().map(parse_transport).transpose()?,
    })
}

pub(crate) fn merge_model_effort(
    model: Option<String>,
    effort: Option<String>,
) -> anyhow::Result<Option<String>> {
    let Some(e) = effort
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    else {
        return Ok(model);
    };
    let parsed = crate::provider::ReasoningEffort::parse(&e)
        .ok_or_else(|| anyhow::anyhow!("invalid effort `{e}`"))?;
    let Some(m) = model else {
        anyhow::bail!("--effort requires --model")
    };
    anyhow::ensure!(
        !m.contains('#'),
        "--effort conflicts with a model effort suffix"
    );
    Ok(Some(format!("{m}#{}", parsed.as_str())))
}

/// Bundle co-upgrade policy for `hya update --bundles <profile|compat|all|none>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum UpdateBundlesMode {
    /// Upgrade ABI-incompatible native bundles plus every installed official bundle.
    #[default]
    Profile,
    /// Only replace ABI/host-incompatible native bundles.
    Compat,
    /// Upgrade all installed bundles alongside the core release.
    All,
    /// Do not upgrade any bundles; block if ABI-incompatible native bundles are installed.
    None,
}

impl UpdateBundlesMode {
    pub(crate) fn resolve(cli_bundles: Option<&str>, no_bundles: bool) -> anyhow::Result<Self> {
        if no_bundles {
            anyhow::ensure!(
                cli_bundles.is_none(),
                "--no-bundles cannot be combined with --bundles"
            );
            return Ok(Self::None);
        }
        let Some(raw) = cli_bundles else {
            return Ok(Self::Profile);
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "profile" => Ok(Self::Profile),
            "compat" => Ok(Self::Compat),
            "all" => Ok(Self::All),
            "none" => Ok(Self::None),
            other => anyhow::bail!(
                "invalid --bundles mode `{other}` for `hya update`; expected one of: profile, compat, all, none"
            ),
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Profile => "profile",
            Self::Compat => "compat",
            Self::All => "all",
            Self::None => "none",
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use clap::CommandFactory as _;

    fn p(cmd: &str) -> Cli {
        Cli::try_parse_from(cmd.split_whitespace()).unwrap_or_else(|e| panic!("{cmd}: {e}"))
    }

    #[test]
    fn every_shown_command_and_option_has_a_help_text() {
        fn check(cmd: &clap::Command, path: &str, missing: &mut Vec<String>) {
            for arg in cmd.get_arguments().filter(|a| !a.is_hide_set()) {
                if arg.get_help().is_none() {
                    missing.push(format!("{path} <{}>", arg.get_id()));
                }
            }
            for sub in cmd.get_subcommands().filter(|c| !c.is_hide_set()) {
                let path = format!("{path} {}", sub.get_name());
                if sub.get_about().is_none() {
                    missing.push(path.clone());
                }
                check(sub, &path, missing);
            }
        }
        let mut missing = Vec::new();
        check(&Cli::command(), "hya", &mut missing);
        assert!(missing.is_empty(), "{missing:#?}");
    }

    #[test]
    fn deferred_branches_preserve_help_and_suggestions() {
        let full = Cli::command();
        for branch in std::iter::once(&full).chain(full.get_subcommands()) {
            for flag in ["--help", "-h", "--profil"] {
                let mut argv = vec![OsString::from("hya")];
                if branch.get_name() != "hya" {
                    argv.push(branch.get_name().into());
                }
                argv.push(flag.into());
                let output =
                    |cmd: clap::Command| cmd.try_get_matches_from(&argv).unwrap_err().to_string();
                assert_eq!(
                    output(core_command(&argv)),
                    output(full.clone()),
                    "{argv:?}"
                );
            }
        }
    }

    #[test]
    fn cli_parses_commands_enforces_caps_and_rejects_legacy() {
        assert_eq!(Cli::command().get_name(), "hya");
        for bad in [
            "hya auth login --api-key-stdin",
            "hya auth login --oauth test-plan",
            "hya auth login --new",
            "hya auth login --label work",
            "hya auth login --base-url https://example.com",
            "hya --mini",
            "hya --port 3250",
            "hya serve",
            "hya proxy",
            "hya bridge",
            "hya doctor --relay",
            "hya exec --ephemeral -c hi",
            "hya exec hi --include-subagents",
        ] {
            assert!(
                Cli::try_parse_from(bad.split_whitespace()).is_err(),
                "{bad}"
            );
        }
        assert!(reject_bare_only_flags(&p("hya --web-port 4000 doctor")).is_err());
        assert!(
            validate_flag_caps(
                &p("hya --model a/b doctor"),
                "hya doctor",
                FlagCaps::BUNDLES_AND_DB
            )
            .is_err()
        );
        assert!(
            validate_flag_caps(
                &p("hya --trust all server start"),
                "hya server start",
                FlagCaps::FULL_RUNTIME
            )
            .is_err()
        );
        assert!(
            validate_flag_caps(
                &p("hya --trust limited exec hi"),
                "hya exec",
                FlagCaps::HEADLESS_RUNTIME
            )
            .is_ok()
        );
        assert_eq!(
            merge_model_effort(Some("p/m".into()), Some("high".into()))
                .unwrap()
                .as_deref(),
            Some("p/m#high")
        );
        assert!(merge_model_effort(None, Some("high".into())).is_err());
        assert_eq!(resolve_resume(true, None), Some(Resume::Continue));
        assert_eq!(resolve_resume(false, Some("")), Some(Resume::Pick));
        assert_eq!(
            resolve_resume(false, Some("s1")),
            Some(Resume::Session("s1".into()))
        );
        let Command::Attach(a) = p("hya attach http://127.0.0.1:8080/").command.unwrap() else {
            panic!()
        };
        assert_eq!(
            resolve_attach_target(&a).unwrap(),
            AttachTarget::Http("http://127.0.0.1:8080".into())
        );
        let Command::Attach(bad) = p("hya attach http://127.0.0.1:8080 --transport ws")
            .command
            .unwrap()
        else {
            panic!()
        };
        assert!(resolve_attach_target(&bad).is_err());
        let Command::Migrate(m) = p(
            "hya migrate --from pi --from codex --dry-run --force --scope user --dir /tmp/p --json",
        )
        .command
        .unwrap() else {
            panic!()
        };
        assert_eq!(m.from, vec![MigrateSource::Pi, MigrateSource::Codex]);
        assert!(m.dry_run && m.force && m.json);
        assert_eq!(m.scope, MigrateScope::User);
        assert_eq!(m.dir, Some(PathBuf::from("/tmp/p")));
        assert!(
            validate_flag_caps(&p("hya --db /tmp/x migrate"), "hya migrate", FlagCaps::NONE)
                .is_err()
        );

        let Command::Auth {
            command:
                AuthCommand::Login {
                    provider,
                    api_key_stdin,
                    new_account,
                    label,
                    base_url,
                    ..
                },
        } = p("hya auth login anthropic --new --label work --base-url https://relay.example/v1 --api-key-stdin")
            .command
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(provider.as_deref(), Some("anthropic"));
        assert!(api_key_stdin);
        assert!(new_account);
        assert_eq!(label.as_deref(), Some("work"));
        assert_eq!(base_url.as_deref(), Some("https://relay.example/v1"));

        let Command::Auth {
            command: AuthCommand::Use { provider, account },
        } = p("hya auth use anthropic work").command.unwrap()
        else {
            panic!()
        };
        assert_eq!(provider, "anthropic");
        assert_eq!(account, "work");

        // Verify Clap command tree has no conflicting long/short flags.
        Cli::command().debug_assert();

        // Update flags + bundles mode resolution.
        let upd_cli = p(
            "hya update --bundles=compat --json-progress --drain-timeout 45 --allow-restart-in-session",
        );
        assert!(validate_flag_caps(&upd_cli, "hya update", FlagCaps::UPDATE).is_ok());
        assert_eq!(
            UpdateBundlesMode::resolve(upd_cli.bundles.as_deref(), false).unwrap(),
            UpdateBundlesMode::Compat
        );
        let Command::Update(upd) = upd_cli.command.unwrap() else {
            panic!()
        };
        assert!(upd.json_progress);
        assert_eq!(upd.drain_timeout, 45);
        assert!(upd.allow_restart_in_session);
        assert!(
            validate_flag_caps(&p("hya update --bare"), "hya update", FlagCaps::UPDATE).is_err()
        );

        let rb_cli = p("hya update --rollback");
        let Command::Update(rb) = rb_cli.command.unwrap() else {
            panic!()
        };
        assert!(rb.rollback);

        // UpdatePreflight legacy positional socket & new --plan/--commit/--rollback modes.
        let Command::UpdatePreflight(pf_legacy) =
            p("hya update-preflight /tmp/update.sock --from-source --yes")
                .command
                .unwrap()
        else {
            panic!()
        };
        assert_eq!(pf_legacy.socket, Some(PathBuf::from("/tmp/update.sock")));
        assert!(pf_legacy.from_source && pf_legacy.yes);

        let Command::UpdatePreflight(pf_plan) = p(
            "hya update-preflight --plan /tmp/plan.json --staging-dir /tmp/stage --bundles=profile",
        )
        .command
        .unwrap() else {
            panic!()
        };
        assert_eq!(pf_plan.plan, Some(PathBuf::from("/tmp/plan.json")));
        assert_eq!(pf_plan.staging_dir, Some(PathBuf::from("/tmp/stage")));

        let Command::DetachedRestart(dr) =
            p("hya __detached-restart --exe /opt/hya/bin/hya --target-db /tmp/s.db --delay-ms 250")
                .command
                .unwrap()
        else {
            panic!()
        };
        assert_eq!(dr.exe, PathBuf::from("/opt/hya/bin/hya"));
        assert_eq!(dr.target_db, "/tmp/s.db");
        assert_eq!(dr.delay_ms, 250);
    }
}
