/**
 * Precompile JSX and bundle JS dependencies (including @opentui/core,
 * @opentui/solid, and client solid-js) with Bun CJS bytecode (`.jsc`) once
 * when packaging, keeping native platform packages and lazy gRPC dependencies
 * external.
 *
 * Startup fast-path transforms applied at build time:
 * 1. Resolve `solid-js` and `solid-js/store` to their client builds directly so
 *    runtime startup needs no `compiledRuntime.ts` Bun.plugin / `readFile` hook.
 * 2. Lazy-bind `bun.dlopen` FFI symbols on first access (avoids JIT-compiling
 *    all ~425 FFI trampolines at import time; raw libopentui.so load is <0.5 ms).
 * 3. Defer top-level `new FFIRenderLib()`, eliminate top-level `await` in
 *    @opentui/core so Bun bytecode compilation (`bytecode: true`) succeeds, and
 *    keep all native/asset paths portable via `__dirname`.
 * 4. Strip unused ASCII art font JSONs and `@opentui/core/testing`.
 */
import solidPlugin from "@opentui/solid/bun-plugin"
import type { BunPlugin } from "bun"
import { mkdir, readdir, readFile, rename, rm } from "node:fs/promises"
import { join } from "node:path"

const root = import.meta.dir
const outdir = join(root, "dist")
const coreDir = join(root, "node_modules/@opentui/core")
const solidClientPath = join(root, "node_modules/solid-js/dist/solid.js")
const solidStoreClientPath = join(root, "node_modules/solid-js/store/dist/store.js")

const eagerDlopenSnippet = `      const library = bun.dlopen(path, normalizeBunDefinitions(symbols));
      const callbacks = new Set;
      let closed = false;
      return {
        symbols: library.symbols,
        createCallback(callback, definition) {
          if (closed) {
            throw new Error(LIBRARY_CLOSED);
          }
          const raw = new bun.JSCallback(callback, normalizeBunDefinition(definition));
          return createManagedCallback(raw, callbacks);
        },
        close() {
          if (closed) {
            return;
          }
          closed = true;
          try {
            library.close();
          } finally {
            for (const callback of [...callbacks]) {
              callback.close();
            }
          }
        }
      };`

const lazyDlopenReplacement = `      const handles = [];
      const callbacks = new Set;
      let closed = false;
      const symbolsObj = {};
      for (const name of Object.keys(symbols)) {
        const definition = symbols[name];
        Object.defineProperty(symbolsObj, name, {
          configurable: true,
          enumerable: true,
          get() {
            if (closed) {
              throw new Error(LIBRARY_CLOSED);
            }
            const handle = bun.dlopen(path, { [name]: normalizeBunDefinition(definition) });
            handles.push(handle);
            const fn = handle.symbols[name];
            Object.defineProperty(symbolsObj, name, {
              value: fn,
              enumerable: true,
              writable: false,
              configurable: true,
            });
            return fn;
          },
        });
      }
      return {
        symbols: symbolsObj,
        createCallback(callback, definition) {
          if (closed) {
            throw new Error(LIBRARY_CLOSED);
          }
          const raw = new bun.JSCallback(callback, normalizeBunDefinition(definition));
          return createManagedCallback(raw, callbacks);
        },
        close() {
          if (closed) {
            return;
          }
          closed = true;
          try {
            for (const handle of handles) {
              handle.close();
            }
            handles.length = 0;
          } finally {
            for (const callback of [...callbacks]) {
              callback.close();
            }
          }
        }
      };`

const syncNativeLibExpr = `(() => { const asset = getNativeAssetDescriptor(getCurrentNodeAssetTarget()); const configured = resolveAssetRootPath(asset.key); if (configured !== undefined) return configured; const nodePath = require("node:path"); const local = nodePath.join(__dirname, "../node_modules", asset.packageName, asset.fileName); if (existsSync3(local)) return local; return nodePath.join(nodePath.dirname(require.resolve(asset.packageName + "/package.json")), asset.fileName); })()`

const sharedExternal = [
  "@grpc/grpc-js",
  "@grpc/proto-loader",
  "@opentui/core-darwin-x64",
  "@opentui/core-darwin-arm64",
  "@opentui/core-linux-x64",
  "@opentui/core-linux-x64-musl",
  "@opentui/core-linux-arm64",
  "@opentui/core-linux-arm64-musl",
  "@opentui/core-win32-x64",
  "@opentui/core-win32-arm64",
  "@opentui/core/parser.worker",
  "web-tree-sitter",
]

let patchedDlopen = false

