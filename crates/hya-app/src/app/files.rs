//! Environment paths, staged writes, file and locks.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::Path;

use anyhow::Context as _;

pub use hya_bus_host::load::files::env_path;

pub fn lock_for(path: &Path) -> anyhow::Result<File> {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)?;
    }
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().context("missing file name")?);
    name.push(".lock");
    let lock = parent.join(name);
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let file = opts.open(&lock)?;
    #[cfg(unix)]
    fs::set_permissions(&lock, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    file.lock()?;
    Ok(file)
}

#[cfg(unix)]
#[test]
fn distinct_non_utf8_names_have_independent_locks() -> anyhow::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;

    let dir = tempfile::tempdir()?;
    let path = |name: &[u8]| dir.path().join(std::ffi::OsStr::from_bytes(name));
    let a = path(b"a\xfe");
    let b = path(b"a\xff");
    // APFS rejects non-UTF-8 names. A lossy conversion would incorrectly
    // succeed there by creating a lock with a replacement character.
    #[cfg(target_os = "macos")]
    if File::create(&a).is_err_and(|e| e.raw_os_error() == Some(libc::EILSEQ)) {
        for name in [&a, &b] {
            let err = lock_for(name)
                .err()
                .context("lock name must preserve invalid bytes")?;
            assert_eq!(
                err.downcast::<std::io::Error>()?.raw_os_error(),
                Some(libc::EILSEQ)
            );
        }
        return Ok(());
    }
    let inode = |name: &Path| -> anyhow::Result<u64> { Ok(lock_for(name)?.metadata()?.ino()) };
    assert_ne!(inode(&a)?, inode(&b)?);
    Ok(())
}

pub(crate) fn atomic_replace(path: &Path, body: &str) -> anyhow::Result<()> {
    stage_replace(path, body.as_bytes(), None)?
        .persist(path)
        .map_err(|e| e.error)?;
    Ok(())
}

pub(super) fn stage_replace(
    path: &Path,
    body: &[u8],
    perms: Option<fs::Permissions>,
) -> anyhow::Result<tempfile::NamedTempFile> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(body)?;
    if let Some(p) = perms {
        fs::set_permissions(tmp.path(), p)?;
    }
    tmp.as_file().sync_all()?;
    Ok(tmp)
}
