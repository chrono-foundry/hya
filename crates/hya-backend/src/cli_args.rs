use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::agent_cmd::AgentCommand;
use crate::auth_cmd::AuthCommand;
use crate::bundle_tooling::cli::BundleCommand;
use crate::models_cmd::ModelCommand;
use crate::provider_cmd::ProviderCommand;
use crate::proxy_cmd::ProxyArgs;
use crate::relay_doctor::RelayDoctorArgs;
use crate::sessions_cmd::SessionCommand;

/// Default WebUI port of bare `hya` and `hya attach` (`--web-port` overrides it).
pub(crate) const DEFAULT_WEB_PORT: u16 = 3250;

#[derive(Parser)]
#[command(
    name = "hya",
    version,
    about = "hya — a multi-agent coding agent",
    long_about = "hya — a multi-agent coding agent.\n\n\
        Run bare `hya` in a terminal to open the TUI and WebUI (http://127.0.0.1:3250) \
        against the local database's backend daemon (auto-started if not running). \
        Use `hya attach` to connect to an existing or remote backend, `hya exec` (or `-p`) \
        for single-turn headless runs, `hya server` for daemon lifecycle, `hya relay` for \
        encrypted remote access, and `hya auth`/`provider`/`model`/`session`/`bundle` for \
        administration."
)]
pub(crate) struct Cli {
    /// Base configuration file (overrides HYA_CONFIG).
    #[arg(long, global = true, value_name = "PATH")]
    pub(crate) config: Option<std::path::PathBuf>,

    /// Standalone user profile (overrides HYA_PROFILE).
    #[arg(long, global = true, env = "HYA_PROFILE", value_name = "NAME")]
    pub(crate) profile: Option<String>,

    /// Override Project trust for this process without saving a decision (headless runs only).
    #[arg(long, global = true, value_parser = ["all", "limited"])]
    pub(crate) trust: Option<String>,

    /// Run a single headless prompt turn and print the output (shortcut for `hya exec`).
    /// Never claimed by bundles; use `hya goal` for iterative goal mode.
    #[arg(
        short = 'p',
        long = "print",
        value_name = "PROMPT",
        conflicts_with_all = ["continue_session", "resume", "web_port", "allow_host"]
    )]
    pub(crate) print: Option<String>,
    /// Resume the most recent session for the current directory (bare `hya` only).
    #[arg(short = 'c', long = "continue", conflicts_with = "resume")]
    pub(crate) continue_session: bool,
    /// Resume a specific session id, or open the session picker when omitted (bare `hya` only).
    #[arg(short = 'r', long, value_name = "ID", num_args = 0..=1, default_missing_value = "")]
    pub(crate) resume: Option<String>,
    /// Port of the local WebUI on 127.0.0.1 (default 3250; 0 picks a free port; bare `hya` only).
    #[arg(long = "web-port", value_name = "PORT")]
    pub(crate) web_port: Option<u16>,
    /// Extra allowed Host header name on the daemon bare `hya` auto-starts (repeatable; bare `hya` only).
    #[arg(long = "allow-host", value_name = "HOST")]
    pub(crate) allow_host: Vec<String>,

    // --- Shared flags (defined once; validated per command via `FlagCaps`) ---
    /// Model id to use (overrides config `default_model` and `HYA_MODEL`).
    #[arg(short = 'm', long, global = true, value_name = "MODEL")]
    pub(crate) model: Option<String>,
    /// Reasoning effort for the selected model, encoded as a `#effort` suffix (requires `--model`).
    #[arg(long, global = true, value_name = "EFFORT")]
    pub(crate) effort: Option<String>,
    /// Auto-approve every tool action (edit/write/shell anywhere). Use with care.
    #[arg(long, global = true)]
    pub(crate) yolo: bool,
    /// Enable no built-in bundles: use only the 8 standard bare tools, core `code-mode`,
    /// `AGENTS.md`, disk skills, MCP, user/project bundles & plugins, and the minimal `hya-bare` agent.
    #[arg(long, global = true, conflicts_with = "bundles")]
    pub(crate) bare: bool,
    /// Select installed bundles to enable (overrides `HYA_BUILTIN_BUNDLES`
    /// and `config.toml` `bundles.builtin`). Accepts `bare`, `full`, or a
    /// comma-separated list of bundle names/IDs, presets (`static`, `presets`,
    /// `tui`, `providers`), and negations (`-network`, `-multi-agent`).
    #[arg(long, global = true, conflicts_with = "bare", value_name = "SPEC")]
    pub(crate) bundles: Option<String>,
    /// Skip external `AGENTS.md` context, MCP servers, disk skills, and user/project bundles/plugins.
    #[arg(long, global = true)]
    pub(crate) pure: bool,
    /// SQLite database path (defaults to `$XDG_STATE_HOME/hya/sessions.db`; use `--ephemeral`
    /// or `:memory:` for an in-memory store).
    #[arg(long, global = true, value_name = "PATH")]
    pub(crate) db: Option<String>,

    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

