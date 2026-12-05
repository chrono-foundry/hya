# Kernel & Context Engine

At the heart of Hya (`crates/hya-backend/src/core_kernel`) is a deliberate split between **the irreducible agent loop** (*the Kernel*) and **everything optional layered around it** (*Full Mode*).

---

## 1. Context is $(m, g, w)$

A running session's state reduces to three pieces derived from the event log:

- **$m$ — Visible transcript:** The messages, tool calls, tool results, and compaction markers actually sent to the model on the next round.
- **$g$ — Completion criteria (`todo`):** The session's ordered checklist (`TodosUpdated`). Stored in the projection independently of $m$ so that even when old messages are wiped during a context reset, $g$ is carried forward intact.
- **$w$ — Workspace file observations:** Recorded `FilesObserved` and `FilesChanged` events tracking whether files on disk changed since the session last looked (powering conflict checks, undo snapshots, and `workspace.state` caching).

### Workspace file observations on Linux

File observation runs automatically in each session, including in bare mode.
The kernel registers inotify watches directly and inventories source files
while setting up the first checkpoint. Later checkpoints drain the inotify
queue to pick up source edits, new files, and renames. Changes during setup
trigger a fresh inventory so the first observation reflects the workspace.

Discovery skips symlinked directories, the `.git`, `target`, `node_modules`,
`.venv`, and `.dev` path components, and the workspace root's
`.hya/tool-output` and `.hya/local` directories. For example, an external edit
to `src/lib.rs` can produce a `FilesObserved { external: true, ... }` event at
the next checkpoint. A file explicitly read from `target/debug/` is checked for
later size and modification-time changes. Tools can read these paths under
the usual workspace permissions.

The tool scheduler shares a notification fence across each group of ready
receipts. At that fence it incorporates pending notifications without scanning
the journal or copying reader state. Reconciliation visits only paths newer
than the session's cursor. Each root keeps up to 4,096 cursors, evicts the least
recently used cursor when full, and removes cursors for deleted sessions.

Snapshot accounting runs automatically with file tools. For example, when
parallel `edit` calls replace two files with identical pre-edit contents, the
batch computes one SHA-256 digest on Tokio's blocking pool and stores one copy
for that session. The session completion lock covers the blob inventory read,
budget reservation, and publication. A snapshot that would exceed the 256 MiB
session budget records `FileState::Omitted { size, reason: "session_cap" }`.

Each changed call retains its own `FilesChanged { session, message, call,
files }` event for replay and revert, where `files` carries each path and its
prior state. The same store batch writes the blobs and folds tool observations
into `FilesObserved { session, external: false, files }` with the latest stamp
per path. Staged events preserve their receipt boundary. The `write` and
`edit` reservations cover the ordered post-write normalizers and snapshot
capture, so disjoint files can normalize concurrently.

The session folds observations into its file revision. After reconciling,
`workspace.state` returns a `"<session>:<file revision>"` string when a native
watch is available and an empty option otherwise.

---

## 2. The Three Primitives (`hya_core::kernel`)

Every turn uses `SessionEngine` to drive `kernel::drive`. The runtime composes
the enabled bundle registrations with that turn path. Round retries and the
80% context rewrite apply even when the turn has no hook entries.

Each round updates Context through three primitives:

| Primitive | What it means | Key Events |
| --- | --- | --- |
| **1. Model append** | What the model *claims* or *plans*: streamed text, private reasoning, and requested tool calls. Never treated as ground truth about the outside world. | `StepStarted`, `Text*`, `Reasoning*`, `ToolCallRequested`, `StepFinished`, `UsageRecorded` |
| **2. Tool append** | Deterministic observations from outside the model: a tool result paired with a call, or a user prompt. Invalid JSON tool arguments, unknown tools, and cancellations become structured `ToolError`s—never synthesized fake outputs. | `ToolResult`, `ToolError`, `TodosUpdated`, `FilesChanged`, `FilesObserved`, user `Message*` |
| **3. Rewrite** | Destructive context reset when the window fills up (or when the model calls `rewrite`): drops visible history before the current step and inserts a clean system marker repeating all prior user messages verbatim plus the current `todo` list ($g$). Dropped messages stay safely in SQLite for human replay. | System marker message + `ContextCompacted { strategy: rewrite }` |

