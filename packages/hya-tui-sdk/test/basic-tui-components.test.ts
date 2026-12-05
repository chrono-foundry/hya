import { beforeAll, expect, test } from "bun:test";
import { join } from "node:path";
import { ExtensionVm, bundleExtension } from "../src/host";
import type { CommandResult, ExtensionContext, HostCommand, KeyEvent, RenderNode, TuiMethod, TuiMethodMap } from "../src/index";

const entry = join(import.meta.dir, "../../hya-tui/test/fixtures/registry-bundles/basic-tui-components/tui/main.ts");
let script = "";
beforeAll(async () => { script = await bundleExtension(entry); });

type Session = NonNullable<ExtensionContext["sessions"]>["items"][number];
const session = (id: string, extra: Partial<Session> = {}): Session => ({ id, title: id.toUpperCase(), agent: "build", temporary: false, archived: false, busy: false, waiting: false, created: 0, ...extra });
const status: NonNullable<ExtensionContext["status"]> = {
  ready: true, mode: { text: "manual", tone: "strong" },
  session: { id: "s1", title: "Work", agent: "build", model: "acme/m1:high", modelShort: "m1:high", messages: 3, workdir: "/home/me/work", context: { percent: 42, tokens: 42_000, limit: 100_000 }, tokens: 1234 },
  branch: "main", items: [], server: "127.0.0.1:8080", versions: { tui: "0.44.6", backend: "0.45.3" }, connection: "connected",
};
const base: ExtensionContext = {
  terminal: { columns: 120, rows: 40 },
  sessions: { ready: true, selected: "b", items: [session("a", { created: 1, members: [{ child: "b", handle: "hya-scout-skade" }] }), session("b", { parent: "a", created: 2, busy: true }), session("c", { created: 3, waiting: true }), session("t", { created: 4, temporary: true })] },
  projects: { ready: true, active: "p1", items: [{ id: "p1", name: "One", roots: ["/one"], busy: false, sessionCount: 2 }, { id: "p2", name: "Two", roots: ["/two"], busy: true, sessionCount: 0 }] },
  todos: [{ status: "pending", content: "plan" }, { status: "in_progress", content: "build" }, { status: "blocked", content: "wait" }, { status: "completed", content: "ship" }],
  status,
};

async function open(context: ExtensionContext = base) {
  const vm = await ExtensionVm.create(script); let id = 0;
  const call = async <M extends TuiMethod>(method: M, params: TuiMethodMap[M]["params"]): Promise<TuiMethodMap[M]["result"]> => {
    const r: { result?: TuiMethodMap[M]["result"]; error?: { message: string } } = JSON.parse(await vm.handle(JSON.stringify({ jsonrpc: "2.0", id: ++id, method, params }), id));
    if (r.error || r.result === undefined) throw new Error(r.error?.message ?? `${method}: no result`);
    return r.result;
  };
  await call("tui/initialize", { api_version: 2, sdk_version: "2.0.0", extension_id: "hya/basic-tui-components", permissions: [] });
  await call("tui/activate", { context });
  const surface = (panel: string) => ({ kind: "panel" as const, id: panel });
  return {
    vm,
    context: (next: ExtensionContext) => call("tui/context", { context: next }),
    render: (panel: string, width = 40, height = 20, now = 0) => call("tui/render", { surface: surface(panel), width, height, now }).then((v) => v.root),
    key: (panel: string, name: string, extra: Partial<KeyEvent> = {}) => call("tui/key", { surface: surface(panel), key: { name, sequence: name.length === 1 ? name : "", ctrl: false, shift: false, meta: false, ...extra } }),
    type: async (panel: string, input: string) => { for (const c of input) await call("tui/key", { surface: surface(panel), key: { name: c, sequence: c, ctrl: false, shift: false, meta: false } }); },
    result: (panel: string, result: CommandResult) => call("tui/command_result", { surface: surface(panel), result }),
    action: (panel: string, data: { id: string }, button: "left" | "right" = "left") => call("tui/action", { surface: surface(panel), action: { name: "switch", data, button } }),
  };
}
const lines = (n: RenderNode | null | undefined): string[] => !n ? [] : n.kind === "text" ? [n.text] : n.kind === "row" ? [n.children.map((c: RenderNode) => c.kind === "text" ? c.text : "").join("")] : n.kind === "column" || n.kind === "box" ? n.children.flatMap(lines) : [];
const texts = (n: RenderNode | null | undefined): { text: string; color?: string }[] => !n ? [] : n.kind === "text" ? [{ text: n.text, ...(n.style?.color ? { color: n.style.color } : {}) }] : "children" in n ? n.children.flatMap(texts) : [];
const tokenOf = (cmds: readonly HostCommand[] | undefined) => { const c = cmds?.find((x) => "token" in x); return c && "token" in c && c.token ? c.token : ""; };