/// Which shared flags a command actually honors. Anything `false` is rejected
/// explicitly rather than silently ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FlagCaps {
    pub(crate) model: bool,
    pub(crate) yolo: bool,
    pub(crate) bundles: bool,
    pub(crate) pure: bool,
    pub(crate) db: bool,
    pub(crate) trust: bool,
}

impl FlagCaps {
    pub(crate) const NONE: Self = Self {
        model: false,
        yolo: false,
        bundles: false,
        pure: false,
        db: false,
        trust: false,
    };
    pub(crate) const DB_ONLY: Self = Self {
        db: true,
        ..Self::NONE
    };
    pub(crate) const BUNDLES_ONLY: Self = Self {
        bundles: true,
        pure: true,
        ..Self::NONE
    };
    pub(crate) const BUNDLES_AND_DB: Self = Self {
        bundles: true,
        pure: true,
        db: true,
        ..Self::NONE
    };
    pub(crate) const FULL_RUNTIME: Self = Self {
        model: true,
        yolo: true,
        bundles: true,
        pure: true,
        db: true,
        trust: false,
    };
    pub(crate) const HEADLESS_RUNTIME: Self = Self {
        trust: true,
        ..Self::FULL_RUNTIME
    };
    pub(crate) const DRIVER_RUNTIME: Self = Self {
        model: true,
        yolo: true,
        bundles: true,
        pure: true,
        db: false,
        trust: true,
    };
    pub(crate) const ACP: Self = Self {
        model: true,
        yolo: false,
        bundles: true,
        pure: true,
        db: true,
        trust: false,
    };
    pub(crate) const ATTACH: Self = Self {
        model: true,
        yolo: false,
        bundles: false,
        pure: false,
        db: false,
        trust: false,
    };
}

/// Validate that no shared flag disallowed by `caps` was set for `label`.
pub(crate) fn validate_flag_caps(cli: &Cli, label: &str, caps: FlagCaps) -> anyhow::Result<()> {
    if !caps.model && cli.model.is_some() {
        anyhow::bail!("--model does not apply to `{label}`");
    }
    if !caps.model && cli.effort.is_some() {
        anyhow::bail!("--effort does not apply to `{label}`");
    }
    if !caps.yolo && cli.yolo {
        anyhow::bail!("--yolo does not apply to `{label}`");
    }
    if !caps.bundles && cli.bare {
        anyhow::bail!("--bare does not apply to `{label}`");
    }
    if !caps.bundles && cli.bundles.is_some() {
        anyhow::bail!("--bundles does not apply to `{label}`");
    }
    if !caps.pure && cli.pure {
        anyhow::bail!("--pure does not apply to `{label}`");
    }
    if !caps.db && cli.db.is_some() {
        anyhow::bail!("--db does not apply to `{label}`");
    }
    if !caps.trust && cli.trust.is_some() {
        anyhow::bail!(
            "--trust does not apply to `{label}` (use `hya trust` to set the Project decision)"
        );
    }
    Ok(())
}

