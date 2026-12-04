//! Bare `hya` on a terminal: the TUI and the WebUI (`docs/cli.md`, "Bare
//! `hya`"; ADR-0020, ADR-0023).
//!
//! `hya` only orchestrates processes here; rendering stays in the Bun
//! frontends (ADR-0018/0019), and the backend is a separate daemon that
//! outlives them (ADR-0023):
//!
//! 1. the backend: the running daemon of the database (`<db>.server.json`
//!    whose `/v2/health` answers), else a newly started detached daemon
//!    (`daemon::start`); with `--backend <url>` that URL, which must answer;
//!    with `--connect <link>` no daemon at all: an in-process relay bridge
//!    (`bridge.rs`) whose loopback URL reaches the remote backend;
//! 2. the web host (`packages/hya-tui-web`) serves the WebUI on
//!    `127.0.0.1:<port>`; every browser tab runs the TUI against the backend;
//! 3. the terminal TUI (`packages/hya-tui`) runs on this terminal with
//!    `--web-url <url>` or `--web-error <reason>` (and `--resume [id]` when
//!    `hya --resume [id]` asked for it).
//!
//! Both TUIs also get `--db <db> --hya <this binary>` (neither with
//! `--backend`), so when the backend stops or crashes they find (or start)
//! the next one. With `--connect` they get `--hya <this binary> --remote
//! --server-label "remote: <relay>/<room>"` instead (no database; `--hya`
//! for `/connect-remote`'s `hya bridge`; no local Project for the
//! directory; the header shows the relay, not the loopback URL).
//! The tab command also carries `--web-tab`: a tab's TUI then does not offer
//! `/to-background` and Ctrl+D does not quit it (closing the tab already
//! leaves the session running). The host itself stays generic.
//!
//! When the terminal TUI exits (or `hya` gets SIGINT/SIGTERM/SIGHUP) the web
//! host is stopped (SIGTERM, SIGKILL after a grace period; it stops its tabs'
//! TUIs itself) and `hya` exits with the TUI's status. The backend keeps
//! running (`hya server stop` stops it). While the TUI owns the terminal, this
//! process's stdin is `/dev/null` and its stdout/stderr (web host output) go
//! to the log file `<state dir>/hya.log`; the daemon logs to
//! `<db>.server.log`.

