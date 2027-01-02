# hya-bus

Use hya-bus to find a capability, call its active provider or delegate to the next layer. Hya resolves native bundles, JavaScript processes, static resources and built-in tools through one mount table.

[Inspect the bus](#bus-cli) · [Resolve a conflict](#bus-stack) · [Declare mounts](#declare-mounts-in-bundleyaml) · [Rust examples](#publish-invoke-delegate--stream-in-rust) · [ProcessBus v2](#js-sidecar-processbus-v2)

## Unified Mount Model & Namespaces

A **mount point** names a capability independently of the bundle that provides it. For example, inspect `hya.tool/read` to see which provider will handle a file read and which alternatives are available.

```sh
hya bus inspect hya.tool/read
```

<div class="docs-tabs" data-label="Mount namespaces">

<div id="bus-system" data-tab="System">

Hya reserves `hya.<kind>/<target>` for standard capabilities.

- `hya.tool/<name>` (e.g. `hya.tool/read`, `hya.tool/lsp`; the kernel runs `todo` and `rewrite` itself: they are mounted, but nothing can replace or reorder them)
- `hya.hook/<point>` (e.g. `hya.hook/tool.execute.before`, `hya.hook/chat.params`, `hya.hook/provider.select_account`)
- `hya.api/<service>` (e.g. `hya.api/workspace-files`, `hya.api/agent-channels`, `hya.api/multi-agent`)

<details class="guide-detail">
<summary>Providers, drivers, resources and event topics</summary>

- `hya.provider/<protocol>` and `hya.oauth/<sign-in type>`
- `hya.uri/<scheme>` and `hya.driver/<name>` (including `hya.driver/hya.workspace.v1`)
- `hya.reducer/<bundle ID>`, `hya.rewriter/<id>`, `hya.post_write/<id>`
- `hya.skill/<name>`, `hya.agent/<id>`, `hya.command/<name>`
- `hya.events/<topic>`

</details>

</div>

<div id="bus-custom" data-tab="Contract">

**Extension custom contracts (`<namespace>/<operation>`)** — First segment cannot be `hya` or `host` (e.g. `loop.eval/verify`). Carries `(major, revision, schema_sha256)` contract digests.

For example, the contract `loop.eval/verify` can be selected by [mount point or exact contract](#call-a-mount-point-invoke_point-invoke_point_on).

</div>

<div id="bus-host" data-tab="Host">

**Host reverse services (`host.<service>/<method>`)** — `SessionStore`, `BundleStorage`, `TurnRunner`, `ModelCaller`, `EventBus`, `CatalogReader`, `ToolHost`, `ProviderAccounts`, and `Interactions` participate in the same permission and audit model.

</div>

</div>

### Three Multi-Mount Topologies

A topology determines whether one provider handles a call, several handlers run in sequence, or all subscribers receive an event.

<div class="docs-tabs" data-label="Mount topology">

<div id="bus-stack" data-tab="Stack">

**`ExclusiveStack`** selects one active owner. [Tools](#tools-with-several-providers), [agents, skills and commands](#agents-skills-and-commands-with-several-providers), [model protocols](#model-protocols-with-several-providers), and [drivers and bundle state](#drivers-and-bundle-state-with-several-providers) have their own order. Other stacks rank by scope, then by `replaces` within a scope.

`hya.tool/*`, `hya.api/*`, `hya.provider/*`, `hya.oauth/*`, `hya.uri/*`, `hya.driver/*`, `hya.reducer/*`, `<ns>/<op>`

<details class="guide-detail">
<summary>Ties, fallback and frozen mounts</summary>

Each other mount ranks by `ScopeTier` (`Session > Project > Profile > Global > Builtin`), then by `replaces` within a tier. Undeclared ties in the top tier **never** pick a winner by name or install time: the host reports a `MountConflict` and falls back to the highest conflict-free layer below. Without one, the mount freezes as `Conflict` and calls that name no provider return `FAILED_PRECONDITION`. To resolve a conflict, declare `replaces`, or disable or remove all but one of the bundles.

</details>

</div>

<div id="bus-pipeline" data-tab="Pipeline">

**`OrderedPipeline`** runs interceptors, rewriters and post-write normalizers in order.

`hya.hook/<intercept>`, `hya.rewriter/*`, `hya.post_write/*`

<details class="guide-detail">
<summary>Ordering constraints and pipeline cycles</summary>

Grouped by `ScopeTier` (`Session > Project > Profile > Global > Builtin`), then ordered by a Kahn topological sort over `before` / `after`. Cycles emit `PipelineCycle` and their members are skipped at runtime while acyclic peers still run; unconstrained mutable peers emit `UnlockedPipelineOrder`. Intercept hooks (`hya.hook/<point>`), named context rewriters (`hya.rewriter/<id>`), and named post-write normalizers (`hya.post_write/<id>`) all execute in this resolved order. Distinct `hya.rewriter/<id>` and `hya.post_write/<id>` mount points run in deterministic lexicographical order of `<id>`, with no synthetic or privileged default mount ID.

</details>

</div>

<div id="bus-fanout" data-tab="Fan-out">

**`FanOut`** · `hya.hook/<observe>`, `hya.events/*`

All active subscribers receive events in parallel over independent conduits without shadowing.

</div>

</div>

### Tools with several providers

Multiple providers for a tool are valid. The first available provider handles the call. If it cannot start, the next one can serve the request. Once a provider receives the call, Hya keeps its result, including errors.

```sh
hya bus priority read
```

<details class="guide-detail">
<summary>How Hya ranks tools and handles reinstalls</summary>

Bundles can provide a tool with the same name without a conflict. Their order is that of a [fully trusted Project](../reference/configuration.md#the-order-of-a-project), then the user's own order, then project bundles over global ones, any bundle over the built-in tool, and the later installed bundle over the earlier one. An update keeps the place of a bundle. Removing it and installing it again makes it the newest. `replaces` has no effect on tools.

Use `/bus` or `hya bus inspect hya.tool/read` to see active and unavailable providers. `hya bus conflicts` also lists tools with multiple providers.

</details>

### Agents, skills and commands with several providers

A project bundle comes before a global one. In the same scope, the first installed bundle keeps the name, so installing another bundle never changes what an existing name means. A bundle that names it in `overrides`, or in `replaces` of its mount, takes its place.

<details class="guide-detail">
<summary>What the other bundles can still do</summary>

`hya bus conflicts` lists the bundles that lost a name to an earlier one. Everything else they provide works as usual, and `bundle:<bundle>/agent/<id>` and `bundle:<bundle>/skill/<name>` always mean the one of that bundle. A bundle that you copied into `.hya/bundles` by hand has no install time and comes before the others of its scope, by ID.

- **Agents:** An ID in `can_spawn` means the agent of the same bundle first. A replacement elsewhere does not change it. An agent always runs with the tool plane and `deny` list of its own bundle. Settings and permission rules for an agent ID apply to every agent with that ID.
- **Commands:** A command file of the project or the user comes before those of bundles. The commands of hya itself, such as `/help`, come last.
- **Skills:** An agent's own skill comes first, then one on disk, then the bundle that has the name. The skills of a bundle with agents are only for these agents and have no mount.

</details>

### Model protocols with several providers

The first installed bundle that provides a model protocol, such as `anthropic`, keeps it. An account in `models.toml` names a protocol, so its requests and credentials go only to that bundle. Neither `overrides` nor `replaces` changes this. To use another bundle for the protocol, remove or disable the first one.

**Failed load:** If the first bundle fails to load when Hya starts, the next one that provides the protocol serves the existing accounts and gets their credentials.

<details class="guide-detail">
<summary>Aliases, sign-in and the protocol of Hya</summary>

- **What follows the protocol:** The bundle that has a protocol also provides its aliases and its sign-in. An alias or sign-in type that an earlier installed protocol uses is left out. `hya bus conflicts` lists every name that a bundle did not get.
- **Built in:** Hya itself provides `openai`, `openai-compatible` and `openai-completion`. No bundle can replace them.
- **Mounts:** Hya mounts the names that a bundle registers when it loads. A manifest does not list them in `mounts`.

</details>

### Drivers and bundle state with several providers

These follow the order of [agents, skills and commands](#agents-skills-and-commands-with-several-providers): the first installed bundle comes first, and one that declares a replacement takes the place of the bundle it names. A project bundle provides neither drivers nor state.

- **Workspace driver:** The bundle that has `hya.driver/hya.workspace.v1` serves the workspace.
- **Command drivers:** A command such as `hya goal` runs the driver of its own bundle, also when another bundle has a driver with the same name. Only a bundle that names that bundle in `overrides`, or in `replaces` of its `hya.driver/<name>` mount, runs instead.
- **State:** Every bundle folds its own events. Another bundle can take over that state, for example as a successor. It must declare all of this, with the same schema as the mount of the original:

```yaml
mounts:
  exports:
    - point: hya.reducer/acme/notes
      topology: exclusive
      mode: scoped
      replaces: [acme/notes]
      schema_version: 1
      schema_sha256: <64 hex digits>
```

The original must mount `hya.reducer/acme/notes` with its `schema_sha256` too. If the two differ, the original keeps its state, and `hya bus conflicts` says why. A takeover folds the recorded events again and changes none of them. Sessions keep the reducer that they started with until `/reload`.

## Who can call whom

Every bundle in a session's catalog can discover, call, stream to and delegate to every other one, in the server as well as in the drivers that a command such as `hya goal` launches. Nothing has to be declared or configured.

**Installing a bundle is the trust decision.** An installed bundle can send any payload to its peers and receives what they send to its mounts, which can include transcripts. Install only bundles that may do both. To take one off the bus, disable or remove it.

The bus changes no other check. Tool permissions, project trust, agent effect ceilings, cancellation, deadlines and payload limits apply as before. A project bundle is reachable only from sessions that work in its project.

<details class="guide-detail">
<summary>Legacy policy variables</summary>

`HYA_BUS_POLICY` and `HYA_BUS_DRIVER_POLICY` have no effect any more.

</details>

## Engine decisions

A [user-selected module](../reference/configuration.md#engine-modules) supplies decisions through pure operations. Hya matches the enabled bundle ID and exact operation contract in the global publication. Mount priority and `replaces` do not participate. The host keeps execution, cancellation, timing and event authority. Pure calls cannot use session callbacks, delegate or prepare events. Native code runs in the host process, so only install code you trust.

Bundle authors use the [generated Rust or TypeScript contracts](native-abi.md#engine-bus-contracts) from `proto/hya/engine/`. The Rust helpers require `hya-bus` 5.0.0. ProcessBus carries binary protobuf in `payload_base64`. Native providers echo the exact spec in the response.

Rust applications embedding Hya can pass an `Arc` of a typed implementation directly to `SessionEngine`. Each method changes one slot and leaves the other slots intact. Choose either direct injection or a bundle for each slot. `with_continuation_policy` installs both decisions without granting access to answer text.

| Slot | Bundle operations | `SessionEngine` method |
| --- | --- | --- |
| `model` | [`engine.model/select`](#routing) | `with_model_selector` |
| `fallback` | [`engine.fallback/select`](#routing) | `with_fallback_policy` |
| `reasoning` | [`engine.reasoning/resolve`](#reasoning) | `with_reasoning_policy` |
| `tools` | [`engine.tools/select`](#tool-selection) | `with_tool_selector` |
| `context` | [`engine.context/build`](#context-construction) | `with_context_builder` |
| `compaction` | [`engine.compaction/decide` and `engine.compaction/plan`](#compaction) | `with_compaction` |
| `retry` | [`engine.retry/decide`](#round-retry) | `with_retry_policy` |
| `continuation` | [`engine.continuation/after_round` and `engine.continuation/after_turn`](#continuation) | `with_continuation_policy` |

### Round retry

Advertise the unary `engine.retry/decide` major 1, revision 1 capability with `hya_bus::offer(&mut desc, 1, "retry", false, [hya_bus::engine::retry_decide()])`. A process bundle declares the same pure contract using `RETRY_DECIDE`. Decode `RetryRequest` and return one `RetryResponse` decision.

- `failure_class` is transient, interrupted body or truncated body. `failure_phase` is before the stream or in the stream. `http_status` and `retry_after_ms` are optional. Credentials, route details and raw errors stay with Hya.
- `retries_used` starts at zero. `max_retries` counts extra attempts in the current sequence. `suggested_delay_ms` comes from the host schedule. The provider hint is advisory. `remaining_budget_ms` is absent without a deadline and excludes the final window.
- Return `stop` or `retry_after` with an explicit `delay_ms` between zero and `max_delay_ms` inclusive. Hya rechecks that the wait fits strictly inside the remaining time. The policy never sleeps or sends requests. An accepted retry reuses the prepared model request and records a single `round_retry` event.

The native test provider in `crates/hya-abi-v3-conformance/tests/fixtures/bus/engine.rs` shows how to register and serve the operation.

### Routing

The independent pure unary operations in `proto/hya/engine/routing.proto` use major 1, revision 1. Each request identifies the agent, role when known and nesting depth. Each candidate carries an opaque 16-byte ID, provider and model identifiers, optional configured effort, original zero-based configuration index, known capabilities and any known prices in USD per million tokens. Absent prices and limits are unknown. IDs expire at the end of each call.

- For `engine.model/select`, decode `ModelSelectionInput`. The host sets `requires_image` and supplies eligible candidates with the first as `default_id`. Return a `ModelSelection` with one of their IDs. The host skips this call for an explicit model, an explicit route or fewer than two eligible candidates.
- For `engine.fallback/select`, decode `FallbackInput`. The last of the ordered `tried` candidates failed before the stream opened. The request gives a failure class, optional HTTP status, remaining attempt count and eligible alternatives in configuration order. Return a `FallbackDecision` with a `candidate_id` from `available` or an explicit `stop`. The host calls this operation even for a single alternative. Authentication failures skip the ordinary chain. A missing, stale or tried ID terminates the decision.

These operations receive no endpoint, account, raw error, tool arguments or conversation data. The host validates the final request and permission for each actual open. The host alone accounts for provider calls and invokes [fallback hooks](plugins-and-hooks.md#scoped-chatparams-patches).

### Reasoning

Register the pure unary `engine.reasoning/resolve` (major 1, revision 1) using
`hya_bus::engine::reasoning_resolve()` or `REASONING_RESOLVE`. Decode
`ReasoningInput` and return one `ReasoningDecision` from
`proto/hya/engine/reasoning.proto`. For `use_effort`, copy a canonical label
from `allowed` (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`,
`ultra`, `persistent`). For `omit`, return the empty submessage in field 2.
A missing decision, an input alias, `default` or a value outside the allowed
set fails validation.

Use `SessionEngine::with_reasoning_policy` with an implementation of
`hya_engine::modules::ReasoningPolicy`. The host calls `resolve` for an
adjustable default after `chat.params` and before hashing the request. It
passes the actual provider, base model and agent, the target kind, the
suggestion and its source, declared support, unknown support, previous
refusals and the permitted choices. An absent suggestion means no default.

Return `ReasoningDecision::Use(level)` for an entry in `allowed`, or
`ReasoningDecision::Omit` when `allow_omit` is true. `Use(Off)` explicitly
disables reasoning. Omission leaves the provider default in effect.
A user choice, a saved preference, an explicit route and a constrained
[child request](../guide/models-and-auth.md#reasoning-limits-for-subagents)
stay with the host. Account changes, retries and finite effort downgrades
reuse the decision for this round. A failover candidate gets its own check
when reached. A policy choice alone never rewrites a preference or emits a
provider rejection. Probes, summary generation and standalone model calls
keep their own effort handling.

### Continuation

Offer both pure unary operations on one instance at major 1, revision 1.
Use `proto/hya/engine/continuation.proto`. Each request has an `EndContext`
with the serving provider and base model, agent, depth, `STOP` or `LENGTH`,
ending signal and budget stage. `NONE` is a valid signal. Answer text is
absent by default. Even with an [`answer_tail` grant](../reference/configuration.md#continuation),
only a single eligible visible text part from the last step can contribute.
Hya checks the whole part before taking up to 200 trailing Unicode scalars.
Reasoning, tool data, system messages, hook text and earlier steps stay out.

- `engine.continuation/after_round` accepts `RoundEndInput` after an
  incomplete step without pending tools, before the final window. It reports
  visible text, reasoning evidence, `requests_used` and `requests_left`.
  Answer with `RoundDecision`. `ROUND_FINISH` ends this phase.
  `REQUEST_COMPLETION` adds a host prompt and makes a separately billed
  request in the same turn. Empty answers with reasoning, length limits,
  malformed tool markup, spurious summaries and announcements of a next
  step share two requests per stretch without progress. Hya never executes
  markup from the text. Complete answers and plain empty stops without
  reasoning bypass this operation.
- `engine.continuation/after_turn` accepts `TurnEndInput` only for a
  headless lead. After `run.headless(TurnEnded)`, Hya combines work reported
  by hooks, missing deliverables, the last step, job status, known tool
  requests and reminder counts. Return a `TurnDecision` from `allowed`.
  `TURN_FINISH` ends active continuation. The other choice is `REMIND` for
  unfinished work, `WAIT_FOR_JOBS` for running finite jobs before the final
  window, or `CHECK_COMPLETION` for a timed run with a known tool request,
  no earlier check and more than two final windows left. The driver sends
  at most 12 reminders without a time budget. It stops reminding after two
  ignored prompts, or one in the final window.

The host delivers ready job notices once at the waiting point and rechecks
them before honoring an early finish.
A new choice after a wait uses the same turn end. Hya sends no RPC for a
forced action. A zero, unknown or disallowed action fails validation.
A driver error preserves the committed turn. Explicit user stop still
dispatches `turn.stop` independently. A policy cannot cancel work, provide
prompt text, set a delay or reopen a cancelled turn.

### Tool selection

Offer the pure unary `engine.tools/select` (major 1, revision 1). Decode
`ToolSelectionInput` from `proto/hya/engine/tools.proto`. The provider,
base model, agent, depth, interaction and Actions flags, effective Code Mode and
optional context capacity describe the request. The capacity is the whole
window. Each optional candidate has an opaque nonzero `tool_ref`, displayed
name, description and estimated cost including its input schema. The schema,
history, arguments and tool results stay out of this call.

Return `ToolSelection.Preserve` to keep the list or `Select` with a set of
references from this call. An empty set removes every optional tool. The host
keeps its original order and mandatory declarations. A missing decision or a
zero, duplicate or unknown reference fails the decision. With no candidates
the host skips the call. It can reuse a successful selection within a turn
while its inputs and authorization stay valid.

For large catalogs, offer a [stream](#pure-decision-streams) on the same mount
with the same exact specification. Hya checks the encoded request and room for
a complete reply before dispatch, including the process envelope and base64.
If either exceeds unary capacity, the stream carries one `SelectRequest.input`
and one `SelectResponse.decision` across as many records as needed. Unsupported
streaming stops that request. A dispatched unary call never retries as a stream.

Each [chat parameter hook](plugins-and-hooks.md#lifecycle-hooks-reference)
can further reduce this round's tools. A direct call from the model must match
a displayed name in the actual request. An unoffered call gets a paired
`TOOL_UNAVAILABLE` result before provider lookup or tool hooks. Offered calls
still undergo normal permission checks. Subsequent rounds start from the
selector's result and run the hooks again.

### Pure decision streams

For a streaming decision, expose the exact contract at the matching point. In Rust use `MountBuilder::exclusive(point, handle).contract(spec).pure_mode().with_streams()` and implement `CapabilityProvider.OpenStream` (112 revision 2). If a service owns the workers, declare it, add `.needs_start()`, hand off both conduit IDs and the stream ID to a running worker, then accept with the exact spec. In a process bundle use `streams: true` in the manifest and `supports_stream: true` in the pure mount returned by initialization. Check the exact spec and call `stream.accept()` before waiting for data. No callback token, session, cursor or opening metadata is supplied.

Use lossless ordered DATA records with flags zero. Each direction starts at sequence 1. Native workers use the accepted stream ID and local conduit session number 1. ProcessBus uses `payload_base64` and numbers the end frame after the last data frame. Respect both byte and record credit. Hya targets 64 KiB or the peer's smaller record or initial byte limit. A slow reader stops the writer. The host sets no time limit for the handshake or the decision. It ends a call early only when the user cancels, the grant is revoked or the run's time budget ends.

An item starts with the nonzero field number of the operation's protobuf `oneof` (one byte), followed by the body size (four bytes, unsigned little endian). For a message field the body is that message encoded as protobuf. A bytes field carries its raw bytes. Omit the outer protobuf key and length. For example, field 3 with an empty body is `03 00 00 00 00`. The protocol permits multiple items per record and arbitrary splits inside headers and bodies. Decode text and messages only after receiving the declared number of bytes. Flush the last partial record at each phase boundary. Count headers and bodies against the output limit across all phases.

Send a complete terminal decision and finish the output direction before waiting for the host to finish sending. A process calls `stream.end()` and a native worker closes its send conduit. An end without any reply reports an execution failure, as an `INTERNAL` error does, so `on_failure = "builtin"` can recover it. A truncated reply, a missing record, a transport close without EOF or extra data after a terminal decision invalidates the operation. Dropping the call closes both directions.

### Context construction

The [context slot](../reference/configuration.md#context-builder) uses the pure, bidirectional `engine.context/build` contract. Register `hya_bus::engine::context_build()` in Rust or `CONTEXT_BUILD` in ProcessBus. A Rust worker passes the stream and its [service cache](native-abi.md) to `engine_stream::context::serve(stream, &cache, build)`. A process handler calls `service.serve(stream, build)` on one `ContextService` per instance from `bundle/shared/hya-bus-process/context.ts`. Both receive complete authorized inputs, including inline media. They never resolve external URLs or expose hidden provider state.

The request follows `proto/hya/engine/context.proto`. Use the generated field tags with the [stream framing rules](#pure-decision-streams).

1. `begin` gives the model, the context and output budgets when known, the overhead in tokens (including system and tools), and the tool, unit and message counts. Its transport-only `sync` identifies the candidate snapshot. If `replace_prompt` is true, read one UTF-8 `system` and the specified number of `tool` definitions. Each schema is JSON.
2. Each `unit` is followed by its declared number of `layout` items. A layout gives the original source, rendered role, zero-based batch in the original row and references for plain text results in order. A single assistant row may have several batches. A notice can have user role.
3. Skip the first `keep` batch bodies. Each `message` starts the next batch body in layout order. Parts are UTF-8 `text`, replayable `reasoning`, `media` followed by `data`, or `call`. A completed call is followed by `output_text` or `output_json`. An error is followed by `error`. Structured inputs, results and error values use JSON bytes. `input_end` finishes this upload.
4. On a cache miss, request the missing prefix once as described below. Validate all counts and pairings before calling the builder once.
5. Return either a single `result` with `PRESERVE` or ordered `use` and `inject` items followed by a `result` with `COMPOSE`. Echo the 16-byte `target` and set `retained` only if the SDK kept this snapshot. An explicit execution failure is a single empty `failed` item. End the response direction after the terminal item.

Each build opens a new stream. The first build in a turn, child or steering segment sends a full snapshot with `keep = 0`, no `base` and a complete prompt group. On later builds, `base` is an opaque 16-byte target from a previously acknowledged call in this scope. Take the matching snapshot when reading `begin`, keep its first `keep` bodies and append the new suffix. Reuse the prompt group unless replaced. Discard old references and layout even for an empty suffix.

If the named snapshot is missing, finish reading the suffix first. Send and flush `need_base(target)` before any output. The host supplies the prompt group if omitted, then exactly the first `keep` bodies and `repair_end`. A peer cannot choose the range. Sending another item before the repair or requesting a second repair is invalid. A cancellation, revocation, invalid plan or missing EOF discards the candidate. A valid decision with `retained = false` forces a full upload next time.

The SDK keeps only immutable bodies and prompt groups, subject to [the configured budget](../reference/configuration.md#context-builder). Rust charges allocated capacities and JS counts UTF-16 strings plus object allowances. Identifiers stay inside the transport. Never log, persist or expose them through a lookup API.

A plan can use a group once. Keep required groups in order, including the effective summary, notices, current input, steering and dependent tool batches. Reorder optional groups only between fixed boundaries. Only a referenced plain-text result within its own group accepts a positive token limit. Insertions precede the active input and follow any summary. Each contains nonempty text with optional group references, including references to omitted history. References are local to this call. Hya attributes material to the selected bundle. It checks that the sources exist in this call but does not show them to the model. The builder cannot set roles, sign reasoning or authorize tools.

The host fits tool feedback, runs the [scoped hook chain](plugins-and-hooks.md#scoped-chatparams-patches) once, estimates the edited request and checks each actual route's window. Retries reuse the request. The host discards the temporary view after the round. Replay recovers the original events. A request digest cannot reproduce temporary material.

### Compaction

Select one [compaction planner](../reference/configuration.md#compaction-planner) for two pure operations from `proto/hya/engine/compaction.proto`. Both require major 1, revision 1 and the exact generated digest. The host matches both to the same running instance. The native v3 and Bun ProcessBus test providers in `crates/hya-abi-v3-conformance/tests/fixtures/bus/` and `crates/hya-app/tests/fixtures/bus/engine.ts` exercise both operations.

| Operation | Native | ProcessBus |
| --- | --- | --- |
| `engine.compaction/decide` | Offer `engine::compaction_decide()` and implement `Execute`. | Declare `COMPACTION_DECIDE`. Decode with `decideInput(bytes)` and reply with `thresholds(compact_above, checkpoint_at?)`. |
| `engine.compaction/plan` | Mount `engine::compaction_plan()` with streams, accept in `OpenStream` and run `engine_stream::compaction::serve(io, plan)` in the worker. | Declare `COMPACTION_PLAN` with stream support. Pass the stream and callback to `servePlan(stream, plan)` from `bundle/shared/hya-bus-process/compaction.ts`. |

The automatic check sends only the model, window, usage, overhead and algorithm settings. Both operations receive the bound `options_json` object or `{}` as UTF-8 bytes. The effective window accounts for the configured cap. The physical window is optional. Usage includes overhead and any last-round usage floor. Return a required `compact_above` in tokens and optionally `checkpoint_at`, each from zero through the effective window. Usage must strictly exceed the first threshold to trigger compaction. Reaching the second permits a goal reminder. Omit it to disable the reminder.

The planner runs after ordinary rewriters when a legal cut remains. A manual request stops at the first successful rewriter. A model request skips the rewriters. Neither invokes `decide`. Use [pure decision stream framing](#pure-decision-streams) even for a small input.

1. Read `begin`, then one `row` per visible message in order. Each `part` gives a reference and step. Read either a UTF-8 `text` item or a `tool` header, JSON `input_json` and its visible `output`. Pending and running tools have no output. A JSON result carries JSON bytes. All other outputs are UTF-8, including eviction notices. Hidden reasoning, signatures and refused turns are excluded.
2. Read `cut` items in order of increasing removal, optional `previous_summary`, then `todo` and `file` items through `input_end`. References belong to this snapshot. A cut keeps the row at `kept_head` and later rows, and can also remove a completed prefix through `through_part` of the current assistant row. `retained_tokens` estimates the remaining context.
3. Optionally send `need_summary` with a cut reference and system and user prompts. Flush the request and wait. Hya checks the window, authorization and budget, then runs the current model without tools. Read one `attempt` for this cut, followed by `summary_text` only when `has_text` is true. A second request must choose a strictly larger removal. The SDK calls the planner again with the same snapshot and appended attempts.
4. Return one `no_change`, `fold` or explicit execution failure (`failed`) and finish sending. Only `fold` can change history. Select an offered cut and unique user and file references within the removed prefix. For the summary, choose `NONE`, `PREVIOUS` when present, `GENERATED` for the last nonempty attempt at that same cut, or `EXTRACT` with new text. Model-triggered folds require `NONE` and forbid `need_summary`. The model's own tool input stays in the retained step.

The host verifies EOF, live authority, references and unchanged history before recording a marker. It escapes summary tags, applies the user-message and file limits and carries the active checklist. A failed exchange cannot commit a partial marker. Reported model usage is settled independently, including when the provider subsequently fails or returns `no_change`.

## Decorator Delegation (`invoke_next`) & Effect Ceiling Guard

- **Stack delegation (`bus::invoke_next`):** The owner of an `ExclusiveStack` layer passes a call to the layer directly below its own, in the **same session-pinned snapshot**. See [Calling and delegating](#calling-and-delegating).

Hya checks the agent’s effect ceiling when selecting a tool. During delegation, a lower layer above that ceiling is refused.

<details class="guide-detail">
<summary>How restricted agents select a provider</summary>

**Effect Ceiling Guard:** When a restricted or read-only agent (such as `hya-plan` or a child session constrained by `withheld_tools`) resolves `hya.tool/<name>`, the host walks down the `ExclusiveStack` to the first candidate whose static maximum `EffectClass` stays within the agent's ceiling. Over-privileged wrappers are skipped automatically in favor of a compliant lower layer (such as builtin read-only `read`), or hidden with a diagnostic if no layer complies. A read-only agent keeps the [coordination tools](bundles.md) that Hya adds, such as `report` and `wait`.

</details>

## Calling and Delegating

### Call a mount point (`invoke_point`, `invoke_point_on`)

`invoke_point` calls the active owner. `invoke_point_on` can name another provider in the stack. Direct tool execution uses the tool runtime. Calling `hya.tool/<name>` by mount point returns `UNIMPLEMENTED`.

<div class="docs-tabs" data-label="Call targets">

<div id="bus-contract" data-tab="Contracts">

| Mount point | What runs |
| --- | --- |
| `<ns>/<op>` | The provider's contract with the highest `(major, revision)`. `served_by.spec` names it. |
| Exclusive system mount with a `CapabilityProvider` export | `Execute` on the mount's handle, with `mount_point` and `stack_cursor` set and `exact` absent. The reply must leave `exact` absent too. |

**Exact calls:** `bus::invoke` still selects a provider by exact contract, not by its place in the stack. Without a preferred provider, exactly one must offer that contract. If several do, the call returns `FAILED_PRECONDITION`, and the caller must name one. If a raw request also names a mount point, it must be that contract's `<ns>/<op>`, otherwise the call returns `INVALID_ARGUMENT`.

</div>

<div id="bus-api" data-tab="APIs & hooks">

| Mount point | What runs |
| --- | --- |
| Other `hya.api/<service>` | The bundle API. The payload is JSON `{method, path, session?, query?, body?}` and the reply is `{status, body}`. |
| `hya.hook/<point>` | The hook chain. The payload is JSON `{session?, input?}` and the reply is `{output}`. |

**Session:** Only hooks and the JSON bundle API path work without a session. A sessionless call to an `hya.api` mount with its own handler returns `FAILED_PRECONDITION`.

</div>

<div id="bus-unsupported" data-tab="Other mounts">

| Mount point | What runs |
| --- | --- |
| `hya.tool/<name>` | Not callable by mount point (`UNIMPLEMENTED`). |
| Any other exclusive system mount | `UNIMPLEMENTED`. |
| `hya.rewriter/*`, `hya.post_write/*`, `hya.events/*` | `NOT_FOUND`, because they have no exclusive stack. |

</div>

</div>

<details class="guide-detail">
<summary>Self-calls, inaccessible providers and status codes</summary>

- **Own layer:** A bundle cannot call its own layer by mount point, except over the JSON bundle API path.
- **Refusals:** A call by mount point returns `PERMISSION_DENIED` if the caller itself serves it, or a project bundle that the session cannot reach. An exact call or contract stream leaves those providers out, so it returns `NOT_FOUND`.
- **Provider status:** A `CapabilityProvider`'s own status code (1 to 16) reaches the caller unchanged, without its message. Any other code becomes `DATA_LOSS`.

</details>

### Delegate to the next layer (`invoke_next`)

Call `invoke_next` from a running `scoped` layer. The host selects the next layer on the same point and carries over the session, deadline, cancellation and call chain.

<div class="docs-tabs" data-label="Delegation rules">

<div id="bus-position" data-tab="Position">

- **Position:** The host records which layer is running, so the caller does not choose one. `invoke_next` runs the layer directly below it on the same point. A layer reached by exact contract or `invoke_point_on` delegates from its real position, even when it is not the active owner. Tool layers that cannot be called are passed over. Once a layer has received the call, its result stands.
- **Authority:** Owning the running layer is enough.

</div>

<div id="bus-targets" data-tab="Targets">

- **Contracts:** The next layer must offer the exact contract of the current call, including revision and schema digest. The host does not look for a compatible revision.
- **System mounts:** The next layer's `CapabilityProvider` handler runs. An `hya.api` layer without one answers through its bundle API.
- **Tools:** Inside a tool call, the payload is the JSON input of the next layer and the reply payload is its JSON output. `served_by.provider` is `builtin` or a bundle ID. The lower tool runs as a nested call with its own permission check on its own input, its own effect reservation, and before/after hooks. It can delegate further but cannot call other tools. A layer above the agent's effect ceiling is refused, not skipped.

</div>

<div id="bus-errors" data-tab="Errors">

| `invoke_next` status | Cause |
| --- | --- |
| `NOT_FOUND` | The caller is the bottom layer. |
| `UNIMPLEMENTED` | The next layer has no handler or tool for this point. |
| `FAILED_PRECONDITION` | The caller is not serving a mount point, for example a bundle API reached directly over HTTP, or the next layer lacks the exact contract. |
| `PERMISSION_DENIED` | There is no session, the request names another mount point, the next layer is a project bundle that the session cannot reach, or the next tool exceeds the effect ceiling. |
| `INVALID_ARGUMENT` | The payload for a tool or a bundle API is not valid JSON. |
| `UNAVAILABLE` | The chain has a cycle or too many hops, or a generation has retired. |

A failed lower tool keeps its kind, so a refused permission arrives as `PERMISSION_DENIED`. A `CapabilityProvider` layer passes its status through, as in a direct call.

</div>

</div>

<details class="guide-detail">
<summary>Session identity and inherited limits</summary>

**Inherited:** The session, remaining deadline, cancellation and call chain. A `pure` mount gets no session context, so only `scoped` mounts can delegate. The JSON payload for a bundle API layer may omit `session` or repeat the caller's. Any other session is `PERMISSION_DENIED`.

</details>

### Prepared events

A provider mounted as `scoped` can return prepared events from any of these calls. The host turns each one into a single-use grant for the immediate caller. A layer that delegates must offer its own events, because grants are not forwarded. An event always carries the provider's bundle ID.

<details class="guide-detail">
<summary>When a provider can return events</summary>

- A `pure` provider that offers events fails with `DATA_LOSS`. That includes a contract published only with `bus::offer`.
- A bundle API layer keeps its events only with a 2xx status.
- A caller that cannot receive events, such as a driver, gets `FAILED_PRECONDITION` after the provider has run.

</details>

## Execution Modes & Cycle Protection

**Always-on Bus:** `CapabilityDirectory` (`16@2`) is offered to every runtime bundle by default.

<div class="docs-tabs" data-label="Execution mode">

<div id="bus-pure" data-tab="Pure">

`pure`: Executes with `EXECUTE_ONLY` and supports synchronous C fast paths (`Router::binary_driver` and `Router::json_driver`) for single-operation drivers.

</div>

<div id="bus-scoped" data-tab="Scoped">

`scoped`: Grants a session-scoped `context_token` bounded by the callee's negotiated `grants` and parent write-set fence.

</div>

</div>

If a call returns `UNAVAILABLE`, check for a repeated layer or a chain longer than 16 hops.

<details class="guide-detail">
<summary>Cycle detection and hop counting</summary>

**Per-call-chain cycle guard:** One chain follows bus calls through contracts, system mounts, bundle APIs and hooks, with or without a session. A provider instance can appear once per mount point, and a chain has at most 16 hops (`MAX_BUS_HOPS`). A repeated layer or a 17th hop fails with `UNAVAILABLE`. The original caller is not a hop, delegation between tool layers adds none, and a new turn starts a new chain. Unrelated sessions that call two bundles in opposite directions do not block each other.

</details>

<details class="guide-detail">
<summary>Catalog updates and reducer replay</summary>

- **Turn-idle snapshot swap:** Bundle updates hot-reload live into the daemon catalog. Active sessions switch snapshots atomically at turn-idle boundaries (or `/reload`).
- **State:** A bundle folds the `Event::Extension` records of its own ID. See [how another bundle takes over](#drivers-and-bundle-state-with-several-providers).

</details>

## Authoring with `hya-bus` `4.0.1` (Native) & `ProcessBus` v2 (JS)

The Rust dependency below follows the [standalone SDK example](native-abi.md#1-get-hya-bundle-sdk). The SDK release, Native ABI v3 and JavaScript ProcessBus v2 have separate version numbers.

<div class="docs-tabs" data-label="Authoring environment">

<div id="bus-sdk" data-tab="Rust SDK">

Use the [independent SDK release](native-abi.md#1-get-hya-bundle-sdk) (layout 4, SDK `4.0.1`, exposing `sdk_features`: `"unified_mounts"`, `"invoke_next"`, `"bus_streams"`, `"scoped_bus"`, `"binary_driver"`, `"json_driver"`).

```toml
[dependencies]
hya-bus = { version = "4", path = "../sdk/crates/hya-bus" }
```

Adjust the path relative to your `Cargo.toml`. The source checkout used for this guide has `hya-bus` and `hya-bundle-sdk` at `5.0.0`. If using those sources, match the dependency version to that checkout.

</div>

<div id="bus-process" data-tab="JS process">

Use `runtime.kind: js` with `mode: process`. Register the offers in `initialize` and handle inbound calls through the [ProcessBus adapter](#js-sidecar-processbus-v2). See [Sidecar Plugins](plugins-and-hooks.md) for the underlying JSON-RPC transport.

</div>

</div>

### Declare mounts in `bundle.yaml`

Declare the capabilities your bundle **provides** in `mounts.exports`. Calling a peer needs no declaration. The following [manifest](bundles.md#bundleyaml-manifest--descriptors) illustrates two exports. Supply the native implementation and `tools/read.json` separately.

```yaml
kind: Bundle
schema_version: 2
identity:
  id: acme/semantic-read
  version: "0.2.0"
  publisher: acme
runtime:
  kind: native
  abi_version: 3
  crate_dir: native
  capabilities: [tools, apis]
  optional_interfaces:
    - { interface_id: 16, min_revision: 2 }
resources:
  tools:
    - { id: read, path: tools/read.json, overrides: hya/bare }
mounts:
  exports:
    - point: hya.tool/read
      topology: exclusive
      mode: scoped
    - point: hya.api/semantic-read
      topology: exclusive
      mode: scoped
```

<details class="guide-detail">
<summary>Required exports, aliases and legacy manifests</summary>

Explicit `mounts` declarations replace legacy `ExtensionRegistry (7)` dependencies (now deprecated with `removed_after = "0.70.0"`). Legacy `schema_version: 2` manifests without `mounts` are auto-projected deterministically by the host so existing `v0.6.0` archives continue to load without recompilation.

Bundles that declare explicit `mounts` do not fall back to implicit auto-projection: `mounts.exports` must list the canonical mount point for every declared capability (`hya.tool/<name>`, `hya.hook/<id>`, `hya.skill/<id>` for a bundle without agents, `hya.command/<id>`, `hya.agent/<id>`, `hya.uri/<scheme>`, `hya.driver/<driver>`, `hya.rewriter/<name>`, `hya.post_write/<name>`, and `hya.api/<service>` derived from the bundle identity basename when APIs are declared), as well as any runtime mount or contract offer emitted by the bundle. Tool `aliases` belong to their already-mounted canonical `hya.tool/<name>` and do not need separate entries in `mounts.exports`. Incomplete explicit `mounts` are rejected at package preparation and install time. A hook point that the bundle itself declares for others to implement (`<bundle-id>:<point>`) is not an export and needs no mount.

</details>

<details class="guide-detail">
<summary>Protected tools and native registration</summary>

Protected tools (`todo`, `rewrite`, and `read`, plus any dynamically registered `protected: true` tool) cannot be aliased in manifest `resources.tools[].aliases` or tool descriptor `aliases`. `todo` and `rewrite` cannot be overridden at all; `read` may be overridden only by a tool whose canonical name is `read` and that sets `overrides: hya/bare` (manifest-level or tool-level), or the host ignores its version. A native tool runs through its `ToolRegistration`, so list its mount in `bundle.yaml` and do not `mount` it in `describe`.

</details>

### Whole-bundle fault isolation

If an already-installed bundle or plugin fails manifest/mount validation, declares a protected tool alias, collides on a canonical tool name, or emits a runtime export missing from its explicit `mounts`, the host isolates that offending source as a whole rather than failing daemon startup or reload. Higher-priority valid sources (ranked by `ScopeTier`, then install time) remain active, a warning is logged, and a `source_isolated` diagnostic appears in `hya bus conflicts`, `hya bus inspect <point>`, `/v2/bus/conflicts`, and `/bus`.

### Publish, invoke, delegate & stream in Rust

These functions belong in a native bundle. Use the shared imports with the example you choose. In a tool handler, pass the lower layer its JSON input. In a capability handler, use its contract payload.

<details class="guide-detail">
<summary>Shared Rust imports</summary>

```rust
use hya_bus::conduit::{
    BUNDLE_TO_HOST, CONDUIT_RECORD_DATA, ConduitConfig, DELIVERY_LOSSLESS_ORDERED,
};
use hya_bus::status::STATUS_CLOSED;
use hya_bus::wire::handshake::DescribeResponse;
use hya_bus::{
    CallContext, CallError, MountBuilder, StreamTarget, invoke_next, invoke_point, mount,
    open_stream, requirement_v2,
};
```

</details>

<div class="docs-tabs" data-label="Native examples">

<div id="bus-publish" data-tab="Publish">

```rust
// Call this from BundleAuthor::describe, next to the ToolRegistration for `read`.
// CapabilityProvider::execute serves the mount under handle 10.
fn declare(desc: &mut DescribeResponse) {
    desc.optional.push(requirement_v2());
    mount(
        desc,
        MountBuilder::exclusive("hya.api/semantic-read", 10)
            .scoped_mode()
            .with_streams(),
    );
}
```

</div>

<div id="bus-invoke" data-tab="Call">

```rust
// Invoke a logical mount point (no hardcoded peer bundle ID):
async fn call_workspace(ctx: &CallContext<'_>, payload: Vec<u8>) -> Result<Vec<u8>, CallError> {
    // `payload` is JSON such as {"method": "GET", "path": "/files"}.
    let reply = invoke_point(ctx, "hya.api/workspace-files", payload).await?;
    Ok(reply.payload)
}
```

</div>

<div id="bus-delegate" data-tab="Delegate">

```rust
// In Tool::execute, pass JSON tool input to the next layer (e.g. builtin read):
async fn delegate_read(ctx: &CallContext<'_>, payload: Vec<u8>) -> Result<Vec<u8>, CallError> {
    let reply = invoke_next(ctx, payload).await?;
    Ok(reply.payload)
}
```

</div>

<div id="bus-upload" data-tab="Stream">

This example sends records to `loop.eval/verify` and reads replies after closing the upload. Use concurrent sending and receiving if the peer can reply during upload.

<details class="guide-detail">
<summary>Complete stream_eval function</summary>

```rust
// Upload records, end the upload, then read every reply. Read while sending instead
// if the provider answers before the upload ends, or both windows can fill up.
async fn stream_eval(ctx: &CallContext<'_>, upload: Vec<Vec<u8>>) -> Result<Vec<Vec<u8>>, CallError> {
    let config = ConduitConfig {
        direction: BUNDLE_TO_HOST,
        delivery_class: DELIVERY_LOSSLESS_ORDERED,
        record_kind: CONDUIT_RECORD_DATA,
        // Zero asks for the host's defaults.
        session_byte_cap: 0,
        global_byte_cap: 0,
        session_record_cap: 0,
        global_record_cap: 0,
    };
    let stream = open_stream(ctx, StreamTarget::Point("loop.eval/verify"), config).await?;
    for (seq, payload) in (1..).zip(upload) {
        // Any session ID but 0.
        stream.send_frame(1, seq, payload).await?;
    }
    stream.send_conduit().close()?;
    let mut replies = Vec::new();
    loop {
        // Session 0 reads the records of every session.
        match stream.recv_batch(0, 16).await {
            Ok(batch) => replies.extend(batch.into_iter().map(|record| record.payload)),
            Err(error) if error.code == STATUS_CLOSED => return Ok(replies),
            Err(error) => return Err(error),
        }
    }
}
```

</details>

</div>

</div>

### Streams

`open_stream` addresses a provider like a call does: by mount point (the active or preferred layer) or by exact contract. The provider must declare stream support. A provider's contract can have only a stream handler. A provider that ties on the contract's mount point holds no layer, so it receives `exact` without `mount_point` and cannot delegate.

<div class="docs-tabs" data-label="Stream lifecycle">

<div id="bus-open" data-tab="Open">

**Acceptance:** The call returns once the provider accepts, within 30 seconds or the caller's remaining deadline if that is shorter. A refusal is `FAILED_PRECONDITION`, a provider without stream support `UNIMPLEMENTED`, and a timeout `DEADLINE_EXCEEDED`.

</div>

<div id="bus-limits" data-tab="Limits">

**Limits:** Zero in `ConduitConfig` asks for the default, and other values are clamped.

| Limit | Default | Range |
| --- | --- | --- |
| `session_byte_cap` | 1 MiB | 1 KiB to 16 MiB |
| `session_record_cap` | 256 | 16 to 4096 |
| `global_byte_cap`, `global_record_cap` | Twice the session limit | Up to 64 MiB and 16384 |

A record must fit in the session byte limit with its header, and in 12,579,840 bytes when either side is a process. A larger record to or from a process ends only its own stream.

</div>

<div id="bus-close" data-tab="Close">

- **Half-close:** Closing the send conduit ends only that direction. Accepted records are still delivered, and the peer then reads `STATUS_CLOSED`, or the end of its iterator in JavaScript. `close()` returning 0 for the send side means that the host accepted the records, not that the peer read them. Closing the receive conduit discards what is queued there. The provider's next reply then fails with `STATUS_CLOSED`, unless the caller has also closed its send conduit. In that case a native provider can keep replying even after reading the last record (`STATUS_CLOSED` / input EOF); those replies are discarded until the provider closes its send conduit or the stream lifetime ends. `BusStream::close()` closes both.
- **Lifetime:** A stream belongs to the call that opened it. When that call returns or is cancelled, the stream ends at once and may lose records in transit. If the caller had already closed its send conduit, the accepted records get up to 2 seconds to reach the provider. Replies during that drain window—including replies written by a native provider after reading input EOF—are discarded until the provider closes its send conduit or the stream lifetime ends. The session no longer counts as busy, so it can start new turns. The stream also ends at once, even during those 2 seconds, when either generation retires, the session is deleted or its work is cancelled. A caller that must know that its last records arrived should read a reply or the end of the stream before it returns.

</div>

</div>

### JS sidecar `ProcessBus` v2

JavaScript process bundles use JSON-RPC over stdio. The host fixes the mount list at initialization. Use the [shared ProcessBus adapter](../../bundle/shared/hya-bus-process/README.md) to handle calls and streams.

<div class="docs-tabs" data-label="ProcessBus operations">

<div id="bus-unary" data-tab="Unary">

**Unary (`invoke`):** Runs non-blocking inside `AsyncLocalStorage` and returns `{ payload?, payload_base64? }`. Omitting `invoke` replies `-32601`, keeping `api/request` fallback seamless for `hya.api/*` bundles.

**Symmetric `invokeNext`:** JS layers delegate down `ExclusiveStack` identically to Native bundles—inside `tool/call` on `hya.tool/<name>` (with the lower tool's own permissions, effect reservation, effect-ceiling guard, and hooks), inside `api/request` or `bus/invoke` on `hya.api/<service>`, and inside `bus/invoke` on `<ns>/<op>` contracts or exclusive system mounts.

<details class="guide-detail">
<summary>Request IDs, method names and call context</summary>

JS `mode: process` bundles speak full bidirectional `ProcessBus` v2 over stdio JSON-RPC (accepting both numeric `u64` and string `"bus:<n>"` JSON-RPC request IDs). They declare mounts in their `initialize` reply, serve inbound `bus/invoke` and `bus/stream_open` calls, and call back into the host bus via `bus/discover`, `bus/invoke`, `bus/invoke_next`, and `bus/stream_open` across JS <-> Native, JS <-> JS, `hya.api/*`, `hya.hook/*`, and `hya.tool/*` stacks. Mounts cannot change after `initialize`.

**Per-call scoped tokens & `AsyncLocalStorage`:** For every inbound call (`tool/call`, `api/request`, `hook/*`, `bus/invoke`, and `bus/stream_open`), the host mints a single-call (or stream-lifetime) `host_capability` token bound to `(session, call_chain, stack_layer, deadline_mono_ns, cancel)` and revokes it on completion. The shared [`ProcessBus` adapter](../../bundle/shared/hya-bus-process/README.md) binds this context with `AsyncLocalStorage` so concurrent sessions on one sidecar automatically attach their own token to `bus.discover`, `bus.invoke`, `bus.invokeNext`, and `bus.openStream`. Forged or expired tokens fail with `PERMISSION_DENIED`; sessionless calls allow only sessionless `hya.api/*` JSON bundle APIs and `hya.hook/*`.

</details>

</div>

<div id="bus-js-stream" data-tab="Streaming">

- **Refuse (`streamOpen`):** Throw or reject before accepting. A `BusRpcError` sets the error reply (`data.bus_status` preserves `1..16`; `-32601` means unsupported).
- **Accept (`streamOpen`):** Call `stream.accept()`, use the stream, or return. Accept explicitly before slow work, because the host waits a limited time unless the stream carries an [engine decision](#pure-decision-streams).
- **End:** `for await (const frame of stream)` ends when the peer has sent its last frame. `await stream.end()` ends only the bundle's own direction, and `stream.close()` ends both.

<details class="guide-detail">
<summary>End frames and flow control</summary>

On the wire, a `bus/stream_frame` with `"end": true` ends its sender's direction. It carries no payload, has a `seq` one above the highest that its sender has used, and neither uses nor earns credit. A later frame from that sender fails only that stream. `bus/stream_close` ends both directions, and a child that never sends `end` keeps working. Once both directions have ended, the host also sends `bus/stream_close` with code 0. The shared adapter ignores it.

Streams use **dual byte + frame flow control**: each direction allows up to 64 frames in flight (`initial_credit`) while bounding in-flight bytes by `global_byte_cap` (`initial_byte_credit`, 2 MiB default, replenished via `byte_credit` on `bus/stream_credit`). Up to 64 small frames send without round-trip stalls while large frames respect byte backpressure. Raw peers that omit `initial_byte_credit` remain supported with frame-only credit.

</details>

</div>

<div id="bus-payload" data-tab="Data & errors">

- **Payloads & prepared events:** `payload_base64` carries arbitrary binary bytes losslessly; valid UTF-8 JSON populates `payload`. Calling a Native provider that returns non-empty `prepared_events` fails with `FAILED_PRECONDITION`.
- **Error fidelity (`1..16`):** Host errors attach `data: { bus_status, status_name }` exposed on `BusRpcError.busStatus`. Throwing `BusRpcError.fromBusStatus(N, message)` (for `N` in `1..16`) from `invoke` or `streamOpen` restores `Error::Provider(N)` unchanged to Native and JS callers.

</div>

</div>

### Payload sizes & fast-path drivers

`bus::MAX_PAYLOAD` is **16 MiB per request or reply** (0–24 KiB inline in `payload`; > 24 KiB–16 MiB as one `MEDIA_OPAQUE` attachment; > 16 MiB fails with `RESOURCE_EXHAUSTED`).

<details class="guide-detail">
<summary>Synchronous drivers and directory polling</summary>

- `Router::binary_driver` and `Router::json_driver` remain supported on `mode: pure` single-operation drivers for zero-async-dispatch host-task execution.
- `bus::watch(ctx, &accepted, preferred, interval)` polls directory changes on demand (clamped to 100 ms–60 s) within the parent call lifetime.

</details>

## Inspecting the bus

Start with the mount table, then inspect a single point. Check the active provider and its scope before changing priority.

<div class="docs-tabs" data-label="Inspect the bus">

<div id="bus-cli" data-tab="CLI">

```sh
hya bus tree
hya bus inspect hya.tool/read
hya bus conflicts
```

To inspect the order for a tool, pass its short name to `hya bus priority read`. Add `--session <ID>` to `tree`, `inspect` or `conflicts` to inspect a specific session. See the [CLI reference](../reference/cli.md#hya-bus).

</div>

<div id="bus-tui" data-tab="TUI">

Open `/bus` to browse mount domains, provider order, pipelines and conflict warnings. Changing provider priority affects future calls.

| Key | Action |
| --- | --- |
| `u` / `d` | Move the selected provider up or down. |
| `a` | Restore the default order. |
| `p` | In a fully trusted Project, switch between user and Project scope. |

</div>

<div id="bus-http" data-tab="HTTP & gRPC">

Use [`hya.v2.Bus`](protocol-and-sdk.md#bus-inspection--logical-api-routing-bus) to inspect and update the bus from a client.

| Route | Purpose |
| --- | --- |
| `GET /v2/bus/mounts` | List mount points. |
| `GET /v2/bus/mounts/{point}` | Inspect one mount. |
| `GET /v2/bus/conflicts` | Review diagnostics. |
| `PUT /v2/bus/priority` | Set user or Project tool priority. |

<details class="guide-detail">
<summary>Logical API routes and provider selection</summary>

`ANY /v2/bus/apis/{service}/{path}` and `ANY /v2/sessions/{session}/bus/apis/{service}/{path}` call a logical API, optionally with `?provider=<bundle_id>`, which must be a candidate of that mount and never falls back. Legacy `/v2/.../bundles/{bundle}/...` routes reach the named bundle, or the one that replaces it or ranks above it on its `hya.api/<service>` mount (see [Protocol & SDK](protocol-and-sdk.md#bus-inspection--logical-api-routing-bus)).

</details>

</div>

</div>
