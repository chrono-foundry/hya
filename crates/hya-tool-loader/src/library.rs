//! Stage native v3 libraries and resolve their C entry points.

#[cfg(unix)]
use sha2::{Digest as _, Sha256};
const STAGED_TEMP_PREFIX: &str = "hya-native-tool-";

#[cfg(unix)]
pub(crate) fn stage_library(payload: &[u8], filename: &str) -> Result<std::path::PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt as _;
    // Keep a verified immutable inode across daemon starts. Recreating and
    // unlinking it forces the OS to revalidate the dynamic image every time.
    if let Some(root) = native_cache_root()
        && let Ok(path) = cache_library(&root, payload, filename)
    {
        return Ok(path);
    }
    let digest = Sha256::digest(payload);
    let prefix = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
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

/// Cache only bytes already validated against the trusted package; a cache hit
/// is compared in full before dlopen. Cache failures use private extraction.
#[cfg(unix)]
pub(crate) fn cache_library(
    root: &std::path::Path,
    payload: &[u8],
    filename: &str,
) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let digest = Sha256::digest(payload)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let directory = root.join(digest);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    let metadata = std::fs::symlink_metadata(&directory)?;
    // SAFETY: geteuid has no preconditions.
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(std::io::Error::other(
            "native cache directory is not private",
        ));
    }
    let path = directory.join(filename);
    if let Ok(metadata) = std::fs::symlink_metadata(&path)
        && metadata.is_file()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o022 == 0
        && std::fs::read(&path)? == payload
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
