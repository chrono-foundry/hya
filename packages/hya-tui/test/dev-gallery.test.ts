/** The scenario gallery writes plain and colored frames per scenario and width. */
import { afterEach, expect, test } from "bun:test"
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { galleryWidths, sheetFile, writeGallery } from "../dev/gallery"
import { defineScenario } from "../dev/scenario"

let dir: string | undefined
afterEach(() => {
  if (dir) rmSync(dir, { recursive: true, force: true })
  dir = undefined
})

test("writes each scenario's checkpoints at every width, and failed scenarios as errors", async () => {
  dir = mkdtempSync(join(tmpdir(), "hya-gallery-"))
  const out = join(dir, "gallery")
  const scenario = defineScenario({
    name: "greeting",
    description: "One reply, then a step that adds another.",
    seed: {
      sessions: [{ id: "hysec_1", title: "Hello", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", kind: "SESSION_KIND_PROJECT" }],
      messages: { hysec_1: [{ id: "m1", role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model", finish: "FINISH_REASON_STOP", parts: [{ id: "m1_t", text: { text: "First reply" } }] }] },
    },
    timeline: [{ label: "second", run: (ctx) => ctx.streamReply("Second reply", { delayMs: 0 }) }],
  })
  await writeGallery(out, [
    { id: "x/y:greeting", file: "greeting.scenario.ts", scenario },
    { id: "broken", file: "broken.scenario.ts", error: "broken.scenario.ts: name: expected lowercase words" },
  ], [])

  expect(readdirSync(out).sort()).toEqual(["index.html", ...galleryWidths.flatMap((w) => [sheetFile("broken", w), sheetFile("x/y:greeting", w)])].sort())
  const narrow = readFileSync(join(out, "x_y_greeting.w80.txt"), "utf8")
  const opened = narrow.split(/^=== /m)[1]!
  expect(opened).toStartWith("x/y:greeting · 80x40 · opened ===")
  expect(opened).toContain("First reply")
  expect(opened).not.toContain("Second reply")
  expect(narrow).toContain('=== x/y:greeting · 80x40 · after "second" ===')
  expect(narrow.split(/^=== /m)[2]).toContain("Second reply")
  // Frames are as wide as their terminal.
  expect(Math.max(...opened.split("\n").slice(1).map((line) => line.length))).toBeLessThanOrEqual(80)
  expect(readFileSync(join(out, "broken.w120.txt"), "utf8")).toContain("name: expected lowercase words")
  const html = readFileSync(join(out, "index.html"), "utf8")
  expect(html).toMatch(/<span style="color:#[0-9a-f]{6}[^"]*">[^<]*First reply/)
  expect(html).toContain("160×40")
}, 30_000)
