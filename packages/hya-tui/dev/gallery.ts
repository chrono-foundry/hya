/**
 * The scenario gallery: every loaded scenario rendered in the real App
 * (`renderApp`, no terminal) at several widths, once opened and again after
 * each timeline step. It writes `<scenario>.w<width>.txt` (plain frames, for
 * agents and diffs) and a colored `index.html` to --out, replacing the
 * previous run only when this one is complete. The dev server runs it as a
 * subprocess at `/__dev/gallery/`, so each run renders the current source.
 *
 * Usage: bun dev/gallery.ts --out DIR [--bundle DIR]... [--scenario ID]...
 */
import "@opentui/solid/preload"
import { TextAttributes, type CapturedFrame, type RGBA } from "@opentui/core"
import { mkdirSync, renameSync, rmSync, writeFileSync } from "node:fs"
import { resolve } from "node:path"
import { discoverTuiBundles, tuiCatalogEntry } from "./bundles"
import type { Scenario } from "./scenario"
import { builtinScenarios, loadScenarios, scenarioFiles, type ScenarioEntry } from "./scenarioRunner"

export const galleryWidths = [80, 120, 160]
const height = 40

interface Shot { width: number; text: string; html: string }
interface Checkpoint { label: string; shots: Shot[]; error?: string }
interface Sheet { id: string; description?: string; checkpoints: Checkpoint[]; error?: string }

