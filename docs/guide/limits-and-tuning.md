# Limits and Tuning

Hya bounds each stage that can accumulate work. The writer groups SQLite
transactions and reserves capacity for interactive updates. Step and stream
admission bound model work by session depth. The parallel tool scheduler
overlaps compatible effects, and grouped permission prompts let a user
answer related asks together. The projection cache budgets heap bytes,
catalog scopes reclaim idle overlays, and the SQLite checkpointer limits
WAL growth when readers delay reclamation.

## Capacity and overload

- **Turns and streams.** Prompt and command `CreateTurn` reserve a first
  step or a place in its depth's waiting queue synchronously, before admitting
  the turn. A full step pool and queue return HTTP 429 or gRPC
  `RESOURCE_EXHAUSTED`, with wire error code `overloaded`. Stream admission
  happens when the turn reaches the provider. Step and stream waiters have
  separate queues per depth. With `queue_capacity = 0`, a full pool rejects
  immediately. A nonzero queue trades a bounded wait for fewer immediate
  rejections. A shell turn acquires its step asynchronously.
- **Interactive reserve.** HTTP and gRPC share 32 reserved request slots
  for turn cancellation (`Turn.CancelTurn`), single and grouped interaction replies, and
  permission-mode-only updates. These handlers use reserved SQLite reader
  capacity. Permission-mode writes use a separate writer lane with four
  batches and 64 KiB of budget. Bulk turn load cannot consume these reserves.
  If interactive callers fill their own request reserve, they receive
  `unavailable`. The grouped permission wire interface is
  `Interactions.RespondInteraction` with a `permissionGroup` reply and
  `Interactions.ListInteractionMembers` for paging the group.
- **Writer and WAL.** The file-backed `WriteQueue` accepts up to 256
  ordinary batches and charges up to 8 MiB for queued event JSON and blobs.
  An oversized batch occupies the entire bulk byte budget. Successful
  healthy acknowledgements follow commit. The checkpointer signals passive
  checkpoints in 32 MiB increments and lets writes proceed at three quarters
  of the 256 MiB ceiling while room remains. The writer's SQLite VFS caps WAL
  writes, including writes before commit, and releases SQLite locks between
  checkpoint retries at the physical cap. Long readers can still delay
  truncation.
  On a storage fault, ordinary appends can be acknowledged in RAM within the
  queue's limits and replayed to SQLite when the writer recovers. Guarded
  durable operations still require storage. An abrupt exit can lose
  uncommitted RAM acknowledgements. A graceful exit reports unpersisted
  rows and bytes if it cannot drain the queue.
- **Projection cache.** The 1.5 GiB default covers estimated heap occupancy,
  including older shared versions still held by readers. Session cost
  depends on the retained transcript and bundle state.
  Idle entries are evicted in LRU order. When pinned plus retained bytes
  reach 90% of the budget, new turns can return `overloaded`. A spill can
  persist a committed projection snapshot and reclaim its in-memory
  representation so later reads can reload it. Spill is distinct from
  retrying degraded appends.
- **Catalog scope cache.** `RuntimeRegistry` keeps separate Directory and
  Project overlay tiers. Reference-counted leases pin active scopes.
  Reclaim evicts oldest idle overlays by tier capacity or idle TTL after
  their last lease ends. Pinned scopes can temporarily exceed the caps.
  Evicting an idle Project releases its owned sidecars.

## Configuration and worked examples

Apply these settings to the backend's `config.toml` and restart the
affected daemon. A standalone profile can override
`projection_cache_budget_bytes` and `catalog_scopes`. Use the base config
for `[admission]`. Omitted keys inherit the host defaults below.

```toml
schema_version = 3
projection_cache_budget_bytes = 1610612736

[catalog_scopes]
directory_max = 1024
project_max = 32
idle_ttl_secs = 1800

[admission]
session_tools = 32
queue_capacity = 4096
wait_timeout_ms = 30000
```

Each admission array is ordered by session depth, from root through
grandchild. The host sizes the two descendant tiers using the number of
logical CPUs available to the daemon, including its CPU affinity or quota.
Here `clamp(x, lo, hi)` bounds `x` to the inclusive range.

| Resource | Depth 0 | Depth 1 | Depth 2 |
| --- | ---: | --- | --- |
| Streams | 64 | `clamp(16 × CPUs, 200, 256)` | `clamp(8 × CPUs, 64, 128)` |
| Steps | 128 | `clamp(24 × CPUs, 400, 512)` | `clamp(12 × CPUs, 128, 256)` |
| Tools | 128 | `clamp(24 × CPUs, 400, 512)` | `clamp(16 × CPUs, 128, 256)` |

The host allows at least 200 depth-1 provider streams and 400 depth-1 steps
by default (reaching 256 streams and 512 steps at 16 or more available
CPUs). At the default `wait_timeout_ms = 30000`, queued depth-1 and depth-2
descendant waits retain their queue slots past 30 seconds until admitted or
cancelled; setting a non-default `wait_timeout_ms` enforces that deadline on
all depths. Check the matching step cap and provider capacity before
comparing runs.

### Configuration interface