test("Sessions panel: numbering, handles, markers, loading state, click/right-click & open error", async () => {
  const panel = await open();
  expect(lines(await panel.render("sessions", 30))).toEqual(["  1. A", "   build", "▸  ↳ 1.1 hya-scout-skade · ru…", "──────────────────────────────", "  2. C", "   build · ◌ waiting", "— Temporary —", "──────────────────────────────", "  3. T", "   build"]);
  expect((await panel.action("sessions", { id: "b" })).commands).toEqual([{ command: "session.open", id: "b", token: "open" }]);
  expect((await panel.action("sessions", { id: "b" }, "right")).commands).toEqual([{ command: "session.menu", id: "b" }]);
  expect((await panel.result("sessions", { token: "open", ok: false, error: "not_found: gone" })).notice).toBe("Open failed: not_found: gone");
  await panel.context({ ...base, sessions: { ready: false, items: [] } });
  expect(lines(await panel.render("sessions"))).toEqual(["Loading…"]);
  panel.vm.dispose();
});

test("Todos & Jobs panels: glyphs/colors, empty state, active turn, subagents, waiting sessions", async () => {
  const panel = await open({ ...base, session: { id: "a", title: "A", agent: "build", busy: true } });
  expect(lines(await panel.render("todos"))).toEqual(["○ plan", "◐ build", "✗ wait", "✓ ship"]);
  expect(texts(await panel.render("todos")).filter((_, i) => i % 2 === 0).map((n) => n.color)).toEqual(["muted", "activity", "warning", "success"]);
  expect(lines(await panel.render("jobs", 60))).toEqual(["● A · turn running", "↳ hya-scout-skade · running", "◌ C · waiting for input"]);
  expect((await panel.action("jobs", { id: "c" })).commands).toEqual([{ command: "session.open", id: "c", token: "open" }]);
  await panel.context({ ...base, todos: [] });
  expect(lines(await panel.render("todos"))).toEqual(["No todos yet"]);
  panel.vm.dispose();
});

test("Projects panel: rows, highlight, keyboard move/switch/release, right-click menu", async () => {
  const panel = await open();
  expect(lines(await panel.render("projects", 20))).toEqual(["▸   One (2)", "────────────────────", "  ● Two (0)"]);
  expect((await panel.key("projects", "down")).invalidate).toBe(true);
  expect(lines(await panel.render("projects", 20))[2]).toBe("▸ ● Two (0)");
  expect((await panel.key("projects", "return")).commands).toEqual([{ command: "ui.release" }, { command: "project.switch", id: "p2", token: "switch" }]);
  expect((await panel.key("projects", "escape")).commands).toEqual([{ command: "ui.release" }]);
  expect((await panel.action("projects", { id: "p1" }, "right")).commands).toEqual([{ command: "project.menu", id: "p1" }]);
  panel.vm.dispose();
});

