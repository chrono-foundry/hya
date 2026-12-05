//! Stage native v3 libraries and resolve their C entry points.

#[cfg(all(unix, test))]
use sha2::{Digest as _, Sha256};
const STAGED_TEMP_PREFIX: &str = "hya-native-tool-";

#[cfg(unix)]
pub(crate) fn stage_library_with_digest(
    payload: &[u8],
    digest_hex: &str,
    filename: &str,
) -> Result<std::path::PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt as _;
    // Keep a verified immutable inode across daemon starts. Recreating and
    // unlinking it forces the OS to revalidate the dynamic image every time.
    if let Some(root) = native_cache_root()
        && let Ok(path) = cache_library_with_digest(&root, payload, digest_hex, filename)
    {
        return Ok(path);
    }
    let prefix = &digest_hex[..digest_hex.len().min(16)];
    let directory = std::env::temp_dir().join(format!(
        "{STAGED_TEMP_PREFIX}{}-{prefix}",
        std::process::id()
    ));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .map_err(|error| format!("create private native tool directory: {error}"))?;
    let path = directory.join(filename);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            use std::io::Write as _;
            file.write_all(payload).map_err(|error| error.to_string())?;
            file.sync_all().map_err(|error| error.to_string())?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if std::fs::read(&path).map_err(|error| error.to_string())? != payload {
                return Err(format!(
                    "native tool library cache collision at {}",
                    path.display()
                ));
            }
        }
        Err(error) => return Err(error.to_string()),
    }
    Ok(path)
}

/// Remove a library [`stage_library`] wrote to a private temporary directory,
/// once it is loaded; a library in the native cache stays.
pub(crate) fn remove_staged_temp(staged: &std::path::Path) {
    if let Some(directory) = staged.parent().filter(|directory| {
        directory
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| name.starts_with(STAGED_TEMP_PREFIX))
    }) {
        let _ = std::fs::remove_file(staged);
        let _ = std::fs::remove_dir(directory);
    }
}

#[cfg(not(unix))]
pub(crate) fn stage_library(_payload: &[u8], filename: &str) -> Result<std::path::PathBuf, String> {
    Err(format!(
        "loading native library `{filename}` requires a Unix dynamic loader"
    ))
}

#[cfg(unix)]
pub(crate) fn native_cache_root() -> Option<std::path::PathBuf> {
    hya_version::paths::cache_dir().map(|root| root.join("native-tools"))
}

#[cfg(all(unix, test))]
fn sha256_hex(payload: &[u8]) -> String {
    Sha256::digest(payload)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Verify that `path` is a private regular file owned by the current effective
/// user inside a private (`0o700`) owner-only parent directory.
#[cfg(unix)]
pub(crate) fn verify_private_library_path(
    path: &std::path::Path,
    expected_len: Option<u64>,
) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("native library path has no parent directory"))?;
    let dir_meta = std::fs::symlink_metadata(parent)?;
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if !dir_meta.is_dir() || dir_meta.uid() != euid || dir_meta.mode() & 0o077 != 0 {
        return Err(std::io::Error::other(
            "native cache directory is not private",
        ));
    }
    let file_meta = std::fs::symlink_metadata(path)?;
    if !file_meta.is_file() || file_meta.uid() != euid || file_meta.mode() & 0o022 != 0 {
        return Err(std::io::Error::other(
            "native library file is not a private regular file",
        ));
    }
    match expected_len {
        Some(len) if file_meta.len() != len => Err(std::io::Error::other(
            "native library file length does not match expected payload",
        )),
        None if file_meta.len() == 0 => Err(std::io::Error::other("native library file is empty")),
        _ => Ok(()),
    }
}

#[cfg(unix)]
fn extra_native_cache_dirs() -> &'static std::sync::Mutex<Vec<std::path::PathBuf>> {
    static DIRS: std::sync::OnceLock<std::sync::Mutex<Vec<std::path::PathBuf>>> =
        std::sync::OnceLock::new();
    DIRS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Register a registry-owned native library cache directory (`<registry_parent>/native`)
/// so [`crate::load_bundle_v3`] and [`crate::has_v3_library_available`] can locate
/// pre-extracted content-addressed libraries when the registry lives outside the
/// default `$XDG_DATA_HOME/hya/bundles` directory.
#[cfg(unix)]
pub fn register_native_cache_dir(dir: std::path::PathBuf) {
    let mut dirs = extra_native_cache_dirs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    dirs.retain(|existing| existing != &dir && existing.is_dir());
    if dirs.len() >= 64 {
        let drop_count = dirs.len() - 63;
        dirs.drain(..drop_count);
    }
    dirs.push(dir);
}