use std::ffi::OsString;
use std::fs::File;
use std::io::Write as _;
use std::os::fd::{AsFd as _, AsRawFd as _, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::{Child, Command};

use crate::daemon;
use crate::db_lock;

/// How long the web host may take to print its readiness line.
const WEB_READY_TIMEOUT: Duration = Duration::from_secs(20);
/// Wait after SIGTERM before SIGKILL for the web host (it gives its tabs'
/// TUIs a few seconds itself) and for the terminal TUI.
const STOP_GRACE: Duration = Duration::from_secs(8);
/// The log file is rotated to `hya.log.1` at startup once it is this large.
const LOG_ROTATE_BYTES: u64 = 4 * 1024 * 1024;
/// Most bytes of the web host's stderr kept to explain a failed start.
const STDERR_KEEP: usize = 4096;
/// One health probe of an explicit `--backend`.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Exit code the TUI uses to ask its supervisor to reload it from disk.
const RELOAD_EXIT_CODE: i32 = 75;
/// Marks the TUI process as directly supervised by Rust (skips Bun supervisor).
const TUI_SUPERVISED_ENV: &str = "HYA_TUI_SUPERVISED";
/// Path where a reloading TUI writes its `{ argv, draft? }` reload request.
const TUI_RELOAD_FILE_ENV: &str = "HYA_TUI_RELOAD_FILE";
/// Supervisor pid watched by the TUI.
const TUI_SUPERVISOR_ENV: &str = "HYA_TUI_SUPERVISOR";
/// JSON reload state (`{ draft? }`) handed to a reloaded TUI.
const TUI_RELOAD_ENV: &str = "HYA_TUI_RELOAD";
/// Tells the TUI that `--server` was already verified alive by the launcher.
const SERVER_VERIFIED_ENV: &str = "HYA_SERVER_VERIFIED";
/// Known backend daemon PID passed alongside `HYA_SERVER_VERIFIED=1`.
const SERVER_PID_ENV: &str = "HYA_SERVER_PID";
/// Known backend daemon start timestamp (unix ms) passed alongside `HYA_SERVER_VERIFIED=1`.
const SERVER_STARTED_AT_ENV: &str = "HYA_SERVER_STARTED_AT";
/// Single-argument Bun flag to skip scanning for `bunfig.toml` and preloads.
const BUN_NO_CONFIG_ARG: &str = "--config=/dev/null";

/// A Bun package `hya` runs: where to find it and how to name it in errors.
pub(crate) struct Asset {
    label: &'static str,
    env: &'static str,
    installed: &'static str,
    workspace: &'static str,
}

/// The OpenTUI terminal frontend.
pub(crate) const TUI_ASSET: Asset = Asset {
    label: "TUI",
    env: "HYA_TUI_DIR",
    installed: "lib/hya/tui",
    workspace: "packages/hya-tui",
};

/// The PTY-to-browser host that serves the WebUI.
pub(crate) const WEB_ASSET: Asset = Asset {
    label: "WebUI host",
    env: "HYA_TUI_WEB_DIR",
    installed: "lib/hya/tui-web",
    workspace: "packages/hya-tui-web",
};

/// Bare `hya` starts the frontends only when both stdin and stdout are
/// terminals; otherwise it prints the guidance banner.
pub(crate) fn should_launch(stdin_tty: bool, stdout_tty: bool) -> bool {
    stdin_tty && stdout_tty
}

fn has_entry(dir: &Path) -> bool {
    dir.join("src/main.ts").is_file()
}

/// `<exe>/../<installed>`, also through the resolved executable when `exe`
/// is a symlink (for example `~/.local/bin/hya` pointing into a prefix).
fn installed_candidates(asset: &Asset, executable: &Path) -> Vec<PathBuf> {
    // `<prefix>/bin/hya` → `<prefix>/<installed>` (lexically, so it does not
    // depend on `bin/..` resolving).
    let beside = |exe: &Path| {
        exe.parent()
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new(".."))
            .join(asset.installed)
    };
    let mut candidates = vec![beside(executable)];
    if let Ok(real) = executable.canonicalize() {
        let candidate = beside(&real);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

/// Find an asset: the `HYA_TUI_DIR` / `HYA_TUI_WEB_DIR` override, else the
/// installed-adjacent `<exe>/../lib/hya/…`, else the workspace package (the
/// order of `hya_app::plugins`' Bun adapter lookup). The directory must hold
/// `src/main.ts` and installed dependencies (`node_modules/`).
pub(crate) fn resolve_asset_dir(
    asset: &Asset,
    override_dir: Option<PathBuf>,
    executable: &Path,
    workspace_root: &Path,
) -> Result<PathBuf, String> {
    let dir = if let Some(dir) = override_dir {
        if !has_entry(&dir) {
            return Err(format!(
                "{}={} has no src/main.ts: the {} frontend is unavailable; install it with `hya update` or set {} to a frontend directory",
                asset.env,
                dir.display(),
                asset.label,
                asset.env
            ));
        }
        dir
    } else {
        let installed = installed_candidates(asset, executable);
        if let Some(dir) = installed.iter().find(|dir| has_entry(dir)) {
            dir.canonicalize().unwrap_or_else(|_| dir.clone())
        } else {
            let workspace = workspace_root.join(asset.workspace);
            if !has_entry(&workspace) {
                let searched: Vec<String> = installed
                    .iter()
                    .chain(std::iter::once(&workspace))
                    .map(|dir| dir.display().to_string())
                    .collect();
                return Err(format!(
                    "the {} frontend is unavailable: no src/main.ts in {}; install it with `hya update` or set {}",
                    asset.label,
                    searched.join(", "),
                    asset.env
                ));
            }
            workspace
        }
    };
    if !dir.join("node_modules").is_dir() {
        return Err(format!(
            "the {} in {} has no dependencies: run `bun install --frozen-lockfile` in that directory",
            asset.label,
            dir.display()
        ));
    }
    Ok(dir)
}

/// Bun is required for the TUI and the WebUI. `found` is
/// `hya_app::plugins::find_bun()`: `$BUN` as given, else the release's
/// `<prefix>/lib/hya/bin/bun`, else `bun` on `PATH`.
pub(crate) fn check_bun(found: Option<PathBuf>) -> Result<PathBuf, String> {
    match found {
        Some(path) if path.is_file() => Ok(path),
        Some(path) => Err(format!(
            "Bun not found at {} (the BUN environment variable); bare `hya` runs the TUI and the WebUI with Bun",
            path.display()
        )),
        None => Err(
            "Bun is required for the TUI and the WebUI but was not found: install the release with `hya update`, or install Bun from https://bun.sh or set BUN=<path>. Other subcommands (`hya server`, `hya exec`, …) do not need it."
                .to_string(),
        ),
    }
}

/// The URL from the web host's `hya-tui-web listening on <url>` line.
pub(crate) fn parse_web_ready_line(line: &str) -> Option<String> {
    let url = line
        .trim()
        .strip_prefix("hya-tui-web listening on ")?
        .split_whitespace()
        .next()?;
    Some(url.to_string())
}

/// A short reason for a web host that exited before it was ready.
pub(crate) fn web_failure_reason(code: Option<i32>, stderr: &str, port: u16) -> String {
    if stderr.contains("in use") {
        return format!("port {port} is in use");
    }
    let Some(code) = code else {
        return "web host exited by a signal".to_string();
    };
    match stderr.lines().map(str::trim).find(|line| !line.is_empty()) {
        Some(line) => format!("web host exited with code {code}: {line}"),
        None => format!("web host exited with code {code}"),
    }
}

/// How the TUIs reach the backend: its URL, and (for a database's daemon,
/// not an explicit `--backend`) the database and the `hya` binary, so a TUI
/// that loses the backend rediscovers or restarts it (`--db`, `--hya`).
/// A remote backend (`--connect`) is reached through the in-process bridge:
/// `remote` is its display label, and the TUIs get `--remote
/// --server-label <label>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BackendLink {
    pub(crate) url: String,
    pub(crate) db: Option<String>,
    pub(crate) hya: Option<PathBuf>,
    pub(crate) remote: Option<String>,
    /// The in-process bridge's token (`--connect`), handed to the TUIs as
    /// `HYA_SERVER_TOKEN` in their environment (never argv).
    pub(crate) token: Option<String>,
    /// Whether `url` was already verified reachable by the launcher.
    pub(crate) verified: bool,
    /// Known backend daemon PID when attached to a local daemon.
    pub(crate) pid: Option<u32>,
    /// Known backend daemon start time (unix ms) when attached to a local daemon.
    pub(crate) started_at: Option<u64>,
}

/// The environment of a frontend child (web host or TUI): never the relay
/// link (`HYA_RELAY_LINK`), and `HYA_SERVER_TOKEN` only as the bridge token
/// of `backend` (a remote backend), else removed.
pub(crate) fn frontend_env(command: &mut std::process::Command, backend: &BackendLink) {
    command.env_remove(crate::bridge::LINK_ENV);
    match &backend.token {
        Some(token) => command.env(crate::bridge::TOKEN_ENV, token),
        None => command.env_remove(crate::bridge::TOKEN_ENV),
    };
}

/// Apply verified-server hints to the TUI environment on initial warm launch;
/// scrub them on reloads or cold concurrent launches so stale metadata never
/// skips health/discovery checks.
fn apply_tui_server_env(
    command: &mut std::process::Command,
    backend: &BackendLink,
    is_reload: bool,
) {
    command
        .env_remove(SERVER_VERIFIED_ENV)
        .env_remove(SERVER_PID_ENV)
        .env_remove(SERVER_STARTED_AT_ENV);
    if !is_reload && backend.verified && !backend.url.is_empty() {
        command.env(SERVER_VERIFIED_ENV, "1");
        if let Some(pid) = backend.pid {
            command.env(SERVER_PID_ENV, pid.to_string());
        }
        if let Some(started_at) = backend.started_at {
            command.env(SERVER_STARTED_AT_ENV, started_at.to_string());
        }
    }
}

/// `hya --continue` / `hya --resume [id]`: what the terminal TUI opens at start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Resume {
    /// `--continue`: the most recent session for the current directory.
    Continue,
    /// `--resume`: the TUI's picker of the directory's sessions.
    Pick,
    /// `--resume <id>`: that session.
    Session(String),
}

/// argv of the web host: every browser tab runs the TUI against `backend`,
/// marked `--web-tab`.
pub(crate) fn web_host_argv(
    bun: &Path,
    web_dir: &Path,
    tui_dir: &Path,
    port: u16,
    cwd: &Path,
    backend: &BackendLink,
) -> Vec<OsString> {
    let mut argv: Vec<OsString> = vec![
        bun.into(),
        BUN_NO_CONFIG_ARG.into(),
        web_dir.join("src/main.ts").into(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string().into(),
        "--cwd".into(),
        cwd.into(),
        "--shift-enter-lf".into(),
        "--".into(),
    ];
    argv.extend(tui_base_argv(bun, tui_dir, backend, cwd));
    argv.push("--web-tab".into());
    argv
}

fn tui_base_argv(bun: &Path, tui_dir: &Path, backend: &BackendLink, cwd: &Path) -> Vec<OsString> {
    let mut argv: Vec<OsString> = vec![
        bun.into(),
        BUN_NO_CONFIG_ARG.into(),
        tui_dir.join("src/main.ts").into(),
    ];
    if !backend.url.is_empty() {
        argv.extend(["--server".into(), backend.url.as_str().into()]);
    }
    argv.extend(["--dir".into(), cwd.into()]);
    if let Some(db) = &backend.db {
        argv.extend(["--db".into(), db.into()]);
    }
    if let Some(hya) = &backend.hya {
        argv.extend(["--hya".into(), hya.into()]);
    }
    if let Some(label) = &backend.remote {
        argv.extend(["--remote".into(), "--server-label".into(), label.into()]);
    }
    argv
}

/// Whether the WebUI came up: its URL, why not, or an async status file
/// written once the background web host finishes starting.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum WebStatus {
    /// The web host is listening on this URL.
    Ready(String),
    /// The web host could not start; the reason is shown in the TUI.
    Failed(String),
    /// The web host is starting concurrently; `frontend.rs` atomically writes
    /// `{"url": ...}` or `{"error": ...}` to this path once ready.
    Pending(PathBuf),
}

