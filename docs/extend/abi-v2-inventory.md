# Native ABI v2 usage inventory

This inventory records the Native ABI v2 dependencies of the official bundles at
`hya-bundles @ 75cae0f` and the two native fixtures at `hya @ 9bca45bf`.
Use it to size the ABI v3 boundary and its rollout (HT-12–HT-18), assign bundle
migration work (HT-17), and identify behavior to preserve through the cutover.
ABI v2 has retired. See the [migration guide](native-abi-migration.md) and [Native Runtime ABI v3](native-abi.md) for the current authoring contract.

## Inspecting the inventory

Run the searches from a directory containing both repositories, or pass their
paths to `git -C`. Each command reads the pinned revision.

```sh
git -C hya-bundles ls-tree -r --name-only 75cae0f -- bundles |
  rg '^bundles/(builtin|examples|extra)/[^/]+/bundle.yaml$'
git -C hya-bundles grep -n 'abi_version:' 75cae0f -- 'bundles/*/bundle.yaml'
git -C hya show 9bca45bf:crates/hya-runtime-abi/src/host.rs | nl -ba
git -C hya show 9bca45bf:crates/hya-runtime-abi/src/extensions.rs | nl -ba
git -C hya-bundles grep -n -E '(\.session_store\(|\.append_events\()'   75cae0f -- bundles/builtin/session-title/native/src/service.rs
git -C hya-bundles grep -n -E 'impl .*NativeHook for' 75cae0f -- bundles
```

For example, the title service binds `store` from `runtime.session_store()`
and calls `store.append_events` twice. Trace local plane bindings as well as
chained getters. Inspect registration exports and follow delegated registration
functions. For production counts exclude test targets, test-gated modules and
test adapters. Check matching method names against their receiver types and
follow shared helpers to their calling bundles. Count each method once for
surface coverage and each package once per method for consumer coverage.

References are `file:line` at the pinned revisions. Host paths start at the
`hya` root. Bundle paths start at the `hya-bundles` root. In the two method
matrices, `<package directory>/[core/]src/...` expands from that package's
`native/` directory in the manifest table.

## Bundle and fixture inventory

There are **31 bundles**: **21 builtins** (17 native and 4 static/TUI),
**3 examples** (2 native and 1 static), and **7 extras** (5 JS processes and
2 static manifests with MCP declarations). All **19 native** manifests declare
`runtime.abi_version: 2`. The 12 portable manifests omit it. The packaging
script independently checks the 19/12 split (`scripts/package.py:56` and
`scripts/package.py:86` in `hya-bundles`). The host ABI SemVer at this pin
is `2.0.0` (`versions.toml:3`), distinct from the manifest's ABI major.

**Mechanical** means a port to the planned SDK with existing behavior and
ownership. **Redesign** means the migration must rework a transaction,
state, scheduling, or wire seam. These are sizing judgments. The hook names
and exact production caller evidence are in the matrices below.


