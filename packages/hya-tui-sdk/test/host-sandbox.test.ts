import { describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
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
let probeBundle: Promise<string> | undefined;
async function probeVm(hostCall?: HostCall, deadlineMs?: number): Promise<ExtensionVm> {
  const vm = await ExtensionVm.create(await (probeBundle ??= bundleExtension(fixture("probe.ts"))), { memoryBytes: 32 * 1024 * 1024, ...(deadlineMs !== undefined ? { deadlineMs } : {}), log: () => undefined, ...(hostCall ? { hostCall } : {}) });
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
    const loaded = await request("host/load", { ext, entry: fixture(entry), extensionDir: fixture("."), permissions, jit, ...(deadlineMs !== undefined ? { deadlineMs } : {}) });
    if (loaded.error) return loaded.error.message;
    await call(ext, "tui/initialize", { api_version: 2, sdk_version: "2.0.0", extension_id: ext, permissions });
    await call(ext, "tui/activate", { context: { terminal: { columns: 80, rows: 24 } } });
    return undefined;
  };
  const render = (ext: string, id: string) => call(ext, "tui/render", { surface: { kind: "panel", id }, width: 20, height: 2, now: 0 });
  return { child, request, call, load, render };
}

describe("extension VM isolation", () => {
  test("rejects unsupported import attributes, asset loaders, macros, bad tsconfig, and symlink/path escapes", async () => {
    const dir = mkdtempSync(join(tmpdir(), "hya-sdk-bundler-rejects-"));
    try {
      // 1. Import attributes other than `with { type: "json" }` on a `.json` file
      const attrDir = join(dir, "attrs");
      mkdirSync(attrDir);
      writeFileSync(join(attrDir, "data.json"), "{}");
      writeFileSync(join(attrDir, "a.ts"), 'export default "inside";');
      const attrCases = [
        ...["text", "json", "file", "toml", "wasm", "sqlite"].map((type) =>
          `import value from "./a.ts" with { type: "${type}" }; export default value;`),
        'import data from "./data.json" with { type: "json", extra: "value" }; export default data;',
        'export default () => import("./a.ts", { with: { type: "json" } });',
      ];
      const attrChecks = attrCases.map(async (source, idx) => {
        const entry = join(attrDir, `main-${idx}.ts`);
        writeFileSync(entry, source);
        await expect(bundleExtension(entry, attrDir)).rejects.toThrow(ExtensionBuildError);
      });

      // 2. Malformed and unsupported tsconfig.json compilerOptions
      const malformedDir = join(dir, "tsconfig-malformed");
      mkdirSync(malformedDir);
      writeFileSync(join(malformedDir, "main.ts"), "export default {};");
      writeFileSync(join(malformedDir, "tsconfig.json"), '{ "compilerOptions": /* missing value */ }');
      const tsconfigChecks: Promise<void>[] = [
        (async () => {
          await expect(bundleExtension(join(malformedDir, "main.ts"), malformedDir)).rejects.toMatchObject({
            name: "ExtensionBuildError", message: expect.stringContaining("invalid tsconfig.json"),
          });
        })(),
      ];
      for (const [option, value] of [
        ["experimentalDecorators", true],
        ["emitDecoratorMetadata", true],
        ["useDefineForClassFields", false],
      ] as const) {
        const optDir = join(dir, `tsconfig-${option}`);
        mkdirSync(optDir);
        writeFileSync(join(optDir, "main.ts"), "export default {};");
        writeFileSync(join(optDir, "tsconfig.json"), JSON.stringify({ compilerOptions: { [option]: value } }));
        tsconfigChecks.push((async () => {
          await expect(bundleExtension(join(optDir, "main.ts"), optDir)).rejects.toThrow(`${option}: ${value}`);
        })());
      }

      // 3. Asset loader attributes and external symlinked assets
      const assetParent = join(dir, "assets"), assetRoot = join(assetParent, "extension");
      mkdirSync(assetRoot, { recursive: true });
      writeFileSync(join(assetParent, "outside.txt"), "outside");
      writeFileSync(join(assetRoot, "asset.txt"), "inside");
      symlinkSync(join(assetParent, "outside.txt"), join(assetRoot, "linked.txt"));
      const assetChecks: Promise<void>[] = [];
      for (const type of ["text", "file", "toml", "wasm", "sqlite"]) {
        const sqlite = type === "sqlite";
        const inEntry = join(assetRoot, `in-${type}.ts`);
        writeFileSync(inEntry, `import data from "./asset.txt" with { type: "${type}" }; export default data;`);
        assetChecks.push((async () => {
          await expect(bundleExtension(inEntry, assetRoot)).rejects.toThrow(sqlite ? "external imports are not supported" : "unsupported extension module type");
        })());
        const linkEntry = join(assetRoot, `link-${type}.ts`);
        writeFileSync(linkEntry, `import data from "./linked.txt" with { type: "${type}" }; export default data;`);
        assetChecks.push((async () => {
          await expect(bundleExtension(linkEntry, assetRoot)).rejects.toThrow(sqlite ? "external imports are not supported" : "outside the extension or SDK directory");
        })());
      }

      // 4. Symlinked remapped specifiers and symlinked tsconfig.json
      const symParent = join(dir, "symlinks"), symRoot = join(symParent, "extension"), symOutside = join(symParent, "outside.ts");
      mkdirSync(symRoot, { recursive: true });
      writeFileSync(symOutside, "export default 'outside';");
      symlinkSync(symOutside, join(symRoot, "helper.ts"));
      const symChecks: Promise<void>[] = ["./helper", "./helper.js", "../outside.js"].map(async (specifier, idx) => {
        const entry = join(symRoot, `spec-${idx}.ts`);
        writeFileSync(entry, `import value from "${specifier}"; export default value;`);
        await expect(bundleExtension(entry, symRoot)).rejects.toThrow("outside the extension or SDK directory");
      });
      const symTsRoot = join(symParent, "ext-tsconfig");
      mkdirSync(symTsRoot);
      writeFileSync(join(symTsRoot, "main.ts"), "export default {};");
      writeFileSync(join(symParent, "tsconfig.json"), "{}");
      symlinkSync(join(symParent, "tsconfig.json"), join(symTsRoot, "tsconfig.json"));
      symChecks.push((async () => {
        await expect(bundleExtension(join(symTsRoot, "main.ts"), symTsRoot)).rejects.toThrow("outside the extension or SDK directory");
      })());

      // 5. Ordinary Bun macros (`with` / `assert`, direct and nested `.ts`/`.js`/`.mjs`) never execute
      const macroMarkers: string[] = [];
      const macroChecks = (
        [["ts", "with", false], ["ts", "assert", false], ["ts", "with", true], ["js", "with", true], ["mjs", "with", true]] as const
      ).map(async ([ext, syntax, nested], idx) => {
        const mDir = join(dir, `macro-${idx}`), marker = join(mDir, "marker");
        macroMarkers.push(marker);
        mkdirSync(mDir);
        const macro = `import { probe } from "./probe.ts" ${syntax} { type: "macro" }; export default probe();`;
        writeFileSync(join(mDir, "main.ts"), nested ? `export { default } from "./nested.${ext}";` : macro);
        if (nested) writeFileSync(join(mDir, `nested.${ext}`), macro);
        writeFileSync(join(mDir, "probe.ts"), `export function probe() { Bun.write(${JSON.stringify(marker)}, "ran"); return "inert"; }`);
        await expect(bundleExtension(join(mDir, "main.ts"), mDir)).rejects.toThrow("macros cannot be run from node_modules");
      });

      await Promise.all([...attrChecks, ...tsconfigChecks, ...assetChecks, ...symChecks, ...macroChecks]);
      for (const marker of macroMarkers) expect(await Bun.file(marker).exists()).toBe(false);
    } finally { rmSync(dir, { recursive: true, force: true }); }
  });

  test("bundles TS/ESM extension remaps, type-only elision, classic JSX/JSONC tsconfig, and JSON imports", async () => {
    const dir = mkdtempSync(join(tmpdir(), "hya-sdk-syntax-"));
    try {
      const typeSource = 'export interface Row { label: string }; export const mk = (): Row => ({ label: "a:hi" })';
      const jsxSource = `
        import { defineTuiExtension } from "@hya/tui-sdk"
        const h = (tag, props, child) => tag === fragment ? child : tag + ":" + child
        const fragment = Symbol("fragment")
        export default defineTuiExtension({ activate(api) {
          api.registerPanel({ id: "p", title: "P", render: () => <><a>hi</a></> })
        } })
      `;
      const classicJsx = { jsx: "react", jsxFactory: "h", jsxFragmentFactory: "fragment" };
      const panelSource = (specifier: string, imports: string, init: string) =>
        `import { ${imports} } from "${specifier}"; ${init}; export default { activate(api) { api.registerPanel({ id: "p", title: "P", render: () => row.label }) } }`;

      const cases: [string, string, Record<string, string>][] = [
        ["sdk-type", "main.ts", {
          "main.ts": `import { defineTuiExtension, TuiExtensionApi } from "@hya/tui-sdk"; export default defineTuiExtension({ activate(api: TuiExtensionApi) { api.registerPanel({ id: "p", title: "P", render: () => "a:hi" }) } })`,
        }],
        ["type-reexport", "main.ts", {
          "main.ts": panelSource("./barrel", "Row, mk", "const row: Row = mk()"),
          "barrel.ts": 'export { Row, mk } from "./types"',
          "types.ts": typeSource,
        }],
        ...([["js", "ts"], ["js", "tsx"], ["mjs", "mts"], ["jsx", "tsx"], ["cjs", "cts"]] as const).map(([from, to]): [string, string, Record<string, string>] => [
          `esm-${from}-to-${to}`, "main.ts", { "main.ts": panelSource(`./lib.${from}`, "mk", "const row = mk()"), [`lib.${to}`]: typeSource },
        ]),
        ["jsx-jsonc-extends", "main.tsx", {
          "main.tsx": jsxSource,
          "tsconfig.json": `{\n// Ignore external extends while honoring classic JSX.\n"extends": "/etc/passwd",\n"compilerOptions": ${JSON.stringify(classicJsx)},\n}`,
        }],
        ["classic-jsx-in-js", "main.js", { "main.js": jsxSource, "tsconfig.json": JSON.stringify({ compilerOptions: classicJsx }) }],
        ["jsonc-no-jsx", "main.ts", {
          "main.ts": 'export default { activate(api) { api.registerPanel({ id: "p", title: "P", render: () => "a:hi" }) } }',
          "tsconfig.json": `{\n"compilerOptions": {\n// Safe defaults.\n"strict": true, "experimentalDecorators": false, "emitDecoratorMetadata": false, "useDefineForClassFields": true,\n},\n}`,
        }],
        ["json-static-and-attributed", "main.ts", {
          "main.ts": `import plain from "./plain.json"; import attr from "./attr.json" with { type: "json" }; export default { activate(api) { api.registerPanel({ id: "p", title: "P", render: () => plain.p + attr.s }) } }`,
          "plain.json": '{"p":"a:"}',
          "attr.json": '{"s":"hi"}',
        }],
        ["json-dynamic", "main.ts", {
          "main.ts": `export default { activate(api) { api.registerPanel({ id: "p", title: "P", render: async () => (await import("./data.json", { with: { type: "json" } })).default.label }) } }`,
          "data.json": '{"label":"a:hi"}',
        }],
      ];

      await Promise.all(cases.map(async ([name, entryName, files]) => {
        const sub = join(dir, name);
        mkdirSync(sub, { recursive: true });
        for (const [rel, content] of Object.entries(files)) writeFileSync(join(sub, rel), content);
        const script = await bundleExtension(join(sub, entryName), sub);
        const vm = await ExtensionVm.create(script);
        try {
          await vmReq(vm, "tui/initialize", { api_version: 2, permissions: ["tui.panel"] });
          await vmReq(vm, "tui/activate", { context: { terminal: { columns: 80, rows: 24 } } });
          expect((await vmRender(vm, "p")).result).toEqual({ root: { kind: "text", text: "a:hi" } });
        } finally { vm.dispose(); }
      }));
    } finally { rmSync(dir, { recursive: true, force: true }); }
  });

  test("bundles relative imports, denies runtime imports, caps WASM memory, and rejects unsettled promises", async () => {
    const [failed, vm] = await Promise.all([
      bundleExtension(fixture("node-import.ts")).then(() => undefined, (e: unknown) => e),
      probeVm(),
    ]);
    expect(failed).toBeInstanceOf(ExtensionBuildError);
    expect(String(failed)).toContain('cannot import "node:fs"');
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
    const calls: string[] = [];
    const [runaway, fsVm, errVm] = await Promise.all([
      probeVm(undefined, 80),
      probeVm(async (method, params) => { calls.push(`${method} ${String(params.path)}`); await Bun.sleep(130); return { text: "file body" }; }, 80),
      probeVm(async () => { throw new Error("outside the Project roots"); }),
    ]);
    try {
      const started = Date.now();
      expect((await vmRender(runaway, "loop")).error).toEqual({ code: VM_STOPPED_ERROR_CODE, message: "extension exceeded its 80 ms limit" });
      expect(Date.now() - started).toBeLessThan(2_000);
      expect((await vmRender(runaway, "probe")).error?.code).toBe(VM_STOPPED_ERROR_CODE);

      expect((await vmRender(fsVm, "read")).result).toEqual({ root: { kind: "text", text: "read:file body" } });
      expect(calls).toEqual(["fs/read notes.md"]);

      expect((await vmRender(errVm, "read")).result).toEqual({ root: { kind: "text", text: "error:outside the Project roots" } });
    } finally { runaway.dispose(); fsVm.dispose(); errVm.dispose(); }
  });
});

