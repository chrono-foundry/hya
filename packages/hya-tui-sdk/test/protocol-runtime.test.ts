import { describe, expect, test } from "bun:test";
import {
  BUNDLE_API_METHODS, PANE_SLOTS, TUI_EXTENSION_API_VERSION, TUI_EXTENSION_PERMISSIONS,
  TUI_EXTENSION_SDK_MAJOR, TUI_EXTENSION_SDK_VERSION, TuiExtensionRunner,
  asRecord, buildBundleApiUrlPath, checkBundleConfinement, defineTuiExtension, encodeFrame,
  isTranscriptNode, parseFrame, transcriptNode, unwrapToolOutput, validateBundleApiPath,
  validateHostCommand, validateTranscriptNode, type HostCommand, type JsonValue, type RpcEnvelope,
} from "../src/index";

let nextId = 0;
const call = async (runner: TuiExtensionRunner, method: string, params: unknown = {}) =>
  await runner.handle({ jsonrpc: "2.0", id: ++nextId, method, params } as RpcEnvelope) as { result?: { readonly [k: string]: unknown } | null; error?: { message: string } };
const context = { terminal: { columns: 120, rows: 40 }, git: { branch: "main", dirty: 2, ahead: 0, behind: 0 } };

describe("protocol & wire contract", () => {
  test("v2 constants, frame round-trip (pane/command/transcript), and malformed envelope rejection", () => {
    expect(TUI_EXTENSION_API_VERSION).toBe(2);
    expect(TUI_EXTENSION_SDK_MAJOR).toBe(2);
    expect(TUI_EXTENSION_SDK_VERSION).toBe("2.1.0");
    expect(TUI_EXTENSION_PERMISSIONS).toEqual(expect.arrayContaining(["tui.bundle_api", "tui.extension_state.read", "tui.transcript.embed"]));
    expect(BUNDLE_API_METHODS).toEqual(["GET", "POST", "PUT", "PATCH", "DELETE"]);
    expect(PANE_SLOTS).toEqual(["left", "right", "top", "bottom", "main", "overlay"]);

    const node = transcriptNode("hysec_sub_42", { follow: true, maxMessages: 100, compact: true });
    expect(node).toEqual({ type: "transcript", sessionId: "hysec_sub_42", follow: true, maxMessages: 100, compact: true });
    expect(isTranscriptNode(node)).toBe(true);
    expect(isTranscriptNode({ kind: "text", text: "plain" })).toBe(false);

    const frames = [
      { jsonrpc: "2.0" as const, id: 7, method: "tui/render" as const, params: { surface: { kind: "pane" as const, id: "subagent-viewer", instance: "hysec_child_1" }, width: 80, height: 24, now: 1000 } },
      { jsonrpc: "2.0" as const, id: 8, method: "tui/command" as const, params: { name: "workflows", args: "active", raw: "/workflows active" } },
      { jsonrpc: "2.0" as const, id: "r1", result: { root: { kind: "column" as const, children: [{ kind: "text" as const, text: "hello" }, node] } } },
    ];
    for (const f of frames) expect(parseFrame(encodeFrame(f).trim())).toEqual({ ok: true, frame: f as unknown as RpcEnvelope });
    expect(parseFrame('{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"bad"}}').ok).toBe(true);
    expect(parseFrame('{"jsonrpc":"1.0","id":1,"result":null}').ok).toBe(false);
    expect(parseFrame('{"jsonrpc":"2.0","id":1,"method":"tui/render"}').ok).toBe(false);

    // Deep (>32-level) JSON-RPC payloads pass encodeFrame/parseFrame (render-tree maxDepth applies only to render trees).
    let deepPayload: JsonValue = { leaf: "ok" };
    for (let i = 0; i < 40; i++) deepPayload = { nested: deepPayload };
    const deepFrame: RpcEnvelope = { jsonrpc: "2.0", id: 99, method: "tui/context", params: { context: { extension_state: { b: deepPayload } } } };
    expect(parseFrame(encodeFrame(deepFrame).trim())).toEqual({ ok: true, frame: deepFrame });

    // Inherited Object.prototype property names must be rejected as host commands.
    for (const protoName of ["toString", "constructor", "__proto__", "valueOf"]) {
      expect(typeof validateHostCommand({ command: protoName, name: "n" })).toBe("string");
      expect(validateHostCommand({ command: protoName, name: "n" })).toBe(`unknown command ${protoName}`);
    }

    // Compile-time check: every public HostCommand is an individually extractable union member.
    type AssertNotNever<T> = [T] extends [never] ? never : T;
    const _hostCommandExtractChecks: [
      AssertNotNever<Extract<HostCommand, { command: "session.open" }>>,
      AssertNotNever<Extract<HostCommand, { command: "session.menu" }>>,
      AssertNotNever<Extract<HostCommand, { command: "session.new_temporary" }>>,
      AssertNotNever<Extract<HostCommand, { command: "project.switch" }>>,
      AssertNotNever<Extract<HostCommand, { command: "project.menu" }>>,
      AssertNotNever<Extract<HostCommand, { command: "project.delete" }>>,
      AssertNotNever<Extract<HostCommand, { command: "project.create" }>>,
      AssertNotNever<Extract<HostCommand, { command: "project.rename" }>>,
      AssertNotNever<Extract<HostCommand, { command: "project.set_roots" }>>,
      AssertNotNever<Extract<HostCommand, { command: "fs.complete" }>>,
      AssertNotNever<Extract<HostCommand, { command: "bundle.api" }>>,
      AssertNotNever<Extract<HostCommand, { command: "pane.open" }>>,
      AssertNotNever<Extract<HostCommand, { command: "pane.pin" }>>,
      AssertNotNever<Extract<HostCommand, { command: "pane.close" }>>,
      AssertNotNever<Extract<HostCommand, { command: "pane.focus" }>>,
      AssertNotNever<Extract<HostCommand, { command: "ui.release" }>>,
      AssertNotNever<Extract<HostCommand, { command: "ui.close" }>>,
      AssertNotNever<Extract<HostCommand, { command: "ui.open" }>>,
    ] = [
      { command: "session.open", id: "s1" },
      { command: "session.menu", id: "s1" },
      { command: "session.new_temporary" },
      { command: "project.switch", id: "p1" },
      { command: "project.menu", id: "p1" },
      { command: "project.delete", id: "p1" },
      { command: "project.create", name: "p", roots: ["/w"] },
      { command: "project.rename", id: "p1", name: "q" },
      { command: "project.set_roots", id: "p1", roots: ["/w"] },
      { command: "fs.complete", input: "/", token: "t1" },
      { command: "bundle.api", method: "GET", path: "/x" },
      { command: "pane.open", pane: "p1" },
      { command: "pane.pin", pane: "p1" },
      { command: "pane.close", pane: "p1" },
      { command: "pane.focus", pane: "p1" },
      { command: "ui.release" },
      { command: "ui.close" },
      { command: "ui.open" },
    ];
    expect(_hostCommandExtractChecks).toHaveLength(18);
  });

  test("bundle-ID confinement, bundle.api path/URL builder, and transcript node validation", () => {
    expect(checkBundleConfinement("hya/workflow", undefined, "bundle_api")).toEqual({ ok: true, bundleId: "hya/workflow" });
    expect(checkBundleConfinement("hya/workflow", "hya/workflow", "bundle_api")).toEqual({ ok: true, bundleId: "hya/workflow" });
    for (const cap of ["bundle_api", "extension_state"] as const) {
      const denied = checkBundleConfinement("hya/workflow", "hya/multi-agent", cap);
      expect(denied.ok).toBe(false);
      if (!denied.ok) expect(denied.error).toContain("confined to bundle hya/workflow");
    }
    expect(checkBundleConfinement("hya/workflow", "hya/multi-agent", "bundle_api", ["hya/multi-agent"])).toEqual({ ok: true, bundleId: "hya/multi-agent" });
    expect(checkBundleConfinement("hya/workflow", "hya/multi-agent", "extension_state", (t) => t === "hya/multi-agent")).toEqual({ ok: true, bundleId: "hya/multi-agent" });
    expect(checkBundleConfinement("", "hya/workflow", "bundle_api").ok).toBe(false);
    expect(checkBundleConfinement("hya/workflow", "../escape", "bundle_api").ok).toBe(false);

    expect(validateBundleApiPath("/runs/42")).toEqual({ ok: true, path: "/runs/42" });
    expect(validateBundleApiPath("/")).toEqual({ ok: true, path: "/" });
    for (const bad of ["runs", "/../other/api/secret", "/runs/%2e%2e/secret", "/runs/%2fsecret", "/runs?x=1", "/runs#frag", "/runs\\evil", "/runs//double", "/runs/%ZZ"]) {
      expect(validateBundleApiPath(bad).ok).toBe(false);
    }
    expect(buildBundleApiUrlPath("hya/workflow", "/runs", { query: { status: "active", limit: "10" } })).toEqual({ ok: true, normalizedPath: "/runs", urlPath: "/v2/bundles/hya%2Fworkflow/api/runs?status=active&limit=10" });
    expect(buildBundleApiUrlPath("hya/multi-agent", "/members/1", { sessionId: "hysec_root_1" })).toEqual({ ok: true, normalizedPath: "/members/1", urlPath: "/v2/sessions/hysec_root_1/bundles/hya%2Fmulti-agent/members/1" });
    expect(buildBundleApiUrlPath("hya/multi-agent", "/members", { sessionId: "../bad" }).ok).toBe(false);

    expect(validateTranscriptNode({ type: "transcript", sessionId: "hysec_1" }, { allowed: false })).toContain("requires permission tui.transcript.embed");
    expect(validateTranscriptNode({ type: "transcript", sessionId: "hysec_1", follow: false, scrollOffset: 12, maxMessages: 50, compact: true }, { allowed: true })).toEqual({ type: "transcript", sessionId: "hysec_1", follow: false, scrollOffset: 12, maxMessages: 50, compact: true });
    expect(validateTranscriptNode({ kind: "transcript", sessionId: "hysec_2" }, { allowed: true })).toEqual({ type: "transcript", sessionId: "hysec_2" });
    expect(validateTranscriptNode({ type: "transcript", sessionId: "../bad" }, { allowed: true })).toContain("valid session id");
    expect(validateTranscriptNode({ type: "transcript", sessionId: "hysec_1", scrollOffset: -1 }, { allowed: true })).toContain("non-negative integer");
    expect(validateTranscriptNode({ type: "transcript", sessionId: "hysec_1", maxMessages: 0 }, { allowed: true })).toContain("1..1000");
    expect(validateTranscriptNode({ type: "transcript", sessionId: "hysec_1", extra: true }, { allowed: true })).toContain("unknown field");
  });
});