/// `hya attach`: connect the TUI and WebUI to an existing HTTP backend URL or
/// remote `hya://` relay link (in-process encrypted bridge).
#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttachArgs {
    /// Backend URL (`http(s)://host:port`), relay link (`hya://…`), `-` to read
    /// a relay link from stdin without echoing, or omit to read `$HYA_RELAY_LINK`.
    #[arg(value_name = "URL_OR_LINK")]
    pub(crate) target: Option<String>,
    /// Relay transport binding: `auto`, `grpc`, or `ws` (relay links only).
    #[arg(long, value_name = "BINDING", value_parser = ["auto", "grpc", "ws"])]
    pub(crate) transport: Option<String>,
    /// Extra trusted CA certificates (PEM) for the relay's TLS (relay links only).
    #[arg(long = "ca", value_name = "PEM")]
    pub(crate) ca: Option<PathBuf>,
    /// Port of the local WebUI on 127.0.0.1 (default 3250; 0 picks a free port).
    #[arg(long = "web-port", value_name = "PORT")]
    pub(crate) web_port: Option<u16>,
    /// Resume the most recent session for the current directory.
    #[arg(short = 'c', long = "continue", conflicts_with = "resume")]
    pub(crate) continue_session: bool,
    /// Resume a specific session id, or open the session picker when omitted.
    #[arg(short = 'r', long, value_name = "ID", num_args = 0..=1, default_missing_value = "")]
    pub(crate) resume: Option<String>,
}

/// `hya acp`: serve an ACP v1 editor over standard input and output.
#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub(crate) struct AcpArgs {
    /// Open every new session as a temp chat: the daemon deletes it once the
    /// editor closes it or exits, and it registers no Project. For an
    /// orchestrator's title and metadata generation.
    #[arg(long)]
    pub(crate) temp: bool,
}

/// `hya exec`: run a single prompt headlessly and print the resulting transcript or JSONL stream.
#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExecArgs {
    /// The user prompt to send to the agent. Use `-` to read it from stdin.
    pub(crate) prompt: String,
    /// Emit the event stream as JSONL instead of a rendered transcript.
    #[arg(long)]
    pub(crate) json: bool,
    /// Include durable events from every descendant in the local JSONL stream.
    #[arg(long, requires = "json")]
    pub(crate) include_subagents: bool,
    /// Wall-clock budget in seconds for in-process runs.
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..))]
    pub(crate) time_budget: Option<u64>,
    /// Continue the most recent root session for the current directory.
    #[arg(short = 'c', long = "continue", conflicts_with_all = ["session", "ephemeral"])]
    pub(crate) continue_session: bool,
    /// Continue an existing session by id.
    #[arg(
        short = 's',
        long,
        value_name = "SESSION_ID",
        conflicts_with = "ephemeral"
    )]
    pub(crate) session: Option<String>,
    /// Run against an ephemeral in-memory store (do not persist or route through the daemon).
    #[arg(long)]
    pub(crate) ephemeral: bool,
}

