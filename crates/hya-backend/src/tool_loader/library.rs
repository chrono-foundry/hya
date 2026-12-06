//! Stage native v3 libraries and resolve their C entry points.

#[cfg(unix)]
use std::fs::{File, Metadata};
#[cfg(unix)]
use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::{Mutex, OnceLock, atomic::AtomicU64, atomic::Ordering};

const STAGED_TEMP_PREFIX: &str = "hya-native-tool-";

#[cfg(unix)]
pub(crate) fn stage_library_with_digest(
    payload: &[u8],
    digest_hex: &str,
    filename: &str,
) -> Result<PathBuf, String> {
    if let Some(root) = crate::version::paths::cache_dir().map(|r| r.join("native-tools"))
        && let Ok(p) = cache_library_with_digest(&root, payload, digest_hex, filename)
    {
        return Ok(p);
    }
    let pfx = &digest_hex[..digest_hex.len().min(16)];
    let dir =
        std::env::temp_dir().join(format!("{STAGED_TEMP_PREFIX}{}-{pfx}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("create private native tool directory: {e}"))?;
    let path = dir.join(filename);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut f) => {
            f.write_all(payload)
                .and_then(|()| f.sync_all())
                .map_err(|e| e.to_string())?;
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if std::fs::read(&path).map_err(|e| e.to_string())? != payload {
                return Err(format!(
                    "native tool library cache collision at {}",
                    path.display()
                ));
            }
        }
        Err(e) => return Err(e.to_string()),
    }
    Ok(path)
}

pub(crate) fn remove_staged_temp(staged: &Path) {
    if let Some(dir) = staged.parent().filter(|d| {
        d.file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|n| n.starts_with(STAGED_TEMP_PREFIX))
    }) {
        let _ = std::fs::remove_file(staged);
        let _ = std::fs::remove_dir(dir);
    }
}

#[cfg(unix)]
fn check_private_dir(dir: &Path) -> io::Result<u32> {
    let m = std::fs::symlink_metadata(dir)?;
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if !m.is_dir() || m.uid() != euid || m.mode() & 0o077 != 0 {
        return Err(io::Error::other("native cache directory is not private"));
    }
    Ok(euid)
}

#[cfg(unix)]
fn check_private_file(m: &Metadata, euid: u32, expected_len: Option<u64>) -> io::Result<()> {
    if !m.is_file() || m.uid() != euid || m.mode() & 0o022 != 0 {
        return Err(io::Error::other(
            "native library file is not a private regular file",
        ));
    }
    match expected_len {
        Some(len) if m.len() != len => Err(io::Error::other(
            "native library file length does not match expected payload",
        )),
        None if m.len() == 0 => Err(io::Error::other("native library file is empty")),
        _ => Ok(()),
    }
}

#[cfg(unix)]
fn check_private_parent(path: &Path) -> io::Result<u32> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("native library path has no parent directory"))?;
    check_private_dir(parent)
}

#[cfg(unix)]
fn verify_private_library_path(path: &Path) -> io::Result<()> {
    let euid = check_private_parent(path)?;
    check_private_file(&std::fs::symlink_metadata(path)?, euid, None)
}

#[cfg(unix)]
pub(crate) fn open_private_library(path: &Path) -> io::Result<File> {
    let euid = check_private_parent(path)?;
    // O_NONBLOCK lets us inspect the descriptor even if the path names a FIFO.
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    check_private_file(&file.metadata()?, euid, None)?;
    Ok(file)
}

#[cfg(unix)]
static EXTRA_DIRS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();

/// Register a registry-owned native library cache directory (`<registry_parent>/native`).
#[cfg(unix)]
pub fn register_native_cache_dir(dir: PathBuf) {
    let mut dirs = EXTRA_DIRS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    dirs.retain(|d| d != &dir && d.is_dir());
    if dirs.len() >= 64 {
        let drop_n = dirs.len() - 63;
        dirs.drain(..drop_n);
    }
    dirs.push(dir);
}

