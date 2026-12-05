//! Resolve Hya's per-user directories without accessing the filesystem.
//!
//! Each directory uses non-empty `HYA_HOME`, its XDG override, or `HOME`,
//! in that order. A directory is absent when all three inputs are unset.

use std::ffi::OsStr;
use std::path::PathBuf;

/// The resolved per-user directory roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyaPaths {
    /// Human-authored configuration root.
    pub config_dir: Option<PathBuf>,
    /// Persistent application data root.
    pub data_dir: Option<PathBuf>,
    /// Local application state root.
    pub state_dir: Option<PathBuf>,
    /// Rebuildable cache root.
    pub cache_dir: Option<PathBuf>,
}

impl HyaPaths {
    /// Resolve all four roots from the current process environment.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_env_vars(
            std::env::var_os("HYA_HOME").as_deref(),
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("XDG_DATA_HOME").as_deref(),
            std::env::var_os("XDG_STATE_HOME").as_deref(),
            std::env::var_os("XDG_CACHE_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
    }

    /// Resolve all four roots from explicit environment values, with empty
    /// values treated as unset.
    #[must_use]
    pub fn from_env_vars(
        hya_home: Option<&OsStr>,
        xdg_config_home: Option<&OsStr>,
        xdg_data_home: Option<&OsStr>,
        xdg_state_home: Option<&OsStr>,
        xdg_cache_home: Option<&OsStr>,
        home: Option<&OsStr>,
    ) -> Self {
        Self {
            config_dir: config_dir_from(hya_home, xdg_config_home, home),
            data_dir: data_dir_from(hya_home, xdg_data_home, home),
            state_dir: state_dir_from(hya_home, xdg_state_home, home),
            cache_dir: cache_dir_from(hya_home, xdg_cache_home, home),
        }
    }
}

fn resolve(
    hya_home: Option<&OsStr>,
    xdg_home: Option<&OsStr>,
    home: Option<&OsStr>,
    bucket: &str,
    default: &str,
) -> Option<PathBuf> {
    if let Some(root) = hya_home.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(root).join(bucket));
    }
    if let Some(root) = xdg_home.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(root).join("hya"));
    }
    home.filter(|v| !v.is_empty())
        .map(|root| PathBuf::from(root).join(default))
}

/// Resolve the config root from `HYA_HOME`, `XDG_CONFIG_HOME`, and `HOME`.
#[must_use]
pub fn config_dir() -> Option<PathBuf> {
    config_dir_from(
        std::env::var_os("HYA_HOME").as_deref(),
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Resolve the config root from explicit `HYA_HOME`, `XDG_CONFIG_HOME`,
/// and `HOME` values, in that order.
#[must_use]
pub fn config_dir_from(
    hya_home: Option<&OsStr>,
    xdg_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    resolve(hya_home, xdg_home, home, "config", ".config/hya")
}

/// Resolve the data root from `HYA_HOME`, `XDG_DATA_HOME`, and `HOME`.
#[must_use]
pub fn data_dir() -> Option<PathBuf> {
    data_dir_from(
        std::env::var_os("HYA_HOME").as_deref(),
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Resolve the data root from explicit `HYA_HOME`, `XDG_DATA_HOME`,
/// and `HOME` values, in that order.
#[must_use]
pub fn data_dir_from(
    hya_home: Option<&OsStr>,
    xdg_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    resolve(hya_home, xdg_home, home, "data", ".local/share/hya")
}

/// Resolve the state root from `HYA_HOME`, `XDG_STATE_HOME`, and `HOME`.
#[must_use]
pub fn state_dir() -> Option<PathBuf> {
    state_dir_from(
        std::env::var_os("HYA_HOME").as_deref(),
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Resolve the state root from explicit `HYA_HOME`, `XDG_STATE_HOME`,
/// and `HOME` values, in that order.
#[must_use]
pub fn state_dir_from(
    hya_home: Option<&OsStr>,
    xdg_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    resolve(hya_home, xdg_home, home, "state", ".local/state/hya")
}

/// Resolve the cache root from `HYA_HOME`, `XDG_CACHE_HOME`, and `HOME`.
#[must_use]
pub fn cache_dir() -> Option<PathBuf> {
    cache_dir_from(
        std::env::var_os("HYA_HOME").as_deref(),
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Resolve the cache root from explicit `HYA_HOME`, `XDG_CACHE_HOME`,
/// and `HOME` values, in that order.
#[must_use]
pub fn cache_dir_from(
    hya_home: Option<&OsStr>,
    xdg_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    resolve(hya_home, xdg_home, home, "cache", ".cache/hya")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_each_bucket_with_the_same_precedence() {
        let env = |value: &'static str| Some(OsStr::new(value));
        for (hya, xdg, home, expected) in [
            (
                env("/isolated"),
                [env("/cfg"), env("/data"), env("/state"), env("/cache")],
                env("/home/u"),
                [
                    Some("/isolated/config"),
                    Some("/isolated/data"),
                    Some("/isolated/state"),
                    Some("/isolated/cache"),
                ],
            ),
            (
                env(""),
                [env("/cfg"), env("/data"), env("/state"), env("/cache")],
                None,
                [
                    Some("/cfg/hya"),
                    Some("/data/hya"),
                    Some("/state/hya"),
                    Some("/cache/hya"),
                ],
            ),
            (
                None,
                [env(""); 4],
                env("/home/u"),
                [
                    Some("/home/u/.config/hya"),
                    Some("/home/u/.local/share/hya"),
                    Some("/home/u/.local/state/hya"),
                    Some("/home/u/.cache/hya"),
                ],
            ),
            (env(""), [None; 4], env(""), [None; 4]),
        ] {
            let paths = HyaPaths::from_env_vars(hya, xdg[0], xdg[1], xdg[2], xdg[3], home);
            assert_eq!(
                [
                    paths.config_dir,
                    paths.data_dir,
                    paths.state_dir,
                    paths.cache_dir
                ],
                expected.map(|path| path.map(PathBuf::from)),
            );
        }
    }
}
