use std::fs::{self, File};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use serde_json::{Value, json};
use sqlx::{Connection as _, SqliteConnection, sqlite::SqliteConnectOptions};
use tempfile::TempDir;

use super::{Args, Mode};

const LISTEN_PREFIX: &str = "hya server listening on ";
const STDERR_TAIL_BYTES: u64 = 64 * 1024;

pub(super) struct Backend {
    child: Child,
    command: Command,
    root: TempDir,
    pub(super) project: PathBuf,
    pub(super) db: PathBuf,
}

impl Backend {
    pub(super) async fn start(args: &Args, provider: &str) -> anyhow::Result<(Self, String)> {
        let binary = fs::canonicalize(&args.hya_bin).with_context(|| {
            format!(
                "resolve {} (build hya-backend --release first)",
                args.hya_bin.display()
            )
        })?;
        let root = tempfile::Builder::new()
            .prefix("hya-load-driver-")
            .tempdir()?;
        let config = root.path().join("config");
        let data = root.path().join("data");
        let project = root.path().join("project");
        for dir in [&config, &data, &project] {
            fs::create_dir(dir)?;
        }
        if matches!(args.mode, Mode::Default) {
            stage_default(args, &binary, &data, root.path()).await?;
            let profiles = config.join("profiles");
            fs::create_dir(&profiles)?;
            fs::write(
                profiles.join("default.toml"),
                "description = \"Offline performance harness\"\n",
            )?;
        }
        let mut config_toml =
            String::from("schema_version = 3\ndefault_model = \"synthetic/model\"\n");
        if let Some(path) = &args.config_overlay {
            config_toml.push_str(
                &fs::read_to_string(path)
                    .with_context(|| format!("read config overlay {}", path.display()))?,
            );
        }
        fs::write(config.join("config.toml"), config_toml)?;
        fs::write(
            config.join("models.toml"),
            format!(
                "schema_version = 1\n[providers.synthetic]\nkind = \"openai-compatible\"\nbase_url = {provider:?}\napi_key = \"offline\"\n[[providers.synthetic.models]]\nid = \"model\"\nlimit = {{ context = 2000000 }}\n"
            ),
        )?;
        fs::write(
            data.join("auth.json"),
            json!({"synthetic":{"type":"api","token":"offline"}}).to_string(),
        )?;
        fs::write(project.join("fixture.txt"), "synthetic tool result\n")?;
        let db = root.path().join("sessions.db");
        let mut command = isolated(&binary, root.path())?;
        match args.mode {
            Mode::Bare => {
                command.arg("--bare");
            }
            Mode::Default => {
                command.args(["--profile", "default"]);
            }
        }
        if let Some(path) = &args.sigstore_trusted_root {
            command.env("HYA_SIGSTORE_TRUSTED_ROOT", path.canonicalize()?);
        }
        command
            .args(["--yolo", "server", "run", "--bind", "127.0.0.1:0", "--db"])
            .arg(&db)
            .current_dir(&project)
            .env("RUST_LOG", "warn")
            .stdin(Stdio::null())
            .process_group(0);
        let child = spawn(&mut command, root.path())?;
        let mut backend = Self {
            child,
            command,
            root,
            project,
            db,
        };
        let url = backend.wait_ready().await?;
        Ok((backend, url))
    }