| Package | Tier and manifest evidence | Runtime / `abi_version` | Production ABI v2 surface | HostRuntime methods | Migration |
| --- | --- | --- | --- | --- | --- |
| `hya/agent-channels` | builtin, `bundles/builtin/agent-channels/bundle.yaml:10` | native / 2 | `NativeBundleApiHandler` × 2, `NativeHook` × 2, `NativeService`, `ProjectionReducer`, `Tool` × 2, `UriSchemaHandler`. Shares transient team/mailbox state with multi-agent. Reducer: `ChannelsTeamReducer` (`bundles/builtin/agent-channels/native/src/lib.rs:5`). | `append_extension_event`, `read_projection`, `session_metadata`, `stage_extension_event`, `append_batch`, `get_transient_state`, `set_transient_state`, `read_claim`, `turn_status`, `resolve_scope_catalog`, `invoke_bundle_api` | Redesign (HT-17.2) |
| `hya/basic-tui-components` | builtin, `bundles/builtin/basic-tui-components/bundle.yaml:4` | TUI only / omitted | TUI extension, no native registration | — | Unchanged |
| `hya/coding-extras` | builtin, `bundles/builtin/coding-extras/bundle.yaml:10` | native / 2 | `NativeBundleApiHandler`, `NativeHook` × 2, `NativeService`, `PostWriteNormalizer`, `Tool` × 7. Produces `PostWrite` normalizer, uses permission and interaction (`bundles/builtin/coding-extras/native/src/lib.rs:5`). | `session_metadata`, `project_changes`, `allowed_workspace_roots`, `turn_status`, `bundle_config`, `authorize_permission` | Redesign (HT-17.1) |
| `hya/compaction` | builtin, `bundles/builtin/compaction/bundle.yaml:10` | native / 2 | `ProjectionReducer`, `Rewriter`. Reducer: `CompactionProjectionReducer` (`bundles/builtin/compaction/native/src/lib.rs:92`). | `compact_window`, `bundle_config` | Redesign (HT-17.2) |
| `hya/core-agents` | builtin, `bundles/builtin/core-agents/bundle.yaml:4` | static / omitted | Agent definitions, no native registration | — | Unchanged |
| `hya/core-commands` | builtin, `bundles/builtin/core-commands/bundle.yaml:4` | static / omitted | Command assets, no native registration | — | Unchanged |
| `hya/core-skills` | builtin, `bundles/builtin/core-skills/bundle.yaml:4` | static / omitted | Skill resources, no native registration | — | Unchanged |
| `hya/direct-shell` | builtin, `bundles/builtin/direct-shell/bundle.yaml:10` | native / 2 | `NativeHook`. Returns a declarative user `bash` call (`bundles/builtin/direct-shell/native/src/lib.rs:61`). | — | Mechanical (HT-17.1) |
| `hya/goal` | builtin, `bundles/builtin/goal/bundle.yaml:10` | native / 2 | `NativeDriver`, `NativeService`. Declares `hya/goal:evaluate` (`bundles/builtin/goal/native/src/lib.rs:27`). | `read_projection`, `run_turn`, `complete`, `get_bundle`, `bundle_config`, `has_hook`, `invoke_hook` | Redesign (HT-17.2) |
| `hya/hashline` | builtin, `bundles/builtin/hashline/bundle.yaml:11` | native / 2 | `Tool` × 4. Consumes `PostWrite` under file reservation, uses handle/URI and permission planes (`bundles/builtin/hashline/native/src/lib.rs:92`). | — | Redesign (HT-17.1) |
| `hya/loop` | builtin, `bundles/builtin/loop/bundle.yaml:10` | native / 2 | `NativeDriver`, `NativeService`. Declares `hya/loop:verifier`, `hya/loop:planner`, `hya/loop:should_stop` (`bundles/builtin/loop/native/src/lib.rs:44`). | `read_projection`, `session_metadata`, `spawn_session_and_run`, `complete`, `publish_extension`, `get_bundle`, `bundle_config`, `invoke_hook` | Redesign (HT-17.2) |
| `hya/multi-agent` | builtin, `bundles/builtin/multi-agent/bundle.yaml:11` | native / 2 | `NativeBundleApiHandler`, `NativeHook`, `NativeService`, `ProjectionReducer`, `Tool` × 6, `TurnAdmission`. Consumes `AgentRoster` and declares/implements `hya/multi-agent:spawn`. Reducer: `TeamReducer` (`bundles/builtin/multi-agent/native/src/lib.rs:5`). | `session_exists`, `read_projection`, `read_extension_state`, `session_metadata`, `runtime_owner_id`, `stage_extension_event`, `append_batch`, `get_transient_state`, `set_transient_state`, `subscribe_transient_state`, `get_state`, `put_state`, `acquire_claim`, `renew_claim`, `release_claim`, `read_claim`, `list_claims`, `run_turn_with_admission`, `stop_fenced_sidecar`, `cancel_turn`, `turn_status`, `user_text`, `drain_cause`, `complete`, `model_catalog`, `subscribe`, `get_agent`, `bundle_config`, `agent_call_options`, `authorize_agent_run`, `has_bundle`, `invoke_bundle_api`, `invoke_hook` | Redesign (HT-17.4) |
| `hya/network` | builtin, `bundles/builtin/network/bundle.yaml:10` | native / 2 | `NativeHook`, `NativeService`, `Tool` × 2. Registers a service even though its manifest declares tools and hooks only (`bundles/builtin/network/native/src/lib.rs:60`). | `bundle_config` | Mechanical (HT-17.1) |
| `hya/plan` | builtin, `bundles/builtin/plan/bundle.yaml:11` | native / 2 | `NativeHook`, `Tool`. Uses interaction plane for plan approval (`bundles/builtin/plan/native/src/lib.rs:14`). | — | Mechanical (HT-17.1) |
| `hya/provider-anthropic` | builtin, `bundles/builtin/provider-anthropic/bundle.yaml:9` | native / 2 | `Decoder`, `Protocol` (`bundles/builtin/provider-anthropic/native/src/lib.rs:23`). | — | Redesign (HT-17.3) |
| `hya/provider-google` | builtin, `bundles/builtin/provider-google/bundle.yaml:9` | native / 2 | `Decoder`, `Protocol` (`bundles/builtin/provider-google/native/src/lib.rs:21`). | — | Redesign (HT-17.3) |
| `hya/provider-grok` | builtin, `bundles/builtin/provider-grok/bundle.yaml:9` | native / 2 | `Protocol`, `ProviderAuthFlow`. Uses shared OpenAI Responses decoder and registration-time host version (`bundles/builtin/provider-grok/native/src/lib.rs:23`). | — | Redesign (HT-17.3) |
| `hya/provider-openai` | builtin, `bundles/builtin/provider-openai/bundle.yaml:9` | native / 2 | `CompactWire`, `Decoder`, `Protocol` × 2, `ProviderAuthFlow` (`bundles/builtin/provider-openai/native/src/lib.rs:31`). | — | Redesign (HT-17.3) |
| `hya/session-title` | builtin, `bundles/builtin/session-title/bundle.yaml:12` | native / 2 | `NativeHook`, `NativeService` (`bundles/builtin/session-title/native/src/lib.rs:91`). | `append_events`, `read_projection`, `stream`, `agent_call_options` | Redesign (HT-17.2) |
| `hya/workflow` | builtin, `bundles/builtin/workflow/bundle.yaml:10` | native / 2 | `NativeBundleApiHandler`, `NativeService`, `ProjectionReducer`, `Tool`. Captures a runtime handle for async root-activity cleanup. Reducer: `WorkflowProjectionReducer` (`bundles/builtin/workflow/native/src/lib.rs:5`). | `read_events`, `append_extension_event`, `read_projection`, `read_extension_state`, `runtime_owner_id`, `find_sessions_with_extension`, `resolve_model_route`, `resolve_scope_catalog`, `authorize_agent_run`, `invoke_bundle_api` | Redesign (HT-17.2) |
| `hya/workspace-files` | builtin, `bundles/builtin/workspace-files/bundle.yaml:9` | native / 2 | `NativeBundleApiHandler`, `NativeHook` (`bundles/builtin/workspace-files/native/src/lib.rs:181`). | `session_metadata`, `allowed_workspace_roots`, `bundle_config`, `global_config` | Redesign (HT-17.1) |
| `hya/argus-example` | examples, `bundles/examples/argus-example/bundle.yaml:4` | static / omitted | Workflow assets and agents, no native registration | — | Unchanged |
| `hya/cli-driver-example` | examples, `bundles/examples/cli-driver-example/bundle.yaml:9` | native / 2 | `NativeBundleApiHandler`, `NativeDriver` (`bundles/examples/cli-driver-example/native/src/lib.rs:131`). | — | Mechanical (HT-17.1) |
| `example/mini-agents` | examples, `bundles/examples/mini-agents/bundle.yaml:9` | native / 2 | `Tool` (`bundles/examples/mini-agents/native/src/lib.rs:116`). | `read_projection`, `spawn_session_and_run`, `authorize_agent_run` | Mechanical (HT-17.1) |
| `hya-extra/disk-inspector` | extra, `bundles/extra/disk-inspector/bundle.yaml:4` | JS process + TUI / omitted | Global API and TUI panel, no native registration | — | Unchanged |
| `hya-extra/jev-model-router` | extra, `bundles/extra/jev-model-router/bundle.yaml:4` | JS process / omitted | `chat.params`, no native registration | — | Unchanged |
| `hya-extra/model-fallback` | extra, `bundles/extra/model-fallback/bundle.yaml:4` | JS process / omitted | `model.fallback`, no native registration | — | Unchanged |
| `hya-extra/orchestrator` | extra, `bundles/extra/orchestrator/bundle.yaml:4` | JS process / omitted | Workflow tool and agents, no native registration | — | Unchanged |
| `hya-extra/scout` | extra, `bundles/extra/scout/bundle.yaml:4` | static + MCP / omitted | Scout agent and zvec-grep MCP declaration, no native registration | — | Unchanged |
| `hya-extra/token-summary` | extra, `bundles/extra/token-summary/bundle.yaml:4` | JS process / omitted | Token summary tool and session API, no native registration | — | Unchanged |
| `hya-extra/zvec-grep` | extra, `bundles/extra/zvec-grep/bundle.yaml:4` | static + MCP / omitted | MCP tool and skill declaration, no native registration | — | Unchanged |