/// argv of the terminal TUI.
pub(crate) fn tui_argv(
    bun: &Path,
    tui_dir: &Path,
    backend: &BackendLink,
    cwd: &Path,
    web: &WebStatus,
    resume: Option<&Resume>,
) -> Vec<OsString> {
    tui_argv_with_ready_file(bun, tui_dir, backend, cwd, web, resume, None)
}

fn tui_argv_with_ready_file(
    bun: &Path,
    tui_dir: &Path,
    backend: &BackendLink,
    cwd: &Path,
    web: &WebStatus,
    resume: Option<&Resume>,
    server_ready_file: Option<&Path>,
) -> Vec<OsString> {
    let mut argv = tui_base_argv(bun, tui_dir, backend, cwd);
    if let Some(path) = server_ready_file {
        argv.extend(["--server-ready-file".into(), path.into()]);
    }
    match web {
        WebStatus::Ready(url) => argv.extend(["--web-url".into(), url.into()]),
        WebStatus::Failed(reason) => argv.extend(["--web-error".into(), reason.into()]),
        WebStatus::Pending(path) => argv.extend(["--web-status-file".into(), path.into()]),
    }
    match resume {
        Some(Resume::Continue) => argv.push("--continue".into()),
        Some(Resume::Pick) => argv.push("--resume".into()),
        Some(Resume::Session(id)) => argv.extend(["--resume".into(), id.into()]),
        None => {}
    }
    argv
}

/// Find the backend: the explicit `--backend` URL (which must answer), else
/// the database's running daemon, else a newly started one. The notes are
/// for the log (written once the terminal is handed to the TUI).
pub(crate) async fn connect(
    request: &LaunchRequest,
    exe: &Path,
) -> anyhow::Result<(BackendLink, Vec<String>)> {
    if let Some(url) = &request.backend {
        if !db_lock::probe(url, PROBE_TIMEOUT).await {
            anyhow::bail!(
                "no hya server answers at {url} (GET {url}/v2/health); start one (`hya server start`) or check the URL"
            );
        }
        let link = BackendLink {
            url: url.clone(),
            db: None,
            hya: None,
            remote: None,
            token: None,
            verified: true,
            pid: None,
            started_at: None,
        };
        return Ok((link, vec![format!("hya: attached to {url}")]));
    }
    // Validate `--bundles` / `HYA_BUILTIN_BUNDLES` before spawning a daemon so
    // invalid specs fail immediately instead of waiting on daemon exit.
    let _ = hya_app::builtin_selection_for(request.bare, request.bundles.as_deref())?;
    let spec = daemon_spec(request, exe);
    let ready = daemon::start(&spec, daemon::START_WAIT).await?;
    let notes = daemon_notes(&ready, &request.db);
    let found = &ready.discovery;
    let link = BackendLink {
        url: found.url.clone(),
        db: Some(request.db.clone()),
        hya: Some(exe.to_path_buf()),
        remote: None,
        token: None,
        verified: true,
        pid: Some(found.pid),
        started_at: Some(found.started_at),
    };
    Ok((link, notes))
}

fn daemon_spec(request: &LaunchRequest, exe: &Path) -> daemon::DaemonSpec {
    daemon::DaemonSpec {
        db: request.db.clone(),
        model: request.model.clone(),
        yolo: request.yolo,
        bare: request.bare,
        bundles: request.bundles.clone(),
        pure: request.pure,
        allow_hosts: request.allow_hosts.clone(),
        exe: exe.to_path_buf(),
    }
}

fn daemon_notes(ready: &daemon::Ready, db: &str) -> Vec<String> {
    let found = &ready.discovery;
    let mut notes = vec![if ready.started {
        format!(
            "hya: started the backend daemon pid {} at {} (db {}, log {})",
            found.pid,
            found.url,
            db,
            daemon::log_path(db).map_or_else(String::new, |path| path.display().to_string())
        )
    } else {
        format!(
            "hya: using the running backend daemon pid {} at {} (hya {}); --model/--yolo/--bare/--bundles/--pure/--allow-host of this launch do not apply",
            found.pid, found.url, found.version
        )
    }];
    notes.extend(daemon::version_note(found).map(|note| format!("hya: {note}")));
    notes
}

/// `--connect <link>`: no daemon; start the bridge in this process (it
/// lives as long as bare `hya`) and hand its loopback URL to the TUIs as a
/// fixed remote backend. A lost connection is retried against the same
/// URL: every new connection opens a new tunnel. `relay_ca` is `--relay-ca`
/// (the link already carries `--transport`); `exe` is passed to the TUIs as
/// `--hya`, the binary their `/connect-remote` runs `hya bridge` with.
pub(crate) async fn connect_remote(
    link: hya_relay::link::RelayLink,
    relay_ca: Option<PathBuf>,
    exe: &Path,
    log: crate::bridge::Log,
) -> anyhow::Result<(crate::bridge::Bridge, BackendLink, Vec<String>)> {
    let options = crate::bridge::BridgeOptions {
        client: hya_relay::client::ClientConfig {
            extra_ca_pem: relay_ca,
            ..hya_relay::client::ClientConfig::default()
        },
        ..crate::bridge::BridgeOptions::default()
    };
    let bridge = crate::bridge::Bridge::start(link, options, log).await?;
    let backend = BackendLink {
        url: bridge.url(),
        db: None,
        hya: Some(exe.to_path_buf()),
        remote: Some(bridge.label().to_owned()),
        token: Some(bridge.token().to_owned()),
        verified: true,
        pid: None,
        started_at: None,
    };
    let notes = vec![format!(
        "hya: relay bridge to {} on {}",
        bridge.label(),
        bridge.url()
    )];
    Ok((bridge, backend, notes))
}

/// `hya`'s exit status for the TUI's: its code, or `128 + signal`.
pub(crate) fn exit_code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt as _;
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

/// The log file of bare `hya` in the state directory (`$XDG_STATE_HOME/hya`).
pub(crate) fn log_path(state_dir: &Path) -> PathBuf {
    state_dir.join("hya.log")
}

/// What bare `hya` was asked to run.
pub(crate) struct LaunchRequest {
    /// WebUI port (`--port`; 0 = a free port).
    pub(crate) port: u16,
    /// Resolved, absolute database path (`resolve_interactive_db`).
    pub(crate) db: String,
    /// `--backend <url>`: use this backend instead of the database's daemon.
    pub(crate) backend: Option<String>,
    /// `--resume [id]`: passed to the terminal TUI.
    pub(crate) resume: Option<Resume>,
    pub(crate) model: Option<String>,
    pub(crate) yolo: bool,
    pub(crate) bare: bool,
    pub(crate) bundles: Option<String>,
    pub(crate) pure: bool,
    /// `$XDG_STATE_HOME/hya` (created), home of the log file.
    pub(crate) state_dir: PathBuf,
    /// `--connect <link>`: a remote backend through the relay, instead of
    /// the database's daemon.
    pub(crate) connect: Option<hya_relay::link::RelayLink>,
    /// `--relay-ca <pem>` of `--connect`'s bridge.
    pub(crate) connect_relay_ca: Option<PathBuf>,
    /// `--allow-host` names for a daemon this launch starts.
    pub(crate) allow_hosts: Vec<String>,
}