/// `hya server`: manage the foreground server and background daemon lifecycle.
#[derive(Subcommand, Clone, Debug, PartialEq, Eq)]
pub(crate) enum ServerCommand {
    /// Run the HTTP/SSE + gRPC server in the foreground.
    Run {
        /// Address to bind. Use `127.0.0.1:0` for an ephemeral port.
        #[arg(long, default_value = "127.0.0.1:8080", value_name = "ADDR")]
        bind: String,
        /// Extra allowed Host header names besides loopback (repeatable).
        #[arg(long = "allow-host", value_name = "HOST")]
        allow_host: Vec<String>,
        /// Use an ephemeral in-memory store instead of the database file.
        #[arg(long)]
        ephemeral: bool,
        /// Join a secure relay at startup.
        #[command(flatten)]
        relay: RelayFlags,
    },
    /// Start the detached background daemon for `--db` unless one is running.
    Start {
        /// Print `{url, pid, version, startedAt, db, log, started}` as JSON.
        #[arg(long)]
        json: bool,
        /// Extra allowed Host header names besides loopback (repeatable).
        #[arg(long = "allow-host", value_name = "HOST")]
        allow_host: Vec<String>,
        /// Join a secure relay at start.
        #[command(flatten)]
        relay: RelayFlags,
    },
    /// Stop the background daemon of `--db` gracefully (SIGTERM, wait for drain).
    Stop {
        /// Send SIGKILL when the daemon has not stopped within `--timeout`.
        #[arg(long)]
        force: bool,
        /// Seconds to wait for a graceful stop.
        #[arg(long, default_value_t = 45, value_name = "SECONDS")]
        timeout: u64,
    },
    /// Stop the running daemon of `--db` (if any) and start a fresh one.
    Restart {
        /// Print the new daemon as JSON.
        #[arg(long)]
        json: bool,
        /// Send SIGKILL when the old daemon has not stopped within `--timeout`.
        #[arg(long)]
        force: bool,
        /// Seconds to wait for the old daemon to stop.
        #[arg(long, default_value_t = 45, value_name = "SECONDS")]
        timeout: u64,
        /// Extra allowed Host header names (defaults to the old daemon's allowlist).
        #[arg(long = "allow-host", value_name = "HOST")]
        allow_host: Vec<String>,
        /// Join this relay instead of the old daemon's relay.
        #[command(flatten)]
        relay: RelayFlags,
    },
    /// Show the running backend of `--db` (exit 1 when none is running).
    Status {
        /// Print the status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the daemon log file (`<db>.server.log`).
    Logs {
        /// Keep following newly appended log lines until interrupted.
        #[arg(short = 'f', long)]
        follow: bool,
        /// Number of trailing lines to show initially.
        #[arg(short = 'n', long, default_value_t = 100, value_name = "N")]
        lines: usize,
    },
}

/// Relay flags of `hya server run`, `hya server start`, and `hya server restart`.
#[derive(Args, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RelayFlags {
    /// Join the secure relay published at this public URL and print the relay link once on stderr.
    #[arg(long = "relay", value_name = "URL")]
    pub(crate) relay: Option<String>,
    /// Relay binding: `auto`, `grpc`, or `ws`.
    #[arg(
        long = "relay-transport",
        value_name = "BINDING",
        value_parser = ["auto", "grpc", "ws"],
        requires = "relay"
    )]
    pub(crate) relay_transport: Option<String>,
    /// PEM file of extra trusted CA certificates for the relay's TLS.
    #[arg(long = "relay-ca", value_name = "PEM", requires = "relay")]
    pub(crate) relay_ca: Option<PathBuf>,
    /// Use a throwaway relay identity instead of `<db>.relay-identity.json`.
    #[arg(long = "relay-ephemeral", requires = "relay")]
    pub(crate) relay_ephemeral: bool,
    /// Relay heartbeat interval in seconds (default 15).
    #[arg(long = "relay-heartbeat", value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    pub(crate) relay_heartbeat: Option<u64>,
    /// Do not print the relay link (internal: used by daemon launcher).
    #[arg(long = "relay-quiet-link", hide = true)]
    pub(crate) relay_quiet_link: bool,
}