The shared workspace members below have no runtime manifest or ABI major of their own. The five bundle-private native core crates are included in their owners’ rows above (`Cargo.toml:4` in `hya-bundles`).

| Shared crate or host fixture | ABI major | v2 usage and source | Migration |
| --- | --- | --- | --- |
| `crates/hya-bundle` (bundle workspace) | — | Prepared bundle/catalog models and package verification, re-exports `hya_proto::bundle`. No native traits or host calls (`crates/hya-bundle/src/lib.rs:37` and `crates/hya-bundle/Cargo.toml:13` in `hya-bundles`). | Mechanical, HT-17.1 build and packaging |
| `crates/hya-bundle-trust` (bundle workspace) | — | Shared workspace signature/trust dependency with no native registrations or ABI crate dependency (`crates/hya-bundle-trust/Cargo.toml:14` in `hya-bundles`). | No SDK port, HT-17.1 packaging dependency |
| `bundles/shared/file-diff` | — | Local diff helper uses `hya_tool::path::display_path`, no host calls (`bundles/shared/file-diff/src/lib.rs:6`). | Mechanical, HT-17.1 |
| `bundles/shared/iteration-driver` | — | Driver outcome/error types and `Projection` transcript traversal for goal and loop, no direct host calls (`bundles/shared/iteration-driver/src/lib.rs:8` and `bundles/shared/iteration-driver/src/lib.rs:223`). | Redesign transcript input, HT-17.1 workspace / HT-17.2 consumers |
| `bundles/shared/team-contract` | — | Serde DTOs, keys, peer bundle IDs and route names for multi-agent and agent-channels, no native traits or host calls (`bundles/shared/team-contract/src/lib.rs:10` and `bundles/shared/team-contract/Cargo.toml:11`). | Mechanical shared data, HT-17.2 and HT-17.4 |
| `crates/hya-e2e/tests/fixtures/mini-agents` | 2 (`crates/hya-e2e/tests/fixtures/mini-agents/bundle.yaml:9`) | `Tool` (task), permission and cancellation via `ToolCtx`, `read_projection`, `authorize_agent_run`, `spawn_session_and_run` (`crates/hya-e2e/tests/fixtures/mini-agents/native/src/lib.rs:116`). | Mechanical, HT-16.4 host fixture paired with HT-17.1 example |
| `crates/hya-backend/tests/fixtures/cli-driver-example` | 2 (`crates/hya-backend/tests/fixtures/cli-driver-example/bundle.yaml:9`) | `NativeDriver` and `NativeBundleApiHandler`, no host calls (`crates/hya-backend/tests/fixtures/cli-driver-example/native/src/lib.rs:131`). | Mechanical, HT-16.4 host fixture paired with HT-17.1 example |

## HostRuntime interface and usage

`NativePluginContext` carries bundle identity, optional host release version and
`Arc<dyn HostRuntime>` (`crates/hya-runtime-abi/src/abi.rs:94`). The seven
getters at `crates/hya-runtime-abi/src/host.rs:1114` return borrowed interface
objects. The seven interfaces expose **63 methods** (14 session, 12 storage,
11 turn, 6 model, 3 events, 11 catalog, 6 extension). Adding the seven getters
and the reverse callback `TurnAdmission::admit` gives **71**. Multi-agent
passes `WakeAdmission` to `run_turn_with_admission`, and the host calls it
under the turn lease (`bundles/builtin/multi-agent/native/core/src/supervisor/episode.rs:47`,
`bundles/builtin/multi-agent/native/core/src/supervisor/episode.rs:764`,
`crates/hya-app/src/host_runtime.rs:321`).

**50 methods have production callers and 13 have none** in the 31 bundles.
The fixture copies add no unique methods. Each production cell gives one
call site per consuming package, except `append_events`, where both writes
are shown. Empty production cells indicate zero official bundle callers.
The test column identifies four of those 13 methods referenced by multi-agent
tests, including forwarding methods in fake hosts.


