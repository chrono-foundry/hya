# 0.57.3

## Changes

- **100x+ faster CLI, daemon, and TUI startup.**
  - **Bundle fast paths:** Verified bundle metadata, CLI definitions, and native `.so`/`.dylib` libraries are now cached with tamper-safe digest checks in the bundle store instead of re-reading and re-verifying every `.hyabundle` archive on each invocation. Lightweight commands (`hya --help`, `hya bundle list`) also run on a single-threaded Tokio runtime, dropping startup from ~5 seconds to ~3–4 ms.
  - **Lazy, parallel daemon startup:** Native ABI v3 libraries, hooks, and cached background services load lazily or in parallel post-bind, model catalogs read from a compact filtered startup sidecar, and remote/cloud model discovery is deferred to the background so `hya server start` / `hya server run` never blocks on network I/O.
  - **Overlapped cold TUI launch & single-RPC hydration:** `hya` launches the TUI concurrently with cold daemon startup via an inherited readiness pipe (`HYA_READY_FD`) and private launch status directory, and hydrates initial state in a single `POST /v2/tui-hydrate` RPC (with automatic fallback for older `0.56.x`–`0.57.2` servers).
  - **Faster TUI bundle:** `packages/hya-tui` now builds with bytecode caching, lazy FFI and overlay imports, cached extension-host bundles, and reverse-paginated trailing messages, cutting cold interactive first paint from ~5.4 s to ~35 ms and warm startup in large directories (such as `/tmp`) by 6x–7x.
- **Skill discovery and frontmatter compatibility.**
  - Skill roots now follow immediate symlinked skill directories (bounded to the repository for project roots).
  - Cross-root skill name overrides now silently follow root precedence instead of emitting duplicate-name warnings; same-root collisions still warn.
  - `SKILL.md` frontmatter parsing now accepts YAML lists as well as comma- or space-separated `allowed-tools` strings and ignores unknown fields with loose YAML syntax.
