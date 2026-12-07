import solidPlugin from "@opentui/solid/bun-plugin"
import type { BunPlugin } from "bun"
import { existsSync } from "node:fs"
import { mkdir, readdir, readFile, rename, rm, writeFile } from "node:fs/promises"
import { join } from "node:path"

const root = import.meta.dir, outdir = join(root, "dist"), coreDir = join(root, "node_modules/@opentui/core")
const eagerDlopen = "      const library = bun.dlopen(path, normalizeBunDefinitions(symbols));\n      const callbacks = new Set;\n      let closed = false;\n      return {\n        symbols: library.symbols,\n        createCallback(callback, definition) {\n          if (closed) {\n            throw new Error(LIBRARY_CLOSED);\n          }\n          const raw = new bun.JSCallback(callback, normalizeBunDefinition(definition));\n          return createManagedCallback(raw, callbacks);\n        },\n        close() {\n          if (closed) {\n            return;\n          }\n          closed = true;\n          try {\n            library.close();\n          } finally {\n            for (const callback of [...callbacks]) {\n              callback.close();\n            }\n          }\n        }\n      };"
const lazyDlopen = `const handles=[],callbacks=new Set,symbolsObj={};let closed=false;for(const name of Object.keys(symbols)){const def=symbols[name];Object.defineProperty(symbolsObj,name,{configurable:true,enumerable:true,get(){if(closed)throw new Error(LIBRARY_CLOSED);const h=bun.dlopen(path,{[name]:normalizeBunDefinition(def)});handles.push(h);const fn=h.symbols[name];Object.defineProperty(symbolsObj,name,{value:fn,enumerable:true,writable:false,configurable:true});return fn;}});}return{symbols:symbolsObj,createCallback(cb,def){if(closed)throw new Error(LIBRARY_CLOSED);return createManagedCallback(new bun.JSCallback(cb,normalizeBunDefinition(def)),callbacks);},close(){if(closed)return;closed=true;try{for(const h of handles)h.close();handles.length=0;}finally{for(const c of[...callbacks])c.close();}}};`
const syncNative = `(()=>{const a=getNativeAssetDescriptor(getCurrentNodeAssetTarget()),c=resolveAssetRootPath(a.key);if(c!==undefined)return c;const p=require("node:path"),l=p.join(__dirname,"../node_modules",a.packageName,a.fileName);return existsSync3(l)?l:p.join(p.dirname(require.resolve(a.packageName+"/package.json")),a.fileName);})()`
const external = ["@grpc/grpc-js", "@grpc/proto-loader", "@opentui/core/parser.worker", "web-tree-sitter", ...["darwin-x64", "darwin-arm64", "linux-x64", "linux-x64-musl", "linux-arm64", "linux-arm64-musl", "win32-x64", "win32-arm64"].map((t) => `@opentui/core-${t}`)]
// cjs bundles inline __dirname and import.meta.dir as build-machine paths, so take the root from the entry
// at run time: src/main.ts (or a dist/*.js run directly) sits one level below it.
const patchRoot = (b: Parameters<BunPlugin["setup"]>[0]) => b.onLoad({ filter: /[/\\]src[/\\]packageRoot\.ts$/ }, () => ({ contents: 'import { dirname, resolve } from "node:path"\nexport const isBundled = true\nexport const packageRoot = resolve(dirname(Bun.main), "..")\n', loader: "ts" }))
const stripProto = (src: string) => src.split("\n").map((l) => { let q = false, e = false; for (let i = 0; i < l.length; i++) { const c = l[i]; if (e) { e = false; continue } if (c === "\\") { e = q; continue } if (c === '"') { q = !q; continue } if (!q && c === "/" && l[i + 1] === "/") return l.slice(0, i).trim() } return l.trim() }).filter(Boolean).join("\n") + "\n"