| Interface | Method (`host.rs` line) | Production caller evidence | Test-only references for unused methods |
| --- | --- | --- | --- |
| HostSessionStore | `session_exists` (99) | `multi-agent/core/src/service.rs:87` | — |
| HostSessionStore | `read_events` (102) | `workflow/core/src/service.rs:829` | — |
| HostSessionStore | `append_events` (110) | `session-title/src/service.rs:402`, `session-title/src/service.rs:426` | — |
| HostSessionStore | `append_extension_event` (118) | `agent-channels/core/src/service.rs:624`, `workflow/core/src/dag.rs:1033` | — |
| HostSessionStore | `read_projection` (128) | `agent-channels/core/src/contract_hook.rs:112`, `goal/src/driver.rs:207`, `loop/src/driver.rs:92`, `multi-agent/core/src/handoff.rs:256`, `session-title/src/service.rs:313`, `workflow/core/src/service.rs:365`, `mini-agents/src/lib.rs:78` | — |
| HostSessionStore | `read_extension_state` (131) | `multi-agent/core/src/store.rs:61`, `workflow/core/src/service.rs:447` | — |
| HostSessionStore | `session_metadata` (138) | `agent-channels/core/src/service.rs:109`, `coding-extras/core/src/hooks.rs:75`, `loop/src/driver.rs:364`, `multi-agent/core/src/api.rs:303`, `workspace-files/src/references/mod.rs:71` | — |
| HostSessionStore | `list_sessions` (144) | — | `multi-agent/core/src/channel_gap_tests.rs:249`, `multi-agent/core/src/supervisor_gap_tests.rs:456` |
| HostSessionStore | `runtime_owner_id` (150) | `multi-agent/core/src/supervisor/mod.rs:265`, `workflow/core/src/service.rs:609` | — |
| HostSessionStore | `find_sessions_with_extension` (156) | `workflow/core/src/service.rs:857` | — |
| HostSessionStore | `stage_extension_event` (171) | `agent-channels/core/src/hook.rs:89`, `multi-agent/core/src/hooks.rs:355` | — |
| HostSessionStore | `append_batch` (195) | `agent-channels/core/src/send.rs:219`, `multi-agent/core/src/store.rs:77` | — |
| HostSessionStore | `project_changes` (204) | `coding-extras/core/src/project_activity.rs:114` | — |
| HostSessionStore | `allowed_workspace_roots` (222) | `coding-extras/core/src/lsp_api.rs:106`, `workspace-files/src/lib.rs:78` | — |
| HostBundleStorage | `get_transient_state` (284) | `agent-channels/core/src/team_contract.rs:31`, `multi-agent/core/src/supervisor/inbox.rs:32` | — |
| HostBundleStorage | `set_transient_state` (296) | `agent-channels/core/src/team_contract.rs:50`, `multi-agent/core/src/supervisor/mod.rs:741` | — |
| HostBundleStorage | `subscribe_transient_state` (309) | `multi-agent/core/src/supervisor/team.rs:359` | — |
| HostBundleStorage | `get_state` (321) | `multi-agent/core/src/claims.rs:279` | — |
| HostBundleStorage | `put_state` (329) | `multi-agent/core/src/claims.rs:261` | — |
| HostBundleStorage | `delete_state` (339) | — | — |
| HostBundleStorage | `list_state` (342) | — | — |
| HostBundleStorage | `acquire_claim` (350) | `multi-agent/core/src/claims.rs:134` | — |
| HostBundleStorage | `renew_claim` (356) | `multi-agent/core/src/claims.rs:160` | — |
| HostBundleStorage | `release_claim` (363) | `multi-agent/core/src/claims.rs:148` | — |
| HostBundleStorage | `read_claim` (366) | `agent-channels/core/src/send.rs:480`, `multi-agent/core/src/claims.rs:185` | — |
| HostBundleStorage | `list_claims` (373) | `multi-agent/core/src/claims.rs:203` | — |
| HostTurnRunner | `spawn_session` (584) | — | `multi-agent/core/src/sidecar_tests.rs:42` |
| HostTurnRunner | `list_child_sessions` (587) | — | — |
| HostTurnRunner | `run_turn` (592) | `goal/src/driver.rs:185` | — |
| HostTurnRunner | `run_turn_with_admission` (605) | `multi-agent/core/src/supervisor/episode.rs:764` | — |
| HostTurnRunner | `stop_fenced_sidecar` (638) | `multi-agent/core/src/supervisor/ending.rs:167` | — |
| HostTurnRunner | `spawn_session_and_run` (643) | `loop/src/driver.rs:73`, `mini-agents/src/lib.rs:94` | — |
| HostTurnRunner | `steer_turn` (650) | — | `multi-agent/core/src/sidecar_tests.rs:75` |
| HostTurnRunner | `cancel_turn` (653) | `multi-agent/core/src/supervisor/team.rs:274` | — |
| HostTurnRunner | `turn_status` (660) | `agent-channels/core/src/contract_hook.rs:90`, `coding-extras/core/src/project_activity.rs:143`, `multi-agent/core/src/supervisor/mod.rs:475` | — |
| HostTurnRunner | `user_text` (665) | `multi-agent/core/src/supervisor/episode.rs:721` | — |
| HostTurnRunner | `drain_cause` (672) | `multi-agent/core/src/service.rs:254` | — |
| HostModelCaller | `complete` (790) | `goal/src/evaluator.rs:159`, `loop/src/evaluators.rs:152`, `multi-agent/core/src/handoff.rs:303` | — |
| HostModelCaller | `stream` (797) | `session-title/src/service.rs:360` | — |
| HostModelCaller | `compact_window` (804) | `compaction/src/ladder.rs:31` | — |
| HostModelCaller | `model_window` (811) | — | — |
| HostModelCaller | `resolve_model_route` (815) | `workflow/core/src/dag.rs:612` | — |
| HostModelCaller | `model_catalog` (826) | `multi-agent/core/src/spawn_policy.rs:192` | — |
| HostEventBus | `publish` (841) | — | `multi-agent/core/src/channel_gap_tests.rs:426` |
| HostEventBus | `subscribe` (844) | `multi-agent/core/src/supervisor/mod.rs:268` | — |
| HostEventBus | `publish_extension` (847) | `loop/src/driver.rs:451` | — |
| HostCatalogReader | `list_agents` (905) | — | — |
| HostCatalogReader | `get_agent` (908) | `multi-agent/core/src/spawn_policy.rs:187` | — |
| HostCatalogReader | `list_skills` (915) | — | — |
| HostCatalogReader | `list_bundles` (921) | — | — |
| HostCatalogReader | `get_bundle` (924) | `goal/src/driver.rs:239`, `loop/src/driver.rs:184` | — |
| HostCatalogReader | `bundle_config` (927) | `coding-extras/core/src/service.rs:163`, `compaction/src/lib.rs:58`, `goal/src/driver.rs:253`, `loop/src/driver.rs:265`, `multi-agent/core/src/service.rs:225`, `network/src/config.rs:273`, `workspace-files/src/references/mod.rs:44` | — |
| HostCatalogReader | `global_config` (930) | `workspace-files/src/references/mod.rs:37` | — |
| HostCatalogReader | `resolve_scope_catalog` (933) | `agent-channels/core/src/team_contract.rs:96`, `workflow/core/src/service.rs:225` | — |
| HostCatalogReader | `agent_call_options` (947) | `multi-agent/core/src/spawn_policy.rs:182`, `session-title/src/service.rs:335` | — |
| HostCatalogReader | `authorize_agent_run` (958) | `multi-agent/core/src/api.rs:317`, `workflow/core/src/dag.rs:565`, `mini-agents/src/lib.rs:88` | — |
| HostCatalogReader | `authorize_permission` (975) | `coding-extras/core/src/lsp_api.rs:142` | — |
| HostExtensionRegistry | `list_extensions` (1057) | — | — |
| HostExtensionRegistry | `has_bundle` (1063) | `multi-agent/core/src/service.rs:230` | — |
| HostExtensionRegistry | `invoke_bundle_api` (1066) | `agent-channels/core/src/team_contract.rs:143`, `multi-agent/core/src/supervisor/mail.rs:39`, `workflow/core/src/dag.rs:1201` | — |
| HostExtensionRegistry | `invoke_tool` (1072) | — | — |
| HostExtensionRegistry | `has_hook` (1082) | `goal/src/driver.rs:325` | — |
| HostExtensionRegistry | `invoke_hook` (1093) | `goal/src/evaluator.rs:221`, `loop/src/evaluators.rs:341`, `multi-agent/core/src/supervisor/register.rs:294` | — |