The runtime loads installed bundles according to `bundles.builtin` in `config.toml` and applies each trusted Project’s bundle scope. Install the [official `default` profile](../extend/registry-protocol.md) for the complete bundle catalog. The global `--bare` flag (`hya --bare`, `hya server run --bare`, or `hya exec --bare`) selects the empty bundle set while keeping the compiled-in `hya-bare` agent, the 8 standard bare tools (`read`, `write`, `edit`, `bash`, `grep`, `todo`, `rewrite`, `skill`), optional native Code Mode, disk `AGENTS.md` guidance, skills, MCP, and plugins. Combining `--bare` with `--pure` (`hya exec --bare --pure`) also skips external `AGENTS.md`, disk skills, MCP servers, user/project plugins, and Code Mode for pure kernel benchmarks. Disk skill discovery stays disabled throughout the turn, including runtime rebinds. `--pure` is a separate axis that never reads the bundle selection.

### Streaming a round

The kernel folds the provider's canonical events into complete parts for
durable replay while emitting paced live deltas for interactive clients.
HTTP providers coalesce adjacent same-part deltas within a read. The kernel
calls `round::collect_batches` with a
`BoxStream<'static, Result<Vec<Event>, ProviderError>>`. Consumers with an
`EventStream` can call `round::collect` with individual events.

Within each read, the collector folds events in order and buffers pending
deltas by part. For example, a read containing `TextStart`, several
`TextDelta` events, and `TextEnd` produces live deltas with identical
concatenated text and persists the full text in a `TextReplace` snapshot.
The live timer starts only when a delta has to wait for the 17 ms pacing
interval. A part's pending deltas flush synchronously before replacement or
text or reasoning completion. Any remaining text and reasoning deltas flush
before partial-part persistence on round exit. Pending tool-input deltas are
dropped at a tool request or another flush, since the request carries the
complete input; a 2,560-call step therefore stays within the pacing interval. If a text
completion hook yields past the pacing deadline, the due delta publishes
before the next event in the same read. The store timestamps durable events.

`TurnEmit` stamps each published live envelope with `seq = 0` and a single
wall-clock read. Its live observer selection follows the registry's plugin
publication, the task's active hooks, and the session's captured hooks.
Dispatch order is process hooks, global plugins, then active session hooks
(or captured session hooks when there is no active chain). The first frame
after a publication refreshes that selection. An unchanged publication
requires zero hook lookups under locks and zero new hook chains per live
frame. The turn's cache holds weak references. Accepted observer deliveries
retain the chains they use through dispatch.

### Preparing a completion request

A turn keeps the rendered transcript between rounds to reuse text and tool
payloads. The cache follows the exact projection cut used by context preflight.
New events identify changed parts. The current assistant's step boundary,
transient notices, tool output eviction, compaction and rewrites, and model
attribution can also change what an existing row sends.

**Usage.** Request reuse is automatic in `hya --bare` and with the installed
`default` profile. For example, run `hya --bare exec "Read Cargo.toml and
summarize the workspace"`. The round after the read tool retains earlier
rendered parts, adds the tool result, and gives each HTTP candidate the same
message and schema buffers. Run the [E4 preparation check](../contributing/perf-harness.md)
to observe the difference.

**Host interfaces.** `RenderedTranscriptCache::update` takes the agent, an
immutable `Projection`, the requested model, attachment data, and the complete
set of payload invalidations from the preceding cut. The store tracks those
invalidations alongside the in-process projection fold. It returns the ordered `&[Message]`.
Initial rendering needs only the projection. The engine temporarily moves the
contiguous message buffer into the round request, then reclaims it after
streaming and request accounting. `CompletionRequestView<'_>` lends that request
and its tool schemas to `ProviderRouter::stream_view` or the equivalent
resolved-route entry point. These return canonical `BatchEventStream` events.
HTTP encoding applies candidate and wire metadata for the synchronous encoder
call, then restores the round metadata before sending the encoded body.
Non-HTTP routes receive an owned `CompletionRequest` through `Provider::stream`.

The renderer drops a part's token counts when its content or eviction
revision changes and repairs the affected message and transcript subtotals.
The latest user text resets the signed-reasoning subtotal, while a harness
notice leaves that subtotal in the current turn. Tool image results carry
omission-notice counts in the base subtotal. The latest assistant's last
step supplies the adjustment for replayed and over-budget images.

