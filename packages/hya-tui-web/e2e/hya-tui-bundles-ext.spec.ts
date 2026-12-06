// Real-process integration for bundle TUI extensions and `.hyabundle` packages.
import { execFileSync } from "node:child_process"
import { existsSync } from "node:fs"
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import { dirname, join } from "node:path"
import { fileURLToPath } from "node:url"
import type { Tui } from "./harness"
import { basicTuiComponents, expect, hyaBin, hyaTui, pollIntervals, test, textStep, wideViewport } from "./hya"

test.use({ preset: "workspace" })

const repo = fileURLToPath(new URL("../../..", import.meta.url))
const bundleFixture = join(import.meta.dirname, "fixtures", "bundle-panel.hyabundle")

function locateXtask(): string {
  const beside = join(dirname(hyaBin), process.platform === "win32" ? "xtask.exe" : "xtask")
  return existsSync(beside) ? beside : join(repo, "target/debug/xtask")
}

async function cellPoint(term: Tui, row: number, col: number): Promise<{ x: number; y: number }> {
  const box = await term.screenBox()
  const { cols, rows } = await term.size()
  return { x: box.x + ((col + 0.5) / cols) * box.width, y: box.y + ((row + 0.5) / rows) * box.height }
}

const projectBundleYaml = `kind: Bundle
schema_version: 2
identity: { id: e2e/tui-panel, version: 1.0.0, publisher: e2e }
assets:
  - { id: panel, path: tui/main.ts }
tui:
  api_version: 2
  entry: tui/main.ts
  sdk: "2.0.0"
  permissions: [tui.action, tui.panel, tui.render, tui.session.read, tui.status_item, tui.keys]
`

const projectBundleMain = `import { defineTuiExtension } from "@hya/tui-sdk"
export default defineTuiExtension({
  activate(api) {
    let clicks = 0, keys = 0
    api.registerPanel({
      id: "hello", title: "E2E Panel",
      render: ({ context }) => ({ kind: "column", children: [
        { kind: "box", title: "E2E_PASSIVE_NOTICE", border: true, children: [{ kind: "text", text: "Plain plugin facts" }] },
        { kind: "text", text: "E2E_EXTENSION_PANEL " + (context.session ? "with-session" : "no-session") },
        { kind: "text", text: "CLICKS " + clicks, action: { name: "click" } },
        { kind: "text", text: "KEYS " + keys },
      ] }),
      onAction: () => { clicks += 1 },
      onKey: () => { keys += 1 },
    })
    api.registerStatusItem({ id: "flag", label: "E2E", priority: 1, render: () => "E2E_STATUS" })
    api.registerRenderer({ id: "banner", target: "composer", render: () => ({ kind: "column", children: [{ kind: "text", text: "E2E_COMPOSER_BANNER" }, { kind: "slot" }] }) })
    api.registerInterceptor({ id: "guard", target: "submit", intercept: ({ text }) =>
      text.includes("forbidden") ? { decision: "block", message: "E2E_BLOCKED" } : text.startsWith("rewrite:") ? { decision: "replace", text: "REWRITTEN_PROMPT" } : undefined })
  },
})
`

