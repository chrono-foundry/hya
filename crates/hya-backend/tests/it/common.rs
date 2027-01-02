//! Shared scratch-dir, subprocess, readiness, and daemon helpers for `tests/it/`.
#![allow(dead_code)]

use std::ffi::OsStr;
use std::io::{BufRead as _, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Build an integration fixture path. Each expansion owns its counter, so
/// different fixtures keep independent sequences even when run in parallel.
macro_rules! fixture_path {
    ($name:literal) => {{
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            $name,
            nanos = nanos,
            id = id,
            pid = std::process::id()
        ))
    }};
}
pub(crate) use fixture_path;

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

#[path = "../../../../tests/fixtures/offline_catalogs.rs"]
mod offline_catalogs;

#[tokio::test]
async fn test_process_disables_remote_catalogs_by_default() {
    let _env = crate::environment::env_read_lock().await;
    assert_eq!(
        std::env::var("HYA_DISABLE_MODELS_FETCH").as_deref(),
        Ok("1")
    );
}

// Assert at the call site, including when the tool or context is a temporary.
macro_rules! tool_ok {
    ($tool:expr, $ctx:expr, $input:expr $(,)?) => {
        $tool.execute($ctx, $input).await.unwrap()
    };
}

macro_rules! tool_err {
    ($tool:expr, $ctx:expr, $input:expr $(,)?) => {
        $tool.execute($ctx, $input).await.unwrap_err()
    };
}
pub(crate) use {tool_err, tool_ok};

/// A `default`-mode permission policy with `permissions.toml`-style rules.
pub fn policy(allow: &[&str], deny: &[&str]) -> hya_backend::permission::PermissionPolicy {
    let list = |r: &[&str]| r.iter().map(|s| (*s).to_owned()).collect();
    hya_backend::permission::PermissionPolicy::compile(
        hya_backend::permission::PermissionRuleSpec {
            allow: list(allow),
            deny: list(deny),
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("compile test policy: {e}"))
}

/// A `bypass`-mode policy: everything not explicitly denied runs unprompted.
pub fn bypass() -> hya_backend::permission::PermissionPolicy {
    hya_backend::permission::PermissionPolicy::with_mode(hya_backend::tool::PermissionModel::Bypass)
}

/// Resolve the `hya` binary path, preferring nextest's runtime-remapped
/// `NEXTEST_BIN_EXE_hya` so archived test runs work across directories.
/// Argv prefix that runs a Python program on this host: `python3` where it
/// exists; on Windows fall back to `python`, the `py -3` launcher, then a
/// per-user Python install (this repo's test fixtures are Python scripts).
pub fn python_prefix() -> Vec<String> {
    static PREFIX: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    PREFIX.get_or_init(resolve_python_prefix).clone()
}

/// [`python_prefix`] followed by `args`.
pub fn python_command(args: &[&str]) -> Vec<String> {
    let mut command = python_prefix();
    command.extend(args.iter().map(|arg| (*arg).to_string()));
    command
}

/// `python_prefix` joined for embedding in a shell command string, with
/// Windows paths rewritten to forward-slash form and quoted when needed.
pub fn python_shell_prefix() -> String {
    python_prefix()
        .iter()
        .map(|part| shell_quote(part))
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_quote(part: &str) -> String {
    let slashy = if cfg!(windows) {
        part.replace('\\', "/")
    } else {
        part.to_string()
    };
    if !slashy.is_empty()
        && slashy
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_@%+=:,./".contains(c))
    {
        slashy
    } else {
        format!("'{}'", slashy.replace('\'', "'\\''"))
    }
}

/// Manifest-ready `python_prefix`: every element double-quoted
/// (TOML/JSON/YAML-compatible), comma-joined for an array literal.
pub fn python_manifest_prefix() -> String {
    python_prefix()
        .iter()
        .map(|part| format!("{part:?}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn resolve_python_prefix() -> Vec<String> {
    if let Ok(program) = std::env::var("HYA_TEST_PYTHON")
        && !program.trim().is_empty()
    {
        return vec![program];
    }
    for candidate in [&["python3"][..], &["python"][..], &["py", "-3"][..]] {
        if python_probe(candidate) {
            return candidate.iter().map(|s| (*s).to_string()).collect();
        }
    }
    if let Some(program) = per_user_python() {
        return vec![program.to_string_lossy().into_owned()];
    }
    vec!["python3".to_string()]
}

fn python_probe(candidate: &[&str]) -> bool {
    Command::new(candidate[0])
        .args(&candidate[1..])
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn per_user_python() -> Option<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")?;
    let programs = Path::new(&local_app_data).join("Programs").join("Python");
    let mut best: Option<(u32, PathBuf)> = None;
    for entry in std::fs::read_dir(&programs).ok()?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(digits) = name.strip_prefix("Python") else {
            continue;
        };
        if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(version) = digits.parse::<u32>() else {
            continue;
        };
        let candidate = entry.path().join("python.exe");
        if candidate.is_file()
            && match &best {
                Some((best_version, _)) => version > *best_version,
                None => true,
            }
        {
            best = Some((version, candidate));
        }
    }
    best.map(|(_, path)| path)
}

pub fn hya_bin() -> String {
    std::env::var("NEXTEST_BIN_EXE_hya")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_hya"))
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_hya").to_owned())
}

pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(prefix: &str) -> Result<Self, Box<dyn std::error::Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{serial}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir.canonicalize()?))
    }

    pub fn db(&self) -> PathBuf {
        self.0.join("state/sessions.db")
    }

    // Keep CLI clients and daemons on the same runtime root when a long
    // database path relocates the control socket.
    pub fn hya_with_runtime(&self) -> Command {
        let mut cmd = self.hya();
        for key in ["XDG_RUNTIME_DIR", "TMPDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd
    }

    pub fn hya(&self) -> Command {
        let mut command = Command::new(hya_bin());
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.0.join("home"))
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_DATA_HOME", self.0.join("data"))
            .env("XDG_STATE_HOME", self.0.join("state"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            .env("HYA_DISABLE_LOCAL_DISCOVERY", "1")
            .env("HYA_DISABLE_MODELS_FETCH", "1")
            .env("NO_COLOR", "1")
            .current_dir(&self.0)
            .stdin(Stdio::null());
        preserve_windows_env(&mut command);
        command
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Create a symbolic link to a file, cfg-split so tests compile on Windows.
pub fn symlink_file(original: impl AsRef<Path>, link: impl AsRef<Path>) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(original, link)
    }
    #[cfg(not(unix))]
    {
        std::os::windows::fs::symlink_file(original, link)
    }
}

/// Create a symbolic link to a directory, cfg-split so tests compile on Windows.
pub fn symlink_dir(original: impl AsRef<Path>, link: impl AsRef<Path>) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(original, link)
    }
    #[cfg(not(unix))]
    {
        std::os::windows::fs::symlink_dir(original, link)
    }
}