All fields in this table are optional. The type column gives the Rust
deserialization type for each value.

| Key | Rust type | Resolved default | Contract |
| --- | --- | --- | --- |
| `projection_cache_budget_bytes` | `Option<NonZeroUsize>` | `1610612736` | Estimated cached projection bytes. |
| `catalog_scopes.directory_max` | `Option<usize>` | `max` if set, otherwise `1024` | Retained Directory overlays. |
| `catalog_scopes.project_max` | `Option<usize>` | `max` if set, otherwise `32` | Retained Project overlays. |
| `catalog_scopes.max` | `Option<usize>` | Omitted | Legacy capacity for either tier without a specific override. |
| `catalog_scopes.idle_ttl_secs` | `Option<u64>` | `1800` | Seconds since final lease release. Zero expires idle overlays at the next eviction pass. |
| `admission.streams` | `Option<[NonZeroU32; 3]>` | CPU-scaled table above | Provider streams at depths 0, 1, and 2. Explicit values take precedence over the bundle startup stream policy. |
| `admission.steps` | `Option<[NonZeroU32; 3]>` | CPU-scaled table above | Steps, including request preparation and tool execution, at the same three depths. |
| `admission.tools` | `Option<[NonZeroU32; 3]>` | CPU-scaled table above | Concurrent leaf tool permits at those depths. |
| `admission.session_tools` | `Option<NonZeroU32>` | `32` | Per-session leaf tool cap, also bounded by its depth's tool capacity. |
| `admission.queue_capacity` | `Option<u32>` | `4096` | Waiting slots per depth in each of the step and stream queues. |
| `admission.wait_timeout_ms` | `Option<NonZeroU32>` | `30000` | Maximum wait in milliseconds for root permits (and for all depths when set to a non-default value; at the default `30000`, descendant waits keep their queue slot until admitted or cancelled). |
| `mcp.<server>.timeout_ms` | `Option<u64>` | `30000` | Per-call deadline for a configured MCP server. |
| `plugins.<id>.timeout_ms` | `Option<u64>` | `30000` | Per-call deadline for a configured sidecar plugin. |

