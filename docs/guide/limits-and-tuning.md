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
  checkpoints in 4 MiB increments and attempts a truncate under pressure or
  at three quarters of the 256 MiB ceiling. The writer's SQLite VFS caps WAL
  writes, including writes before commit. Long readers can delay truncation.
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
for `[admission]`, or pass a TOML overlay to the benchmark driver's
`--config-overlay`.

These are the resolved host defaults. You can omit the table and keys to
inherit them.

```toml
schema_version = 3
projection_cache_budget_bytes = 1610612736

[catalog_scopes]
directory_max = 1024
project_max = 32
idle_ttl_secs = 1800

[admission]
streams = [28, 50, 50]
steps = [56, 100, 100]
tools = [28, 50, 50]
session_tools = 8
queue_capacity = 1024
wait_timeout_ms = 30000
```

For the measured 1,000-stream target, use the following settings from
`scripts/ht19-overlays/target.toml`. Add `schema_version = 3` before any
table if saving this as a standalone base config. The tier split reserves
900 root, 50 child, and 50 grandchild streams. The tool caps allow the
benchmark's 2,560 independent root reads in one step. The upstream must
support the resulting request rate and concurrent HTTP/2 streams.

```toml
projection_cache_budget_bytes = 1610612736

[admission]
streams = [900, 50, 50]
steps = [900, 50, 50]
tools = [2560, 50, 50]
session_tools = 2560
queue_capacity = 128
wait_timeout_ms = 10000
```

For the 512 MiB soak overlay, use the same admission values and set
`projection_cache_budget_bytes = 536870912` at the top level. The soak
drives 450 root, 25 child, and 25 grandchild streams against those caps
while rotating sessions. The overload overlay retains the target caps
and sets `queue_capacity = 0`.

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
| `admission.streams` | `Option<[NonZeroU32; 3]>` | `[28, 50, 50]` | Provider streams at depths 0, 1, and 2. Explicit values take precedence over the bundle startup stream policy. |
| `admission.steps` | `Option<[NonZeroU32; 3]>` | `[56, 100, 100]` | Steps, including request preparation and tool execution, at the same three depths. |
| `admission.tools` | `Option<[NonZeroU32; 3]>` | `[28, 50, 50]` | Concurrent leaf tool permits at those depths. |
| `admission.session_tools` | `Option<NonZeroU32>` | `8` | Per-session leaf tool cap, also bounded by its depth's tool capacity. |
| `admission.queue_capacity` | `Option<u32>` | `1024` | Waiting slots per depth in each of the step and stream queues. |
| `admission.wait_timeout_ms` | `Option<NonZeroU32>` | `30000` | Maximum wait in milliseconds for a step or stream permit. |
| `mcp.<server>.timeout_ms` | `Option<u64>` | `30000` | Per-call deadline for a configured MCP server. |
| `plugins.<id>.timeout_ms` | `Option<u64>` | `30000` | Per-call deadline for a configured sidecar plugin. |

The startup [ABI v3 StreamGovernor control call](../extend/native-v3-hooks.md#stream-governor)
from `hya/multi-agent` requests capacities and reservations of 28, 50,
and 50, with `total_capacity = 128`. The control message's last tier is
open-ended. Supported turn depths in this host are 0–2. The host acquires
and releases model permits locally with zero per-stream FFI crossings.
The parallel scheduler uses the tool caps in the same table and the
[effects contract](../extend/native-v3-tools.md) to order conflicting
operations. Independent reads and disjoint writes can overlap, while
barriers and exclusive calls constrain scheduling.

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
returns `unavailable`. Hya 0.56.0 has no Prometheus scrape route, and
health has no queue or pool telemetry fields. Rust callers can read
`SessionStore::health()` for `StoreHealth::Healthy` or
`StoreHealth::Degraded { reason }`. That is separate from process liveness.
The names below belong to in-process Rust diagnostics and load reports.

The stream loop coalesces text, reasoning, and tool input deltas by part on
a 17 ms cadence. Part and step boundaries may flush pending text and
reasoning fragments. The complete tool request carries its input.

| Area | Source and exact names | Meaning |
| --- | --- | --- |
| WriteQueue | `SessionStore::write_queue_metrics()` → `depth`, `queued_bytes`, `charged_bytes`, `last_wait`, `writer_groups`, `degraded` | Batches across both lanes including active writes, actual and charged bytes, most recent queue wait, completed writer groups, and current degraded state. The snapshot is available for a file-backed read-write store. |
| WAL | Load driver sample `wal_bytes` and summary `max_wal_bytes` | Size of the SQLite WAL file at sampling time and the maximum observed size. No exported truncate count. |
| Projection cache | `SessionStore::projection_cache_bytes()`, `SessionStore::projection_cache_under_pressure()` | Estimated resident cache bytes and the pinned high-water condition. Spill failures can appear as debug messages `projection spill snapshot not encoded` or `projection spill snapshot not persisted`. No exported spill or eviction count. |
| Stream governor | `SessionEngine::stream_governor_metrics()` → `streams`, `steps`, `tools` per depth, each with `active`, `queue_depth`, `admitted`, `queued`, `rejected`, `timed_out`, `wait_micros`, `max_wait_micros` | Permits and queue slots in use, cumulative admission counts, and cumulative and maximum completed wait in microseconds. Rejected includes timeouts. |
| Live deltas and resync | Structural gate `live_text_deltas` and `live_part_appended_frames`. Load report `live_part_appended_frames_max_1s` per session, `subscription_resyncs` and `grpc_resyncs` in the summary. Rust `AppState::gap_fill_requests()` | Counts of emitted engine deltas and wire appends after coalescing, peak appends in a rolling second, and resync frames emitted after lag. A resync tells subscribers to catch up from the durable log. |
| Upstream HTTP | Load report `provider_in_flight` and `peak_active_provider_streams_by_depth` measured by the fixture | Current fixture response bodies and their peak per depth. The host exposes no per-shard occupancy, dial, or TLS counters. |

## Running the benchmarks

From the Hya repository root, build the local release artifacts before
running the release gate or the acceptance harness.

```sh
cargo test -p hya-backend --test counters structural
cargo build --release -p hya-backend -p xtask --features xtask/perf
cargo run -p xtask -- perf-gate --release --hya-bin target/release/hya
```

The structural gate scores deterministic work counters. The release gate
compares optimized whole-process latency, RSS, and delivery budgets.
The signed acceptance harness installs its fixture profile in an isolated
home, then uses it for repeating waves and the rotating soak.

```sh
python3 scripts/ht19-acceptance.py install \
  --registry "$HOME/Projects/hya-registry" \
  --artifacts "$HOME/Projects/hya-bundles/target/ht173-dist" \
  --home .dev/ht19/isolated-home --out .dev/ht19/registry.json

python3 scripts/ht19-acceptance.py repeat --home .dev/ht19/isolated-home \
  --out .dev/ht19/target.json -- --preset target --depth-streams 900 50 50 \
  --config-overlay scripts/ht19-overlays/target.toml --tool-streams 1 \
  --tokens-per-frame 50 --tokens-per-step 125000 --tool-tokens-per-step 50000 \
  --subscribers global --grpc-subscriber --replay-readers 8 --timeout-secs 150

python3 scripts/ht19-acceptance.py soak --home .dev/ht19/isolated-home \
  --duration 300 --out .dev/ht19/soak.json
```

The [HT-19 acceptance report](../contributing/perf-baselines/ht19-acceptance.md)
includes the exact overload, default-governor, interactive, crash recovery,
and durable tool replay commands and their measured verdicts.
