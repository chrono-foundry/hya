# Permissions and Execution v2: compiled decisions, grouped approval and scoped grants

Status: accepted (HT-5.1, `CHR-118`). Implementation: HT-5.2 to HT-5.4
(`CHR-119..121`), HT-6 (`CHR-175`, `CHR-122..126`) and HT-7 (`CHR-127..130`),
with the single ABI v2 bump in HT-7.3 (`CHR-129`).

This record fixes how Hya decides whether a tool call may run, how calls that
need approval are grouped and answered, how an answer becomes a scoped
capability grant, and how decisions feed the parallel tool scheduler. It
replaces the per-call ask path described in
[Projects, permissions, and trust](../guide/projects-and-permissions.md) and
keeps its rule syntax, `permissions.toml` schema and Project trust unchanged.
Every symbol and line reference below was checked against `e2ce51f5`.

The page has three parts:

1. [Introduction](#1-introduction): today's path, what it costs, the eight
   decisions, the mode and hook inventory, the security invariants and the
   non-goals.
2. [Model walkthrough](#2-model-walkthrough): the pipeline, a worked step
   with six calls, grants, late checks, revocation, legacy clients,
   saved rules, and the rollout under Locked Ruling R1.
3. [Interface definitions](#3-interface-definitions): host-only Rust types,
   effect classes, group-key normalization, the additive `hya.v2`
   `Interactions` contract and its opt-in rule, the HT-7.3 event and
   projection additions, the limits, and the version changes.

## 1. Introduction

### 1.1 Today's path

The kernel records tool requests in provider order. It delegates contiguous
batches to the engine, which applies `tool.execute.before` hooks, compiles
permission decisions, and parks calls that require approval. The engine
dispatches independent ready calls together, using the effect rules in
[§3.2](#32-effect-classes). After-hooks and result publication share a
per-session completion lock. The projection updates each completed part in
place, so transcript order follows the request even when results finish out
of order.

The permission plane still checks the tool invocation and any resources
requested by the tool body. The server publishes pending approval groups and
routes responses through `RespondInteraction`. Nested tools resolve and
authorize their own calls and stage their own after-hook events.

### 1.2 What it costs and what v2 must fix

| Fact | Source | Consequence |
| --- | --- | --- |
| Permission costs 0.05 ms per call, including two cached projection reads | [CHR-97 report](../contributing/perf-baselines/report.md), candidate C10 | The decision itself must not read the projection. Target: under 2 µs. |
| External directories are canonicalized on every call | `turn.rs:1258` | Filesystem work moves out of matching and runs once per distinct path. |
| An earlier approval can delay conflicting calls | `ToolGate::execute_step` | Independent allowed calls can start while a group waits. |
| Every call that needs approval opens its own interaction | `pending/permission.rs:121` | 2,560 edits in one directory produce 2,560 prompts. Asks must coalesce. |
| Answers are only "once" or "always" | `interaction.proto:93` | Users need scopes between those two, with use budgets and revocation. |
| Interceptors and `permission.approve` see one call at a time | `permission.rs:632`, `permission_mode.rs:256` | Hooks should run once per group, not once per call. |
| A saved "Always allow" for an external directory becomes `ExternalDir(<dir>)` in `permissions.toml` (`permissions_control.rs:107`), and configured `ExternalDir` rules match descendants (`directory_matches`, `crates/hya-backend/src/tool/permission/policy.rs:303`, tested at `policy.rs:1368`) | code | A persisted directory approval must keep ADR-0026's exact-directory meaning (§2.7). |
| Interactive SLO: permission reply and mode switch p99 ≤ 200 ms | [Performance SLOs](../contributing/perf-slos.md) | A reply or mode switch must re-decide parked calls without a store round trip per call. |

### 1.3 Decisions

v2 consists of eight decisions. Each names the requirement it serves.

**D1. Pure synchronous decision over a per-session snapshot.** Each session
owns one immutable, `Arc`-shared `CompiledPermissionSnapshot` with a
monotonic `generation`. It compiles every policy input of the session: user,
preset and Project rules from `permissions.toml` (and SQLite
`saved_permission` rows when standalone), the session's and lineage root's
`SessionPermissionMode`, the Project trust level (`none`, `limited`, `all`),
the turn's `external_dirs` and `additional_directories`, and the active
scoped grants the session may use. `CompiledPermissionSnapshot::decide(&ResolvedSubject)`
is synchronous: no filesystem syscall, no projection or store read, no
`await`, and under 2 µs at p99 for the snapshot in §3.6. Paths reach it
already canonical through a `CanonicalPathCache` (§3.1) that calls
`resolve_path` (`crates/hya-backend/src/tool/project_scope.rs:161`) and so keeps its
dangling-symlink containment (`project_scope.rs:175`). Interceptors,
`permission.approve` and user prompts are asynchronous and run only for a
`NeedsApproval` outcome. Requirement: C10's per-call cost leaves the hot path,
and many concurrent steps can be decided without contention.

**D2. Pre-hooks before subjects.** `tool.execute.before` runs across the
step's calls before subject extraction, path canonicalization, batch
evaluation and effect computation, as it does today per call
(`tool_gate.rs:104` precedes `tool_gate.rs:174`). The decision and the prompt
therefore always see the rewritten input. Within one step, each distinct raw
path is canonicalized once. Containment is judged on the canonical path, so a
symlink inside a root that resolves outside every root becomes an
`ExternalDirectory` subject for the canonical target directory, and a `deny`
rule matches the canonical path as well as the spelled one. Requirement: a
hook cannot smuggle a path past the decision, and a symlink cannot escape
`ProjectScope` (`project_scope.rs:24`) or a `deny` rule.

**D3. Three outcomes and group keys.** A decision is `Allow`, `Deny` with a
model-facing reason, or `NeedsApproval` with one or more
`ApprovalGroupKey`s (§3.3). One call can need several groups: an edit outside
the Project needs `ExternalDir(<exact canonical dir>)` and
`Edit(<canonical parent dir>/*)`. The call runs only when all its groups
allow it, and any denied group denies it. Checks made during execution (a
`webfetch` cross-origin redirect, a dynamic URI handler, a nested
`code-mode__run` call) use the same snapshot and join the same per-session
group table. Requirement: one answer covers every subject with the same key,
whether it arose before or during execution.

**D4. Scoped capability grants.** Approving a group with scope `step`,
`turn` or `session` issues a `ScopedGrant` on the group key. A grant may
carry a use budget. One use is charged when a call passes the execution gate
and starts. A use is refunded only when the call is cancelled before it
starts, never when the tool fails at runtime. Grants expire when their scope
ends. Scope `call` issues no grant and releases only the members the client
displayed. Scope `always` persists the approved selector. The configured permission
control saves concrete Tool, Skill, and MCP selectors in `permissions.toml`.
Selectors that need exact-directory or specialized shell or web matching use
SQLite `saved_permission` rows. A standalone server also uses SQLite for
ordinary concrete group approvals (§2.7). An
`ExternalDirectory` grant uses `MatchMode::ExactDirectory`: it covers exactly
one canonical directory (ADR-0026, `external_directory_grant_matches`,
`permission.rs:551`) and never a subdirectory. Child sessions inherit the
lineage root's mode and saved rules, as today. They use the root's `turn` and
`session` grants only while every canonical root of their own `ProjectScope`
lies inside the issuing roots and the parent's live Project roots. Requirement: users can approve "for the rest of
this step or turn" without editing rules, and a grant never reaches further
than the key and scope the user saw.

**D5. Grouping without blocking.** `NeedsApproval` calls coalesce per session
by group key, onto an existing pending group when one exists. A session has
at most `MAX_PENDING_GROUPS` (32) pending groups. A call whose key would open
a group beyond the cap fails at once with a `Deny` reason that tells the model
to narrow or batch its request. A group has no member cap: members are paged
with `ListInteractionMembers` (§3.4). All pending groups of a step are
published when the step is decided. The step's `allowed` partition starts at
once, and newly authorized members are released as each group is answered.
The scheduler runs allowed and released calls subject to their effects and
the tool concurrency limits. A file subject normalizes to its canonical parent
directory, a simple single `bash` command to `<argv0> <subcmd> *`. A
compound or hazardous command (`$(...)`, backticks, redirects, pipes, `;`,
`&&`, `||`) keeps its full text and never widens to a benign prefix.
Requirement: 2,560 edits in one directory produce one prompt, an approval
never stalls allowed work, and grouping cannot turn `git status && curl x |
sh` into an approval of `git status`.

**D6. Snapshot lifetime and live revocation.** An `Allow` pins the snapshot
`generation` it was decided under. At the execution gate, just before
`Tool::execute`, a call whose pinned generation is no longer current is
decided again under the current snapshot. A new `deny` rule, a mode switch, a
trust change or a grant revocation therefore applies to every call that has
not started, including calls parked behind a group or a scheduling conflict.
A call that has started runs to completion. Requirement: revocation and mode
switch take effect before the next start, within the 200 ms interactive SLO.

**D7. Six effect classes.** Every resolved call has one effect class:
`ReadOnly`, `WorkspaceWrite`, `ProcessExec`, `NetworkExternal`,
`SessionControl` or `Irreversible` (§3.2). HT-5.3 assigns it statically and
reports it per group; HT-6 refines it per call. The class supplies the mode
fallback (the `read_only` and `file_edit` inputs of
`PermissionModel::fallback`, `permission.rs:115`), the default scope offered
for approval, and the scheduler's conflict rules. Groups of `Irreversible`
calls default to `call` scope and groups with an `ExternalDirectory` key
default to `step`. Neither ever preselects a wider scope. Requirement: one
classification drives policy defaults and safe parallelism.

**D8. Transitional wire rollout and the single ABI bump (R1).** The rollout
keeps old clients working and the ABI lock unchanged until one planned bump:

- A legacy `PermissionResponse` with `persist = false`, whether `Allow once`
  (`allowed = true`) or `Reject once` (`allowed = false`), applies scope
  `call` to the FIFO head member only. The server publishes
  `InteractionResolved` for the old interaction id and, if `N - 1 > 0`
  members remain, mints a fresh `Interaction.id` from the next head and
  publishes `PermissionRequested` for it. The TUI
  (`packages/hya-tui/src/state/prompts.ts:226`), ACP
  (`crates/hya-backend/src/acp/mod.rs:308`) and routed CLI
  (`crates/hya-backend/src/server/v2:284`) deduplicate by id, so they see a
  new request: they never hang and never decide for a member they were not
  shown.
- HT-5 (`CHR-119..121`) and HT-6 (`CHR-175`, `CHR-122..126`) leave
  `abi-contract.lock` untouched: `check-abi` stays at `2.0.0` with digest
  `2e4340ea4bd9e7fd…`. The snapshot, the batch evaluator, grants and effect
  metadata live in host-only modules (§2.9). Nothing is added to the
  ABI-hashed sources, including `crates/hya-backend/src/tool/{tool,permission,post_write}.rs`,
  `crates/hya-runtime-abi/src/host.rs`, `hya_proto::Event` and
  `SessionProjection`.
- HT-7.3 (`CHR-129`) is the only change to `abi_version` (to `2.1.0`),
  `ABI_SEMVER` and `abi-contract.lock`, together with the
  `chrono-foundry/hya-bundles` rebuild and republication. It moves the
  compact batch-decision and grant events into `hya_proto::Event` and the
  active grants into `SessionProjection` (§3.5).
- HT-7.1 (`CHR-127`) adds the grouped `hya.v2` `Interactions` contract. The
  server sends its new fields and events only to callers that opt in, so a
  pre-HT-7 client never receives a field its strict decoder rejects (§3.4).
  HT-7 raises `minimum_backend_version` in `versions.toml` and
  `minimumBackendVersion` in `packages/hya-tui/frontend-version.ts`, so a new
  frontend never sends the new requests to an old backend.

Requirement: Locked Ruling R1 (`.plan/p22/ledger.md`), and no released client
hangs, fails to decode, or over-grants during the overlap.

### 1.4 Mode and hook inventory

v2 keeps every mode and hook. The table lists what each one does with the
three outcomes.

| Mode or hook | Where | v2 behavior |
| --- | --- | --- |
| `default` | `SessionPermissionMode::Policy(PermissionModel::Default)`, `permission_mode.rs:62` | `ReadOnly` falls back to `Allow`, everything else to `NeedsApproval`. |
| `accept_edits` (`acceptEdits`, `auto_edits`) | `permission.rs:64` | Also `Allow` for `WorkspaceWrite` inside `ProjectScope`. |
| `plan` | `permission_mode.rs:64` | `Allow` only for `ReadOnly`; mutations need approval. |
| `dont_ask` (`dontAsk`) | `PermissionModel::resolve_ask`, `permission.rs:107` | `NeedsApproval` becomes `Deny` with reason "requires approval (dont_ask)". No group is opened and no `PermissionRequested` is published. Explicit grants and `allow` rules still allow. |
| `bypass` (`bypassPermissions`, `yolo` label) | `permission.rs:72` | `NeedsApproval` becomes `Allow`; no group is opened. Explicit `deny` still wins unless `bypass_ignores_deny = true`; that setting's semantics are unchanged. |
| `manual` (wire) | `MANUAL`, `permission_mode.rs:24`; `derive_plane` | The process policy with a process-level `danger` or `bypass` lowered to `default`, as today. |
| `yolo` (wire) | `YOLO`, `permission_mode.rs:26`; `mode_permission_plane`, `permissions.rs:263` | `bypass` when a policy exists, else `danger`. |
| `allow`, `strict`, `danger` (legacy `permissions.toml` labels) | `PermissionModel::from_label`, `permission.rs:78` | `allow` approves unmatched subjects; `strict` asks even for reads; `danger` skips every check including `deny`. Unchanged. |
| `<bundle-id>/<mode-id>` | `SessionPermissionMode::Bundle`, `permission_mode.rs:43`; `ModeApprover`, `permission_mode.rs:227`; `HookPoint::PermissionApprove`, `crates/hya-runtime-abi/src/extensions.rs:134` | `manual` policy. For each new group, after the `permission.ask` chain defers, `ModeApprover` asks the bundle's `permission.approve` hook once with the group's head subject. |
| `permission.ask` hooks | `HookPoint::PermissionAsk` (`extensions.rs:132`), `BundlePermissionInterceptor` (`crates/hya-backend/src/engine/bundle_hooks.rs:20`); the one official override is `hya/workspace-files` (see the [ABI v2 inventory](../extend/abi-v2-inventory.md)) | Consulted once per new group, with the group's head `(Action, Resource)`, before the group is shown to a user. |
| JS plugins (`permission.ask` over JSON-RPC) | `PermissionBridge`, `crates/hya-backend/src/plugin/permission_bridge.rs:25` | Same as above: once per group. |
| Interceptor answers | `Decision`, `permission.rs:420` | `AllowOnce` and `AllowAlways` allow the members present when the answer arrives, with scope `call`. An interceptor never persists a rule; this matches today, where `AllowAlways` under a policy only allows (`permission.rs:1462`). `Reject { feedback }` denies those members with `feedback` as the model-facing reason. `None` defers. |
| `tool.execute.before` | `HookPoint::ToolExecuteBefore` (`extensions.rs:105`); fail-closed per `crates/hya-backend/src/bundle/prepare/mod.rs:700` | Runs first (D2), per call, in model order. A veto ends that call with `blocked by plugin: <reason>` and leaves the rest of the step alone. |
| `tool.execute.after` | `HookPoint::ToolExecuteAfter` (`extensions.rs:107`); `apply_tool_execute_after_hooks` (`tool_gate.rs:483`) | Runs after each call that reached a result, including calls denied by the decision, whose result is a `ToolError::Permission`. The existing guard stays: a hook may observe a permission error but cannot replace it (`was_permission_err`, `tool_gate.rs:304`; checked at `tool_gate.rs:333`). So no after-hook can turn a denied call into a success. |
| `!cmd` own calls | `PermissionPlane::approving_own_call` (`permission.rs:1026`), granted only in `crates/hya-backend/src/engine/engine/shell.rs` | `Bash` and `Tool` subjects that would need approval are allowed without opening a group. Explicit `deny`, `dont_ask` and `ExternalDirectory` still apply. |
| Non-interactive callers (BundleApi) | `PermissionPlane::check_non_interactive`, `permission.rs:1335` | `NeedsApproval` fails closed as `Deny`. |
| Nested `code-mode__run` calls | `TurnNestedTools::call`, `nested_tools.rs:82` | Each nested call is resolved and decided like a top-level call. Each nested call has its own `ToolCallId` for permission checks, after-hooks, and staged commits. |
| MCP tools | `McpTool::execute`, `bridge.rs:96` | `batch_decide` extracts `(server, tool)` up front, so the in-tool `assert` of `Action::Mcp` finds the call's approval and does not ask again. |
| Plugin tools | `PluginTool::execute`, `plugin_tool.rs:47` | Activation tools: `batch_decide` extracts `(plugin, tool)` up front, as for MCP. A non-activation plugin tool's callback calls get a fresh `ToolCallId` (`plugin_tool.rs:67`) and are decided as late checks. |

### 1.5 Security and audit invariants

Each invariant has an acceptance predicate that HT-5..HT-7 turn into a test.

| ID | Invariant | Acceptance predicate |
| --- | --- | --- |
| I1 | Explicit `deny` wins. | For every mode except `danger`, and except `bypass` with `bypass_ignores_deny = true`, and for every grant set, `decide` returns `Deny` for a subject that matches a `deny` rule. Property test over modes × grant scopes. |
| I2 | A decision is pure. | Deterministic counters in the test harness show zero projection reads and zero filesystem syscalls inside `decide` and `batch_decide`. A `--release` bench over the §3.6 snapshot reports `decide` p99 < 2 µs, and `batch_decide` of 2,560 calls, including deduplicated canonicalization, < 5 ms. |
| I3 | The decision and the prompt see the rewritten input. | A `tool.execute.before` hook that rewrites `path` from inside the Project to `/outside/x` produces `NeedsApproval` with `ExternalDir(/outside)`, and the interaction's sample shows `/outside/x`. |
| I4 | Canonical containment. | The symlink cases `safe.txt -> ../.ssh/id_rsa` and `cfg -> .env` yield `ExternalDirectory` and `Deny` exactly as on `main`. A dangling symlink is judged by its target. An `ExternalDir(/a)` grant or persisted approval does not cover `/a/b`; a configured `ExternalDir(/a)` rule still does (`policy.rs:1368`). |
| I5 | Grouping never widens past its key. | 2,560 in-project file calls that differ only by filename under one directory form 1 group. For every compound sample in `bash_nested_substitutions_env_prefixes_and_input_redirection_cannot_bypass_rules` (`policy.rs:1581`), the group pattern equals the trimmed full command. Property tests show `batch_decide` classifies every call as single-call `decide` does, in order. |
| I6 | A persisted approval covers exactly its key. | For every group whose `available_scopes` include `always`, the persisted rule or row parses, and the rebuilt snapshot decides `Allow` for every member and for no subject with a different key. File-directory keys never offer `always` (§3.3). |
| I7 | Revocation precedes the next start. | Park a call behind a group, approve with scope `turn`, revoke the grant, release the call: it is not executed and returns to `NeedsApproval`. The same for a mode switch to `plan` (on the session or its lineage root), a newly added `deny` rule, and a trust change, with concurrent turns. |
| I8 | Budgets are exact. | A grant with budget n lets exactly n calls start. A call cancelled before start refunds its use; a call that starts and then fails does not. |
| I9 | Legacy replies never hang or over-grant. | A fake client that deduplicates by interaction id answers a 3-member group with `persist = false` three times (any mix of allow and reject): exactly one member is decided per answer, the interaction id rotates three times, each answer is followed by `InteractionResolved(old)` and, while members remain, `PermissionRequested(new)`, and the turn completes in the TUI, ACP and SDK harnesses. |
| I10 | `dont_ask` and `bypass` open nothing. | Under `dont_ask`, a `NeedsApproval` subject yields `ToolError` with the reason and zero pending groups; under `bypass`, zero pending groups. |
| I11 | Caps fail fast. | With 32 groups pending, a call with a new group key returns `Deny` with the narrowing hint at once, and no interaction is opened. |
| I12 | Allowed work does not wait. | In a step with 100 `Allow` calls and 100 `NeedsApproval` calls, including the case where call #0 needs approval, all 100 allowed calls start and complete before any approval reply (from HT-5.4). |
| I13 | Lineage grants stay in scope. | A child session whose roots include a directory outside the parent's `ProjectScope` is not allowed by the root's `turn` or `session` grant for the same key; a child inside it is, and an `ExternalDir` grant covers only its exact directory. |
| I14 | Narrow defaults for dangerous groups. | An `Irreversible` group has `default_scope = CALL`; a group with an `ExternalDir` key, `STEP`. |
| I15 | No unseen member is approved. | A group response with `member_watermark = w` and scope `CALL` releases no member with `join_seq > w`, even after displayed members were cancelled and others joined. |
| I16 | Old clients always decode. | A pre-HT-7 `hya-sdk` streaming a session and the global stream, and calling `ListInteractions` and `GetBootstrap`, against an HT-7 server with grouped approvals and grant changes in flight, decodes every frame. |
| I17 | Every unexecuted call is explained. | Each call that does not run ends with a `ToolError` whose message is the model-facing reason; cancelling or ending a turn clears its pending groups and wakes their parked futures. After HT-7.3, replaying the event log rebuilds the same active `turn` and `session` grants. |
| I18 | The ABI lock is stable until HT-7.3. | On every HT-5 and HT-6 commit, `cargo run --locked -p xtask -- check-abi` passes with the `2.0.0` lock. |

### 1.6 Non-goals

- No change to rule syntax, the `permissions.toml` schema (`schema_version =
  1`), presets, or Project trust.
- No sandbox. `bash` can still reach anything the account can. Command rules
  remain the only control over it, as the guide states.
- No protection against a path being swapped between the decision and the
  tool's own open; that window exists today too.
- No inferring `Irreversible` from shell text. A `bash` call is
  `ProcessExec`; heuristics would give false assurance.
- No scoped grants from hooks. `permission.ask` and `permission.approve` keep
  the `Decision` type, which has no scope field.
- No new `HookPoint` and no new hook arguments. Hook redesign belongs to
  HT-10 and ABI v3 permission interfaces to HT-14.
- No persistence of `call` or `step` grants, no grant sharing across
  lineages, and no recursive `ExternalDir` grants or persisted approvals.
- No rewriting of `ExternalDir` rules already saved in `permissions.toml`;
  they keep descendant matching (§2.7).
- No model-based or heuristic auto-approval.
- No ABI v2 change except HT-7.3's single bump.

## 2. Model walkthrough

### 2.1 Pipeline

For one model step (the tool calls of one round):

```text
calls (model order)
  │ 1. tool.execute.before per call, in order        (async, may rewrite or veto)
  │ 2. resolve: subjects, (server|plugin, tool), effect class   (sync)
  │ 3. canonicalize distinct raw paths once           (CanonicalPathCache; I/O here only)
  │ 4. snapshot.batch_decide(resolved)                (sync, pure, generation G)
  ├── allowed ───────► schedule when conflict-free and capacity is available ─► gate ─► execute
  ├── denied ────────► ToolError(reason)
  └── needs_approval ► per-session group table; every new group published now
                          │ permission.ask chain → permission.approve → PermissionRequested
                          ▼
                       answer → ScopedGrant / call release → generation G+1
                          └─► released members ─► gate ─► execute
gate: if pinned G ≠ current G', decide again under G';
      charge one use of each budgeted grant the decision relied on; start
```

`generation` advances on every change that can alter a decision: a mode
switch on the session or its lineage root, a rule edit in `permissions.toml`
or `saved_permission`, a Project trust change, a `ProjectScopeRefresh`
catalog rebind (`crates/hya-backend/src/app/project_scope.rs`), a change
of the turn's `external_dirs`, and a grant being issued, exhausted, expired
or revoked. An ordinary budget charge or refund does not advance it: the
remaining budget is an atomic counter inside the shared `ScopedGrant`. Only
the charge that exhausts a grant, or a refund that makes an exhausted grant
usable again, publishes a new generation. Reading the current generation is
one atomic load.

### 2.2 Worked example: one step with seven calls

Setup: Project root `/repo`, mode `default`, `allow = ["Bash(cargo test *)"]`,
no grants. The model emits one step:

| Call | Tool and input |
| --- | --- |
| c1 | `read {path: "src/lib.rs"}` |
| c2 | `edit {path: "src/lib.rs", …}` |
| c3 | `read {path: "Cargo.toml"}` |
| c4 | `read {path: "/opt/sdk/include/a.h"}` |
| c5 | `edit {path: "/opt/sdk/include/a.h", …}` |
| c6 | `bash {command: "cargo test -p hya-tool"}` |
| c7 | `bash {command: "git status && git diff"}` |

1. **Hooks.** `tool.execute.before` runs for c1..c7 in order. None vetoes.
2. **Resolve.** Effects: c1, c3, c4 `ReadOnly`; c2, c5 `WorkspaceWrite`; c6, c7
   `ProcessExec`. c7's parse is compound (`&&`). Both Bash calls are exclusive.
3. **Canonicalize.** The five path subjects share three distinct paths.
   `/opt/sdk/include` is outside `ProjectScope`.
4. **Decide** under `G = 7`. `batch_decide` returns:

   | Call | Partition | Groups |
   | --- | --- | --- |
   | c1 | `allowed` (read-only fallback) | |
   | c2 | `needs_approval` | g1 `Edit(/repo/src/*)` |
   | c3 | `allowed` (read-only fallback) | |
   | c4 | `needs_approval` | g2 `ExternalDir(/opt/sdk/include)` |
   | c5 | `needs_approval` | g2, g3 `Edit(/opt/sdk/include/*)` |
   | c6 | `allowed` (rule `Bash(cargo test *)`) | |
   | c7 | `needs_approval` | g4 `Bash(git status && git diff)` |

5. **Publish and run.** The `permission.ask` chain defers for g1..g4, so the
   server publishes four `PermissionRequested` events at once: g1
   (`member_count = 1`, default scope `turn`), g2 (`2`, `step`), g3 (`1`,
   `step`, because the call also needs an external directory) and g4 (`1`,
   `step`). g4's pattern is the full text; no `Bash(git status)` key exists.
   c1 and c3 can run together. c3 can finish while c2 awaits approval,
   and the transcript still shows c1, c2, c3 in provider order. The
   allowed Bash call c6 waits for every earlier call to finish.
6. **Answers.**
   - g2 with scope `step`: c4 is released, passes the gate and runs. c5 still
     waits for g3.
   - g3 with scope `call`: c5 is released. The generation changed since its
     decision, so the gate decides it again, finds the g2 grant and the call
     release, and runs it.
   - g1 with scope `turn` and budget 3: c2 runs and uses 1 of 3. Two more
     edits of files directly in `/repo/src` in this turn run without asking;
     `/repo/src/sub/x.rs` has key `Edit(/repo/src/sub/*)` and asks.
   - c6 runs after c1 through c5 finish. A denial on g4 closes c7 with a
     `ToolError`. If approved, c7 runs after c6 finishes.
7. **Expiry.** At the end of the step the `step` grant on g2 expires. At turn
   end g1's grant expires with its remaining use.

### 2.3 Grants: scope, budget, lineage

| Scope | Covers | Ends | Stored |
| --- | --- | --- | --- |
| `call` | The displayed members the answer releases (the head member only, for a legacy answer) | When those calls finish | Not stored |
| `step` | Subjects with the grant's key in the same step of the same session | When the step's last call finishes | `ScopedGrant` |
| `turn` | Subjects with the grant's key until the issuing session's turn ends | `MessageFinished` of that turn | `ScopedGrant`; `SessionProjection` from HT-7.3 |
| `session` | Subjects with the grant's key in the lineage until it closes | Session close or revocation | `ScopedGrant`; `SessionProjection` from HT-7.3 |
| `always` | Subjects the persisted rule matches, in every later session | Rule deletion (`DeleteSavedRule`, `/rules`, `hya permissions revoke`) | `permissions.toml` rule; SQLite `saved_permission` row standalone and for every `ExternalDirectory` key |

A grant covers a subject when the subject's key equals the grant's key
(`MatchMode::Key`), or, for an `ExternalDirectory` key, when the canonical
directories are equal (`MatchMode::ExactDirectory`). Coverage is never a
glob, so a grant cannot cover more than the key the user saw.

Budget example: a `turn` grant for `Bash(cargo build *)` with budget 2. Three
matching calls pass the decision. Two charge a use at the gate and start. The
third finds the budget exhausted, which publishes a new generation, and
returns to `NeedsApproval` as a new group. If the user cancels the turn while
the second call is still queued, that use is refunded. If the first call
exits non-zero, its use is not refunded.

Lineage example: the root session works in `/repo` and grants
`Edit(/repo/src/*)` for the `session`. A child session spawned with roots
`[/repo]` edits `/repo/src/lib.rs` without asking, and an
`ExternalDir(/opt/sdk/include)` session grant covers that one directory for
it too. A child whose roots include `/other` cannot use either grant, because
its scope is not inside the parent's `ProjectScope` (I13). The child's own
snapshot includes the root's grants that pass this test and advances its
generation whenever the root's grants change. Mode and saved rules are
inherited as today, through the lineage root's `SessionPermissionModeSet` and
the shared rules.

### 2.4 Late checks

A check made while a tool runs calls `decide` on the session's current
snapshot and joins the session's group table on `NeedsApproval`:

- **`webfetch` redirects.** A redirect to another origin is a new
  `Action::WebFetch` subject for the target URL. The `webfetch` tool lives in
  the official bundle repository and checks it through
  `PermissionPlane::assert`. Its key is `WebFetch(<scheme>://<host>[:port]/*)`.
- **Dynamic URI handlers.** A `DynamicUriHandler`
  (`crates/hya-backend/src/tool/handle/mod.rs`) that reaches a resource outside
  the call's approval asserts it the same way.
- **Nested `code-mode__run` calls.** Each nested call is resolved, decided and
  grouped like a top-level call. Its member id is `(parent ToolCallId,
  ordinal)`. The interaction's sample members name the nested tool and its
  input, not `code-mode__run`.

The calling tool's future waits on the group while other calls continue.
Cancelling the calling call removes its members from every group:

- If a group is left with no members, it resolves itself and publishes
  `InteractionResolved`.
- If the cancelled member was the group's displayed FIFO head (`join_seq ==
  displayed_head_join_seq`) and other members remain, the server immediately
  publishes `InteractionResolved(old_id)` and opens a fresh `InteractionId`
  bound to the new FIFO head (`PermissionRequested(new_id)`). A late legacy
  `persist = false` reply targeting `old_id` sees `old_id` already resolved
  (`applied = false`) and can never apply to the replacement head.

### 2.5 Mode switch and revocation

A mode switch appends `SessionPermissionModeSet` on the lineage root, as
today (`SessionEngine::set_permission_mode`, `permissions.rs:186`), and the
engine publishes a new snapshot generation for every session of that lineage.
Then:

1. Pending groups are decided again under the new snapshot. This replaces
   `PermissionRequests::reevaluate_tree` (`pending/permission.rs:280`). Groups
   that become `Allow` or `Deny` resolve and publish `InteractionResolved`.
   Groups that still need approval stay open with the same id.
2. Calls allowed under the old generation but not yet started are decided
   again at the gate (D6).

Example: three edits are queued behind a conflicting edit of the same file.
The user switches to `plan`. The running edit finishes. The three queued
edits reach the gate, see the new generation, are decided as `NeedsApproval`,
and join one group instead of running.

`RevokeSessionGrant` publishes a new generation, and the same gate rule
applies.

### 2.6 Responses and legacy clients

A group's members wait in a FIFO queue. Each member gets a `join_seq` from a
per-group counter when it joins. Every published view of the group carries
the `member_watermark`, the highest `join_seq` it includes. A response acts
only on the members it was rendered from:

| Response | Effect |
| --- | --- |
| Group `ALLOW` with scope `CALL` | Releases the waiting members with `join_seq ≤ member_watermark`. |
| Group `ALLOW` with `STEP`, `TURN`, `SESSION` or `ALWAYS` | Issues the grant (or persists the approval) on the key. Every waiting member with that key is covered by it, including members that joined after the watermark, because the user approved the key for that scope, not a list of calls; any later call with the key would be allowed without a prompt in the same way. |
| Group `DENY_GROUP` | Denies the waiting members with `join_seq ≤ member_watermark`, with the response's reason. |
| Group `SPLIT_INDIVIDUAL` | Replaces the group with one interaction per waiting member with `join_seq ≤ member_watermark`. They share the original group's slot for the cap. |
| Legacy `persist = false` (`Allow once` or `Reject once`) | Applies strictly to the bound FIFO head member (`displayed_head_join_seq`) of `old_id`, as scope `call`. If that head was already cancelled, `old_id` has already rotated and the stale reply returns `applied = false`. |
| Legacy `allowed = false, persist = true` | Rejects every waiting member of the current group and resolves its interaction. Future calls can ask again. |
| Legacy `allowed = true, persist = true` | Scope `always` for the key, as a group `ALLOW` with `ALWAYS`. If the key does not offer `always` (§3.3), the reply fails with `INVALID_ARGUMENT`, as `validate_savable_grant` does today (`pending/permission.rs:555`), and the group stays open. |

Members are never counted, only bounded by the watermark, so a member that
was cancelled and a new member that joined cannot trade places. Each published
`Interaction.id` also binds to `displayed_head_join_seq`, rotating immediately
whenever that head resolves *or* cancels while other members remain: the server
publishes `InteractionResolved(old_id)` and then `PermissionRequested(new_id)`
with the next head and the new `member_count`.

Example: g2 above has two members. An old TUI shows c4's subject and answers
"Allow once". c4 runs. The server publishes `InteractionResolved(g2)` and
then `PermissionRequested(g2′)` with c5 as head and `member_count = 1`. The
old TUI prompts again. "Reject once" on g2′ denies c5 alone in the same way.

### 2.7 Saved rules

- Existing `allow`, `ask` and `deny` lists, presets, Project lists and
  `additional_directories` compile into the snapshot with today's precedence:
  `deny`, then `ask`, then `allow` across all scopes.
- Existing SQLite `saved_permission` rows and native exact grants
  (`PermissionPlane::grant_saved`, `permission.rs:1114`) compile into the
  snapshot's saved grants.
- The configured permission control writes concrete Tool, Skill, and MCP
  approvals to the TOML `allow` list. `hya permissions list` shows them and
  `hya permissions revoke <id>` removes them. For these three actions, an
  exact matching TOML allow satisfies an ask in the compiled snapshot. Broad
  allow selectors keep their existing tier. Explicit denies retain their
  mode-specific precedence.
- Other compiled group approvals use typed SQLite selectors under the issuing
  Project or globally when the ask has no Project. Exact and normalized
  selector rows use separate host storage scopes. Normalized shell and web
  selectors apply to their built-in actions. A matching saved selector
  satisfies an explicit ask.
- **`ExternalDirectory` stays exact.** A configured `ExternalDir(/a)` rule in
  `permissions.toml` matches `/a` and its descendants (`directory_matches`,
  `policy.rs:303`; tested at `policy.rs:1368`), and that meaning is kept for
  every rule a user wrote or saved before HT-5.4. The rule syntax has no
  exact-directory form, so an `always` approval of an `ExternalDir` key is
  never written there. HT-5.4 persists it as a SQLite `saved_permission` row
  (`action = externaldirectory`, resource `<dir>/*`, `project_id` of the
  session's Project or `global`), even when a `PermissionsControl` is
  present. Such rows are installed with `GrantScope::Project` or
  `grant_saved` (`crates/hya-backend/src/server/pending.rs:75`) and
  match through `external_directory_grant_matches`, which compares one
  canonical directory. HT-5.4 also lists these rows next to the TOML rules
  in `ListSavedRules` (today `saved_rule_rows` returns only TOML rules when a
  control is present, `crates/hya-backend/src/server/v2/catalog.rs:954`) and deletes
  them through `DeleteSavedRule`.
- `/rules`, `hya permissions list|revoke` and `DeleteSavedRule` keep working,
  and deleting a rule or row publishes a new generation.
- Legacy action-wide rows (`pattern = "*"`) keep their meaning. v2 never
  writes new ones.

### 2.8 Rollout under R1

| Phase | Ticket | Delivers | ABI lock | `minimum_backend_version` |
| --- | --- | --- | --- | --- |
| HT-5.1 | `CHR-118` | This record | `2.0.0`, unchanged | unchanged |
| HT-5.2 | `CHR-119` | Per-session `CompiledPermissionSnapshot` and `ResolvedSubject`; pure `decide`; `CanonicalPathCache`; generation publication on every input change listed in §2.1; projection reads removed from the per-call path | unchanged | unchanged |
| HT-5.3 | `CHR-120` | Batch step boundary on `ToolGate`; `tool.execute.before` across the step first; `batch_decide` with the `allowed`/`denied`/`needs_approval` partitions and group metadata; §3.3 normalization; static effect classes; up-front `(server, tool)` and `(plugin, tool)` extraction | unchanged | unchanged |
| HT-5.4 | `CHR-121` | `ScopedGrant`s, budgets, expiry, revocation at the gate; per-session pending groups with the cap; all groups published up front; the `allowed` partition runs at once (serially) and members are released as replies arrive; legacy FIFO-head rotation for `Allow once` and `Reject once`; exact `ExternalDir` persistence (§2.7) | unchanged | unchanged |
| HT-6 | `CHR-175`, `CHR-122..126` | Per-call event staging (HT-6.6); call-aware effect classes and descriptor declarations; conflict-aware parallel waves (HT-6.2) | unchanged | unchanged |
| HT-7.1 | `CHR-127` | Additive `hya.v2` grouped approval with opt-in (§3.4); `ListInteractionMembers`, `ListSessionGrants`, `RevokeSessionGrant`; `SessionGrantChanged` | unchanged | raised to the HT-7 release version |
| HT-7.2, HT-7.4 | `CHR-128`, `CHR-130` | TUI, ACP and SDK grouped approval; CLI and docs | unchanged | — |
| HT-7.3 | `CHR-129` | `hya_proto::Event` and `SessionProjection` additions (§3.5); `abi_version = "2.1.0"`, `ABI_SEMVER`, `cargo run -p xtask -- update-abi-lock`; `hya-bundles` rebuild and republication | `2.1.0`, the only bump | — |

Before HT-7.3, grant changes and batch decisions are not in the event log.
`turn` and `session` grants live in host memory and are lost on daemon
restart; affected calls ask again, so a restart fails closed. Every
unexecuted call is still recorded as a `ToolError` (I17).

### 2.9 Notes for HT-5..HT-7 implementers

**Placement.** `abi_contract_digest_v2` (`crates/hya-runtime-abi/src/abi.rs:237`)
hashes the token stream of every file in `hya_tool::tool::NATIVE_ABI_SOURCES`
(`crates/hya-backend/src/tool/tool.rs:39`), `post_write.rs`, the five
`hya-runtime-abi` sources (`lib.rs`, `error.rs`, `host.rs`, `extensions.rs`,
`abi.rs`), and the `hya-proto` list in `crates/hya-proto/build.rs` (including
`event.rs`, `projection/session.rs` and `tool_error.rs`). Comments, formatting
and `#[cfg(test)]` items do not count (`crates/hya-proto/src/abi_norm.rs`);
any other token does. So, until HT-7.3:

- Put the snapshot, `ResolvedSubject`, normalizers and `batch_decide` in
  `crates/hya-backend/src/tool/permission/policy.rs` or in submodules it declares
  (`permission/policy/<name>.rs`); per-session snapshot cells and the path
  cache in `crates/hya-backend/src/engine/engine/permissions.rs`; the batch step
  boundary in `crates/hya-backend/src/core_kernel/kernel/mod.rs` (keeping `rewrite` and
  `todo` inline) and `crates/hya-backend/src/engine/engine/turn/tool_gate.rs`; group
  parking and id rotation in `crates/hya-backend/src/server/pending.rs`.
  None of these is hashed. Adding a `mod` line to `permission.rs` is a token
  change and breaks `check-abi`.
- Do not add an `Action`, `Resource`, `Decision`, `GrantScope` or
  `RememberScope` variant, or a `HookPoint`, `Event` or `SessionProjection`
  field. Carry effect classes and group keys in host-only types.
- `hya-api` generated code and `proto/hya/v2` are not ABI-hashed, so the HT-7
  wire additions do not touch the lock.
- `hya-core` is ring `r0` and cannot depend on `hya-engine`; the batch
  boundary passes calls, not engine types.

**Identifier hygiene.** `crates/xtask/boundary.toml` denies these words in
core identifiers, including `proto/hya/v2` field and message names:
`subagent`, `resident`, `episode`, `team`, `mailbox`, `channel`, `workflow`,
`goal`, `loop_driver`, `lsp`, `formatter`, `task_agent`, `spawn_model`. Use
`lineage`, `child` and `descendant` for session trees (for example
`lineage_grants`, never `team_grants` or `subagent_scope`). Run
`cargo test -p xtask --bin xtask boundary` before each commit.

## 3. Interface definitions

### 3.1 Host-only Rust types (HT-5.2..5.4)

#### Shipped in HT-5.3

The kernel calls `ToolGate::prepare_step(&[&ToolCall])` for each contiguous
run of delegated calls. Inline `todo` and `rewrite` operations finish before
the next run's before-hooks. A gate that implements only `call(ToolCall)`
can use the default preparation method.

The engine resolves post-hook inputs with
`BatchSnapshot::resolve_step(&[BatchInvocation], &Path) -> ResolvedStep`.
The step cache reuses results for distinct paths and preserves symlink
loop errors for `ProjectScope`. Patch add, delete, update, and move headers
supply all source and destination paths. The pure
`BatchSnapshot::batch_decide(ResolvedStep) -> BatchDecision` takes those
resolved inputs and returns these fields in the host-only API.

| Field | HT-5.3 type and semantics |
| --- | --- |
| `generation` | `u64` policy generation used for the decision |
| `allowed` | `Vec<(ToolCallId, CallApproval)>` in model order |
| `denied` | `Vec<(ToolCallId, PermissionError, CallApproval)>` with the first policy denial and the ordered checks needed for serial execution |
| `needs_approval` | `Vec<PendingApproval>`. Each entry has `call`, `groups: SmallVec<[ApprovalGroupKey; 2]>`, and `approval: CallApproval` |
| `groups` | `Vec<ApprovalGroup>`. Each group has `key` with the normalized display pattern, `effect`, `members: Vec<ToolCallId>`, and up to eight distinct `samples: Vec<(Action, Resource)>` |

A group key is an equality identity. Treating the displayed pattern as a
glob could grant access outside the group. For example, two edits to
`src/a.rs` and `src/b.rs` need one `Edit(/repo/src/*)` group under default
policy. If a hook changes the first path to `/opt/sdk/a.h`, its concrete
edit check comes first, followed by `ExternalDir(/opt/sdk)`. The prompt
shows the rewritten input.

In HT-5.3, the engine enforces each call's concrete checks in serial order.
It reuses prepared decisions while the policy generation, the step's
filesystem generation, and the path watch revisions still match. A
non-read-only tool that starts execution advances the filesystem generation,
invalidating later path decisions even for paths without native watches.
A changed watch revision invalidates the decisions that depend on that
watch. After each approval reply, the engine reevaluates the checks under
live policy. A reply carries forward only for the same concrete capability,
and a new deny still takes effect.

Bundled MCP approvals name the public export and satisfy the default ask
for its exact bridge capability. An explicit bridge ask or deny still
applies to that capability. Unmatched resource-specific invocations keep
the existing fallback. In default mode, read-only invocations (a read-only `Action::Tool`, or
`Read`, `Grep` and `Glob`) fall back to `Allow`; a path outside the
Project still asks for `ExternalDirectory`. Dynamic resource checks continue to use live policy. Group
publication and legacy FIFO replies arrive in HT-5.4. HT-7 adds the grouped reply wire format.

#### HT-5.4 scoped grants and pending approvals

The tool gate parks calls that need approval so unrelated work in the same
model step can finish. Approval groups give the client one active prompt per
capability. Scoped grants let the host authorize repeated uses of a capability
for the lifetime of a call, step, turn, or session.

**Usage.** In a session with default permissions, suppose one model step asks
to run `git status --short` and `git status --branch`, and includes a read
that policy allows. The server publishes one permission interaction for the
`Bash(git status *)` group, showing the first command. The gate runs the read
while the group waits. An Allow Once reply releases the first command and
publishes a fresh interaction for the second. Reject Once follows the same
sequence and records a permission error for the first command. Always Allow
saves the displayed simple-command selector before releasing both commands.
The saved selector matches only simple commands with that normalized key.

The host can construct `ScopedGrant::new(key, scope, remaining_budget,
issued_at_generation)` and pass it to
`SessionEngine::issue_scoped_grant(session, grant, call)`, which stamps the
current policy generation. For example, a
grant on an edit key with scope `Turn` and budget `Some(2)` authorizes up to
two starts during the issuing turn. The ledger shares that budget across
qualifying descendant sessions. `SessionEngine::revoke_scoped_grant(session,
id)` removes the grant. The existing v2 permission response carries both `allowed` and `persist`.
The TUI and ACP expose Allow Once and Reject Once for every prompt and offer
Always Allow only when the `always` list includes a savable selector. The grouped response and grant management
RPCs are specified for HT-7 in §3.4.

**Interfaces.**

| Interface | HT-5.4 contract |
| --- | --- |
| `ScopedGrant` | Host record with `tool_or_effect: String`, `pattern: String`, `match_mode: MatchMode`, `scope: ApprovalScope`, `remaining_budget: Option<u32>` and `issued_at_generation: u64`. `MatchMode::Key` uses full `ApprovalGroupKey` equality. `MatchMode::ExactDirectory` uses canonical path equality for `ExternalDirectory`. A call grant requires a `ToolCallId` and is consumed at that call's start. Step and turn grants expire with the issuing scope. Session grants expire on session archive or deletion. A child may use root turn and session grants when all its canonical roots are inside the issuing scope and any canonical live Project roots. A filesystem target must stay in both scopes through dispatch. Selection leaves the budget intact. The dispatch gate charges each selected grant once, atomically, immediately before polling the tool. |
| `ApprovalGroupKey` | A normalized rule label and pattern plus internal qualifiers for simple shell commands, provider tools, and canonical directories. See §3.3. A session can hold up to 32 pending groups. A call that requires a new group beyond the cap gets a structured permission denial with a narrowing or batching hint. |
| Legacy interaction | `POST /v2/interactions/{id}/respond` accepts `{"permission":{"allowed":true,"persist":false}}` for Allow Once, with `allowed:false` for Reject Once. The server replies with `{"applied":true}` for an active head, publishes `InteractionResolved` for that id, and publishes `PermissionRequested` with a new id for the next FIFO head if one exists. A stale id cannot decide the new head. Allow Always (`allowed:true,persist:true`) verifies and persists the displayed selector, resolves the current id, and releases every waiting member of that group. A persistent rejection (`allowed:false,persist:true`) rejects the current group. A rejected check also settles its call's remaining pending checks. |
| `ToolGate::execute_step(calls: Vec<ToolCall>, cancel: &CancellationToken, emit: &dyn Emit, before: Vec<Event>, last_batch: bool) -> Result<(), CoreError>` | Prepares the batch, publishes grouped asks, and dispatches ready calls within capacity. Earlier calls with conflicting effects block later calls until their results publish, including while the earlier calls await approval. Unrelated calls can proceed. Live path identity, policy generation, and grant validity are checked before dispatch. An exhausted or revoked grant that requires approval parks the call again. Turn cancellation and step exit settle outstanding approvals. The first batch may carry the pending step events in `before`. The final delegated batch is marked with `last_batch`. |

When the server advertises an `always` choice, it uses the same selector
eligibility check as the response handler. A direct-child file group offers
Allow Once and Reject Once because the persisted glob syntax would include
descendants. Legacy invocation policies prepare exact invocation checks even
when the plane has no compiled snapshot. Resource assertions made inside a
running native tool continue through the ABI ask channel. For a grouped
invocation delivered directly through that channel, an embedder's
`AllowAlways` reply authorizes the displayed call. Embedders that need
durability own the saved policy. The single-call wire shape and ABI lock remain at their pre-HT-7
contract.

#### Target interface for HT-7 and later

These types are internal to the host. Names and fields are fixed here.
Modules follow §2.9.

```rust
/// Immutable decision input for one session; replaced, never mutated.
pub struct CompiledPermissionSnapshot {
    /// Advances on every input change listed in §2.1.
    pub generation: u64,
    pub session: SessionId,
    /// Effective mode from the session and its lineage root.
    pub mode: PermissionModel,
    /// Bundle mode approver, when the mode is `<bundle-id>/<mode-id>`.
    pub approver: Option<(String, String)>,
    pub bypass_ignores_deny: bool,
    /// Trust of the session's Project roots; selects which rule layers load.
    pub trust: ProjectTrust,
    /// Precompiled deny, ask and allow matchers (today's `PermissionPolicy`).
    policy: Arc<PermissionPolicy>,
    /// Canonical Project roots and lexical roots.
    scope: ProjectScope,
    /// Canonical `external_dirs` of the current turn and `additional_directories`.
    external_dirs: Arc<[PathBuf]>,
    /// Saved exact grants, legacy action-wide rows and exact directory rows.
    saved: Arc<SavedGrants>,
    /// Scoped grants this session may use (its own and qualifying root grants).
    grants: Arc<[Arc<ScopedGrant>]>,
}

impl CompiledPermissionSnapshot {
    /// Pure and synchronous (D1).
    pub fn decide(&self, subject: &ResolvedSubject) -> CallDecision;
    /// One step; equal to `decide` per subject, in model order.
    pub fn batch_decide(&self, subjects: &[ResolvedSubject]) -> BatchDecision;
}

/// Raw path → canonical path, filled by `project_scope::resolve_path`.
/// Entries are keyed by the raw absolute path and the native watch revision
/// of the root that contains it (`WorkspaceWatches`), and dropped when that
/// revision advances. A path under no watched root is cached for one step.
pub struct CanonicalPathCache { /* host-internal */ }

/// The decision input for one call, built after `tool.execute.before`.
pub struct ResolvedSubject {
    pub member: MemberId,
    pub tool: String,
    pub effect: EffectClass,
    /// Invocation subject plus every resource subject, paths canonical.
    pub subjects: SmallVec<[(Action, Resource); 2]>,
    /// `(server, tool)` for MCP, `(plugin, tool)` for plugin tools.
    pub provider_tool: Option<(String, String)>,
    /// For `bash`: `ShellCommand::is_compound` (§3.3).
    pub compound: bool,
    /// Set by `approving_own_call` for `!cmd`.
    pub own_call: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct MemberId {
    pub call: ToolCallId,
    /// 0 for a top-level call; 1.. for nested and late checks under `call`.
    pub ordinal: u32,
}

pub enum CallDecision {
    Allow { generation: u64, charged: SmallVec<[GrantId; 1]> },
    Deny { reason: String },
    NeedsApproval { groups: SmallVec<[ApprovalGroupKey; 2]> },
}

pub struct BatchDecision {
    pub generation: u64,
    pub allowed: Vec<MemberId>,
    pub denied: Vec<(MemberId, String)>,
    pub needs_approval: Vec<(MemberId, SmallVec<[ApprovalGroupKey; 2]>)>,
    /// One entry per distinct key in `needs_approval`.
    pub groups: Vec<ApprovalGroup>,
}

pub struct ApprovalGroup {
    pub key: ApprovalGroupKey,
    /// Verbatim normalized pattern, as displayed.
    pub pattern: String,
    pub effect: EffectClass,
    pub members: Vec<MemberId>,
    /// Deduplicated subjects, at most `SAMPLE_MEMBERS`.
    pub samples: Vec<(Action, Resource)>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ApprovalGroupKey {
    /// Rule label: `Bash`, `Read`, `Edit`, `Write`, `WebFetch`, `WebSearch`,
    /// `Skill`, `ExternalDir`, `Tool`, or an `mcp__<server>__<tool>` name.
    pub tool: String,
    /// Normalized pattern (§3.3); empty for an MCP name.
    pub pattern: String,
}

pub enum ApprovalScope { Call, Step, Turn, Session, Always }

pub enum MatchMode { Key, ExactDirectory }

pub struct ScopedGrant {
    pub id: GrantId,
    /// The key's rule label, or an effect class for effect-wide grants.
    pub tool_or_effect: String,
    pub pattern: String,
    pub match_mode: MatchMode,
    /// `Step`, `Turn` or `Session`; `Call` and `Always` issue no grant.
    pub scope: ApprovalScope,
    /// `None` is unlimited. Charged at the gate without a new generation.
    pub remaining_budget: Option<AtomicU32>,
    pub issued_at_generation: u64,
    /// Lineage root and the step, turn or session the scope is anchored to.
    pub root: SessionId,
    pub anchor: ScopeAnchor,
    /// Issuing session's canonical roots; a child's roots must lie inside.
    pub parent_roots: Arc<[PathBuf]>,
}
```

#### HT-5.2 host integration

The engine reads the session lineage and its recorded modes when it first
binds the session's permissions. Committed mode events then update an
in-memory mode table in sequence order. The tool gate shares the current
compiled policy for the session's binding, roots and attached directories.
Policy replacement and remembered-grant changes are picked up through the
live permission plane. Rebinding updates the cell shared by existing handles
and their permission hooks. A generation change before the first poll of tool
execution makes the gate authorize again. Standalone saved grants participate
in that fence through the legacy grant tables. Resource checks made inside
a running standalone tool also use the live mode.

The ABI v2 adapter maps the snapshot decision to `Mode::Allow`,
`Mode::Deny` or `Mode::Ask`. It resolves the invocation after
`tool.execute.before` and uses the same policy for resource assertions made
inside tools. File tools continue to assert the canonical
`ExternalDirectory` resource when their path crosses the Project boundary.
Resolution uses the native workspace watch revision for reusable paths.
Paths whose symlink dependencies may lie outside the watch are resolved
again on the next check. The live view also resolves configured
`ExternalDir` selectors and attached directories before matching, so a
retargeted link publishes a fresh evaluator. A native tool's earlier resource
approval can satisfy a late assertion only in the generation that issued it.

For example, run `/permissions dont_ask` while a tool call is pending. A call
that still requires approval under the new generation fails without
dispatch, while a read covered by the effective policy can proceed. The
permission mode and rule interfaces are described in
[Projects, permissions, and trust](../guide/projects-and-permissions.md).

### 3.2 Effect classes

HT-6.1 computes `ToolCallEffects` from the effective input after
`tool.execute.before`. The declared class and filesystem footprint describe
the tool's behavior. Permission mode and approval scope are decided separately.

| Class | Default source | Mode fallback input | Default approval scope | HT-6.1 effect metadata |
| --- | --- | --- | --- | --- |
| `ReadOnly` | `ToolPermission::ReadOnly`, the built-in `read`, `grep` and `skill`, and MCP with `annotations.readOnlyHint: true` | `read_only = true` for tools with read-only permission | `session` for read approvals | Concurrent. Filesystem readers declare their resolved targets. |
| `WorkspaceWrite` | `edit`, `write`, and `hya/coding-extras` `apply_patch` | `file_edit = true` inside `ProjectScope` | `turn` | Concurrent when the footprint is bounded. Unresolved targets and host post-write normalizers require exclusivity. |
| `ProcessExec` | `bash`, outer Code Mode calls, and unannotated general tools | — | `step` | Exclusive. |
| `NetworkExternal` | MCP by default. Bundles can also declare it. | — | `turn` | Exclusive. Only MCP's explicit true read-only hint opts into `ReadOnly` effects while retaining MCP permissions. |
| `SessionControl` | `ToolPermission::Task` and ABI v2 `hya/multi-agent` `wait` | — | `step` | Exclusive barrier. |
| `Irreversible` | Explicit tool or descriptor declaration | — | `call`, never preselected wider | Exclusive. |

Filesystem targets overlap by canonical name or device and inode identity.
Directory reads cover descendants. Recursive grep reserves a workspace-wide
read because ignore files and hardlink aliases can lie outside its search root.
Writes also conflict when a missing path
is an ancestor of another target. Code Mode and other callers sharing one
nested execution context run the before hook before authorization and reserve
effects from file capture through result completion. A reservation is compatible with other reads and disjoint
bounded calls. ABI v2 hashline readers also share an eight-call session cap.

A group with an `ExternalDir` key defaults to `step` unless the effect
class has a narrower default.

#### Parallel dispatch

The scheduler runs automatically on model steps. For example, if the
provider calls `write("a.txt")`, `read("b.txt")`, and `read("a.txt")`, the
first two can overlap. The last read waits for the write's result and sees
the new bytes. Hardlinks, symlink targets, ancestor paths, and recursive grep
participate in the same conflict check. Both read/write and write/write
conflicts follow provider order. An exclusive call drains earlier work and
blocks later calls, and its completion refreshes remaining footprints.

The cap is the smaller of the configured depth and session tool limits
(`admission.tools` and `admission.session_tools`), with
the eight-call hashline reader cap applied to batches containing hashline
readers. The live governor also enforces shared leaf admission across turns.
Leaf permits cover tool bodies. Task, wait, workflow, and outer Code Mode
frames can await child work without holding a leaf permit. Their leaf calls
take their own permits and workspace reservations.

`ToolCallEffects` supplies `read_set`, `write_set`, `exclusivity`, and
`barrier`. A process-wide registry compares these footprints across
sessions using canonical paths, subtree checks, and a weak device/inode
index. Releasing a
write or exclusive reservation advances a mutation epoch. The scheduler
refreshes pending footprints at the next dispatch and rechecks the epoch
when granting a reservation. Nested calls inherit their ancestors'
reservations and check their own footprints against other active calls.
A nested request that would complete a reservation wait cycle fails with a
tool error, allowing the other calls to retire.

Reservations cover file capture, the body, after-hooks, and result
publication. Blocking writes retain their reservation through worker exit.
Bash is an exclusive step barrier. Its process-wide reservation covers the
Project roots, session workdir, and any explicit working directory. A
normally completed command releases the supervisor's reference once the call
accepts the shell leader's exit and keeps the step reservation through file
capture, after-hooks, and result publication; conflicting follow-up tools can
reserve the workspace after publication even if a `&` job is still running. If
the call is cancelled or abandoned before accepting completion, the supervisor
retains its reference until process-group termination finishes.
A command that yields keeps its step reservation through result publication.
The detached process remains supervised and a follow-up `tail` or `kill`
can reserve the workspace after publication. Inline
`todo`, `rewrite`, and malformed arguments split kernel batches. An
`ends_turn` tool is a barrier, and a successful result stops the rest of
the step.

Ready terminal receipts are drained together into a result batch for the
store. The completion lock covers after-hooks, deadline notices, and
publication. Before dispatch, the engine records the initial permission
decisions in `PermissionBatchDecided`. A result with updated authorization
carries that evidence on its `ToolResult` or `ToolError` in the same durable
write. Batches separated by inline calls share the step audit in provider
order. The final result batch checkpoints finite grant budgets, with a
step-exit flush if that batch cannot carry the checkpoint. A batch with
staged events publishes before the next after-hook
can read the committed notice watermark. A tool error leaves independent
siblings running. Cancellation stops new dispatch, signals running calls,
and waits for blocking mutations and Bash process-group cleanup. Turn closure records a terminal error for
requests left pending by cancellation or a successful turn-ending tool.

### 3.3 Group-key normalization

The key's label and pattern format as a rule with
`format_rule_for_grant(action, pattern)` (`policy.rs:923`); that text is the
displayed `group_key`.

| Subject | Pattern | `always` offered |
| --- | --- | --- |
| File tools (`read`, `grep`, `edit`, `write`, and `apply_patch`/`glob` where installed) inside `ProjectScope` | `<canonical parent dir>/*`. `Read` and `Grep` share the `Read` label. | No: a `permissions.toml` glob `*` matches across `/` (`glob_match`, `permission.rs:515`), so the rule would cover subdirectories the key excludes. |
| File tools outside `ProjectScope` (or whose symlink target is outside) | The file key as above, plus a separate `ExternalDir(<canonical dir>)` key | File key: no. `ExternalDir` key: yes, as an exact SQLite row (§2.7). |
| `bash`, simple: `ShellCommand` (`policy.rs:367`) yields one unit, no inner units and `requires_explicit_allow = false`, and no `NAME=value` prefix | `<argv0> <subcmd> *` when the second word is a bare word (`[A-Za-z][A-Za-z0-9_-]*`), else `<argv0> *` | Yes, persisted as a `SimpleCommandOnly` SQLite `saved_permission` row (exposed in `ListSavedRules`/`DeleteSavedRule`) so the rebuilt snapshot matches only non-compound commands with the same simple key and never covers compound chains such as `git status && git status` (`policy.rs:406–415`), while existing configured `permissions.toml` `Bash(...)` rules keep their per-unit semantics. |
| `bash`, any other command, including `$(...)`, backticks, redirects (`>`, `<`), pipes, `;`, `&&`, `\|\|` (`ShellCommand::is_compound`, `policy.rs:402`) | The trimmed full text, byte for byte. Never a prefix or a unit. | Only when the text contains no `*`. |
| `WebFetch` | `<scheme>://<host>[:port]/*` of the requested URL | Yes |
| `WebSearch` | The trimmed query | Yes, when it contains no `*` |
| `Skill` | The skill name | Yes |
| MCP | Label `mcp__<server>__<tool>`, empty pattern | Yes |
| Plugin tools | Displayed pattern `<plugin>:<tool>`; the rule is `Tool(<registered tool name>)` | Yes |

A key offers `always` only when its persisted form matches exactly the
subjects with that key (I6).

### 3.4 `hya.v2` `Interactions` additions (HT-7.1)

All additions are optional fields, a new `oneof` arm, new rpcs and one new
event kind. Field numbers are fixed here.

**Opt-in rule.** Strict decoders reject unknown fields: the generated
`Interaction` deserializer returns `unknown_field`
(`crates/hya-api/src/gen/hya.v2.serde.rs:10994`), and `hya-sdk` decodes every
SSE frame as `pb::StreamFrame` and fails the stream on an error
(`crates/hya-api/src/sdk/mod.rs:789`). So the server populates
`Interaction.group` and emits `SessionGrantChanged` (field 28) only on a
request that sets `permission_groups = true` — including durable history replay
via `ListEvents` (`proto/hya/v2/events.proto:61–78`), which omits durable
`SessionGrantChanged` events unless `permission_groups = true` while advancing
`next_seq` normally so pre-HT-7 clients never fail to decode replay. Requests
without it get exactly today's shapes: `payload` describes the head member and
legacy answers follow §2.6. The flag is added to every request that returns an
`Interaction`, stream, or durable `StreamEvent` replay:

```proto
message ListEventsRequest          { /* 1..4 unchanged */ bool permission_groups = 5; }
message StreamSessionEventsRequest { /* 1..3 unchanged */ bool permission_groups = 4; }
message StreamGlobalEventsRequest  { /* 1..3 unchanged */ bool permission_groups = 4; }
message ListInteractionsRequest    { /* 1..4 unchanged */ bool permission_groups = 5; }
message GetBootstrapRequest        { /* 1 unchanged */    bool permission_groups = 2; }
```

The reverse direction is covered by versions: an old server rejects the new
request fields and `permission_group` arm, and the HT-7 frontend and
`hya-sdk` refuse such a backend through the raised `minimum_backend_version`.
`hya-sdk` sends grouped responses only when `interaction.group` is set.

```proto
// interaction.proto

enum ApprovalScope {
  APPROVAL_SCOPE_UNSPECIFIED = 0;
  APPROVAL_SCOPE_CALL = 1;
  APPROVAL_SCOPE_STEP = 2;
  APPROVAL_SCOPE_TURN = 3;
  APPROVAL_SCOPE_SESSION = 4;
  APPROVAL_SCOPE_ALWAYS = 5;
}

enum EffectClass {
  EFFECT_CLASS_UNSPECIFIED = 0;
  EFFECT_CLASS_READ_ONLY = 1;
  EFFECT_CLASS_WORKSPACE_WRITE = 2;
  EFFECT_CLASS_PROCESS_EXEC = 3;
  EFFECT_CLASS_NETWORK_EXTERNAL = 4;
  EFFECT_CLASS_SESSION_CONTROL = 5;
  EFFECT_CLASS_IRREVERSIBLE = 6;
}

// One call waiting in a permission group.
message GroupMember {
  string message_id = 1;
  string call_id = 2;
  // 0 for a top-level call; 1.. for nested and in-execution checks.
  uint32 ordinal = 3;
  string tool = 4;
  google.protobuf.Struct input = 5;
  // Join order within the group.
  uint64 join_seq = 6;
}

message PermissionGroupInfo {
  // Rule text of the key, e.g. `Edit(/repo/src/*)`.
  string group_key = 1;
  // Verbatim normalized pattern, e.g. `/repo/src/*`.
  string group_pattern = 2;
  EffectClass effect_class = 3;
  // Waiting members with join_seq <= member_watermark.
  uint32 member_count = 4;
  // The first waiting members in join order, at most 8.
  repeated GroupMember sample_members = 5;
  repeated ApprovalScope available_scopes = 6;
  ApprovalScope default_scope = 7;
  // Highest join_seq this view includes; echoed in a response.
  uint64 member_watermark = 8;
}

message Interaction {
  // fields 1..8 unchanged; `payload` keeps describing the head member.
  // Set only for callers that opted in with `permission_groups`.
  PermissionGroupInfo group = 9;
}

enum GroupDecision {
  GROUP_DECISION_UNSPECIFIED = 0;
  GROUP_DECISION_ALLOW = 1;
  GROUP_DECISION_DENY_GROUP = 2;
  GROUP_DECISION_SPLIT_INDIVIDUAL = 3;
}

message PermissionGroupResponse {
  GroupDecision decision = 1;
  // ALLOW only; must be one of the group's available_scopes.
  ApprovalScope scope = 2;
  // ALLOW with STEP, TURN or SESSION; absent means unlimited.
  optional uint32 budget = 3;
  // Required: the member_watermark of the view the client displayed.
  uint64 member_watermark = 4;
  // DENY_GROUP: model-facing reason.
  string reason = 5;
}

message RespondInteractionRequest {
  string request = 1;
  oneof response {
    PermissionResponse permission = 2;
    QuestionResponse question = 3;
    PermissionGroupResponse permission_group = 4;
  }
}

// An active STEP, TURN or SESSION grant.
message SessionGrant {
  string id = 1;
  // Lineage root session.
  string session = 2;
  string group_key = 3;
  ApprovalScope scope = 4;
  optional uint32 budget = 5;
  uint32 used = 6;
  google.protobuf.Timestamp time_created = 7;
}

service Interactions {
  // existing four rpcs unchanged

  // Page the waiting members of one permission group.
  //
  // hya.http: GET /v2/interactions/{request}/members
  rpc ListInteractionMembers(ListInteractionMembersRequest) returns (ListInteractionMembersResponse);

  // List active grants of one lineage.
  //
  // hya.http: GET /v2/permissions/grants
  rpc ListSessionGrants(ListSessionGrantsRequest) returns (ListSessionGrantsResponse);

  // Revoke one active grant. Calls that have not started are decided again.
  //
  // hya.http: DELETE /v2/permissions/grants/{grant}
  rpc RevokeSessionGrant(RevokeSessionGrantRequest) returns (RevokeSessionGrantResponse);
}

message ListInteractionMembersRequest {
  string request = 1;
  // Pages only members with join_seq <= this value; 0 means the current one.
  uint64 member_watermark = 2;
  PageRequest page = 3;
}
message ListInteractionMembersResponse {
  repeated GroupMember members = 1;
  uint64 member_watermark = 2;
  PageInfo page = 3;
}
message ListSessionGrantsRequest { string session = 1; PageRequest page = 2; }
message ListSessionGrantsResponse { repeated SessionGrant grants = 1; PageInfo page = 2; }
message RevokeSessionGrantRequest { string grant = 1; }
message RevokeSessionGrantResponse { bool revoked = 1; }
```

```proto
// events.proto, inside `StreamEvent.payload` (events.proto:151)
    // A grant was issued, exhausted, expired or revoked. Emitted only on
    // streams and `ListEvents` replays opened with `permission_groups = true`;
    // durable from HT-7.3.
    SessionGrantChanged session_grant_changed = 28;

message SessionGrantChanged {
  SessionGrant grant = 1;
  enum Change { CHANGE_UNSPECIFIED = 0; ISSUED = 1; EXHAUSTED = 2; EXPIRED = 3; REVOKED = 4; }
  Change change = 2;
}
```

Response rules: a `member_watermark` above the group's current one is
`INVALID_ARGUMENT`; a scope outside `available_scopes` is
`INVALID_ARGUMENT`; `applied = false` when the group no longer exists. The
binding to displayed members is §2.6.

Example: 2,560 `NeedsApproval` calls in one step fall into 3 keys, so exactly
3 `PermissionRequested` events are published, and `ListInteractionMembers`
pages all 2,560 members. Approving the `/repo/src/*` group for the step:

```http
POST /v2/interactions/perm_0193…/respond
{"permissionGroup": {"decision": "GROUP_DECISION_ALLOW", "scope": "APPROVAL_SCOPE_STEP", "memberWatermark": "2048"}}
```

```json
{"applied": true}
```

The service count grows from 95 to 98 rpcs. HT-7.1 updates the counts in
`AGENTS.md` and the protocol docs, regenerates with
`cargo run -p xtask -- gen-api`, and tests `hya-api`, `hya-server`,
`hya-sdk` and `packages/hya-tui`.

### 3.5 HT-7.3 event and projection additions

HT-7.3 adds two `hya_proto::Event` variants and one `SessionProjection` field.
They change ABI-hashed sources, which is why they wait for the single bump.

```rust
// crates/hya-native-v3-wire/src/domain/event.rs
/// The permission outcome of one step's calls (one event per step,
/// appended in the same `emit` batch as the step's tool events).
PermissionStepDecided {
    session: SessionId,
    message: MessageId,
    /// One entry per decided member, in model order.
    outcomes: Vec<PermissionOutcomeRecord>,
},
/// A STEP, TURN or SESSION grant changed; appended on the lineage root.
SessionGrantChanged {
    session: SessionId,
    grant: SessionGrantRecord,
    change: GrantChange, // Issued | Exhausted | Expired | Revoked
},

// crates/hya-native-v3-wire/src/domain/projection/session.rs
/// Active TURN and SESSION grants of this lineage root.
pub session_grants: Vec<SessionGrantRecord>,
```

`PermissionOutcomeRecord` holds `call`, `ordinal`, the outcome (`allow`,
`deny`, `needs_approval`), the group keys and, for `allow`, the ids of the
grants it charged. Use charges are derived from these records, so no event is
written per charge. `STEP` grants are recorded but not folded into the
projection. Replay folds `Issued` into `session_grants` and removes on
`Exhausted`, `Expired` or `Revoked`; a `TURN` grant whose turn did not finish
before a restart is expired on load. From HT-7.3 the wire
`SessionGrantChanged` is backed by this event.

### 3.6 Limits

| Constant | Value | Effect when exceeded |
| --- | --- | --- |
| `MAX_PENDING_GROUPS` | 32 per session | `Deny`: "too many different approvals are pending; finish or narrow the current requests, for example by editing files in one directory". |
| Members per group | No cap | Paged with `ListInteractionMembers`. |
| `SAMPLE_MEMBERS` | 8 | Further members are counted in `member_count` only. |
| `decide` budget | p99 < 2 µs per call | Bench snapshot: 200 rules across the three lists, 4 roots, 16 attached directories, 64 saved grants, 32 scoped grants. HT-5.2 adds the bench. |
| `batch_decide` budget | < 5 ms for 2,560 calls | Same snapshot, including deduplicated canonicalization. HT-5.3 adds the bench. |

The limits are constants. They are not configuration.

### 3.7 Version and lock changes

| File | Before HT-7 | HT-7 | HT-7.3 |
| --- | --- | --- | --- |
| `versions.toml` `abi_version` | `2.0.0` | `2.0.0` | `2.1.0` |
| `ABI_SEMVER` (`crates/hya-runtime-abi`) | `2.0.0` | `2.0.0` | `2.1.0` |
| `abi-contract.lock` | `2.0.0`, `2e4340ea4bd9e7fd…` | unchanged | regenerated with `update-abi-lock` |
| `versions.toml` `minimum_backend_version` | `0.53.0` | the HT-7 release version | — |
| `packages/hya-tui/frontend-version.ts` `minimumBackendVersion` | `0.53.0` | the HT-7 release version | — |
| `chrono-foundry/hya-bundles` | built for `2.0.0` | — | rebuilt and republished for `2.1.0` |

ABI v2 then stays frozen at `2.1.0` until HT-18 removes it, as the
[Native ABI v3 record](native-abi-v3.md) states.
