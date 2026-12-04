//! Runtime-gated copy counters for lifecycle benchmarks (disabled by default).
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(false);
static PROJECTION_CLONES: AtomicU64 = AtomicU64::new(0);
static PROJECTION_CLONE_BYTES: AtomicU64 = AtomicU64::new(0);

/// Enable or disable projection clone counting for lifecycle benchmarks.
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

/// Return whether projection clone counting is currently enabled.
#[inline]
#[must_use]
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Cumulative (projection clones, logical projection bytes copied, mail body bytes copied).
/// Projection bytes use JSON encoded length as a stable payload-size proxy, not heap size.
pub fn snapshot() -> (u64, u64, u64) {
    (
        PROJECTION_CLONES.load(Ordering::Relaxed),
        PROJECTION_CLONE_BYTES.load(Ordering::Relaxed),
        0,
    )
}

#[cold]
pub(crate) fn projection_clone(projection: &crate::domain::Projection) {
    struct Bytes(u64);
    impl std::io::Write for Bytes {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len() as u64;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut bytes = Bytes(0);
    // Projection serialization is infallible and the counting writer never fails.
    if let Err(error) = serde_json::to_writer(&mut bytes, projection) {
        panic!("benchmark projection encoding: {error}");
    }
    PROJECTION_CLONES.fetch_add(1, Ordering::Relaxed);
    PROJECTION_CLONE_BYTES.fetch_add(bytes.0, Ordering::Relaxed);
}

/// Phase timers for the perf-verify experiments (bench-gated; no-ops when disabled).
pub mod phase {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Instant;

    static ENABLED: AtomicBool = AtomicBool::new(false);

    /// Enable phase timing independently of the copy counters.
    pub fn set_enabled(enabled: bool) {
        ENABLED.store(enabled, Ordering::Relaxed);
    }

    /// Phase names, indexed by the constants below.
    pub const NAMES: [&str; 13] = [
        "permission",
        "execute",
        "file_capture",
        "emit_result",
        "submit",
        "sqlite_tx",
        "cache_apply",
        "fold_locked",
        "read_projection",
        "msgs_rebuild",
        "token_estimate",
        "request_hash",
        "model_attempt",
    ];
    /// Tool-call permission resolve and authorize.
    pub const PERMISSION: usize = 0;
    /// `Tool::execute`.
    pub const EXECUTE: usize = 1;
    /// File capture before and after the tool.
    pub const FILE_CAPTURE: usize = 2;
    /// Tool result emission (persist + publish).
    pub const EMIT_RESULT: usize = 3;
    /// Write-queue submit until acknowledged.
    pub const SUBMIT: usize = 4;
    /// One writer transaction on disk.
    pub const SQLITE_TX: usize = 5;
    /// Projection-cache apply of a committed write group.
    pub const CACHE_APPLY: usize = 6;
    /// Time with the queue mutex held to capture a projection fold fence.
    pub const FOLD_LOCKED: usize = 7;
    /// Whole cached projection read.
    pub const READ_PROJECTION: usize = 8;
    /// `projection_to_messages`.
    pub const MSGS_REBUILD: usize = 9;
    /// Final request validation and uncached rewrite token accounting.
    pub const TOKEN_ESTIMATE: usize = 10;
    /// `request_sha256`.
    pub const REQUEST_HASH: usize = 11;
    /// One model candidate attempt, including its request clone and stream.
    pub const MODEL_ATTEMPT: usize = 12;

    static NANOS: [AtomicU64; 13] = [const { AtomicU64::new(0) }; 13];
    static CALLS: [AtomicU64; 13] = [const { AtomicU64::new(0) }; 13];

    /// Start a timer when bench counting is enabled.
    #[inline]
    #[must_use]
    pub fn start() -> Option<Instant> {
        ENABLED.load(Ordering::Relaxed).then(Instant::now)
    }

    #[cold]
    #[inline(never)]
    fn record_elapsed(phase: usize, started: Instant) {
        let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        NANOS[phase].fetch_add(nanos, Ordering::Relaxed);
        CALLS[phase].fetch_add(1, Ordering::Relaxed);
    }

    /// Add the time since `started` to `phase`.
    #[inline]
    pub fn end(phase: usize, started: Option<Instant>) {
        if let Some(started) = started {
            record_elapsed(phase, started);
        }
    }

    /// Counter names, indexed by the constants below.
    pub const COUNTER_NAMES: [&str; 8] = [
        "cache_miss",
        "snapshot_bytes",
        "rows",
        "row_bytes",
        "request_hash_prefix_hits",
        "request_token_full_scans",
        "admitted_input_tokens",
        "wire_body_serializations",
    ];
    /// Projection read found no cached base.
    pub const CACHE_MISS: usize = 0;
    /// Durable snapshot payload bytes decoded.
    pub const SNAPSHOT_BYTES: usize = 1;
    /// Event rows decoded by projection folds.
    pub const ROWS: usize = 2;
    /// Payload bytes of those rows.
    pub const ROW_BYTES: usize = 3;

    /// Request hashes that reuse a checkpoint containing at least one message.
    pub const REQUEST_HASH_PREFIX_HITS: usize = 4;
    /// Candidate context estimates that tokenize the full history.
    pub const REQUEST_TOKEN_FULL_SCANS: usize = 5;
    /// Input token estimates summed over candidate context checks.
    pub const ADMITTED_INPUT_TOKENS: usize = 6;

    /// Completed HTTP request bodies serialized, before any transport attempts.
    pub const WIRE_BODY_SERIALIZATIONS: usize = 7;

    static COUNTERS: [AtomicU64; COUNTER_NAMES.len()] =
        [const { AtomicU64::new(0) }; COUNTER_NAMES.len()];

    /// Add `value` to `counter` when phase timing is enabled.
    #[inline]
    pub fn count(counter: usize, value: u64) {
        if ENABLED.load(Ordering::Relaxed) {
            COUNTERS[counter].fetch_add(value, Ordering::Relaxed);
        }
    }

    /// Cumulative counters.
    #[must_use]
    pub fn counters() -> [u64; COUNTER_NAMES.len()] {
        std::array::from_fn(|i| COUNTERS[i].load(Ordering::Relaxed))
    }

    /// Drop guard that records the time until drop to a phase.
    pub struct Timer(usize, Option<Instant>);

    impl Timer {
        /// Start timing `phase`.
        #[inline]
        #[must_use]
        pub fn new(phase: usize) -> Self {
            Self(phase, start())
        }
    }

    impl Drop for Timer {
        #[inline]
        fn drop(&mut self) {
            end(self.0, self.1);
        }
    }

    /// Cumulative (calls, nanoseconds) per phase.
    #[must_use]
    pub fn snapshot() -> [(u64, u64); 13] {
        std::array::from_fn(|i| {
            (
                CALLS[i].load(Ordering::Relaxed),
                NANOS[i].load(Ordering::Relaxed),
            )
        })
    }
}