### Projection reads and call frequency

The seven `read_projection` callers use different slices of the same
`Arc<Projection>`. Four consume `session.messages`: multi-agent and
session-title directly, goal and loop via `iteration-driver::render_transcript`
(`bundles/shared/iteration-driver/src/lib.rs:223`).


| Caller | Fields and representative source |
| --- | --- |
| agent-channels | Root team extension and matching `last_seq` for optimistic append (`bundles/builtin/agent-channels/native/core/src/send.rs:179`). |
| multi-agent | Team state, lineage and caller agent, transcript/tail and handoff/model state (`bundles/builtin/multi-agent/native/core/src/handoff.rs:278`, `bundles/builtin/multi-agent/native/core/src/store.rs:598`, `bundles/builtin/multi-agent/native/core/src/store.rs:1001`). |
| workflow | Session ID, workdir, agent and workflow extension state (`bundles/builtin/workflow/native/core/src/service.rs:365`, `bundles/builtin/workflow/native/core/src/service.rs:392`). |
| session-title | ID, parent, title and user text, then rereads title before appending (`bundles/builtin/session-title/native/src/service.rs:313`, `bundles/builtin/session-title/native/src/service.rs:327`, `bundles/builtin/session-title/native/src/service.rs:417`). |
| goal | Transcript after a driver iteration (`bundles/builtin/goal/native/src/driver.rs:207`). |
| loop | Child transcript after a driver iteration (`bundles/builtin/loop/native/src/driver.rs:92`). |
| mini-agents | Bound caller agent for spawn authorization (`bundles/examples/mini-agents/native/src/lib.rs:78`). |

Frequency follows the caller: goal and loop read once per transcript collection,
title streams per qualifying title job, and mail send may read and retry on a
sequence conflict. Compaction consumes an existing projection through
`RewriteCtx` and re-renders after append. Its `compact_window` uses
`RewriteCtx.models` when supplied and the host model caller otherwise.
These are source-level frequencies. Throughput and payload distributions
require runtime measurements. Sources include
`bundles/builtin/agent-channels/native/core/src/send.rs:179`,
`bundles/builtin/compaction/native/src/ladder.rs:27`, and
`bundles/builtin/compaction/native/src/ladder.rs:150`.

## NativeHook interface and usage

`crates/hya-runtime-abi/src/extensions.rs:607` defines **28 trait methods**.
Ten production hook implementations override **19 distinct methods**, including
the required `id` and `hook_points` metadata methods. That leaves **17
implemented non-metadata methods** and **9 methods with zero official overrides**.
CHR-150's 11-name list includes `session_idle` and `session_error`, which
have no `NativeHook` method declarations at this pin. The separate
`HookPoint` enum has **22 variants** (`crates/hya-runtime-abi/src/extensions.rs:103`).


| Method (`extensions.rs` line) | Production implementation sites |
| --- | --- |
| `id` (609) | `agent-channels/core/src/contract_hook.rs:64`, `agent-channels/core/src/hook.rs:41`, `coding-extras/core/src/hooks.rs:97`, `coding-extras/core/src/hooks.rs:233`, `direct-shell/src/lib.rs:33`, `multi-agent/core/src/hooks.rs:166`, `network/src/service.rs:90`, `plan/src/visibility_hook.rs:21`, `session-title/src/lib.rs:30`, `workspace-files/src/references/mod.rs:82` |
| `hook_points` (612) | `agent-channels/core/src/contract_hook.rs:68`, `agent-channels/core/src/hook.rs:45`, `coding-extras/core/src/hooks.rs:101`, `coding-extras/core/src/hooks.rs:237`, `direct-shell/src/lib.rs:37`, `multi-agent/core/src/hooks.rs:170`, `network/src/service.rs:94`, `plan/src/visibility_hook.rs:25`, `session-title/src/lib.rs:34`, `workspace-files/src/references/mod.rs:86` |
| `tool_execute_before` (615) | — |
| `tool_execute_after` (623) | `agent-channels/core/src/hook.rs:49`, `coding-extras/core/src/hooks.rs:105`, `multi-agent/core/src/hooks.rs:336` |
| `tool_visibility` (633) | `coding-extras/core/src/hooks.rs:241`, `multi-agent/core/src/hooks.rs:298`, `network/src/service.rs:98`, `plan/src/visibility_hook.rs:29` |
| `compaction_before` (641) | — |
| `compaction_after` (649) | — |
| `session_start` (654) | — |
| `session_end` (659) | `agent-channels/core/src/contract_hook.rs:83`, `multi-agent/core/src/hooks.rs:331`, `session-title/src/lib.rs:85` |
| `command_execute_before` (665) | `direct-shell/src/lib.rs:41` |
| `message_user_before` (673) | `multi-agent/core/src/hooks.rs:216` |
| `turn_admit` (681) | `agent-channels/core/src/contract_hook.rs:72`, `multi-agent/core/src/hooks.rs:187` |
| `text_complete` (689) | — |
| `chat_params` (694) | `workspace-files/src/references/mod.rs:90` |
| `model_fallback` (699) | — |
| `permission_ask` (707) | `workspace-files/src/references/mod.rs:115` |
| `permission_approve` (717) | — |
| `declared_points` (725) | `multi-agent/core/src/hooks.rs:174` |
| `invoke_declared` (733) | `multi-agent/core/src/hooks.rs:178` |
| `is_healthy` (740) | — |
| `permission_identity` (746) | — |
| `on_event` (753) | `multi-agent/core/src/hooks.rs:369`, `session-title/src/lib.rs:43` |
| `model_stream_permit` (759) | `multi-agent/core/src/hooks.rs:317` |
| `turn_stop` (769) | `multi-agent/core/src/hooks.rs:212` |
| `session_close` (775) | `multi-agent/core/src/hooks.rs:227` |
| `headless_run` (780) | `agent-channels/core/src/contract_hook.rs:99`, `multi-agent/core/src/hooks.rs:249`, `session-title/src/lib.rs:75` |
| `session_restore` (788) | `multi-agent/core/src/hooks.rs:287`, `session-title/src/lib.rs:67` |
| `runtime_restored` (796) | `multi-agent/core/src/hooks.rs:294` |