test.describe("project bundle TUI extension sidecar", () => {
  test.use({
    projectBundles: {
      "basic-tui-components": basicTuiComponents(),
      "tui-panel": { "bundle.yaml": projectBundleYaml, "tui/main.ts": projectBundleMain },
    },
    model: { steps: [textStep("E2E_REPLY")] },
  })

  test("runs in the isolated VM and reaches panels, Context, composer, submit interceptors, and /extensions", async ({ tui, backend }) => {
    const term = await tui(hyaTui(backend), { viewport: wideViewport, env: { XDG_CACHE_HOME: join(dirname(backend.dir), "cache") } })
    await term.waitForText("Message, !shell, or @file")
    await term.waitForText("E2E_EXTENSION_PANEL with-session", 20_000)
    await term.waitForText("E2E_COMPOSER_BANNER")

    await term.type("/layout close sessions"); await term.press("Enter")
    await expect.poll(() => term.find("─Sessions"), { intervals: pollIntervals }).toBeNull()
    await term.waitForText(/E2E\s+E2E_STAT/)

    await term.type("this is forbidden"); await term.press("Enter")
    await term.type("rewrite: original"); await term.press("Enter")
    await term.waitForText("E2E_REPLY", 20_000)
    await term.waitForText("REWRITTEN_PROMPT")
    expect(await term.find("this is forbidden")).toBeNull()

    const button = (await term.find("CLICKS 0"))!
    const point = await cellPoint(term, button.row, button.col + 2)
    await term.mouse.click(point.x, point.y)
    await term.waitForText("CLICKS 1")
    await term.type("/layout focus pane-8"); await term.press("Enter")
    await expect.poll(() => term.find("Commands"), { intervals: pollIntervals }).toBeNull()
    await term.type("abc")
    await term.waitForText("KEYS 3")

    await term.type("/extensions"); await term.press("Enter")
    await term.waitForText(/e2e\/tui-panel 1\.0\.0 · running · VM /)
  })
})

