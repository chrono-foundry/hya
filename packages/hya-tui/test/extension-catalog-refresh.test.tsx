/**
 * A `catalogUpdated` frame re-reads the bundle TUI catalog: an extension whose
 * digest changed restarts with its new code, the others keep running.
 */
import { afterAll, afterEach, expect, test } from "bun:test"
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { tuiCatalogEntry } from "../dev/bundles"
import { extensionManager } from "../src/extensions/manager"
import { builtinTuiCatalogEntry, renderApp, type RenderedApp } from "./support/appHarness"

const temp = mkdtempSync(join(tmpdir(), "hya-catalog-refresh-"))
let app: RenderedApp | undefined

afterEach(async () => {
  await app?.dispose()
  app = undefined
})
afterAll(() => rmSync(temp, { recursive: true, force: true }))

function probeBundle(label: string): string {
  const dir = join(temp, "probe")
  mkdirSync(join(dir, "tui"), { recursive: true })
  writeFileSync(join(dir, "bundle.yaml"), "identity:\n  id: acme/probe\nassets:\n  - { id: tui-main, path: tui/main.ts }\ntui:\n  api_version: 2\n  entry: tui/main.ts\n  sdk: \"2.1.0\"\n  permissions: [tui.status_item]\n")
  writeFileSync(join(dir, "tui/main.ts"), `import { defineTuiExtension } from "@hya/tui-sdk"
export default defineTuiExtension({
  activate(api) {
    api.registerStatusItem({ id: "probe", label: "Probe", priority: 1, render: () => ${JSON.stringify(label)} })
  },
})
`)
  return dir
}

test("catalogUpdated restarts only the extension whose digest changed", async () => {
  const context = builtinTuiCatalogEntry("basic-tui-components")
  app = await renderApp({
    preset: "workspace",
    loadExtensions: true,
    seed: {
      sessions: [{ id: "hysec_1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", kind: "SESSION_KIND_PROJECT" }],
      tuiExtensions: [context, tuiCatalogEntry(probeBundle("probe one"))],
    },
    startup: { continue: false, session: "hysec_1" },
  })
  await app.waitForText("probe one")
  const startedAt = (id: string) => extensionManager.list().find((e) => e.id === id)?.log.length
  const contextLog = startedAt("hya/basic-tui-components")

  app.backend.tuiExtensions = [context, tuiCatalogEntry(probeBundle("probe two"))]
  app.backend.emitGlobal({ catalogUpdated: {} })
  await app.waitForText("probe two")
  expect(app.frame()).not.toContain("probe one")
  expect(extensionManager.list().find((e) => e.id === "hya/basic-tui-components")?.state).toBe("running")
  expect(startedAt("hya/basic-tui-components")).toBe(contextLog)
})
