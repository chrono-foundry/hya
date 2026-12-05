/**
 * `bun run dev sync-fixtures [--bundles DIR]`: refresh the offline bundle
 * copies in test/fixtures/registry-bundles from a hya-bundles checkout. Each
 * fixture folder `<name>` is replaced by `bundle.yaml` and the assets it
 * lists from the bundle `hya/<name>`, which is what the TUI's catalog row
 * reads (so `*.test.ts` and native code stay out). Add a folder to start
 * syncing another bundle.
 */
import { cpSync, mkdirSync, readdirSync, readFileSync, rmSync } from "node:fs"
import { dirname, join } from "node:path"
import { discoverTuiBundles } from "./bundles"

export const fixturesDir = join(import.meta.dir, "../test/fixtures/registry-bundles")

/** Replace each fixture in `fixtures` from the bundles under `bundlesRoot`; returns the files copied per bundle ID. */
export function syncFixtures(bundlesRoot: string, fixtures = fixturesDir): Record<string, string[]> {
  const sources = new Map(discoverTuiBundles(bundlesRoot).map((b) => [b.id, b.dir]))
  const names = readdirSync(fixtures, { withFileTypes: true }).filter((e) => e.isDirectory()).map((e) => e.name)
  const missing = names.filter((name) => !sources.has(`hya/${name}`))
  if (missing.length) throw new Error(`no bundle with a TUI for fixture${missing.length === 1 ? "" : "s"} ${missing.map((n) => `hya/${n}`).join(", ")} under ${bundlesRoot}`)
  const copied: Record<string, string[]> = {}
  for (const name of names) {
    const source = sources.get(`hya/${name}`)!
    const manifest = Bun.YAML.parse(readFileSync(join(source, "bundle.yaml"), "utf8")) as { assets?: { path: string }[] }
    const files = ["bundle.yaml", ...(manifest.assets ?? []).map((a) => a.path)]
    const target = join(fixtures, name)
    rmSync(target, { recursive: true, force: true })
    for (const file of files) {
      mkdirSync(dirname(join(target, file)), { recursive: true })
      cpSync(join(source, file), join(target, file))
    }
    copied[`hya/${name}`] = files
  }
  return copied
}
