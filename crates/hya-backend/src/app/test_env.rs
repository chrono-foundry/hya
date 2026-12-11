//! One gate for unit tests that read or change process environment and cwd.

#![allow(clippy::unwrap_used)]

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

static ENV_LOCK: RwLock<()> = RwLock::new(());

/// Runs before `main` in the unit-test binary, so no test fetches the remote
/// model catalogs (models.dev, LiteLLM) by default. Child processes inherit it.
/// A test that needs a cached catalog removes the variable under [`EnvGuard`].
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
static DISABLE_MODELS_FETCH: extern "C" fn() = {
    extern "C" fn init() {
        // SAFETY: no other thread exists before `main`.
        unsafe { std::env::set_var("HYA_DISABLE_MODELS_FETCH", "1") };
    }
    init
};

pub(crate) struct StableEnvGuard {
    _lock: RwLockReadGuard<'static, ()>,
}

impl StableEnvGuard {
    pub fn new() -> Self {
        Self {
            _lock: ENV_LOCK
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        }
    }
}

pub(crate) struct EnvGuard {
    _lock: RwLockWriteGuard<'static, ()>,
    saved: Vec<(String, Option<OsString>)>,
    current_dir: Option<PathBuf>,
}

impl EnvGuard {
    pub fn new() -> Self {
        Self {
            _lock: ENV_LOCK
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            saved: Vec::new(),
            current_dir: None,
        }
    }

    fn save(&mut self, name: &str) {
        if !self.saved.iter().any(|(key, _)| key == name) {
            self.saved.push((name.to_string(), std::env::var_os(name)));
        }
    }

    pub fn set(&mut self, name: &str, value: impl AsRef<OsStr>) {
        self.save(name);
        unsafe { std::env::set_var(name, value) };
    }

    #[allow(dead_code)]
    pub(crate) fn remove(&mut self, name: &str) {
        self.save(name);
        unsafe { std::env::remove_var(name) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        if let Some(cwd) = &self.current_dir {
            std::env::set_current_dir(cwd).unwrap();
        }
        for (name, previous) in self.saved.iter().rev() {
            match previous {
                Some(value) => unsafe { std::env::set_var(name, value) },
                None => unsafe { std::env::remove_var(name) },
            }
        }
    }
}
