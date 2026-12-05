//! `hya` binary entry point. The CLI lives in the `hya_backend` library so the
//! release build optimizes it in parallel with the workspace crates instead of
//! after them, ahead of the final whole-program LTO.
//!
//! Invoked as `hya-migration` (the release ships that name as a link to `hya`),
//! the binary runs the offline migration CLI instead.

use std::path::Path;
use std::process::{ExitCode, Termination as _};

mod confine;

fn main() -> ExitCode {
    confine::maybe_run();
    let argv0 = std::env::args_os().next().unwrap_or_default();
    if Path::new(&argv0).file_name() == Some("hya-migration".as_ref()) {
        return hya_backend::migration::main();
    }
    hya_backend::cli_main().report()
}