test.describe(".hyabundle package lifecycle and JS process + TUI API pane", () => {
  test.use({ projectBundles: { "basic-tui-components": basicTuiComponents() } })

  async function openBundles(term: Tui): Promise<void> {
    await term.type("/bundles"); await term.press("Enter")
    await term.waitForText(/\d+ bundles? · \d+ enabled/)
  }

  test("installs, toggles, trusts (VM -> JIT), uninstalls .hyabundle, and opens opt-in JS process + TUI API pane", async ({ tui, backend }) => {
    test.setTimeout(60_000)
    const term = await tui(hyaTui(backend), { viewport: wideViewport, env: { XDG_CACHE_HOME: join(dirname(backend.dir), "cache") } })
    await term.waitForText("Message, !shell, or @file")
    await openBundles(term)
    await term.waitForText(/hya\/basic-tui-components\s+\d+\.\d+\.\d+\s+project\s+active\s+VM running/)

    await term.press("i"); await term.waitForText("Package (.hyabundle) path:")
    await term.type(bundleFixture); await term.press("Enter")
    await term.waitForText("Scope: [user]"); await term.press("Enter")
    await term.waitForText(/e2e\/bundle-panel\s+1\.0\.0\s+user\s+active\s+VM running\s+TUI/, 20_000)
    await term.press("Escape")
    await term.waitForText("BUNDLES_E2E_PANEL", 20_000)

    await openBundles(term)
    await term.press("/"); await term.type("bundle-panel"); await term.press("Enter")
    await term.waitForText(/▸ e2e\/bundle-panel/)
    await term.press("e"); await term.waitForText("e2e/bundle-panel disabled")
    await term.press("e"); await term.waitForText("e2e/bundle-panel enabled")
    await term.press("t"); await term.waitForText("e2e/bundle-panel trusted")
    await term.waitForText(/e2e\/bundle-panel\s+1\.0\.0\s+user\s+active\s+JIT running/, 20_000)
    await term.press("x"); await term.waitForText("Uninstall e2e/bundle-panel? Enter confirms")
    await term.press("Enter"); await term.waitForText("Uninstalled e2e/bundle-panel")

    const directory = await mkdtemp(join(tmpdir(), "api-pane-package-"))
    try {
      const srcDir = join(directory, "src")
      for (const sub of ["backend", "tui", "schemas"]) await mkdir(join(srcDir, sub), { recursive: true })
      await writeFile(join(srcDir, "bundle.yaml"), [
        "kind: Bundle", "schema_version: 2",
        "identity:", "  id: e2e/api-pane", "  version: 0.1.0", "  publisher: e2e",
        "runtime:", "  kind: js", "  mode: process", "  entry: backend/main.ts", "  command: [bun, run, '${BUNDLE_ROOT}/backend/main.ts']",
        "assets:", "  - { id: backend-main, path: backend/main.ts }", "  - { id: tui-main, path: tui/main.ts }", "  - { id: info-schema, path: schemas/info.json }",
        "tui:", "  api_version: 2", "  entry: tui/main.ts", "  sdk: \"2.0.0\"", "  permissions: [tui.panel]",
        "apis:", "  - id: info", "    method: GET", "    scope: global", "    path: /info", "    description: E2E API pane identity", "    response_schema: schemas/info.json", "",
      ].join("\n"))
      await writeFile(join(srcDir, "schemas/info.json"), JSON.stringify({ type: "object", required: ["ok"], properties: { ok: { const: true } } }))
      await writeFile(join(srcDir, "backend/main.ts"), [
        'import { createInterface } from "node:readline"',
        'const reply = (id: unknown, result: unknown) => process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\\n`)',
        'for await (const line of createInterface({ input: process.stdin, crlfDelay: Infinity })) {',
        '  const msg = JSON.parse(line); if (msg.id === undefined) continue',
        '  if (msg.method === "initialize") reply(msg.id, { protocol_version: 1, plugin: { id: "api-pane", version: "0.1.0", kind: "bun" }, tools: [], hooks: [], apis: [{ name: "info", description: "info" }] })',
        '  else if (msg.method === "api/request") reply(msg.id, msg.params?.api === "info" && msg.params?.method === "GET" && msg.params?.path === "/info" ? { status: 200, body: { ok: true } } : { status: 404, body: { error: { code: "endpoint_not_found", message: "unexpected" } } })',
        '  else if (msg.method === "shutdown") { reply(msg.id, {}); break }',
        '  else reply(msg.id, {})',
        '}', "",
      ].join("\n"))
      await writeFile(join(srcDir, "tui/main.ts"), 'import { defineTuiExtension } from "@hya/tui-sdk"\nexport default defineTuiExtension({ activate(api) { api.registerPanel({ id: "pane", title: "API pane", placement: "pane", render: () => ({ kind: "text", text: "API_PANE_READY" }) }) } })\n')

      const archive = join(directory, "api-pane.hyabundle")
      execFileSync(locateXtask(), ["package-bundle", srcDir, archive])
      const install = await fetch(`${backend.url}/v2/bundles:install`, {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ directory: backend.dir, path: archive, project: false }),
      })
      const installed = await install.text()
      expect(install.ok, installed).toBe(true)
      const change = JSON.parse(installed)
      expect(change.refresh?.errors ?? [], installed).toEqual([])
      expect(change.refresh?.bundles?.map((b: { id: string }) => b.id), installed).toContain("e2e/api-pane")

      const info = await fetch(`${backend.url}/v2/bundles/e2e%2Fapi-pane/api/info`)
      expect(info.ok).toBe(true)
      expect(await info.json()).toEqual({ ok: true })

      const paneTerm = await tui(hyaTui(backend), { viewport: { width: 1100, height: 640 }, env: { XDG_CACHE_HOME: join(directory, "cache") } })
      await paneTerm.waitForText("Message, !shell, or @file")
      expect(await paneTerm.find("API_PANE_READY")).toBeNull()
      for (const pane of ["projects", "sessions", "todos", "context"]) { await paneTerm.type(`/layout close ${pane}`); await paneTerm.press("Enter") }
      await paneTerm.type("/layout split left extension e2e/api-pane#pane"); await paneTerm.press("Enter")
      await paneTerm.waitForText("API_PANE_READY", 20_000)
      await paneTerm.resize(690, 640); await paneTerm.waitForText("API pane")
      await paneTerm.resize(1100, 640)
      await paneTerm.type("/layout close extension"); await paneTerm.press("Enter")
      await expect.poll(() => paneTerm.find("API_PANE_READY"), { intervals: pollIntervals }).toBeNull()
    } finally { await rm(directory, { recursive: true, force: true }) }
  })
})
