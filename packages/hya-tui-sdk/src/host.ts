import { readFileSync, realpathSync, statSync } from "node:fs";
import { dirname, extname, isAbsolute, join, relative, resolve, sep } from "node:path";
import type { InterruptHandler, QuickJSContext, QuickJSHandle, QuickJSRuntime } from "quickjs-emscripten-core";
import { VM_DEADLINE_MS, VM_STOPPED_ERROR_CODE } from "./wire";
export const VM_MEMORY_BYTES = 64 * 1024 * 1024; const sdkSource = resolve(import.meta.dir);
export type HostCall = (method: string, params: Record<string, unknown>) => Promise<unknown>;
export interface VmOptions { readonly memoryBytes?: number; readonly deadlineMs?: number; readonly log?: (line: string) => void; readonly hostCall?: HostCall }
export class ExtensionBuildError extends Error { override name = "ExtensionBuildError"; }
const sdkImport = "@hya/tui-sdk";
const loaders: Readonly<Record<string, Bun.Loader>> = {
  ".tsx": "tsx", ".ts": "ts", ".jsx": "jsx", ".js": "js", ".mjs": "js", ".cjs": "js", ".mts": "ts", ".cts": "ts", ".json": "json",
};
const tsExtensions: Readonly<Record<string, readonly string[]>> = {
  ".js": [".ts", ".tsx"], ".jsx": [".tsx"], ".mjs": [".mts"], ".cjs": [".cts"],
};
const inside = (root: string, path: string) => {
  const rel = relative(root, path);
  return rel !== "" && rel !== ".." && !rel.startsWith(`..${sep}`) && !isAbsolute(rel);
};
function requireInside(root: string, path: string) {
  if (!inside(root, path)) throw new ExtensionBuildError(`cannot import ${JSON.stringify(path)}: outside the extension or SDK directory`);
  return path;
}
function checkImport(specifier: string) {
  if (specifier === sdkImport || specifier.startsWith("./") || specifier.startsWith("../")) return;
  throw new ExtensionBuildError(`cannot import ${JSON.stringify(specifier)}: extensions run in an isolated VM; only relative imports and @hya/tui-sdk are available`);
}
function resolveImport(root: string, importer: string, specifier: string) {
  const base = resolve(dirname(importer), specifier);
  if (base !== root) requireInside(root, base);
  const extensions = Object.keys(loaders);
  const suffix = extname(base);
  const remapped = tsExtensions[suffix]?.map((ext) => base.slice(0, -suffix.length) + ext) ?? [];
  const files = base === root ? [] : [base, ...remapped, ...extensions.map((ext) => base + ext)];
  const candidates = [...files, ...extensions.map((ext) => join(base, `index${ext}`))];
  for (const candidate of candidates) {
    try {
      const path = requireInside(root, realpathSync(candidate));
      if (statSync(path).isFile()) return path;
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code;
      if (code !== "ENOENT" && code !== "ENOTDIR") throw error;
    }
  }
  throw new ExtensionBuildError(`cannot resolve ${JSON.stringify(specifier)} from ${importer}`);
}

function classicJsx(root: string): Bun.BuildConfig["jsx"] {
  let path: string;
  try {
    path = requireInside(root, realpathSync(join(root, "tsconfig.json")));
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return undefined;
    throw error;
  }
  if (!statSync(path).isFile()) throw new ExtensionBuildError(`${path}: expected a regular tsconfig.json file`);
  const config = JSON.parse(readFileSync(path, "utf8")) as {
    compilerOptions?: { jsx?: unknown; jsxFactory?: unknown; jsxFragmentFactory?: unknown };
  } | null;
  const options = config?.compilerOptions;
  if (options?.jsx !== "react") return undefined;
  return {
    runtime: "classic",
    ...(typeof options.jsxFactory === "string" ? { factory: options.jsxFactory } : {}),
    ...(typeof options.jsxFragmentFactory === "string" ? { fragment: options.jsxFragmentFactory } : {}),
  };
}

