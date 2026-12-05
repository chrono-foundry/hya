/** `bun run dev sync-fixtures` replaces each fixture with the bundle's manifest and listed assets. */
import { afterEach, expect, test } from "bun:test"
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { dirname, join } from "node:path"
import { syncFixtures } from "../dev/syncFixtures"

let temp: string | undefined
afterEach(() => {
  if (temp) rmSync(temp, { recursive: true, force: true })
  temp = undefined
})

function write(root: string, files: Record<string, string>): void {
  for (const [path, text] of Object.entries(files)) {
    mkdirSync(dirname(join(root, path)), { recursive: true })
    writeFileSync(join(root, path), text)
  }
}

const manifest = `identity:
  id: hya/probe
assets:
  - { id: prompt, path: prompts/a.md }
  - { id: tui-main, path: tui/main.ts }
tui:
  entry: tui/main.ts
`

test("copies bundle.yaml and the listed assets only, dropping stale files", () => {
  temp = mkdtempSync(join(tmpdir(), "hya-sync-fixtures-"))
  const bundles = join(temp, "bundles")
  const fixtures = join(temp, "fixtures")
  write(bundles, {
    "builtin/probe/bundle.yaml": manifest,
    "builtin/probe/prompts/a.md": "prompt",
    "builtin/probe/tui/main.ts": "export default 1",
    "builtin/probe/tui/main.test.ts": "test",
    "builtin/probe/native/lib.rs": "fn main() {}",
  })
  write(fixtures, { "probe/bundle.yaml": "old", "probe/tui/gone.ts": "stale" })

  expect(syncFixtures(bundles, fixtures)).toEqual({ "hya/probe": ["bundle.yaml", "prompts/a.md", "tui/main.ts"] })
  expect(readdirSync(join(fixtures, "probe"), { recursive: true }).map(String).sort()).toEqual(["bundle.yaml", "prompts", "prompts/a.md", "tui", "tui/main.ts"])
  expect(readFileSync(join(fixtures, "probe/bundle.yaml"), "utf8")).toBe(manifest)
})

test("a fixture without a matching bundle fails before anything is replaced", () => {
  temp = mkdtempSync(join(tmpdir(), "hya-sync-fixtures-"))
  write(temp, { "bundles/x/bundle.yaml": manifest, "bundles/x/prompts/a.md": "", "bundles/x/tui/main.ts": "", "fixtures/probe/bundle.yaml": "old", "fixtures/unknown/bundle.yaml": "kept" })
  expect(() => syncFixtures(join(temp!, "bundles"), join(temp!, "fixtures"))).toThrow("no bundle with a TUI for fixture hya/unknown")
  expect(readFileSync(join(temp, "fixtures/probe/bundle.yaml"), "utf8")).toBe("old")
})