    async fn wait_ready(&mut self) -> anyhow::Result<String> {
        let stdout = self.root.path().join("stdout.log");
        let stderr = self.root.path().join("stderr.log");
        eprintln!("load-driver backend pid={}", self.pid());
        loop {
            if let Some(status) = self.child.try_wait()? {
                bail!(
                    "hya startup exited {status}: {}",
                    stderr_tail(File::open(&stderr)?)?
                );
            }
            if let Some(url) = fs::read_to_string(&stdout)?
                .lines()
                .find_map(|line| line.strip_prefix(LISTEN_PREFIX))
            {
                return Ok(url.to_owned());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub(super) fn pid(&self) -> u32 {
        self.child.id()
    }

    pub(super) fn finish(self) -> anyhow::Result<String> {
        // Hold the log open across shutdown and removal of the scratch directory.
        let stderr = File::open(self.root.path().join("stderr.log"))?;
        drop(self);
        stderr_tail(stderr).context("read backend stderr tail")
    }

    pub(super) async fn stop_for_snapshot(&self) -> anyhow::Result<()> {
        self.signal_group(libc::SIGSTOP)?;
        let pid = self.pid() as libc::pid_t;
        tokio::task::spawn_blocking(move || {
            let mut status = 0;
            // SAFETY: this observes the stop of our direct child without reaping it.
            let result = unsafe { libc::waitpid(pid, &raw mut status, libc::WUNTRACED) };
            if result < 0 {
                return Err(std::io::Error::last_os_error()).context("wait for backend stop");
            }
            anyhow::ensure!(
                libc::WIFSTOPPED(status),
                "backend exited before the snapshot"
            );
            Ok(())
        })
        .await?
    }

    pub(super) async fn restart_after_kill(&mut self) -> anyhow::Result<String> {
        self.signal_group(libc::SIGKILL)?;
        self.child.wait().context("reap killed backend")?;
        self.child = spawn(&mut self.command, self.root.path())?;
        self.wait_ready().await
    }

    fn signal_group(&self, signal: libc::c_int) -> anyhow::Result<()> {
        // SAFETY: the process group belongs to the child established by process_group(0).
        if unsafe { libc::kill(-(self.pid() as i32), signal) } != 0 {
            return Err(std::io::Error::last_os_error()).context("signal backend group");
        }
        Ok(())
    }
}

fn stderr_tail(mut stderr: File) -> std::io::Result<String> {
    let start = stderr.metadata()?.len().saturating_sub(STDERR_TAIL_BYTES);
    stderr.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    stderr.take(STDERR_TAIL_BYTES).read_to_end(&mut tail)?;
    Ok(String::from_utf8_lossy(&tail).into_owned())
}

fn spawn(command: &mut Command, root: &Path) -> anyhow::Result<Child> {
    command
        .stdout(File::create(root.join("stdout.log"))?)
        .stderr(File::create(root.join("stderr.log"))?)
        .spawn()
        .context("spawn hya server run")
}

impl Drop for Backend {
    fn drop(&mut self) {
        let group = -(self.child.id() as i32);
        // SAFETY: signals target the dedicated group established by process_group(0).
        unsafe { libc::kill(group, libc::SIGTERM) };
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < deadline {
            if !matches!(self.child.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // SAFETY: any remaining descendants are still in the dedicated group.
        unsafe { libc::kill(group, libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

/// `hya` with only the environment of the scratch home `root`.
fn isolated(binary: &Path, root: &Path) -> anyhow::Result<Command> {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .env("HOME", root)
        .env(
            "PATH",
            std::env::var_os("PATH").context("PATH is unavailable")?,
        )
        .env("HYA_HOME", root)
        .env("HYA_DISABLE_LOCAL_DISCOVERY", "1")
        .env("HYA_DISABLE_MODELS_FETCH", "1")
        .env("HYA_REGISTRY_URL", "http://127.0.0.1:0");
    Ok(command)
}

/// [`isolated`] `hya` whose stdout stays out of the load report.
fn quiet(binary: &Path, root: &Path) -> anyhow::Result<Command> {
    let mut command = isolated(binary, root)?;
    command.stdout(Stdio::null());
    Ok(command)
}

async fn stage_default(args: &Args, binary: &Path, data: &Path, root: &Path) -> anyhow::Result<()> {
    if let Some(installed) = &args.data_dir {
        let registry_dir = data.join("bundles");
        fs::create_dir(&registry_dir)?;
        let source = installed.join("bundles/registry.sqlite3");
        let mut conn = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&source)
                .read_only(true),
        )
        .await
        .with_context(|| format!("open installed bundle registry {}", source.display()))?;
        sqlx::query("VACUUM INTO ?")
            .bind(
                registry_dir
                    .join("registry.sqlite3")
                    .to_str()
                    .context("registry path is not UTF-8")?,
            )
            .execute(&mut conn)
            .await?;
        return Ok(());
    }
    let fallback =
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Projects/hya-bundles"));
    let checkout = args
        .bundles_dir
        .as_ref()
        .or(fallback.as_ref())
        .context("supply --bundles-dir or --data-dir when HOME is unset")?;
    let source = checkout.join("bundles/builtin");
    let mut dirs = fs::read_dir(&source)
        .with_context(|| {
            format!(
                "read {}; supply --bundles-dir or --data-dir",
                source.display()
            )
        })?
        .collect::<Result<Vec<_>, _>>()?;
    dirs.sort_by_key(std::fs::DirEntry::file_name);
    for dir in dirs {
        let path = dir.path();
        let manifest = path.join("bundle.yaml");
        if !manifest.is_file() {
            continue;
        }
        let bundle: Value = serde_norway::from_slice(&fs::read(manifest)?)?;
        let archive = root.join("bundle.hyabundle");
        let runtime = &bundle["runtime"];
        if runtime["kind"] == "native" {
            let crate_dir = runtime["crate_dir"]
                .as_str()
                .context("native bundle has no crate_dir")?;
            let cargo: toml::Value = toml::from_str(&fs::read_to_string(
                path.join(crate_dir).join("Cargo.toml"),
            )?)?;
            let name = cargo
                .get("lib")
                .and_then(|lib| lib.get("name"))
                .or_else(|| cargo.get("package").and_then(|package| package.get("name")))
                .and_then(toml::Value::as_str)
                .context("native bundle library name is missing")?;
            let library = checkout
                .join("target/release")
                .join(format!("lib{}.so", name.replace('-', "_")));
            crate::package_bundle::package_native_library(
                quiet(binary, root)?,
                &path,
                &library,
                &archive,
            )
        } else {
            crate::package_bundle::pack(quiet(binary, root)?, &path, &archive)
        }
        .with_context(|| format!("package {}", path.display()))?;
        let status = quiet(binary, root)?
            .args(["bundle", "install", "--yes"])
            .arg(&archive)
            .status()?;
        ensure!(
            status.success(),
            "install {}: hya bundle install exited {status}",
            path.display()
        );
        fs::remove_file(archive)?;
    }
    Ok(())
}