/// The paths bare `hya` runs: Bun, the two packages, and the workspace.
struct Resolved {
    bun: PathBuf,
    tui: PathBuf,
    web: PathBuf,
    cwd: PathBuf,
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn workspace_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .unwrap_or(manifest)
        .to_path_buf()
}

fn resolve() -> anyhow::Result<Resolved> {
    let bun = check_bun(hya_app::plugins::find_bun()).map_err(anyhow::Error::msg)?;
    let executable = std::env::current_exe().unwrap_or_default();
    let root = workspace_root();
    let tui = resolve_asset_dir(&TUI_ASSET, env_path(TUI_ASSET.env), &executable, &root)
        .map_err(anyhow::Error::msg)?;
    let web = resolve_asset_dir(&WEB_ASSET, env_path(WEB_ASSET.env), &executable, &root)
        .map_err(anyhow::Error::msg)?;
    let cwd = std::env::current_dir().context("read the working directory")?;
    Ok(Resolved { bun, tui, web, cwd })
}

/// RAII temporary file guard that removes the file and any `.tmp` staging file.
struct TempFile(PathBuf);

impl TempFile {
    fn unique(prefix: &str) -> Self {
        Self(std::env::temp_dir().join(format!(
            "{prefix}-{}-{}.json",
            std::process::id(),
            hya_proto::SessionId::new()
        )))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(temp_staging_path(&self.0));
    }
}

/// RAII private temporary directory (`0o700`) for launch status files.
///
/// Keeping watched readiness files in a tiny dedicated directory avoids
/// `fs.watch` scanning a large shared `/tmp` directory table.
struct TempDir(PathBuf);

impl TempDir {
    fn unique(prefix: &str) -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt as _;
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            hya_proto::SessionId::new()
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_staging_path(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}

/// Atomically write `value` as JSON to `path` (write `.tmp` + rename) so
/// concurrent readers never observe partial bytes.
fn atomic_write_json(path: &Path, value: &serde_json::Value) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let tmp = temp_staging_path(path);
    let bytes = serde_json::to_vec(value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&bytes)?;
    file.flush()?;
    drop(file);
    std::fs::rename(&tmp, path)
}

#[derive(Debug, PartialEq)]
struct ReloadRequest {
    argv: Vec<String>,
    draft: Option<serde_json::Value>,
}

/// Parse a TUI reload request JSON matching `packages/hya-tui/src/reload.ts`.
fn parse_reload_request(text: &str) -> Option<ReloadRequest> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object()?;
    let argv_vals = obj.get("argv")?.as_array()?;
    let mut argv = Vec::with_capacity(argv_vals.len());
    for entry in argv_vals {
        argv.push(entry.as_str()?.to_owned());
    }
    let draft = obj.get("draft").and_then(|draft| {
        let d = draft.as_object()?;
        let text = d.get("text")?.as_str()?;
        let cursor = d.get("cursor")?.as_f64()?;
        if !cursor.is_finite() || cursor < 0.0 || cursor.fract() != 0.0 {
            return None;
        }
        Some(serde_json::json!({ "text": text, "cursor": cursor as u64 }))
    });
    Some(ReloadRequest { argv, draft })
}

fn take_reload_request(path: &Path) -> Option<ReloadRequest> {
    let text = std::fs::read_to_string(path).ok()?;
    let _ = std::fs::remove_file(path);
    parse_reload_request(&text)
}

/// Run bare `hya` on a terminal. Returns only on an error before or while
/// starting; otherwise it exits the process with the TUI's status.
pub(crate) async fn run(request: LaunchRequest) -> anyhow::Result<()> {
    hya_app::startup_trace::mark("frontend_launch", None);
    // Everything that can fail cheaply fails here, before the terminal is touched.
    let resolved = resolve()?;
    let exe = std::env::current_exe().context("find the hya binary")?;

    enum LaunchBackend {
        Ready {
            _bridge: Option<crate::bridge::Bridge>,
            link: BackendLink,
            notes: Vec<String>,
        },
        ColdDaemon {
            spec: daemon::DaemonSpec,
            db: String,
            exe: PathBuf,
        },
    }

    let launch = match request.connect.clone() {
        Some(link) => {
            let (bridge, backend, notes) = connect_remote(
                link,
                request.connect_relay_ca.clone(),
                &exe,
                crate::bridge::stderr_log(),
            )
            .await?;
            LaunchBackend::Ready {
                _bridge: Some(bridge),
                link: backend,
                notes,
            }
        }
        None if request.backend.is_some() => {
            let (backend, notes) = connect(&request, &exe).await?;
            LaunchBackend::Ready {
                _bridge: None,
                link: backend,
                notes,
            }
        }
        None => {
            // Validate `--bundles` and `--db` before touching the terminal so
            // invalid arguments fail cleanly on stderr.
            let _ = hya_app::builtin_selection_for(request.bare, request.bundles.as_deref())?;
            if hya_store::database_paths(&request.db)?.is_none() {
                anyhow::bail!(
                    "the backend daemon needs a database file; {:?} is in memory (pass --db <path>)",
                    request.db
                );
            }
            if let Some(found) = daemon::running(&request.db).await {
                let ready = daemon::Ready {
                    discovery: found,
                    started: false,
                };
                let notes = daemon_notes(&ready, &request.db);
                let link = BackendLink {
                    url: ready.discovery.url,
                    db: Some(request.db.clone()),
                    hya: Some(exe.clone()),
                    remote: None,
                    token: None,
                    verified: true,
                    pid: Some(ready.discovery.pid),
                    started_at: Some(ready.discovery.started_at),
                };
                LaunchBackend::Ready {
                    _bridge: None,
                    link,
                    notes,
                }
            } else {
                LaunchBackend::ColdDaemon {
                    spec: daemon_spec(&request, &exe),
                    db: request.db.clone(),
                    exe: exe.clone(),
                }
            }
        }
    };

    let log_file = log_path(&request.state_dir);
    let log =
        open_log(&log_file).with_context(|| format!("open the log file {}", log_file.display()))?;
    let mut signals = StopSignals::install().context("install signal handlers")?;
    let terminal = Terminal::detach(&log).context("hand the terminal to the TUI")?;
    let outcome = match launch {
        LaunchBackend::Ready {
            _bridge,
            link,
            notes,
        } => {
            eprintln!(
                "hya {}: bare launch pid {} in {} (backend {}, db {})",
                env!("CARGO_PKG_VERSION"),
                std::process::id(),
                resolved.cwd.display(),
                link.url,
                link.db
                    .as_deref()
                    .or(link.remote.as_deref())
                    .unwrap_or("(explicit --backend)")
            );
            for note in notes {
                eprintln!("{note}");
            }
            run_frontends_ready(
                request.port,
                &resolved,
                &link,
                request.resume.as_ref(),
                &terminal,
                &mut signals,
            )
            .await
        }
        LaunchBackend::ColdDaemon { spec, db, exe } => {
            eprintln!(
                "hya {}: bare launch pid {} in {} (starting daemon concurrently, db {})",
                env!("CARGO_PKG_VERSION"),
                std::process::id(),
                resolved.cwd.display(),
                db
            );
            run_frontends_cold(
                request.port,
                &resolved,
                spec,
                db,
                exe,
                request.resume.as_ref(),
                &terminal,
                &mut signals,
            )
            .await
        }
    };
    terminal.restore();
    match outcome {
        Ok(code) => {
            let _ = std::io::stdout().flush();
            std::process::exit(code);
        }
        Err(error) => {
            eprintln!("hya: see {} for the WebUI log", log_file.display());
            Err(error)
        }
    }
}

