# Dev Tooling (`xtask`) & Docs Site

Workspace automation lives in `crates/xtask` (dev-only, never shipped in release archives), and the searchable documentation website lives in `docs/site/` (Astro Starlight).

---

## 1. Developer Tasks (`cargo run -p xtask -- ...`)

Run `cargo run -p xtask -- --help` to list all available tasks. A plain `cargo build -p xtask` holds only the release, packaging and check tasks. The code generators and ABI gates (`gen-*`, `check-native`, `check-abi-v3`) need the `codegen` feature and `load-driver`/`perf-gate` the `perf` feature; an xtask built without the feature re-runs the task through `cargo run -p xtask --features <name>` in the same profile. `cargo test -p xtask --all-features` runs every xtask test.

| Command | When to run it & what it does |
| --- | --- |
| `cargo run -p xtask -- gen-api` | **After editing `proto/hya/v2/*.proto`.** Uses vendored `protoc` to regenerate Rust `hya-api` types, `hya-server` gRPC adapters, `docs/protocol/api-reference.md`, `docs/protocol/openapi.json`, and `packages/hya-tui`'s operation catalog + proto copies. Commit all generated files; CI checks for drift. |
| `cargo run -p xtask -- gen-relay` | **After editing `proto/hya/relay/v1/*.proto`.** Regenerates `crates/hya-relay` bindings. |
| `cargo run -p xtask -- gen-schemas [--check]` | **After editing Config v3 schemas in `crates/hya-app`.** Regenerates (or verifies with `--check`) the published JSON schemas under `public/schema/v3/`. |
| `cargo run -p xtask -- gen-plugin` | **After editing plugin hook types in `crates/hya-plugin/src/messages.rs`.** Regenerates TypeScript `wire.gen.ts` guards and syncs shared stdio runtime files across Bun and Claude adapters. |
| `cargo test -p xtask --bin xtask boundary` | **When touching crate dependencies or core identifiers.** Runs the core/bundle and ring boundary guard from `crates/xtask/boundary.toml`: no crate may depend on an outer ring, and core identifiers may not name a denied bundle domain word. There is no allowlist; fix the code instead. |
| `cargo run -p xtask -- matrix-check` | **After editing `crates/hya-e2e` tests or `matrix.toml`.** Verifies 1:1 Track P scenario registration with zero orphan files or numbering holes. |
| `bash .github/scripts/check-retired-native-abi.sh` | Rejects retired entry symbols and lockfile references in active code and CI configuration. |
| `cargo run -p xtask -- package-bundle <src-dir> <out.hyabundle>` | Validates a `schema_version: 2` bundle source directory and writes a deterministic `.hyabundle` archive with `hya bundle pack`, using the `hya` built next to `xtask` or else `cargo run -p hya-backend --bin hya`. |
| `cargo run -p xtask -- package-native-tool-library <bundle-dir> <lib.so\|.dylib> <out.hyabundle>` | Adds a compiled Native ABI v3 dynamic library under `native/` to a copy of the bundle source, names it in `runtime.library` (declaring structured `tools/` descriptors when the manifest has none), and packs the copy like `package-bundle`. |
| `cargo run -p xtask -- generate-profiles ...` | Generates official static registry profile JSON manifests (`default`, `minimal`, `tui`, `providers`). |
| `cargo run -p xtask -- stage-release --bin-dir <dir> --package-root <dir>` | Stages the unified release directory layout (`bin/hya`, `bin/hya-migration`, pinned Bun, adapters, TUI, WebUI, and `@hya/tui-sdk`). Used by `.github/workflows/release.yml`. |
| `cargo run -p xtask -- stage-bun-programs ...` | Stages the Bun runtime programs (`bun-adapter`, `claude-adapter`, `tui`, `tui-web`, `tui-sdk`) for source installs. |

---

## 2. Landing Page (`public/`) & Documentation Website (`docs/site/`)

GitHub Pages serves the static landing page from `public/` at the site root (`/`) and mounts the **[Astro Starlight](https://starlight.astro.build/)** documentation site under `/docs/`. Starlight renders the Markdown files directly from `docs/` with sidebar navigation, dark/light themes, Mermaid diagrams, and Pagefind full-text search—without duplicating Markdown files or requiring frontmatter in `docs/`.

### Preview locally

Requires Node.js `>=22.23.4` (CI uses Node `24`) and `npm`:

```sh
cd docs/site
npm ci
npm run dev -- --port 4321
```

Open `http://localhost:4321`. Edits to `docs/**/*.md` hot-reload in the browser.

### Build & link verification gate

`.github/workflows/ci.yml` (`docs` job, gated by `ci-gate`) runs these checks on every PR and `main` push touching `public/`, `docs/`, or `proto/hya/v2/` (checking `public/` static integrity first via `.github/scripts/check_web.py`, then assembling `public/` at `/` and Starlight under `/docs/` in `docs/site/dist-pages`), and `.github/workflows/docs.yml` builds and deploys `main` to GitHub Pages:

```sh
python3 .github/scripts/check_web.py
cd docs/site
npm test
npm run check
npm run build
node scripts/check-build.mjs
```

### How routing and sidebar validation work

- `docs/site/src/content.config.ts` loads `docs/**/*.md` (excluding `changes/`, `examples/`, and `site/`), taking each page's `# H1` heading as its title.
- `docs/site/src/lib/remark-docs.mjs` rewrites relative `.md` links, `assets/*` images, and `protocol/openapi.json` to clean site routes (honoring `DOCS_BASE`, e.g. `/hya/docs` on GitHub Pages), and turns links to repo source files or `docs/examples/*` into GitHub `blob/main/...` links.
- **`scripts/check-build.mjs` enforces two strict rules:**
  1. Zero broken internal page or asset links across the entire built site.
  2. **Every rendered `.md` page in `docs/` must appear in the sidebar navigation** (`docs/site/astro.config.mjs`)—if you add a new Markdown file under `docs/`, make sure its group or slug is listed in `astro.config.mjs`!