`before_round_cached` uses those subtotals to measure rewrite pressure.
Provider accounting adds the estimated suffix to the latest reported prompt
usage. Auto accounting also checks that the provider reported between half and
twice the local prefix estimate and uses the local estimate as a floor.
`RenderedTranscriptCache::request_tokens` prepares the local admission
estimate for the composed request. Each candidate selects its own reasoning
and image replay rules and checks the result plus `max_output_tokens`
against its context window.

`RenderedTranscriptCache::request_sha256` checkpoints the streaming SHA-256
state before the mutable message suffix. A change to the instructions,
schemas, or an earlier message invalidates that checkpoint. For example, a
tool result appended to the active assistant can reuse the digest state of
every earlier message. `StepStarted.view.request_sha256` remains the lowercase
hex SHA-256 of compact canonical JSON `[system, tools, messages]` with
recursively sorted object keys and preserved array order.

A `params_only` chat-params hook can patch scalar settings such as `system`.
`last_message` exposes the last message, while `full_history` exposes the whole
history and schemas. Host hook adapters read through `ChatParamsState::request`
and apply scalar edits through `patch_scalars(ChatParamsScalarPatch)`. For
example, a plugin changing only `max_output_tokens` keeps the transcript
subtotals and SHA-256 checkpoint in use across rounds. The adapter uses
`replace_messages(scope, Vec<Message>)` and `replace_tools(Vec<ToolSchema>)`
for scoped replacements. Scoped changes apply to
the current round and retries. The next round uses the original buffers and
updates them from the projection. For the current round, a last-message
replacement can reuse earlier token subtotals and hash state. Entire history
replacements use the reference token estimator, with results shared across
attempts with the same replay settings. A replacement that aliases a replayed
image ID in the shared history also uses the reference estimator on routes
that send tool images. Request-local instructions or schemas
are counted for the composed request.

### Composing the installed bundle set

| Surface / Capability | Official `default` profile installed (`profile = "full"`) | Empty set (`--bare`, `profile = "bare"`) | `--bare --pure` |
| --- | --- | --- | --- |
| Engine & Kernel loop | `SessionEngine` on `hya_core::kernel` | `SessionEngine` on `hya_core::kernel` | `SessionEngine` on `hya_core::kernel` |
| Bundles | Installed bundles selected by `bundles.builtin` and project bundles | None loaded | None loaded |
| Default agent | `hya-main` (the `default_agent` of `hya/core-agents`) | `hya-bare` (`hya_engine::BARE_AGENT_ID`) | `hya-bare` |
| Core tools | Built-in native ABI v3 bundles (`hya/hashline`, `hya/coding-extras`, `hya/multi-agent`, `hya/network`, `hya/agent-channels`, `hya/plan`, `hya/workflow`) + core `bash`, `skill`, and kernel `todo`/`rewrite` | 8 standard bare tools: `read`, `write`, `edit`, `bash`, `grep`, `todo`, `rewrite`, `skill` | 8 standard bare tools (`skill` catalog empty) |
| Built-in `code-mode` | Enabled when configured | Enabled when configured | Disabled |
| Context & external extensions | `AGENTS.md`, disk skills, MCP, user/project bundles and plugins | `AGENTS.md`, disk skills, MCP and plugins | Skipped |
| Compaction | `shake` + `remote` (`hya/compaction`) → Kernel `Rewrite` | Kernel `Rewrite` only | Kernel `Rewrite` only |

