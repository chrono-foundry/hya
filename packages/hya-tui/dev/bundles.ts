/**
 * Bundle TUIs from bundle source folders: find the bundles that declare a
 * `tui:` block and build the `GET /v2/tui-extensions` row the backend would
 * serve for each (crates/hya-server/src/v2/catalog.rs `tui_extension_rows`).
 *
 * The row ships every text asset `bundle.yaml` lists, as prepared bundles do,
 * so a TUI importing an undeclared file fails here the same way it fails when
 * installed. The digest covers bundle.yaml and those files.
 */
import { createHash } from "node:crypto"
import { readFileSync } from "node:fs"
import { dirname, join } from "node:path"

export interface TuiCatalogEntry {
  bundleId: string
  bundleVersion: string
  preparedDigest: string
  apiVersion: number
  entry: string
  sdk: string
  permissions: string[]
  firstParty: boolean
  files: { path: string; sha256: string; content: string }[]
}

interface BundleManifest {
  identity?: { id?: unknown; version?: unknown }
  assets?: { path?: unknown }[]
  tui?: { api_version?: unknown; entry?: unknown; sdk?: unknown; permissions?: unknown }
}

const sha256 = (data: string | Uint8Array): string => createHash("sha256").update(data).digest("hex")
const utf8 = new TextDecoder("utf-8", { fatal: true })

function manifestOf(dir: string): { text: string; manifest: BundleManifest } {
  const path = join(dir, "bundle.yaml")
  const text = readFileSync(path, "utf8")
  const manifest = Bun.YAML.parse(text)
  if (!manifest || typeof manifest !== "object") throw new Error(`${path}: not a YAML mapping`)
  return { text, manifest: manifest as BundleManifest }
}

/** The catalog row for the bundle in `dir`; throws naming the file and field when bundle.yaml is unusable. */
export function tuiCatalogEntry(dir: string): TuiCatalogEntry {
  const where = join(dir, "bundle.yaml")
  const { text, manifest } = manifestOf(dir)
  const id = manifest.identity?.id
  if (typeof id !== "string" || !id) throw new Error(`${where}: identity.id is required`)
  const tui = manifest.tui
  if (!tui) throw new Error(`${where}: no tui block`)
  if (typeof tui.entry !== "string") throw new Error(`${where}: tui.entry is required`)
  const permissions = tui.permissions ?? []
  if (!Array.isArray(permissions) || !permissions.every((p) => typeof p === "string")) throw new Error(`${where}: tui.permissions must be a list of strings`)
  const files: TuiCatalogEntry["files"] = []
  for (const asset of manifest.assets ?? []) {
    if (typeof asset.path !== "string") throw new Error(`${where}: every asset needs a path`)
    const bytes = readFileSync(join(dir, asset.path))
    let content: string
    try {
      content = utf8.decode(bytes)
    } catch {
      continue // Binary assets (native libraries) never reach the TUI.
    }
    files.push({ path: asset.path, sha256: sha256(bytes), content })
  }
  files.sort((a, b) => a.path.localeCompare(b.path))
  if (!files.some((file) => file.path === tui.entry)) throw new Error(`${where}: tui.entry ${tui.entry} is not a listed asset`)
  return {
    bundleId: id,
    bundleVersion: typeof manifest.identity?.version === "string" ? manifest.identity.version : "0.0.0",
    preparedDigest: sha256([`bundle.yaml:${sha256(text)}`, ...files.map((f) => `${f.path}:${f.sha256}`)].join("\n")),
    apiVersion: typeof tui.api_version === "number" ? tui.api_version : 2,
    entry: tui.entry,
    sdk: typeof tui.sdk === "string" ? tui.sdk : "2.0.0",
    permissions: permissions as string[],
    // The registry marks the `hya/` namespace official; others start untrusted, as when installed.
    firstParty: id.startsWith("hya/"),
    files,
  }
}

export interface BundleSource {
  id: string
  dir: string
}

/** Bundles under `root` (any depth, `node_modules` skipped) whose bundle.yaml has a `tui:` block, by ID. */
export function discoverTuiBundles(root: string): BundleSource[] {
  const found: BundleSource[] = []
  for (const path of new Bun.Glob("**/bundle.yaml").scanSync({ cwd: root })) {
    if (path.split("/").includes("node_modules")) continue
    const dir = join(root, dirname(path))
    const { manifest } = manifestOf(dir)
    if (manifest.tui && typeof manifest.identity?.id === "string") found.push({ id: manifest.identity.id, dir })
  }
  return found.sort((a, b) => a.id.localeCompare(b.id))
}

