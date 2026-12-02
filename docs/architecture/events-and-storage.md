# Event Model & SQLite Storage

`crates/hya-proto` defines Hya's wire/domain event vocabulary, and `crates/hya-store` persists it in SQLite WAL mode. Together they guarantee that crashes, restarts, and concurrent clients never corrupt or fork session state.

---

## 1. Envelopes, Sequence Numbers & `Projection` (`hya-proto`)

Every event travels inside an `Envelope`:

```rust,ignore
pub struct Envelope {
    pub seq: EventSeq,      // 0 = live transient delta; > 0 = durable SQLite row
    pub ts_millis: u64,
    pub event: Event,
}
```

### Live (`seq = 0`) vs Durable (`seq > 0`)

- **`seq = 0`:** Emitted on the in-memory `EventBus` for token-by-token `TextDelta` / `ReasoningDelta` streaming, `sessionUpdated { busy }`, `projectsUpdated`, `catalogUpdated`, and `serverStopping`. Never written to SQLite and never replayed.
- **`seq > 0`:** Assigned strictly monotonically inside SQLite write transactions. Every `MessageStarted` for an assistant turn is guaranteed a matching terminal `MessageFinished` (even across `SIGINT`, daemon shutdown, or next-boot crash recovery).

The first live subscriber allocates the `EventBus` ring. A subscription receives subsequent envelopes, and clients can replay durable envelopes from SQLite.

### Live session and Project busy state

The server tracks busy sessions to update session lists and Project indicators
as work starts and finishes. The shared HTTP and gRPC server state starts one
tracker automatically. A server run and an engine turn each hold a separate
busy reference for their lifetime. The tracker releases each reference after
its owner removes the corresponding active entry. Quiet reservations for
ephemeral cleanup do not produce live busy notices.

Subscribe to `GET /v2/events/stream?interactionsOnly=true` or
`hya.v2.Events.StreamGlobalEvents` with `interactions_only` set. For example,
when the only active session in a Project is a root session, patch it with
`{"archived":true}` at `/v2/sessions/{session}`. The session remains busy while
its turn finishes, but the `projectsUpdated` notice prompts a
`GET /v2/projects` refresh that shows the Project idle. Patching
`{"archived":false}` during that same turn restores the Project's busy flag.
If a client receives `resync`, refresh its session and Project lists.

The store's process-local `SessionPlacementChange` feed carries
`Created(session, parent, project)`, `Archived(session, seq, bool)`, and
`Deleted(session)`. The writer enqueues changes when the rows commit or
become visible through a RAM acknowledgement, before replying to the
caller. This keeps the tracker current if a requester cancels while a write
is pending. The tracker subscribes before its startup snapshot.
`SessionStore::session_placements` reads root and Project placement from
`session`, looks up archive state using `event_log_session_archive`, and
merges acknowledged RAM writes. Archive sequence numbers guard against
older events overlapping the snapshot.

The engine feeds the same tracker `SessionActivity::Turn(session, bool)`
and `ServiceProbe(session)`, and the server feeds it run edges. These
inputs use a FIFO independent of the bounded client event ring. The tracker
keeps one count per busy Project and updates the affected session and
Project without folding projections or periodically sweeping sessions.

Startup probes each existing session for Native ABI v2 service work.
Subsequent turn boundaries, session titles, assistant-start observer
completion, and extension events probe only their session. The tracker
parks one cancellable `wait_service_work_idle(session)` future per active
session. The tracker has no polling timer. A session-scoped notification
wakes only the completed session's wait. ABI v2 services that broadcast
through a shared notifier can also wake other sessions' pending predicates.
Deletion cancels the affected wait and prevents late signals from reopening
it. ABI v3 push leases can update the same service reference directly.