/// Create a symbolic link, dispatching on whether `original` is an existing
/// directory; dangling targets are treated as files.
pub fn symlink(original: impl AsRef<Path>, link: impl AsRef<Path>) -> std::io::Result<()> {
    if original.as_ref().is_dir() {
        symlink_dir(original, link)
    } else {
        symlink_file(original, link)
    }
}

/// Set permission bits on unix; a no-op elsewhere (Windows has no mode bits).
pub fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Mark `path` executable on unix (0o755); a no-op elsewhere.
pub fn make_executable(path: &Path) -> std::io::Result<()> {
    set_mode(path, 0o755)
}

/// Force-kill a process by pid (unix SIGKILL; best-effort `taskkill /F` elsewhere).
pub fn kill_process(pid: i32) {
    #[cfg(unix)]
    {
        // SAFETY: callers pass pids of processes they spawned or read from
        // files those processes wrote.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    #[cfg(not(unix))]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Terminate a process by pid (unix SIGTERM; best-effort `taskkill` elsewhere).
pub fn terminate_process(pid: i32) {
    #[cfg(unix)]
    {
        // SAFETY: callers pass pids of their own unreaped child processes.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    #[cfg(not(unix))]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Force-kill a process group by leader pid (unix `killpg`; the leader
/// process itself elsewhere, where process groups do not exist).
pub fn kill_process_group(pid: i32) {
    #[cfg(unix)]
    {
        // SAFETY: callers pass pgids of process groups their commands created.
        unsafe { libc::killpg(pid, libc::SIGKILL) };
    }
    #[cfg(not(unix))]
    {
        kill_process(pid);
    }
}

/// Whether a process with `pid` currently exists.
#[cfg(unix)]
pub fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only probes existence.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0
}

/// Whether a process with `pid` currently exists.
#[cfg(not(unix))]
pub fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(&pid.to_string()))
}

/// Winsock cannot initialize without SystemRoot on Windows
/// (WSAEPROVIDERFAILEDINIT, os error 10106), so env_clear()ed children
/// that open sockets must carry the Windows system variables over.
pub fn preserve_windows_env(command: &mut Command) {
    #[cfg(windows)]
    for key in ["SystemRoot", "windir", "TEMP", "TMP", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    #[cfg(not(windows))]
    let _ = command;
}

pub fn combined_text(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

pub fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed: {}",
        combined_text(output)
    );
}

/// Create the store database at `db` and wait until it is closed, so a `hya`
/// process given it opens an existing file. A fresh file's switch to WAL
/// fsyncs, which can outlast the 5s open bound (ADR-0036) on a busy disk:
/// serve then fails and exec runs in memory, persisting nothing.
pub fn create_db(db: &Path) -> TestResult {
    use sqlx::{ConnectOptions as _, Connection as _};
    let path = db.to_string_lossy().into_owned();
    // On its own thread, so callers inside a tokio runtime can use it too.
    std::thread::spawn(move || -> Result<(), String> {
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| err.to_string())
        };
        let store = runtime()?.block_on(hya_backend::store::SessionStore::connect(&path));
        // Dropping the runtime ends the store's tasks; their connections then
        // close concurrently. The last close checkpoints under a database lock
        // and removes the WAL, and the next open must not wait on it, so close
        // one more connection on its own until one is last.
        drop(store.map_err(|err| format!("create {path}: {err}"))?);
        runtime()?.block_on(async {
            let wal = PathBuf::from(format!("{path}-wal"));
            let deadline = Instant::now() + Duration::from_secs(60);
            while wal.exists() {
                if Instant::now() >= deadline {
                    return Err(format!("timed out waiting for {path} to close"));
                }
                let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&path)
                    .busy_timeout(Duration::from_secs(60))
                    .connect()
                    .await
                    .map_err(|err| format!("reopen {path}: {err}"))?;
                // Only a connection that has read through the WAL removes it on close.
                sqlx::query("SELECT count(*) FROM sqlite_schema")
                    .fetch_one(&mut conn)
                    .await
                    .map_err(|err| format!("read {path}: {err}"))?;
                conn.close()
                    .await
                    .map_err(|err| format!("close {path}: {err}"))?;
            }
            Ok(())
        })
    })
    .join()
    .map_err(|_| "database creation panicked")??;
    Ok(())
}