/// Spawn `hya-tui-web` concurrently without blocking the TUI; once it prints
/// its readiness line (or exits/times out), atomically write `{"url": ...}` or
/// `{"error": ...}` to `status_file`.
fn spawn_web_host_background(
    host_argv: Vec<OsString>,
    web_dir: PathBuf,
    port: u16,
    backend: BackendLink,
    status_file: PathBuf,
    slot: Arc<tokio::sync::Mutex<Option<Child>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let outcome = start_web_host(&host_argv, &web_dir, port, &backend, &slot).await;
        match outcome {
            Ok(url) => {
                eprintln!("hya: WebUI Ready({url:?})");
                hya_app::startup_trace::mark("frontend_web_ready", None);
                let _ = atomic_write_json(&status_file, &serde_json::json!({ "url": url }));
            }
            Err(reason) => {
                eprintln!("hya: WebUI Failed({reason:?})");
                hya_app::startup_trace::mark("frontend_web_ready", None);
                let _ = atomic_write_json(&status_file, &serde_json::json!({ "error": reason }));
            }
        }
    })
}

async fn stop_web_slot(slot: &Arc<tokio::sync::Mutex<Option<Child>>>) {
    let host = slot.lock().await.take();
    if let Some(mut host) = host {
        stop_child(&mut host, "web host").await;
    }
}

async fn run_frontends_ready(
    port: u16,
    resolved: &Resolved,
    backend: &BackendLink,
    resume: Option<&Resume>,
    terminal: &Terminal,
    signals: &mut StopSignals,
) -> anyhow::Result<i32> {
    let Resolved { bun, tui, web, cwd } = resolved;
    hya_app::startup_trace::mark("frontend_backend_ready", None);
    let launch_dir = TempDir::unique("hya-launch").context("create launch status directory")?;
    let web_status_path = launch_dir.file("web-status.json");
    let web_slot: Arc<tokio::sync::Mutex<Option<Child>>> = Arc::new(tokio::sync::Mutex::new(None));
    let host_argv = web_host_argv(bun, web, tui, port, cwd, backend);
    let bg_task = spawn_web_host_background(
        host_argv,
        web.clone(),
        port,
        backend.clone(),
        web_status_path.clone(),
        Arc::clone(&web_slot),
    );
    let web_status = WebStatus::Pending(web_status_path);
    let argv = tui_argv(bun, tui, backend, cwd, &web_status, resume);
    let code = run_tui(&argv, tui, terminal, backend, signals).await;
    bg_task.abort();
    stop_web_slot(&web_slot).await;
    eprintln!("hya: frontends stopped ({code:?})");
    code
}

#[allow(clippy::too_many_arguments)]
async fn run_frontends_cold(
    port: u16,
    resolved: &Resolved,
    spec: daemon::DaemonSpec,
    db: String,
    exe: PathBuf,
    resume: Option<&Resume>,
    terminal: &Terminal,
    signals: &mut StopSignals,
) -> anyhow::Result<i32> {
    let Resolved { bun, tui, web, cwd } = resolved;
    let launch_dir = TempDir::unique("hya-launch").context("create launch status directory")?;
    let server_ready_path = launch_dir.file("server-ready.json");
    let web_status_path = launch_dir.file("web-status.json");
    let web_slot: Arc<tokio::sync::Mutex<Option<Child>>> = Arc::new(tokio::sync::Mutex::new(None));

    let bg_bun = bun.clone();
    let bg_tui = tui.clone();
    let bg_web = web.clone();
    let bg_cwd = cwd.clone();
    let bg_db = db.clone();
    let bg_exe = exe.clone();
    let bg_ready_path = server_ready_path.clone();
    let bg_web_status_path = web_status_path.clone();
    let bg_web_slot = Arc::clone(&web_slot);
    let bg_task = tokio::spawn(async move {
        match daemon::start(&spec, daemon::START_WAIT).await {
            Ok(ready) => {
                hya_app::startup_trace::mark("frontend_backend_ready", None);
                let _ = atomic_write_json(&bg_ready_path, &daemon::ready_json(&ready, &bg_db));
                for note in daemon_notes(&ready, &bg_db) {
                    eprintln!("{note}");
                }
                let link = BackendLink {
                    url: ready.discovery.url,
                    db: Some(bg_db),
                    hya: Some(bg_exe),
                    remote: None,
                    token: None,
                    verified: true,
                    pid: Some(ready.discovery.pid),
                    started_at: Some(ready.discovery.started_at),
                };
                let host_argv = web_host_argv(&bg_bun, &bg_web, &bg_tui, port, &bg_cwd, &link);
                match start_web_host(&host_argv, &bg_web, port, &link, &bg_web_slot).await {
                    Ok(url) => {
                        eprintln!("hya: WebUI Ready({url:?})");
                        hya_app::startup_trace::mark("frontend_web_ready", None);
                        let _ = atomic_write_json(
                            &bg_web_status_path,
                            &serde_json::json!({ "url": url }),
                        );
                    }
                    Err(reason) => {
                        eprintln!("hya: WebUI Failed({reason:?})");
                        hya_app::startup_trace::mark("frontend_web_ready", None);
                        let _ = atomic_write_json(
                            &bg_web_status_path,
                            &serde_json::json!({ "error": reason }),
                        );
                    }
                }
            }
            Err(error) => {
                let message = format!("{error:#}");
                eprintln!("hya: backend daemon start failed: {message}");
                let _ = atomic_write_json(&bg_ready_path, &serde_json::json!({ "error": message }));
                let _ = atomic_write_json(
                    &bg_web_status_path,
                    &serde_json::json!({ "error": "backend failed to start" }),
                );
            }
        }
    });

    let cold_backend = BackendLink {
        url: String::new(),
        db: Some(db),
        hya: Some(exe),
        remote: None,
        token: None,
        verified: false,
        pid: None,
        started_at: None,
    };
    let web_status = WebStatus::Pending(web_status_path);
    let argv = tui_argv_with_ready_file(
        bun,
        tui,
        &cold_backend,
        cwd,
        &web_status,
        resume,
        Some(&server_ready_path),
    );
    let code = run_tui(&argv, tui, terminal, &cold_backend, signals).await;
    bg_task.abort();
    stop_web_slot(&web_slot).await;
    eprintln!("hya: frontends stopped ({code:?})");
    code
}