export async function bundleExtension(entry: string, extensionDir = dirname(resolve(entry))): Promise<string> {
  const sdk = realpathSync(sdkSource), root = realpathSync(extensionDir);
  const abs = requireInside(root, realpathSync(entry));
  const runtime = requireInside(sdk, realpathSync(join(sdk, "runtime.ts")));
  const modules = new Map<string, { path: string; boundary: string }>();
  function virtualModule(boundary: string, path: string) {
    // Bun disables macros in node_modules at parse time, including for virtual source paths.
    const virtualPath = join(sdk, "node_modules", "__hya_ext__", boundary === root ? "extension" : "sdk", relative(boundary, path));
    modules.set(virtualPath, { path, boundary });
    return { path: virtualPath, namespace: "hya-source" };
  }
  const jsx = classicJsx(root);
  const res = await Bun.build({
    entrypoints: ["hya:extension-entry"], target: "browser", format: "iife", root: sdk,
    // Skip Bun's directory-based tsconfig discovery. Only pass the JSX settings selected above.
    tsconfig: join(sdk, "tsconfig.bundle.json"), metafile: true,
    ...(jsx ? { jsx } : {}),
    plugins: [{ name: "hya-tui-extension", setup(b) {
      b.onResolve({ filter: /.*/, namespace: "file" }, (a) => {
        if (a.kind === "entry-point-build" && a.path === "hya:extension-entry") return { path: "entry", namespace: "hya" };
        if (a.importer === "entry" && a.path === "extension") return virtualModule(root, abs);
        if (a.importer === "entry" && a.path === "runtime") return virtualModule(sdk, runtime);
        checkImport(a.path);
        if (a.path === sdkImport) return virtualModule(sdk, requireInside(sdk, realpathSync(join(sdk, "index.ts"))));
        const importer = modules.get(a.importer);
        if (!importer) throw new ExtensionBuildError(`cannot resolve import from ${a.importer}`);
        return virtualModule(importer.boundary, resolveImport(importer.boundary, importer.path, a.path));
      });
      b.onLoad({ filter: /.*/, namespace: "hya" }, () => ({ loader: "ts", contents: `import e from "extension"\nimport { TuiExtensionRunner } from "runtime"\nconst r = new TuiExtensionRunner(e, (m, p) => globalThis.__hyaHost(m, JSON.stringify(p)).then(JSON.parse))\nglobalThis.__hyaHandle = async (j) => JSON.stringify(await r.handle(JSON.parse(j)))` }));
      b.onLoad({ filter: /.*/, namespace: "hya-source" }, (a) => {
        const file = modules.get(a.path);
        if (!file) throw new ExtensionBuildError(`cannot load unknown module ${a.path}`);
        const path = requireInside(file.boundary, realpathSync(file.path));
        const loader = loaders[extname(path)];
        if (!loader) throw new ExtensionBuildError(`${path}: unsupported extension module type`);
        return { contents: readFileSync(path, "utf8"), loader };
      });
    } }],
  }).catch((e: unknown) => { throw new ExtensionBuildError(e instanceof AggregateError ? e.errors.map(String).join("; ") : String(e)); });
  if (!res.success) throw new ExtensionBuildError(res.logs.map(String).join("; ") || "bundle failed");
  const [script] = res.outputs;
  if (!script || res.outputs.length !== 1 || !res.metafile) {
    throw new ExtensionBuildError("expected a single self-contained extension bundle with build metadata");
  }
  // Some import attributes (such as SQLite) can leave external imports in a browser build.
  for (const input of Object.values(res.metafile.inputs)) {
    for (const edge of input.imports) {
      if (edge.with) throw new ExtensionBuildError(`cannot import ${JSON.stringify(edge.original ?? edge.path)}: import attributes are not supported`);
      if (edge.external) throw new ExtensionBuildError(`cannot import ${JSON.stringify(edge.original ?? edge.path)}: external imports are not supported`);
    }
  }
  return script.text();
}
let compiled: Promise<WebAssembly.Module> | undefined;
export const quickJsModule = (): Promise<WebAssembly.Module> => compiled ??= Bun.file(Bun.resolveSync("@jitl/quickjs-wasmfile-release-sync/wasm", import.meta.dir)).arrayBuffer().then((b) => WebAssembly.compile(b));
export class ExtensionVm {
  private readonly outstanding = new Set<Promise<void>>(); private handling = false; private disposed = false; private exceeded = false;
  private constructor(private readonly rt: QuickJSRuntime, private readonly vm: QuickJSContext, private readonly deadlineMs: number, private readonly interrupt: (d: number) => InterruptHandler) {}
  static async create(script: string, opts: VmOptions = {}): Promise<ExtensionVm> {
    const [{ newQuickJSWASMModuleFromVariant, newVariant, shouldInterruptAfterDeadline }, { default: releaseSync }] = await Promise.all([import("quickjs-emscripten-core"), import("@jitl/quickjs-wasmfile-release-sync")]);
    const pages = Math.ceil((opts.memoryBytes ?? VM_MEMORY_BYTES) / 65536), mod = await newQuickJSWASMModuleFromVariant(newVariant(releaseSync, { wasmMemory: new WebAssembly.Memory({ initial: Math.min(256, pages), maximum: Math.max(256, pages) }), wasmModule: await quickJsModule() })), rt = mod.newRuntime(); rt.setMaxStackSize(512 * 1024);
    const vm = rt.newContext(), inst = new ExtensionVm(rt, vm, opts.deadlineMs ?? VM_DEADLINE_MS, shouldInterruptAfterDeadline), log = opts.log ?? ((l) => process.stderr.write(`${l}\n`)), con = vm.newObject(), wr = vm.newFunction("log", (...a) => log(a.map((x) => { const v = vm.dump(x); return typeof v === "string" ? v : JSON.stringify(v); }).join(" ").slice(0, 4_000)));
    for (const k of ["log", "info", "warn", "error", "debug"]) vm.setProp(con, k, wr); vm.setProp(vm.global, "console", con); wr.dispose(); con.dispose();
    const hostFn = vm.newFunction("__hyaHost", (mh, ph) => { const m = vm.dump(mh), p = vm.dump(ph), d = vm.newPromise(), s = (typeof m === "string" && typeof p === "string" && opts.hostCall ? opts.hostCall(m, JSON.parse(p) as Record<string, unknown>) : Promise.reject(new Error("host unavailable"))).then((v) => { if (!inst.disposed) { const j = vm.newString(JSON.stringify(v ?? null)); d.resolve(j); j.dispose(); } }, (e: unknown) => { if (!inst.disposed) { const r = vm.newError(e instanceof Error ? e.message : String(e)); d.reject(r); r.dispose(); } }).finally(() => { inst.outstanding.delete(s); if (!inst.handling && !inst.disposed) { inst.rt.setInterruptHandler(inst.interrupt(Date.now() + inst.deadlineMs)); const j = inst.rt.executePendingJobs(); if (j.error) inst.describe(j.error); } }); inst.outstanding.add(s); return d.handle; });
    vm.setProp(vm.global, "__hyaHost", hostFn); hostFn.dispose(); rt.setInterruptHandler(shouldInterruptAfterDeadline(Date.now() + Math.max(inst.deadlineMs, VM_DEADLINE_MS)));
    const loaded = vm.evalCode(script, "extension.js"); if (loaded.error) { const e = vm.dump(loaded.error); loaded.error.dispose(); inst.dispose(); throw new ExtensionBuildError(`extension failed to load: ${typeof e === "object" && e ? `${e.name}: ${e.message}` : String(e)}`); }
    loaded.value.dispose(); return inst;
  }
  async handle(frameJson: string, id: string | number | null): Promise<string> {
    if (this.exceeded) return JSON.stringify({ jsonrpc: "2.0", id, error: this.deadlineErr() }); this.handling = true;
    try {
      const { vm, rt } = this, fail = (error: { code: number; message: string }) => JSON.stringify({ jsonrpc: "2.0", id, error }), exec = <T>(fn: () => T) => (rt.setInterruptHandler(this.interrupt(Date.now() + this.deadlineMs)), fn());
      const h = vm.getProp(vm.global, "__hyaHandle"), a = vm.newString(frameJson), c = exec(() => vm.callFunction(h, vm.undefined, a)); a.dispose(); h.dispose(); if (c.error) return fail(this.describe(c.error));
      const p = c.value;
      try {
        for (;;) {
          for (;;) { const j = exec(() => rt.executePendingJobs()); if (j.error) return fail(this.describe(j.error)); if (j.value === 0) break; }
          const st = vm.getPromiseState(p);
          if (st.type === "rejected") return fail(this.describe(st.error));
          if (st.type === "fulfilled") { const out = vm.dump(st.value); st.value.dispose(); return typeof out === "string" ? out : fail({ code: -32000, message: "handler returned no response" }); }
          if (!this.outstanding.size) return fail({ code: -32000, message: "handler never settles (extensions have no timers; only host APIs are asynchronous)" });
          await Promise.race(this.outstanding);
        }
      } finally { p.dispose(); }
    } finally { this.handling = false; }
  }
  dispose() { this.disposed = true; this.vm.dispose(); this.rt.dispose(); }
  private describe(h: QuickJSHandle) { const e = this.vm.dump(h); h.dispose(); const m = e && typeof e === "object" && "message" in e ? String(e.message) : String(e); return m === "interrupted" ? (this.exceeded = true, this.deadlineErr()) : { code: -32000, message: m }; }
  private deadlineErr = () => ({ code: VM_STOPPED_ERROR_CODE, message: `extension exceeded its ${this.deadlineMs} ms limit` });
}
