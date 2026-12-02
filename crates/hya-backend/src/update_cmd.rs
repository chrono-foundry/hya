//! Release preflight, activation and daemon handover.
use anyhow::Context as _;
use hya_app::bundle_registry::{BundleRegistry, LoadedBundleRegistrySnapshot, StagedNativeAbi};
use hya_bundle::PreparedRuntimeKind;
use hya_bundle_tooling::{
    admin,
    registry::{
        ArtifactTarget, RegistryConfig, source_build::BuildOptions, stage_native_replacement,
    },
};
use hya_updater::release_install::{ReleaseInstallArgs, ReleaseStage, stage_release_install};
use std::path::Path;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};

pub(crate) async fn run(args: &ReleaseInstallArgs, db: &str) -> anyhow::Result<()> {
    let ReleaseStage::Staged(staged) = stage_release_install(args).map_err(anyhow::Error::msg)?
    else {
        return Ok(());
    };
    let mut handover = Handover::start(&staged.staged_executable(), args).await?;
    let running = crate::daemon::running(db).await;
    let activated = match staged.activate() {
        Ok(activated) => activated,
        Err(error) => {
            handover.finish(false).await?;
            return Err(anyhow::Error::msg(error));
        }
    };
    if let Err(error) = handover.commit().await {
        let _ = handover.finish(false).await;
        return match activated.rollback() {
            Ok(()) => Err(error.context("restored previous hya release")),
            Err(rollback) => {
                Err(error.context(format!("restore previous hya release: {rollback}")))
            }
        };
    }
    let restart_result = if running.is_some() {
        restart(&activated.executable(), db).await
    } else {
        Ok(())
    };
    let registry_result = handover.finish(restart_result.is_ok()).await;
    let (error, mut failures) = match (restart_result, registry_result) {
        (Ok(()), Ok(())) => return activated.commit().map_err(anyhow::Error::msg),
        (Err(error), Ok(())) => (error, Vec::new()),
        (Err(error), Err(rollback)) => (
            error,
            vec![format!("restore bundle registry: {rollback:#}")],
        ),
        (Ok(()), Err(error)) => (
            error.context("finalize bundle registry handover"),
            Vec::new(),
        ),
    };
    let executable = activated.executable();
    if let Err(error) = activated.rollback() {
        failures.push(format!("restore release prefix: {error}"));
    }
    if failures.is_empty() {
        if let Some(old) = running
            && crate::daemon::running(db)
                .await
                .is_none_or(|found| found.pid != old.pid)
        {
            let executable = if executable.is_file() {
                executable
            } else {
                std::env::current_exe().context("locate previous hya executable")?
            };
            if let Err(error) = restart(&executable, db).await {
                return Err(error.context("restored previous release and bundle registry, but could not restart the previous daemon"));
            }
        }
        return Err(error.context("restored previous hya release and bundle registry"));
    }
    Err(error.context(failures.join("; ")))
}

async fn restart(executable: &Path, db: &str) -> anyhow::Result<()> {
    let status = tokio::process::Command::new(executable)
        .args(["--db", db, "server", "restart"])
        .status()
        .await
        .with_context(|| format!("restart daemon with {}", executable.display()))?;
    anyhow::ensure!(
        status.success(),
        "backend could not restart the daemon ({status})"
    );
    Ok(())
}

const PROCEED: u8 = 1;

struct Handover {
    socket: UnixStream,
    child: Child,
}

impl Handover {
    async fn start(executable: &Path, args: &ReleaseInstallArgs) -> anyhow::Result<Self> {
        let socket_dir = tempfile::tempdir()?;
        let path = socket_dir.path().join("update.sock");
        let listener = UnixListener::bind(&path)?;
        let mut command = Command::new(executable);
        command.arg("update-preflight").arg(&path);
        if let Some(registry) = &args.registry {
            command.arg("--registry").arg(registry);
        }
        for (enabled, flag) in [
            (args.from_source, "--from-source"),
            (args.auto_toolchain, "--auto-toolchain"),
            (args.yes, "--yes"),
        ] {
            if enabled {
                command.arg(flag);
            }
        }
        let mut child = command.spawn().context("start staged hya preflight")?;
        let (socket, _) = tokio::select! {
            result = listener.accept() => result?,
            status = child.wait() => anyhow::bail!("staged hya could not start update preflight ({})", status?),
        };
        let mut handover = Self { socket, child };
        if let Err(error) = handover.receive("preflight").await {
            let _ = handover.finish(false).await;
            return Err(error);
        }
        Ok(handover)
    }

