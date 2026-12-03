//! `hya bundle pack` and `verify` of a package or a source directory.

use std::fs;
use std::path::Path;

use anyhow::Context as _;
use hya_app::bundle_registry::NamespaceInstallPolicy;
use hya_bundle::{Bundle, BundleSource, inspect_public_package};
use hya_bundle_prepare::prepare_package;
use hya_runtime_abi::{ABI_VERSION_V2, TARGET_TRIPLE, abi_digest_v2_hex};

use super::install::{action_label, preview_install, report_self_check};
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

/// Check a compiled library against the Native ABI v3 conformance profile.
///
/// # Errors
/// Returns the worker diagnostic on invalid libraries, protocol violations or timeout.
/// The worker entry must run outside a Tokio runtime.
pub fn conformance(library: &Path, worker: bool) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use hya_tool_loader::conformance;
        if worker {
            return conformance::run_worker(library).map_err(anyhow::Error::msg);
        }
        conformance::verify(
            &["bundle", "verify", "--conformance", "--conformance-worker"],
            library,
        )
        .map_err(anyhow::Error::msg)?;
        println!("ABI v3 conformance passed");
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (library, worker);
        anyhow::bail!("Native ABI v3 conformance requires a Unix host")
    }
}

/// Check that `package` (a `.hyabundle` file or bundle source directory) is valid
/// and would install into `scope`, without installing it.
pub(super) async fn verify(
    package: &Path,
    policy: NamespaceInstallPolicy,
    scope: Scope,
    strict: bool,
    protocol_smoke: bool,
    json: bool,
) -> anyhow::Result<()> {
    crate::install_source_preparer();
    if package.is_dir() {
        return verify_directory(package, policy, scope, strict, protocol_smoke, json).await;
    }
    let public = bundle_admin::inspect_installable(package)?;
    let [bundle] = public.prepared.bundles() else {
        anyhow::bail!("public package must contain exactly one bundle");
    };
    verify_native_artifact(bundle)?;
    report_self_check(bundle_admin::run_self_check(&public).await?);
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
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "name": identity.id,
                "version": identity.version,
                "format": "public-v1",
                "kind": bundle.kind().as_str(),
                "source_digest": hex_digest(&public.source_digest),
                "prepared_digest": public.prepared.digest(),
                "scope": scope.as_str(),
                "target": preview.target,
                "action": action_label(&preview.action),
                "removes": preview.displaced,
                "strict": strict.then_some("passed"),
                "protocol_smoke": smoke_status,
            }))?
        );
        return Ok(());
    }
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
    json: bool,
) -> anyhow::Result<()> {
    let source = BundleSource::read_directory(dir)
        .with_context(|| format!("read bundle source directory {}", dir.display()))?;
    let prepared = prepare_package(source.clone())
        .with_context(|| format!("prepare bundle source directory {}", dir.display()))?;
    let [bundle] = prepared.bundles() else {
        anyhow::bail!("bundle source must contain exactly one bundle");
    };
    let archive_a = write_public_package(&source)
        .with_context(|| format!("pack bundle source directory {}", dir.display()))?;
    if hya_tool_loader::is_v3_bundle(bundle) {
        hya_tool_loader::load_bundle_v3(bundle)?;
    }
    report_self_check(bundle_admin::run_check(dir, bundle).await?);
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
    let staged = tempfile::tempdir().context("create temp dir for directory verify preview")?;
    let pkg_path = staged.path().join("verify.hyabundle");
    fs::write(&pkg_path, &archive_a).context("write temp package for preview")?;
    let public = bundle_admin::inspect_package(&pkg_path)?;
    let registry = match scope {
        Scope::User => bundle_admin::existing_registry().await?,
        Scope::Project => None,
    };
    let preview = preview_install(&public, policy, scope, registry.as_ref()).await?;
    let action = action_label(&preview.action);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "name": identity.id,
                "version": identity.version,
                "format": "source",
                "kind": bundle.kind().as_str(),
                "prepared_digest": prepared.digest(),
                "scope": scope.as_str(),
                "target": preview.target,
                "action": action,
                "removes": preview.displaced,
                "strict": strict.then_some("passed"),
                "protocol_smoke": smoke_status,
            }))?
        );
        return Ok(());
    }
    println!("verified {} {}", identity.id, identity.version);
    println!("format=source");
    println!("kind={}", bundle.kind().as_str());
    println!("prepared_digest={}", prepared.digest());
    println!("scope={}", scope.as_str());
    println!("target={}", preview.target);
    println!("action={action}");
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

fn verify_native_artifact(bundle: &Bundle) -> anyhow::Result<()> {
    let Some(artifact) = bundle
        .runtime()
        .and_then(|runtime| runtime.native_artifact.as_ref())
    else {
        return Ok(());
    };
    anyhow::ensure!(
        artifact.target == TARGET_TRIPLE,
        "native artifact target mismatch: package {}, host {TARGET_TRIPLE}",
        artifact.target,
    );
    anyhow::ensure!(
        matches!(
            artifact.abi_version,
            ABI_VERSION_V2 | hya_tool_loader::ABI_VERSION_V3
        ),
        "native artifact ABI version mismatch: package {}, host supports {ABI_VERSION_V2} and 3",
        artifact.abi_version,
    );
    let is_v3 = artifact.abi_version == hya_tool_loader::ABI_VERSION_V3;
    anyhow::ensure!(
        is_v3 == hya_tool_loader::is_v3_bundle(bundle),
        "native artifact ABI version mismatch: package {}, runtime {:?}",
        artifact.abi_version,
        bundle.runtime().and_then(|runtime| runtime.abi_version),
    );
    if is_v3 {
        hya_tool_loader::check_bundle_v3_compatibility(bundle)?;
        return Ok(());
    }
    let digest = abi_digest_v2_hex();
    anyhow::ensure!(
        artifact.abi_digest == digest,
        "native artifact ABI digest mismatch: package {}, host {digest}",
        artifact.abi_digest,
    );
    Ok(())
}

#[cfg(test)]
mod tests;
