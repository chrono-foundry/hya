//! Package validation, inspection, and the declared self-check.

use std::fs;
use std::path::Path;

use hya_app::bundle_registry::BundleInstallCandidate;
use hya_bundle::{Bundle, BundleCatalog};
use hya_server::{BUNDLE_IMMUTABLE, BundleControlError};

use super::{failure, invalid};
use crate::{PublicPackageInspection, cleanup_orphaned_staging, stage_package};

/// Lines kept from a failed self-check's output.
const CHECK_TAIL_LINES: usize = 40;

/// Require the exact lowercase `.hyabundle` suffix.
///
/// # Errors
/// The file name lacks it.
pub fn validate_package_path(package: &Path) -> Result<(), BundleControlError> {
    let ok = package
        .file_name()
        .and_then(|filename| filename.to_str())
        .is_some_and(|filename| filename.ends_with(".hyabundle"));
    if ok {
        Ok(())
    } else {
        Err(invalid(format!(
            "{}: a bundle package needs the exact lowercase .hyabundle suffix",
            package.display()
        )))
    }
}

/// Stage and inspect a package (public or private) without installing it.
///
/// # Errors
/// The package cannot be read, staged, or decoded.
pub fn inspect_package(package: &Path) -> Result<PublicPackageInspection, BundleControlError> {
    let registry_path = hya_app::bundle_registry_path();
    let staging_root = registry_path
        .parent()
        .ok_or_else(|| failure("bundle registry path has no parent"))?
        .join("staging");
    cleanup_orphaned_staging(&staging_root)
        .map_err(|error| failure(format!("clean bundle staging directory: {error}")))?;
    stage_package(package, &staging_root)
        .map_err(|error| {
            invalid(format!(
                "stage bundle package {}: {error}",
                package.display()
            ))
        })?
        .inspect()
        .map_err(|error| {
            invalid(format!(
                "inspect bundle package {}: {error}",
                package.display()
            ))
        })
}

/// Inspect a package for install: a public package with exactly one bundle
/// that neither overrides an immutable trusted preset nor breaks the
/// first-party catalog.
///
/// # Errors
/// Any of those checks fails.
pub fn inspect_installable(package: &Path) -> Result<PublicPackageInspection, BundleControlError> {
    validate_package_path(package)?;
    let public = inspect_package(package)?;
    let [incoming] = public.prepared.bundles() else {
        return Err(invalid("a public package must contain exactly one bundle"));
    };
    let presets = hya_app::trusted_preset_inventory().map_err(failure)?;
    if let Some(preset) = presets
        .iter()
        .find(|preset| preset.id == incoming.identity().id)
    {
        return Err(BundleControlError::new(
            BUNDLE_IMMUTABLE,
            format!(
                "immutable trusted preset `{}` cannot be installed or overridden",
                preset.id
            ),
        ));
    }
    let mut first_party = hya_app::first_party_catalogs().map_err(failure)?;
    first_party.retain(|catalog| {
        catalog.bundles().first().is_none_or(|bundle| {
            bundle.identity().id != incoming.identity().id
                && bundle.namespace() != incoming.namespace()
        })
    });
    let mut catalogs = first_party.iter().collect::<Vec<_>>();
    catalogs.push(&public.prepared);
    BundleCatalog::from_verified_catalogs(&catalogs).map_err(|error| {
        invalid(format!(
            "validate package against the immutable first-party catalog: {error}"
        ))
    })?;
    Ok(public)
}

/// What a package's declared self-check did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SelfCheck {
    /// The manifest declares none.
    None,
    /// The command (as shown) exited successfully.
    Passed(String),
}

/// Run the package's declared self-check ([`run_check`]) in a private copy of
/// its source files, before anything is installed.
///
/// # Errors
/// The package holds more than one bundle, or the check fails, times out, or
/// cannot run.
pub async fn run_self_check(
    public: &PublicPackageInspection,
) -> Result<SelfCheck, BundleControlError> {
    let [bundle] = public.prepared.bundles() else {
        return Err(invalid("a public package must contain exactly one bundle"));
    };
    if bundle.check().is_none() {
        return Ok(SelfCheck::None);
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let root =
        std::env::temp_dir().join(format!("hya-bundle-check-{}-{nonce:x}", std::process::id()));
    let write = |path: &Path, bytes: &[u8]| -> Result<(), BundleControlError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| failure(format!("create {}: {error}", parent.display())))?;
        }
        fs::write(path, bytes)
            .map_err(|error| failure(format!("write {}: {error}", path.display())))
    };
    let result = async {
        for file in &public.files {
            write(&root.join(file.path()), file.bytes())?;
        }
        run_check(&root, bundle).await
    }
    .await;
    let _ = fs::remove_dir_all(&root);
    result
}

/// Run `bundle`'s declared self-check (`check.command`) in `root`, which holds
/// its source files: cwd = `root`, env `HYA_BUNDLE_ID`, `HYA_BUNDLE_VERSION`,
/// `HYA_BUNDLE_ROOT`, stdin closed, killed at `check.timeout_secs`.
///
/// # Errors
/// The check fails, times out, or cannot run.
pub async fn run_check(root: &Path, bundle: &Bundle) -> Result<SelfCheck, BundleControlError> {
    let Some(check) = bundle.check() else {
        return Ok(SelfCheck::None);
    };
    let (program, args) = check
        .command
        .split_first()
        .ok_or_else(|| invalid("check.command is empty"))?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .current_dir(root)
        .env("HYA_BUNDLE_ID", &bundle.identity().id)
        .env("HYA_BUNDLE_VERSION", &bundle.identity().version)
        .env("HYA_BUNDLE_ROOT", root)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let shown = check.command.join(" ");
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(check.timeout_secs),
        command.output(),
    )
    .await
    .map_err(|_| {
        invalid(format!(
            "self-check `{shown}` timed out after {} s; nothing was installed",
            check.timeout_secs
        ))
    })?
    .map_err(|error| invalid(format!("run self-check `{shown}`: {error}")))?;
    if !output.status.success() {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let lines: Vec<&str> = text.lines().collect();
        let tail = lines[lines.len().saturating_sub(CHECK_TAIL_LINES)..].join("\n");
        return Err(invalid(format!(
            "self-check `{shown}` failed ({}); nothing was installed\n{tail}",
            output.status
        )));
    }
    Ok(SelfCheck::Passed(shown))
}

/// Built-in agent ids an installed bundle must not claim: the compiled-in
/// `hya-bare`. Other agent id clashes fail at catalog composition.
#[must_use]
pub fn reserved_agent_ids() -> Vec<&'static str> {
    vec![hya_engine::BARE_AGENT_ID]
}

/// The registry candidate of an inspected package.
#[must_use]
pub fn install_candidate(public: &PublicPackageInspection) -> BundleInstallCandidate {
    BundleInstallCandidate {
        source_digest: public.source_digest,
        prepared_digest: public.prepared.digest().to_owned(),
        prepared_bytes: public.prepared.bytes().to_vec(),
        installed_at: hya_proto::now_millis(),
    }
}
