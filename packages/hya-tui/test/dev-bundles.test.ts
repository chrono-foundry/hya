/** Bundle TUIs built from bundle source folders (dev/bundles.ts). */
import { afterAll, expect, test } from "bun:test"
import { cpSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { discoverTuiBundles, tuiCatalogEntry } from "../dev/bundles"
import { locateSdk } from "../src/extensions/install"
import { extensionManager } from "../src/extensions/manager"

const fixtures = join(import.meta.dir, "fixtures/registry-bundles")
const temp = mkdtempSync(join(tmpdir(), "hya-dev-bundles-"))

afterAll(async () => {
  await extensionManager.reset()
  rmSync(temp, { recursive: true, force: true })
})

test("discovers every fixture bundle that declares a TUI", () => {
  expect(discoverTuiBundles(fixtures).map((b) => b.id)).toEqual([
    "hya/agent-channels", "hya/basic-tui-components", "hya/multi-agent", "hya/plan", "hya/workflow",
  ])
})

test("every fixture bundle's row starts in the extension host", async () => {
  extensionManager.configure({ cacheRoot: join(temp, "cache"), sdk: locateSdk(), sandbox: "disabled", vmDeadlineMs: 1_500, restartDelayMs: 25 })
  const rows = discoverTuiBundles(fixtures).map((b) => tuiCatalogEntry(b.dir))
  expect(await extensionManager.load(rows, { enabled: () => undefined, remote: false, trusted: () => true })).toEqual([])
  await extensionManager.settled()
  expect(extensionManager.list().map((e) => `${e.id}:${e.state}`).sort()).toEqual(rows.map((r) => `${r.bundleId}:running`).sort())
})

test("the digest follows the TUI sources and bundle.yaml", () => {
  const dir = join(temp, "plan")
  cpSync(join(fixtures, "plan"), dir, { recursive: true })
  const before = tuiCatalogEntry(dir).preparedDigest
  expect(tuiCatalogEntry(dir).preparedDigest).toBe(before)
  writeFileSync(join(dir, "tui/main.ts"), "export default {}\n")
  const edited = tuiCatalogEntry(dir).preparedDigest
  expect(edited).not.toBe(before)
  writeFileSync(join(dir, "bundle.yaml"), `identity:\n  id: hya/plan\nassets:\n  - { id: tui-main, path: tui/main.ts }\ntui:\n  entry: tui/main.ts\n  permissions: [tui.render]\n`)
  expect(tuiCatalogEntry(dir).preparedDigest).not.toBe(edited)
})

test("an entry that is not a listed asset names bundle.yaml", () => {
  const dir = join(temp, "broken")
  cpSync(join(fixtures, "plan"), dir, { recursive: true })
  writeFileSync(join(dir, "bundle.yaml"), "identity:\n  id: acme/broken\nassets: []\ntui:\n  entry: tui/main.ts\n")
  expect(() => tuiCatalogEntry(dir)).toThrow(`${join(dir, "bundle.yaml")}: tui.entry tui/main.ts is not a listed asset`)
})