describe("extension runner v2", () => {
  test("reports contributions (panels, panes, commands, status, renderers, formatters, interceptors) and renders with context", async () => {
    const runner = new TuiExtensionRunner(defineTuiExtension({
      activate(api) {
        api.registerPanel({ id: "git", title: "Git", replaces: "todos", render: ({ context, width }) => `${context.git?.branch} ${width}` });
        api.registerPane({ id: "viewer", title: "Subagent", defaultSlot: "right", defaultSize: { width: "40%", minWidth: 32 }, pinnable: true, closable: true, render: ({ instance, params }) => ({ kind: "column", children: [{ kind: "text", text: `pane:${instance ?? "none"}:${JSON.stringify(params ?? null)}` }, transcriptNode(instance ?? "hysec_default", { follow: true })] }) });
        api.registerCommand({ name: "subagents", description: "Open the subagents pane", argumentHint: "[filter]", execute: ({ args }) => ({ notice: `opening ${args || "all"}`, commands: [{ command: "pane.open", pane: "viewer", instance: "hysec_child_1", slot: "right", params: { filter: args } }] }) });
        api.registerStatusItem({ id: "branch", label: "Branch", render: ({ context }) => context.git?.branch });
        api.registerRenderer({ id: "compact", target: "tool_call", mode: "replace", priority: 5, render: (input) => input.status === "error" ? null : { kind: "text", text: input.tool } });
        api.registerFormatter({ id: "upper", format: ({ text }) => text.toUpperCase() });
        api.registerInterceptor({ id: "guard", target: "submit", intercept: ({ text }) => text.includes("secret") ? { decision: "block", message: "no secrets" } : undefined });
        api.onContext((next) => next.git?.branch !== "main");
      },
    }));
    expect((await call(runner, "tui/initialize", { api_version: 2, sdk_version: "2.0.0", extension_id: "hya/multi-agent", permissions: [] })).result).toEqual({ api_version: 2, sdk_version: "2.1.0" });
    expect((await call(runner, "tui/activate", { context })).result?.contributions).toEqual({
      panels: [{ id: "git", title: "Git", placement: "sidebar", replaces: "todos" }],
      panes: [{ id: "viewer", title: "Subagent", default_slot: "right", default_size: { width: "40%", min_width: 32 }, pinnable: true, closable: true }],
      commands: [{ name: "subagents", description: "Open the subagents pane", argument_hint: "[filter]" }],
      status_items: [{ id: "branch", label: "Branch", priority: 7 }],
      renderers: [{ id: "compact", target: "tool_call", mode: "replace", priority: 5 }],
      formatters: [{ id: "upper", priority: 0 }],
      interceptors: [{ id: "guard", target: "submit", priority: 0 }],
    });
    expect((await call(runner, "tui/render", { surface: { kind: "panel", id: "git" }, width: 30, height: 5 })).result).toEqual({ root: { kind: "text", text: "main 30" } });
    expect((await call(runner, "tui/render", { surface: { kind: "pane", id: "viewer", instance: "hysec_c1" }, width: 50, height: 20, input: { filter: "busy" } })).result).toEqual({ root: { kind: "column", children: [{ kind: "text", text: 'pane:hysec_c1:{"filter":"busy"}' }, { type: "transcript", sessionId: "hysec_c1", follow: true }] } });
    expect((await call(runner, "tui/command", { name: "subagents", args: "busy", raw: "/subagents busy" })).result).toEqual({ invalidate: true, notice: "opening busy", commands: [{ command: "pane.open", pane: "viewer", instance: "hysec_child_1", slot: "right", params: { filter: "busy" } }] });
    expect((await call(runner, "tui/context", { context: { ...context, git: { ...context.git, branch: "main" } } })).result).toEqual({ invalidate: false });
    expect((await call(runner, "tui/context", { context: { ...context, git: { ...context.git, branch: "dev" } } })).result).toEqual({ invalidate: true });
    expect((await call(runner, "tui/render", { surface: { kind: "status", id: "branch" }, width: 0, height: 0 })).result).toEqual({ root: { kind: "text", text: "dev" } });
    expect((await call(runner, "tui/render", { surface: { kind: "renderer", id: "compact" }, width: 80, height: 0, input: { id: "t1", tool: "bash", status: "error", summary: "ls" } })).result).toEqual({ root: null });
    expect((await call(runner, "tui/format", { formatter: "upper", input: { value: null, text: "ok" }, width: 80 })).result).toEqual({ text: "OK" });
    expect((await call(runner, "tui/intercept", { interceptor: "guard", input: { text: "hi" } })).result).toEqual({ decision: "continue" });
    expect((await call(runner, "tui/intercept", { interceptor: "guard", input: { text: "a secret" } })).result).toEqual({ decision: "block", message: "no secrets" });
  });

  test("rejects invalid/late registrations, missing init, unsupported api_version, and reports handler errors", async () => {
    let later: (() => void) | undefined;
    const runner = new TuiExtensionRunner({
      activate(api) {
        expect(() => api.registerRenderer({ id: "c", target: "composer", mode: "replace" as "decorate", render: () => null })).toThrow("only be decorated");
        expect(() => api.registerPanel({ id: "Bad Id", title: "x", render: () => null })).toThrow("invalid panel id");
        expect(() => api.registerPane({ id: "p1", title: "P", defaultSlot: "bogus" as "right", render: () => null })).toThrow("invalid defaultSlot");
        expect(() => api.registerPane({ id: "p2", title: "P", defaultSize: { width: "120%" }, render: () => null })).toThrow("percentage string");
        expect(() => api.registerCommand({ name: "skill:hijack", description: "bad", execute: () => undefined })).toThrow("skill: prefix is reserved");
        expect(() => api.registerCommand({ name: "Bad Cmd", description: "bad", execute: () => undefined })).toThrow("invalid command name");
        expect(() => api.registerCommand({ name: "empty", description: "   ", execute: () => undefined })).toThrow("description must be 1-160");
        api.registerPanel({ id: "p", title: "P", render: () => null });
        expect(() => api.registerPanel({ id: "p", title: "P", render: () => null })).toThrow("duplicate");
        api.registerCommand({ name: "ok", description: "ok", execute: () => undefined });
        expect(() => api.registerCommand({ name: "ok", description: "dup", execute: () => undefined })).toThrow("duplicate command");
        later = () => api.registerStatusItem({ id: "s", label: "S", render: () => "x" });
      },
    });
    await call(runner, "tui/initialize", { api_version: 2, extension_id: "acme/test", permissions: [] });
    await call(runner, "tui/activate", { context });
    expect(later).toThrow("while activate runs");

    const failing = new TuiExtensionRunner({ activate: () => { throw new Error("boom"); } });
    expect((await call(failing, "tui/activate", { context })).error?.message).toBe("initialize is required first");
    for (const v of [1, 3]) expect((await call(failing, "tui/initialize", { api_version: v })).error?.message).toContain("unsupported api_version");
    await call(failing, "tui/initialize", { api_version: 2 });
    expect((await call(failing, "tui/activate", { context })).error?.message).toBe("boom");
  });

  test("enforces permissions, bundle-ID confinement, and authorized_bundles on bundleApi & extensionState", async () => {
    const calls: { method: string; params: Record<string, unknown> }[] = [];
    const probe = (extId: string, perms: string[], auth?: string[], target?: string) => {
      const r = new TuiExtensionRunner(defineTuiExtension({
        activate(api) {
          api.registerPanel({
            id: "probe", title: "Probe",
            render: async () => {
              const run = async (fn: () => unknown) => { try { return await fn(); } catch (e) { return `err:${(e as Error).message}`; } };
              return JSON.stringify({
                bundleId: api.bundleId,
                ownGet: await run(() => api.extensionState.get(target)),
                ownRead: await run(() => api.extensionState.read({ sessionId: "hysec_sub", ...(target ? { bundleId: target } : {}) })),
                apiPost: await run(() => api.bundleApi.post("/runs", { step: 1 }, { query: { dry: "true" }, ...(target ? { bundleId: target } : {}) })),
                crossApi: await run(() => api.bundleApi.get("/secret", { bundleId: "hya/other" })),
                crossState: await run(() => api.extensionState.get("hya/other")),
                traversal: await run(() => api.bundleApi.get("/../other/api/secret")),
              });
            },
          });
        },
      }), async (method, params) => { calls.push({ method, params }); return method === "bundle/api" ? { ok: true } : { state: { count: 9 } }; });
      return (async () => {
        await call(r, "tui/initialize", { api_version: 2, sdk_version: "2.0.0", extension_id: extId, permissions: perms, ...(auth ? { authorized_bundles: auth } : {}) });
        await call(r, "tui/activate", { context: { ...context, extension_state: { "hya/workflow": { count: 3 }, "hya/multi-agent": { active: 2 } } } });
        const out = await call(r, "tui/render", { surface: { kind: "panel", id: "probe" }, width: 80, height: 10 });
        return JSON.parse((out.result?.root as { text: string }).text);
      })();
    };

    const allowed = await probe("hya/workflow", ["tui.panel", "tui.bundle_api", "tui.extension_state.read"]);
    expect(allowed).toMatchObject({ bundleId: "hya/workflow", ownGet: { count: 3 }, ownRead: { count: 9 }, apiPost: { ok: true } });
    expect(allowed.crossApi).toContain("confined to bundle hya/workflow");
    expect(allowed.crossState).toContain("confined to bundle hya/workflow");
    expect(allowed.traversal).toContain("traversal");
    expect(calls).toEqual([
      { method: "extension_state/read", params: { bundleId: "hya/workflow", sessionId: "hysec_sub" } },
      { method: "bundle/api", params: { method: "POST", path: "/runs", bundleId: "hya/workflow", body: { step: 1 }, query: { dry: "true" } } },
    ]);

    const denied = await probe("hya/workflow", ["tui.panel"]);
    expect(denied).toMatchObject({ ownGet: "err:missing permission tui.extension_state.read", ownRead: "err:missing permission tui.extension_state.read", apiPost: "err:missing permission tui.bundle_api" });

    const cross = await probe("hya/dashboard", ["tui.panel", "tui.bundle_api", "tui.extension_state.read"], ["hya/multi-agent"], "hya/multi-agent");
    expect(cross).toMatchObject({ ownGet: { active: 2 }, ownRead: { count: 9 }, apiPost: { ok: true } });
  });

  test("maps action/key/command_result for panels/panes/commands and tool payload helpers", async () => {
    const seen: string[] = [];
    const runner = new TuiExtensionRunner(defineTuiExtension({
      activate(api) {
        api.registerPanel({ id: "events", title: "Events", onKey: (k) => { seen.push(`key:${k.name}`); }, onResult: (v) => ({ commands: [{ command: "ui.release" }], invalidate: false, notice: v.ok ? "done" : v.error ?? "failed" }), onAction: (a) => a.name === "string" ? "clicked" : { invalidate: false }, render: ({ now }) => { seen.push(`now:${now}`); return "ok"; } });
        api.registerPane({ id: "live", title: "Live", onKey: (k, _c, m) => { seen.push(`pane-key:${m?.instance}:${k.name}`); return { commands: [{ command: "pane.pin", pane: "live", ...(m?.instance ? { instance: m.instance } : {}), pinned: true }] }; }, onAction: (a, _c, m) => { seen.push(`pane-action:${m?.instance}:${a.name}`); return "pane-clicked"; }, onResult: (v, _c, m) => { seen.push(`pane-result:${m?.instance}:${v.token}`); return { invalidate: false }; }, render: () => "live" });
        api.registerCommand({ name: "ping", description: "Ping backend", execute: () => ({ commands: [{ command: "bundle.api", method: "GET", path: "/ping", token: "t-ping" }] }), onResult: (r) => `ping:${r.ok}` });
      },
    }));
    await call(runner, "tui/initialize", { api_version: 2, sdk_version: "2.0.0", extension_id: "acme/events", permissions: [] });
    await call(runner, "tui/activate", { context });
    expect((await call(runner, "tui/render", { surface: { kind: "panel", id: "events" }, width: 1, height: 1, now: 123 })).result).toEqual({ root: { kind: "text", text: "ok" } });
    expect((await call(runner, "tui/action", { surface: { kind: "panel", id: "events" }, action: { name: "string", data: null, button: "left" } })).result).toEqual({ invalidate: true, notice: "clicked" });
    expect((await call(runner, "tui/action", { surface: { kind: "panel", id: "events" }, action: { name: "object", data: null, button: "right" } })).result).toEqual({ invalidate: false });
    expect((await call(runner, "tui/key", { surface: { kind: "panel", id: "events" }, key: { name: "up", sequence: "\u001b[A", ctrl: false, shift: false, meta: false } })).result).toEqual({ invalidate: true });
    expect((await call(runner, "tui/command_result", { surface: { kind: "panel", id: "events" }, result: { token: "x", ok: true } })).result).toEqual({ invalidate: false, notice: "done", commands: [{ command: "ui.release" }] });
    expect((await call(runner, "tui/key", { surface: { kind: "pane", id: "live", instance: "i1" }, key: { name: "p", sequence: "p", ctrl: false, shift: false, meta: false } })).result).toEqual({ invalidate: true, commands: [{ command: "pane.pin", pane: "live", instance: "i1", pinned: true }] });
    expect((await call(runner, "tui/action", { surface: { kind: "pane", id: "live", instance: "i1" }, action: { name: "select", data: null, button: "left" } })).result).toEqual({ invalidate: true, notice: "pane-clicked" });
    expect((await call(runner, "tui/command_result", { surface: { kind: "pane", id: "live", instance: "i1" }, result: { token: "tok1", ok: true } })).result).toEqual({ invalidate: false });
    expect((await call(runner, "tui/command_result", { surface: { kind: "command", id: "ping" }, result: { token: "t-ping", ok: true } })).result).toEqual({ invalidate: true, notice: "ping:true" });
    expect(seen).toEqual(["now:123", "key:up", "pane-key:i1:p", "pane-action:i1:select", "pane-result:i1:tok1"]);

    const obj = { channel: "#general", count: 2 };
    expect(asRecord(obj)).toBe(obj);
    for (const v of [null, undefined, "text", 42, [1, 2]]) expect(asRecord(v)).toEqual({});
    expect(unwrapToolOutput({ output: "hello", metadata: { ok: true } })).toBe("hello");
    expect(unwrapToolOutput({ output: null })).toBeNull();
    expect(unwrapToolOutput({ output: undefined, other: 1 })).toEqual({ output: undefined, other: 1 });
    expect(unwrapToolOutput("plain text")).toBe("plain text");
  });
});