#[cfg(unix)]
pub(crate) fn find_cached_library_path(digest_hex: &str) -> Option<PathBuf> {
    if digest_hex.len() != 64 || !digest_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let (lower, ext) = (
        digest_hex.to_ascii_lowercase(),
        std::env::consts::DLL_EXTENSION,
    );
    let file = format!("{lower}.{ext}");
    let extra = EXTRA_DIRS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let cache = crate::version::paths::cache_dir().map(|r| {
        r.join("native-tools")
            .join(&lower)
            .join(format!("libhya-native-v3.{ext}"))
    });
    crate::version::paths::data_dir()
        .map(|d| d.join("bundles/native").join(&file))
        .into_iter()
        .chain(extra.into_iter().rev().map(|d| d.join(&file)))
        .chain(cache)
        .find(|p| verify_private_library_path(p).is_ok())
}

#[cfg(unix)]
pub(crate) fn cache_library_with_digest(
    root: &Path,
    payload: &[u8],
    digest_hex: &str,
    filename: &str,
) -> io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = root.join(digest_hex.to_ascii_lowercase());
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let euid = check_private_dir(&dir)?;
    let path = dir.join(filename);
    if std::fs::symlink_metadata(&path)
        .and_then(|m| check_private_file(&m, euid, Some(payload.len() as u64)))
        .is_ok()
    {
        return Ok(path);
    }
    let pending = dir.join(format!(
        ".{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let res = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&pending)?;
        f.write_all(payload)?;
        drop(f);
        std::fs::rename(&pending, &path)?;
        Ok(path)
    })();
    let _ = std::fs::remove_file(pending);
    res
}

#[cfg(unix)]
pub(crate) fn symbol(handle: usize, name: &[u8]) -> Result<usize, String> {
    // SAFETY: callers retain the library handle and supply a NUL-terminated name.
    let ptr = unsafe { libc::dlsym(handle as *mut libc::c_void, name.as_ptr().cast()) };
    if ptr.is_null() {
        return Err(format!(
            "native tool bundle missing symbol {}",
            String::from_utf8_lossy(name)
        ));
    }
    Ok(ptr as usize)
}

#[cfg(all(test, unix))]
mod tests {
    use sha2::{Digest as _, Sha256};
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    #[test]
    fn open_private_library_rejects_unsafe_files() -> std::io::Result<()> {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let file = dir.path().join("library");
        let link = dir.path().join("symlink");
        let subdir = dir.path().join("directory");
        std::fs::write(&file, b"library bytes")?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
        std::os::unix::fs::symlink(&file, &link)?;
        std::fs::create_dir(&subdir)?;

        assert!(super::open_private_library(&file).is_ok());
        assert!(super::open_private_library(&link).is_err());
        assert!(super::open_private_library(&subdir).is_err());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o620))?;
        assert!(super::open_private_library(&file).is_err());
        Ok(())
    }

    #[test]
    fn native_cache_reuses_inode_repairs_corruption_and_rejects_shared_dir() -> std::io::Result<()>
    {
        let root =
            std::env::temp_dir().join(format!("hya-native-cache-test-{}", std::process::id()));
        let payload = b"verified package library";
        let digest = format!("{:x}", Sha256::digest(payload));
        let path = super::cache_library_with_digest(&root, payload, &digest, "library.so")?;
        let inode = std::fs::metadata(&path)?.ino();
        assert_eq!(
            super::cache_library_with_digest(&root, payload, &digest, "library.so")?,
            path
        );
        assert_eq!(std::fs::metadata(&path)?.ino(), inode);
        std::fs::write(&path, b"corrupt")?;
        assert_eq!(
            super::cache_library_with_digest(&root, payload, &digest, "library.so")?,
            path
        );
        assert_eq!(std::fs::read(&path)?, payload);
        let outside = root.join("outside");
        std::fs::write(&outside, b"do not overwrite")?;
        std::fs::remove_file(&path)?;
        std::os::unix::fs::symlink(&outside, &path)?;
        super::cache_library_with_digest(&root, payload, &digest, "library.so")?;
        assert_eq!(std::fs::read(&path)?, payload);
        assert_eq!(std::fs::read(&outside)?, b"do not overwrite");
        let dir = path
            .parent()
            .ok_or_else(|| std::io::Error::other("no parent"))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o777))?;
        assert!(super::cache_library_with_digest(&root, payload, &digest, "library.so").is_err());
        std::fs::remove_dir_all(root)
    }
}
