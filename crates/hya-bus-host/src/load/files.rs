//! Environment paths, poisoned locks and directory cleanup.
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

pub fn env_path(k: &str) -> Option<PathBuf> {
    std::env::var_os(k)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

pub fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Removes the directory when it is dropped.
pub(crate) struct DirGuard(pub(crate) Option<PathBuf>);
impl Drop for DirGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}