/// Start the web host, store its child in `slot` immediately, and wait for its
/// readiness line; on failure return the reason the TUI shows.
async fn start_web_host(
    argv: &[OsString],
    web_dir: &Path,
    port: u16,
    backend: &BackendLink,
    slot: &Arc<tokio::sync::Mutex<Option<Child>>>,
) -> Result<String, String> {
    let Some((program, args)) = argv.split_first() else {
        return Err("empty web host command".to_string());
    };
    let mut command = Command::new(program);
    frontend_env(command.as_std_mut(), backend);
    command
        .args(args)
        .current_dir(web_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group: a terminal Ctrl+C or hangup reaches the TUI
        // and `hya`, and `hya` stops the host in order.
        .process_group(0)
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| format!("could not start the web host: {error}"))?;
    let stderr_text = Arc::new(Mutex::new(String::new()));
    if let Some(stderr) = child.stderr.take() {
        let keep = Arc::clone(&stderr_text);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                eprintln!("[webui] {line}");
                if let Ok(mut text) = keep.lock()
                    && text.len() < STDERR_KEEP
                {
                    text.push_str(&line);
                    text.push('\n');
                }
            }
        });
    }
    let Some(stdout) = child.stdout.take() else {
        return Err("web host stdout unavailable".to_string());
    };
    // Publish the running child to `slot` before awaiting stdout so early TUI
    // exit can stop it cleanly.
    *slot.lock().await = Some(child);
    let mut lines = BufReader::new(stdout).lines();
    let ready = tokio::time::timeout(WEB_READY_TIMEOUT, async {
        while let Ok(Some(line)) = lines.next_line().await {
            eprintln!("[webui] {line}");
            if let Some(url) = parse_web_ready_line(&line) {
                return Some(url);
            }
        }
        None
    })
    .await;
    match ready {
        Ok(Some(url)) => {
            tokio::spawn(async move {
                while let Ok(Some(line)) = lines.next_line().await {
                    eprintln!("[webui] {line}");
                }
            });
            Ok(url)
        }
        Ok(None) => {
            let mut child = slot.lock().await.take();
            let status = match child.as_mut() {
                Some(child) => {
                    Some(tokio::time::timeout(Duration::from_secs(5), child.wait()).await)
                }
                None => None,
            };
            // Let the stderr reader take the last lines.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let code = match status {
                Some(Ok(Ok(status))) => status.code(),
                _ => None,
            };
            let text = stderr_text
                .lock()
                .map(|text| text.clone())
                .unwrap_or_default();
            Err(web_failure_reason(code, &text, port))
        }
        Err(_) => {
            stop_web_slot(slot).await;
            Err(format!(
                "the web host printed no readiness line within {} s",
                WEB_READY_TIMEOUT.as_secs()
            ))
        }
    }
}

/// Run the terminal TUI directly under Rust supervision (`HYA_TUI_SUPERVISED=1`),
/// looping on exit code 75 (`RELOAD_EXIT_CODE`) to eliminate the redundant Bun
/// supervisor process.
async fn run_tui(
    argv: &[OsString],
    tui_dir: &Path,
    terminal: &Terminal,
    backend: &BackendLink,
    signals: &mut StopSignals,
) -> anyhow::Result<i32> {
    anyhow::ensure!(
        argv.len() >= 3,
        "TUI command needs Bun, --config flag, and an entry script"
    );
    let prefix = argv[..3].to_vec();
    let reload_file = TempFile::unique("hya-tui-reload");
    let mut current_argv = argv.to_vec();
    let mut reload_state: Option<String> = None;
    let mut is_reload = false;
    hya_app::startup_trace::mark("tui_supervisor_entry", None);
    loop {
        let mut child = spawn_tui(
            &current_argv,
            tui_dir,
            terminal,
            backend,
            &reload_file.0,
            reload_state.as_deref(),
            is_reload,
        )?;
        let code = tokio::select! {
            biased;
            signal = signals.recv() => {
                eprintln!("hya: signal {signal}; stopping the TUI");
                stop_child(&mut child, "TUI").await;
                return Ok(128 + signal);
            }
            status = child.wait() => status.map(exit_code).context("wait for the TUI")?,
        };
        if code == RELOAD_EXIT_CODE
            && let Some(request) = take_reload_request(&reload_file.0)
        {
            eprintln!("hya: reloading TUI ({} args)", request.argv.len());
            let mut next = prefix.clone();
            next.extend(request.argv.into_iter().map(OsString::from));
            let state = match request.draft {
                Some(draft) => serde_json::json!({ "draft": draft }),
                None => serde_json::json!({}),
            };
            current_argv = next;
            reload_state = Some(state.to_string());
            is_reload = true;
            continue;
        }
        return Ok(code);
    }
}

fn spawn_tui(
    argv: &[OsString],
    tui_dir: &Path,
    terminal: &Terminal,
    backend: &BackendLink,
    reload_file: &Path,
    reload_state: Option<&str>,
    is_reload: bool,
) -> anyhow::Result<Child> {
    let Some((program, args)) = argv.split_first() else {
        anyhow::bail!("empty TUI command");
    };
    let (stdin, stdout, stderr) = terminal.stdio().context("pass the terminal to the TUI")?;
    let mut command = Command::new(program);
    let std_cmd = command.as_std_mut();
    frontend_env(std_cmd, backend);
    apply_tui_server_env(std_cmd, backend, is_reload);
    std_cmd
        .env(TUI_SUPERVISED_ENV, "1")
        .env(TUI_RELOAD_FILE_ENV, reload_file)
        .env(TUI_SUPERVISOR_ENV, std::process::id().to_string());
    match reload_state {
        Some(state) => std_cmd.env(TUI_RELOAD_ENV, state),
        None => std_cmd.env_remove(TUI_RELOAD_ENV),
    };
    command
        .args(args)
        .current_dir(tui_dir)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("start the TUI ({})", Path::new(program).display()))
}

/// SIGTERM, then SIGKILL after [`STOP_GRACE`]; waits for the exit.
async fn stop_child(child: &mut Child, name: &str) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
        // SAFETY: `kill` has no memory-safety preconditions; `pid` is our
        // own child, not yet reaped (`try_wait` above), so it is not reused.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    match tokio::time::timeout(STOP_GRACE, child.wait()).await {
        Ok(status) => eprintln!("hya: {name} exited ({status:?})"),
        Err(_) => {
            eprintln!("hya: {name} ignored SIGTERM; killing it");
            let _ = child.kill().await;
        }
    }
}

/// SIGINT, SIGTERM, and SIGHUP, installed before any child starts.
struct StopSignals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

impl StopSignals {
    fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    /// The next stop signal's number.
    async fn recv(&mut self) -> i32 {
        tokio::select! {
            _ = self.interrupt.recv() => libc::SIGINT,
            _ = self.terminate.recv() => libc::SIGTERM,
            _ = self.hangup.recv() => libc::SIGHUP,
        }
    }
}

/// Append-only log; rotated once to `hya.log.1` when it grows too large.
fn open_log(path: &Path) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > LOG_ROTATE_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("log.1"));
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

/// The terminal's stdin/stdout/stderr, saved while this process's own fds
/// point at `/dev/null` and the log, so only the TUI draws on the terminal
/// and only the TUI reads it (the server's children inherit the log, not the
/// terminal).
struct Terminal {
    stdin: OwnedFd,
    stdout: OwnedFd,
    stderr: OwnedFd,
}

impl Terminal {
    fn detach(log: &File) -> std::io::Result<Self> {
        let saved = Self {
            stdin: std::io::stdin().as_fd().try_clone_to_owned()?,
            stdout: std::io::stdout().as_fd().try_clone_to_owned()?,
            stderr: std::io::stderr().as_fd().try_clone_to_owned()?,
        };
        let null = File::open("/dev/null")?;
        let _ = std::io::stdout().flush();
        redirect(libc::STDIN_FILENO, null.as_raw_fd())?;
        redirect(libc::STDOUT_FILENO, log.as_raw_fd())?;
        redirect(libc::STDERR_FILENO, log.as_raw_fd())?;
        Ok(saved)
    }

