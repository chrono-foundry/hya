# ADR-0040: The context kernel is the only core

Date: 2026-11-28
Status: Accepted

## Context

[ADR-0039](0039-hya-bare-and-v2-modular-architecture.md) split hya into
`hya-bare` and fourteen first-party bundles under `bundles/builtin/`. The split
was done at the packaging level: each domain got a bundle directory, a native
library, and a manifest. Most of the business logic did not move with it. On
`8a7d52dc` about 14.6k production lines of bundle domain code still live under
`crates/` (resident teams, mailboxes, Workflow compilation, goal and loop entry
points, LSP and formatter planes), and `hya --bare` still starts the
multi-agent supervisor and the mailbox service. The Native ABI host contract
speaks the multi-agent and channel domains, so a third-party bundle cannot
offer an alternative to a first-party one.

hya is meant to be a harness where a user can inject logic at any point. That
only holds if the first-party bundles use the same injection points as
everyone else, and if the core has no second code path for them.

## Decision

1. **The core is the context-maintenance kernel.** It owns the event log, the
   deterministic Projection, the context View $(m, g, w)$, the three
   primitives (model append, tool append, rewrite), the turn loop, provider
   routing, the tool registry and permission plane, and the standard kernel
   tools.
2. **Everything else is a bundle.** The core exposes generic injection
   points: tools, rewriters, hooks, services, BundleApi, projection reducers,
   URI schemes, drivers, provider kinds, CLI commands, and TUI contributions.
   It never names a bundle or a bundle concept.
3. **First-party bundles get no privileges.** They load through the public
   Native ABI v2 and `@hya/tui-sdk` v2 only, like a third-party bundle.
4. **One turn path, one interface.** Every turn runs through
   `kernel::Harness`, and each harness callback dispatches to one ordered hook
   chain. A turn whose chains are all empty is the bare kernel. There is no
   separate bare or full turn path.
5. **Bare to full is composition, not a switch.** The runtime's only input is
   the set of enabled bundles. Any subset is a valid configuration: bare,
   bare+A, bare+A+B, and so on. Full is shorthand for "enable every builtin
   bundle". A bundle that needs another declares it as a prerequisite, and
   the loader rejects a set that misses one.
6. **Bare is already fully extensible.** MCP, Code Mode, the plugin host, and
   skills stay in bare. The five standard tools (`read`, `write`, `edit`,
   `bash`, `grep`) stay in core, together with `todo`, `rewrite`, and `skill`.
7. **Every injection point has a consumer.** An injection point exists
   because a bundle uses it today. The core does not add a point, or a second
   implementation of one, speculatively.
8. **Rings.** The core is three rings, each depending only on the rings
   inside it:
   - **R0, context kernel:** event log, Projection, View, primitives, turn
     loop, providers, tool registry, permission plane, standard tools.
   - **R1, injection host:** the engine's extension host, hook chains,
     runtime registry, Native ABI, and the bundle loader.
   - **R2, serving surface:** the `/v2` server, the CLI, and the daemon.

   The TUI, the WebUI, and the SDK are clients of `/v2`, not core. Bundle
   authoring and installation tooling is not core either. Size reports count
   the standard tools and the clients on their own rows.

### Boundary guard

`cargo test -p xtask` runs a boundary guard configured by
`crates/xtask/boundary.toml`. It fails when:

- a crate under `crates/` depends on a crate from `bundles/` (any dependency
  table);
- core source names a bundle domain word in an identifier. The denylist is
  `subagent`, `resident`, `episode`, `team`, `mailbox`, `channel`,
  `workflow`, `goal`, `loop_driver`, `lsp`, `formatter`, `task_agent`, and
  `spawn_model`. Words are matched on `snake_case` and `camelCase` boundaries
  in Rust, TypeScript, and protobuf identifiers across core crates plus
  `packages/hya-code-mode` and `packages/hya-tui-sdk/src`; comments, string
  literals, tests, and generated code do not count. A short exemption list
  covers generic vocabulary that shares a word, such as qualified
  `fmt::Formatter` (never bare `Formatter`/`formatter`/`formatters`), async
  `mpsc::channel` queues, and path-scoped `@hya/tui-sdk` v2 text-formatter wire
  symbols;