/// Locate a previously verified, content-addressed native library on disk without
/// decoding inline base64 or re-hashing the file.
///
/// Checks the bundle registry's pre-extracted native directory first
/// (`$XDG_DATA_HOME/hya/bundles/native/<sha256>.<ext>`), then any registered
/// custom registry native cache directories, then the tool-loader's own
/// content-addressed cache (`$XDG_CACHE_HOME/hya/native-tools/<sha256>/libhya-native-v3.<ext>`).
#[cfg(unix)]
pub(crate) fn find_cached_library_path(digest_hex: &str) -> Option<std::path::PathBuf> {
    if digest_hex.len() != 64 || !digest_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let lower = digest_hex.to_ascii_lowercase();
    let ext = std::env::consts::DLL_EXTENSION;
    if let Some(data_dir) = hya_version::paths::data_dir() {
        let candidate = data_dir
            .join("bundles")
            .join("native")
            .join(format!("{lower}.{ext}"));
        if verify_private_library_path(&candidate, None).is_ok() {
            return Some(candidate);
        }
    }
    let extra_dirs = extra_native_cache_dirs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for dir in extra_dirs.iter().rev() {
        let candidate = dir.join(format!("{lower}.{ext}"));
        if verify_private_library_path(&candidate, None).is_ok() {
            return Some(candidate);
        }
    }
    if let Some(cache_root) = native_cache_root() {
        let candidate = cache_root
            .join(&lower)
            .join(format!("libhya-native-v3.{ext}"));
        if verify_private_library_path(&candidate, None).is_ok() {
            return Some(candidate);
        }
    }
    None
}

/// Cache only bytes already validated against the trusted package; a cache hit
/// is validated via private directory/file metadata and exact length before
/// dlopen, avoiding a full-file disk read on every startup.
#[cfg(all(unix, test))]
pub(crate) fn cache_library(
    root: &std::path::Path,
    payload: &[u8],
    filename: &str,
) -> std::io::Result<std::path::PathBuf> {
    let digest = sha256_hex(payload);
    cache_library_with_digest(root, payload, &digest, filename)
}

#[cfg(unix)]
pub(crate) fn cache_library_with_digest(
    root: &std::path::Path,
    payload: &[u8],
    digest_hex: &str,
    filename: &str,
) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let directory = root.join(digest_hex.to_ascii_lowercase());
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    let metadata = std::fs::symlink_metadata(&directory)?;
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if !metadata.is_dir() || metadata.uid() != euid || metadata.mode() & 0o077 != 0 {
        return Err(std::io::Error::other(
            "native cache directory is not private",
        ));
    }
    let path = directory.join(filename);
    if let Ok(metadata) = std::fs::symlink_metadata(&path)
        && metadata.is_file()
        && metadata.uid() == euid
        && metadata.mode() & 0o022 == 0
        && metadata.len() == payload.len() as u64
    {
        return Ok(path);
    }
    let pending = directory.join(format!(
        ".{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&pending)?;
        file.write_all(payload)?;
        drop(file);
        std::fs::rename(&pending, &path)?;
        Ok(path)
    })();
    let _ = std::fs::remove_file(pending);
    result
}

#[cfg(unix)]
pub(crate) fn symbol(handle: usize, name: &[u8]) -> Result<usize, String> {
    // SAFETY: callers retain the library handle and supply a NUL-terminated name.
    let pointer = unsafe { libc::dlsym(handle as *mut libc::c_void, name.as_ptr().cast()) };
    if pointer.is_null() {
        return Err(format!(
            "native tool bundle missing symbol {}",
            String::from_utf8_lossy(name)
        ));
    }
    Ok(pointer as usize)
}

#[cfg(not(unix))]
fn symbol(_handle: usize, _name: &[u8]) -> Result<usize, String> {
    Err("native tool bundle symbol lookup requires Unix".to_string())
}

#[cfg(all(test, unix))]
mod tests {

    #[test]
    fn verified_native_cache_reuses_inode_and_repairs_corruption() -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt as _;
        let root =
            std::env::temp_dir().join(format!("hya-native-cache-test-{}", std::process::id()));
        let payload = b"verified package library";
        let path = super::cache_library(&root, payload, "library.so")?;
        let inode = std::fs::metadata(&path)?.ino();
        assert_eq!(super::cache_library(&root, payload, "library.so")?, path);
        assert_eq!(
            std::fs::metadata(&path)?.ino(),
            inode,
            "reuse the validated inode"
        );
        std::fs::write(&path, b"corrupt")?;
        assert_eq!(super::cache_library(&root, payload, "library.so")?, path);
        assert_eq!(std::fs::read(&path)?, payload);
        let outside = root.join("outside");
        std::fs::write(&outside, b"do not overwrite")?;
        std::fs::remove_file(&path)?;
        std::os::unix::fs::symlink(&outside, &path)?;
        super::cache_library(&root, payload, "library.so")?;
        assert_eq!(std::fs::read(&path)?, payload);
        assert_eq!(std::fs::read(&outside)?, b"do not overwrite");
        std::fs::remove_dir_all(root)
    }

    #[test]
    fn native_cache_rejects_shared_directory() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let root = std::env::temp_dir().join(format!(
            "hya-native-cache-permissions-{}",
            std::process::id()
        ));
        let path = super::cache_library(&root, b"library", "library.so")?;
        let directory = path
            .parent()
            .ok_or_else(|| std::io::Error::other("no parent"))?;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o777))?;
        assert!(super::cache_library(&root, b"library", "library.so").is_err());
        std::fs::remove_dir_all(root)
    }
}