## Cross-bundle state and process dependencies

### Tool planes and peer APIs

`ExtensionPlaneId` is a closed three-variant enum. `ExtensionPlanes` is the
typed container keyed by it. The engine supplies `ParentSession` lineage and
the `AgentRoster` through the tool gate. No production bundle reads
`ParentSession` through this container at the pin. Multi-agent reads
`AgentRoster` in task dispatch and agent listing. Hashline invokes `PostWrite`
from edit/write while holding the file lock, and coding-extras registers the
formatter that supplies this plane. Hashline's custom URI handler and
normalizer implementations are test fixtures. Its production tools consume
host URI handling and post-write capabilities.
(`crates/hya-tool/src/tool.rs:68`, `crates/hya-tool/src/tool.rs:157`,
`crates/hya-engine/src/engine/turn/tool_gate.rs:194`,
`bundles/builtin/multi-agent/native/core/src/spawn.rs:427`,
`bundles/builtin/multi-agent/native/core/src/tools.rs:35`,
`bundles/builtin/hashline/native/src/edit.rs:284`,
`bundles/builtin/hashline/native/src/write.rs:170`,
`bundles/builtin/hashline/native/src/lib.rs:139`,
`bundles/builtin/hashline/native/src/lib.rs:338`,
`bundles/builtin/coding-extras/native/core/src/lib.rs:101`.)

Multi-agent calls agent-channels `/send` and `/send/prepare`. The latter returns
prepared events and expected sequences for inclusion in multi-agent's
`append_batch`. Agent-channels calls back to multi-agent for member revival.
Workflow uses multi-agent's member and root-activity APIs. Goal/loop evaluation
and multi-agent spawn interception use namespaced `invoke_hook`.
(`bundles/builtin/multi-agent/native/core/src/supervisor/mail.rs:39`,
`bundles/builtin/multi-agent/native/core/src/supervisor/mail.rs:127`,
`bundles/builtin/multi-agent/native/core/src/store.rs:454`,
`bundles/builtin/agent-channels/native/core/src/team_contract.rs:143`,
`bundles/builtin/workflow/native/core/src/dag.rs:1201`,
`bundles/builtin/multi-agent/native/core/src/supervisor/register.rs:294`.)

`ScopedHostRuntime` restricts writes by namespace. On successful peer API
replies it records counted matches for serialized foreign events in the
response body, then consumes matching grants for `append_batch`.
`PreparedEventCapability` is the planned v3 token for this authority.
The shared `SESSION_FENCE_CLAIMS` namespace is `hya/session-fence`. Claim
mutations check the holder and verify stored ownership for renew/release.
Preserve the scope, fencing and expected sequence throughout a prepared
cross-bundle commit.
(`crates/hya-runtime-abi/src/scoped.rs:48`,
`crates/hya-runtime-abi/src/scoped.rs:65`,
`crates/hya-runtime-abi/src/scoped.rs:122`,
`crates/hya-runtime-abi/src/scoped.rs:151`,
`crates/hya-runtime-abi/src/scoped.rs:304`,
`crates/hya-runtime-abi/src/scoped.rs:542`,
`crates/hya-proto/src/ids.rs:305`.)

### Reducers and provider registrations

| Production reducer | Registered behavior |
| --- | --- |
| Multi-agent `TeamReducer` | Folds team state and observes agent-channels events. `bundles/builtin/multi-agent/native/core/src/fold.rs:37` |
| Agent-channels `ChannelsTeamReducer` | Folds mailbox/channel state and observes multi-agent events. `bundles/builtin/agent-channels/native/core/src/team_reducer.rs:294` |
| Workflow `WorkflowProjectionReducer` | Folds workflow run state into `WorkflowProjection`. `bundles/builtin/workflow/native/core/src/reducer.rs:169` |
| Compaction `CompactionProjectionReducer` | Folds compaction state and emits tool-output overrides. `bundles/builtin/compaction/native/src/reducer.rs:48`, `bundles/builtin/compaction/native/src/reducer.rs:95` |

There are **four** production reducers. The Workflow and compaction names
above are the implemented Rust types. Multi-agent also has two test bridges
implementing the separate `hya_proto::ProjectionReducer`, which explains the
extra matches in the research inventory
(`bundles/builtin/multi-agent/native/core/src/testkit.rs:52`,
`bundles/builtin/multi-agent/native/core/src/tests.rs:112`).
The v2 host supplies mutable JSON to each reducer and can apply tool-output
overrides after a successful owner fold
(`crates/hya-runtime-abi/src/extensions.rs:898`,
`crates/hya-engine/src/engine.rs:775`). Later reads must see the reducer
state and log sequence from the same revision.