- **CLI usage:** `hya --bare` (interactive TUI/WebUI + auto-started `--bare` daemon), `hya server run --bare` / `hya server start --bare` (HTTP/gRPC server), `hya exec --bare "<prompt>"`, `hya exec --bare --pure "<prompt>"`, `hya --bare agent list`. "Bare plus A" is `profile = "bare"` with `enable = ["A"]` in `config.toml`.
- **Rust / config interfaces:**
  - `hya_backend::app::builtin_selection_for(bare: bool, bundles: Option<&str>) -> anyhow::Result<BuiltinBundleSelection>` is the one selection a CLI invocation resolves: `BuiltinBundleSelection::bare()` under `--bare`, else `--bundles <SPEC>`, else `HYA_BUILTIN_BUNDLES`, else `config.toml` `bundles.builtin`. `hya_backend::app::resolve_runtime(model, RuntimeFlags { bare, pure })` applies it: the selection decides the registered provider kinds (`hya_backend::app::provider_kinds::load`) before the providers resolve, and `RuntimeConfig::with_flags` carries it into the engine settings.
  - **One roster.** `hya_engine::AgentCatalog::new(bundles)` builds the agent roster from the enabled bundles alone. The default agent is the `default_agent` an enabled bundle declares (at most one may); when none does, the compiled-in `hya-bare` is part of the roster and is the default. `hya/core-agents` is an ordinary catalog bundle that declares `default_agent: hya-main`, so with it enabled `hya-bare` is not listed. All profiles construct the engine with `SessionEngine::new`; the application passes enabled native registrations through `with_rewriters` and the other extension builders.
  - The server's prompt-template commands come only from enabled bundles (`hya_backend::server::commands_from_bundles` into `AppState::with_bundle_commands`), so bare servers load no `hya/core-commands` (`GET /v2/commands` returns only workspace/skill/bundle commands; `GET /v2/agents` returns `hya-bare`; `GET /v2/bundles` reports zero built-in bundles). Session titles come from the `hya/session-title` bundle, not the server.

---

A tool may override `hya_tool::Tool::ends_turn(&self) -> bool` to make
its call a barrier in the current step. The engine drains earlier calls
before dispatching it. If the tool succeeds, the kernel stops the step and
the engine closes the later, unstarted calls. For example, a deliverable
submission tool returns `true` from `ends_turn` and `Ok(output)` on
successful submission. When a deadline notice addresses an agent with an offered
turn-ending tool, it names the tool the model can call to deliver its result.

## 2a. The Seven Standard Kernel Tools (`hya_core::kernel::tools`)

`hya-core` ships seven self-contained standard primitives so bare mode (`hya --bare`) and trimmed bundle profiles operate cleanly without requiring `hya/hashline`, LSP, formatters, or channel bundles:

| Tool | Purpose & Boundaries | Permission Action | Result Policy | Overridable? |
| --- | --- | --- | --- | --- |
| `read` | Read UTF-8 text files (with optional `offset`/`limit` paging), directories, images (`PNG`/`JPEG`/`GIF`/`WebP`), internal handles (`artifact://`, `skill://`, `local://`), and custom URI schemes registered as `DynamicUriHandler`s. Enforces `ProjectScope` on filesystem paths. | `Action::Read` (+ `Action::ExternalDirectory` outside `ProjectScope`) | `ToolResultPolicy::Coding` (50 KiB cap) | Yes (e.g. `hya/hashline`) |
| `write` | Create or overwrite workspace files (creating parent directories), `local://` scratch handles, or writable custom `DynamicUriHandler` URIs. `artifact://` and `skill://` are read-only. Enforces `ProjectScope` on filesystem paths. | `Action::Edit` (+ `Action::ExternalDirectory` outside `ProjectScope`) | `ToolResultPolicy::Coding` | Yes |
| `edit` | Replace one exact, unique literal occurrence of `old` with `new` in a workspace file or `local://` handle. Returns bounded diff metadata (`diff`, `filediff`). Contains zero hashline, LSP, or formatter logic. | `Action::Edit` (+ `Action::ExternalDirectory` outside `ProjectScope`) | `ToolResultPolicy::CodingWithDiff` | Yes |
| `bash` | Run shell commands in isolated process groups with timeout/run-budget yielding (`still_running`) and 30 KiB head+tail output capping with spill file. Exempt from `ProjectScope`. | `Action::Bash` | `ToolResultPolicy::Coding` | Yes |
| `grep` | Pure-Rust regex or literal file search respecting `.gitignore` and `.ignore`, glob filters (`glob`, `!` exclusion), context lines (`0–5`, clamped), lexical match limits (`1–200`, default `50`; values above `200` clamped with a warning, `0` rejected), binary/dotfile/symlink skipping, and `grep_budget` display capping. Standard `{line}:{text}` / `{line}-{text}` output with zero hashline anchors. | `Action::Grep` (+ `Action::ExternalDirectory` outside `ProjectScope`) | `ToolResultPolicy::Coding` (`grep_budget`) | Yes |
| `todo` | Atomic checklist operations (`add`, `edit`, `status`, `remove`) updating Context $g$ (`TodosUpdated`). Intercepted directly by the kernel loop. | Kernel-managed | Kernel-managed | **Never** (permanently reserved) |
| `rewrite` | Destructive Context reset keeping prior user prompts, current `todo` list ($g$), and model summary. Intercepted directly by the kernel loop. | Kernel-managed | Kernel-managed | **Never** (permanently reserved) |

