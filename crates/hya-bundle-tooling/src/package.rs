//! Writing public `.hyabundle` packages and staging untrusted ones for
//! inspection. Reading a package is runtime code in `hya-bundle`
//! ([`hya_bundle::read_public_package`]); this writer encodes exactly the
//! closure that reader accepts ([`crate::package_closure`]).

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hya_bundle::{
    Bundle, BundleError, BundleSource, PREPARED_ARCHIVE_ENTRY, PUBLIC_PACKAGE_MAX_BYTES,
    PreparedCatalog, SourceFile, read_public_package,
};
use hya_bundle_prepare::package_closure_with_prepared;
use hya_proto::bundle::PreparedNativeArtifact;
use hya_runtime_abi::{ABI_VERSION_V2, RUSTC_VERSION, TARGET_TRIPLE, abi_digest_v2_hex};
use sevenz_rust2::{ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod};
use sha2::{Digest, Sha256};

const STAGING_DIRECTORY_PREFIX: &str = "hya-bundle-stage-";
const STAGING_BUILDING_PREFIX: &str = "hya-bundle-building-";
const STAGED_PACKAGE_FILE_NAME: &str = "package";

static NEXT_STAGED_DIRECTORY: AtomicU64 = AtomicU64::new(0);

/// Result of expanding and preparing a public package archive.
#[derive(Debug)]
pub struct PublicPackageInspection {
    /// Catalog produced by prepare over the archive's declared closure.
    pub prepared: PreparedCatalog,
    /// The archive's source files (the declared closure prepare consumed),
    /// sorted by path. Paths are validated relative `/`-separated names.
    pub files: Vec<SourceFile>,
    /// SHA-256 of the raw package bytes before expansion.
    pub source_digest: [u8; 32],
}

/// Exclusive, locked copy of a package under a staging root for safe inspection.
///
/// On drop, the staged file and directory are removed. Callers that fail mid-copy
/// or mid-inspect still clean up via `Drop` unless another process holds the lock
/// (see [`cleanup_orphaned_staging`]).
pub struct StagedPackage {
    directory: PathBuf,
    file_path: PathBuf,
    file: Option<File>,
}

/// Remove abandoned `hya-bundle-stage-*` directories under `staging_root`.
///
/// Only directories that contain a lone staged `package` file **and** whose
/// package file can be exclusively locked are deleted. Live staging held by
/// another process (`WouldBlock`) is left alone. Missing `staging_root` is a
/// no-op success.
pub fn cleanup_orphaned_staging(staging_root: &Path) -> Result<(), BundleError> {
    let entries = match fs::read_dir(staging_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_error(staging_root, error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| io_error(staging_root, error))?;
        let directory = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(STAGING_DIRECTORY_PREFIX) {
            continue;
        }
        let directory_metadata =
            fs::symlink_metadata(&directory).map_err(|error| io_error(&directory, error))?;
        if !directory_metadata.file_type().is_dir() {
            continue;
        }
        let Some(file_path) = lone_staged_package_file(&directory)? else {
            continue;
        };

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file_path)
            .map_err(|error| io_error(&file_path, error))?;
        match file.try_lock() {
            Ok(()) => {
                drop(file);
                fs::remove_file(&file_path).map_err(|error| io_error(&file_path, error))?;
                fs::remove_dir(&directory).map_err(|error| io_error(&directory, error))?;
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(io_error(&file_path, error)),
        }
    }
    Ok(())
}