The four provider bundles register **five** protocols. Anthropic and Google
supply their own decoders. OpenAI registers Responses and Codex, with shared
Responses decoding and compact wire behavior also used by Grok. Codex and Grok
each register a `ProviderAuthFlow`. Their host-facing contracts include
request encoding and decoding, model discovery, transport headers, compact
round trips, and OAuth login/refresh through host HTTP. Provider registration
is distinct from calling the HostRuntime model interface.
(`crates/hya-provider/src/lib.rs:604`, `crates/hya-provider/src/lib.rs:627`,
`crates/hya-provider/src/lib.rs:794`, `crates/hya-provider/src/oauth.rs:245`,
`bundles/builtin/provider-openai/native/src/lib.rs:31`,
`bundles/builtin/provider-openai/native/core/src/responses.rs:24`,
`bundles/builtin/provider-grok/native/src/protocol.rs:131`,
`bundles/builtin/provider-grok/native/Cargo.toml:18`.)

### Type inventory and test hosts

The source-index count is **215 type/trait entries and 36 supplemental nested
shapes**, using the definition-and-reference inventory in the HT-12.3
research, checked against the pinned host declarations and bundle references.
Count a re-export once by defining symbol, distinguish the two
`ProjectionReducer` traits, count field-only seams such as
`Projection.session`, and keep nested-only payload shapes in the supplemental
index. The 215 includes test and linked helper types. It is a source-level
sizing count with macro-expanded and implicit compiler-resolved uses outside
its scope. For example, `Projection` contains `SessionProjection`, which
contains `MessageProjection`; prepared bundle metadata also contains
`PreparedRuntime`. These Rust layouts cannot be copied into the v3 wire
contract. The research's earlier 264-type figure used a different or
unrecoverable enumeration.
(`crates/hya-proto/src/projection/mod.rs:66`,
`crates/hya-proto/src/projection/session.rs:20`,
`crates/hya-proto/src/projection/session.rs:113`,
`crates/hya-proto/src/bundle/model.rs:336`.)

The bundle tests have **110 host trait implementation blocks**: 13 full fakes
with eight blocks each (seven sub-interfaces and the root `HostRuntime`),
plus three multi-agent decorators with two blocks each. That is **16 fake or
decorator types**, including **16 explicit `impl HostRuntime` blocks**.
Two decorators implement the root trait and session store. `LossHost`
implements the root trait and turn runner. The full fakes are distributed
across agent-channels (1), coding-extras (3), compaction (1), goal (1), loop
(1), multi-agent (2), network (1), session-title (1), workflow (1), and
workspace-files (1). The two native host fixtures add no fake hosts.
Multi-agent also has **9,342 source lines** under `native/tests/it/`
(recursive `.rs` files at the pin). In-memory fakes exercise scripted model
results, claims, transient state and callback ordering. Real engine scenarios
cover seams such as fenced sidecar readiness.
(`bundles/builtin/multi-agent/native/core/src/testkit.rs:951`,
`bundles/builtin/multi-agent/native/core/src/channel_gap_tests.rs:274`,
`bundles/builtin/multi-agent/native/core/src/sidecar_tests.rs:99`,
`bundles/builtin/multi-agent/native/core/src/supervisor_gap_tests.rs:469`,
`bundles/builtin/multi-agent/native/tests/it/resident_lifecycle.rs:1070`.)

### Tokio, deadlines and busy state

- Two production bundles explicitly capture the current Tokio handle.
  Session-title starts title jobs through the handle captured in service
  start. Workflow uses the captured handle to release root activity from
  `Drop`, including cancellation. The workflow call is on the production
  DAG path. The ABI bridge normally enters the bundle's Tokio runtime and
  can fall back to the host handle. Calling both captures unconditionally
  host-executor handles would overstate what v2 does.
  (`bundles/builtin/session-title/native/src/service.rs:228`,
  `bundles/builtin/workflow/native/core/src/dag.rs:161`,
  `bundles/builtin/workflow/native/core/src/dag.rs:1284`,
  `bundles/builtin/workflow/native/core/src/dag.rs:1313`,
  `crates/hya-runtime-abi/src/abi.rs:367`.)
- Multi-agent reads `deadline::current()` at two non-tool-context sites,
  for headless wrap-up reporting and the supervisor wait budget. Direct-shell
  returns `ExecuteUserTool`. The host runs `bash`, whose process group
  registers the background job with the shared deadline registry. The host
  drains jobs on CLI exit.
  (`bundles/builtin/multi-agent/native/core/src/hooks.rs:276`,
  `bundles/builtin/multi-agent/native/core/src/supervisor/waiting.rs:187`,
  `bundles/builtin/direct-shell/native/src/lib.rs:56`,
  `crates/hya-engine/src/engine/shell.rs:73`,
  `crates/hya-core/src/kernel/tools/bash.rs:184`,
  `crates/hya-core/src/kernel/tools/process_group.rs:83`,
  `crates/hya-tool/src/deadline.rs:227`,
  `crates/hya-backend/src/main.rs:366`.)
- Session-title and workflow are the **two** production implementations of
  synchronous `NativeService::is_session_busy`. Both also implement
  session cancellation and waiting for idle.
  (`crates/hya-runtime-abi/src/extensions.rs:79`,
  `bundles/builtin/session-title/native/src/service.rs:269`,
  `bundles/builtin/workflow/native/core/src/service.rs:932`.)

## ABI v3 replacements for HT-12.1

The following are planned replacements for the v2 interface mechanisms above.
The milestone column ties each replacement to the HT-12.1 ADR and its
implementation work.