/// A database command that falls back to memory (ADR-0036) still exits 0, so
/// fail at the fallback rather than at a later missing read.
pub fn assert_no_memory_fallback(label: &str, output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("running in memory"),
        "{label} fell back to memory:\n{stderr}"
    );
}

pub fn wait_until(what: &str, limit: Duration, mut check: impl FnMut() -> bool) -> TestResult {
    let deadline = Instant::now() + limit;
    while !check() {
        if Instant::now() > deadline {
            return Err(format!("timed out waiting until {what}").into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

pub fn run_bounded(
    cmd: &mut Command,
    limit: Duration,
) -> Result<Output, Box<dyn std::error::Error>> {
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let stdout = child.stdout.take().ok_or("missing stdout")?;
    let stderr = child.stderr.take().ok_or("missing stderr")?;
    let out_t = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = BufReader::new(stdout).read_to_end(&mut buf);
        buf
    });
    let err_t = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = BufReader::new(stderr).read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let out_s = String::from_utf8_lossy(&out_t.join().unwrap_or_default()).into_owned();
            let err_s = String::from_utf8_lossy(&err_t.join().unwrap_or_default()).into_owned();
            return Err(format!(
                "command did not exit within {limit:?}; stdout={out_s:?} stderr={err_s:?}"
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(Output {
        status,
        stdout: out_t.join().unwrap_or_default(),
        stderr: err_t.join().unwrap_or_default(),
    })
}

pub struct ForegroundServer {
    pub child: Child,
    pub url: String,
}

impl ForegroundServer {
    pub fn start(
        mut command: Command,
        ready_prefix: &'static str,
        discovery: Option<&Path>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(url) = line.strip_prefix(ready_prefix) {
                    let _ = tx.send(url.trim().to_string());
                }
            }
        });
        if let Some(stderr) = child.stderr.take() {
            std::thread::spawn(move || for _ in BufReader::new(stderr).lines() {});
        }
        let Ok(url) = rx.recv_timeout(Duration::from_secs(20)) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("process printed no `{ready_prefix}` line").into());
        };
        let server = Self { child, url };
        if let Some(path) = discovery {
            wait_until("discovery file created", Duration::from_secs(10), || {
                path.is_file()
            })?;
        }
        Ok(server)
    }

    pub fn terminate(&mut self) -> Result<ExitStatus, Box<dyn std::error::Error>> {
        let pid = i32::try_from(self.child.id())?;
        terminate_process(pid);
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() > deadline {
                return Err("child did not exit after SIGTERM".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ForegroundServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Daemons(pub Vec<i32>);

impl Drop for Daemons {
    fn drop(&mut self) {
        for pid in &self.0 {
            kill_process(*pid);
        }
    }
}

/// Run tests with global side effects in their own process. The module path
/// includes nested modules imported with #[path]. A custom key keeps existing
/// HYA_TEST_SUBPROC selectors working.
macro_rules! isolate {
    ($test:ident) => {
        $crate::common::isolate!($test, None)
    };
    ($test:ident, $key:expr $(,)?) => {{
        let _ = $test;
        let name = concat!(module_path!(), "::", stringify!($test));
        if $crate::common::ran_in_child(name, $key).await {
            return;
        }
    }};
}
pub(crate) use isolate;

#[allow(clippy::expect_used)]
pub(crate) async fn ran_in_child(qualified: &str, key: Option<&str>) -> bool {
    // libtest omits the integration crate name in its --exact filters.
    let (_, exact_test_name) = qualified.split_once("::").expect("qualified test name");
    let key = key.unwrap_or(exact_test_name);
    let in_subproc = std::env::var_os("HYA_TEST_SUBPROC").as_deref() == Some(OsStr::new(key));
    let in_nextest = std::env::var_os("NEXTEST_RUN_ID").is_some();
    if in_subproc || in_nextest {
        return false;
    }
    let exe = std::env::current_exe().expect("current test binary path");
    let output = tokio::process::Command::new(exe)
        .env("HYA_TEST_SUBPROC", key)
        .args([
            "--exact",
            exact_test_name,
            "--include-ignored",
            "--test-threads=1",
            "--nocapture",
        ])
        .output()
        .await
        .expect("spawn isolated test subprocess");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("running 1 test"),
        "isolated test `{exact_test_name}` failed (status={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status,
    );
    true
}

// Shared by the ACP and hot-reload integration tests.
pub(super) fn serve_mock_llm<R: AsRef<str>>(
    lis: std::net::TcpListener,
    reply: impl Fn(String) -> R + Clone + Send + 'static,
) {
    use std::io::Write as _;

    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = lis.accept() {
            let reply = reply.clone();
            std::thread::spawn(move || {
                let Ok(cloned) = stream.try_clone() else {
                    return;
                };
                let mut reader = BufReader::new(cloned);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() {
                    return;
                }
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body_text = String::new();
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                    body_text = String::from_utf8_lossy(&body).into_owned();
                }

                let reply = reply(body_text);
                let sse = reply.as_ref();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });
}

pub(super) const MOCK_CONFIG: &str = "schema_version = 3\ndefault_model = \"mock/test-model\"\n";

pub(super) fn configure_mock(scratch: &Scratch, mock_url: &str) -> std::io::Result<PathBuf> {
    let cfg_dir = scratch.0.join("config/hya");
    std::fs::create_dir_all(cfg_dir.join("auth"))?;
    std::fs::write(cfg_dir.join("config.toml"), MOCK_CONFIG)?;
    std::fs::write(
        cfg_dir.join("models.toml"),
        format!(
            "schema_version = 1\n\n[providers.mock]\nkind = \"openai\"\nbase_url = \"{mock_url}\"\nmodels = [\"test-model\"]\n"
        ),
    )?;
    std::fs::write(cfg_dir.join("auth/mock.key"), "sk-test\n")?;
    Ok(cfg_dir)
}
