//! Release installation followed by the daemon lifecycle action it requires.
use anyhow::Context as _;
use hya_app::bundle_registry::{BundleRegistry, LoadedBundleRegistrySnapshot};
use hya_bundle::PreparedRuntimeKind;
use hya_bundle_tooling::{
    admin,
    registry::{
        ArtifactTarget, RegistryConfig, source_build::BuildOptions, stage_native_replacement,
    },
};
use hya_updater::release_install::{
    InstalledChanges, ReleaseInstallArgs, run_release_install_with_rollback,
};
use serde::Deserialize;

pub(crate) async fn run(args: &ReleaseInstallArgs, db: &str) -> anyhow::Result<()> {
    let running = crate::daemon::running(db).await;
    let registry = admin::existing_registry().await?;
    let snapshot = match &registry {
        Some(registry) => Some(registry.snapshot_with_catalogs().await?),
        None => None,
    };
    let staged = run_release_install_with_rollback(args).map_err(anyhow::Error::msg)?;
    if let (Some(registry), Some(snapshot)) = (&registry, snapshot)
        && let Err(error) = sync_native(args, &staged.changes, registry, snapshot).await
    {
        return match staged.rollback() {
            Ok(()) => Err(error.context("restored previous hya release")),
            Err(rollback) => Err(error.context(format!(
                "could not restore previous hya release: {rollback}"
            ))),
        };
    }
    let changes = staged.commit().map_err(anyhow::Error::msg)?;
    let Some(found) = running else {
        return Ok(());
    };
    if changes.binary_changed {
        // Run the installed binary: current_exe still refers to the old image.
        let status = tokio::process::Command::new(&changes.executable)
            .args(["--db", db, "serve", "restart"])
            .status()
            .await
            .context("restart the daemon with the installed backend")?;
        anyhow::ensure!(
            status.success(),
            "installed backend could not restart the daemon ({status})"
        );
    } else if changes.bundles_changed {
        reqwest::Client::new()
            .post(format!("{}/v2/bundles:refresh", found.url))
            .json(&serde_json::json!({ "directory": std::env::current_dir()
                .context("read the current directory")?.to_string_lossy() }))
            .send()
            .await
            .context("ask the daemon to refresh installed bundles")?
            .error_for_status()
            .context("daemon rejected the bundle refresh")?;
    }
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

async fn sync_native(
    args: &ReleaseInstallArgs,
    changes: &InstalledChanges,
    registry: &BundleRegistry,
    snapshot: LoadedBundleRegistrySnapshot,
) -> anyhow::Result<()> {
    let native: Vec<_> = snapshot
        .bundles
        .iter()
        .filter(|loaded| {
            loaded.prepared.bundles()[0]
                .runtime()
                .is_some_and(|runtime| runtime.kind == PreparedRuntimeKind::Native)
        })
        .collect();
    if !changes.binary_changed || (native.is_empty() && snapshot.unreadable.is_empty()) {
        return Ok(());
    }
    let output = tokio::process::Command::new(&changes.executable)
        .args(["abi", "info", "--json"])
        .output()
        .await
        .context("read ABI of the installed backend")?;
    anyhow::ensure!(
        output.status.success(),
        "installed backend could not report its ABI ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let info: AbiInfo = serde_json::from_slice(&output.stdout)
        .context("decode ABI metadata from the installed backend")?;
    if info.abi_digest == hya_runtime_abi::abi_digest_v2_hex() {
        return Ok(());
    }
    let target = ArtifactTarget {
        target: info.target,
        abi_version: info.abi_version,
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
        auto_toolchain: false,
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
    registry
        .replace_native_for_abi(
            snapshot.generation,
            &admin::reserved_agent_ids(),
            replacements,
        )
        .await
        .context("commit native ABI replacements")?;
    Ok(())
}