/// Copy `source_path` into an exclusive staging directory under `staging_root`.
///
/// Steps: create `staging_root` if needed → create a unique building directory →
/// create a mode-`0o600` `package` file → lock it → rename building dir to the
/// final stage name → stream-copy source bytes (enforcing the public archive
/// size cap) → return the locked [`StagedPackage`].
///
/// **On failure:** partial building directories are removed when file create fails;
/// a returned `StagedPackage` still owns cleanup on drop. A crash mid-copy can
/// leave a locked or unlocked stage directory; call
/// [`cleanup_orphaned_staging`] at process start to reclaim unlocked orphans.
/// Does not mutate the original `source_path`.
pub fn stage_package(
    source_path: &Path,
    staging_root: &Path,
) -> Result<StagedPackage, BundleError> {
    fs::create_dir_all(staging_root).map_err(|error| io_error(staging_root, error))?;
    let (building_directory, directory) = create_staging_directories(staging_root)?;
    let file_path = building_directory.join(STAGED_PACKAGE_FILE_NAME);
    let file = match OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&file_path)
    {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_dir(&building_directory);
            return Err(io_error(&file_path, error));
        }
    };
    let mut staged = StagedPackage {
        directory: building_directory,
        file_path,
        file: Some(file),
    };
    let staged_path = staged.file_path.clone();
    staged
        .file_mut()?
        .set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|error| io_error(&staged_path, error))?;

    staged.lock()?;
    staged.publish(directory)?;

    let mut source = File::open(source_path).map_err(|error| io_error(source_path, error))?;
    let staged_path = staged.file_path.clone();
    copy_source_to_staging(&mut source, staged.file_mut()?, source_path, &staged_path)?;
    Ok(staged)
}

impl StagedPackage {
    /// Read and prepare a staged public package, deleting the stage on success or failure.
    pub fn inspect(mut self) -> Result<PublicPackageInspection, BundleError> {
        let (bytes, source_digest) = self.read_staged_bytes()?;
        let (prepared, files) = read_public_package(&bytes)?;
        // Always re-prepare untrusted archives from their raw source closure so a
        // forged `.hya-prepared.json` diverging from `bundle.yaml`/`bundle.hya.md`
        // cannot pass `hya bundle install` or `hya bundle verify`.
        let reprepared = hya_bundle_prepare::prepare_package(BundleSource::new(
            "public-package",
            files.clone(),
        ))?;
        let [bundle] = prepared.bundles() else {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        };
        validate_packaged_native(bundle, &files)?;
        let reprepared = match bundle
            .runtime()
            .and_then(|runtime| runtime.native_artifact.clone())
        {
            Some(artifact) => reprepared.with_native_artifact(artifact)?,
            None => reprepared,
        };
        if reprepared.digest() != prepared.digest() || reprepared.bytes() != prepared.bytes() {
            return Err(BundleError::PreparedDigestMismatch {
                expected: reprepared.digest().to_string(),
                actual: prepared.digest().to_string(),
            });
        }
        Ok(PublicPackageInspection {
            prepared,
            files,
            source_digest,
        })
    }

    fn file_mut(&mut self) -> Result<&mut File, BundleError> {
        let file_path = self.file_path.clone();
        self.file.as_mut().ok_or_else(|| {
            io_error(
                &file_path,
                std::io::Error::other("staged file handle is closed"),
            )
        })
    }

    fn lock(&mut self) -> Result<(), BundleError> {
        let file_path = self.file_path.clone();
        match self.file_mut()?.try_lock() {
            Ok(()) => Ok(()),
            Err(TryLockError::WouldBlock) => Err(io_error(
                &file_path,
                std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "new staged package file is locked",
                ),
            )),
            Err(TryLockError::Error(error)) => Err(io_error(&file_path, error)),
        }
    }

    fn publish(&mut self, directory: PathBuf) -> Result<(), BundleError> {
        match fs::symlink_metadata(&directory) {
            Ok(_) => {
                return Err(io_error(
                    &directory,
                    std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "staged package directory already exists",
                    ),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(&directory, error)),
        }

        let building_directory = self.directory.clone();
        fs::rename(&building_directory, &directory).map_err(|error| io_error(&directory, error))?;
        self.directory = directory;
        self.file_path = self.directory.join(STAGED_PACKAGE_FILE_NAME);
        Ok(())
    }

    fn read_staged_bytes(&mut self) -> Result<(Vec<u8>, [u8; 32]), BundleError> {
        let file_path = self.file_path.clone();
        let file = self.file_mut()?;
        file.seek(SeekFrom::Start(0))
            .map_err(|error| io_error(&file_path, error))?;

        let mut bytes = Vec::new();
        let mut digest = Sha256::new();
        let mut total = 0_usize;
        let mut buffer = [0_u8; 8 * 1024];
        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|error| io_error(&file_path, error))?;
            if read == 0 {
                break;
            }
            let next_total = total
                .checked_add(read)
                .ok_or(BundleError::PackageLimitExceeded {
                    limit: "archive bytes",
                })?;
            if next_total > PUBLIC_PACKAGE_MAX_BYTES {
                return Err(BundleError::PackageLimitExceeded {
                    limit: "archive bytes",
                });
            }
            let chunk = buffer.get(..read).ok_or_else(|| {
                io_error(
                    &file_path,
                    std::io::Error::other("staged file read exceeded buffer"),
                )
            })?;
            digest.update(chunk);
            bytes.extend_from_slice(chunk);
            total = next_total;
        }

        Ok((bytes, digest.finalize().into()))
    }
}