    /// Point stdin/stdout/stderr back at the terminal.
    fn restore(&self) {
        let _ = std::io::stdout().flush();
        let _ = redirect(libc::STDIN_FILENO, self.stdin.as_raw_fd());
        let _ = redirect(libc::STDOUT_FILENO, self.stdout.as_raw_fd());
        let _ = redirect(libc::STDERR_FILENO, self.stderr.as_raw_fd());
    }

    fn stdio(&self) -> std::io::Result<(Stdio, Stdio, Stdio)> {
        Ok((
            Stdio::from(self.stdin.try_clone()?),
            Stdio::from(self.stdout.try_clone()?),
            Stdio::from(self.stderr.try_clone()?),
        ))
    }
}

/// `dup2(source, target)`.
fn redirect(target: RawFd, source: RawFd) -> std::io::Result<()> {
    // SAFETY: `dup2` only manipulates the descriptor table; both descriptors
    // are open (owned by the caller or the standard streams), and replacing
    // a standard stream is the intended effect.
    if unsafe { libc::dup2(source, target) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "hya-frontend-{name}-{}",
                hya_proto::SessionId::new()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn package(&self, relative: &str) -> PathBuf {
            let dir = self.0.join(relative);
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::create_dir_all(dir.join("node_modules")).unwrap();
            std::fs::write(dir.join("src/main.ts"), "").unwrap();
            dir
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn join_os(values: &[OsString]) -> String {
        values
            .iter()
            .map(|v| v.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn daemon_link() -> BackendLink {
        BackendLink {
            url: "http://127.0.0.1:5555".into(),
            db: Some("/state/hya/sessions.db".into()),
            hya: Some(PathBuf::from("/bin/hya")),
            remote: None,
            token: None,
            verified: true,
            pid: Some(4242),
            started_at: Some(1_700_000_000_000),
        }
    }

    fn remote_link() -> BackendLink {
        BackendLink {
            url: "http://127.0.0.1:6001".into(),
            db: None,
            hya: Some(PathBuf::from("/opt/hya/bin/hya")),
            remote: Some("remote: relay.example.com/hya/eh7ddx5bksrgcytl7bkai36se4".into()),
            token: Some("ab".repeat(32)),
            verified: true,
            pid: None,
            started_at: None,
        }
    }

    #[test]
    fn asset_and_bun_resolution_precedence_and_diagnostics() {
        let scratch = Scratch::new("assets");
        let exe = scratch.0.join("prefix/bin/hya");
        let workspace = scratch.0.join("repo");

        // Missing assets list every search location.
        let err = resolve_asset_dir(&TUI_ASSET, None, &exe, &workspace).unwrap_err();
        for needle in [
            "lib/hya/tui",
            "packages/hya-tui",
            "hya update",
            "HYA_TUI_DIR",
        ] {
            assert!(err.contains(needle), "{err}");
        }

        // Missing node_modules asks for `bun install`.
        let no_deps = scratch.0.join("repo/packages/hya-tui");
        std::fs::create_dir_all(no_deps.join("src")).unwrap();
        std::fs::write(no_deps.join("src/main.ts"), "").unwrap();
        let err = resolve_asset_dir(&TUI_ASSET, None, &exe, &workspace).unwrap_err();
        assert!(
            err.contains("bun install") && !err.contains("hya update"),
            "{err}"
        );

        // Workspace -> installed -> explicit override precedence.
        let ws_web = scratch.package("repo/packages/hya-tui-web");
        assert_eq!(
            resolve_asset_dir(&WEB_ASSET, None, &exe, &workspace).unwrap(),
            ws_web
        );
        let inst_web = scratch.package("prefix/lib/hya/tui-web");
        assert_eq!(
            resolve_asset_dir(&WEB_ASSET, None, &exe, &workspace)
                .unwrap()
                .canonicalize()
                .unwrap(),
            inst_web.canonicalize().unwrap()
        );
        let custom = scratch.package("custom-tui");
        assert_eq!(
            resolve_asset_dir(&TUI_ASSET, Some(custom.clone()), &exe, &workspace).unwrap(),
            custom
        );
        let empty = scratch.0.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(
            resolve_asset_dir(&TUI_ASSET, Some(empty), &exe, &workspace)
                .unwrap_err()
                .contains("HYA_TUI_DIR")
        );

        let bun = scratch.0.join("bun");
        std::fs::write(&bun, "").unwrap();
        assert_eq!(check_bun(Some(bun.clone())).unwrap(), bun);
        assert!(check_bun(Some(scratch.0.join("no-bun"))).is_err());
        assert!(check_bun(None).unwrap_err().contains("https://bun.sh"));
    }

    #[test]
    fn launch_gate_readiness_failure_exit_code_and_log_path() {
        use std::os::unix::process::ExitStatusExt as _;
        assert!(should_launch(true, true));
        assert!(!should_launch(false, true) && !should_launch(true, false));
        assert_eq!(
            parse_web_ready_line("  hya-tui-web listening on http://127.0.0.1:3250/\r").as_deref(),
            Some("http://127.0.0.1:3250/")
        );
        assert_eq!(
            parse_web_ready_line("hya server listening on http://x"),
            None
        );
        assert_eq!(parse_web_ready_line("hya-tui-web listening on "), None);
        assert_eq!(
            web_failure_reason(Some(2), "Is port 3250 in use?\n", 3250),
            "port 3250 is in use"
        );
        assert_eq!(
            web_failure_reason(Some(1), "\nerror: boom\n", 3250),
            "web host exited with code 1: error: boom"
        );
        assert_eq!(
            web_failure_reason(None, "", 3250),
            "web host exited by a signal"
        );
        assert_eq!(exit_code(std::process::ExitStatus::from_raw(0)), 0);
        assert_eq!(exit_code(std::process::ExitStatus::from_raw(3 << 8)), 3);
        assert_eq!(exit_code(std::process::ExitStatus::from_raw(15)), 143);
        assert_eq!(
            log_path(Path::new("/state/hya")),
            PathBuf::from("/state/hya/hya.log")
        );
    }

    #[test]
    fn builds_local_remote_and_resume_argv_and_scrubs_child_env() {
        let web_ready = WebStatus::Ready("http://127.0.0.1:3250/".into());
        let host = web_host_argv(
            Path::new("/b/bun"),
            Path::new("/lib/tui-web"),
            Path::new("/lib/tui"),
            3250,
            Path::new("/work"),
            &daemon_link(),
        );
        assert_eq!(
            join_os(&host),
            "/b/bun --config=/dev/null /lib/tui-web/src/main.ts --host 127.0.0.1 --port 3250 --cwd /work --shift-enter-lf -- /b/bun --config=/dev/null /lib/tui/src/main.ts --server http://127.0.0.1:5555 --dir /work --db /state/hya/sessions.db --hya /bin/hya --web-tab"
        );

        let tui = tui_argv(
            Path::new("/b/bun"),
            Path::new("/lib/tui"),
            &daemon_link(),
            Path::new("/work"),
            &web_ready,
            Some(&Resume::Session("hysec_1".into())),
        );
        assert!(!tui.contains(&OsString::from("--web-tab")));
        assert_eq!(
            join_os(&tui[11..]),
            "--web-url http://127.0.0.1:3250/ --resume hysec_1"
        );
        let failed = tui_argv(
            Path::new("/b/bun"),
            Path::new("/lib/tui"),
            &daemon_link(),
            Path::new("/work"),
            &WebStatus::Failed("port 3250 is in use".into()),
            Some(&Resume::Pick),
        );
        assert_eq!(
            join_os(&failed[11..]),
            "--web-error port 3250 is in use --resume"
        );
        let cold_link = BackendLink {
            url: String::new(),
            verified: false,
            pid: None,
            started_at: None,
            ..daemon_link()
        };
        let cold_tui = tui_argv_with_ready_file(
            Path::new("/b/bun"),
            Path::new("/lib/tui"),
            &cold_link,
            Path::new("/work"),
            &WebStatus::Pending(PathBuf::from("/tmp/web.json")),
            None,
            Some(Path::new("/tmp/server.json")),
        );
        assert_eq!(
            join_os(&cold_tui),
            "/b/bun --config=/dev/null /lib/tui/src/main.ts --dir /work --db /state/hya/sessions.db --hya /bin/hya --server-ready-file /tmp/server.json --web-status-file /tmp/web.json"
        );

        let remote_host = web_host_argv(
            Path::new("/b/bun"),
            Path::new("/lib/tui-web"),
            Path::new("/lib/tui"),
            3250,
            Path::new("/work"),
            &remote_link(),
        );
        let remote_tui = tui_argv(
            Path::new("/b/bun"),
            Path::new("/lib/tui"),
            &remote_link(),
            Path::new("/work"),
            &web_ready,
            None,
        );
        for argv in [&remote_host, &remote_tui] {
            assert!(!argv.contains(&OsString::from("--db")));
            assert!(argv.contains(&OsString::from("--remote")));
            assert!(argv.contains(&OsString::from("--server-label")));
            assert!(
                !argv
                    .iter()
                    .any(|a| a.to_string_lossy().contains(&"ab".repeat(32)))
            );
        }

        let envs = |backend: &BackendLink| {
            let mut command = std::process::Command::new("true");
            frontend_env(&mut command, backend);
            command
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let remote_env = envs(&remote_link());
        assert_eq!(remote_env.get("HYA_RELAY_LINK"), Some(&None));
        assert_eq!(
            remote_env.get("HYA_SERVER_TOKEN"),
            Some(&Some("ab".repeat(32)))
        );
        assert_eq!(envs(&daemon_link()).get("HYA_SERVER_TOKEN"), Some(&None));
    }

    async fn health_server(ok: bool) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = [0u8; 1024];
                let _ = socket.read(&mut buffer).await;
                let body = format!(r#"{{"ok":{ok},"version":"x"}}"#);
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });
        url
    }

    #[tokio::test]
    async fn explicit_backend_health_check_and_error() {
        let req = |backend| LaunchRequest {
            port: 0,
            db: "/nonexistent/hya/sessions.db".into(),
            backend,
            resume: None,
            model: None,
            yolo: false,
            bare: false,
            bundles: None,
            pure: false,
            state_dir: PathBuf::from("/nonexistent/hya"),
            connect: None,
            connect_relay_ca: None,
            allow_hosts: Vec::new(),
        };
        let ok_url = health_server(true).await;
        let (link, _) = connect(&req(Some(ok_url.clone())), Path::new("/bin/hya"))
            .await
            .unwrap();
        assert_eq!(link.url, ok_url);
        assert!(link.db.is_none() && link.hya.is_none());

        let bad_url = health_server(false).await;
        let err = connect(&req(Some(bad_url.clone())), Path::new("/bin/hya"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&bad_url) && err.contains("hya server start"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn connect_starts_a_loopback_bridge_and_labels_the_remote() {
        use hya_relay::link::{RelayAddress, RelayLink, RoomId, Transport};
        use hya_relay::server::{RelayServer, RelayServerConfig};
        let (relay, serve) = RelayServer::bind(
            RelayServerConfig::new("127.0.0.1:0".parse().unwrap()),
            std::future::pending(),
        )
        .await
        .unwrap();
        let relay_task = tokio::spawn(serve);
        let link = RelayLink::new(
            RelayAddress::new(false, "127.0.0.1", Some(relay.port()), "").unwrap(),
            RoomId::from_ed25519(&[7; 32]),
            Transport::Auto,
            [1; 32],
            [2; 32],
        );
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let keep = lines.clone();
        let log: crate::bridge::Log =
            Arc::new(move |line| keep.lock().unwrap().push(line.to_owned()));
        let exe = Path::new("/opt/hya/bin/hya");
        let (bridge, link_out, notes) = connect_remote(link.clone(), None, exe, log).await.unwrap();
        assert_eq!(link_out.url, bridge.url());
        assert_eq!(link_out.token.as_deref(), Some(bridge.token()));
        assert_eq!(link_out.db, None);
        assert_eq!(link_out.hya.as_deref(), Some(exe));
        assert_eq!(
            link_out.remote.as_deref(),
            Some(format!("remote: 127.0.0.1:{}/{}", relay.port(), link.room_id()).as_str())
        );
        let secret = link.to_secret_string();
        let fragment = secret.split_once('#').unwrap().1;
        for line in notes.iter().chain(lines.lock().unwrap().iter()) {
            assert!(
                !line.contains(fragment) && !line.contains(bridge.token()),
                "{line}"
            );
        }
        relay_task.abort();
    }

    #[test]
    fn reload_request_parsing_verified_env_and_atomic_json() {
        assert_eq!(
            parse_reload_request(r#"{"argv":["--server","http://127.0.0.1:9","--session","s1"]}"#),
            Some(ReloadRequest {
                argv: vec![
                    "--server".into(),
                    "http://127.0.0.1:9".into(),
                    "--session".into(),
                    "s1".into(),
                ],
                draft: None,
            })
        );
        assert_eq!(
            parse_reload_request(r#"{"argv":["--dir","/w"],"draft":{"text":"hello","cursor":5}}"#),
            Some(ReloadRequest {
                argv: vec!["--dir".into(), "/w".into()],
                draft: Some(serde_json::json!({ "text": "hello", "cursor": 5 })),
            })
        );
        assert_eq!(parse_reload_request("not json"), None);
        assert_eq!(parse_reload_request(r#"{"argv":[123]}"#), None);

        let env_map = |backend: &BackendLink, is_reload: bool| {
            let mut cmd = std::process::Command::new("true");
            apply_tui_server_env(&mut cmd, backend, is_reload);
            cmd.get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let warm = env_map(&daemon_link(), false);
        assert_eq!(warm.get(SERVER_VERIFIED_ENV), Some(&Some("1".into())));
        assert_eq!(warm.get(SERVER_PID_ENV), Some(&Some("4242".into())));
        assert_eq!(
            warm.get(SERVER_STARTED_AT_ENV),
            Some(&Some("1700000000000".into()))
        );
        let reload = env_map(&daemon_link(), true);
        assert_eq!(reload.get(SERVER_VERIFIED_ENV), Some(&None));
        assert_eq!(reload.get(SERVER_PID_ENV), Some(&None));

        let scratch = Scratch::new("atomic-json");
        let target = scratch.0.join("status.json");
        atomic_write_json(
            &target,
            &serde_json::json!({ "url": "http://127.0.0.1:3250/" }),
        )
        .unwrap();
        assert!(!temp_staging_path(&target).exists());
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(parsed["url"], "http://127.0.0.1:3250/");
    }
}