/// `hya relay`: standalone relay tools (`proxy`, `bridge`, `doctor`) and
/// loopback control of the running daemon's relay connector.
#[derive(Subcommand, Clone, Debug, PartialEq, Eq)]
pub(crate) enum RelayCommand {
    /// Run the stateless blind Noise rendezvous proxy (no config, providers, or database).
    Proxy(ProxyArgs),
    /// Open a loopback HTTP bridge carrying encrypted Noise tunnels to a remote backend.
    Bridge(crate::bridge::BridgeArgs),
    /// Probe TLS, gRPC, and WebSocket relay paths end to end and recommend a `t=` transport.
    Doctor(RelayDoctorArgs),
    /// Attach the running daemon of `--db` to a relay and print its secret `hya://` link.
    Connect {
        /// The relay's public URL (`https://host[:port][/prefix]` or `http://…`).
        proxy_url: String,
        /// Relay binding: `auto`, `grpc`, or `ws`.
        #[arg(long, value_name = "BINDING", value_parser = ["auto", "grpc", "ws"], default_value = "auto")]
        transport: String,
        /// PEM file of extra trusted CA certificates.
        #[arg(long = "ca", value_name = "PEM")]
        ca: Option<PathBuf>,
        /// Use a throwaway identity: the link dies with this connection.
        #[arg(long)]
        ephemeral: bool,
        /// Print `{status, link}` as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Disconnect the running daemon of `--db` from the relay.
    Disconnect {
        /// Print the status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the running daemon's relay state (secret link redacted).
    Status {
        /// Print the status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print the running daemon's full secret `hya://` relay link.
    Link {
        /// Print `{link}` as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Rotate the pre-shared key, revoking all previous links and printing the new link.
    Rotate {
        /// Print `{link, status}` as JSON.
        #[arg(long)]
        json: bool,
    },
}

/// Target shell for `hya completions`.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Powershell,
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
pub(crate) enum Command {
    /// Generate schemas or inspect and validate configuration.
    Config {
        #[command(subcommand)]
        command: crate::config_cmd::ConfigCommand,
    },
    /// Inspect or record Project trust.
    Trust {
        #[command(subcommand)]
        command: crate::permissions_cmd::TrustCommand,
    },
    /// Inspect or edit user-local permission rules.
    Permissions {
        #[command(subcommand)]
        command: crate::permissions_cmd::PermissionsCommand,
    },
    /// List or inspect standalone user profiles.
    Profile {
        /// Profile operation.
        #[command(subcommand)]
        command: crate::profile_cmd::ProfileCommand,
    },
    /// Connect the TUI and WebUI to an existing HTTP backend or remote `hya://` relay link.
    Attach(AttachArgs),
    /// Run a single prompt headlessly and print the resulting transcript or JSONL stream.
    Exec(ExecArgs),
    /// Serve an ACP v1 editor over standard input and output.
    Acp(AcpArgs),
    /// Manage the foreground HTTP/gRPC server and background daemon lifecycle.
    Server {
        #[command(subcommand)]
        action: ServerCommand,
    },
    /// Run relay infrastructure (`proxy`, `bridge`, `doctor`) or control the daemon's relay.
    Relay {
        #[command(subcommand)]
        command: RelayCommand,
    },
    /// Manage API keys and OAuth credentials across providers.
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Add, list, or remove model provider declarations.
    Provider {
        #[command(subcommand)]
        command: ProviderCommand,
    },
    /// Inspect the effective model catalog and manage the default model.
    Model {
        #[command(subcommand)]
        command: ModelCommand,
    },
    /// List, archive, unarchive, or inspect persisted sessions.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Inspect selectable agents from the active catalog.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// Install, inspect, enable/disable, pack, and verify `.hyabundle` packages.
    Bundle {
        #[command(subcommand)]
        command: BundleCommand,
    },
    /// Run a local environment health check (config, auth, daemon, bundles, Bun/TUI).
    Doctor {
        /// Emit the health report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Inspect this executable's native bundle ABI.
    Abi {
        #[command(subcommand)]
        command: AbiCommand,
    },
    /// Reinstall or upgrade hya from published GitHub releases and synchronize
    /// installed native bundles.
    Update(crate::release_install::ReleaseInstallArgs),
    // The update-preflight command and its one-byte socket protocol must remain
    // backward compatible with the installed executable across releases.
    #[command(hide = true)]
    UpdatePreflight {
        socket: std::path::PathBuf,
        #[command(flatten)]
        args: crate::release_install::ReleaseInstallArgs,
    },
    /// Generate shell completion scripts for bash, zsh, fish, or PowerShell.
    Completions {
        /// Target shell.
        #[arg(value_enum)]
        shell: CompletionShell,
    },
}

/// Reject bare-only top-level flags on `-p` or any subcommand (core or bundle).
pub(crate) fn reject_bare_only_flags(cli: &Cli) -> anyhow::Result<()> {
    if cli.web_port.is_some() {
        anyhow::bail!(
            "--web-port only applies to bare `hya` (or `hya attach --web-port`); use `hya server run --bind` for the server"
        );
    }
    if cli.continue_session {
        anyhow::bail!(
            "--continue at the root only applies to bare `hya`; pass it after `exec` or `attach`"
        );
    }
    if cli.resume.is_some() {
        anyhow::bail!("--resume at the root only applies to bare `hya`; pass it after `attach`");
    }
    if !cli.allow_host.is_empty() {
        anyhow::bail!(
            "--allow-host at the root only applies to bare `hya`; pass it after `server run|start|restart`"
        );
    }
    Ok(())
}

/// Bare `hya`'s `--allow-host` names (normalized) for the daemon it starts.
pub(crate) fn bare_allow_hosts(cli: &Cli) -> anyhow::Result<Vec<String>> {
    if cli.allow_host.is_empty() {
        return Ok(Vec::new());
    }
    allow_host_names(&cli.allow_host)
}

/// `--allow-host` values checked and normalized (lowercase, IPv6 in
/// brackets), loopback names dropped.
pub(crate) fn allow_host_names(names: &[String]) -> anyhow::Result<Vec<String>> {
    crate::server::HostPolicy::with_hosts(names)
        .map(|policy| policy.extra_hosts())
        .map_err(anyhow::Error::msg)
}

/// The Host allowlist of `hya server run --bind <bind> --allow-host …`: the
/// `--allow-host` names, plus the bind host unless it is a wildcard
/// (`0.0.0.0`, `::`) or loopback.
pub(crate) fn serve_host_policy(
    bind: &str,
    allow_hosts: &[String],
) -> anyhow::Result<crate::server::HostPolicy> {
    let host = bind
        .rsplit_once(':')
        .map_or(bind, |(host, _port)| host)
        .trim();
    let bare = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    let wildcard = bare.is_empty()
        || bare == "*"
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_unspecified());
    let mut names = allow_hosts.to_vec();
    if !wildcard && crate::server::HostPolicy::with_hosts([bare]).is_ok() {
        names.push(bare.to_owned());
    }
    crate::server::HostPolicy::with_hosts(&names).map_err(anyhow::Error::msg)
}

/// Convert `continue_session` + `resume` flags into [`crate::frontend::Resume`].
pub(crate) fn resolve_resume(
    continue_session: bool,
    resume: Option<&str>,
) -> Option<crate::frontend::Resume> {
    use crate::frontend::Resume;
    if continue_session {
        return Some(Resume::Continue);
    }
    let id = resume?.trim();
    Some(if id.is_empty() {
        Resume::Pick
    } else {
        Resume::Session(id.to_string())
    })
}

/// How `hya attach` reaches its target backend: direct HTTP URL or relay link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AttachTarget {
    /// Direct `http://` or `https://` backend URL.
    Http(String),
    /// Remote `hya://` relay link (arg, stdin `-`, or `$HYA_RELAY_LINK`).
    Relay {
        source: crate::bridge::LinkSource,
        ca: Option<PathBuf>,
        transport: Option<crate::relay_net::link::Transport>,
    },
}

/// Parse and validate `hya attach`'s target and relay-only flags.
pub(crate) fn resolve_attach_target(args: &AttachArgs) -> anyhow::Result<AttachTarget> {
    let trimmed = args.target.as_deref().map(str::trim);
    if let Some(url) = trimmed
        && (url.starts_with("http://") || url.starts_with("https://"))
    {
        if url.contains(char::is_whitespace) {
            anyhow::bail!("attach URL must not contain whitespace: {url:?}");
        }
        if args.transport.is_some() {
            anyhow::bail!("--transport only applies to relay links (`hya://…`), not HTTP URLs");
        }
        if args.ca.is_some() {
            anyhow::bail!("--ca only applies to relay links (`hya://…`), not HTTP URLs");
        }
        return Ok(AttachTarget::Http(url.trim_end_matches('/').to_string()));
    }
    let transport = args
        .transport
        .as_deref()
        .map(crate::bridge::parse_transport)
        .transpose()?;
    Ok(AttachTarget::Relay {
        source: crate::bridge::LinkSource::from_arg(trimmed),
        ca: args.ca.clone(),
        transport,
    })
}

/// Merge a validated `--effort` flag into a model reference.
pub(crate) fn merge_model_effort(
    model: Option<String>,
    effort: Option<String>,
) -> anyhow::Result<Option<String>> {
    let Some(effort) = effort
        .map(|value| value.trim().to_string())
        .filter(|v| !v.is_empty())
    else {
        return Ok(model);
    };
    crate::provider::ReasoningEffort::parse(&effort)
        .ok_or_else(|| anyhow::anyhow!("invalid effort `{effort}`"))?;
    let Some(model) = model else {
        anyhow::bail!("--effort requires --model");
    };
    if model.contains('#') {
        anyhow::bail!("--effort conflicts with a model effort suffix");
    }
    Ok(Some(format!("{model}#{effort}")))
}

/// Native ABI commands.
#[derive(Debug, clap::Subcommand)]
pub(crate) enum AbiCommand {
    /// Show the native ABI version, target and interface revisions.
    Info {
        /// Emit a JSON object.
        #[arg(long)]
        json: bool,
    },
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use clap::{CommandFactory as _, Parser as _};

    use super::{
        AttachTarget, Cli, Command, CompletionShell, FlagCaps, RelayCommand, RelayFlags,
        ServerCommand,
    };

    fn p(cmd: &str) -> Cli {
        Cli::try_parse_from(cmd.split_whitespace()).unwrap_or_else(|e| panic!("{cmd}: {e}"))
    }

    fn reject(cmds: &[&str]) {
        for cmd in cmds {
            assert!(
                Cli::try_parse_from(cmd.split_whitespace()).is_err(),
                "{cmd}"
            );
        }
    }

    #[test]
    fn cli_metadata_and_rejected_legacy_commands() {
        assert_eq!(Cli::command().get_name(), "hya");
        let help = Cli::command().render_long_help().to_string();
        for needle in [
            "--web-port <PORT>",
            "--continue",
            "--resume",
            "attach",
            "server",
            "relay",
            "auth",
            "model",
            "session",
            "doctor",
            "completions",
        ] {
            assert!(help.contains(needle), "{help}");
        }
        reject(&[
            "hya --mini",
            "hya --port 3250",
            "hya --backend http://127.0.0.1:8080",
            "hya --connect -",
            "hya serve",
            "hya proxy",
            "hya bridge",
            "hya login openai sk-123",
            "hya oauth status",
            "hya models",
            "hya providers list",
            "hya sessions",
            "hya tail-session hysec_1",
            "hya update version",
            "hya bundle uninstall hya/demo",
            "hya bundle info -f demo.hyabundle",
            "hya bundle install --user demo.hyabundle",
            "hya -c -r",
            "hya -p hi -c",
            "hya -p hi --web-port 3250",
        ]);
    }

    #[test]
    fn parses_redesigned_commands_and_caps() {
        // Attach HTTP vs relay
        let Command::Attach(args) = p("hya attach http://127.0.0.1:4096/ --web-port 0 -c")
            .command
            .unwrap()
        else {
            panic!("expected attach");
        };
        assert_eq!(
            super::resolve_attach_target(&args).unwrap(),
            AttachTarget::Http("http://127.0.0.1:4096".into())
        );
        assert!(args.continue_session && args.web_port == Some(0));

        let Command::Attach(bad_http) = p("hya attach http://127.0.0.1:4096 --transport ws")
            .command
            .unwrap()
        else {
            panic!("expected attach");
        };
        assert!(super::resolve_attach_target(&bad_http).is_err());

        let Command::Attach(relay_args) = p("hya attach - --ca /etc/ca.pem --transport ws")
            .command
            .unwrap()
        else {
            panic!("expected attach");
        };
        assert!(matches!(
            super::resolve_attach_target(&relay_args).unwrap(),
            AttachTarget::Relay { .. }
        ));

        // Server pure subcommands
        assert!(matches!(
            p("hya server run --bind 127.0.0.1:0 --ephemeral").command,
            Some(Command::Server {
                action: ServerCommand::Run {
                    ephemeral: true,
                    ..
                }
            })
        ));
        assert!(matches!(
            p("hya server start --json --db /s.db").command,
            Some(Command::Server {
                action: ServerCommand::Start { json: true, .. }
            })
        ));
        assert!(matches!(
            p("hya server logs -f -n 50").command,
            Some(Command::Server {
                action: ServerCommand::Logs {
                    follow: true,
                    lines: 50
                }
            })
        ));
        reject(&[
            "hya server --bind 127.0.0.1:0 start",
            "hya server --relay https://r.example stop",
        ]);

        // Relay consolidated namespace
        assert!(matches!(
            p("hya relay proxy --bind 127.0.0.1:9000 --idle-timeout 30 --drain-timeout 5").command,
            Some(Command::Relay {
                command: RelayCommand::Proxy(_)
            })
        ));
        assert!(matches!(
            p("hya relay bridge - --bind 127.0.0.1:0 --ca /c.pem --json").command,
            Some(Command::Relay {
                command: RelayCommand::Bridge(_)
            })
        ));
        assert!(matches!(
            p("hya relay doctor https://r.example --ca /c.pem --json").command,
            Some(Command::Relay {
                command: RelayCommand::Doctor(_)
            })
        ));
        assert!(matches!(
            p("hya relay link --json").command,
            Some(Command::Relay {
                command: RelayCommand::Link { json: true }
            })
        ));

        // Exec + -p shortcut
        assert!(matches!(
            p("hya exec -c --json hi").command,
            Some(Command::Exec(ref e)) if e.continue_session && e.json && e.prompt == "hi"
        ));
        assert!(matches!(
            p("hya exec --ephemeral hi").command,
            Some(Command::Exec(ref e)) if e.ephemeral
        ));
        reject(&[
            "hya exec --ephemeral -c hi",
            "hya exec --ephemeral -s ses_1 hi",
            "hya exec -c -s ses_1 hi",
        ]);
        assert_eq!(p("hya -p hello").print.as_deref(), Some("hello"));

        // Auth / Provider / Model / Session / Doctor / Completions / Update
        assert!(matches!(
            p("hya auth login chatgpt --oauth chatgpt-plan --loopback --browser --register-model gpt-5").command,
            Some(Command::Auth { .. })
        ));
        reject(&[
            "hya auth login chatgpt --oauth chatgpt-plan --browser --no-browser",
            "hya auth login chatgpt --api-key-stdin --oauth chatgpt-plan",
            "hya auth login chatgpt --loopback",
        ]);
        assert!(matches!(
            p("hya model list openai --refresh --json").command,
            Some(Command::Model { .. })
        ));
        assert!(matches!(
            p("hya model default openai/gpt-5").command,
            Some(Command::Model { .. })
        ));
        assert!(matches!(
            p("hya session list --all --json").command,
            Some(Command::Session { .. })
        ));
        assert!(matches!(
            p("hya session events hysec_1").command,
            Some(Command::Session { .. })
        ));
        assert!(matches!(
            p("hya doctor --json").command,
            Some(Command::Doctor { json: true })
        ));
        assert!(matches!(
            p("hya completions zsh").command,
            Some(Command::Completions {
                shell: CompletionShell::Zsh
            })
        ));
        assert!(matches!(
            p("hya update --version v1.2.3 --force").command,
            Some(Command::Update(ref u)) if u.version.as_deref() == Some("v1.2.3") && u.force
        ));
        assert!(matches!(
            p("hya update --from-source --auto-toolchain -y").command,
            Some(Command::Update(ref u)) if u.from_source && u.auto_toolchain && u.yes
        ));
        assert!(matches!(
            p("hya abi info --json").command,
            Some(Command::Abi {
                command: super::AbiCommand::Info { json: true }
            })
        ));

        // FlagCaps rejection prevents silent ignoring
        let bad = p("hya --yolo relay proxy");
        assert!(super::validate_flag_caps(&bad, "hya relay proxy", FlagCaps::NONE).is_err());
        let bad_db = p("hya --db /x.db relay doctor https://r.example");
        assert!(super::validate_flag_caps(&bad_db, "hya relay doctor", FlagCaps::NONE).is_err());
        let ok = p("hya --db /x.db server stop");
        assert!(super::validate_flag_caps(&ok, "hya server stop", FlagCaps::DB_ONLY).is_ok());
        assert!(RelayFlags::default().relay.is_none());
    }
}