impl Drop for StagedPackage {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = fs::remove_file(&self.file_path);
        let _ = fs::remove_dir(&self.directory);
    }
}

/// Write a validated source tree as a deterministic public `.hyabundle` archive.
///
/// Emits [`PREPARED_ARCHIVE_ENTRY`] alongside [`crate::package_closure`], sorted
/// by normalized path, using the fixed COPY codec with no archive metadata so
/// repeated writes of identical source bytes are equal and runtime loading
/// decodes the pre-prepared catalog directly without source parsing.
///
/// # Errors
///
/// Returns a typed preparation error when the source is invalid, or
/// [`BundleError::Io`] when the archive cannot be encoded.
pub fn write_public_package(source: &BundleSource) -> Result<Vec<u8>, BundleError> {
    write_public_package_for_abi(
        source,
        TARGET_TRIPLE,
        ABI_VERSION_V2,
        &abi_digest_v2_hex(),
        RUSTC_VERSION,
    )
}

pub(crate) fn write_public_package_for_abi(
    source: &BundleSource,
    target: &str,
    abi_version: u32,
    abi_digest: &str,
    rustc: &str,
) -> Result<Vec<u8>, BundleError> {
    let (prepared, closure) = package_closure_with_prepared(source)?;
    let [bundle] = prepared.bundles() else {
        return Err(BundleError::NonCanonicalPreparedCatalog);
    };
    let prepared = if let Some(runtime) = bundle.runtime()
        && let Some(library) = runtime.library.as_deref()
    {
        let (abi_version, abi_digest) = if hya_tool_loader::is_v3_bundle(bundle) {
            (hya_tool_loader::ABI_VERSION_V3, "")
        } else {
            (abi_version, abi_digest)
        };
        let bytes = library_bytes(library, &closure)?;
        validate_native_library_bytes(bytes, target)
            .map_err(|error| io_error(Path::new(library), error))?;
        prepared.with_native_artifact(PreparedNativeArtifact {
            target: target.to_owned(),
            abi_version,
            abi_digest: abi_digest.to_owned(),
            rustc: rustc.to_owned(),
            library_sha256: hex::encode(Sha256::digest(bytes)),
        })?
    } else {
        prepared
    };
    encode_public_package(&prepared, &closure)
}

fn library_bytes<'a>(library: &str, files: &'a [SourceFile]) -> Result<&'a [u8], BundleError> {
    files
        .iter()
        .find(|file| file.path() == library)
        .map(SourceFile::bytes)
        .ok_or(BundleError::NonCanonicalPreparedCatalog)
}

pub(crate) fn validate_packaged_native(
    bundle: &Bundle,
    files: &[SourceFile],
) -> Result<(), BundleError> {
    let Some(runtime) = bundle.runtime() else {
        return Ok(());
    };
    let Some(library) = runtime.library.as_deref() else {
        return Ok(());
    };
    let invalid = |message| io_error(Path::new(library), std::io::Error::other(message));
    let artifact = runtime
        .native_artifact
        .as_ref()
        .ok_or_else(|| invalid("native library is missing artifact metadata"))?;
    let v3 = hya_tool_loader::ABI_VERSION_V3;
    if (runtime.abi_version == Some(v3) || artifact.abi_version == v3)
        && (runtime.abi_version != Some(v3)
            || artifact.abi_version != v3
            || !artifact.abi_digest.is_empty())
    {
        return Err(invalid(
            "ABI v3 artifact requires an ABI v3 runtime and an empty ABI digest",
        ));
    }
    let bytes = library_bytes(library, files)?;
    validate_native_library_bytes(bytes, &artifact.target)
        .map_err(|error| io_error(Path::new(library), error))?;
    if !hex::encode(Sha256::digest(bytes)).eq_ignore_ascii_case(&artifact.library_sha256) {
        return Err(invalid("native library SHA-256 mismatch"));
    }
    Ok(())
}