A bundle granted [ABI v3 StreamGovernor](../extend/native-v3-hooks.md#stream-governor)
can request a stream policy at startup. Setting `admission.streams`
explicitly makes the host's configured tiers take precedence. The host
acquires and releases model permits locally.

The parallel tool scheduler uses the tool caps above and the
[effects contract](../extend/native-v3-tools.md) to order conflicting
operations. Independent reads and disjoint writes can overlap. With
read-only shell classification, recognized read-only `bash` commands
such as `echo ok` can overlap in a shared workspace, while potentially
mutating commands reserve affected workspace paths. Scoped reservations
for external tools with undeclared effects keep conflicting calls
serialized within their scope and let independent sessions progress.
Builds with the conservative scheduler reserve the workspace even for
read-only shell commands and can serialize undeclared external calls
across sessions. Use the `bash` and `mcp` profiles below to verify the
behavior of the build under test.

Several limits are set in Rust. The writer's `WriteQueueConfig` exposes
`max_queue_ops: NonZeroU16` and `max_queue_bytes: NonZeroU32` to store
embedders via `SessionStore::connect_with_write_queue_config`. The daemon
uses the defaults. The WAL ceiling, checkpointer thresholds, interactive
reserves, and child RPC admission caps have no TOML keys. MCP and sidecar
connections allow 64 ordinary in-flight requests, with request IDs matching
out-of-order replies. Initialize and shutdown bypass ordinary admission,
as do nested calls originating from a validated reverse-RPC handler.
The HTTP provider pool uses 16 shards with 80 request slots each, for
1,280 slots per route and 2,048 across routes in a process. Shards share
TLS configuration, and each shard allows one connection setup at a time.
The pool size and TLS sharing have no TOML controls.

For terminal handoffs in the ABI v3 `hya/multi-agent` bundle, move a saved
`summary_max_tokens` override from the `hya/compaction` settings into
`bundles/hya/multi-agent.toml` beside the base configuration. The bundle
reads the value as a `u32` at startup, from the top level or from
`[compaction]` when present. The default is `4096`.
A valid `HYA_COMPACTION_SUMMARY_MAX_TOKENS` environment value wins.

```toml
[compaction]
summary_max_tokens = 2048
```

See the [configuration reference](../reference/configuration.md) for file
layering and the rest of the host configuration.

## Health, diagnostics, and benchmark counters

`GET /v2/health` and gRPC `hya.v2.Process/GetHealth` return
`GetHealthResponse` with `ok: bool` and `version: string`. Shutdown
returns `unavailable`. Health reports process liveness. Queue and pool telemetry is available
through the Rust diagnostics below. Rust callers can read
`SessionStore::health()` for `StoreHealth::Healthy` or
`StoreHealth::Degraded { reason }`. That is separate from process liveness.
The names below belong to in-process Rust diagnostics and load reports.

The stream loop coalesces text, reasoning, and tool input deltas by part on
a 17 ms cadence. Part and step boundaries may flush pending text and
reasoning fragments. The complete tool request carries its input.

| Area | Source and exact names | Meaning |
| --- | --- | --- |
| WriteQueue | `SessionStore::write_queue_metrics()` → `depth`, `queued_bytes`, `charged_bytes`, `last_wait`, `writer_groups`, `degraded` | Batches across both lanes including active writes, actual and charged bytes, most recent queue wait, completed writer groups, and current degraded state. The snapshot is available for a file-backed read-write store. |
| WAL and commit progress | E2E `resources.peak_wal_bytes`, `resources.max_commit_progress_gap_ms` | Peak sampled WAL size and longest observed interval without new committed events, including startup and drain to turn completion. |
| Projection cache | `SessionStore::projection_cache_bytes()`, `SessionStore::projection_cache_under_pressure()` | Estimated resident cache bytes and the pinned high-water condition. Spill failures can appear as debug messages `projection spill snapshot not encoded` or `projection spill snapshot not persisted`. No exported spill or eviction count. |
| Stream governor | `SessionEngine::stream_governor_metrics()` → `streams`, `steps`, `tools` per depth, each with `active`, `queue_depth`, `admitted`, `queued`, `rejected`, `timed_out`, `wait_micros`, `max_wait_micros` | Permits and queue slots in use, cumulative admission counts, and cumulative and maximum completed wait in microseconds. Rejected includes timeouts. |
| Live deltas and resync | E2E `sse.foreground_resyncs`, `sse.global_resyncs`, and `sse.*_latency` | Resync frames observed by each subscriber and p99 latency from provider emission to subscriber receipt. A resync tells the subscriber to catch up from the durable log. |
| Active descendants | E2E `throughput.peak_simultaneously_active_descendant_sessions` | Peak overlap of descendant provider streams. Queued turns and pre-created sessions contribute zero. |

## Running the benchmarks

Run from the repository root on Linux with Rust, Python 3, and Bun.
The orchestrator builds optimized examples and a matching `hya` binary,
raises the soft file descriptor limit toward 4096, and records its
effective value in the report.

```sh
python3 scripts/bench-stress.py --out /tmp/hya-bench.json
python3 scripts/bench-stress.py --compare /tmp/hya-before.json /tmp/hya-bench.json
```

To run an individual case, build `hya` and use the example commands below.
The orchestrator sets `CARGO_PROFILE_RELEASE_OPT_LEVEL=2`,
`CARGO_PROFILE_RELEASE_LTO=thin`, and
`CARGO_PROFILE_RELEASE_CODEGEN_UNITS=4` for all release artifacts.
Use the same profile and CPU allocation when comparing runs.

```sh
ulimit -n 4096
cargo build --release -p hya-backend --bin hya
cargo run --release -p hya-backend --example bench_pipeline -- --tokens-per-frame 1 --json
cargo run --release -p hya-e2e --example bench_e2e_server -- \
  --hya-bin target/release/hya --profile frames --tokens-per-frame 1 --tps 5000 --duration-secs 5 --json
cargo run --release -p hya-e2e --example bench_e2e_server -- \
  --hya-bin target/release/hya --profile bash --json
cargo run --release -p hya-e2e --example bench_e2e_server -- \
  --hya-bin target/release/hya --profile storm --subagents 200 --child-stream-secs 30 --duration-secs 30 --timeout-secs 80 --json
```

- **Frames.** The orchestrator runs `frames` at 50 and 1 token per upstream
  SSE frame on one root stream, with tools and descendants disabled.
  `frame_stream` reports offered, emitted, and delivered logical tokens
  alongside the upstream frame count. It divides by the longer of the
  scheduled stream interval and the observed producer emission interval.
  The report also gives the whole-run rate in `throughput`, which includes
  submission and turn completion. The SSE p99 samples use a timestamp in
  each upstream text frame, including when the host coalesces frames on
  delivery.
- **Tools.** Run `--profile read`, `--profile bash`, and `--profile mcp`
  separately. Each drives 16 independent root sessions. The read and shell
  sessions share a workspace. The MCP sessions use independent workspaces
  with a local stdio echo tool that advertises no effects. The tool rate
  uses successful results observed in SQLite divided by elapsed load
  time including in-flight turn drain. The minimum one-second count
  includes each full second of the configured load window. The report
  records p99 from the request event timestamp to observation of the
  committed result, sampled every 50 ms. It counts durable errors and
  overload failures separately from HTTP 429s. The orchestrator requires at least 100
  durable completions per second in each profile.
- **Descendants.** The storm runs one turn per descendant under a busy
  root. The orchestrator sets each descendant's nominal stream duration
  to the load duration so overlap can be measured. The report includes
  completed descendant turns, peak active descendants, overload
  failures, resyncs, peak RSS and sampled open FDs, and the longest
  commit-progress gap observed at 50 ms sampling intervals. Periodic
  title edits are excluded from the commit-progress counter.

Use `--allow-sla-failure` to save a baseline and return success when a
threshold fails. The JSON preserves the failed checks. The
[HT-19 acceptance report](../contributing/perf-baselines/ht19-acceptance.md)
records historical runs of the retired driver and fixture.