describe("shared host (VM & JIT)", () => {
  test.concurrent("loads/unloads VM and JIT extensions, isolates bundle errors, relays api.fs, and attributes stderr logs", async () => {
    const asked: string[] = [];
    const h = spawnHost(async (method, params) => { asked.push(`${method} ${String(params.ext)} ${String(params.path)}`); return { text: "body" }; });
    try {
      expect(await h.load("broken", "node-import.ts")).toContain('cannot import "node:fs"');
      expect(await Promise.all([
        h.load("hello-vm", "hello.ts", [], false),
        h.load("unload-vm", "hello.ts", [], false),
        h.load("reader-vm", "busy.ts", ["fs.read"], false),
        h.load("escape-vm", "escape.ts", [], false),
        h.load("hello-jit", "hello.ts", [], true),
        h.load("reader-jit", "busy.ts", ["fs.read"], true),
        h.load("escape-jit", "escape.ts", [], true),
      ])).toEqual([undefined, undefined, undefined, undefined, undefined, undefined, undefined]);

      for (const mode of ["vm", "jit"] as const) {
        expect((await h.render(`hello-${mode}`, "hello")).result).toEqual({ root: { kind: "text", text: "hello ?" } });
        expect((await h.render(`reader-${mode}`, "read")).result).toEqual({ root: { kind: "text", text: "read:body" } });
        const esc = (await h.render(`escape-${mode}`, "probe")).result as { root: { text: string } };
        expect(JSON.parse(esc.root.text)).toEqual({ ambient: [], escapes: [], dynamicImport: "refused" });
      }
      expect(asked.sort()).toEqual(["fs/read reader-jit notes.md", "fs/read reader-vm notes.md"]);

      expect((await h.request("host/unload", { ext: "unload-vm" })).result).toBeNull();
      expect((await h.call("unload-vm", "tui/render", { surface: { kind: "panel", id: "hello" }, width: 20, height: 2 })).error?.message).toBe("extension not loaded: unload-vm");
      expect((await h.render("hello-vm", "hello")).result).toBeDefined();

      h.child.stdin.end();
      expect(await h.child.exited).toBe(0);
      const stderr = await new Response(h.child.stderr).text();
      expect(stderr).toContain(JSON.stringify({ ext: "hello-vm", line: "activated" }));
      expect(stderr).toContain(JSON.stringify({ ext: "hello-jit", line: "activated" }));
    } finally { h.child.kill(); }
  }, { timeout: 15_000 });

  test.concurrent("JIT deadline stops only spinning extension and pauses during api.fs wait", async () => {
    const h = spawnHost(async () => { await Bun.sleep(150); return { text: "late" }; });
    try {
      expect(await Promise.all([
        h.load("spinner", "busy.ts", [], true, 100),
        h.load("other", "busy.ts", [], true, 100),
        h.load("reader", "busy.ts", ["fs.read"], true, 100),
      ])).toEqual([undefined, undefined, undefined]);
      const spinning = h.render("spinner", "spin");
      expect((await h.render("other", "fast")).result).toEqual({ root: { kind: "text", text: "fast" } });
      expect((await spinning).error).toEqual({ code: VM_STOPPED_ERROR_CODE, message: "extension exceeded its 100 ms limit" });
      expect((await h.render("spinner", "fast")).error?.code).toBe(VM_STOPPED_ERROR_CODE);
      expect((await h.render("reader", "read")).result).toEqual({ root: { kind: "text", text: "read:late" } });
      expect(await h.load("spinner", "busy.ts", [], true, 100)).toBeUndefined();
      expect((await h.render("spinner", "fast")).result).toEqual({ root: { kind: "text", text: "fast" } });
    } finally { h.child.kill(); }
  }, { timeout: 15_000 });

  test.concurrent("v2 host bridge relays bundle/api & extension_state/read without ext spoofing (VM and JIT) and caches bundles", async () => {
    const dir = mkdtempSync(join(tmpdir(), "hya-sdk-bundle-cache-"));
    const asked: { method: string; params: Record<string, unknown> }[] = [];
    const h = spawnHost(async (method, params) => {
      asked.push({ method, params });
      return method === "bundle/api" ? { ok: true, seenExt: params.ext } : { state: { stage: "running" } };
    });
    try {
      const perms = ["tui.panel", "tui.bundle_api", "tui.extension_state.read", "tui.transcript.embed"];
      const [, , first] = await Promise.all([
        h.load("hya/workflow", "v2-host.ts", perms, false),
        h.load("hya/workflow-jit", "v2-host.ts", perms, true),
        h.request("host/load", { ext: "cached-jit", entry: fixture("hello.ts"), extensionDir: fixture("."), permissions: [], jit: true, returnBundled: true }),
      ]);
      for (const extId of ["hya/workflow", "hya/workflow-jit"] as const) {
        const rendered = await h.call(extId, "tui/render", { surface: { kind: "pane", id: "detail", instance: "hysec_sub_7" }, width: 44, height: 20, now: 0 });
        expect(rendered.result).toEqual({
          root: {
            kind: "column",
            children: [
              { kind: "text", text: JSON.stringify({ bundleId: extId, apiReply: { ok: true, seenExt: extId }, state: { stage: "running" } }) },
              { type: "transcript", sessionId: "hysec_sub_7", follow: true },
            ],
          },
        });
        expect((await h.render(extId, "spoof")).result).toEqual({ root: { kind: "text", text: JSON.stringify({ ok: true, seenExt: extId }) } });
      }
      expect(asked.every((e) => e.params.ext === "hya/workflow" || e.params.ext === "hya/workflow-jit")).toBe(true);
      expect(asked.some((e) => e.params.ext === "victim/bundle")).toBe(false);

      const bundled = (first.result as { bundled?: string } | undefined)?.bundled;
      expect(typeof bundled).toBe("string");
      const cachedFile = join(dir, "cached.js");
      writeFileSync(cachedFile, bundled!);
      const [second, third] = await Promise.all([
        h.request("host/load", { ext: "from-cache", entry: join(dir, "nonexistent.ts"), bundledPath: cachedFile, permissions: [], jit: true }),
        h.request("host/load", { ext: "from-cache", entry: join(dir, "nonexistent.ts"), bundledPath: cachedFile, permissions: [], jit: true }),
      ]);
      expect(second.error).toBeUndefined();
      expect(third.error).toBeUndefined();
      await h.call("from-cache", "tui/initialize", { api_version: 2, sdk_version: "2.0.0", extension_id: "from-cache", permissions: [] });
      await h.call("from-cache", "tui/activate", { context: { terminal: { columns: 80, rows: 24 } } });
      expect((await h.render("from-cache", "hello")).result).toEqual({ root: { kind: "text", text: "hello ?" } });
    } finally { h.child.kill(); rmSync(dir, { recursive: true, force: true }); }
  }, { timeout: 15_000 });
});