const escape = (text: string): string => text.replace(/[&<>"]/g, (c) => `&#${c.charCodeAt(0)};`)

function css(color: RGBA): string | undefined {
  if (color.a === 0) return undefined
  return `#${[color.r, color.g, color.b].map((n) => Math.round(n * 255).toString(16).padStart(2, "0")).join("")}`
}

/** A captured frame as HTML spans with the cells' colors and attributes. */
export function frameHtml(frame: CapturedFrame): string {
  return frame.lines.map((line) => line.spans.map((span) => {
    const inverse = (span.attributes & TextAttributes.INVERSE) !== 0
    const fg = css(inverse ? span.bg : span.fg)
    const bg = css(inverse ? span.fg : span.bg)
    const style = [
      fg && `color:${fg}`,
      bg && `background:${bg}`,
      span.attributes & TextAttributes.BOLD && "font-weight:bold",
      span.attributes & TextAttributes.DIM && "opacity:.6",
      span.attributes & TextAttributes.ITALIC && "font-style:italic",
      span.attributes & TextAttributes.UNDERLINE && "text-decoration:underline",
      span.attributes & TextAttributes.STRIKETHROUGH && "text-decoration:line-through",
    ].filter(Boolean).join(";")
    return style ? `<span style="${style}">${escape(span.text)}</span>` : escape(span.text)
  }).join("")).join("\n")
}

/** A file name for scenario `id` (`owner/name:scenario` has a slash). */
export const sheetFile = (id: string, width: number): string => `${id.replace(/[^\w.-]+/g, "_")}.w${width}.txt`

async function renderSheet(id: string, scenario: Scenario, rows: ReturnType<typeof tuiCatalogEntry>[]): Promise<Sheet> {
  // Loaded here, after the preload above registered the JSX transform.
  const { renderApp } = await import("../test/support/appHarness")
  const sheet: Sheet = { id, description: scenario.description, checkpoints: [] }
  const app = await renderApp({ scenario, seed: { tuiExtensions: rows }, loadExtensions: rows.length > 0, sandbox: "best-effort", width: galleryWidths[0], height, startup: { continue: true } })
  /** Render until the frame stops changing (streams and extensions settle), at most 3 s. */
  const settle = async (): Promise<void> => {
    let last = ""
    for (let stable = 0, deadline = Date.now() + 3_000; stable < 2 && Date.now() < deadline;) {
      await Bun.sleep(100)
      await app.render()
      const now = app.frame()
      stable = now === last ? stable + 1 : 0
      last = now
    }
  }
  const capture = async (label: string, error?: string): Promise<void> => {
    const shots: Shot[] = []
    for (const width of galleryWidths) {
      await app.resize(width, height)
      await settle()
      shots.push({ width, text: app.frame(), html: frameHtml(app.setup.captureSpans()) })
    }
    sheet.checkpoints.push({ label, shots, ...(error ? { error } : {}) })
  }
  try {
    await capture("opened")
    for (const step of scenario.timeline ?? []) {
      const error = await app.scenario!.run(step.label, () => step.run(app.scenario!)).then(() => undefined, (e: unknown) => e instanceof Error ? e.message : String(e))
      await capture(`after "${step.label}"`, error)
    }
  } finally {
    await app.dispose()
  }
  return sheet
}

function sheetText(sheet: Sheet, width: number): string {
  if (sheet.error) return `=== ${sheet.id} · failed ===\n${sheet.error}\n`
  return sheet.checkpoints.map((c) => {
    const shot = c.shots.find((s) => s.width === width)!
    return `=== ${sheet.id} · ${width}x${height} · ${c.label}${c.error ? ` · step failed: ${c.error}` : ""} ===\n${shot.text.replace(/ +$/gm, "")}\n`
  }).join("\n")
}

function pageHtml(sheets: Sheet[], ms: number): string {
  const nav = sheets.map((s) => `<a href="#${escape(s.id)}" class="${s.error ? "bad" : ""}">${escape(s.id)}</a>`).join(" ")
  const body = sheets.map((s) => `
<section id="${escape(s.id)}">
  <h2>${escape(s.id)} <small>${galleryWidths.map((w) => `<a href="${sheetFile(s.id, w)}">w${w}.txt</a>`).join(" ")}</small></h2>
  ${s.description ? `<p>${escape(s.description)}</p>` : ""}
  ${s.error ? `<pre class="bad">${escape(s.error)}</pre>` : ""}
  ${s.checkpoints.map((c) => `
  <h3>${escape(c.label)}${c.error ? ` <span class="bad">step failed: ${escape(c.error)}</span>` : ""}</h3>
  <div class="row">${c.shots.map((shot) => `<figure><figcaption>${shot.width}×${height}</figcaption><pre class="frame">${shot.html}</pre></figure>`).join("")}</div>`).join("")}
</section>`).join("")
  return `<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>hya TUI gallery</title>
<style>
  :root { color-scheme: dark; }
  body { margin: 0; padding: 12px 16px; background: #0f1115; color: #d6dae1; font: 13px/1.45 ui-sans-serif, system-ui, sans-serif; }
  a { color: #6aa8e8; } nav a { margin-right: 8px; } .bad { color: #e5737a; } p, small, figcaption { color: #8b93a1; }
  h2 { margin: 28px 0 4px; font-size: 16px; } h3 { margin: 14px 0 6px; font-size: 13px; font-weight: normal; color: #8b93a1; }
  .row { display: flex; gap: 16px; align-items: flex-start; overflow-x: auto; padding-bottom: 6px; }
  figure { margin: 0; } pre.frame { margin: 2px 0 0; padding: 0; background: #000; color: #d6dae1; font: 11px/1.2 ui-monospace, "DejaVu Sans Mono", monospace; border: 1px solid #262c36; }
</style></head><body>
<h1 style="font-size:15px;margin:0">hya TUI gallery <small>${sheets.length} scenarios × ${galleryWidths.join("/")} columns · ${new Date().toISOString()} · ${(ms / 1000).toFixed(1)} s</small></h1>
<nav>${nav}</nav>
${body}
<script>
  // Served by the dev server: reload when a newer gallery is ready.
  if (location.protocol.startsWith("http")) new EventSource("/__dev/log?replay=0").onmessage = (event) => {
    const entry = JSON.parse(event.data)
    if (entry.kind === "gallery" && entry.state === "done") location.reload()
  }
</script>
</body></html>
`
}

/** Render `entries` (failed ones as errors) into `out`, replacing it when complete. */
export async function writeGallery(out: string, entries: ScenarioEntry[], rows: ReturnType<typeof tuiCatalogEntry>[]): Promise<Sheet[]> {
  const started = performance.now()
  const sheets: Sheet[] = []
  for (const entry of entries) {
    if (!entry.scenario) {
      sheets.push({ id: entry.id, checkpoints: [], error: entry.error })
      continue
    }
    sheets.push(await renderSheet(entry.id, entry.scenario, rows).catch((error: unknown) => ({ id: entry.id, checkpoints: [], error: error instanceof Error ? error.stack ?? error.message : String(error) })))
  }
  const next = `${out}.next`
  rmSync(next, { recursive: true, force: true })
  mkdirSync(next, { recursive: true })
  for (const sheet of sheets) for (const width of galleryWidths) writeFileSync(`${next}/${sheetFile(sheet.id, width)}`, sheetText(sheet, width))
  writeFileSync(`${next}/index.html`, pageHtml(sheets, performance.now() - started))
  rmSync(out, { recursive: true, force: true })
  renameSync(next, out)
  return sheets
}

if (import.meta.main) {
  let out: string | undefined
  const bundleDirs: string[] = []
  const only: string[] = []
  const argv = process.argv.slice(2)
  for (let i = 0; i < argv.length; i += 2) {
    const [flag, value] = [argv[i], argv[i + 1]]
    if (value === undefined) throw new Error(`${flag} needs a value; usage: bun dev/gallery.ts --out DIR [--bundle DIR]... [--scenario ID]...`)
    if (flag === "--out") out = resolve(value)
    else if (flag === "--bundle") bundleDirs.push(resolve(value))
    else if (flag === "--scenario") only.push(value)
    else throw new Error(`unknown option ${flag}`)
  }
  if (!out) throw new Error("--out DIR is required")
  const bundles = bundleDirs.flatMap((dir) => discoverTuiBundles(dir))
  const all = await loadScenarios(scenarioFiles(builtinScenarios, bundles))
  const unknown = only.filter((id) => !all.some((e) => e.id === id))
  if (unknown.length) throw new Error(`--scenario ${unknown.join(", ")}: not found; loaded: ${all.map((e) => e.id).join(", ")}`)
  const sheets = await writeGallery(out, only.length ? all.filter((e) => only.includes(e.id)) : all, bundles.map((b) => tuiCatalogEntry(b.dir)))
  const failed = sheets.filter((s) => s.error || s.checkpoints.some((c) => c.error))
  process.stdout.write(`gallery: ${sheets.length} scenarios in ${out}${failed.length ? `; failed: ${failed.map((s) => s.id).join(", ")}` : ""}\n`)
}