- a crate or workspace package depends (normal, build, or `[target.*]` Cargo
  dependency, or `packages/*/package.json` workspace dependency) on a crate or
  package of an outer ring, a client, or tooling. The `[rings]` map places
  every existing directory under `crates/` and `packages/` in exactly one group
  (missing mapped directories fail the guard): R0, R1, R2, the `hya`
  executable (which composes R2 with bundle tooling and the client library,
  and on which nothing depends), clients, bundle tooling (including
  `crates/hya-bundle-prepare` and `crates/hya-bundle-tooling`), or repository
  tooling. `cargo run -p xtask -- ring-report` counts production lines per
  ring from the same map using `proc_macro2` token analysis for Rust (skipping
  all `#[cfg(test)]` items and doc comments) and excluding test/E2E trees
  (`e2e/`, `tui-exp/`, `*.spec.ts`), with the five standard tools on their own
  row.

The guard started with an allowlist of the violations on `8a7d52dc`. An entry
that no longer matches a violation also fails the guard, so the allowlist
only shrinks. The core is sealed with ZERO `[allow.*]` entries.

### Workflow resources are validated by their bundle

Core bundle preparation checks only what every bundle shares: the manifest
schema, resource paths, and digests. A Workflow source is an ordinary
`assets:` entry (`workflows/<name>.hya.md`); the core has no `workflow:`
manifest key and never compiles a source. This gives up install-time
validation of Workflow sources; in exchange, the core stops linking a domain
compiler.

The `hya/workflow` bundle validates in two places, because no load
diagnostic point lets one native bundle report errors about another:

- It compiles its own shipped sources when it registers. A broken one fails
  its registration, which is a normal bundle load diagnostic.
- Sources in other bundles (installed, project, examples) reach it as data in
  the scope catalog. It compiles each one when it builds its Workflow catalog
  and checks that the `name` equals the asset id, that the path is
  `workflows/<id>.hya.md`, and that every stage, verifier, and reachable
  `can_spawn` Agent is an Agent of the same bundle. A failure becomes one
  `INVALID:` row in `hya workflow list` and a refusal in `info`, `use`, and
  `run`; the other sources stay usable.

### Channel templates are assets of their bundle

Channel templates follow the Workflow precedent. A template is an ordinary
`assets:` entry at `channels/<id>.yaml`; the core has no `channels:` manifest
key (a manifest that still has one is rejected by name, with a message that
points to the asset path) and no channel types. `hya/agent-channels` owns the
template schema and its validation. It parses its own templates when it
registers, and the templates of the other bundles in a catalog when it
compiles that scope's channel policy.

### One registration shape

CHR-48 asks for one registration shape. It is met by these facts, without
converting every source into `NativeRegistrations`:

- every hook source is a `NativeHook` entry in one `HookChain` per point;
- native bundles, first-party and installed, produce `NativeRegistrations`
  and are installed by one function (`hya-app/src/native_bundles.rs`) after
  one load path in `hya-tool-loader`; no bundle id selects another branch;
- JS bundles enter the same chain as one `PluginHostAdapter` entry of their
  catalog-scoped `RuntimeSource`, with scope as a property of the entry;
- the standard tools are kernel primitives, registered by
  `hya_core::kernel::tools::standard_registry()`.

Converting the JS sources and the kernel tools into `NativeRegistrations`
would add a conversion layer that nothing consumes (decision 7).

### First-party bundles are data in the core

The core knows the first-party bundles only as data in `hya-bundle`:
`FIRST_PARTY_BUNDLES` (the identities of the trusted first-party bundles, in
load order) and `PRESET_BUNDLES` (the immutable trusted presets: no installed
or project bundle can take their id, and the bundle registry cannot remove or
disable them; an installed bundle can replace any other first-party bundle by
taking its id). Full Harness tool-plane eligibility (ADR-0012's provenance
rule) is declared explicitly in the manifest (`tool_plane: full`) and honored
only for trusted first-party bundles (`grants_full_tool_plane`); untrusted
installed or project bundles declaring `tool_plane: full` are ignored or
clamped to the internal public plane. No core code branches on a bundle id:
skill and slash-command catalogs discover bundle-contributed skills and
commands generically across all active bundles rather than reading
`hya/core-skills` or `hya/core-commands` by ID.

