# 0.59.1

## Changes

- **Hardened 0.59.0 throughput and concurrency claims.**
  - Provably read-only `bash` commands now take shared reservations and skip git snapshots and turn holds, and non-barrier exclusive tool reservations (undeclared MCP network and process tools) are scoped instead of serializing the whole process.
  - Raised default stream governor tiers so standard multi-core hosts admit 200+ concurrent subagents, and descendant waits at the default timeout keep their queue slot instead of failing with `Overloaded`.
  - Replaced the process-wide scoped-grant mutation lock with per-session locks, allowed concurrent session folds during durable publication, reused incremental projection deltas, and kept the 75% WAL watermark non-blocking while room remains.
  - Extended `bench_pipeline`, `bench_e2e_server`, and `scripts/bench-stress.py` to reproduce the 5k TPS, tool-calling, and 200-subagent claims.
- **Fast `hya bundle list`.**
  - Bundle listings (`hya bundle list`, `search`, the `remove` confirmation, and `GET /v2/bundles`) read a display-only listing cache (migration 0005) instead of decompressing and re-verifying every signed archive; warm runs drop from ~1.3 s to ~4 ms. Trust verification and install paths never read this cache.
- **CI actions moved to Node 24 releases.**
