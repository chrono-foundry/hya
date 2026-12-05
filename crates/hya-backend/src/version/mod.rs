//! Unified hya release version and compatibility minimum.

pub mod paths;

/// The unified release version of shipped `hya` (backend, bundles, and TUI/WebUI).
pub const VERSION: &str = env!("HYA_BUILD_VERSION");
/// Alias for [`VERSION`] retained for backend crates.
pub const BACKEND_VERSION: &str = VERSION;

/// The minimum backend version required by the current frontend.
pub const MINIMUM_BACKEND_VERSION: &str = env!("HYA_MINIMUM_BACKEND_VERSION");

/// The independently versioned Native Runtime ABI SemVer from `versions.toml`.
pub const ABI_VERSION: &str = env!("HYA_ABI_VERSION");

/// Compiler used to build the host, also used by the source-build workflow.
pub const RUSTC: &str = env!("HYA_RUSTC");

/// Cargo target triple of the running host.
pub const TARGET: &str = env!("HYA_TARGET_TRIPLE");
