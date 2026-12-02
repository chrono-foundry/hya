# Native ABI v3: C boundary, control RPC and batched conduits

Status: accepted (HT-12.1, `CHR-148`). Implementation: HT-12.2 to HT-18.

This record fixes the design of Native ABI v3, the boundary between the Hya
host and compiled native bundles. It replaces the lockstep Rust ABI v2
described in [Native Runtime ABI v2](../extend/native-abi.md). The decisions
rest on two inputs: the code-verified
[ABI v2 usage inventory](../extend/abi-v2-inventory.md) (HT-12.3) and the
measured load profile in the [CHR-97 bottleneck report](../contributing/perf-baselines/report.md)
and the [whole-process baseline](../contributing/perf-baselines/whole-process-baseline.md)
(HT-0.1, HT-0.2). Where this page states a count from the inventory, the
inventory is the source; where it states a measurement, the two baseline
pages are the source.

The [HT-12.4 prototype benchmark](../contributing/perf-baselines/abi-v3-prototype-bench.md)
exercises the call and conduit paths described here.

The page has three parts:

1. [Introduction](#1-introduction): why v2 is replaced, what was measured,
   and the nine decisions.
2. [Usage, evolution and negotiation](#2-usage-evolution-and-negotiation):
   loading, the handshake, a call, a conduit, revisions, deprecation,
   coexistence with v2, and Registry cutover, with worked examples.
3. [Interface contract overview](#3-interface-contract-overview): the C
   symbols, tables, call header, status codes, conduit and slab operations,
   and the protobuf packages that HT-12.2 turns into
   `include/hya_native_v3.h` and `proto/hya/native/v3/`.

## 1. Introduction

### 1.1 Why ABI v2 is replaced

ABI v2 passes Rust objects across `dlopen`: `Arc<dyn HostRuntime>`, trait
objects for every registration kind, futures, `tokio::runtime::Handle`,
`ToolCtx`, `Projection` and borrowed JSON. A bundle loads only when its
32-byte lockstep digest matches the host's. The digest covers the compiler
version, target triple, cross-boundary dependency versions and features, and
the size and alignment of 28 crossing types
(`crates/hya-runtime-abi/src/abi.rs:290`). The library exports four symbols:
`hya_native_abi_v2`, `hya_native_with_runtime_v2`,
`hya_native_share_deadline_v2` and `hya_native_register_v2`
(`crates/hya-runtime-abi/src/abi.rs:41`).

That design has four costs that matter for the HT programme:

- **Lockstep builds.** Any toolchain, dependency or layout change on either
  side rejects every bundle. Third-party bundles must be rebuilt for every
  host release, and no bundle can be written in C, C++ or Zig.
- **Shared runtime state.** Bundles adopt the host's process deadline cell
  through `hya_native_share_deadline_v2` and fall back to the host's Tokio
  handle in `hya_native_with_runtime_v2`
  (`crates/hya-runtime-abi/src/abi.rs:367`, `crates/hya-runtime-abi/src/abi.rs:405`).
  A panic inside `hya_native_with_runtime_v2` is discarded by
  `let _ = catch_unwind(...)` (`crates/hya-runtime-abi/src/abi.rs:381`), so
  the caller sees no error at all.
- **Per-item calls on hot paths.** `NativeHook::on_event` is called
  synchronously per published envelope
  (`crates/hya-runtime-abi/src/extensions.rs:753`). `model_stream_permit` is
  an awaited bundle call per model stream
  (`crates/hya-runtime-abi/src/extensions.rs:759`). Reducers fold mutable
  JSON in place.
- **Unbounded surface.** The source index has 215 type/trait entries and 36
  supplemental nested shapes, and those Rust layouts cannot be copied into a
  stable wire contract (inventory, "Type inventory and test hosts").

### 1.2 What ABI v3 must carry

From the [inventory](../extend/abi-v2-inventory.md):

| Fact | Count | Consequence for v3 |
| --- | --- | --- |
| Bundles at `hya-bundles @ 75cae0f` | 31: 21 builtins (17 native, 4 static/TUI), 3 examples (2 native, 1 static), 7 extras (5 JS processes, 2 static with MCP) | 19 native bundles migrate (HT-17). 12 portable bundles and all extras are unaffected. |
| Native manifests | 19 declare `runtime.abi_version: 2`; the 12 portable manifests omit it | The manifest's ABI major selects the loader during coexistence. |
| Host ABI SemVer | `2.0.0` (`versions.toml:3`) | Bumped once to `2.1.0` in HT-7 (R1), then frozen. |
| `HostRuntime` methods | 63 across seven interfaces (14 session, 12 storage, 11 turn, 6 model, 3 events, 11 catalog, 6 extension); 71 with the seven getters and `TurnAdmission::admit` | 50 methods have production callers, 13 have none. HT-14.2 types the 50 as control services. |
| `NativeHook` methods | 28; ten production hooks override 19 distinct methods (17 non-metadata plus `id` and `hook_points`); 9 have zero official overrides | v3 hooks register interests; the 9 unused methods get no dedicated v3 method until a consumer exists. |
| `HookPoint` variants | 22 | Interest registration names points; it does not mirror the trait. |
| Production reducers | 4 (`TeamReducer`, `ChannelsTeamReducer`, `WorkflowProjectionReducer`, `CompactionProjectionReducer`) | `StateHandle` replaces in-place JSON folds. |
| Provider protocols | 5 from 4 provider bundles; 2 `ProviderAuthFlow`s (Codex, Grok) | Provider contracts move to segmented encode and framed decode. |
| Fake host implementation blocks in bundle tests | 110, in 16 fake or decorator types | The SDK ships one contract test host (HT-13.4). |
| Explicit Tokio handle captures | 2 (session-title, workflow) | Private executors per side. |
| `is_session_busy` implementations | 2 (session-title, workflow) | Busy state is pushed, not polled. |
| `deadline::current()` reads outside tool context | 2 (multi-agent) | The call header carries the deadline. |

### 1.3 Measured load profile

The HT target is 1,000 concurrent streams at 5,000 logical tokens/s each,
one live delta event per token: 5M events/s in total, with 0.1 to 1 s steps
and steps of up to 2,560 tool calls ([report §3](../contributing/perf-baselines/report.md#3-binding-order-at-the-target-load)).

Per-unit costs measured on the current host (CHR-97, n=5 unless noted):

| Path | Measurement | Bearing on the ABI |
| --- | --- | --- |
| SSE decode | 1,871 ns/frame, 40 allocations, 3,401 B allocated per frame; one loopback stream 282,102 frames/s = 3.5 µs/frame end to end (E5) | At 5M frames/s, SSE alone needs about 17.5 cores. A bundle-side decoder may not add a boundary crossing per frame. |
| Event hub | 2.80 / 6.61 / 97.7 / 1,052.5 µs per event at 1 / 10 / 100 / 1,000 subscribers, about 1.05 µs per subscriber per event (E6) | A per-envelope bundle observer is a subscriber. Observers must batch. |
| SQLite writer | 6,453 [5,934–6,587] events/s at c=1000; 3 tx per tool call, 4 per model step (E1, E2a) | Bundle writes go through the host's batching store; the ABI adds no transaction per item. |
| Projection cache | hit 17.7 µs, miss 2,076 µs; about 1 MB resident per cached projection (E3) | Bundles read ranges and field masks, not whole projections. Reducer state reports `resident_bytes`. |
| Tool fan-out | 2,560 no-op calls: 596 ms dispatch to last result, 1,371 ms turn wall (E1) | Tool effects and results cross in batches. |

Whole-process results at `57371d5c` with the 21 official bundles
(`default`) against `--bare`:

- **SSE delivery is the first observed delivery bottleneck.** At N=8 both
  modes delivered every marker in all five runs without resyncs. At N=32,
  the first measured point above N=8, delivery fell to 19.07% bare and
  46.58% default.
- **Default also hits the `SubagentGovernor` root-stream ceiling.** From
  N=32, the first measured point above N=8, default held 28 active model
  response bodies at N=32, 64 and 128 while all 128 turns were admitted.
  The governor reserves 28 permits for root turns and pools up to 100 for
  child turns. The sweep has no point between N=8 and N=32, so it does not
  show which of the two bound first in default mode. At N=1,000 default
  peaked at 26 streams (text) and 15 (combined) while bare reached 565 and
  760.
- **Default costs more per step.** At N=8, step p95 was 1,304.92 ms default
  against 1,070.08 ms bare; the 2,560-call step took 4.904 s default against
  3.403 s bare.
- **Default memory is high and unattributed.** RSS was 1,426 MiB default
  against 58 MiB bare at N=8, and 20,929 MiB in the default 1,000-session
  text case. The baseline does not isolate the cause. v3 must make bundle
  state measurable (`resident_bytes`) so HT-4 and HT-19 can attribute it.
- **CPU pressure at N=1,000.** With per-session SSE the backend used about
  24–27 cores while the aggregate commit rate stayed below 800 events/s.

### 1.4 SLO budgets the boundary must fit

The HT-0 experience SLOs (`CHR-100`) are defined by HT-0.3 in
`docs/contributing/perf-slos.md`; that page owns the thresholds. The rows
ABI v3 has to respect are:

| SLO row (`CHR-100`) | Target | ABI v3 obligation |
| --- | --- | --- |
| Client-visible text latency | p99 ≤ 100 ms | No bundle call between provider frame and client delta. Stream admission is host-native (R4). |
| Live delta update rate | `partAppended` ≤ 60 frames/s for `seq == 0` live deltas; durable `partStarted` and `toolStateChanged` stay lossless | Conduit delivery classes separate droppable or conflatable live state from lossless durable events. |
| Interactive actions | p99 ≤ 200 ms, including 3× overload | Control calls carry deadlines and cancel handles; conduits are bounded and never block the host. |
| 2,560 no-op tool calls | ≤ 1 s | Batched tool effects and results; no per-call FFI round trip on the result path beyond the bundle's own tool work. |
| Approval prompts | ≤ 1 per `(tool, pattern)` group per step | Permission requests from bundles join the host's grouped approval (HT-7). |
| Memory, durability, 3× overload behaviour, harness overhead ≤ 10% | per HT-0.3 | Bounded per-session and global conduit bytes; `resident_bytes` on every `StateHandle`; durable writes stay host-owned. |

From these, the ADR fixes three design budgets for the boundary. They are
targets for the HT-12.4 spike (`CHR-151`) to measure, not measurements:

- **Zero boundary crossings per token or per stream admission.** Stream
  admission, delta fan-out and SSE framing stay on the host side.
- **Crossings amortised per batch.** A conduit batch or tool batch crosses
  once. The amortised crossing cost per item must stay under 1% of the
  measured 1,871 ns decode cost per frame, about 19 ns.
- **Bounded memory at the boundary.** Every conduit has a byte capacity,
  per session and global. Every retained payload is in a host slab with an
  owner and an ID.

### 1.5 Decisions

ABI v3 consists of nine decisions. Each lists the requirement it serves.

**D1. C-only ABI boundary.** A v3 library exports one symbol,
`hya_v3_entry`. The host passes its function table and the bundle fills its
own. Both tables start with `abi_major` and `struct_size` and only grow at
the end. No Rust trait object, `Arc`, future, Tokio handle, allocator,
`String`, `Vec` or `serde_json::Value` crosses the boundary. Requirement:
bundles build with any compiler or language, and a host release does not
reject bundles built for an earlier v3 host.

**D2. Control plane: in-process RPC.** Every request/response interaction
is a call on `(interface_id, method_id)` with a fixed C call header:
`call_id`, `encoding`, `deadline_mono_ns`, `budget_ns`, `context_token`,
request bytes and attachments, a cancel handle and a completion callback
that runs exactly once. A method the callee does not implement completes
with `UNIMPLEMENTED`. Requirement: the 50 used `HostRuntime` methods, the
`TurnAdmission` callback, bundle services, drivers, BundleApi and URI
handlers all get one dispatch path with deadlines, cancellation and typed
errors.

**D3. Data plane: batched conduits.** High-rate streams flow over
**conduits** (`hya_v3_conduit_*`, `Conduit` in Rust). The name follows
Locked Ruling R2: `crates/xtask/boundary.toml` denies `channel` in core
identifiers, so no Rust identifier for this concept uses that word. Each
conduit declares one delivery class: `lossless_ordered`, `conflatable` or
`droppable`. Capacity is bounded in bytes per session and globally. Readiness
is signalled by non-blocking edge notifications, never per item. The ABI
fixes the semantics and leaves the memory layout of the ring to the host.
Requirement: the 5M events/s target, the hub's per-subscriber cost and the
60 frames/s live delta rate.

**D4. Payload model.** Control messages are small protobuf messages. Bulk
bytes travel as attachments, either borrowed for the call or held in a host
slab. Arbitrary JSON (tool arguments, bundle config, extension event
payloads, BundleApi bodies) is carried as raw UTF-8 attachment bytes and is
never re-encoded into protobuf `Struct`. Large host-owned state (event log,
projection, catalog) is read through ranges, cursors and field masks.
Bundle-owned reducer state lives in copy-on-write `StateHandle`s that report
`resident_bytes`. Requirement: no whole-projection copies (2,076 µs per
miss, about 1 MB per projection) and measurable bundle memory.

**D5. Two encodings, one schema.** Every message has one `.proto`
definition with two encodings: protobuf binary and canonical protojson.
Protojson writes 64-bit integers as decimal strings, and decoders ignore
unknown fields. The bundle table names one `bootstrap_encoding` that
`Describe` and `Negotiate` use; the host accepts either encoding there. In
`Describe` the bundle lists the encodings it accepts; the host picks the set
it will use, and every call header names the encoding of its payload. Requirement: Rust and C++ bundles use binary;
C, Zig and test hosts can use JSON without a protobuf runtime.

**D6. Versioning, coexistence and Registry cutover.** `abi_major` (3)
changes only when the C layer changes: the entry symbol, table header, call
header, status semantics, or conduit and slab semantics. Interfaces evolve by
additive revisions. Bundles declare required and optional interfaces with a
minimum revision. Removal follows a three-minor-release deprecation window
recorded as `removed_after`. ABI v2 stays at `2.0.0` until HT-7.3
(`CHR-129`) performs its single bump to `2.1.0`, is then frozen through
HT-17 (R1), and is loaded side by side with v3 from HT-13 to HT-17. HT-18 removes it. Registry v2
(`/.well-known/hya-registry-v2.json` → `/v2/**`, schemas without
`deny_unknown_fields`) carries v3 artifacts. Registry v1
(`/.well-known/hya-registry.json`, `/v1/**`, Schema v1) is marked
`deprecated` and kept byte-compatible for `0.53.0` to `0.55.x` clients until
the HT-18 sunset (R3). Requirement: bundles and clients upgrade
independently, and no released client loses its registry during the
overlap.

**D7. Threading, panic and runtime isolation.** Neither side frees memory
the other side allocated. Callbacks may arrive on any thread. Every exported
entry point catches unwinding (`catch_unwind` in Rust, `try`/`catch` in C++)
and turns it into an `INTERNAL` status carrying the bundle identity. Host
and bundle each run their own async executors; no executor handle crosses.
Requirement: a bundle panic becomes an error the caller sees, and neither
side's scheduler can starve the other.

**D8. Permanent code residency.** The host opens v3 libraries with
`RTLD_NOW | RTLD_LOCAL | RTLD_NODELETE` and never calls `dlclose`. Disable
and hot reload drain active calls, stop services and close handles and
conduits, but leave `.text` mapped. Requirement: no callback, thread-local
destructor or late completion can jump into unmapped code.

**D9. Terminal-once completion and host-slab ownership.** Each call ends
with exactly one `complete_cb`. For streaming calls it runs strictly after
every frame callback for the call has returned. The caller's request slices
stay valid until that terminal callback. Payloads that outlive a call live
in host slabs allocated with `alloc_batch_buf` and released with
`release_batch_buf` by handle ID. Requirement: one ownership rule, valid
across languages, that no race between cancellation, streaming and
completion can break.

### 1.6 ABI v2 mechanisms and their v3 replacements

Each ABI v2 mechanism below has no direct v3 equivalent. The table extends
the inventory's [planned replacements](../extend/abi-v2-inventory.md#abi-v3-replacements-for-ht-121)
and is authoritative for HT-13 to HT-18.

| ABI v2 mechanism | v3 replacement | Preserved behaviour | Milestones |
| --- | --- | --- | --- |
| Four exported symbols, `NativePluginContext`, `NativeRegistrations` vectors and the 32-byte lockstep digest (`crates/hya-runtime-abi/src/abi.rs:41`, `:290`) | `hya_v3_entry` and two growable function tables (D1). Registrations are descriptor entries with opaque handles. The v2 digest and `ABI_SOURCES` stay frozen apart from the HT-7 `2.1.0` bump (R1). | Bundle identity, release version, registration order | HT-12.2, HT-13, HT-18 |
| `ExtensionPlanes`, keyed by the closed three-variant `ExtensionPlaneId` (`ParentSession`, `AgentRoster`, `PostWrite`) (`crates/hya-tool/src/tool.rs:68`) | Per-call `context_token` with typed context fields: parent lineage and agent roster as request data on tool calls; `PostWrite` as a reservation-scoped capability the tool calls while it holds the file reservation. No production bundle reads `ParentSession` today, so it ships as a field, not a service. | Engine supplies lineage and roster through the tool gate; multi-agent reads `AgentRoster` in task dispatch and listing; hashline calls `PostWrite` inside the file lock and coding-extras supplies the formatter | HT-14.3, HT-15.2, HT-15.5 |
| `hya_native_with_runtime_v2`: the bundle enters a private one-worker Tokio runtime, falling back to the host `Handle` (`crates/hya-runtime-abi/src/abi.rs:367`). Session-title captures the handle at service start to launch title jobs; workflow captures it to release root activity from `Drop`, including cancellation (`bundles/builtin/workflow/native/core/src/dag.rs:161`) | Private executors per side (D7). The SDK owns the bundle runtime; nothing enters the host's. Title jobs become bundle-owned tasks under the service drain contract. Workflow root-activity release becomes explicit tracked teardown driven by cancel and terminal completion, not a destructor. | Title jobs run off the turn path; root activity is released on success, failure and cancellation | HT-13.3, HT-14.3, HT-17.2 |
| `hya_native_share_deadline_v2` and the shared `ProcessDeadline` cell with `BackgroundJobs` (`crates/hya-runtime-abi/src/abi.rs:405`, `crates/hya-tool/src/deadline.rs:45`) | Every call header carries `deadline_mono_ns` and `budget_ns`. The host owns session notice watermarks and job admission. Bundles request supervised subprocesses over `BackgroundJobs`. The host owns and reaps each registered child before the CLI exits. The host also owns the drain for declarative shell operations. | Multi-agent's two `deadline::current()` reads (headless wrap-up, supervisor wait budget); host stage windows; exit drain of yielded jobs | HT-12.2, HT-13.3, HT-17.4 |
| `NativeStreamPermit` RAII guard returned by `NativeHook::model_stream_permit`; multi-agent's governor uses 28 reserved and up to 100 general permits (`bundles/builtin/multi-agent/native/core/src/governor.rs:15`) | Host-native configurable depth-tiered stream governor (R4), built in HT-1.5 and wired in HT-15.3. `hya/multi-agent` sets the tiers over the control plane in HT-17.4. Admission, release on retry, finish or cancellation, and depth accounting run in the host with zero boundary crossings per stream. | Depth-zero reservation isolated from the subagent pool; release on every terminal path; scales to ≥ 1,000 concurrent streams (HT-0.2 post-fix, HT-19.1) | HT-1.5, HT-15.3, HT-17.4 |
| `TurnAdmission` callback passed to `run_turn_with_admission` and invoked under the turn lease (`crates/hya-app/src/host_runtime.rs:321`) | Bundle-exported admission service. The bundle passes its service handle in the `RunTurnWithAdmission` request; the host calls `Admit` under the lease after fenced readiness. | Callback outcome, re-entry into scoped storage during admission, cancellation, sidecar loss | HT-14.2 |
| `StagedEventsGuard` and post-commit `FnOnce` (`crates/hya-engine/src/engine.rs:669`, `crates/hya-runtime-abi/src/host.rs:171`) | Per-call staging token minted by the host for the ordered result transaction, plus an explicit post-commit receipt delivered as data. | Failed, abandoned or superseded results leave uncommitted mailbox effects unapplied | HT-6.6, HT-14.2, HT-15.2 |
| `ScopedHostRuntime`: namespace-restricted writes, counted foreign-event grants from peer replies, `SESSION_FENCE_CLAIMS` (`hya/session-fence`) holder checks (`crates/hya-runtime-abi/src/scoped.rs:65`–`:192`) | Host-minted single-use `PreparedEventCapability` returned with a peer's prepared events and consumed by `append_batch` with the expected sequence. Claim holder, actor, epoch and expiry travel as data; the host keeps the holder and stored-owner checks for renew and release. | Scope, fencing and expected sequence through a prepared cross-bundle commit | HT-14.2 |
| Synchronous `NativeService::is_session_busy` polled by the host; two production implementations (session-title, workflow) (`crates/hya-runtime-abi/src/extensions.rs:79`) | Bundle-to-host push of busy leases: the bundle acquires a lease when work on a session starts and releases it when the work ends; the host's O(1) busy tracker (HT-11.2) holds them. Cancel and wait-for-idle remain control calls. | Busy reporting, cancel, wait for idle | HT-11.2, HT-14.3 |
| In-place JSON `ProjectionReducer` folds and synchronous tool-output overrides (`crates/hya-runtime-abi/src/extensions.rs:898`, `crates/hya-engine/src/engine.rs:775`) | Bundle-owned copy-on-write `StateHandle` generations. The host submits event batches; the bundle returns a new generation with `resident_bytes`. Owner and observer reducers apply at one watermark. HT-4's byte-budgeted cache counts `resident_bytes`. | Reducer state and log sequence from the same revision; historical replay isolation; tool-output overrides visible before the next request | HT-4, HT-15.4 |
| Provider `Protocol`, `Decoder`, `CompactWire` and `ProviderAuthFlow` objects; five protocols, two auth flows | Segmented request encode with explicit invalidation (HT-8), per-read framed SSE decode with EOF flush and coalescing (HT-9), OAuth as an authenticated state machine over host HTTP, explicit compact request/reply. Decoded deltas leave the bundle as conduit batches. | Cache breakpoints, reasoning, headers, image omissions, compaction markers | HT-8, HT-9, HT-15.5, HT-17.3 |
| `NativeHook`: 28 trait methods; ten production hooks override 19 distinct methods, 9 have no official override; `on_event` per envelope | Hooks register interests and matchers per `HookPoint`. Pure observation (`on_event`, `session_end`) becomes batched conduit observers. Mutation, staging, authorization, admission and close points (`tool_execute_after` with its per-call staging token, `tool_visibility`, `turn_admit`, `permission_ask`, `chat_params`, `command_execute_before`, `message_user_before`, `session_close`, `turn_stop`) become typed intercept calls. Lifecycle and declared points (`headless_run`, `session_restore`, `runtime_restored`, `declared_points`, `invoke_declared`) become typed hook methods. `model_stream_permit` is removed (R4). `is_healthy` moves to service health; `permission_identity` moves to registration metadata. The 9 unused methods get no v3 method until a bundle needs one. | Hook ordering, namespaced `invoke_hook` and `declared_points`, `ExecuteUserTool` for direct-shell | HT-10, HT-14.3, HT-15.3 |
| Native service, driver, BundleApi and URI handler trait objects | Exported control services with host adapters and call-scoped authority | HTTP/gRPC/CLI parity, read-only CLI dispatch, byte bodies, status codes, route scoping, cancel and drain | HT-14.3 |
| `Rewriter`, `RewriteCtx` and in-lock normalizer calls | Explicit transcript, model, event-log and hook capabilities, with a reread after durable rewrite mutations | File reservation held through normalization, readback, interception and stamping | HT-15.5, HT-17.1, HT-17.2 |
| 110 fake host trait blocks in 16 fake or decorator types; engine-linked bundle tests | SDK contract test host with scripted calls, clocks, leases and replay, plus compiled C fixtures and real-host tests at the boundary | Callback ordering, cancellation and state parity | HT-13.4, HT-16.1, HT-16.4, HT-17 |
| Lockstep SDK selection and Registry v1 | Registry v2 under R3; v1 deprecated and byte-compatible; official bundles at `0.2.0`; `default` profile published after HT-17.4 | ABI v2 artifacts (`0.1.0` bundles, ABI `2.1.0`) remain downloadable through the overlap | HT-16.3, HT-17, HT-18 |

### 1.7 Non-goals

- **Crash isolation.** Bundles still run in the host process. `abort`,
  `SIGABRT` from `panic = "abort"`, segmentation faults, stack overflow and
  `exit` in bundle code end the host process. D7 converts unwinding only.
  Out-of-process native bundles are not part of this ABI.
- **JS plugins, sidecar plugins and MCP stdio.** Bun modules, NDJSON
  JSON-RPC plugins and MCP servers keep their own protocols; HT-10 changes
  their scheduling, not their wire format.
- **The client protocol.** `hya.v2` over HTTP, SSE, WebSocket and gRPC is
  unchanged by ABI v3.
- **Conduit memory layout.** D3 fixes semantics only; HT-15.1 may change the
  ring implementation without an ABI change.
- **Typed services for unused methods.** The 13 `HostRuntime` methods
  without production callers are not ported until a bundle needs them.
- **Platforms.** Dynamic loading remains Unix-only, as in v2.

## 2. Usage, evolution and negotiation

### 2.1 Loading

The manifest selects the loader. `runtime.abi_version: 2` goes to the v2
loader (`crates/hya-tool-loader/src/v2.rs`) during the overlap;
`runtime.abi_version: 3` goes to the v3 loader added in HT-13. A v3 load
does this:

1. Stage the library at a content-addressed path, as v2 already does for
   reloads, and `dlopen` it with `RTLD_NOW | RTLD_LOCAL | RTLD_NODELETE`.
2. Resolve `hya_v3_entry`. A missing symbol fails the load with the bundle
   identity.
3. Zero the bundle table, set its `struct_size` to the bytes allocated,
   and call the entry with both tables (section 3.1). The entry fills the
   bundle table, sets `struct_size` to the bytes it wrote and returns a
   status.
4. Check `abi_major == 3` and that the returned `struct_size` covers the
   v3.0 fields. Treat fields past `struct_size` as absent.
5. Call `Describe` on the bundle table, then `Negotiate` (section 2.2),
   both in the table's `bootstrap_encoding`.
6. Start the bundle's services. From here every interaction is a call or a
   conduit.

The library is never closed, even when a later step fails (D8): the entry
has already run bundle code that may have registered thread-locals or
`atexit` handlers.

HT-13 implements loading, handshake and bidirectional RPC. Handshake is a
bundle-provided service. The loader offers `DeadlineService` and
`BackgroundJobs` at revision 2. It can also negotiate application-provided
interfaces configured through `HostRpc`. Service startup and the engine's
typed tool, hook, provider and BundleApi adapters are later milestones.
The loader retains the manifest and opaque registrations for those adapters.

After each bootstrap call returns to the host, the loader waits up to five
seconds for its terminal callback. It reports `Describe` or `Negotiate` on
timeout and keeps the request alive for a late completion. Native code
executes in-process, so the timeout covers the callback wait. After other
handshake failures with a validated table, the host attempts `finish` on
a separate thread. It reclaims the host table only if the bundle acknowledges
quiescence.

For a compiled library that implements the handshake, declare its ABI
major and relative library path in `bundle.yaml`:

```yaml
runtime:
  kind: native
  abi_version: 3
  library: lib/example.so
```

With a complete bundle source directory, run the same handshake checked at
activation before publishing the package:

```sh
hya bundle pack ./example ./example.hyabundle
hya bundle verify ./example.hyabundle
hya bundle install ./example.hyabundle
```

Use `--scope project` to install under the project's `.hya/bundles`.
Project bundles are activated on trusted project roots with the
`InternalPublic` tool plane. A failed handshake is reported during catalog
refresh and an existing publication is retained. Read-only CLI commands
validate trust for the working directory and Project roots before opening
a native library.

### 2.2 Handshake example

The bundle describes itself; the host answers with what it grants. Both
messages are in `hya.native.v3.handshake`. This protojson example shows
service revisions a later host could offer.

```json
// Bundle -> host: Describe response
{
  "bundleId": "hya/session-title",
  "bundleVersion": "0.2.0",
  "sdk": "hya-bundle-sdk-rust 0.1.0",
  "encodings": ["ENCODING_PROTOBUF", "ENCODING_PROTOJSON"],
  "requires": [
    { "interface": "hya.native.v3.host.SessionStore", "minRevision": 1 },
    { "interface": "hya.native.v3.host.ModelCaller", "minRevision": 1 }
  ],
  "optional": [
    { "interface": "hya.native.v3.host.CatalogReader", "minRevision": 2 }
  ],
  "exports": [
    { "interface": "hya.native.v3.bundle.Service", "interfaceId": 101, "revision": 1, "handle": "1" },
    { "interface": "hya.native.v3.bundle.Hook", "interfaceId": 102, "revision": 1, "handle": "2",
      "hookPoints": ["HOOK_POINT_SESSION_END", "HOOK_POINT_SESSION_RESTORE"] }
  ],
  "conduits": [
    { "name": "events", "direction": "DIRECTION_HOST_TO_BUNDLE",
      "class": "DELIVERY_CLASS_LOSSLESS_ORDERED", "filter": { "eventKinds": ["MESSAGE_COMPLETED"] } }
  ]
}
```

```json
// Host -> bundle: Negotiate request
{
  "hostVersion": "0.56.0",
  "encoding": "ENCODING_PROTOBUF",
  "granted": [
    { "interface": "hya.native.v3.host.SessionStore", "interfaceId": 1, "revision": 3 },
    { "interface": "hya.native.v3.host.ModelCaller", "interfaceId": 4, "revision": 1 }
  ],
  "unavailable": [
    { "interface": "hya.native.v3.host.CatalogReader", "reason": "UNAVAILABLE_REASON_REVISION_TOO_LOW", "hostRevision": 1 }
  ],
  "deprecations": [
    { "interface": "hya.native.v3.host.SessionStore", "methodId": 7, "removedAfter": "0.59.0" }
  ]
}
```

Rules:

- A missing **required** interface, or one below its minimum revision,
  fails the load with `FAILED_PRECONDITION` naming the interface. The host
  logs the bundle identity and the host's revision.
- A missing **optional** interface is listed in `unavailable`. The SDK
  reports it absent, and calls to it complete with `UNIMPLEMENTED`.
- `Describe` and `Negotiate` use the bundle table's `bootstrap_encoding`,
  so a bundle without a protobuf encoder can answer `Describe` in protojson.
  After `Negotiate`, the host picks one encoding from the bundle's list for
  host-originated calls. A call header may still name any encoding both sides listed.
- `InterfaceRequirement.interface` is the fully qualified protobuf service
  name. `min_revision` is a positive `uint32` and optional
  `min_host_release` gives the first supporting host release, when known.
- `DescribeResponse.concurrency` describes bundle dispatch as unspecified,
  serial or concurrent. `Export.interface_id` and
  `Registration.interface_id` are `uint32` dispatch IDs; their `uint64`
  handles must be nonzero. For existing exports and descriptors the host
  can derive a missing ID from the schema. An explicit ID lets a later
  bundle announce a registration kind the loader has never seen.
- Deprecation notices are logged once per load and exposed to `hya bundle
  info`.

Version strings above are illustrative.

### 2.3 Call example

A bundle reads the last 20 messages of a session with a field mask, then the
host completes the call. In C:

```c
static void on_done(void *user, uint64_t call_id, const hya_v3_status_t *st,
                    hya_v3_bytes_t response, const hya_v3_attachments_t *att) {
    /* Runs exactly once. `response` and `att` are valid until return;
       copy what must outlive this callback. */
    struct reader *r = user;
    if (st->code == HYA_V3_STATUS_OK) decode_messages(r, response);
    else log_status(r, st);              /* st->message names the callee */
    signal_done(r);
}

hya_v3_call_header_t h = {
    .struct_size      = sizeof h,
    .call_id          = next_call_id(),
    .interface_id     = r->ids.session_store,   /* from Negotiate */
    .method_id        = HYA_V3_SESSION_STORE_READ_PROJECTION,
    .encoding         = HYA_V3_ENCODING_PROTOBUF,
    .deadline_mono_ns = ctx->deadline_mono_ns,  /* inherited from the inbound call */
    .budget_ns        = ctx->budget_ns,
    .context_token    = ctx->context_token,
    .request          = { req_buf, req_len },   /* ReadProjectionRequest:
                                                   session, field_mask "session.messages",
                                                   range { tail: 20 } */
    .attachments      = { NULL, 0 },
};
host->invoke(host->ctx, &h, on_done, r, NULL);
/* req_buf stays valid until on_done returns (D9). */
```

This example uses the sized invocation tail. A bundle that only has the
v3.0 prefix uses `call` and saves the opaque cancel token it returns.

The call completes with one of: `OK` and a `ReadProjectionResponse` with the
projection revision; `DEADLINE_EXCEEDED` when `deadline_mono_ns` passes;
`CANCELLED` after `host->cancel_call(host->ctx, h.call_id)`; `PERMISSION_DENIED`
when the context token's scope does not cover the session; `UNIMPLEMENTED`
when the method is unknown to this host revision.

Cancellation is a request. It never runs the callback itself. If the callee
already completed, cancel does nothing; otherwise the callee completes with
`CANCELLED` or, if it finishes first, with its result. Either way
`on_done` runs once.

### 2.4 Conduit example

A provider bundle sends decoded deltas to the host on a `droppable` conduit
for live text and a `lossless_ordered` conduit for durable parts:

```c
hya_v3_conduit_desc d = {
    .struct_size        = sizeof d,
    .direction          = HYA_V3_BUNDLE_TO_HOST,
    .delivery_class     = HYA_V3_DELIVERY_DROPPABLE,
    .session_byte_cap   = 256 * 1024,   /* request; host may lower it */
    .message_type       = "hya.native.v3.stream.LiveDelta",
};
uint64_t live;
host->conduit_open(host->ctx, ctx->context_token, &d, &live);

/* Per decoded read, not per frame: */
hya_v3_conduit_push_result res;
host->conduit_push(host->ctx, live, &batch, &res);
/* Never blocks. res.accepted, res.dropped and res.credit_bytes report the outcome. */
```

The host drains on its own executor. On the receive side, the reader gets an
edge notification when the conduit goes from empty to non-empty, and the
writer gets one when free credit reaches `max_record_bytes` after `RESOURCE_EXHAUSTED`. Edge
callbacks must return without blocking and without calling back into the
same conduit; the receiver schedules a drain on its executor.

### 2.5 Evolving an interface

| Change | Allowed in | Mechanism |
| --- | --- | --- |
| Add a field to a request or response | revision bump | Protobuf field number never reused; protojson decoders ignore unknown fields |
| Add a method | revision bump | New `method_id`; older callees return `UNIMPLEMENTED` |
| Add an interface | none at the ABI | New `interface_id`; bundles list it as optional until they require it |
| Deprecate a method or field | revision bump with `deprecated` and `removed_after` | `removed_after` is at least three minor host releases after the release that deprecates it |
| Remove a deprecated method | the first release after `removed_after` | Calls return `UNIMPLEMENTED`; the ID is never reused |
| Add a field to a C table or header | `abi_major` unchanged | Append at the end; `struct_size` grows; readers ignore missing tail fields |
| Change a C signature, header field meaning, status semantics, conduit or slab semantics | `abi_major` 4 | Only these changes bump the major |

The `check-abi-v3` gate (HT-18) enforces the table against the committed
descriptor set. Until then the `.proto` files and the header are reviewed
against it by hand.

### 2.6 Coexistence and cutover

| Phase | ABI v2 | ABI v3 | Registry |
| --- | --- | --- | --- |
| HT-0 to HT-6, and HT-12 in Wave 2 (before HT-7.3) | `2.0.0`, loaded for all 19 native bundles; `abi-contract.lock` untouched; `check-abi` passes with zero lock churn (R1) | Specified (HT-12) | v1 only |
| HT-7.3 (`CHR-129`) | The single `2.0.0` → `2.1.0` bump (`versions.toml`, `ABI_SEMVER`, `update-abi-lock`, `hya-bundles` rebuild); ABI v2 then frozen at `2.1.0` through HT-17 (R1) | — | v1 |
| HT-13 to HT-16 | `2.0.0` until HT-7.3 lands, frozen `2.1.0` after; lock untouched by these milestones; loader unchanged | C layer (HT-13), services (HT-14), conduits (HT-15), SDK (HT-16); manifest `abi_version: 3` routes to the v3 loader | HT-16.3 adds v2 (`/.well-known/hya-registry-v2.json`, `/v2/**`) and marks v1 `deprecated` in docs and CLI warnings |
| HT-17 | Frozen `2.1.0`; still loadable for third-party bundles | 19 official native bundles ported at `0.2.0`; `default` profile on v2 Registry after HT-17.4 | v1 byte-compatible for `0.53.0`–`0.55.x` clients, with ABI v2 artifacts (`0.1.0` bundles, ABI `2.1.0`) |
| HT-18 | Removed from the host | Only native ABI | v1 sunset per HT-18 |

HT-13 runs in Wave 3 and HT-7.3 in Wave 5, so v3 work can land on either
side of the bump. R1 holds either way: only HT-7.3 changes
`abi-contract.lock`.

Registry paths are independent of the client API version and the native ABI
major: Registry v2 indexes artifacts keyed by ABI major, so a later ABI
major does not need Registry v3.

### 2.7 Disable and hot reload

Disabling or reloading a v3 bundle runs, in order:

1. Stop admitting new calls to the bundle; new calls complete with
   `UNAVAILABLE`.
2. Cancel the bundle's outbound work and signal its registered subprocesses.
   Close job registration and wait for the host supervisors to reap the children.
   Then close reverse RPC admission,
   cancel outstanding reverse calls and wait for terminal completion in both
   directions. Logging and release of existing host resources remain available
   to the bundle's stop methods.
3. Call `Service.Stop` on each exported service and wait for completion.
   Stop is idempotent and also accepts a service that never started.
4. Close every conduit the bundle owns or reads. Pending lossless items are
   reported in the close status.
5. Release known bundle exports in a batch and call the optional
   `finish(ctx)`. The bundle returns `OK` after disposing of its context and
   quiescing all threads that might use the host table. The host counts and
   reclaims outstanding host handles and slabs. When a peer cannot
   acknowledge quiescence, the host drops its RPC dispatcher and retains
   the C table anchor, outstanding handles, and any still-borrowed slab
   storage, so the peer can release them later.
6. The library stays mapped (D8). A reload gets a new generation ID and a
   separate table context. A new build loads from its own content-addressed path.

### 2.8 C11 conformance kit

The conformance kit exercises the ABI from a compiled shared library.
It checks table sizes, negotiation, service lifecycle, cancellation,
reverse calls, overload, stream credit, and slab ownership. The fixture
uses plain C11 and POSIX threads. Workspace CI builds it with the system
C compiler and runs the same harness used for author-supplied libraries.

From the repository root, build and check the reference fixture on Linux:

```sh
mkdir -p target
cc -std=c11 -Wall -Wextra -Werror -shared -fPIC -pthread \
  -I crates/hya-native-v3-wire/include \
  crates/hya-tool-loader/tests/fixtures/conformance.c \
  -o target/conformance.so
HYA_V3_CONFORMANCE_LIBRARY="$PWD/target/conformance.so" \
  CARGO_TARGET_DIR="$PWD/target" cargo test -p hya-tool-loader \
  --test v3_conformance -- compiled_library --ignored --exact
```

Set `HYA_V3_CONFORMANCE_LIBRARY` to the path of any shared library that
implements the profile below. The harness resolves `hya_v3_entry` from
the library directly in a supervised child process. Individual callback
waits have a five-second deadline. The parent kills and reaps the child
if the full run exceeds 15 seconds, including entry, invocation and
cleanup. Run the bundled fixture and fault cases with the following command.

```sh
CARGO_TARGET_DIR="$PWD/target" cargo test -p hya-tool-loader --test v3_conformance
```

The fault cases check the callback stream before any runtime filtering
can hide duplicate or out-of-order callbacks. They also check slab releases
and reject reverse calls outside the negotiated interface set. The raw
foreign-`free()` case runs in a separate process and requires a crash
after the fixture reports that it reached the invalid operation.

#### Conformance profile

- Export the v3 entry symbol and support protojson bootstrap via `call`.
  The current table includes `invoke`, `cancel_call`, `grant`,
  `release_handles`, and `finish`. Accept a shorter output table through
  `invoke` and populate only whole fields in its advertised capacity.
  Return `FAILED_PRECONDITION` for the wrong host ABI major or an
  undersized v3.0 input or output prefix.
- In `Describe`, require revision 1 of `hya.native.v3.host.SessionStore`
  and export revision 1 of `hya.native.v3.bundle.Service` (ID 101) and
  `hya.conformance.Stream` (ID 4096).
  Register a tool with schema name `conformance`. Use nonzero handles.
  `Negotiate` accepts a protojson grant for SessionStore revision 1 and
  rejects a request missing that required grant.
- `Service.Start`, `Service.Health`, and `Service.Stop` use the
  messages in `bundle.proto`. Health returns `healthy: true` after Start
  and `healthy: false` after Stop. After `release_handles`, Health,
  tool submission, and stream invocation with the released handles
  return `NOT_FOUND`.
- `Tool.SubmitBatch` uses the messages in `bundle.proto` with one item.
  For `operationId: "check"`, call `SessionStore.SessionExists` with
  `{"session":"conformance"}` and forward the tool call's context token.
  The host reenters the bundle's Health method before completing the
  reverse call. Return one tool completion with operation ID `check` and
  an output reference to attachment zero. Allocate that attachment through
  the host's `alloc_batch_buf`, write `{"exists":true}` into it, and
  transfer it as a slab attachment so the host owns its release.
  For `operationId: "reverse-error"`, request session `conformance-error`
  through the same reverse RPC and propagate its `ABORTED` status to the
  outer tool call.
  For `operationId: "wait"`, stay pending until cancelled. While that call
  is pending, reject another tool submission with `RESOURCE_EXHAUSTED`.
- The test stream uses interface ID 4096 and method ID 1. It takes a
  `bundle.ExportRef`, returns an empty terminal message (zero bytes or
  `{}`) with zero attachments, and emits two
  frames of shape `{ "items": [uint32, ...] }`. The first frame contains
  `[1,2]`, and the second contains `[3,4]`. Each frame consumes two item
  credits. The runner also cancels a fresh stream after the first frame,
  without granting credits for the second.
- Both cancelled calls complete exactly once with `CANCELLED`. The
  runner retains borrowed request storage until the library finishes,
  and checks for later frame or completion callbacks through `finish`.

## 3. Interface contract overview

The [ABI v2 to v3 contract map](../extend/abi-v3-contract-map.md) lists the
implemented header and schema paths and gives the migration destination for
each v2 method and type.

This section names every C-level element and its semantics. HT-12.2
(`CHR-149`) writes the normative header and protobuf files from it; field
order, padding and exact integer widths beyond those stated here are
HT-12.2's to fix.

### 3.1 Entry symbol

```c
/* The only exported symbol. */
hya_v3_status_code hya_v3_entry(const hya_v3_host_table *host,
                                hya_v3_bundle_table *bundle);
```

The host owns both table allocations. Before the call the host zeroes
`*bundle` and sets `bundle->struct_size` to the bytes it allocated. The
entry then:

1. Returns `FAILED_PRECONDITION` if `bundle->struct_size` is below the
   v3.0 table size.
2. Writes only fields that lie inside both `bundle->struct_size` and the
   bundle's own `sizeof(hya_v3_bundle_table)`. It never writes past the
   host's allocation.
3. Sets `bundle->abi_major = 3`, `bundle->bootstrap_encoding`, and
   `bundle->struct_size` to the bytes it wrote, the smaller of the two
   sizes.
4. Reads only host table fields inside `host->struct_size`.

The entry must not call any host function except `log`. It returns
`HYA_V3_OK` or a status code; a non-OK status fails the load.

### 3.2 Tables

Both tables start with the same header:

| Field | Type | Meaning |
| --- | --- | --- |
| `abi_major` | `uint32_t` | 3 |
| `struct_size` | `uint32_t` | Host table: bytes the host filled. Bundle table: in, bytes the host allocated; out, bytes the bundle wrote (section 3.1). Fields past it are absent. |
| `ctx` | `void *` | Opaque first argument to every function in the table |

The bundle table adds one scalar after the header:

| Field | Type | Meaning |
| --- | --- | --- |
| `bootstrap_encoding` | `uint32_t` | `PROTOBUF` or `PROTOJSON`; the encoding of `Describe` and `Negotiate` requests and responses. The host supports both. |

Host table functions:

| Function | Purpose |
| --- | --- |
| `call`, `cancel` | v3.0 prefix call and advisory cancellation by opaque token |
| `invoke`, `cancel_call(ctx, call_id)` | Start or cancel a counted bundle-to-host call |
| `grant(ctx, call_id, credits) -> status` | Add item credits to a bundle-to-host stream |
| `release_handles(ctx, ids, len)` | Release host-owned instance handles |
| `alloc_batch_buf` / `release_batch_buf` / `release_batch_bufs` | Host slab allocation and single or batched release by ID (D9) |
| `conduit_open`, `conduit_push`, `conduit_drain`, `conduit_close` | Conduit operations (D3) |
| `log` | Structured log line with bundle identity; callable from any thread |

Bundle table functions:

| Function | Purpose |
| --- | --- |
| `call`, `cancel` | v3.0 prefix call and advisory cancellation by opaque token. Bootstrap uses `call` |
| `invoke`, `cancel_call(ctx, call_id)` | Start or cancel a counted host-to-bundle call |
| `grant(ctx, call_id, credits) -> status` | Add item credits to a host-to-bundle stream |
| `release_handles(ctx, ids, len)` | Release bundle-owned instance handles |
| `finish(ctx) -> status` | Acknowledge generation quiescence and dispose of bundle context |
| `conduit_notify` | Edge notification for a conduit the bundle reads or writes |

Adding a function appends a field. Before reading an optional tail field in
C, use `HYA_V3_HAS_FIELD(table, table_type, field)` and check that its function
pointer is present.

### 3.3 Call header and completion

| Field | Type | Meaning |
| --- | --- | --- |
| `struct_size` | `uint32_t` | Header growth, as for tables |
| `call_id` | `uint64_t` | Unique per calling side for the life of the process |
| `interface_id` | `uint32_t` | Assigned in the `.proto`; never reused |
| `method_id` | `uint32_t` | Assigned per interface; never reused |
| `encoding` | `uint32_t` | `PROTOBUF` or `PROTOJSON`: `bootstrap_encoding` during `Describe` and `Negotiate`, and from the negotiated set on all subsequent calls |
| `deadline_mono_ns` | `uint64_t` | Absolute `CLOCK_MONOTONIC` deadline; 0 means none |
| `budget_ns` | `uint64_t` | Whole run budget for stage computation; 0 means none |
| `context_token` | `uint64_t` | Host-minted authority: bundle, session, call scope; valid until the call's terminal completion |
| `request` | `hya_v3_bytes` | Encoded request message, borrowed until terminal completion |
| `attachments` | `hya_v3_attachments` | Borrowed byte slices or slab IDs, valid until terminal completion |

The sized tail supplies `invoke(ctx, header, complete_cb, user, frame_cb)`
and `cancel_call(ctx, call_id)` in either direction. The v3.0 prefix keeps
`call(ctx, header, complete_cb, user, frame_cb, out_cancel)`, the four-argument
uncounted frame callback, and `cancel(ctx, token)`. A caller saves the
opaque token returned by `call` for cancellation. Zero means the call
cannot be cancelled through that slot. The Rust client uses the sized
tail for credited streams.

The header itself is borrowed through dispatch. The request and its
attachment table, `user`, and context token remain live through terminal
completion. Dispatch schedules work without waiting for a response. A reverse RPC can invoke the bundle
again and asynchronously await that result. Each side runs its own executor.

- Rejection completes through `complete_cb`. Every accepted call also
  completes exactly once, including when the caller drops its waiter.
- `cancel_call(ctx, call_id)` and prefix `cancel(ctx, token)` are idempotent
  advisory signals. If cancellation
  wins the race with terminal status selection, completion reports
  `CANCELLED` after the handler stops using the request. A frame already
  admitted before cancellation may finish. A late cancel has no effect.
- Counted streams start with zero credits. `frame_cb(user, call_id, bytes,
  attachments, item_count)` delivers a nonempty batch and consumes
  `item_count` credits. Grants are additive. A grant for a missing or
  terminal call returns `NOT_FOUND`, a cancelled call returns
  `CANCELLED`, a unary call returns `FAILED_PRECONDITION`, and arithmetic
  overflow returns `OUT_OF_RANGE` without changing credits.
- Frame delivery is sequential per call ID. Every frame callback returns
  before the terminal callback starts. Terminal status `OK` signals clean
  end-of-stream. A non-OK status delivers the application or transport
  error, including any detail. Neither terminal outcome consumes credit
  or waits for more credit. Response slices and attachment descriptors last
  through the receiving callback. Copy borrowed data or accept a transferred
  slab to retain it.
- A frame callback may grant more credit or schedule another RPC. It must
  return promptly. Cancel, grant and release must never invoke a callback
  inline. Finish may join the bundle's workers on a blocking thread and must
  never call back into the host. Work already running elsewhere may complete
  concurrently.

For example, a Rust host installs a `HostRpc` with its offered interfaces
and async dispatcher using `load_bundle_v3_with_host`. The dispatcher
receives `Incoming` with the full call options and the encoded `Payload`.
It returns a `Reply`, can await `Incoming::cancelled()`, and uses
`Incoming::send_frame(count, payload).await` for a stream. A caller obtains
a `V3Client` from `loaded.client()`:

```rust,ignore
let call = client.invoke(options, payload, Some(Box::new(consume_batch)))?;
client.grant(call.id(), 16);
let reply = call.wait().await;
let report = loaded.shutdown().await;
```

Re-entry does not grant additional authority. A callback with a file
reservation may use only effects scoped to that reservation and must avoid
operations that reacquire it. The PostWrite adapter defines those effects
in HT-14.3 and HT-15.5. A callback under a turn lease may use scoped storage
within that lease. It must avoid operations that acquire or await the same
turn lease. The admission adapter defines those routes in HT-14.2.

### 3.4 Status

Status codes use the gRPC numbering so protobuf tooling maps them directly:
`OK` 0, `CANCELLED` 1, `UNKNOWN` 2, `INVALID_ARGUMENT` 3,
`DEADLINE_EXCEEDED` 4, `NOT_FOUND` 5, `ALREADY_EXISTS` 6,
`PERMISSION_DENIED` 7, `RESOURCE_EXHAUSTED` 8, `FAILED_PRECONDITION` 9,
`ABORTED` 10, `OUT_OF_RANGE` 11, `UNIMPLEMENTED` 12, `INTERNAL` 13,
`UNAVAILABLE` 14, `DATA_LOSS` 15, `UNAUTHENTICATED` 16.

`hya_v3_status` carries the code, a UTF-8 message and optional encoded
`hya.native.v3.ErrorDetail` bytes. Every Rust C entry point uses
`std::panic::catch_unwind` and every C++ C entry point uses `try` /
`catch (...)`. Rust shims also catch unwinds during future construction and
polling. A failed call completes once with `INTERNAL` and message
`panic in bundle <bundle_id>: <payload>`. Status-code-only slots return
`INTERNAL` with the bundle identity in host diagnostics. Void housekeeping
slots log `INTERNAL` with the identity. A frame receiver that panics records
the error on the call, requests cancellation and consumes the C terminal
callback before delivering the error to its waiter. Terminal callbacks also contain
unwinds from application wakers during delivery.

A rejected or failed call releases received slabs and request storage.
Host instance handles exported from a reverse call are provisional until
successful completion. Failure reclaims them, and frame payloads cannot
publish them. Each call has its own unwind and resource ownership boundary.
Rust bundles must build with unwinding enabled. Process crashes and aborts
have the behavior in §1.7. `HostError` and `ToolError` variants map onto
these codes in HT-14.

#### Threading

Each generation using the Rust bundle shim owns a Tokio executor with one
worker for `CONCURRENCY_UNSPECIFIED` or `CONCURRENCY_SERIAL` and two for
`CONCURRENCY_CONCURRENT`. The shim uses the same number as its blocking
worker limit. One worker still allows independent calls to interleave when
they await. The host's v3 executor has two async workers and a separate
blocking pool capped at 16. The host never polls a bundle future, and the
bundle never enters or schedules onto a host runtime. C and C++ bundles
select their own executor and follow the same isolation and callback rules.

The C callbacks may run on any thread. They may do bounded bookkeeping, copy
borrowed bytes, transfer ownership or wake work. They must return without
waiting for RPCs, I/O, jobs, another callback, or an async executor. The
Rust transport queues host stream consumers in delivery order and runs
them on the host blocking pool. The caller controls the number of queued
items through granted credits. The host returns the terminal reply to its
Rust caller after earlier consumers finish. Rust bundle dispatch and its
reverse RPC awaiters run only on the bundle executor.

To use the Rust shim, enable `hya-native-v3-wire`'s `bundle-runtime` feature
and call `bundle_runtime::enter(bundle_id, host, output, || Config { ... })`
from the symbol shim, with application initialization inside the closure.
Use the chosen `Config.concurrency` in `Describe` as well. Dispatch receives
a call-scoped `Request` and returns a `Response`. Use `Request::frame` for
credited delivery and `Request::call_host` for a unary reverse call.

#### Deadlines and session notices

The host stamps an active run's absolute deadline on `CLOCK_MONOTONIC` and
its original, whole budget in nanoseconds. Tool, hook, driver, service and
other application invocations share the same header path. A caller that
already has an explicit pair can forward it via `CallOptions`. The first
handshake requests have no run scope. For an unbudgeted call both fields
are zero. A bundle forwards both fields unchanged when issuing a reverse
call on behalf of the request. The Rust shim does this in
`Request::call_host`. Subprocess cleanup remains available after the run's
deadline.

The host exposes `hya.native.v3.host.DeadlineService` (interface 8, revision 2).
Use a live token from `V3Client::invoke_for_session` to identify the owning
session. A missing, expired or foreign token returns `PERMISSION_DENIED`.
The host keeps the stage watermark on its run object across turns and
across bundle generations. It derives the stage from the whole run budget
using the existing wrap-up, final and grace windows. Both encodings use
the definitions in `host.proto`.

| Method | Request → response | Semantics |
| --- | --- | --- |
| `GetWatermarks` (1) | `Empty` → `GetWatermarksResponse` | Returns the current stage and the absolute window start times as `uint64` fields `wrap_up_mono_ns`, `final_mono_ns` and `over_mono_ns`. Stage precedence is over, final, wrap-up, normal. Unbudgeted calls return the default message. |
| `TakeNotice` (2) | `Empty` → `TakeNoticeResponse { DeadlineStage stage }` | Atomically takes the newly reached wrap-up or final notice, or returns `UNSPECIFIED` if no notice is due. Over is announced as final and skipped stages are not replayed. |
| `MarkNotified` (3) | `MarkNotifiedRequest { DeadlineStage stage }` → `Empty` | Advances the session watermark without delivering a notice. Accepts wrap-up, final and over (recorded as final). Other values return `INVALID_ARGUMENT`. |

For example, a headless hook calls `TakeNotice` with the token from its
`Intercept` request. If it takes wrap-up, the next tool for that session
receives `UNSPECIFIED` until final. Another session has its own watermark.

#### Subprocess registration and drain

The host offers `hya.native.v3.host.BackgroundJobs` (interface 9, revision 2).
A bundle calls `Register` to start a supervised direct child. The host
takes ownership before it returns the job ID, so dropping the reply or
panicking in the bundle leaves the child under host supervision. The
command receives an argument vector, inherits the host working directory
and environment, and uses the null device for its standard streams. Executables used here must supervise their own
descendants. Jobs are scoped to the bundle generation and survive the
originating call. Job RPCs accept a zero context token.

On CLI exit, SIGINT, SIGTERM or generation shutdown, the host closes the
corresponding admission gate, cancels each supervised child and waits to
reap it. The drain requires no acknowledgement from the bundle.

| Method | Request → response | Semantics |
| --- | --- | --- |
| `Register` (4) | `RegisterJobRequest { string program, repeated string args }` → `RegisterJobResponse { uint64 job, uint32 pid }` | Admits and launches one direct child. Closed admission returns `UNAVAILABLE`. An empty program returns `INVALID_ARGUMENT`. |
| `WaitForCancellation` (5) | `JobRef { uint64 job }` → `Empty` | Waits for a stop request or natural completion. An unknown job returns `NOT_FOUND`. Cancelling the wait leaves the supervisor running. |
| `Complete` (6) | `JobRef` → `Empty` | Waits for the host to reap the child. An already absent job completes immediately. |
| `Cancel` (2) | `CancelRequest { uint64 job }` → `CancelResponse { bool signalled }` | Signals a known child and returns whether it existed. The host still waits to reap it. |

For example, register `program = "sleep"` with `args = ["30"]`, then send
`Cancel` with the returned job ID followed by `Complete` to wait for reaping.
`Admit` (1) and `Drain` (3) remain reserved for the declarative host-run path
and currently return `UNIMPLEMENTED`.

### 3.5 Bytes, attachments and slabs

| Type | Ownership |
| --- | --- |
| `hya_v3_bytes { const uint8_t *ptr; size_t len; }` | Borrowed from the side that passed it, for the documented lifetime |
| `hya_v3_attachment { uint32_t kind; hya_v3_bytes bytes; uint64_t slab_id; uint32_t media; }` | `kind` is borrowed bytes or slab; `media` tags raw UTF-8 JSON, UTF-8 text or opaque bytes |
| Slab buffer | Allocated by `alloc_batch_buf(ctx, size, &slab_id, &ptr) -> status`. The allocating side owns it until it hands it off in a call, frame, or reply. The receiver owns release even on rejection. `bytes` names the initialized range within the allocation. |
| Slab release | `release_batch_buf(ctx, slab_id)` releases one. `release_batch_bufs(ctx, ids, len)` releases a batch. An ID must appear at most once in a transfer. Rust receivers take ownership of the allocation and release it when the returned `Slab` drops. |
| Instance handle | Each exporting side assigns 64-bit IDs without reuse within a generation. A proxy uses `(bundle_generation, handle_id)` as its identity within the exporting side's registry. Call `release_handles(ctx, ids, len)` in the exporting table, using `len = 1` for a single release. Unknown or previously released IDs have no effect. The Rust client reserves registered service handles for `Service.Stop` and rejects a direct release batch containing any of them. The Rust host reports outstanding host-owned handles and slabs through `ShutdownReport`. |

No pointer obtained from the other side is ever passed to `free`.

### 3.6 Conduits

| Operation | Semantics |
| --- | --- |
| `conduit_open(token, desc, &id)` | Opens a conduit in the token's scope with a direction, delivery class, message type, optional filter and requested per-session byte capacity. The host may lower the capacity. Returns the granted capacity and `max_record_bytes`. |
| `conduit_push(id, batch, &result)` | Writes a batch of records. Never blocks. Reports accepted, dropped or conflated counts and remaining credit. A batch containing a record larger than `max_record_bytes` is rejected whole with `INVALID_ARGUMENT`. |
| `conduit_drain(id, max_bytes, &batch)` | Reads up to `max_bytes` of records. The batch stays valid until the next drain or close. |
| `conduit_close(id, &status)` | Closes; reports undelivered lossless records. |
| `conduit_notify(id, edge)` | `READABLE` on empty to non-empty, `WRITABLE` when free credit reaches `max_record_bytes` after a `RESOURCE_EXHAUSTED` push. At most one pending notification per edge per conduit. |

Each record has a sequence number, an optional conflation key and payload
bytes. Delivery classes:

| Class | When full | Reader guarantees | Use |
| --- | --- | --- | --- |
| `lossless_ordered` | `push` accepts what fits and returns `RESOURCE_EXHAUSTED` with credit 0; the writer waits for `WRITABLE` | Every record, in order, exactly once | Durable events, tool results, part starts, tool state changes |
| `conflatable` | A record replaces the unread record with the same key | Latest value per key, in key-first-seen order | Transient state, status, busy and progress |
| `droppable` | The oldest unread records are dropped; a lag counter increments | A `LAG` marker with the dropped count precedes the next record, so the reader can resync from a cursor | Live deltas (`seq == 0`), observer feeds |

Capacity is enforced per session and globally in bytes. A push that would
exceed the global cap is handled as if the session cap were reached.

Forward progress rests on one invariant: **every record is at most
`max_record_bytes`, and `max_record_bytes` is at most the conduit's granted
capacity.** The host fixes `max_record_bytes` at open and reserves that many
bytes of the global cap for the conduit; if it cannot, `conduit_open` fails
with `RESOURCE_EXHAUSTED`. Hence an empty conduit always admits its next
record, and a `WRITABLE` edge always admits at least one record. A payload
larger than `max_record_bytes` travels as a slab buffer referenced by ID
from a record.

### 3.7 State handles

`StateHandle` methods live on the bundle's `Reducer` interface:

| Method | Semantics |
| --- | --- |
| `Init` | Returns the initial generation for a scope |
| `Apply` | Applies an ordered event batch to a generation and returns a new generation and its `resident_bytes`; the old generation stays readable until released |
| `Read` | Returns a field-masked view of a generation |
| `Release` | Frees a generation |

The host tracks the generation for each projection revision so owner and
observer reducers apply at one watermark, and historical replays use their
own generations.

### 3.8 Protobuf packages

HT-12.2 creates these under `proto/hya/native/v3/`:

| Package | Contents |
| --- | --- |
| `hya.native.v3` | `interface_id` and `method_id` options, `ErrorDetail`, `Encoding`, `DeliveryClass` |
| `hya.native.v3.handshake` | `Describe`, `Negotiate`, interface requirements, deprecation notices |
| `hya.native.v3.host` | Control services for the 50 used `HostRuntime` methods, `DeadlineService`, busy leases, `PreparedEventCapability`, stream governor configuration |
| `hya.native.v3.bundle` | `Service`, `Hook`, `Driver`, `BundleApi`, `UriHandler`, `Admission`, `Reducer`, `Tool` |
| `hya.native.v3.stream` | Conduit record types: live deltas, durable parts, observer events |
| `hya.native.v3.provider` | Segmented encode, framed decode, compact, OAuth state machine |

### 3.9 Notes for HT-12.2

- `proto/hya/native/v3/` sits outside the `boundary.toml` scan roots
  (`proto/hya/v2` is scanned). Keep core identifiers free of denied words
  anyway, including `channel`: use `conduit`.
- Assign `interface_id` and `method_id` as custom options in the `.proto`
  files so the C header is generated from them, not maintained by hand.
- Generate protojson golden files for every message with a 64-bit field and
  an unknown-field case.
- The header must compile as C11 and C++17 with no includes beyond
  `<stdint.h>` and `<stddef.h>`.
- Keep `abi-contract.lock` untouched; v3 gets its own check in HT-18.