### Usage & Interfaces

- **Invocation:** Call `hya_core::kernel::tools::builtin()` to obtain all seven tools in prompt order, paired with `hya_core::kernel::prompt::system_prompt(&workdir)` (or `prompt::compose(...)`).
- **Standard tool schemas:**
  - `read`: `{ "path": string, "offset"?: integer (>=1), "limit"?: integer (>=1) }`
  - `write`: `{ "path": string, "content": string }`
  - `edit`: `{ "path": string, "old": string, "new": string }`
  - `bash`: `{ "command": string, "timeout"?: integer (1..=86400), "cwd"?: string }`
  - `grep`: `{ "pattern": string, "path"?: string, "glob"?: string, "ignoreCase"?: boolean, "literal"?: boolean, "context"?: integer (0..=5, clamped), "limit"?: integer (1..=200; >200 clamped) }`
    For example, `{"pattern":"pub fn","path":"crates","glob":"**/*.rs","literal":true,"context":1,"limit":50}`
    finds declarations and includes one neighboring line on either side. Directory searches
    keep the first matching lines in path-component order, then line order. They stop
    after confirming one more permitted match so an exact hit count at the limit
    does not signal truncation. Warnings describe files reached during the search.
    Grep warns once per file when skipping logical lines over 1 MiB and continues at the next line.
  - `todo`: `{ "ops": Array<Add | Edit | Status | Remove> }`
  - `rewrite`: `{ "summary": string }`
- **Filesystem calls:** `read` validates the full UTF-8 file and counts its lines even
  for a small page such as `{"path":"notes.txt","offset":1,"limit":50}`. It
  keeps only the requested output within the coding budget. Directory scans
  and local `write` and `edit` operations run on blocking workers.
- **Shell spill files:** When a finished or stopped `bash` call prints more
  than 30,000 bytes, it normally publishes the complete scratch file to
  `.hya/tool-output/` by atomic rename. The result names it in
  `metadata.outputPath`. Scratch output has no crash-durability guarantee.
