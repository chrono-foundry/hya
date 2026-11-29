//! `hya bundle pack` and `verify` of a package or a source directory.

use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context as _;
use hya_app::bundle_registry::NamespaceInstallPolicy;
use hya_bundle::{Bundle, BundleSource, inspect_public_package, prepare_package};

use super::install::{action_label, preview_install, self_check};
use super::smoke::run_protocol_smoke;
use super::strict::verify_strict_bundle;
use super::{Scope, hex_digest};
use crate::admin as bundle_admin;
use crate::write_public_package;

/// Deterministically pack a bundle source directory into a public `.hyabundle` archive.
pub(super) fn pack(source: &Path, output: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        source.is_dir(),
        "bundle pack source must be a directory: {}",
        source.display()
    );
    bundle_admin::validate_package_path(output)?;
    let bundle_source = BundleSource::read_directory(source)
        .with_context(|| format!("read bundle source directory {}", source.display()))?;
    let bytes = write_public_package(&bundle_source)
        .with_context(|| format!("pack bundle source {}", source.display()))?;
    let inspected = inspect_public_package(&bytes).context("verify packed bundle archive")?;
    let [bundle] = inspected.bundles() else {
        anyhow::bail!("packed package must contain exactly one bundle");
    };
    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("create package output directory {}", parent.display()))?;
    let temporary = parent.join(format!(
        ".{}.tmp-{}",
        output
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("bundle.hyabundle"),
        std::process::id()
    ));
    fs::write(&temporary, &bytes)
        .with_context(|| format!("write temporary package {}", temporary.display()))?;
    if let Err(error) = fs::rename(&temporary, output) {
        let _ = fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("activate package output {}", output.display()));
    }
    let identity = bundle.identity();
    println!("packed {} {}", identity.id, identity.version);
    println!("output={}", output.display());
    println!("bytes={}", bytes.len());
    println!("prepared_digest={}", inspected.digest());
    Ok(())
}

/// Check that `package` (a `.hyabundle` file or bundle source directory) is valid
/// and would install into `scope`, without installing it.
pub(super) async fn verify(
    package: &Path,
    policy: NamespaceInstallPolicy,
    scope: Scope,
    strict: bool,
    protocol_smoke: bool,
) -> anyhow::Result<()> {
    if package.is_dir() {
        return verify_directory(package, policy, scope, strict, protocol_smoke).await;
    }
    let public = bundle_admin::inspect_installable(package)?;
    self_check(&public).await?;
    let [bundle] = public.prepared.bundles() else {
        anyhow::bail!("public package must contain exactly one bundle");
    };
    if strict {
        verify_strict_bundle(bundle, None, &public.files)?;
    }
    let smoke_status = if protocol_smoke {
        Some(run_protocol_smoke(&public.prepared, bundle, None, Some(&public.files)).await?)
    } else {
        None
    };
    let registry = match scope {
        Scope::User => bundle_admin::existing_registry().await?,
        Scope::Project => None,
    };
    let preview = preview_install(&public, policy, scope, registry.as_ref()).await?;
    let identity = bundle.identity();
    println!("verified {} {}", identity.id, identity.version);
    println!("format=public-v1");
    println!("kind={}", bundle.kind().as_str());
    println!("source_digest={}", hex_digest(&public.source_digest));
    println!("prepared_digest={}", public.prepared.digest());
    println!("scope={}", scope.as_str());
    println!("target={}", preview.target);
    println!("action={}", action_label(&preview.action));
    for displaced in preview.displaced {
        println!("removes={displaced}");
    }
    if strict {
        println!("strict=passed");
    }
    if let Some(status) = smoke_status {
        println!("protocol_smoke={status}");
    }
    Ok(())
}

async fn verify_directory(
    dir: &Path,
    policy: NamespaceInstallPolicy,
    scope: Scope,
    strict: bool,
    protocol_smoke: bool,
) -> anyhow::Result<()> {
    let source = BundleSource::read_directory(dir)
        .with_context(|| format!("read bundle source directory {}", dir.display()))?;
    let prepared = prepare_package(source.clone())
        .with_context(|| format!("prepare bundle source directory {}", dir.display()))?;
    let [bundle] = prepared.bundles() else {
        anyhow::bail!("bundle source must contain exactly one bundle");
    };
    run_directory_self_check(dir, bundle).await?;

    let archive_a = write_public_package(&source)
        .with_context(|| format!("pack bundle source directory {}", dir.display()))?;
    let round_trip = inspect_public_package(&archive_a)
        .with_context(|| format!("verify packed archive for {}", dir.display()))?;
    anyhow::ensure!(
        round_trip.digest() == prepared.digest(),
        "packed archive prepared digest differs from directory source"
    );
    if strict {
        let archive_b = write_public_package(&source)
            .with_context(|| format!("re-pack bundle source directory {}", dir.display()))?;
        anyhow::ensure!(
            archive_a == archive_b,
            "strict check failed: packing `{}` is not deterministic",
            dir.display()
        );
        verify_strict_bundle(bundle, Some(dir), &[])?;
    }
    let smoke_status = if protocol_smoke {
        Some(run_protocol_smoke(&prepared, bundle, Some(dir), None).await?)
    } else {
        None
    };

    let identity = bundle.identity();
    let is_preset = hya_app::trusted_preset_inventory()
        .context("decode trusted presets")?
        .iter()
        .any(|preset| preset.id == identity.id);

    println!("verified {} {}", identity.id, identity.version);
    println!("format=source");
    println!("kind={}", bundle.kind().as_str());
    println!("prepared_digest={}", prepared.digest());
    println!("scope={}", scope.as_str());
    if is_preset {
        println!("action=builtin-source");
    } else {
        let staged = tempfile::tempdir().context("create temp dir for directory verify preview")?;
        let pkg_path = staged.path().join("verify.hyabundle");
        fs::write(&pkg_path, &archive_a).context("write temp package for preview")?;
        let public = bundle_admin::inspect_package(&pkg_path)?;
        let registry = match scope {
            Scope::User => bundle_admin::existing_registry().await?,
            Scope::Project => None,
        };
        let preview = preview_install(&public, policy, scope, registry.as_ref()).await?;
        println!("target={}", preview.target);
        println!("action={}", action_label(&preview.action));
        for displaced in preview.displaced {
            println!("removes={displaced}");
        }
    }
    if strict {
        println!("strict=passed");
    }
    if let Some(status) = smoke_status {
        println!("protocol_smoke={status}");
    }
    Ok(())
}

async fn run_directory_self_check(dir: &Path, bundle: &Bundle) -> anyhow::Result<()> {
    let Some(check) = bundle.check() else {
        println!("self-check: none declared");
        return Ok(());
    };
    let (program, args) = check
        .command
        .split_first()
        .context("check.command is empty")?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .current_dir(dir)
        .env("HYA_BUNDLE_ID", &bundle.identity().id)
        .env("HYA_BUNDLE_VERSION", &bundle.identity().version)
        .env("HYA_BUNDLE_ROOT", dir)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let shown = check.command.join(" ");
    let output = tokio::time::timeout(Duration::from_secs(check.timeout_secs), command.output())
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "self-check `{shown}` timed out after {} s",
                check.timeout_secs
            )
        })?
        .with_context(|| format!("run self-check `{shown}`"))?;
    if !output.status.success() {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let lines: Vec<&str> = text.lines().collect();
        let tail = lines[lines.len().saturating_sub(40)..].join("\n");
        anyhow::bail!("self-check `{shown}` failed ({})\n{tail}", output.status);
    }
    println!("self-check: passed (`{shown}`)");
    Ok(())
}

#[cfg(test)]
mod tests;