const fastpathPlugin: BunPlugin = {
  name: "hya-tui-fastpath",
  setup(build) {
    // Resolve Solid to its client modules at build time (no runtime compiledRuntime.ts hook needed).
    build.onResolve({ filter: /^solid-js$/ }, () => ({ path: solidClientPath }))
    build.onResolve({ filter: /^solid-js\/store$/ }, () => ({ path: solidStoreClientPath }))
    // Keep lazy gRPC transport out of the hot startup bundle.
    build.onResolve({ filter: /^\.\.\/grpc_client$/ }, () => ({ path: "./grpc_client.js", external: true }))
    // Production bundle never calls testRender; avoid pulling in @opentui/core/testing.
    build.onResolve({ filter: /^@opentui\/core\/testing$/ }, () => ({ path: "opentui-testing-stub", namespace: "hya-stub" }))
    build.onLoad({ filter: /.*/, namespace: "hya-stub" }, () => ({
      contents: "export function createTestRenderer() { throw new Error('test renderer unavailable in production bundle') }",
      loader: "js",
    }))
    // Keep OpenTUI's bundled tree-sitter assets pointing at ../node_modules/@opentui/core/assets/.
    build.onResolve({ filter: /^\.\/assets\/.+\.(wasm|scm)$/ }, (args) => {
      if (args.importer.startsWith(coreDir)) {
        return { path: `../node_modules/@opentui/core/${args.path.slice(2)}`, external: true }
      }
      return undefined
    })
    // Keep packageRoot portable in CJS bundles under dist/ (__dirname/.. === package root).
    build.onLoad({ filter: /[/\\]src[/\\]packageRoot\.ts$/ }, async ({ path }) => ({
      contents: (await readFile(path, "utf8")).replace(/import\.meta\.dir/g, "__dirname"),
      loader: "ts",
    }))
    // Apply surgical lazy-FFI and sync-CJS transforms to @opentui/core's Bun chunk.
    build.onLoad({ filter: /[/\\]@opentui[/\\]core[/\\]chunk-bun-[^/\\]+\.js$/ }, async ({ path }) => {
      let contents = await readFile(path, "utf8")
      contents = contents.replace(/import\.meta\.resolve\(/g, "require.resolve(")
      contents = contents.replace(/import\.meta\.url/g, 'require("node:url").pathToFileURL(__filename).href')
      if (contents.includes(eagerDlopenSnippet)) {
        contents = contents.replace(eagerDlopenSnippet, lazyDlopenReplacement)
        patchedDlopen = true
      }
      contents = contents.replace(
        /var bundledTreeSitterWorkerPath = await resolveBundledFilePath2\([^\n]+\);/,
        'var bundledTreeSitterWorkerPath = require("node:path").join(__dirname, "../node_modules/@opentui/core/parser.worker.js");',
      )
      contents = contents.replace(
        "var backend2 = await loadBackend2();",
        'var backend2 = createBunBackend2(require("bun:ffi"));',
      )
      contents = contents.replace(
        "targetLibPath = await resolveNativeLibraryPath();",
        `targetLibPath = ${syncNativeLibExpr};`,
      )
      contents = contents.replace(/try \{\s*opentuiLib = new FFIRenderLib\(opentuiLibPath\);\s*\} catch \(error\) \{\}/, "")
      // Strip unused 2,700-line ASCII art font JSON blobs (hya-tui never renders <ascii_font>).
      contents = contents.replace(/var (block|shade|slick|tiny|huge|grid|pallet)_default = \{[\s\S]*?\n\};/g, "var $1_default = { name: '$1', lines: 1, letterspace_size: 1, chars: {} };")
      return { contents, loader: "js" }
    })
  },
}

const entrySplitPlugin: BunPlugin = {
  name: "hya-tui-entry-split",
  setup(build) {
    build.onResolve({ filter: /^\.\/app\/run$/ }, () => ({ path: "./run.js", external: true }))
  },
}

await mkdir(outdir, { recursive: true })
// Remove stale artifacts from earlier builds before writing the new set.
for (const name of await readdir(outdir).catch(() => [] as string[])) {
  if (name !== "app.js" && (name.endsWith(".js") || name.endsWith(".jsc") || name.endsWith(".scm"))) {
    await rm(join(outdir, name), { force: true })
  }
}

const [entryBuild, runBuild, grpcBuild] = await Promise.all([
  Bun.build({
    entrypoints: [join(root, "src/tui.ts")],
    target: "bun",
    format: "cjs",
    bytecode: true,
    minify: true,
    splitting: false,
    naming: { entry: "app.js" },
    plugins: [entrySplitPlugin],
  }),
  Bun.build({
    entrypoints: [join(root, "src/app/run.tsx")],
    target: "bun",
    format: "cjs",
    bytecode: true,
    minify: true,
    splitting: false,
    external: sharedExternal,
    naming: { entry: "run.js" },
    plugins: [fastpathPlugin, solidPlugin],
  }),
  Bun.build({
    entrypoints: [join(root, "src/grpc_client.ts")],
    target: "bun",
    format: "cjs",
    minify: true,
    splitting: false,
    external: ["@grpc/grpc-js", "@grpc/proto-loader"],
    naming: { entry: "grpc_client.js" },
    plugins: [{
      name: "hya-grpc-root",
      setup(build) {
        build.onLoad({ filter: /[/\\]src[/\\]packageRoot\.ts$/ }, async ({ path }) => ({
          contents: (await readFile(path, "utf8")).replace(/import\.meta\.dir/g, "__dirname"),
          loader: "ts",
        }))
      },
    }],
  }),
])

for (const [label, res] of [["entry", entryBuild], ["run", runBuild], ["grpc", grpcBuild]] as const) {
  if (!res.success) throw new AggregateError(res.logs, `TUI ${label} build failed`)
}
if (!patchedDlopen) {
  throw new Error("Expected eager bun.dlopen snippet not found in any @opentui/core Bun chunk")
}

const pending = join(outdir, `app.js.${process.pid}.tmp`)
try {
  for (const res of [grpcBuild, runBuild, entryBuild]) {
    for (const output of res.outputs) {
      const target = join(outdir, output.path)
      if (output.path === "./app.js" || output.path === "app.js") {
        await Bun.write(pending, output)
      } else {
        await Bun.write(target, output)
      }
    }
  }
  await rename(pending, join(outdir, "app.js"))
} finally {
  await rm(pending, { force: true })
}