let patchedDlopen = false
const fastpathPlugin: BunPlugin = {
  name: "hya-tui-fastpath",
  setup(b) {
    b.onResolve({ filter: /^solid-js$/ }, () => ({ path: join(root, "node_modules/solid-js/dist/solid.js") }))
    b.onResolve({ filter: /^solid-js\/store$/ }, () => ({ path: join(root, "node_modules/solid-js/store/dist/store.js") }))
    b.onResolve({ filter: /^\.\.\/grpc_client$/ }, () => ({ path: "./grpc_client.js", external: true }))
    b.onResolve({ filter: /^@opentui\/core\/testing$/ }, () => ({ path: "opentui-testing-stub", namespace: "hya-stub" }))
    b.onLoad({ filter: /.*/, namespace: "hya-stub" }, () => ({ contents: "export function createTestRenderer(){throw new Error('unavailable in prod')}", loader: "js" }))
    b.onResolve({ filter: /^\.\/assets\/.+\.(wasm|scm)$/ }, (a) => a.importer.startsWith(coreDir) ? { path: `../node_modules/@opentui/core/${a.path.slice(2)}`, external: true } : undefined)
    patchRoot(b)
    b.onLoad({ filter: /[/\\]@opentui[/\\]core[/\\]chunk-bun-[^/\\]+\.js$/ }, async ({ path }) => {
      let s = (await readFile(path, "utf8")).replace(/import\.meta\.resolve\(/g, "require.resolve(").replace(/import\.meta\.url/g, 'require("node:url").pathToFileURL(__filename).href')
      if (s.includes(eagerDlopen)) { s = s.replace(eagerDlopen, lazyDlopen); patchedDlopen = true }
      return { contents: s.replace(/var bundledTreeSitterWorkerPath = await resolveBundledFilePath2\([^\n]+\);/, 'var bundledTreeSitterWorkerPath = require("node:path").join(__dirname, "../node_modules/@opentui/core/parser.worker.js");').replace("var backend2 = await loadBackend2();", 'var backend2 = createBunBackend2(require("bun:ffi"));').replace("targetLibPath = await resolveNativeLibraryPath();", `targetLibPath = ${syncNative};`).replace(/try \{\s*opentuiLib = new FFIRenderLib\(opentuiLibPath\);\s*\} catch \(error\) \{\}/, "").replace(/var (block|shade|slick|tiny|huge|grid|pallet)_default = \{[\s\S]*?\n\};/g, "var $1_default = { name: '$1', lines: 1, letterspace_size: 1, chars: {} };"), loader: "js" }
    })
  },
}
const grpcPlugin: BunPlugin = {
  name: "grpc-client-slim",
  setup(b) {
    patchRoot(b)
    b.onLoad({ filter: /[/\\]@grpc[/\\]grpc-js[/\\]build[/\\]src[/\\]server(?:-(?:call|interceptors|credentials))?\.js$/ }, () => ({ contents: "module.exports = {};", loader: "js" }))
  },
}

await mkdir(outdir, { recursive: true })
for (const n of await readdir(outdir).catch(() => [] as string[])) if (n !== "app.js" && /\.(js|jsc|scm)$/.test(n)) await rm(join(outdir, n), { force: true })
const common = { target: "bun", format: "cjs", minify: true, splitting: false } as const
const builds = await Promise.all([
  Bun.build({ ...common, entrypoints: [join(root, "src/tui.ts")], naming: { entry: "app.js" }, plugins: [{ name: "entry-split", setup(b) { b.onResolve({ filter: /^\.\/app\/run$/ }, () => ({ path: "./run.js", external: true })); patchRoot(b) } }] }),
  Bun.build({ ...common, entrypoints: [join(root, "src/app/run.tsx")], external, naming: { entry: "run.js" }, plugins: [fastpathPlugin, solidPlugin] }),
  Bun.build({ ...common, entrypoints: [join(root, "src/grpc_client.ts")], naming: { entry: "grpc_client.js" }, plugins: [grpcPlugin] }),
])
builds.forEach((res, i) => { if (!res.success) throw new AggregateError(res.logs, `TUI ${["entry", "run", "grpc"][i]} build failed`) })
const srcDir = JSON.stringify(join(root, "src")).slice(0, -1) // any string literal under src/
for (const o of builds.flatMap((r) => r.outputs)) if (o.kind === "entry-point" && (await o.text()).includes(srcDir)) throw new Error(`${o.path} embeds the build path ${srcDir}; installed copies would resolve files there`)
if (!patchedDlopen) throw new Error("Expected eager bun.dlopen snippet not found in @opentui/core")
const pending = join(outdir, `app.js.${process.pid}.tmp`)
try {
  for (const res of [builds[2], builds[1], builds[0]]) for (const o of res.outputs) await Bun.write(o.path === "./app.js" || o.path === "app.js" ? pending : join(outdir, o.path), o)
  await rename(pending, join(outdir, "app.js"))
} finally { await rm(pending, { force: true }) }
const protoSrc = [join(root, "proto/hya/v2"), join(root, "../../proto/hya/v2")].find((p) => existsSync(p))
if (!protoSrc) throw new Error(`hya/v2 proto directory not found relative to ${root}`)
const protoDst = join(outdir, "proto/hya/v2")
await rm(protoDst, { recursive: true, force: true })
await mkdir(protoDst, { recursive: true })
for (const n of (await readdir(protoSrc)).filter((f) => f.endsWith(".proto"))) await writeFile(join(protoDst, n), stripProto(await readFile(join(protoSrc, n), "utf8")))
