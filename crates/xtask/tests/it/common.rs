//! Shared helpers for the `xtask` integration tests.

/// Resolve the `xtask` binary path, preferring nextest's runtime-remapped
/// `NEXTEST_BIN_EXE_xtask` so archived test runs work across directories.
pub fn xtask_bin() -> String {
    std::env::var("NEXTEST_BIN_EXE_xtask")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_xtask"))
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_xtask").to_owned())
}