pub(crate) fn validate_native_library_bytes(bytes: &[u8], target: &str) -> std::io::Result<()> {
    let valid = match target.split_once('-') {
        Some((arch, os)) if os.contains("-linux-") => {
            let machine = match arch {
                "x86_64" => Some([0x3e, 0]),
                "aarch64" => Some([0xb7, 0]),
                _ => None,
            };
            bytes.len() >= 64
                && bytes.starts_with(b"\x7fELF\x02\x01")
                && bytes[16..18] == [3, 0]
                && machine.is_some_and(|machine| bytes[18..20] == machine)
        }
        Some(("x86_64", "apple-darwin")) => mach_dylib(bytes, 0x0100_0007),
        Some(("aarch64", "apple-darwin")) => mach_dylib(bytes, 0x0100_000c),
        _ => false,
    };
    if !valid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("expected a native dynamic library matching {target}"),
        ));
    }
    Ok(())
}

fn mach_dylib(bytes: &[u8], cpu: u32) -> bool {
    let (thin, read): (bool, fn([u8; 4]) -> u32) = match bytes.get(..4) {
        Some([0xfe, 0xed, 0xfa, 0xcf]) => (true, u32::from_be_bytes),
        Some([0xcf, 0xfa, 0xed, 0xfe]) => (true, u32::from_le_bytes),
        Some([0xca, 0xfe, 0xba, 0xbe]) => (false, u32::from_be_bytes),
        Some([0xbe, 0xba, 0xfe, 0xca]) => (false, u32::from_le_bytes),
        _ => return false,
    };
    let word = |offset| {
        bytes
            .get(offset..offset + 4)
            .and_then(|word| word.try_into().ok())
            .map(read)
    };
    if thin {
        return bytes.len() >= 32 && word(4) == Some(cpu) && word(12) == Some(6);
    }
    let Some(count) = word(4) else {
        return false;
    };
    if count as usize > (bytes.len() - 8) / 20 {
        return false;
    }
    (0..count as usize).any(|index| {
        let entry = 8 + index * 20;
        if word(entry) != Some(cpu) {
            return false;
        }
        let (Some(offset), Some(size)) = (word(entry + 8), word(entry + 12)) else {
            return false;
        };
        let Some(slice) = bytes
            .get(offset as usize..)
            .and_then(|rest| rest.get(..size as usize))
        else {
            return false;
        };
        // A fat entry can point only to a thin Mach-O dylib.
        matches!(
            slice.get(..4),
            Some([0xfe, 0xed, 0xfa, 0xcf] | [0xcf, 0xfa, 0xed, 0xfe])
        ) && mach_dylib(slice, cpu)
    })
}

