//! Package validation, inspection, and the declared self-check.

use std::collections::VecDeque;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hya_app::bundle_registry::{BundleInstallCandidate, BundleInstallProvenance};
use hya_bundle::{Bundle, BundleCatalog};
use hya_server::{BUNDLE_IMMUTABLE, BundleControlError};
use tokio::io::{AsyncRead, AsyncReadExt as _};

use super::{failure, invalid};
use crate::{PublicPackageInspection, cleanup_orphaned_staging, stage_package};

/// Lines kept from a failed self-check's output.
const CHECK_TAIL_LINES: usize = 40;
/// Maximum bytes retained per stream (stdout/stderr) during self-check collection.
const CHECK_MAX_CAPTURE_BYTES: usize = 64 * 1024;

static NEXT_CHECK_DIR: AtomicU64 = AtomicU64::new(0);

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
    crate::install_source_preparer();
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

/// Create an exclusive `0o700` temporary root for materializing a package's
/// self-check tree.
fn create_private_check_dir() -> Result<PathBuf, BundleControlError> {
    let base = std::env::temp_dir();
    loop {
        let seq = NEXT_CHECK_DIR.fetch_add(1, Ordering::Relaxed);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let root = base.join(format!(
            "hya-bundle-check-{}-{nonce:x}-{seq}",
            std::process::id()
        ));
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(&root) {
            Ok(()) => {
                #[cfg(unix)]
                if let Err(error) = fs::set_permissions(&root, fs::Permissions::from_mode(0o700)) {
                    let _ = fs::remove_dir(&root);
                    return Err(failure(format!(
                        "set permissions on {}: {error}",
                        root.display()
                    )));
                }
                return Ok(root);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(failure(format!("create {}: {error}", root.display())));
            }
        }
    }
}

fn create_private_dir_all(dir: &Path) -> Result<(), BundleControlError> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder
        .create(dir)
        .map_err(|error| failure(format!("create {}: {error}", dir.display())))
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), BundleControlError> {
    if let Some(parent) = path.parent() {
        create_private_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(path)
        .map_err(|error| failure(format!("write {}: {error}", path.display())))?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|error| failure(format!("set permissions on {}: {error}", path.display())))?;
    file.write_all(bytes)
        .map_err(|error| failure(format!("write {}: {error}", path.display())))
}

/// Drain `reader` while retaining at most the last `cap` bytes in memory so a
/// chatty self-check can neither exhaust RAM nor deadlock on a full pipe.
async fn read_bounded_tail(
    mut reader: impl AsyncRead + Unpin,
    cap: usize,
) -> std::io::Result<Vec<u8>> {
    let mut ring: VecDeque<u8> = VecDeque::with_capacity(cap.min(8 * 1024));
    let mut buf = [0_u8; 8 * 1024];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        if cap == 0 {
            continue;
        }
        if chunk.len() >= cap {
            ring.clear();
            ring.extend(&chunk[chunk.len() - cap..]);
        } else {
            let overflow = (ring.len() + chunk.len()).saturating_sub(cap);
            if overflow > 0 {
                ring.drain(..overflow);
            }
            ring.extend(chunk);
        }
    }
    Ok(ring.into_iter().collect())
}

/// Run the package's declared self-check ([`run_check`]) in a private `0700`
/// copy of its source files, before anything is installed.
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
    let root = create_private_check_dir()?;
    let result = async {
        for file in &public.files {
            write_private_file(&root.join(file.path()), file.bytes())?;
        }
        run_check(&root, bundle).await
    }
    .await;
    let _ = fs::remove_dir_all(&root);
    result
}

