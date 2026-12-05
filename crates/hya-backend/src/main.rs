//! `hya` binary entry point. The CLI lives in the `hya_backend` library so the
//! release build optimizes it in parallel with the workspace crates instead of
//! after them, ahead of the final whole-program LTO.

use std::process::{ExitCode, Termination as _};

mod confine;

fn main() -> ExitCode {
    confine::maybe_run();
    hya_backend::cli_main().report()
}