| ABI v2 mechanism | Planned replacement | Milestone |
| --- | --- | --- |
| Four exported symbols, lockstep Rust registration context, registration vectors, and layout digest (`crates/hya-runtime-abi/src/abi.rs:41`, `crates/hya-runtime-abi/src/abi.rs:139`, `crates/hya-runtime-abi/src/abi.rs:290`) | One C entry, sized versioned function tables, explicit interface/method revisions and opaque registration handles. Keep the v2 digest and `ABI_SOURCES` frozen here under R1. The separately authorized HT-7 ABI 2.1.0 change precedes coexistence. | HT-12.1, HT-13, HT-18 |
| Rust trait objects, borrowed paths/strings/JSON, futures, wakers, errors, Rust unwinding, and allocator ownership | Control RPC with protobuf/protojson DTOs and byte attachments. Use explicit handles and stable registration identity, terminal-once completions, owned executors, host-managed slabs for retained payloads, and panic-to-status conversion. Quiesce calls and services before retiring handles, and keep module code mapped. | HT-12.1, HT-13, HT-14.1 |
| `HostRuntime` getters and live `Arc<Projection>`/catalog objects | Typed scoped control services for the 50 used methods. Read log and projection views with sequence ranges, cursors, field masks and bounded attachments. Preserve fresh read-after-write semantics and ordered workspace roots. | HT-14.2 |
| `ToolCtx`, live permission/interaction/skill/artifact/schema/nested tool planes, and typed `ExtensionPlanes` | Per-call context token plus metadata, explicit capabilities and cancellation. Carry parent and roster data, and invoke PostWrite through a reservation-scoped capability. Use batched tool effects/submission, runtime reservation narrowing and lossless completion records. Preserve user interactions, result policy, notices and ends-turn behavior. | HT-14.3, HT-15.2, HT-15.5 |
| Per-item event observers, Tokio receivers and watch/broadcast state | Filter and batch over bounded `hya_v3_conduit_*` under R2. Select lossless ordered, conflatable or droppable delivery per stream, with cursor and lag/resync semantics. Preserve durable events separately from transient/latest-value updates. | HT-15.1, HT-15.3, HT-15.4 |
| Ordered hooks, dynamic hook points, permission identity and health | Register interests and matchers. Use batched observers where timing permits and typed intercept/lifecycle barriers for mutation, authorization, admission and session close. Preserve hook ordering, namespaced invocation and `ExecuteUserTool` for shell. Expose health via service and permission identity via metadata. | HT-14.3, HT-15.3 |
| `NativeStreamPermit` Rust RAII guard and `model_stream_permit` | D4/R4 replaces the callback with the host-native configurable depth-tiered stream governor. Preserve depth-zero reservation versus subagent pool isolation and release on retry, finish or cancellation. Multi-agent configures limits over the control plane, with zero hot-path FFI calls per stream. v2 uses 28 reserved and up to 100 general slots (`bundles/builtin/multi-agent/native/core/src/governor.rs:15`, `bundles/builtin/multi-agent/native/core/src/hooks.rs:317`). | HT-1.5, HT-15.3, HT-17.4 |
| `TurnAdmission` callback under a turn lease | Bundle-exported admission service handle invoked under the lease after fenced readiness. Preserve callback outcome, allowed re-entry into scoped storage, cancellation and sidecar loss. | HT-14.2 |
| `StagedEventsGuard` and post-commit `FnOnce` (`crates/hya-engine/src/engine.rs:669`, `crates/hya-runtime-abi/src/host.rs:171`) | Per-call staging token for the ordered result transaction and explicit post-commit receipt. Failed, abandoned or superseded results must leave uncommitted mailbox effects unapplied. | HT-6.6, HT-14.2, HT-15.2, HT-15.3 |
| `ScopedHostRuntime` foreign-event grants and Rust fence/lease objects | Host-minted single-use `PreparedEventCapability` on `append_batch`, coupled to scoped invocation and expected sequences. Carry claim holder, actor, epoch and expiry as data and preserve host checks. | HT-14.2 |
| Native service, driver, BundleApi and URI trait objects | Export control service handles with host adapters and call-scoped authority. Preserve HTTP/gRPC/CLI parity, read-only CLI dispatch, byte payloads, status codes, route scoping, and explicit cancel/drain. For `is_session_busy`, push busy leases or edges into the host's busy tracker. | HT-11.2, HT-14.3 |
| Shared Tokio handle/TLS entry and destructor-launched tasks | Private SDK and host executors, explicit operation lifetimes and cancellation. Port Workflow root-activity cleanup to tracked teardown and title jobs to bundle-owned tasks with a drain contract. | HT-13.3, HT-14.3, HT-17.2 |
| Shared `ProcessDeadline` and `BackgroundJobs` via `hya_native_share_deadline_v2` (`crates/hya-runtime-abi/src/abi.rs:405`) | Pass `deadline_mono_ns` and `budget_ns` in the call header. Query host stage watermarks and keep background job admission/cancellation and CLI exit draining host-owned. | HT-12.1, HT-13.3, HT-17.4 |
| In-place JSON folds and synchronous tool-output overrides | Batch apply with bundle-owned immutable/CoW `StateHandle` generations reporting `resident_bytes`. Apply owner and observers at a consistent watermark and retain historical replay isolation and tool-output visibility before the next request. | HT-15.4 |
| `Protocol`, `Decoder`, `CompactWire`, and `ProviderAuthFlow` Rust objects | Segmented encode with explicit invalidation, per-read framed SSE decode and EOF flush, authenticated OAuth state machines with host HTTP, and explicit compact request/reply semantics. Preserve cache breakpoints, reasoning, headers, image omissions and compaction markers. | HT-15.5, HT-17.3 |
| `Rewriter`, `RewriteCtx`, and in-lock normalizer calls | Explicit transcript, model, event-log and hook capabilities with a reread after durable rewrite mutations. Keep the file reservation through normalization, readback, interception and stamping. | HT-15.5, HT-17.1, HT-17.2 |
| Fake Rust host traits and engine-linked bundle tests | SDK contract test host for scripted calls, clocks, leases and replay, plus compiled C and real-host tests for ordering, cancellation and state parity at the actual boundary. | HT-13.4, HT-16.1, HT-16.4, HT-17 |
| Lockstep SDK selection and Registry v1 | R3 adds `/.well-known/hya-registry-v2.json` and `/v2/**` with additive schemas and major-keyed artifacts. Deprecate Registry v1 while preserving its byte-compatible v2 ABI artifacts during overlap. Publish the v3 default profile after HT-17.4. Registry paths are independent of the public Hya API and native ABI major. | HT-16.3, HT-17.3, HT-18 |
