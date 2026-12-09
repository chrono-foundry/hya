# AGENTS.md — hya

Rules a check can enforce live in code: `cargo test -p xtask --all-features`
(crate rings and core/bundle boundary, `repo_rules`, version metadata), workspace
clippy lints, and the docs-site link check. This file holds only what those
checks cannot catch.

## Design invariants

- State is event-sourced: append an `Event` (or `Event::Extension`) and read it
  back through `Projection` replay plus bundle `ProjectionReducer`s. Do not add
  a parallel read model that can drift from replay.
- The TUI (`packages/hya-tui`) is the only frontend. It reads the server
  projection over the `hya.v2` contract and keeps no competing durable state
  built from SSE deltas. Rendering never moves into the backend;
  `packages/hya-tui-web` stays generic and only runs the command it was given.
- Keep execution authority in the host planes; native bundles use the ABI v3
  scoped RPCs.
- A change to a shared contract changes every copy in the same commit: proto
  (`cargo run -p xtask -- gen-api`), the TUI mirrors of Rust logic, and docs.

## Finishing a change

- Run `python3 scripts/check-changed.py`: it runs fmt, tests, and lints of the
  components you touched. If you changed a public API, also test its direct
  dependents (the script prints how to list them). Do not run workspace-wide
  suites locally; CI does.
- A user-visible feature ships with its docs in the same change: what it does,
  how to use it, and its exact interface. Place pages per `docs/README.md`.
- Check TUI output in the browser, not tmux. Against the mock backend, with
  reload on save: `cd packages/hya-tui && bun run dev`
  ([docs](docs/developers/contributing.md#tui-development)). Against the real backend:
  `HYA_BIN=target/debug/hya bun packages/hya-tui-web/src/main.ts --port 7681 -- bun packages/hya-tui/src/main.ts --dir "$PWD"`.
  Put UI tests in `packages/hya-tui/test` (`testRender`); real-PTY specs in
  `packages/hya-tui-web/e2e` only for terminal, daemon, transport, or bundle seams.
- Do not bump versions or edit `CHANGELOG.md` unless the user asks for a
  release; then follow `docs/developers/contributing.md#releasing`.

## Review

Whenever you review work or raise review feedback, back every finding with a
PoC so claims stay grounded in evidence. Omit any point you cannot prove
instead of guessing or fabricating a PoC.

A valid review has two sections:

1. **Summary**: overall verdict and highest-impact risks.
2. **Findings** (`None` if no verified findings): numbered items, each with:
   - **Detailed explanation**: exact location (`path:line` or symbol), full
     root cause, and concrete impact.
   - **PoC**: a minimal defect reproduction (runnable command or snippet,
     executed with observed output quoted when the workspace allows, leaving
     the working tree clean), or a step-by-step input/state trace when
     execution does not apply.