/// Run `bundle`'s declared self-check (`check.command`) in `root`, which holds
/// its source files: cwd = `root`, env `HYA_BUNDLE_ID`, `HYA_BUNDLE_VERSION`,
/// `HYA_BUNDLE_ROOT`, stdin closed, bounded stdout/stderr capture, killed at
/// `check.timeout_secs`.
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
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let shown = check.command.join(" ");
    let mut child = command
        .spawn()
        .map_err(|error| invalid(format!("run self-check `{shown}`: {error}")))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let run = async {
        let out_fut = async move {
            match stdout {
                Some(pipe) => read_bounded_tail(pipe, CHECK_MAX_CAPTURE_BYTES).await,
                None => Ok(Vec::new()),
            }
        };
        let err_fut = async move {
            match stderr {
                Some(pipe) => read_bounded_tail(pipe, CHECK_MAX_CAPTURE_BYTES).await,
                None => Ok(Vec::new()),
            }
        };
        let (status_res, out_res, err_res) = tokio::join!(child.wait(), out_fut, err_fut);
        let status = status_res?;
        let stdout_bytes = out_res?;
        let stderr_bytes = err_res?;
        Ok::<_, std::io::Error>((status, stdout_bytes, stderr_bytes))
    };
    let (status, stdout_bytes, stderr_bytes) =
        tokio::time::timeout(std::time::Duration::from_secs(check.timeout_secs), run)
            .await
            .map_err(|_| {
                invalid(format!(
                    "self-check `{shown}` timed out after {} s; nothing was installed",
                    check.timeout_secs
                ))
            })?
            .map_err(|error| invalid(format!("run self-check `{shown}`: {error}")))?;
    if !status.success() {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&stdout_bytes),
            String::from_utf8_lossy(&stderr_bytes)
        );
        let lines: Vec<&str> = text.lines().collect();
        let tail = lines[lines.len().saturating_sub(CHECK_TAIL_LINES)..].join("\n");
        return Err(invalid(format!(
            "self-check `{shown}` failed ({status}); nothing was installed\n{tail}",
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

/// Verify a detached Sigstore proof against the exact archive that was inspected.
pub fn verify_install_provenance(
    package: &Path,
    sidecar: &Path,
    public: &PublicPackageInspection,
) -> anyhow::Result<BundleInstallProvenance> {
    use anyhow::Context as _;
    use std::io::Read as _;

    // The original path may have changed since staging. The staged digest
    // binds this bounded read to the bytes that passed package inspection.
    let mut archive = Vec::new();
    std::fs::File::open(package)
        .with_context(|| format!("open signed archive {}", package.display()))?
        .take(hya_bundle::PUBLIC_PACKAGE_MAX_BYTES as u64 + 1)
        .read_to_end(&mut archive)
        .with_context(|| format!("read signed archive {}", package.display()))?;
    let signature = std::fs::read_to_string(sidecar)
        .with_context(|| format!("read Sigstore bundle {}", sidecar.display()))?;
    let proof = BundleInstallProvenance::verify(archive, signature)
        .with_context(|| format!("verify Sigstore bundle {}", sidecar.display()))?;
    anyhow::ensure!(
        proof.archive_sha256() == public.source_digest,
        "signed archive changed after inspection"
    );
    Ok(proof)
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

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[tokio::test]
    async fn bounded_tail_retains_exact_tail_without_unbounded_buffering() {
        let mut payload = vec![b'A'; CHECK_MAX_CAPTURE_BYTES * 3];
        payload.extend_from_slice(b"FINAL_MARKER\n");
        let captured = read_bounded_tail(payload.as_slice(), 64)
            .await
            .expect("bounded read");
        assert_eq!(captured.len(), 64);
        assert!(captured.ends_with(b"FINAL_MARKER\n"));
    }

    #[cfg(unix)]
    #[test]
    fn private_check_dir_and_files_enforce_0700_and_0600() {
        let root = create_private_check_dir().expect("create check dir");
        let root_mode = fs::metadata(&root).expect("meta").permissions().mode() & 0o777;
        assert_eq!(root_mode, 0o700);
        let file_path = root.join("nested/file.txt");
        write_private_file(&file_path, b"secret").expect("write file");
        let file_mode = fs::metadata(&file_path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        let _ = fs::remove_dir_all(&root);
    }
}