    async fn receive(&mut self, phase: &str) -> anyhow::Result<()> {
        let value = self
            .socket
            .read_u8()
            .await
            .with_context(|| format!("staged hya failed during {phase}"))?;
        anyhow::ensure!(
            value == PROCEED,
            "invalid reply from staged hya during {phase}"
        );
        Ok(())
    }

    async fn commit(&mut self) -> anyhow::Result<()> {
        self.socket.write_u8(PROCEED).await?;
        self.receive("bundle registry commit").await
    }

    async fn finish(mut self, keep: bool) -> anyhow::Result<()> {
        let sent = if keep {
            self.socket.write_u8(PROCEED).await
        } else {
            Ok(())
        };
        drop(self.socket);
        let status = self.child.wait().await?;
        sent.context("finalize staged hya preflight")?;
        anyhow::ensure!(
            status.success(),
            "staged hya update preflight exited with {status}"
        );
        Ok(())
    }
}

pub(crate) async fn preflight(socket: &Path, args: &ReleaseInstallArgs) -> anyhow::Result<()> {
    let mut socket = UnixStream::connect(socket).await?;
    let registry = admin::existing_registry().await?;
    let replacements = if let Some(registry) = &registry {
        prepare_native(args, registry, registry.snapshot_with_catalogs().await?).await?
    } else {
        None
    };

    socket.write_u8(PROCEED).await?;
    if socket.read_u8().await.ok() != Some(PROCEED) {
        return Ok(());
    }
    let rollback = match replacements {
        Some(replacements) => Some(replacements.commit().await?),
        None => None,
    };
    let keep =
        socket.write_u8(PROCEED).await.is_ok() && socket.read_u8().await.ok() == Some(PROCEED);
    if !keep && let (Some(registry), Some(rollback)) = (registry, rollback) {
        rollback.restore(&registry).await?;
    }
    Ok(())
}

async fn prepare_native(
    args: &ReleaseInstallArgs,
    registry: &BundleRegistry,
    snapshot: LoadedBundleRegistrySnapshot,
) -> anyhow::Result<Option<StagedNativeAbi>> {
    let target = ArtifactTarget::current()?;
    let native: Vec<_> = snapshot
        .bundles
        .iter()
        .filter(|loaded| {
            let bundle = &loaded.prepared.bundles()[0];
            bundle.runtime().is_some_and(|runtime| {
                runtime.kind == PreparedRuntimeKind::Native
                    && runtime.native_artifact.as_ref().is_none_or(|artifact| {
                        artifact.target != target.target
                            || if hya_tool_loader::is_v3_bundle(bundle) {
                                artifact.abi_version != hya_tool_loader::ABI_VERSION_V3
                                    || hya_tool_loader::check_bundle_v3_compatibility(bundle)
                                        .is_err()
                            } else {
                                artifact.abi_version != target.abi_version
                                    || artifact.abi_digest != target.abi_digest
                            }
                    })
            })
        })
        .collect();
    if native.is_empty() && snapshot.unreadable.is_empty() {
        return Ok(None);
    }
    let options = BuildOptions {
        target: &target,
        rustc: hya_runtime_abi::RUSTC_VERSION,
        yes: args.yes,
        auto_toolchain: args.auto_toolchain,
        abi_sdk_override: None,
    };
    let clients = RegistryConfig::load()?.clients(args.registry.as_deref())?;
    let staging = tempfile::tempdir()?;
    let mut replacements = Vec::new();
    let mut incompatible: Vec<_> = snapshot
        .unreadable
        .iter()
        .map(|entry| {
            format!(
                "{}: installed archive is unreadable; reinstall or remove this bundle",
                entry.bundle_id
            )
        })
        .collect();
    for (index, loaded) in native.into_iter().enumerate() {
        let path = staging.path().join(format!("{index}.hyabundle"));
        match stage_native_replacement(&clients, &loaded.record, &options, args.from_source, &path)
            .await
        {
            Ok(candidate) => replacements.push(candidate),
            Err(error) => incompatible.push(format!("{}: {error:#}", loaded.record.bundle_id)),
        }
    }
    anyhow::ensure!(
        incompatible.is_empty(),
        "native bundles incompatible with ABI {} on {}:\n{}\nSelect a registry with compatible artifacts, retry with --from-source for available recipes, or remove the incompatible bundles.",
        target.abi_digest,
        target.target,
        incompatible.join("\n")
    );
    let staged = registry
        .stage_native_for_abi(
            snapshot.generation,
            &admin::reserved_agent_ids(),
            replacements,
        )
        .await
        .context("stage native ABI replacements")?;
    Ok(Some(staged))
}