test("Project view: create with clock spinner, Tab fs.complete, delete/switch errors, refresh error", async () => {
  const panel = await open();
  expect(lines(await panel.render("project-view", 60, 30)).at(-1)).toContain("n new");
  await panel.key("project-view", "n"); await panel.type("project-view", "New"); await panel.key("project-view", "return");
  await panel.type("project-view", "/wo");
  const complete = (await panel.key("project-view", "tab")).commands;
  expect(complete).toEqual([{ command: "fs.complete", input: "/wo", token: tokenOf(complete) }]);
  await panel.result("project-view", { token: tokenOf(complete), ok: true, value: { candidates: ["/work"], completion: "/work" } });
  expect(lines(await panel.render("project-view", 60, 30)).some((r) => r.startsWith("Root 1 (primary) /work▏"))).toBe(true);
  await panel.key("project-view", "return");
  const create = (await panel.key("project-view", "return")).commands;
  expect(create).toEqual([{ command: "project.create", name: "New", roots: ["/work"], token: tokenOf(create) }]);
  await panel.render("project-view", 60, 30, 10_000);
  expect(lines(await panel.render("project-view", 60, 30, 13_500))).toContain("⠴ Creating… 3s");
  await panel.result("project-view", { token: tokenOf(create), ok: true, value: { id: "p3", name: "New" } });
  await panel.context({ ...base, projects: { ...base.projects!, items: [...base.projects!.items, { id: "p3", name: "New", roots: ["/work"], busy: false }] } });
  expect(lines(await panel.render("project-view", 60, 30))).toContain("Created New");

  await panel.key("project-view", "d");
  const remove = (await panel.key("project-view", "return")).commands;
  expect(remove).toEqual([{ command: "project.delete", id: "p3", token: tokenOf(remove) }]);
  await panel.result("project-view", { token: tokenOf(remove), ok: false, error: "failed_precondition: a session is live" });
  expect(lines(await panel.render("project-view", 60, 30))).toContain("failed_precondition: a session is live");
  const switching = (await panel.key("project-view", "return")).commands;
  expect(switching).toEqual([{ command: "ui.close" }, { command: "project.switch", id: "p3", token: tokenOf(switching) }]);
  expect((await panel.result("project-view", { token: tokenOf(switching), ok: false, error: "unavailable: fetch failed" })).commands).toEqual([{ command: "ui.open" }]);
  expect(lines(await panel.render("project-view", 60, 30))).toContain("Switch failed: unavailable: fetch failed");
  await panel.context({ ...base, projects: { ...base.projects!, error: "unavailable: remote backend is offline" } });
  await panel.key("project-view", "escape");
  expect(lines(await panel.render("project-view", 60, 30))).toContain("Refresh failed: unavailable: remote backend is offline");
  panel.vm.dispose();
});

test("Context panel & Context line: ordered rows, occupancy tones (79%/80%/95%), priority truncation", async () => {
  const panel = await open();
  expect(texts(await panel.render("context", 40)).find((n) => n.text === "Work")?.color).toBe("fg");
  expect(lines(await panel.render("context", 40))).toEqual(["Mode     manual", "Session  Work", "Agent    build", "Model    acme/m1:high", "Messages 3", "Context  42% · 42k/100k", "Tokens   1.2k", "Dir      /home/me/work", "Branch   main", "Server   127.0.0.1:8080", "Version  0.44.6/0.45.3"]);
  const tone = async (percent: number) => {
    await panel.context({ ...base, status: { ...status, session: { ...status.session!, context: { percent, tokens: percent * 1000, limit: 100_000 } } } });
    return texts(await panel.render("context", 40)).find((n) => n.text.startsWith(`${percent}%`))?.color;
  };
  expect([await tone(79), await tone(80), await tone(95)]).toEqual(["fg", "warning", "error"]);
  await panel.context(base);
  expect(lines(await panel.render("context-line", 200, 1))).toEqual(["mode manual · Work · 0.44.6/0.45.3 · m1:high · ctx 42% · build · 1.2k tok · /home/me/work · ⎇ main · 3 msgs · 127.0.0.1:8080"]);
  expect(lines(await panel.render("context-line", 30, 1))).toEqual(["mode manual · Work · m1:high"]);
  panel.vm.dispose();
});
