import { afterEach, describe, expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { Subprocess } from "bun";
import { ExtensionBuildError, ExtensionVm, bundleExtension, type HostCall } from "../src/host";
import { VM_STOPPED_ERROR_CODE } from "../src/index";

const fixture = (name: string) => join(import.meta.dir, "fixtures", name);
type Frame = { id: string | number; method?: string; params?: Record<string, unknown>; result?: unknown; error?: { code: number; message: string } };

let vmReqId = 0;
const vmReq = async (vm: ExtensionVm, method: string, params: unknown) => {
  const id = ++vmReqId;
  return JSON.parse(await vm.handle(JSON.stringify({ jsonrpc: "2.0", id, method, params }), id)) as { id: number; result?: unknown; error?: { code: number; message: string } };
};
const vmRender = (vm: ExtensionVm, id: string) => vmReq(vm, "tui/render", { surface: { kind: "panel", id }, width: 40, height: 5 });
async function probeVm(hostCall?: HostCall): Promise<ExtensionVm> {
  const vm = await ExtensionVm.create(await bundleExtension(fixture("probe.ts")), { memoryBytes: 32 * 1024 * 1024, deadlineMs: 80, log: () => undefined, ...(hostCall ? { hostCall } : {}) });
  expect((await vmReq(vm, "tui/initialize", { api_version: 2, permissions: ["fs.read"] })).result).toEqual({ api_version: 2, sdk_version: "2.1.0" });
  await vmReq(vm, "tui/activate", { context: { terminal: { columns: 80, rows: 24 } } });
  return vm;
}

function spawnHost(serveFs: (method: string, params: Record<string, unknown>) => Promise<unknown> = async () => { throw new Error("no fs"); }) {
  const child: Subprocess<"pipe", "pipe", "pipe"> = Bun.spawn([process.execPath, join(import.meta.dir, "../src/main.ts")], { stdin: "pipe", stdout: "pipe", stderr: "pipe" });
  const waiting = new Map<string | number, PromiseWithResolvers<Frame>>();
  let nextId = 0, reqId = 0;
  const write = (f: object) => { child.stdin.write(`${JSON.stringify(f)}\n`); };
  void (async () => {
    let buf = "";
    for await (const chunk of child.stdout) {
      buf += new TextDecoder().decode(chunk);
      for (let nl: number; (nl = buf.indexOf("\n")) >= 0; ) {
        const frame = JSON.parse(buf.slice(0, nl)) as Frame; buf = buf.slice(nl + 1);
        if (frame.method) void serveFs(frame.method, frame.params ?? {}).then((r) => write({ jsonrpc: "2.0", id: frame.id, result: r ?? null }), (e: Error) => write({ jsonrpc: "2.0", id: frame.id, error: { code: -32000, message: e.message } }));
        else { waiting.get(frame.id)?.resolve(frame); waiting.delete(frame.id); }
      }
    }
  })();
  const request = (method: string, params: unknown): Promise<Frame> => { const id = ++nextId, w = Promise.withResolvers<Frame>(); waiting.set(id, w); write({ jsonrpc: "2.0", id, method, params }); return w.promise; };
  const call = async (ext: string, method: string, params: unknown) => {
    const f = await request("ext/call", { ext, request: { jsonrpc: "2.0", id: ++reqId, method, params } });
    return f.error ? { error: f.error } : (f.result as { response: { result?: unknown; error?: { code: number; message: string } } }).response;
  };
  const load = async (ext: string, entry: string, permissions: string[] = [], jit = false, deadlineMs?: number) => {
    const loaded = await request("host/load", { ext, entry: fixture(entry), permissions, jit, ...(deadlineMs !== undefined ? { deadlineMs } : {}) });
    if (loaded.error) return loaded.error.message;
    await call(ext, "tui/initialize", { api_version: 2, sdk_version: "2.0.0", extension_id: ext, permissions });
    await call(ext, "tui/activate", { context: { terminal: { columns: 80, rows: 24 } } });
    return undefined;
  };
  const render = (ext: string, id: string) => call(ext, "tui/render", { surface: { kind: "panel", id }, width: 20, height: 2, now: 0 });
  return { child, request, call, load, render };
}

let running: Subprocess | undefined;
afterEach(() => { running?.kill(); running = undefined; });

describe("extension VM isolation", () => {
  test("bundles relative imports, denies runtime imports, caps WASM memory, and rejects unsettled promises", async () => {
    const failed = await bundleExtension(fixture("node-import.ts")).then(() => undefined, (e: unknown) => e);
    expect(failed).toBeInstanceOf(ExtensionBuildError);
    expect(String(failed)).toContain('cannot import "node:fs"');

    const vm = await probeVm();
    try {
      expect((await vmRender(vm, "probe")).result).toEqual({ root: { kind: "text", text: "helper-ok process:undefined require:undefined fetch:undefined Bun:undefined setTimeout:undefined WebAssembly:undefined XMLHttpRequest:undefined Deno:undefined" } });
      const before = process.memoryUsage().rss;
      expect((await vmRender(vm, "hog")).error?.message).toBe("out of memory");
      expect(process.memoryUsage().rss - before).toBeLessThan(64 * 1024 * 1024);
      expect((await vmRender(vm, "probe")).result).toBeDefined();
      expect((await vmRender(vm, "pending")).error?.message).toContain("never settles");
    } finally { vm.dispose(); }
  });

  test("enforces VM deadline, pauses deadline during api.fs wait, and propagates host errors", async () => {
    const runaway = await probeVm();
    try {
      const started = Date.now();
      expect((await vmRender(runaway, "loop")).error).toEqual({ code: VM_STOPPED_ERROR_CODE, message: "extension exceeded its 80 ms limit" });
      expect(Date.now() - started).toBeLessThan(2_000);
      expect((await vmRender(runaway, "probe")).error?.code).toBe(VM_STOPPED_ERROR_CODE);
    } finally { runaway.dispose(); }

    const calls: string[] = [];
    const fsVm = await probeVm(async (method, params) => { calls.push(`${method} ${String(params.path)}`); await Bun.sleep(150); return { text: "file body" }; });
    try {
      expect((await vmRender(fsVm, "read")).result).toEqual({ root: { kind: "text", text: "read:file body" } });
      expect(calls).toEqual(["fs/read notes.md"]);
    } finally { fsVm.dispose(); }

    const errVm = await probeVm(async () => { throw new Error("outside the Project roots"); });
    try { expect((await vmRender(errVm, "read")).result).toEqual({ root: { kind: "text", text: "error:outside the Project roots" } }); }
    finally { errVm.dispose(); }
  });
});

describe("shared host (VM & JIT)", () => {
  test("loads/answers/unloads multiple extensions and isolates bundle errors", async () => {
    const h = spawnHost(); running = h.child;
    expect(await h.load("broken", "node-import.ts")).toContain('cannot import "node:fs"');
    expect(await Promise.all(["a", "b", "c"].map((ext) => h.load(ext, "hello.ts")))).toEqual([undefined, undefined, undefined]);
    for (const ext of ["a", "b", "c"]) expect((await h.render(ext, "hello")).result).toEqual({ root: { kind: "text", text: "hello ?" } });
    expect((await h.request("host/unload", { ext: "b" })).result).toBeNull();
    expect((await h.call("b", "tui/render", { surface: { kind: "panel", id: "hello" }, width: 20, height: 2 })).error?.message).toBe("extension not loaded: b");
    expect((await h.render("c", "hello")).result).toBeDefined();
  });

  test.each([false, true])("isolation, api.fs relay, and stderr log attribution (jit=%p)", async (jit) => {
    const asked: string[] = [];
    const h = spawnHost(async (method, params) => { asked.push(`${method} ${String(params.ext)} ${String(params.path)}`); return { text: "body" }; });
    running = h.child;
    expect(await h.load("hello", "hello.ts", [], jit)).toBeUndefined();
    expect(await h.load("reader", "busy.ts", ["fs.read"], jit)).toBeUndefined();
    expect(await h.load("escape", "escape.ts", [], jit)).toBeUndefined();
    expect((await h.render("hello", "hello")).result).toEqual({ root: { kind: "text", text: "hello ?" } });
    expect((await h.render("reader", "read")).result).toEqual({ root: { kind: "text", text: "read:body" } });
    expect(asked).toEqual(["fs/read reader notes.md"]);
    const esc = (await h.render("escape", "probe")).result as { root: { text: string } };
    expect(JSON.parse(esc.root.text)).toEqual({ ambient: [], escapes: [], dynamicImport: "refused" });
    h.child.stdin.end();
    expect(await h.child.exited).toBe(0);
    expect(await new Response(h.child.stderr).text()).toContain(JSON.stringify({ ext: "hello", line: "activated" }));
  });

  test.each([false, true])("deadline stops only spinning extension and pauses during api.fs wait (jit=%p)", async (jit) => {
    const h = spawnHost(async () => { await Bun.sleep(200); return { text: "late" }; });
    running = h.child;
    await h.load("spinner", "busy.ts", [], jit, 100);
    await h.load("other", "busy.ts", [], jit, 100);
    await h.load("reader", "busy.ts", ["fs.read"], jit, 100);
    const spinning = h.render("spinner", "spin");
    expect((await h.render("other", "fast")).result).toEqual({ root: { kind: "text", text: "fast" } });
    expect((await spinning).error).toEqual({ code: VM_STOPPED_ERROR_CODE, message: "extension exceeded its 100 ms limit" });
    expect((await h.render("spinner", "fast")).error?.code).toBe(VM_STOPPED_ERROR_CODE);
    expect((await h.render("reader", "read")).result).toEqual({ root: { kind: "text", text: "read:late" } });
    expect(await h.load("spinner", "busy.ts", [], jit, 100)).toBeUndefined();
    expect((await h.render("spinner", "fast")).result).toEqual({ root: { kind: "text", text: "fast" } });
  }, 15_000);

  test("v2 host bridge relays bundle/api & extension_state/read without ext spoofing (VM and JIT) and caches bundles", async () => {
    for (const jit of [false, true]) {
      const asked: { method: string; params: Record<string, unknown> }[] = [];
      const h = spawnHost(async (method, params) => { asked.push({ method, params }); return method === "bundle/api" ? { ok: true, seenExt: params.ext } : { state: { stage: "running" } }; });
      running = h.child;
      await h.load("hya/workflow", "v2-host.ts", ["tui.panel", "tui.bundle_api", "tui.extension_state.read", "tui.transcript.embed"], jit);
      const rendered = await h.call("hya/workflow", "tui/render", { surface: { kind: "pane", id: "detail", instance: "hysec_sub_7" }, width: 44, height: 20, now: 0 });
      expect(rendered.result).toEqual({ root: { kind: "column", children: [{ kind: "text", text: JSON.stringify({ bundleId: "hya/workflow", apiReply: { ok: true, seenExt: "hya/workflow" }, state: { stage: "running" } }) }, { type: "transcript", sessionId: "hysec_sub_7", follow: true }] } });
      expect((await h.render("hya/workflow", "spoof")).result).toEqual({ root: { kind: "text", text: JSON.stringify({ ok: true, seenExt: "hya/workflow" }) } });
      expect(asked.every((e) => e.params.ext === "hya/workflow")).toBe(true);
      h.child.kill(); running = undefined;
    }

    const dir = mkdtempSync(join(tmpdir(), "hya-sdk-bundle-cache-"));
    try {
      const h = spawnHost(); running = h.child;
      const first = await h.request("host/load", { ext: "cached-jit", entry: fixture("hello.ts"), permissions: [], jit: true, returnBundled: true });
      const bundled = (first.result as { bundled?: string } | undefined)?.bundled;
      expect(typeof bundled).toBe("string");
      const cachedFile = join(dir, "cached.js"); writeFileSync(cachedFile, bundled!);
      const second = await h.request("host/load", { ext: "from-cache", entry: join(dir, "nonexistent.ts"), bundledPath: cachedFile, permissions: [], jit: true });
      expect(second.error).toBeUndefined();
      await h.call("from-cache", "tui/initialize", { api_version: 2, sdk_version: "2.0.0", extension_id: "from-cache", permissions: [] });
      await h.call("from-cache", "tui/activate", { context: { terminal: { columns: 80, rows: 24 } } });
      expect((await h.render("from-cache", "hello")).result).toEqual({ root: { kind: "text", text: "hello ?" } });
    } finally { rmSync(dir, { recursive: true, force: true }); }
  }, 20_000);
});
