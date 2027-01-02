fn main() {
    // Windows/MSVC defaults the main thread to a 1 MiB stack (Linux: 8 MiB).
    // The CLI's deep async dispatch futures overflow it in debug builds
    // (observed: `hya bundle list` died with STATUS_STACK_OVERFLOW before
    // reaching its handler). Reserve the Linux-equivalent 8 MiB for the
    // `hya` binary; reserve is virtual, committed on use.
    if std::env::var("CARGO_CFG_WINDOWS").is_ok() {
        match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
            Ok("gnu") => println!("cargo:rustc-link-arg-bins=-Wl,--stack,8388608"),
            _ => println!("cargo:rustc-link-arg-bins=/STACK:8388608"),
        }
    }
}
