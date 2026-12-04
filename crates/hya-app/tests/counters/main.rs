//! Tests that read process-global counters (the SQLite statement trace, the
//! request phase counters, and a counting allocator) run in their own process,
//! one at a time.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod params_only_cache;
mod perf_gate;

async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}