- **Dynamic URI scheme dispatch (`HandleRouter` + `DynamicUriHandler`):**
  - `ToolCtx::handles()` returns a `hya_tool::handle::HandleRouter` resolving internal `artifact://`, `skill://`, and `local://` handles (with projections `?lines=N[-M]`, `?head=N`, `?tail=N`, `?grep=<pattern>`, `?q=<.path>`) plus any dynamic URI scheme handlers carried on `ToolCtx::schemas` (`hya_tool::handle::UriSchemaPlane`).

  - Example:
    ```rust
    let ctx = ctx.with_uri_handler(
        custom_handler,
    )?;
    // `read` and `write` now delegate `custom://...` URIs through `HandleRouter`.
    ```
- **Permanent reservation of `todo` and `rewrite`:**
  - `hya_tool::RESERVED_KERNEL_TOOLS` / `hya_core::kernel::tools::is_reserved(name)` mark `todo` and `rewrite` as permanently kernel-exclusive.
  - `ToolRegistry` rejects registering or aliasing either name, ABI v3 bundle loading (`hya-tool-loader`) rejects bundles exporting either name, and `SessionEngine` advertises the canonical kernel schemas, and `kernel::drive` intercepts the calls.

### Bash file history

Consecutive exclusive model-issued `bash` calls can share a pre-image
while they use the same reserved Git checkout and leave its checked state
unchanged. A changed worktree or Git fingerprint closes the interval.
The file receipt precedes the mutating call's result in the same durable
append. Failed or yielded calls and calls requiring approval close the interval. For
example, a no-op followed by a write to `notes.txt` can share a receipt,
while two writes each record their own preceding state. A single-call
receipt uses `FilesChanged.call = Some(call_id)` and a shared receipt uses
`None`. Both use the assistant message ID for `/undo`. Path-scoped tools
keep their own call attribution. If a caller abandons an active Bash call,
its capture holds the turn and workspace reservation through process
cleanup and receipt publication.

The runtime caches Git layout and the last sampled file state by the
canonical checkout root. Reuse requires an unchanged repo-wide
`WorkspaceWatches` revision and an unchanged Git fingerprint. The revision
covers tracked or unignored paths even in directories excluded from session
workspace observations. The fingerprint uses device, inode, size, and
nanosecond modification time for `HEAD`, its symbolic ref chain,
`packed-refs`, the worktree index, and the common directory's `info/exclude`.
A linked worktree uses its own `HEAD` and index and the common Git directory
for shared refs. A changed worktree revision, index, or exclude file triggers
a new status sample. The cached HEAD tree is refreshed when the HEAD
fingerprint changes. An unavailable native
watch forces a fresh status sample.

### Bash process groups and run shutdown

`bash` captures stdout and stderr in one file per call. Normal completion
follows the shell leader on all supported Unix platforms. Once the leader exits
and the call accepts the result, the supervisor releases its own reservation
reference and stops supervising the group so detached `&` jobs can outlive both
the call and run shutdown (redirect both streams to keep their logs). The
engine continues to hold the step's workspace reservation through file capture,
after-hooks, and result publication; conflicting follow-up tools can start once
publication finishes. If the call is cancelled or abandoned before accepting
normal completion, the supervisor stops the process group before releasing its
capture tracker and workspace reservation. The reservation covers the Project
roots and the command's working directory.

A shell still running at the per-call wait limit can yield with
`exit_code: null`, a `still_running` string, and
`metadata.{pgid,outputPath,exitPath}`. Yielding releases the workspace
reservation when the foreground snapshot and receipt publish. Follow-up
Bash calls can inspect the output or stop the group. Run shutdown stops groups
still under supervision, and yielded jobs record an exit file containing the
shell's JSON exit code or `137` after a forced stop. Cancellation and a hard
budget stop also kill the original process group, including its child
processes and worker threads. A descendant that moves to another process
group falls outside that cleanup.

---

## 3. Built-in Kernel Safeguards

Before a model round, the engine reserves a step slot at the session's
recursion depth. The model stream has its own permit, released when collection
ends or the round retries. The step slot covers its tool batch. Leaf tool
execution uses a separate pool, leaving orchestration and nested waits free
to make progress at the next depth. See the [Config v3 admission policy](../reference/configuration.md#admission).

Because both bare mode and full mode share `hya_core::kernel`, every agent gets three tricky edge-case protections automatically:

1. **Malformed tool-call JSON guard:** If a model cuts off mid-JSON or appends trailing garbage to tool arguments, the decoder records `{"invalid_json_arguments": ...}` and the kernel returns a clean `ToolError` telling the model to resend valid JSON—without crashing the stream or poisoning future provider requests.
2. **Dropped-reasoning detection:** Some OpenAI-compatible gateways silently strip replayed private reasoning tokens between tool rounds, causing reasoning models to suffer sudden amnesia. The kernel compares round-over-round prompt token counts (`curr.prompt < prev.prompt + prev.reasoning / 2`) and injects a one-time notice telling the model to write key findings in visible text or `todo` items instead of relying on private thinking.
3. **Reasoning-only deadline guard (`--time-budget`):** The first nonempty reasoning delta arms a timer for the next deadline stage the session has yet to receive (WrapUp or Final). The wait extends at least through the reasoning grace (3% of the run budget, clamped to 15–30 seconds and limited to half the time remaining before the end-of-run reserve). When WrapUp is the selected checkpoint, the wait is also at least the lesser of 90 seconds and half the time remaining before Final. For example, in a 900-second run, a step starting 600 seconds in gets a 90-second WrapUp wait. A step starting at Final gets 27 seconds of grace if the session has yet to receive the Final notice.

   At expiry, the collector processes up to 16 immediately ready read batches
   in order (individual events for `round::collect`). `TextStart`, `TextDelta`, `ToolInputStart`,
   `ToolCallRequested`, and `MessageFinished` disarm the guard. EOF and
   provider errors take the usual stream completion and error paths. If the
   stream is still open and has emitted only reasoning, the collector records
   a `DeadlineCut` with the stage and the accumulated reasoning. It persists the
   reasoning text, clears provider replay data for the cut step, and gives
   the next round a notice quoting up to the first 2,400 and last 4,000
   characters.

---

## 4. Context Reduction Ladder (80% Threshold)

Before every model round, the kernel measures window pressure against **80% of the effective compaction window** (and sends a Goal checkpoint notice once per compaction epoch at **60%** when `todo` is offered):

```text
effective_window =
  compact_max_context == 0         -> model_max_context
  model_max_context == 0           -> compact_max_context
  otherwise                        -> min(model_max_context, compact_max_context)

