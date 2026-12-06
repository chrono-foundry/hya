import { dirname, resolve } from "node:path";
import type { InterruptHandler, QuickJSContext, QuickJSHandle, QuickJSRuntime } from "quickjs-emscripten-core";
import { VM_DEADLINE_MS, VM_STOPPED_ERROR_CODE } from "./wire";
export const VM_MEMORY_BYTES = 64 * 1024 * 1024; const sdkSource = resolve(import.meta.dir);
export type HostCall = (method: string, params: Record<string, unknown>) => Promise<unknown>;
export interface VmOptions { readonly memoryBytes?: number; readonly deadlineMs?: number; readonly log?: (line: string) => void; readonly hostCall?: HostCall }
export class ExtensionBuildError extends Error { override name = "ExtensionBuildError"; }
export async function bundleExtension(entry: string): Promise<string> {
  const abs = resolve(entry), res = await Bun.build({
    entrypoints: ["hya:extension-entry"], target: "browser", format: "iife", root: dirname(abs),
    plugins: [{ name: "hya-tui-extension", setup(b) {
      b.onResolve({ filter: /^hya:extension-entry$/ }, () => ({ path: "entry", namespace: "hya" }));
      b.onLoad({ filter: /.*/, namespace: "hya" }, () => ({ loader: "ts", contents: `import e from ${JSON.stringify(abs)}\nimport { TuiExtensionRunner } from ${JSON.stringify(resolve(sdkSource, "runtime.ts"))}\nconst r = new TuiExtensionRunner(e, (m, p) => globalThis.__hyaHost(m, JSON.stringify(p)).then(JSON.parse))\nglobalThis.__hyaHandle = async (j) => JSON.stringify(await r.handle(JSON.parse(j)))` }));
      b.onResolve({ filter: /^@hya\/tui-sdk$/ }, () => ({ path: resolve(sdkSource, "index.ts") }));
      b.onResolve({ filter: /^[^./]/ }, (a) => { if (a.namespace !== "hya" && !a.path.startsWith("@hya/tui-sdk")) throw new ExtensionBuildError(`cannot import ${JSON.stringify(a.path)}: extensions run in an isolated VM; only relative imports and @hya/tui-sdk are available`); return undefined; });
    } }],
  }).catch((e: unknown) => { throw new ExtensionBuildError(e instanceof AggregateError ? e.errors.map(String).join("; ") : String(e)); });
  if (!res.success || !res.outputs[0]) throw new ExtensionBuildError(res.logs.map(String).join("; ") || "bundle failed");
  return res.outputs[0].text();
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
