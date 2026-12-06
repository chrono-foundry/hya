# 0.59.0

## Changes

- **Accelerated official bundle profile installation and hardened verification.**
  - Rewrote prepared bundle digest and base64 content validation to stream without large temporary allocations, and cached `BundleVerifier` per effective trusted-root digest across multi-bundle installs.
  - Added single-transaction batch registry planning and commits, per-database durable externalized signed archives (`bundles/archives/<sha256>.hyabundle`) coordinated by a cross-process archive lock, and post-commit WAL truncation while keeping `SqliteSynchronous::Full` and full cryptographic SQL-tamper resistance.
  - Parallelized registry manifest prefetch, LPT archive + `.sigstore.json` downloads, and verification, added a content-addressed artifact download cache (configurable via `HYA_REGISTRY_NO_CACHE`), deferred native `.so` publication until after commit, and hardened cold native v3 library loads with `O_NOFOLLOW` SHA-256 verification and per-digest cold-init serialization.
- **~10x smaller release artifacts and runtime provisioning.**
  - Switched host release archives to `.tar.xz` with hybrid `-Oz` compilation and moved pinned Bun and `@opentui/core` native libraries out of the archive into SHA-256-verified installer provisioning (`scripts/hya-install.sh`) reused offline across `hya update` upgrades.
- **High-throughput store, transport, runtime, and TUI performance.**
  - Optimized event store write/read paths, transport streaming, runtime concurrency, and TUI rendering for high-TPS multi-agent workloads (5k TPS and 200+ concurrent subagents).
- **CI acceleration and brand refresh.**
  - Accelerated Rust, ABI v3, frontend/TUI, docs, and workflow CI pipelines.
  - Updated Hya cat branding, Doto wordmark, and social preview assets.
