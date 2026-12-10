# Concurrency, Limits & Diagnostics

A single Hya daemon can host dozens of open projects, background workflows, and parallel subagent trees at once. Out of the box, Hya bounds every queue, cache, and database lane so heavy background workloads never freeze your interactive terminal or exhaust RAM and disk.

---

## 1. What Hya bounds out of the box

- **Depth-isolated turn & stream admission:** Hya separates model streams, turn steps, and leaf tool permits into three pools by session depth—**Depth 0** (your root sessions), **Depth 1** (direct subagents), and **Depth 2** (grandchild subagents). A 200-subagent fan-out at Depth 1 queues inside its own pool and can never starve a root prompt at Depth 0.
- **Reserved interactive lane:** HTTP and gRPC reserve 32 dedicated request slots plus an isolated SQLite reader/writer lane exclusively for turn cancellation (`Esc`), single and grouped permission replies, and permission-mode switches. Even if bulk turns saturate every worker slot, cancelling a turn or answering an approval prompt stays instantaneous.
- **Projection cache budget (`1.5 GiB` default):** Folded session state stays cached in memory so reads don't replay full event logs. Idle sessions are evicted in LRU order (and committed snapshots can spill to disk); if active pinned sessions exceed 90% of the budget, new turns return `429 overloaded` (`RESOURCE_EXHAUSTED` on gRPC) until memory pressure drops.
- **Catalog scope cache:** Hya caches up to `1,024` lightweight Directory overlays and `32` Project overlays (which may own MCP or bundle sidecar processes), evicting idle overlays after `1,800` seconds (30 minutes) and shutting down their idle sidecars.
- **SQLite WAL ceiling (`256 MiB`):** Background passive checkpoints run every `32 MiB` and cap the write-ahead log at `256 MiB`, preventing long-running sessions or slow readers from growing the WAL file without bound.

### Default admission pools by session depth

Hya sizes Depth 1 and Depth 2 automatically from the logical CPUs available to the daemon (`clamp(x, min, max)`):

| Resource | Depth 0 (Root) | Depth 1 (Subagents) | Depth 2 (Grandchildren) |
| --- | ---: | ---: | ---: |
| **Provider streams** | `64` | `clamp(16 × CPUs, 200, 256)` | `clamp(8 × CPUs, 64, 128)` |
| **Turn steps** | `128` | `clamp(24 × CPUs, 400, 512)` | `clamp(12 × CPUs, 128, 256)` |
| **Concurrent leaf tools** | `128` | `clamp(24 × CPUs, 400, 512)` | `clamp(16 × CPUs, 128, 256)` |

Each session also caps concurrent leaf tools to `32` (`session_tools`), with `4,096` waiting slots per depth (`queue_capacity`) and a `30,000` ms root wait deadline (`wait_timeout_ms`). Read-only tools and non-conflicting workspace edits run in parallel automatically, while mutating calls on overlapping paths serialize safely.

### Storage stalls and durability

One writer task commits every session write to SQLite. If a write makes no commit progress for **2 s**, for example because a backup or a `sqlite3` shell holds the database write lock, the store becomes *degraded*. The writer keeps retrying in the background. Once SQLite accepts writes again and the queue drains, the store is healthy again. While the store is degraded:

| Write | Behaviour |
| --- | --- |
| Ordinary appends: streamed messages, plain tool results, usage records | Acknowledged from memory, so the turn continues. Hya flushes them to disk in order after the stall. |
| Commit of a round's tool calls before the tools run, in turns without a bundle session fence | Waits until the stall clears, then commits. Tools never run before their calls are on disk. The wait ends **10 s** after it starts (5 × the 2 s write timeout) or when you cancel the turn. If the store has not recovered by then, the turn fails with `store is degraded: <reason>`. A commit attempt already blocked on the lock is never abandoned, because it could still commit. Hya waits for it to give up first, so the turn can fail or stop up to one more write timeout (2 s) later. |
| Every other durable write: fenced commits from turns a bundle drives under a session fence, permission decisions and authorized tool results, bundle claim and state changes, administrative transactions | Fails at once with `store is degraded: <reason>`. |

A permanent fault halts the writer instead. Permanent faults are a database file that was moved, replaced, or deleted, and a `COMMIT` whose outcome is unknown. After a halt, every write fails at once with `store is degraded: <reason>`, and nothing waits.

When a command that owns the store exits, Hya waits up to **30 s** for queued writes to reach disk. After a stall it prints `hya: store <path> recovered after storage fault (<reason>); all events persisted` to stderr. If writes were still queued when it exited, it prints `hya: store <path> left <n> event(s) (<bytes> bytes, blobs included) unpersisted at exit: <reason>` instead.