The wire fields are `SessionInfo.busy` and `ProjectInfo.busy` (booleans) and the
global live payloads `sessionUpdated { busy }`, `sessionDeleted`, and
`projectsUpdated` (all `seq = 0`). `ProjectInfo.busy` is true while any of its
unarchived sessions holds a busy reference. See the
[API reference](../protocol/api-reference.md#projectinfo).

### Deterministic `Projection` Reducer & `Event::Extension`

`hya_proto::Projection` folds an ordered stream of durable `Envelope`s into read-ready session state:
- Core kernel events fold messages, parts (`Text`, `Reasoning`, `Tool` with status/output/eviction notice), per-round & total `TokenUsage`, active `todo` items ($g$), and `revert` overlay state.
- Bundle-owned domain events arrive as `Event::Extension { session, bundle, kind, payload }` and are folded deterministically by each bundle's registered ABI v2 `ProjectionReducer` into `Projection::extensions: BTreeMap<String, Value>` (keyed by bundle ID, such as `"hya/multi-agent"`, `"hya/agent-channels"`, `"hya/workflow"`, `"hya/compaction"`).
- `Projection::apply` is idempotent on `seq <= last_seq`, allowing `hya-store` to cache serialized `projection_snapshot` checkpoints in SQLite and replay only the tail of new events on read.

### Permission decisions and grant audit

Permission decisions are part of the native event log. They let a reader
identify the permission snapshot, rule selectors, and scoped grants that
governed a tool batch after the live interaction has ended. To read them,
replay the session with `SessionStore::replay(session)` and match the native
`Event` variants. Replay the root tree when a child used an inherited grant.

- `permission_batch_decided` includes `session`, `message`, zero-based
  `step`, `snapshot_generation`, `first_call`, and the `allowed_count`,
  `denied_count`, and `pending_count` for that record. `denied_calls` lists
  singleton denied call IDs. Longer denied runs use request ordinals. `groups` contains each group's opaque `key` and verbatim
  normalized `pattern`, and `closed_groups` contains group keys.
- Each `attribution` entry describes one authority across request ordinals
  relative to `first_call` in `ToolCallRequested` order. The initial run uses
  `start`, `count`, and optional `stride` (default 1). If the ordinals need
  more runs, `additional_runs` contains their `start`, `count`, and
  `stride`. When a bitmap is smaller, `bitset_b64` replaces the runs.
  It uses standard unpadded Base64 with the first ordinal at the least
  significant bit of byte 0, and `count` is its population. A bitmap spanning
  2,560 ordinals takes at most 320 raw bytes per authority. An entry carries `outcome` (`allowed`, `denied`, or `pending`),
  group keys, `rule_ids` (tier-qualified selectors), `grants` (each with its
  issuing `session` and `id`), and its `source`. The optional `generation`
  overrides the batch's snapshot generation.
- A tool result or error may carry `authorization` with `snapshot_generation`,
  `outcome`, `source`, optional `rule_ids`, and optional `grants`. Use it
  for the final authority when present. SQLite records the result and its
  authorization atomically, including while another call is still parked.
- `permission_grant_issued` and `permission_grant_revoked` carry the issuing
  `session` and a `grant` with `id`, `source` (`user`, `mode`, or `rule`),
  `scope` (`call`, `step`, `turn`, `session`, or `always`), verbatim
  `pattern`, `snapshot_generation`, and optional `budget`. Session grants
  also carry a `binding` with the exact serialized `selector`, original
  `roots` (serde OS strings), and optional `project`. Revocation adds `reason` (`revoked`,
  `exhausted`, or `expired`). A `permission_grant_budget_changed` event
  carries `session`, `id`, and the remaining `budget` at a tool-step
  checkpoint.

The initial audit is committed before prompts are published. A batch with
`settled: true` overlays changed ordinals and closes groups. When inline
kernel calls divide a step into multiple delegated batches, each new group
can be recorded as it opens and one summary covers the entire step. This
keeps kernel call order and avoids one audit event per delegated segment.

For example, a run with `start: 1`, `count: 1280`, and `stride: 2` describes
the odd ordinals of 2,560 interleaved requests. To trace an approved call,
take its final authorization or find the run that covers its ordinal in
the latest applicable batch. Look up any grant reference in the issuing
session's log for its selector, scope, and issuing policy generation.

The `SessionProjection` keeps `pending_groups` by key and `active_grants`
by durable ID. Step completion expires Call and Step grants. Assistant
`MessageFinished` clears pending groups and expires Call, Step, and Turn
grants. System notices can finish during a live turn. Startup recovery
terminalizes interrupted assistant messages and revokes any orphaned
temporary grants left in already-closed sessions. Session grants are
rehydrated from projection on first use, listing, or revocation. The live
ledger reserves each use before dispatch. Partial balances checkpoint with
the step's last delegated tool result, with a step-end append if that
result is unavailable. Exhaustion is durable before the last use,
and dispatch fences the policy generation again after that write. Restart
restores the latest committed balance. A process crash during an unsettled
step can leave the preceding checkpoint as the latest balance.
Migration 0006 indexes temporary grant issuances and their terminal events
for startup recovery. Always approvals stay in the configured permission
store.

For offline inspection, `hya --db PATH permissions show --session ID --json`
opens the database read-only and selects from `SessionProjection.active_grants`.
The report reflects committed audit events. For example, an offline grant
can still show the budget from the previous tool-step checkpoint following
a crash. When a daemon is reachable, the CLI uses `ListSessionGrants` and
reports the live ledger balance. See the [CLI output contract](../reference/cli.md#project-trust-and-saved-permission-rules).

Pre-HT-7 SQLite v2 logs replay with both maps empty. Snapshot reducer version
16 rebuilds older cached projections from the log. SQLite's format stays at
version 2.

### Projection cache budget

Each open `SessionStore` shares one in-process projection cache with its clones.
On a file-backed read-write store, the cache records the exact committed
sequence for each verified entry. The writer advances it as commits publish.
`read_projection_shared(session).await` returns the cached `Arc<Projection>`
directly when its sequence matches the committed log plus any acknowledged
in-memory tail. A cold or evicted entry and an entry invalidated by rollback
must be verified by a SQLite fold. The read folds outside the write queue
mutex. It installs the result only if the publication epoch still matches
the epoch captured before the SQLite read. Event publication, rollback
invalidation, and session-tree deletion advance the epoch. A reducer
generation change discards the previous fold's base before retrying. Read-only
connections always validate the anchor and read the tail from SQLite so they
see commits made by the owning process.

A unique cached view advances in place. While a caller holds a view, the
cache shares its transcript and bundle state with the writer. For example,
if the caller holds a view while the writer appends a text delta, the cache
copies the affected message and materializes the updated transcript when a
reader requests it. The reader releases the cache mutex before materializing
and replaces the entry only if its captured version is still current. The budget charges the base view and the changed state.
After materialization it keeps charging the earlier view until its readers
release it.

The host reducer adapter implements
`ProjectionReducer::fold_extension_sparse(&self, state: &mut dyn ProjectionExtensionState, event: &Envelope) -> bool`.
The adapter returns `true` after applying an extension event through
`state.update_bundle` for each changed bundle and `state.replace_tool_outputs`
for changed eviction notices. The default implementation returns `false`
without mutating state, which requests the full `Projection` for reducers
that need arbitrary access. Native bundles still use ABI v2
`ProjectionReducer::apply` on their own JSON value.

Idle projections are evicted in least recently used order. Turns and active
services pin sessions through reference-counted guards. If an active projection
cannot fit after idle eviction, the cache declines the insertion and attempts
to persist a snapshot of the least recently used pinned projection without
outstanding reader references. It evicts that version after the write succeeds.
The next read can start from the snapshot and fold the remaining events.
Oversized projections are served on demand. A pinned projection that grows past
the budget on append is charged while its replacement waits for a checkpoint.
Spill work probes a bounded number of pinned entries at a time and serializes
each checkpoint before borrowing the SQLite writer.

For example, a store that is expected to retain 2 GiB of folded state can use
this Config v3 setting. Restart the backend to apply it.

```toml
schema_version = 3
projection_cache_budget_bytes = 2147483648
```

The optional top-level field is a positive integer in bytes and defaults to
`1610612736`. Rust callers can use
`SessionStore::with_projection_cache_budget(NonZeroUsize) -> SessionStore`
during setup. `SessionStore::pin_projection(SessionId) -> ProjectionPinGuard`
acquires a hold and dropping the guard releases it.
`SessionStore::projection_cache_under_pressure() -> bool` reports whether
estimated pinned demand plus retired shared versions has reached 90% of the
budget. Turn admission uses the existing overload error in that case.
`SessionStore::projection_cache_bytes() -> usize` includes cache entries,
pending oversized checkpoints, and replaced versions still held by readers.
Uncached reads, temporary replay allocations, and SQLite memory have separate
lifetimes. The store updates the heap
estimate from changed messages and bundle state. Native reducer adapters report
the bundles and tool notices they modify, including observer updates. A generic
reducer with unrestricted access to the projection requires a fresh estimate.

---

## 2. SQLite v2 Schema Overview (`hya-store`, `format_version = 2`)

`hya-store` runs SQLite in `WAL` journal mode with foreign keys enabled and enforces `schema_meta.format_version = 2`. Opening an unmigrated v1 database fails fast and directs you to run `hya-migration run` (see **[Migrating from Hya v1 to v2](../guide/migration-v1-to-v2.md)**).

| Table | What it stores |
| --- | --- |
| `schema_meta` | Schema metadata including `format_version = '2'`. |
| `session` | Root and child session metadata (`id`, `parent_id`, `project_id`, `kind`, `created_at`, `last_event_ts`). |
| `event_log` | Append-only `(seq INTEGER PRIMARY KEY, session_id, ts_millis, payload JSON)` truth (kernel events + `Event::Extension`). |
| `projection_snapshot` | Versioned cached `Projection` blobs + `last_seq` for fast cold reads on long sessions. |
| `project` / `project_root` | Client-managed Projects (`prj_...`) and their ordered canonical root paths. |
| `bundle_state` | Generic `(bundle, scope, key)` JSON key-value store with optimistic-concurrency `version` CAS, exposed to native bundles via `HostBundleStorage`. |
| `bundle_claim` | Generic `(bundle, resource_key)` fenced leases (`owner_id`, monotonic `epoch`, `expires_at_millis`, `metadata`) replacing v1's domain-specific `resident_actor_claim` table. |
| `pending_resume` | Root sessions interrupted by a graceful daemon `stop`/`restart` awaiting a restore prompt on next start. |
| `saved_permission` | Always grants for a standalone server and legacy grant rows. The configured runtime writes new grants to user-local `permissions.toml`. |
| `file_blob` | Content-addressed file snapshots captured before `write`/`edit`/`apply_patch`/`bash` to power `/undo` & `/redo`. |

*(User-installed `.hyabundle` packages live in a separate SQLite database at `~/.local/share/hya/bundles/registry.sqlite3` so wiping session history never deletes installed bundles.)*

---

## 3. Single-Writer Lock & Bounded Degraded Queue

### Kernel `flock` ownership (`<db>.runtime-owner.lock`)

Before opening SQLite in read-write mode, a server or headless writer acquires an exclusive advisory kernel lock on `<resolved-db>.runtime-owner.lock`:
- Plain paths are canonicalized (resolving symlinks); `sqlite:` and `file:` URI spellings are rejected up front.
- If a daemon already holds the lock and published `<db>.server.json`, CLI writers (`exec`, `workflow`, `sessions archive`) route over `/v2` to that daemon; unroutable flags (`--bare`, `--pure`) exit **`75`**.
- Read-only commands (`hya sessions`, `hya tail-session`) open SQLite read-only without touching the owner lock.

For a new database path, the writer applies its `synchronous=NORMAL` setting before enabling WAL. The runtime owner lock covers creation and the schema is initialized in a WAL transaction.

### WAL maintenance and read deadlines

Opening a file-backed writer with `SessionStore::connect(path)` or
`hya --db sessions.db server run` enables WAL maintenance automatically.
The writer uses `wal_autocheckpoint=0` and a 64 MiB
`journal_size_limit` for WAL reuse. A dedicated read-write connection runs
`PASSIVE` checkpoints in the background as committed WAL frames accumulate
in roughly 4 MiB increments.

When the active WAL reaches 192 MiB, the next writer checkout pauses before
starting its transaction while the checkpointer attempts `TRUNCATE`.
SQLite bounds lock waits for that attempt by the read timeout (5s by default).
The writer rejects file writes that would reach 256 MiB, even if a
transaction spills before commit. A queued group that reaches the ceiling can
retry after truncation in smaller ordered groups. A raw write that reaches
the ceiling also requests truncation before the next writer transaction.
The queue rejects oversized input before admission and waits for a durable
result on large submissions that may exceed the limit after SQLite overhead.
A submission that cannot fit in an empty WAL fails atomically with
`StoreError::WalPayloadTooLarge { ceiling: u64 }`. A reader that keeps
truncation busy can delay durability, using the storage-stall behavior below.

File-backed stores size the general read pool from available CPU parallelism,
with a minimum of 22 and a maximum of 24 connections. A file-backed writer also
reserves two read connections for interactive requests. File readers retire
after 60 seconds idle and have no maximum lifetime. Reader retirement skips
SQLite's close-time checkpoint. The pinned writer and its dedicated
checkpointer own WAL maintenance.

Projection folds, event replays, session summaries, Project activity, and the
bounded blob and bundle-state reads use
`SessionStore::read_timeout() -> Duration` even with a healthy writer or a
read-only store. This deadline includes connection acquisition. For example,
`project_file_changes` called through the default file store has up to five
seconds to acquire a reader and execute its query. A missed deadline returns
`StoreError::StorageTimeout { operation: &'static str, timeout: Duration }`.
While the append queue is degraded, these reads also respect the write
timeout. The checkpoint policy uses internal constants and requires no
configuration.

To measure successful bounded read acquisitions in a Rust benchmark, call
`hya_store::bench::set_read_pool_timing(true)` and take the difference between
two `hya_store::bench::read_pool_acquire_histogram() -> [u64; 101]` snapshots.
Bucket `i` counts acquisitions in `[10i, 10(i+1))` microseconds, with all
durations at or above 1 ms in bucket 100. For example, if the 99th percentile
falls in bucket 4, it lies between 40 µs inclusive and 50 µs exclusive.

### Project activity queries

The Project activity tool shows recent sessions and the latest change to
each path. Migration 0005 backfills the last event timestamp into
`session.last_event_ts` and the latest file change per session and path into
`session_file_change`. A session with no events has a NULL activity timestamp
and is excluded from recent results. The separate `session.updated_at`
placement metadata is preserved. SQLite maintains both indexes when the writer
appends events. Deleting a session tree removes its file-change rows with its
events. Read-only handles detect migration 0005 when they open. A handle
opened on migrations 1–4 keeps querying the event log until it is reopened
after a writer upgrades the database.

Both store methods take `(project: ProjectId, since_millis: i64, limit: usize,
exclude: Option<SessionId>)` and return a `Result<Vec<_>, StoreError>`.

- `project_session_changes` returns `ProjectSessionChange { session: SessionId,
  updated_ms: i64 }` rows, ordered by timestamp and session storage key descending.
- `project_file_changes` returns `ProjectFileChange { path: String, session:
  SessionId, changed_ms: i64, created: bool }` rows, ordered by timestamp
  descending and path ascending. The latest timestamp and then the greatest
  event sequence determine the result for a path.

The cutoff is inclusive and each limit is clamped to 1–200. Exclusion happens
before ranking and limiting. For example, passing `Some(current_session)`
and a limit of 20 returns up to 20 recent sessions and 20 changed paths from
the other sessions. A path changed by both the current session and another
session is attributed to the most recent eligible writer.

### Bounded append queue & graceful exit drain

Disk hiccups (temporary `ENOSPC`, slow network mounts, or brief SQLite lock contention) should not panic an active turn:
- One-shot headless commands (`exec`, `-p`, direct `workflow run`) fall back to an in-memory store with a clear `stderr` warning if opening the DB fails or exceeds `OPEN_TIMEOUT` (5s); servers and existing-session commands fail closed instead.
- File-backed stores admit up to 256 bulk batches and charge up to 8 MiB of
  serialized event JSON and blob content by default. An oversized batch takes
  the entire byte budget for its lane. Limits include the active batch.
  When a lane is full, callers wait for capacity before receiving event sequence
  numbers. Dropping an admitted request leaves its write queued.
- The writer groups up to 256 ready submissions into one SQLite
  `BEGIN IMMEDIATE` transaction. It starts immediately with one submission
  when idle. An ordinary singleton uses the transaction as its rollback boundary.
  Ordinary groups first write without savepoints, combining consecutive append-only
  events into prepared multi-row inserts. A logical failure rolls back that
  attempt and replays the group with a savepoint per submission. A rejected
  append rolls back its own changes and rejects later submissions that depend on
  its sessions, including children whose creation rolled back. For example, if
  an append for session A fails a constraint, a later append for A fails too,
  while a ready append for session B can still commit. Causal rejection is
  scoped to that transaction group. A submission selected for a later group
  is evaluated independently, even if it was already queued.
- Healthy appends acknowledge after SQLite commit and projection cache application.
  An I/O fault rolls back the group and retries it ahead of both lanes. On an
  event sequence conflict, the writer verifies already committed entries by
  session, timestamp, and payload before replaying missing submissions.
  A conflicting row halts writes. The 2s `WRITE_TIMEOUT`
  monitors the active group. A healthy backlog can take longer to drain.
  While recovering from a storage fault, admitted events are acknowledged
  from memory under the same limits, up to the first submission that requires
  a durable result. A successful commit restores post-commit
  acknowledgments for new appends. Health becomes healthy once the previously
  acknowledged batches are durable, even with new work in the queue.
  One writer transaction can include ordinary appends, fenced appends,
  claim and bundle-state mutations, and snapshots. Each durable submission
  has a savepoint. When a group contains guarded events, it assigns all
  event sequences in SQLite order. Fence and expected
  sequence checks precede event sequence assignment. A failed guard rolls back
  that operation and returns its typed error to the caller. It consumes no
  sequence and successful siblings can still commit. File capture commits
  pre-change blobs with the `FilesChanged` event that references them.
  Durable submissions acknowledge after commit. Queued durable submissions
  return a storage error during recovery if their guards cannot be evaluated.
  Event-free durable work can stall while ordinary appends still acknowledge
  from memory. A group with guarded events must resolve its sequence order
  first. If its commit outcome is ambiguous, the writer halts instead of
  replaying non-idempotent claim and bundle-state changes.
- Snapshot writes coalesce by session within a group, keeping the
  greatest sequence and using the most recent submission to break ties. The
  upsert checks the event anchor and protects a newer row from older folds.
  SQLite folds and committed appends request a checkpoint when the cached
  projection reaches its snapshot interval. The writer coalesces deferred
  requests by session up to the configured bulk operation limit. Pending
  requests carry metadata only. After the raw transaction barrier, the
  writer encodes the latest eligible committed view still in the cache.
  A single staging slot with the same byte limit as the bulk lane holds an
  encoded checkpoint while the lane is full. Returning bulk capacity wakes
  the writer. Encoding stops at the staging limit. The cache records the
  skipped sequence and waits at least 1,024 more events before retrying an
  oversized checkpoint. Exit draining includes pending requests and staged bytes. Cache spills also checkpoint.
  Extension event lookups use the SQLite read pool and return
  `StoreDegraded` while acknowledged events may still be waiting for disk.
- Raw transactions that access SQLite directly verify their recorded appends
  before commit so savepoint rollbacks and reused sequences publish only
  surviving events.
- Session deletion, startup recovery, and Project CRUD use a raw writer
  barrier. Bulk submissions waiting behind a raw barrier return
  `StoreError::StorageTimeout` after a two-second admission deadline. This
  deadline is separate from the active group's storage stall timeout.
- Session permission-mode changes use a reserve of four batches and 64 KiB.
  They pass waiting bulk batches, with a bulk batch selected after at most
  four consecutive interactive batches while bulk work is ready. Event
  sequences follow writer order. An active write and events already
  acknowledged during degradation keep their order. The reserve stays open
  while raw transactions are waiting. Interactive writes can run between
  raw transactions, with a bounded burst before a waiting raw transaction.
- A permanent writer halt closes both admission lanes. Calls waiting for
  capacity and new submissions receive a storage error. The queue preserves
  its acknowledged writes for reads and shutdown reporting.
- At shutdown, every store owner runs a bounded exit drain (`EXIT_DRAIN_TIMEOUT` = 30s) to flush queued event batches and prints an explicit `stderr` durability report if any events remained unpersisted.

Rust embeddings can customize the bulk limits with
`SessionStore::connect_with_write_queue_config(path: &str, config: WriteQueueConfig)`.
Use the following configuration to allow 64 queued batches and 2 MiB of bulk payloads.

```rust
use std::num::{NonZeroU16, NonZeroU32};
use hya_store::{SessionStore, WriteQueueConfig};

let store = SessionStore::connect_with_write_queue_config(
    "sessions.db",
    WriteQueueConfig {
        max_queue_ops: NonZeroU16::new(64).unwrap(),
        max_queue_bytes: NonZeroU32::new(2 * 1024 * 1024).unwrap(),
    },
).await?;
let metrics = store.write_queue_metrics().unwrap();
```

`write_queue_metrics() -> Option<WriteQueueMetrics>` returns `None` for
in-memory and read-only stores. The snapshot reports `depth: usize`,
`queued_bytes: usize` (actual payload bytes), `charged_bytes: usize`
(bytes charged against the budgets), `last_wait: Duration` (submission
through selection for the last batch), and `degraded: bool`.
Cumulative `u64` counters report `raw_tx_requests`, `writer_groups`,
`durable_ops`, and `snapshot_upserts`. Cumulative `Duration` counters report
`raw_tx_wait`, `writer_time` (SQLite acquisition through commit on successful
groups) and `guarded_time` (the full duration of guarded appends).
`auxiliary_time` counts durable work outside event insertion, including
savepoints. Its components include `fence_time`, `batch_guard_time`,
`guarded_blob_time`, `snapshot_time`, `bundle_state_time`, and
`bundle_claim_time`.
Subtract two metric snapshots to count raw barriers and compute auxiliary
occupancy over a workload as the change in `auxiliary_time` divided by the
change in `writer_time`.
The queue includes both lanes and the active batch. An oversized payload can
make actual bytes exceed charged bytes.
`append_interactive_event(session: SessionId, event: Event) -> Result<Vec<Envelope>, StoreError>`
uses the reserved lane when the store has a file-backed writer.

### Tool request and result transactions

The kernel publishes tool input starts and deltas at `seq = 0` as the model
streams arguments. The server sends the durable start and request with the
same part ID, so clients can update the live part in place. The kernel
records part starts in arrival order and compacts text and reasoning,
then commits the round's events as one ordered batch before executing a
tool. Cancellation at the commit barrier leaves the requests for turn
finalization to close. A cancelled or failed stream
flushes the events and partial text and reasoning it collected. The
dispatch path waits for SQLite commit even when the append queue can
acknowledge other events in memory.

For example, when a model requests `edit` and then `read` in one round, the
two requests commit together. The edit's original file blob,
`FilesChanged`, `ToolResult` (or `ToolError`), any `FilesObserved`, and any
after-hook events staged with a successful result commit together before the
read runs. Staged callbacks run after commit and event publication. Each
serial call completes this sequence before the next begins. If Bash artifact
cleanup fails, the snapshot and observations commit with the cleanup
`ToolError`. The failure drops staged events and callbacks.

The engine implements `Emit::emit_before_tools(session: SessionId, events:
Vec<Event>) -> Result<(), CoreError>` via a durable store submission.
For results, `SessionStoreExt::commit_tool_results(claim: Option<&ActorClaim>,
session: SessionId, results: Vec<ToolResultBatch>) -> Result<Vec<Envelope>,
CoreError>` commits all supplied batches atomically. Each
`ToolResultBatch` has `blobs: Vec<FileBlob>` (hash and bytes),
`events: Vec<Event>` for the source session, and `staged: Vec<Event>` for the
sessions named in the events. Envelopes follow batch order, with the
source session's events preceding each batch's staged events. An optional
actor claim is checked in the same transaction. Fenced and staged batches
wait for SQLite commit via `SessionStore::append_guarded`. Other batches use
the append queue's normal acknowledgment policy during storage faults. The
caller publishes the returned envelopes and runs the corresponding callbacks.

### Guarded appends from Rust

`SessionStore::append_guarded(batch: GuardedAppend)` returns
`Result<(Vec<Envelope>, Vec<BundleClaim>), StoreError>`. A batch holds an
optional claim fence, a list of `(SessionId, EventSeq)` expectations, claim
acquisitions, ordered `(SessionId, Event)` appends, claim releases, and
`(SessionId, String, Vec<u8>)` blob rows. Claim acquisitions take a bundle,
claim key, owner, optional TTL in milliseconds, and JSON metadata. The
returned claims follow acquisition order and envelopes follow event order.

```rust
use hya_proto::Event;
use hya_store::GuardedAppend;

let (envelopes, _) = store.append_guarded(GuardedAppend {
    fence: Some(claim),
    expect: vec![(session, previous_seq)],
    events: vec![(session, Event::SessionTitled {
        session,
        title: "Build log".into(),
    })],
    ..GuardedAppend::default()
}).await?;
```

Native bundles continue to use the existing `HostSessionStore::append_batch`
contract. The host publishes the returned envelopes after the store commits.
