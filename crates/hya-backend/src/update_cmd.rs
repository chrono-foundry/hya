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
use serde::Deserialize;
use std::path::Path;

pub(crate) async fn run(args: &ReleaseInstallArgs, db: &str) -> anyhow::Result<()> {
    let ReleaseStage::Staged(staged) = stage_release_install(args).map_err(anyhow::Error::msg)?
    else {
        return Ok(());
    };
    let info = read_abi(&staged.staged_executable()).await?;
    let registry = if info.abi_digest == hya_runtime_abi::abi_digest_v2_hex() {
        None
    } else {
        admin::existing_registry().await?
    };
    let replacements = if let Some(registry) = &registry {
        prepare_native(
            args,
            info,
            registry,
            registry.snapshot_with_catalogs().await?,
        )
        .await?
    } else {
        None
    };

    let running = crate::daemon::running(db).await;
    let activated = staged.activate().map_err(anyhow::Error::msg)?;
    let rollback = if let Some(replacements) = replacements {
        match replacements.commit().await {
            Ok(rollback) => Some(rollback),
            Err(error) => {
                let error = anyhow::Error::new(error).context("commit native ABI replacements");
                return match activated.rollback() {
                    Ok(()) => Err(error.context("restored previous hya release")),
                    Err(rollback) => {
                        Err(error.context(format!("restore previous hya release: {rollback}")))
                    }
                };
            }
        }
    } else {
        None
    };
    if let Some(old) = running
        && let Err(error) = restart(&activated.executable(), db).await
    {
        let executable = activated.executable();
        let mut failures = Vec::new();
        if let (Some(registry), Some(rollback)) = (&registry, rollback)
            && let Err(error) = rollback.restore(registry).await
        {
            failures.push(format!("restore bundle registry: {error:#}"));
        }
        if let Err(error) = activated.rollback() {
            failures.push(format!("restore release prefix: {error}"));
        }
        if failures.is_empty() {
            if crate::daemon::running(db)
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
        return Err(error.context(failures.join("; ")));
    }
    activated.commit().map_err(anyhow::Error::msg)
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

#[derive(Deserialize)]
struct AbiInfo {
    target: String,
    abi_version: u32,
    abi_digest: String,
    hya_version: String,
    rustc: String,
}

async fn read_abi(executable: &Path) -> anyhow::Result<AbiInfo> {
    let output = tokio::process::Command::new(executable)
        .args(["abi", "info", "--json"])
        .output()
        .await
        .context("read ABI of the staged backend")?;
    anyhow::ensure!(
        output.status.success(),
        "staged backend could not report its ABI ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).context("decode ABI metadata from the staged backend")
}

async fn prepare_native(
    args: &ReleaseInstallArgs,
    info: AbiInfo,
    registry: &BundleRegistry,
    snapshot: LoadedBundleRegistrySnapshot,
) -> anyhow::Result<Option<StagedNativeAbi>> {
    let native: Vec<_> = snapshot
        .bundles
        .iter()
        .filter(|loaded| {
            loaded.prepared.bundles()[0]
                .runtime()
                .is_some_and(|runtime| runtime.kind == PreparedRuntimeKind::Native)
        })
        .collect();
    if native.is_empty() && snapshot.unreadable.is_empty() {
        return Ok(None);
    }
    let target = ArtifactTarget {
        target: info.target,
        abi_version: info.abi_version,
        allow_v3: false,
        abi_digest: info.abi_digest,
        hya_version: info
            .hya_version
            .parse()
            .context("parse installed hya version")?,
    };
    let options = BuildOptions {
        target: &target,
        rustc: &info.rustc,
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