---

## 2. When and how to tune `config.toml`

Most workstations need zero tuning. Adjust `~/.config/hya/config.toml` (and run `hya server restart`) in two main scenarios:

1. **Memory-constrained VMs or containers:** Lower `projection_cache_budget_bytes` (for example to `536870912` for 512 MiB) and shrink `catalog_scopes.project_max` / `idle_ttl_secs` so idle project sidecars exit sooner.
2. **High-concurrency servers or shared CI daemons:** Raise `[admission]` root slots if dozens of independent root sessions run simultaneously, or set `queue_capacity = 0` when callers prefer immediate `429 overloaded` rejections over queueing.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3

# Cap cached session projections at 2 GiB (in bytes)
projection_cache_budget_bytes = 2147483648

# Reclaim idle Project sidecars after 10 minutes and cap retained overlays
[catalog_scopes]
directory_max = 2048
project_max = 16
idle_ttl_secs = 600

# Custom [depth_0, depth_1, depth_2] concurrency pools
[admission]
streams = [128, 256, 128]
steps = [256, 512, 256]
tools = [128, 512, 256]
session_tools = 32
queue_capacity = 4096
wait_timeout_ms = 30000
```

*(Note: `projection_cache_budget_bytes` and `[catalog_scopes]` can also be overridden per environment in `~/.config/hya/profiles/<name>.toml`; set process-wide `[admission]` in your base `config.toml`.)*

### Tuning reference

| Key | Default | What it controls |
| --- | --- | --- |
| `projection_cache_budget_bytes` | `1610612736` (1.5 GiB) | Positive integer byte budget for in-memory session projections. |
| `catalog_scopes.directory_max` | `1024` | Max cached Directory overlays (`0` reclaims idle entries on every sweep). |
| `catalog_scopes.project_max` | `32` | Max cached Project overlays; evicting an idle Project stops its sidecar plugins. |
| `catalog_scopes.idle_ttl_secs` | `1800` | Seconds after the last active session before an overlay becomes eligible for eviction. |
| `admission.streams` | CPU-scaled table above | 3-element array `[d0, d1, d2]` of concurrent upstream model streams. |
| `admission.steps` | CPU-scaled table above | 3-element array `[d0, d1, d2]` of concurrent turn steps (set ≥ `streams` at each depth). |
| `admission.tools` | CPU-scaled table above | 3-element array `[d0, d1, d2]` of concurrent leaf tool executions. |
| `admission.session_tools` | `32` | Max concurrent leaf tools within a single session. |
| `admission.queue_capacity` | `4096` | Waiting slots per depth for steps and streams (`0` fails fast with `overloaded`). |
| `admission.wait_timeout_ms` | `30000` | Max queue wait in milliseconds (at default `30000`, queued subagents at Depth 1–2 keep their slot until admitted or cancelled; setting a custom value enforces a hard deadline across all depths). |
| `mcp.<server>.timeout_ms` | `30000` | Per-request timeout in ms for an MCP server (up to 64 concurrent calls per connection). |
| `plugins.<id>.timeout_ms` | `30000` | Per-request timeout in ms for a JSON-RPC sidecar plugin. |

---

## 3. Health checks & diagnostics

### CLI environment check (`hya doctor`)

Run `hya doctor` (or `hya doctor --json` in monitoring scripts) to validate your configuration syntax, saved provider credentials and OAuth token expiry, active bundle CLI resolution, local daemon status, and Bun frontend availability in one pass:

```sh
hya doctor
hya doctor --json
```

`hya doctor` exits `0` when every subsystem is healthy and `1` (with an actionable `hint` on any failing check) when something needs attention.

### Daemon liveness probe (`/v2/health`)

For `systemd` watchdogs, container orchestrators, or reverse proxies fronting `hya server`, probe `GET /v2/health` (or gRPC `hya.v2.Process/GetHealth`):

```sh
# Against a foreground server on a known port
curl -fsS http://127.0.0.1:8080/v2/health

# Against the local detached daemon discovered via hya server status --json
curl -fsS "$(hya server status --json | jq -r .url)/v2/health"
```

A live server returns `{"ok":true,"version":"..."}` with HTTP `200`, and returns `unavailable` once graceful shutdown begins. Pair health checks with `hya server logs -f` and `hya config validate` whenever troubleshooting startup or overload errors—see [Configuration Reference](../reference/configuration.md) and [Troubleshooting](../reference/troubleshooting.md).
