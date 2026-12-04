//! `hya` binary entry point. The CLI lives in the `hya_backend` library so the
//! release build optimizes it in parallel with the workspace crates instead of
//! after them, ahead of the final whole-program LTO.

fn main() -> anyhow::Result<()> {
    hya_backend::cli_main()
}