used = max(last round's prompt + output, usage-anchored request count, local token estimate)
threshold = effective_window * 8 / 10
```

By default `compact_max_context` is `400_000` (so 1M-window models checkpoint at `240K` and compact at `320K`, while smaller models such as `128K` use their own window, and unknown/local models with `max_context = 0` fall back to `400K`). Hard prompt admission always checks the model's raw `max_context`. Set `context.compact_max_context = 0` in `config.toml` or `HYA_COMPACT_MAX_CONTEXT=0` to disable the cap and use raw `max_context`.

The engine reuses the system prompt, tool schemas, and their estimated tokens while the round's runtime generation, model, workdir, and initial context stay the same. Active `tool.visibility` hooks can still change the tool list at each round. Part estimates are reused within the turn, with reasoning and tool-image replay evaluated against the current request.

The persisted `ViewRef.request_sha256` is the lowercase SHA-256 of the compact JSON array `[system, tools, messages]`. Object keys are sorted recursively and array order is preserved.

When `used > threshold`, the kernel runs registered `hya_context::rewrite::Rewriter` extensions in order, re-measures after any change, and runs its own `Rewrite` only if the prompt is *still* above 80%:

```mermaid
flowchart LR
    Check{"used > 80% window?"} -->|No| Send["Send model round"]
    Check -->|Yes, Full Mode| Shake["1. shake (hya/compaction)<br/>Spill stale tool outputs to artifact://"]
    Shake --> Re1{"Still > 80%?"}
    Re1 -->|No| Send
    Re1 -->|Yes, Responses/Codex/Grok| Remote["2. remote (hya/compaction)<br/>Provider /responses/compact"]
    Remote --> Re2{"Still > 80%?<br/>(or unsupported route)"}
    Re2 -->|No| Send
    Re2 -->|Yes (or --bare)| Rewrite["3. Kernel Rewrite<br/>Structured handoff + files + user prompts + todo list"]
    Rewrite --> Send
```

- **`shake` (`context_evicted`):** Provided by the official native ABI v3 bundle `hya/compaction`. Evicts completed tool outputs outside the last `keep_recent` (default `6`) messages/steps, spilling bodies ≥ 512 bytes to `artifact://...` so the model can still `read` them back if needed. Eviction notices are persisted as `Event::Extension { bundle: "hya/compaction", kind: "context_evicted", payload }` and folded by the bundle's [ABI v3 reducer](../extend/native-v3-reducers.md) into `projection.extensions["hya/compaction"]`; its `tool_output_overrides` set `PartProjection::Tool.eviction_notice`, so prompt prefixes stay byte-stable for provider KV caching. With `hya/compaction` disabled no reducer folds these records, and old evicted outputs are sent in full again (the kernel's 80% `Rewrite` still bounds the window).
- **`remote` (`ContextCompacted { strategy: native }`):** Calls upstream `/responses/compact` on routes that support native window folding (falling back to `host.ModelCaller.CompactWindow`), persisting `HYA_COMPACTED_CONTEXT` plus the active `todo` list.
- **Kernel `Rewrite` (`ContextCompacted { strategy: rewrite }`):** When no extension brings the prompt below 80% (or in `--bare`), the kernel preserves the current step tail via `StepCut` (falling back to a full cut only when a single step alone exceeds the threshold), runs a fail-open structured summarization call (`ModelHost::summarize_window`, tools disabled, `<think>` omitted, instructions placed after `<history>`), appends mechanically tracked `<modified-files>` / `<read-files>`, and retains prior user prompts and the `todo` list verbatim. On subsequent rewrites, `<previous-summary>` is fed forward so valid findings persist while superseded claims are dropped.
- **Manual `/compact` & `/summarize`:** Acquires the session turn lease, tries `remote` first, and falls back to Kernel `Rewrite` (`threshold: 0`, marked `manual: true`).
- **Configuration (`hya/compaction`):**
  - Set `keep_recent` in `~/.config/hya/bundles/hya/compaction.toml`. The rewriter reads it on first use, with `HYA_COMPACTION_KEEP_RECENT` taking precedence.
    ```toml
    [compaction]
    keep_recent = 6
    ```
  - The ABI v3 `hya/multi-agent` bundle reads its terminal handoff cap at startup. See the [handoff migration example](../guide/limits-and-tuning.md#configuration-interface).
  - Context settings are core settings, read whatever bundles are enabled: `config.toml` `context.token_accounting` (`auto`, `provider`, or `estimate`; env `HYA_TOKEN_ACCOUNTING` wins) and `context.compact_max_context` (`u32`, default `400000`, `0` disables the cap; env `HYA_COMPACT_MAX_CONTEXT` wins). They drive window occupancy measurement, compaction thresholds, and reach rewriters via `RewriteCtx`.

  - Extension event schemas (`Event::Extension`, `bundle: "hya/compaction"`):
    - `kind: "context_status"`: `{ "tokens": u64, "source": "provider" | "estimate", "mode": "auto" | "provider" | "estimate", "threshold": u64 }` → folds into `projection.extensions["hya/compaction"].context_status`.
    - `kind: "context_evicted"`: `{ "parts": [{ "part": string, "notice": string }] }` → folds into `projection.extensions["hya/compaction"].evicted_parts`; the reducer's `tool_output_overrides` set `PartProjection::Tool.eviction_notice`.
  - Disabling `hya/compaction` (via `--bare` or `bundles.builtin.disable = ["hya/compaction"]`) skips loading `libhya_compaction` and relies strictly on Kernel `Rewrite`.

### Runtime changes during a turn

Root turns check the catalog input and publication generations between model
rounds. A changed generation refreshes the binding before the next model call.
The runtime watches the installed bundle registry and its SQLite WAL, the
active configuration and permissions files, and the bundle and plugin roots
of bound Projects. Filesystem notifications arrive asynchronously. When native
watching is unavailable, the runtime polls filesystem metadata. Server bundle,
permission, and provider mutations invalidate the relevant runtime views
immediately.

For example, after editing `.hya/plugins/example/plugin.toml` in a registered
Project with full trust, the next bind uses the new declaration. Use the
existing catalog refresh operation to retry a source that previously failed
without editing its declaration. Send `POST /v2/bundles:refresh` with
`{"directory":"/absolute/project/path"}` to refresh that Project and the
installed catalog. The response reports the generation, scope, published
bundles, and source errors. [Catalog.RefreshBundles](../protocol/api-reference.md#catalogrefreshbundles)

Provider model references accept bare model IDs and `provider/model` IDs.
The first claiming route wins. A turn retains each resolved route and its
metadata by model ID for the current provider catalog publication. A new
provider router clears that turn cache. Credential
resolution watches the data directory for replacements of `auth.json`. For
example, `hya auth login anthropic` updates the key used by an already configured
Anthropic route. When a login adds or changes an OAuth credential, the
published route selects the newly saved issuer's registered OAuth flow. The
provider's configured protocol and base URL still govern requests.
Concurrent OAuth refreshes for the same provider share one in-flight request.

### HTTP request bodies across retries

HTTP completion routes prepare one JSON body for each engine request revision,
route publication, served model ID, reasoning effort, and set of extra
headers. Each transport attempt sends the same bytes with
`Content-Type: application/json` by default. The route resolves authentication
again for every attempt, so a refreshed bearer after a 401 or 403 applies
to the next POST. An engine round retry with the same request reuses the
prepared body as well.

This happens automatically for ordinary turns, including routes supplied by
native provider bundles. For example, when an attempt receives a 401 and
the refreshed attempt receives a 503 that exhausts the HTTP retry budget,
the next engine open can resend those bytes with the new bearer. Native
protocols still return a JSON value from their encoder and can change it
and the extra headers through `Protocol::post_encode` before serialization.

The built-in OpenAI Chat route keeps encoded message and tool-schema
segments for the duration of the turn. It reuses the unchanged transcript
prefix and updates replay-dependent segments when reasoning becomes
visible or the active tool-image round changes. The outgoing JSON retains
the same field order and content as the OpenAI Chat value encoder.
