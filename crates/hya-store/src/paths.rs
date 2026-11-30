//! Per-user Hya directories, including the cache outside the session database.

use std::path::PathBuf;

pub use hya_paths::*;

/// Hya's cache directory, which holds the model cache and session scratch data.
#[must_use]
pub fn user_cache_dir() -> Option<PathBuf> {
    hya_paths::cache_dir()
}
