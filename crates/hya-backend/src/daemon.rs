//! Database lock/discovery, writer claiming, detached daemon lifecycle, and `hya server`.
use std::fs::OpenOptions;
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cli_args::{RelayFlags, ServerCommand};
use crate::headless::HangupSignals;
use crate::relay;
use crate::server::ShutdownReason;
use crate::store::DatabasePaths;

pub(crate) const EXIT_DB_IN_USE: i32 = 75;
pub(crate) const READY_FD_ENV: &str = "HYA_READY_FD";
/// The readiness pipe a spawning `hya server start` passed in
/// [`READY_FD_ENV`], taken by [`take_ready_fd`] at process start.
static READY_FD: std::sync::Mutex<Option<OwnedFd>> = std::sync::Mutex::new(None);
pub(crate) const START_WAIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(100);

pub(crate) fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn atomic_write(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?
        .write_all(body)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ProfileLaunchSource {
    #[default]
    Base,
    Env,
    Cli,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiscoveredLaunch {
    #[serde(default)]
    pub(crate) profile_source: ProfileLaunchSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) explicit_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) config: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Discovery {
    pub(crate) url: String,
    pub(crate) pid: u32,
    pub(crate) version: String,
    pub(crate) started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) relay: Option<DiscoveredRelay>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) allow_hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) launch: Option<DiscoveredLaunch>,
}

