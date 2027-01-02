//! Unified hya release version and per-user directory paths.

pub const VERSION: &str = env!("HYA_BUILD_VERSION");
pub const BACKEND_VERSION: &str = VERSION;
pub const MINIMUM_BACKEND_VERSION: &str = env!("HYA_MINIMUM_BACKEND_VERSION");
pub const ABI_VERSION: &str = env!("HYA_ABI_VERSION");
pub const RUSTC: &str = env!("HYA_RUSTC");
pub const TARGET: &str = env!("HYA_TARGET_TRIPLE");

pub mod handoff;

pub mod paths {
    use std::{
        env::var_os,
        ffi::OsStr,
        path::{Path, PathBuf},
    };

    type OptOs<'a> = Option<&'a OsStr>;
    type OptPath = Option<PathBuf>;

    pub(super) fn resolve(
        h: OptOs,
        x: OptOs,
        w: Option<&Path>,
        u: OptOs,
        bucket: &str,
        dot: &str,
    ) -> OptPath {
        let join = |o: OptOs, s: &str| {
            o.filter(|v| !v.is_empty())
                .map(|r| PathBuf::from(r).join(s))
        };
        join(h, bucket)
            .or_else(|| join(x, "hya"))
            .or_else(|| windows_join(w, bucket))
            .or_else(|| join(u, dot))
    }

    #[cfg(windows)]
    fn windows_join(w: Option<&Path>, bucket: &str) -> OptPath {
        w.filter(|p| !p.as_os_str().is_empty())
            .map(|r| r.join("hya").join(bucket))
    }
    #[cfg(not(windows))]
    fn windows_join(_w: Option<&Path>, _bucket: &str) -> OptPath {
        None
    }

    macro_rules! dir_buckets {
        ($($f:ident $ff:ident $arg:ident $xdg:literal $bucket:literal $dot:literal $win:literal $winsub:literal;)*) => {
            #[derive(Debug, Clone, PartialEq, Eq)]
            pub struct HyaPaths { $(pub $f: OptPath,)* }
            impl HyaPaths {
                pub fn from_env() -> Self { Self { $($f: $f(),)* } }
                pub fn from_env_vars(h: OptOs, $($arg: OptOs,)* u: OptOs) -> Self {
                    Self { $($f: $ff(h, $arg, u),)* }
                }
            }
            $(
                pub fn $f() -> OptPath {
                    let h = var_os("HYA_HOME");
                    let x = var_os($xdg);
                    #[cfg(windows)]
                    let w = var_os($win)
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                        .or_else(|| {
                            var_os("USERPROFILE")
                                .filter(|v| !v.is_empty())
                                .map(|u| PathBuf::from(u).join("AppData").join($winsub))
                        });
                    #[cfg(not(windows))]
                    let w: OptPath = None;
                    let u = var_os("HOME");
                    resolve(h.as_deref(), x.as_deref(), w.as_deref(), u.as_deref(), $bucket, $dot)
                }
                pub fn $ff(h: OptOs, x: OptOs, u: OptOs) -> OptPath { resolve(h, x, None, u, $bucket, $dot) }
            )*
        };
    }

    pub fn bundle_dir() -> PathBuf {
        data_dir()
            .unwrap_or_else(|| PathBuf::from(".local/share/hya"))
            .join("bundles")
    }

    dir_buckets! {
        config_dir config_dir_from c "XDG_CONFIG_HOME" "config" ".config/hya" "APPDATA" "Roaming";
        data_dir data_dir_from d "XDG_DATA_HOME" "data" ".local/share/hya" "LOCALAPPDATA" "Local";
        state_dir state_dir_from s "XDG_STATE_HOME" "state" ".local/state/hya" "LOCALAPPDATA" "Local";
        cache_dir cache_dir_from k "XDG_CACHE_HOME" "cache" ".cache/hya" "LOCALAPPDATA" "Local";
    }
}

#[cfg(test)]
mod tests {
    use super::paths::*;
    use std::{ffi::OsStr, path::PathBuf};

    #[test]
    fn resolves_each_bucket_with_the_same_precedence() {
        let e = |v: &'static str| Some(OsStr::new(v));
        for (h, x, u, exp) in [
            (
                e("/iso"),
                [e("/c"), e("/d"), e("/s"), e("/k")],
                e("/u"),
                [
                    Some("/iso/config"),
                    Some("/iso/data"),
                    Some("/iso/state"),
                    Some("/iso/cache"),
                ],
            ),
            (
                e(""),
                [e("/c"), e("/d"), e("/s"), e("/k")],
                None,
                [
                    Some("/c/hya"),
                    Some("/d/hya"),
                    Some("/s/hya"),
                    Some("/k/hya"),
                ],
            ),
            (
                None,
                [e(""); 4],
                e("/u"),
                [
                    Some("/u/.config/hya"),
                    Some("/u/.local/share/hya"),
                    Some("/u/.local/state/hya"),
                    Some("/u/.cache/hya"),
                ],
            ),
            (e(""), [None; 4], e(""), [None; 4]),
        ] {
            let p = HyaPaths::from_env_vars(h, x[0], x[1], x[2], x[3], u);
            assert_eq!(
                [p.config_dir, p.data_dir, p.state_dir, p.cache_dir],
                exp.map(|s| s.map(PathBuf::from))
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_root_comes_after_overrides_and_before_home() {
        let e = |v: &'static str| Some(OsStr::new(v));
        let w = std::path::Path::new(r"C:\Users\u\AppData\Roaming");
        assert_eq!(
            resolve(
                e("/iso"),
                e("/c"),
                Some(w),
                e("/u"),
                "config",
                ".config/hya"
            ),
            Some(PathBuf::from("/iso/config"))
        );
        assert_eq!(
            resolve(None, e("/c"), Some(w), e("/u"), "config", ".config/hya"),
            Some(PathBuf::from("/c/hya"))
        );
        assert_eq!(
            resolve(None, None, Some(w), e("/u"), "config", ".config/hya"),
            Some(w.join("hya").join("config"))
        );
        assert_eq!(
            resolve(None, None, None, e("/u"), "config", ".config/hya"),
            Some(PathBuf::from("/u/.config/hya"))
        );
    }
}
