//! Open native v3 libraries, create private snapshots, and resolve C entry points.

use std::fs::File;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

pub(crate) fn snapshot_in(
    dir: &Path,
    digest_hex: &str,
) -> std::io::Result<tempfile::NamedTempFile> {
    // Include the digest because the loader can remember paths of pinned libraries.
    let mut builder = tempfile::Builder::new();
    builder
        .prefix(digest_hex)
        .suffix(std::env::consts::DLL_SUFFIX);
    #[cfg(unix)]
    builder.permissions(std::fs::Permissions::from_mode(0o600));
    builder.tempfile_in(dir)
}

pub(crate) fn private_cache_dir() -> Option<PathBuf> {
    let dir = crate::version::paths::cache_dir()?.join("native-tools");
    #[cfg(unix)]
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .ok()?;
        check_private_dir(&dir).ok()?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(&dir).ok()?;
        if !dir.is_dir() {
            return None;
        }
    }
    Some(dir)
}

#[cfg(unix)]
fn check_private_dir(dir: &Path) -> std::io::Result<u32> {
    let m = std::fs::symlink_metadata(dir)?;
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if !m.is_dir() || m.uid() != euid || m.mode() & 0o077 != 0 {
        return Err(std::io::Error::other(
            "native cache directory is not private",
        ));
    }
    Ok(euid)
}

#[cfg(unix)]
fn check_private_file(m: &std::fs::Metadata, euid: u32) -> std::io::Result<()> {
    if !m.is_file() || m.uid() != euid || m.mode() & 0o022 != 0 {
        return Err(std::io::Error::other(
            "native library file is not a private regular file",
        ));
    }
    if m.len() == 0 {
        return Err(std::io::Error::other("native library file is empty"));
    }
    Ok(())
}

#[cfg(unix)]
fn check_private_parent(path: &Path) -> std::io::Result<(&Path, u32)> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("native library path has no parent directory"))?;
    Ok((parent, check_private_dir(parent)?))
}

#[cfg(unix)]
fn verify_private_library_path(path: &Path) -> std::io::Result<()> {
    let (_, euid) = check_private_parent(path)?;
    check_private_file(&std::fs::symlink_metadata(path)?, euid)
}

#[cfg(not(unix))]
fn verify_private_library_path(path: &Path) -> std::io::Result<()> {
    let m = std::fs::symlink_metadata(path)?;
    if !m.is_file() || m.len() == 0 {
        return Err(std::io::Error::other(
            "native library file is not a private regular file",
        ));
    }
    Ok(())
}

pub(crate) fn open_private_library(path: &Path) -> std::io::Result<(File, &Path)> {
    #[cfg(unix)]
    {
        let (parent, euid) = check_private_parent(path)?;
        // O_NONBLOCK lets us inspect the descriptor even if the path names a FIFO.
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        check_private_file(&file.metadata()?, euid)?;
        Ok((file, parent))
    }
    #[cfg(not(unix))]
    {
        let parent = path
            .parent()
            .ok_or_else(|| std::io::Error::other("native library path has no parent directory"))?;
        let file = File::open(path)?;
        let m = file.metadata()?;
        if !m.is_file() || m.len() == 0 {
            return Err(std::io::Error::other(
                "native library file is not a private regular file",
            ));
        }
        Ok((file, parent))
    }
}

/// A registry-backed catalog may only search its own extraction directory.
/// Unbound packages retain the standalone CLI and development caches.
pub(crate) fn find_cached_library_path(
    digest_hex: &str,
    registry_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = registry_dir {
        let path = crate::bundle::native_library_path_in(dir, digest_hex)?;
        return verify_private_library_path(&path).ok().map(|()| path);
    }
    if digest_hex.len() != 64 || !digest_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let lower = digest_hex.to_ascii_lowercase();
    let ext = std::env::consts::DLL_EXTENSION;
    let cache = crate::version::paths::cache_dir().map(|r| {
        r.join("native-tools")
            .join(&lower)
            .join(format!("libhya-native-v3.{ext}"))
    });
    crate::version::paths::data_dir()
        .and_then(|d| crate::bundle::native_library_path_in(&d.join("bundles/native"), &lower))
        .into_iter()
        .chain(cache)
        .find(|p| verify_private_library_path(p).is_ok())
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

#[cfg(windows)]
pub(crate) fn symbol(handle: usize, name: &[u8]) -> Result<usize, String> {
    use std::ffi::CStr;
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

    let missing = || {
        format!(
            "native tool bundle missing symbol {}",
            String::from_utf8_lossy(name)
        )
    };
    let cname = CStr::from_bytes_with_nul(name).map_err(|_| missing())?;
    // SAFETY: callers retain the library handle and supply a NUL-terminated name.
    let ptr = unsafe { GetProcAddress(handle as _, cname.as_ptr().cast()) };
    ptr.map(|f| f as usize).ok_or_else(missing)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn symbol(_handle: usize, name: &[u8]) -> Result<usize, String> {
    Err(format!(
        "native tool bundle missing symbol {}",
        String::from_utf8_lossy(name)
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn cache_lookup_is_scoped_to_the_owning_registry() -> std::io::Result<()> {
        let cache = || {
            tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir()
        };
        let a = cache()?;
        let b = cache()?;
        let digest = "BA".repeat(32);
        let path = |dir| {
            crate::bundle::native_library_path_in(dir, &digest)
                .ok_or_else(|| std::io::Error::other("test digest"))
        };
        let first = path(a.path())?;
        let second = path(b.path())?;
        let find = |dir| super::find_cached_library_path(&digest, Some(dir));
        for file in [&first, &second] {
            std::fs::write(file, b"staged bytes")?;
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))?;
        }
        assert_eq!(find(a.path()).as_ref(), Some(&first));
        assert_eq!(find(b.path()).as_ref(), Some(&second));
        std::fs::remove_file(&second)?;
        assert_eq!(find(b.path()), None);
        std::os::unix::fs::symlink(&first, &second)?;
        assert_eq!(find(b.path()), None);
        assert_eq!(find(a.path()), Some(first));
        assert!(super::find_cached_library_path("../escape", Some(a.path())).is_none());
        Ok(())
    }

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
}