pub(crate) fn current_launch() -> DiscoveredLaunch {
    let (profile_source, explicit_profile) = if let Some(p) = crate::app::config::cli_profile() {
        (ProfileLaunchSource::Cli, Some(p))
    } else if let Some(p) = std::env::var("HYA_PROFILE").ok().filter(|p| !p.is_empty()) {
        (ProfileLaunchSource::Env, Some(p))
    } else {
        (ProfileLaunchSource::Base, None)
    };
    let config =
        crate::app::config::selected_config_path().map(|p| std::path::absolute(&p).unwrap_or(p));
    DiscoveredLaunch {
        profile_source,
        explicit_profile,
        config,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiscoveredRelay {
    pub(crate) proxy_url: String,
    #[serde(default = "auto_t")]
    pub(crate) transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ca: Option<PathBuf>,
    #[serde(default)]
    pub(crate) ephemeral: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) heartbeat_secs: Option<u64>,
}
fn auto_t() -> String {
    "auto".into()
}

pub(crate) fn paths(db: &str) -> Option<DatabasePaths> {
    crate::store::database_paths(db).ok().flatten()
}
pub(crate) fn log_path(db: &str) -> Option<PathBuf> {
    paths(db).map(|p| p.log)
}
pub(crate) fn read_discovery(p: &Path) -> Option<Discovery> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

struct DbLock {
    paths: DatabasePaths,
    published: bool,
}
impl Drop for DbLock {
    fn drop(&mut self) {
        if self.published {
            let _ = std::fs::remove_file(&self.paths.discovery);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Busy {
    pub(crate) db: String,
    pub(crate) paths: DatabasePaths,
    pub(crate) holder_pid: Option<u32>,
    pub(crate) discovery: Option<Discovery>,
}

fn pid_text(pid: Option<u32>) -> String {
    pid.map_or_else(|| "unknown".into(), |p| p.to_string())
}

pub(crate) fn holder(db: &str) -> std::io::Result<Option<Busy>> {
    use std::fs::TryLockError;
    let Some(paths) = crate::store::database_paths(db)? else {
        return Ok(None);
    };
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = match opts.open(&paths.lock) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let locked = |f: &std::fs::File| match f.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    };
    if !locked(&file)? {
        return Ok(None);
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let holder_pid = text.trim().parse().ok().filter(|p| *p > 0);
    let discovery = read_discovery(&paths.discovery).filter(|d| Some(d.pid) == holder_pid);
    if !locked(&file)? {
        return Ok(None);
    }
    Ok(Some(Busy {
        db: db.into(),
        paths,
        holder_pid,
        discovery,
    }))
}

pub(crate) fn connect_url(a: SocketAddr) -> String {
    let ip = match a.ip() {
        IpAddr::V4(v) if v.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v) if v.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    format!("http://{}", SocketAddr::new(ip, a.port()))
}

pub(crate) async fn probe(url: &str, timeout: Duration) -> bool {
    if !url.starts_with("http://") {
        return false;
    }
    let Ok(c) = reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .build()
    else {
        return false;
    };
    let Ok(r) = c
        .get(format!("{}/v2/health", url.trim_end_matches('/')))
        .send()
        .await
    else {
        return false;
    };
    r.status() == 200 && r.json::<Value>().await.is_ok_and(|v| v["ok"] == true)
}

pub(crate) enum Writer {
    Direct(crate::store::SessionStore),
    Server(Discovery),
}

pub(crate) async fn claim(db: &str, cmd: &str) -> Result<Writer> {
    claim_with(crate::app::open_runtime_store(db).await, db, cmd)
}
pub(crate) async fn claim_or_memory(db: &str, cmd: &str) -> Result<Writer> {
    claim_with(crate::app::open_runtime_store_or_memory(db).await, db, cmd)
}
fn claim_with(
    opened: Result<crate::store::SessionStore, crate::app::RuntimeStoreOpenError>,
    db: &str,
    cmd: &str,
) -> Result<Writer> {
    match opened {
        Ok(s) => Ok(Writer::Direct(s)),
        Err(e) if e.is_owner_busy() => {
            let b = holder(db)?;
            if let Some(s) = b.as_ref().and_then(|b| b.discovery.clone()) {
                return Ok(Writer::Server(s));
            }
            let pid = pid_text(b.and_then(|b| b.holder_pid));
            eprintln!(
                "hya {cmd}: database {db} is in use by pid {pid} and it does not serve HTTP yet; try again or stop it"
            );
            std::process::exit(EXIT_DB_IN_USE);
        }
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn exit_unroutable(cmd: &str, db: &str, s: &Discovery, reason: &str) -> ! {
    eprintln!(
        "hya {cmd}: database {db} is in use by hya server pid {} at {}, and {reason}; stop it (`hya server stop --db {db}`) or pass another --db",
        s.pid, s.url
    );
    std::process::exit(EXIT_DB_IN_USE);
}

#[derive(Clone, Debug)]
pub(crate) struct DaemonSpec {
    pub(crate) db: String,
    pub(crate) flags: crate::headless::RunFlags,
    pub(crate) allow_hosts: Vec<String>,
    pub(crate) exe: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ready {
    pub(crate) discovery: Discovery,
    pub(crate) started: bool,
}

pub(crate) async fn running(db: &str) -> Option<Discovery> {
    let f = holder(db).ok()??.discovery?;
    probe(&f.url, Duration::from_secs(2)).await.then_some(f)
}

/// `hya server list`: the running server of each profile, read from discovery files only.
pub(crate) async fn cmd_server_list(json: bool) -> Result<()> {
    let mut rows = Vec::new();
    for (profile, db) in crate::profile_dbs()? {
        if let Some(f) = running(&db).await {
            rows.push((profile, db, f));
        }
    }
    if json {
        let v: Vec<_> = rows
            .iter()
            .map(|(p, db, f)| json!({"profile": p, "url": f.url, "pid": f.pid, "version": f.version, "startedAt": f.started_at, "db": db}))
            .collect();
        println!("{}", serde_json::Value::Array(v));
    } else if rows.is_empty() {
        println!("no hya server is running");
    } else {
        let w = rows.iter().map(|(p, ..)| p.len()).max().unwrap_or(0);
        for (p, db, f) in &rows {
            println!("{p:<w$}  pid {}  {}  hya {}  {db}", f.pid, f.url, f.version);
        }
    }
    Ok(())
}

pub(crate) fn find_backend(
    db: &str,
) -> futures::future::BoxFuture<'_, Option<crate::bundle_tooling::cli::RunningBackend>> {
    Box::pin(async move {
        running(db)
            .await
            .map(|d| crate::bundle_tooling::cli::RunningBackend {
                url: d.url,
                pid: d.pid,
            })
    })
}

pub(crate) async fn start(spec: &DaemonSpec, wait: Duration) -> Result<Ready> {
    start_with_relay(spec, &RelayFlags::default(), wait).await
}

pub(crate) async fn start_with_relay(
    spec: &DaemonSpec,
    rf: &RelayFlags,
    wait: Duration,
) -> Result<Ready> {
    let Some(paths) = crate::store::database_paths(&spec.db)? else {
        bail!(
            "the backend daemon needs a database file; {:?} is in memory (pass --db <path>)",
            spec.db
        );
    };
    if let Some(d) = paths.lock.parent() {
        std::fs::create_dir_all(d)?;
    }
    let (dl, launch) = (
        tokio::time::Instant::now() + wait,
        tokio::time::Instant::now(),
    );
    let (mut child, mut poll) = (None::<Child>, Duration::from_millis(1));
    let reap = |mut c: Child| {
        std::thread::spawn(move || {
            let _ = c.wait();
        });
    };
    loop {
        if let Some(discovery) = running(&spec.db).await {
            let started = child.as_ref().is_some_and(|c| c.id() == discovery.pid);
            if let Some(c) = child.take() {
                reap(c);
            }
            return Ok(Ready { discovery, started });
        }
        if let Some(mut ours) = child.take() {
            match ours.try_wait()? {
                None => child = Some(ours),
                Some(st) if st.code() == Some(EXIT_DB_IN_USE) => {}
                Some(st) => bail!(
                    "hya server (daemon) exited with {st} before it was ready; see {}{}",
                    paths.log.display(),
                    log_tail(&paths.log)
                ),
            }
        }
        if child.is_none() && holder(&spec.db)?.is_none() {
            let (ours, rd) = spawn(spec, rf, &paths.log)?;
            let read = tokio::task::spawn_blocking(move || {
                let mut line = String::new();
                let _ = BufReader::new(std::fs::File::from(rd).take(65536)).read_line(&mut line);
                serde_json::from_slice::<Discovery>(line.as_bytes()).ok()
            });
            if let Ok(Ok(Some(discovery))) = tokio::time::timeout_at(dl, read).await {
                reap(ours);
                return Ok(Ready {
                    discovery,
                    started: true,
                });
            }
            child = Some(ours);
            continue;
        }
        if tokio::time::Instant::now() >= dl {
            let h = holder(&spec.db).ok().flatten();
            if let Some(mut o) = child.take() {
                let _ = o.kill();
                let _ = o.wait();
            }
            let s = wait.as_secs();
            match h {
                Some(b) => bail!(
                    "database {} is held by pid {}, which serves no reachable server (waited {s} s); stop it (`hya server stop --force --db {}`) or pass another --db",
                    spec.db,
                    pid_text(b.holder_pid),
                    spec.db
                ),
                None => bail!(
                    "the hya server daemon did not answer within {s} s; see {}{}",
                    paths.log.display(),
                    log_tail(&paths.log)
                ),
            }
        }
        tokio::time::sleep(poll.min(dl.saturating_duration_since(tokio::time::Instant::now())))
            .await;
        let cap = if launch.elapsed() < Duration::from_secs(1) {
            Duration::from_millis(5)
        } else {
            POLL
        };
        poll = (poll * 2).min(cap);
    }
}

fn log_mode_needs_restricting(metadata: &std::fs::Metadata) -> bool {
    // SAFETY: geteuid only reads process attributes.
    metadata.is_file()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o077 != 0
}

fn restrict_log_mode(file: &std::fs::File, metadata: &std::fs::Metadata) -> std::io::Result<()> {
    if log_mode_needs_restricting(metadata) {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

pub(crate) fn open_log(log: &Path) -> std::io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true).mode(0o600);
    let file = options.open(log)?;
    let metadata = file.metadata()?;
    restrict_log_mode(&file, &metadata)?;
    let mut rotated = log.as_os_str().to_owned();
    rotated.push(".1");
    if metadata.len() > 4 * 1024 * 1024 && std::fs::rename(log, &rotated).is_ok() {
        return options.open(log);
    }
    match std::fs::metadata(&rotated) {
        Ok(metadata) if log_mode_needs_restricting(&metadata) => {}
        Ok(_) => return Ok(file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(file),
        Err(e) => return Err(e),
    }
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(rotated)
    {
        Ok(old) => restrict_log_mode(&old, &old.metadata()?)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(file)
}

fn spawn(spec: &DaemonSpec, r: &RelayFlags, log: &Path) -> Result<(Child, OwnedFd)> {
    let mut file = open_log(log)?;
    let _ = writeln!(
        file,
        "--- hya {} daemon start by pid {} at {} ms (db {})",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        unix_ms(),
        spec.db
    );
    let mut fds: [RawFd; 2] = [-1, -1];
    ensure!(
        unsafe { libc::pipe(fds.as_mut_ptr()) } == 0,
        "create the daemon readiness pipe"
    );
    let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [rd.as_raw_fd(), wr.as_raw_fd()] {
        ensure!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != -1,
            "cloexec"
        );
    }
    let dir = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .filter(|h| h.is_dir())
        .unwrap_or_else(|| PathBuf::from("/"));
    let mut cmd = Command::new(&spec.exe);
    cmd.args(["server", "run", "--bind", "127.0.0.1:0", "--db", &spec.db])
        .current_dir(dir)
        .env_remove(relay::LINK_ENV)
        .env_remove(relay::TOKEN_ENV)
        // A server started from a tool command detaches: it must not die
        // with the hya process that ran that command.
        .env_remove(crate::core_kernel::kernel::tools::tool_owner::OWNER_ENV)
        .env_remove(crate::core_kernel::kernel::tools::tool_owner::CAPTURE_SCOPE_ENV);
    if let Some(p) = crate::app::config::selected_config_path() {
        cmd.arg("--config")
            .arg(std::path::absolute(&p).unwrap_or(p));
    }
    let pairs = [
        ("--profile", crate::app::config::cli_profile()),
        ("--model", spec.flags.model.clone()),
        ("--bundles", spec.flags.runtime.bundles.clone()),
        ("--relay", r.relay.clone()),
        (
            "--relay-transport",
            r.relay.as_ref().and(r.relay_transport.clone()),
        ),
        (
            "--relay-heartbeat",
            r.relay_heartbeat.map(|s| s.to_string()),
        ),
    ];
    for (k, v) in pairs {
        if let Some(v) = v {
            cmd.args([k, &v]);
        }
    }
    for (on, f) in [
        (spec.flags.yolo, "--yolo"),
        (spec.flags.runtime.bare, "--bare"),
        (spec.flags.runtime.pure, "--pure"),
        (r.relay.is_some() && r.relay_ephemeral, "--relay-ephemeral"),
        (r.relay.is_some(), "--relay-quiet-link"),
    ] {
        if on {
            cmd.arg(f);
        }
    }
    if r.relay.is_some()
        && let Some(ca) = &r.relay_ca
    {
        cmd.arg("--relay-ca").arg(ca);
    }
    for h in &spec.allow_hosts {
        cmd.args(["--allow-host", h]);
    }
    let wraw = wr.as_raw_fd();
    cmd.env(READY_FD_ENV, wraw.to_string())
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file);
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 || libc::fcntl(wraw, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let ch = cmd
        .spawn()
        .with_context(|| format!("start {} serve", spec.exe.display()))?;
    drop(wr);
    Ok((ch, rd))
}

/// Take the readiness pipe named by [`READY_FD_ENV`] and remove the
/// variable, so the processes this one starts inherit neither. The pipe is
/// marked close-on-exec and kept for the server's readiness write.
///
/// The variable is honored only when it names the write end of a pipe: a
/// copy inherited by an unrelated process names a descriptor that is not
/// this process's readiness pipe, and taking it would close a file the
/// process opens later (such as its database WAL).
///
/// Call it before the process starts any thread.
pub(crate) fn take_ready_fd() {
    let Some(v) = std::env::var_os(READY_FD_ENV) else {
        return;
    };
    // SAFETY: `cli_main` calls this first, while the process has one thread.
    unsafe { std::env::remove_var(READY_FD_ENV) };
    let Some(fd) = v
        .to_str()
        .and_then(|s| s.trim().parse::<RawFd>().ok())
        .filter(|&fd| fd > libc::STDERR_FILENO)
    else {
        return;
    };
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fstat` only writes the buffer; an invalid `fd` fails with EBADF.
    if unsafe { libc::fstat(fd, st.as_mut_ptr()) } != 0 {
        return;
    }
    // SAFETY: `fstat` succeeded, so it initialized `st`.
    let mode = unsafe { st.assume_init() }.st_mode;
    // SAFETY: `fd` is open (`fstat` succeeded); F_GETFL only reads its flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if mode & libc::S_IFMT != libc::S_IFIFO
        || flags == -1
        || flags & libc::O_ACCMODE != libc::O_WRONLY
    {
        return;
    }
    // SAFETY: `fd` is the open write end of the pipe the spawning daemon
    // handed over; nothing else in this process owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: `fd` is open; F_SETFD only changes its descriptor flags.
    unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    *READY_FD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(fd);
}

fn log_tail(log: &Path) -> String {
    let Ok(t) = std::fs::read_to_string(log) else {
        return String::new();
    };
    let mut ls: Vec<&str> = t.lines().rev().take(12).collect();
    if ls.is_empty() {
        return String::new();
    }
    ls.reverse();
    format!(
        "\n--- {} (last lines) ---\n{}",
        log.display(),
        ls.join("\n")
    )
}

pub(crate) async fn stop(
    db: &str,
    timeout: Duration,
    force: bool,
    reason: ShutdownReason,
) -> Result<Option<(u32, bool)>> {
    let Some(busy) = holder(db)? else {
        return Ok(None);
    };
    let Some(pid) = busy.holder_pid else {
        bail!(
            "database {db} is locked ({}) by a process whose pid is unknown; stop it by hand",
            busy.paths.lock.display()
        );
    };
    let raw = i32::try_from(pid)?;
    if let Ok(b) = serde_json::to_vec(&json!({ "pid": pid, "reason": reason.as_str() })) {
        let _ = atomic_write(&busy.paths.stop, &b);
    }
    let same = || holder(db).map(|h| h.is_some_and(|b| b.holder_pid == Some(pid)));
    if !same()? {
        return Ok(Some((pid, false)));
    }
    unsafe { libc::kill(raw, libc::SIGTERM) };
    let gone = async |t: Duration| -> Result<bool> {
        let dl = tokio::time::Instant::now() + t;
        loop {
            if holder(db)?.is_none() {
                return Ok(true);
            }
            if tokio::time::Instant::now() >= dl {
                return Ok(false);
            }
            tokio::time::sleep(POLL).await;
        }
    };
    if gone(timeout).await? {
        return Ok(Some((pid, false)));
    }
    ensure!(
        force,
        "hya server pid {pid} did not stop within {} s; run `hya server stop --force` to kill it",
        timeout.as_secs()
    );
    if !same()? {
        return Ok(Some((pid, false)));
    }
    unsafe { libc::kill(raw, libc::SIGKILL) };
    ensure!(
        gone(Duration::from_secs(5)).await?,
        "hya server pid {pid} still holds {db} after SIGKILL"
    );
    Ok(Some((pid, true)))
}

pub(crate) fn human_duration(d: Duration) -> String {
    let t = d.as_secs();
    match (t / 86_400, t / 3_600 % 24, t / 60 % 60, t % 60) {
        (0, 0, 0, s) => format!("{s}s"),
        (0, 0, m, s) => format!("{m}m {s}s"),
        (0, h, m, _) => format!("{h}h {m}m"),
        (d, h, _, _) => format!("{d}d {h}h"),
    }
}

pub(crate) fn ready_json(r: &Ready, db: &str) -> Value {
    json!({
        "url": r.discovery.url, "pid": r.discovery.pid, "version": r.discovery.version,
        "startedAt": r.discovery.started_at, "db": db,
        "log": log_path(db).map(|p| p.to_string_lossy().into_owned()), "started": r.started,
    })
}

pub(crate) fn version_note(f: &Discovery) -> Option<String> {
    (f.version != env!("CARGO_PKG_VERSION")).then(|| {
        format!("note: the running server is hya {}, this is hya {}; run `hya server restart` to switch", f.version, env!("CARGO_PKG_VERSION"))
    })
}

pub(crate) async fn cmd_serve(
    bind: String,
    db: String,
    flags: crate::headless::RunFlags,
    rf: RelayFlags,
    allow_hosts: Vec<String>,
) -> Result<()> {
    let relay_settings = relay::settings(&rf)?;
    let hosts = crate::cli_args::serve_host_policy(&bind, &allow_hosts)?;
    let mut signals = HangupSignals::install()?;
    crate::app::startup_trace::mark("backend_start", None);
    let store = match crate::app::open_runtime_store(&db).await {
        Ok(s) => s,
        Err(e) if e.is_owner_busy() => {
            if let Some(b) = holder(&db).ok().flatten() {
                match &b.discovery {
                    Some(f) => eprintln!(
                        "hya server: database {} is already in use by hya server pid {} at {} (hya {}); connect to it (`hya-tui --server {}`, or run bare `hya`, which attaches), stop it, or pass another --db",
                        b.db, f.pid, f.url, f.version, f.url
                    ),
                    None => eprintln!(
                        "hya server: database {} is already in use by pid {} (lock {}); it is still starting or does not serve HTTP; stop it or pass another --db",
                        b.db,
                        pid_text(b.holder_pid),
                        b.paths.lock.display()
                    ),
                }
            } else {
                eprintln!("hya: {:#}", anyhow::Error::from(e));
            }
            std::process::exit(EXIT_DB_IN_USE);
        }
        Err(e) => return Err(e.into()),
    };
    let exit_store = store.clone();
    let prep = async {
        let has_file = store.paths().is_some();
        crate::app::startup_trace::mark("store_open", None);
        crate::app::config::first_run_config_bootstrap(false)?;
        let yolo = flags.yolo;
        let cfg = crate::app::resolve_runtime(flags.model.clone(), flags.runtime.clone())
            .await?
            .with_yolo(yolo);
        crate::app::startup_trace::mark("runtime_resolved", None);
        let sel = cfg.settings.builtin_bundles().clone();
        let settings = crate::app::config::user_settings::SettingsContext::capture(
            cfg.settings.permissions_store.as_deref(),
            &flags,
        );
        let engine = crate::app::ServerEngine::build(store, cfg).await?;
        let mut lock = has_file
            .then(|| {
                paths(&db).map(|paths| DbLock {
                    paths,
                    published: false,
                })
            })
            .flatten();
        crate::app::startup_trace::mark("engine_built", None);
        let rh = crate::server::RelayHost::new(relay::host_config(&db, &rf));
        if let Some(disc) = lock.as_ref().map(|l| l.paths.discovery.clone()) {
            let hb = rf.relay_heartbeat;
            rh.set_settings_hook(Arc::new(move |s| {
                if let Some(mut d) = read_discovery(&disc) {
                    d.relay = s.map(|s| relay::discovered(s, hb));
                    if let Ok(b) = serde_json::to_vec(&d) {
                        let _ = atomic_write(&disc, &b);
                    }
                }
            }));
        }
        let profile = crate::app::config::state_profile()?;
        let mut rt = engine.assemble(|st| {
            st.with_user_settings(settings)
                .with_allowed_hosts(hosts.clone())
                .with_relay_host(rh.clone())
                .with_bundle_control(crate::bundle_tooling::admin::BundleManager::new(
                    sel,
                    profile,
                    db.clone(),
                ))
        })?;
        if yolo {
            eprintln!(
                "hya: --yolo on serve auto-approves ALL tool actions for any client (RCE risk)"
            );
        }
        if let Err(e) = rt.app_state().restore_saved_permissions().await {
            eprintln!("hya: failed to restore saved permission grants ({e})");
        }
        rt.spawn_provider_catalog_refresh(|e| {
            eprintln!("hya: provider catalog refresh failed ({e:#})")
        });
        let lis = tokio::net::TcpListener::bind(&bind)
            .await
            .context("bind server listener")?;
        let addr = lis.local_addr()?;
        let extra = match std::env::var("HYA_GRPC_BIND")
            .ok()
            .filter(|v| !v.is_empty())
        {
            Some(b) => Some(
                tokio::net::TcpListener::bind(&b)
                    .await
                    .with_context(|| format!("bind HYA_GRPC_BIND={b}"))?,
            ),
            None => None,
        };
        let extra_url = extra
            .as_ref()
            .and_then(|l| l.local_addr().ok())
            .map(|a| format!("http://{a}"));
        let server = crate::server::build(rt.app_state().clone());
        rh.set_service(server.clone());
        let resumed = rt.resume_interrupted().await?;
        if !resumed.is_empty() {
            eprintln!(
                "hya: restored {} interrupted session turn(s)",
                resumed.len()
            );
        }
        let launch = current_launch();
        if let Some(lock) = lock.as_mut() {
            let d = Discovery {
                url: connect_url(addr),
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").into(),
                started_at: unix_ms(),
                relay: None,
                allow_hosts: hosts.extra_hosts(),
                launch: Some(launch.clone()),
            };
            atomic_write(&lock.paths.discovery, &serde_json::to_vec(&d)?)?;
            lock.published = true;
        }
        anyhow::Ok((
            format!("http://{addr}"),
            lis,
            extra,
            extra_url,
            server,
            rt,
            lock,
            rh,
            launch,
        ))
    }
    .await;
    let (url, lis, extra, extra_url, server, mut rt, lock, rh, launch) = match prep {
        Ok(p) => p,
        Err(e) => {
            exit_store
                .drain_and_report_exit(crate::store::EXIT_DRAIN_TIMEOUT)
                .await;
            return Err(e);
        }
    };
    let link = match relay_settings {
        Some(s) => match rh.connect(s).await {
            Ok(l) => Some(l),
            Err(e) => {
                rh.shutdown().await;
                drop(lock);
                rt.drain(ShutdownReason::Stop, || {}).await;
                let _ = rt.finish_shutdown().await;
                return Err(e.into());
            }
        },
        None => None,
    };
    println!("hya server listening on {url}");
    if let Some(eu) = &extra_url {
        println!("hya grpc listening on {eu}");
    }
    crate::app::startup_trace::mark("backend_listen", Some(&url));
    let ready = READY_FD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(fd) = ready {
        let body = lock
            .as_ref()
            .and_then(|l| std::fs::read(&l.paths.discovery).ok())
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| {
                serde_json::to_vec(&Discovery {
                    url: url.clone(),
                    pid: std::process::id(),
                    version: crate::version::BACKEND_VERSION.into(),
                    started_at: unix_ms(),
                    relay: None,
                    allow_hosts: Vec::new(),
                    launch: Some(launch),
                })
                .unwrap_or_default()
            });
        let mut f = std::fs::File::from(fd);
        if !body.is_empty() {
            let _ = f.write_all(&body);
            if !body.ends_with(b"\n") {
                let _ = f.write_all(b"\n");
            }
            let _ = f.flush();
        }
    }
    if let Some(l) = link
        && !rf.relay_quiet_link
    {
        relay::print_link(&l.to_secret_string());
    }
    let stop_path = lock.as_ref().map(|l| l.paths.stop.clone());
    let stopping = tokio_util::sync::CancellationToken::new();
    let extra_task = extra.map(|l| {
        let (sv, st) = (server.clone(), stopping.clone());
        tokio::spawn(async move { sv.serve(l, async move { st.cancelled().await }).await })
    });
    let (tx, rx) = tokio::sync::oneshot::channel();
    server
        .serve(lis, async move {
            signals.recv_sig().await;
            let reason = stop_path
                .as_ref()
                .and_then(|p| {
                    let v: Value = serde_json::from_slice(&std::fs::read(p).ok()?).ok()?;
                    if v["pid"].as_u64() != Some(u64::from(std::process::id())) {
                        return None;
                    }
                    let _ = std::fs::remove_file(p);
                    ShutdownReason::parse(v["reason"].as_str()?)
                })
                .unwrap_or(ShutdownReason::Signal);
            rt.drain(reason, || stopping.cancel()).await;
            let _ = tx.send(rt);
        })
        .await;
    if let Some(t) = extra_task {
        t.await?;
    }
    rh.shutdown().await;
    drop(lock);
    rx.await?
        .finish_shutdown()
        .await
        .context("shutdown runtime")
}

pub(crate) async fn cmd_server_action(
    action: ServerCommand,
    db: String,
    flags: crate::headless::RunFlags,
) -> Result<()> {
    let do_stop = |t: u64, force: bool, quiet: bool, reason: ShutdownReason| {
        let db = db.clone();
        async move {
            let line = match stop(&db, Duration::from_secs(t), force, reason).await? {
                None => format!("no hya server is running on {db}"),
                Some((pid, k)) => format!(
                    "{} hya server pid {pid} (db {db}){}",
                    if k { "killed" } else { "stopped" },
                    if reason == ShutdownReason::Stop {
                        "\nconnected TUIs stay disconnected until /reconnect, or until a new hya client starts the next server"
                    } else {
                        ""
                    }
                ),
            };
            if quiet {
                eprintln!("{line}");
            } else {
                println!("{line}");
            }
            anyhow::Ok(())
        }
    };
    match action {
        ServerCommand::Run { .. } | ServerCommand::List(_) => unreachable!(),
        ServerCommand::Start { .. } | ServerCommand::Restart { .. } => {
            let (json, allow_host, rf, restart) = match action {
                ServerCommand::Start {
                    json,
                    allow_host,
                    relay,
                } => (json, allow_host, relay, None),
                ServerCommand::Restart {
                    json,
                    force,
                    timeout,
                    allow_host,
                    relay,
                } => (json, allow_host, relay, Some((force, timeout))),
                _ => unreachable!(),
            };
            let hosts = crate::cli_args::allow_host_names(&allow_host)?;
            let mut rf = relay::absolutize(rf)?;
            relay::settings(&rf)?;
            let asked_hosts = !hosts.is_empty();
            let hosts = if restart.is_some() {
                let old = running(&db).await;
                rf = relay::restart_flags(rf, old.as_ref().and_then(|d| d.relay.as_ref()));
                if asked_hosts {
                    hosts
                } else {
                    old.map(|d| d.allow_hosts).unwrap_or_default()
                }
            } else {
                hosts
            };
            let _ = crate::app::builtin_selection_for(
                flags.runtime.bare,
                flags.runtime.bundles.as_deref(),
            )?;
            let spec = DaemonSpec {
                db: db.clone(),
                flags,
                allow_hosts: hosts,
                exe: std::env::current_exe()?,
            };
            if let Some((force, timeout)) = restart {
                do_stop(timeout, force, json, ShutdownReason::Restart).await?;
            }
            let r = start_with_relay(&spec, &rf, START_WAIT).await?;
            if json {
                let mut v = ready_json(&r, &db);
                if restart.is_some() {
                    v["restarted"] = json!(true);
                }
                println!("{v}");
            } else if r.started {
                let log = log_path(&db).map_or_else(String::new, |p| p.display().to_string());
                println!(
                    "started hya server pid {} at {} (db {db}, log {log})",
                    r.discovery.pid, r.discovery.url
                );
            } else {
                println!(
                    "hya server pid {} already running at {} (hya {}, db {db})",
                    r.discovery.pid, r.discovery.url, r.discovery.version
                );
            }
            if let Some(n) = version_note(&r.discovery) {
                eprintln!("{n}");
            }
            if restart.is_none() && asked_hosts && !r.started {
                eprintln!(
                    "hya: a server was already running; --allow-host was not applied (use `hya server restart --allow-host …`)"
                );
            }
            if rf.relay.is_some() {
                if !r.started {
                    eprintln!(
                        "hya: a server was already running; --relay was not applied (use `hya relay connect <url>`)"
                    );
                } else {
                    match relay::call(
                        &r.discovery.url,
                        reqwest::Method::GET,
                        "/v2/relay/link",
                        None,
                    )
                    .await
                    {
                        Ok(v) => relay::print_link(v["link"].as_str().unwrap_or("")),
                        Err(e) => eprintln!("hya: could not read the relay link ({e:#})"),
                    }
                }
            }
        }
        ServerCommand::Stop { force, timeout } => {
            do_stop(timeout, force, false, ShutdownReason::Stop).await?
        }
        ServerCommand::Status(jf) => {
            let Some(f) = running(&db).await else {
                match holder(&db)? {
                    Some(b) => eprintln!(
                        "hya server pid {} holds {db} but does not answer (starting or stopping)",
                        pid_text(b.holder_pid)
                    ),
                    None => eprintln!("no hya server is running on {db}"),
                }
                std::process::exit(1);
            };
            let up = Duration::from_millis(unix_ms().saturating_sub(f.started_at));
            let log = log_path(&db).map(|p| p.to_string_lossy().into_owned());
            if jf.json {
                println!(
                    "{}",
                    json!({"url": f.url, "pid": f.pid, "version": f.version, "startedAt": f.started_at, "uptimeMs": u64::try_from(up.as_millis()).unwrap_or(u64::MAX), "db": db, "log": log, "relay": f.relay, "allowHosts": f.allow_hosts})
                );
            } else {
                println!(
                    "hya server pid {} running at {}\n  version  {}\n  db       {db}\n  uptime   {}",
                    f.pid,
                    f.url,
                    f.version,
                    human_duration(up)
                );
                if let Some(l) = log {
                    println!("  log      {l}");
                }
                if let Some(r) = &f.relay {
                    println!(
                        "  relay    {} (`hya relay status` for the connection)",
                        r.proxy_url
                    );
                }
                if !f.allow_hosts.is_empty() {
                    println!("  hosts    {}", f.allow_hosts.join(", "));
                }
            }
            if let Some(n) = version_note(&f) {
                eprintln!("{n}");
            }
        }
        ServerCommand::Logs { follow, lines } => {
            let path = log_path(&db)
                .with_context(|| format!("in-memory database `{db}` has no server log file"))?;
            ensure!(
                path.is_file(),
                "no server log file found at {} (start the daemon with `hya server start`)",
                path.display()
            );
            let text = std::fs::read_to_string(&path)?;
            let all: Vec<&str> = text.lines().collect();
            let mut out = String::new();
            for l in &all[all.len().saturating_sub(lines)..] {
                out.push_str(l);
                out.push('\n');
            }
            crate::admin::write_stdout_ok(out.as_bytes(), "write server log output")?;
            if !follow {
                return Ok(());
            }
            let mut pos = std::fs::metadata(&path).map_or(text.len() as u64, |m| m.len());
            let (mut sigs, mut tick) = (
                HangupSignals::install()?,
                tokio::time::interval(Duration::from_millis(200)),
            );
            loop {
                tokio::select! {
                    _ = sigs.recv_sig() => break,
                    _ = tick.tick() => {
                        let Ok(mut f) = std::fs::File::open(&path) else { continue };
                        let len = f.metadata().map_or(0, |m| m.len());
                        if len < pos { pos = 0; }
                        if len > pos {
                            let _ = f.seek(SeekFrom::Start(pos));
                            let mut buf = Vec::new();
                            if f.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                                if std::io::stdout().lock().write_all(&buf).is_err() { break; }
                                let _ = std::io::stdout().flush();
                                pos += buf.len() as u64;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn open_log_restricts_regular_and_rotated_logs_while_preserving_fifo_sinks() {
        use std::os::unix::ffi::OsStrExt as _;

        let root = tempfile::tempdir().unwrap();

        // 1. Non-regular FIFO sink permissions are preserved.
        {
            let dir = root.path().join("fifo");
            std::fs::create_dir_all(&dir).unwrap();
            let sink = dir.join("sink");
            let fifo = std::ffi::CString::new(sink.as_os_str().as_bytes()).unwrap();
            // SAFETY: fifo is a valid, NUL-terminated path in the test directory.
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
            std::fs::set_permissions(&sink, std::fs::Permissions::from_mode(0o666)).unwrap();
            let _reader = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&sink)
                .unwrap();
            let path = dir.join("hya.log");
            std::os::unix::fs::symlink(&sink, &path).unwrap();

            let mut log = open_log(&path).unwrap();
            log.write_all(b"entry\n").unwrap();
            assert_eq!(log.metadata().unwrap().permissions().mode() & 0o777, 0o666);
        }

        // 2. Previously rotated hya.log.1 permissions are restricted to 0600.
        {
            let dir = root.path().join("prev-rotated");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("hya.log");
            let rotated = dir.join("hya.log.1");
            std::fs::write(&path, b"current").unwrap();
            std::fs::write(&rotated, b"legacy").unwrap();
            std::fs::set_permissions(&rotated, std::fs::Permissions::from_mode(0o644)).unwrap();

            open_log(&path).unwrap();
            assert_eq!(
                std::fs::metadata(&rotated).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(std::fs::read(&rotated).unwrap(), b"legacy");
        }

        // 3. Existing regular logs are restricted to 0600, including across >4 MiB rotation.
        {
            let dir = root.path().join("rotate");
            std::fs::create_dir_all(&dir).unwrap();
            for (name, len) in [
                ("sessions.db.server.log", 20),
                ("hya.log", 4 * 1024 * 1024 + 1),
            ] {
                let path = dir.join(name);
                let original = std::fs::File::create(&path).unwrap();
                original.set_len(len).unwrap();
                original
                    .set_permissions(std::fs::Permissions::from_mode(0o644))
                    .unwrap();

                let mut log = open_log(&path).unwrap();
                let metadata = log.metadata().unwrap();
                assert_eq!(metadata.permissions().mode() & 0o777, 0o600, "{name}");
                if name == "hya.log" {
                    assert_eq!(metadata.len(), 0);
                    let rotated = std::fs::metadata(dir.join("hya.log.1")).unwrap();
                    assert_eq!(rotated.len(), len);
                    assert_eq!(rotated.permissions().mode() & 0o777, 0o600);
                } else {
                    assert_eq!(metadata.len(), len);
                }
                log.write_all(b"new entry\n").unwrap();
            }
        }
    }

    #[tokio::test]
    async fn lock_paths_probe_and_ready_pipe() {
        assert!(paths("").is_none() && paths(":memory:").is_none());
        assert_eq!(
            connect_url("0.0.0.0:80".parse().unwrap()),
            "http://127.0.0.1:80"
        );
        assert_eq!(connect_url("[::]:80".parse().unwrap()), "http://[::1]:80");
        assert_eq!(human_duration(Duration::from_secs(3_725)), "1h 2m");
        assert!(!probe("not a url", Duration::from_secs(1)).await);
        let spec = DaemonSpec {
            db: String::new(),
            flags: Default::default(),
            allow_hosts: Vec::new(),
            exe: PathBuf::from("/no/hya"),
        };
        assert!(
            start(&spec, Duration::from_millis(10))
                .await
                .unwrap_err()
                .to_string()
                .contains("--db")
        );
    }

    #[test]
    fn discovery_deserializes_legacy_records_and_roundtrips_launch() {
        let legacy: Discovery = serde_json::from_str(
            r#"{"url":"http://127.0.0.1:8080","pid":42,"version":"0.59.2","startedAt":1}"#,
        )
        .unwrap();
        assert_eq!(legacy.launch, None);
        assert!(legacy.allow_hosts.is_empty());

        let with_launch = Discovery {
            launch: Some(DiscoveredLaunch {
                profile_source: ProfileLaunchSource::Cli,
                explicit_profile: Some("auto".into()),
                config: Some(PathBuf::from("/tmp/hya/config.toml")),
            }),
            ..legacy
        };
        let encoded = serde_json::to_string(&with_launch).unwrap();
        let decoded: Discovery = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, with_launch);
    }
}