#[cfg(test)]
pub(crate) fn native_library_fixture(target: &str) -> Vec<u8> {
    if target.ends_with("apple-darwin") {
        let cpu = if target.starts_with("aarch64-") {
            0x0100_000cu32
        } else {
            0x0100_0007
        };
        let mut bytes = vec![0; 32];
        bytes[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
        bytes[4..8].copy_from_slice(&cpu.to_le_bytes());
        bytes[12..16].copy_from_slice(&6u32.to_le_bytes());
        bytes
    } else {
        let mut bytes = vec![0; 64];
        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        bytes[16] = 3;
        bytes[18] = if target.starts_with("aarch64-") {
            0xb7
        } else {
            0x3e
        };
        bytes
    }
}

pub(crate) fn encode_public_package(
    prepared: &PreparedCatalog,
    closure: &[SourceFile],
) -> Result<Vec<u8>, BundleError> {
    let mut entries: Vec<(&str, &[u8])> = Vec::with_capacity(closure.len() + 1);
    entries.push((PREPARED_ARCHIVE_ENTRY, prepared.bytes()));
    entries.extend(closure.iter().map(|file| (file.path(), file.bytes())));
    entries.sort_by_key(|(path, _)| *path);

    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).map_err(encode_error)?;
    writer.set_encrypt_header(false);
    writer.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::COPY)]);
    for (path, bytes) in entries {
        writer
            .push_archive_entry(ArchiveEntry::new_file(path), Some(Cursor::new(bytes)))
            .map_err(encode_error)?;
    }
    writer
        .finish()
        .map(Cursor::into_inner)
        .map_err(encode_error)
}

fn encode_error(error: impl std::fmt::Display) -> BundleError {
    BundleError::Io {
        path: "public-package".to_string(),
        detail: error.to_string(),
    }
}

fn create_staging_directories(staging_root: &Path) -> Result<(PathBuf, PathBuf), BundleError> {
    loop {
        let sequence = NEXT_STAGED_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let directory = staging_root.join(format!(
            "{STAGING_DIRECTORY_PREFIX}{}-{sequence}",
            std::process::id(),
        ));
        match fs::symlink_metadata(&directory) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(&directory, error)),
        }
        let building_directory = staging_root.join(format!(
            "{STAGING_BUILDING_PREFIX}{}-{sequence}",
            std::process::id(),
        ));
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&building_directory) {
            Ok(()) => {
                if let Err(error) =
                    fs::set_permissions(&building_directory, fs::Permissions::from_mode(0o700))
                {
                    let _ = fs::remove_dir(&building_directory);
                    return Err(io_error(&building_directory, error));
                }
                return Ok((building_directory, directory));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error(&building_directory, error)),
        }
    }
}

fn lone_staged_package_file(directory: &Path) -> Result<Option<PathBuf>, BundleError> {
    let mut entries = fs::read_dir(directory).map_err(|error| io_error(directory, error))?;
    let Some(entry) = entries.next() else {
        return Ok(None);
    };
    let entry = entry.map_err(|error| io_error(directory, error))?;
    match entries.next() {
        None => {}
        Some(Ok(_)) => return Ok(None),
        Some(Err(error)) => return Err(io_error(directory, error)),
    }

    let name = entry.file_name();
    if name.to_str() != Some(STAGED_PACKAGE_FILE_NAME) {
        return Ok(None);
    }
    let file_path = entry.path();
    let metadata = fs::symlink_metadata(&file_path).map_err(|error| io_error(&file_path, error))?;
    if !metadata.file_type().is_file() {
        return Ok(None);
    }
    Ok(Some(file_path))
}

fn copy_source_to_staging(
    source: &mut File,
    staged: &mut File,
    source_path: &Path,
    staged_path: &Path,
) -> Result<(), BundleError> {
    let mut total = 0_usize;
    let mut buffer = [0_u8; 8 * 1024];
    loop {
        let read = source
            .read(&mut buffer)
            .map_err(|error| io_error(source_path, error))?;
        if read == 0 {
            return Ok(());
        }
        let next_total = total
            .checked_add(read)
            .ok_or(BundleError::PackageLimitExceeded {
                limit: "archive bytes",
            })?;
        if next_total > PUBLIC_PACKAGE_MAX_BYTES {
            return Err(BundleError::PackageLimitExceeded {
                limit: "archive bytes",
            });
        }
        let chunk = buffer.get(..read).ok_or_else(|| {
            io_error(
                source_path,
                std::io::Error::other("source file read exceeded buffer"),
            )
        })?;
        staged
            .write_all(chunk)
            .map_err(|error| io_error(staged_path, error))?;
        total = next_total;
    }
}

fn io_error(path: &Path, error: std::io::Error) -> BundleError {
    BundleError::Io {
        path: path.display().to_string(),
        detail: error.to_string(),
    }
}