### Prepared-only runtime bundle loader

R1 `crates/hya-bundle` holds only the prepared bundle model, manifest/closure
verification, and `.hyabundle` decoding. Bundle authoring preparation
(manifest/frontmatter parsing, descriptor/schema validation, version-ref
resolution, and `package_closure` generation) lives in `crates/hya-bundle-prepare`
under `[rings].bundle_tooling` alongside `crates/hya-bundle-tooling`.
`write_public_package` pre-emits `.hya-prepared.json` inside every `.hyabundle`
archive so runtime decoding verifies the raw closure and digests without
parsing YAML or preparing authoring trees. Source-directory preparation (used
for dev-checkout first-party loading and `.hya/bundles` hot-reload) is injected
via a process-level hook registered by `hya-bundle-tooling`.

A `resource_view.deny` of `harness:tool/<id>` that no Harness tool answers is
satisfied when a known bundle declares `<id>` under `resources.tools`. Known
bundles are every first-party manifest, every installed bundle (enabled or
not), and every bundle in the bound scope's catalog; `hya-app` hands the set
to the engine as data. First-party manifests get no rule of their own.

### Explicit model routes stay in core

A Workflow Stage may name an explicit model route with fallbacks. The turn
loop's route entry that applies it stays in core, renamed without the domain
word (`*_with_route`, `DirectedActivation`): it is provider routing, which
decision 1 places in the kernel, and its ABI (`ResolvedModelRoute`,
`TurnRouteOutcome`) is generic. Moving it into the bundle would need a new
stream-open hook point with that bundle as its only consumer and a second
model-fallback path beside the configured chain.

## Consequences

- A replacement for any first-party bundle can be written against
  `hya-runtime-abi` and `@hya/tui-sdk` alone. `hya-runtime-abi` re-exports
  `hya_proto`, `hya_tool`, and `hya_tool_error` for this.
  `bundles/examples/mini-agents` is the proof: installed, it replaces
  `hya/multi-agent`'s `task` tool and child session under `hya --bare`
  (Track P T2.61).
- Each moved domain disappears from bare: with a bundle disabled, none of its
  services, tools, hooks, URI schemes, or CLI commands exist.
- The Native ABI changes in lockstep while the host contract loses its
  domain methods; `abi_digest_v2` changes with it. It hashes the `hya-tool`
  sources whose types cross the boundary directly
  (`hya_tool::tool::NATIVE_ABI_SOURCES`), no longer through the v1 digest.
- Core crate tests (R0 and R1) load no first-party bundle library; tests of a
  bundle's behaviour live in that bundle's crate or in Track P.
- Users who relied on install-time Workflow validation see Workflow errors
  later: a broken source in another bundle shows as an `INVALID:` row in
  `hya workflow list` (and is refused by `info`, `use`, and `run`), and a
  broken source shipped by `hya/workflow` itself fails that bundle's load.

## Alternatives rejected

1. **Keep first-party bundles privileged.** Hand-wiring first-party services
   in the engine is faster to write, but it keeps their concepts in the core
   and leaves third parties a weaker contract than first parties have.
2. **A bare/full mode switch.** Two modes double the test surface and hide
   configurations between them; composition makes every subset testable.
3. **A convention instead of a guard.** The split from ADR-0039 was a
   convention, and the domain code stayed in the core. A failing check keeps
   the boundary from eroding again.

See [ADR-0033](0033-three-primitive-kernel.md),
[ADR-0034](0034-context-is-m-g-and-w.md),
[ADR-0035](0035-full-mode-follows-the-kernel.md), and
[ADR-0039](0039-hya-bare-and-v2-modular-architecture.md).
