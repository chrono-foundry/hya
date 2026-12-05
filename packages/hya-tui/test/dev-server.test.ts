/** The TUI dev server (dev/server.ts) over real HTTP. */
import { afterAll, expect, test } from "bun:test"
import { cpSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { discoverTuiBundles } from "../dev/bundles"
import { startDevServer, type LogEntry } from "../dev/server"
import { HyaClient, type StreamFrame } from "../src/client"

const fixtures = join(import.meta.dir, "fixtures/registry-bundles")
const temp = mkdtempSync(join(tmpdir(), "hya-dev-server-"))
cpSync(join(fixtures, "plan"), join(temp, "plan"), { recursive: true })
const server = startDevServer({ seed: { directory: "/workspace" }, bundles: discoverTuiBundles(temp) })

afterAll(async () => {
  await server.stop()
  rmSync(temp, { recursive: true, force: true })
})

/** Read SSE `data:` frames from `response` until `done` accepts one. */
async function readUntil<T>(response: Response, done: (frame: T) => boolean): Promise<T> {
  const reader = response.body!.getReader()
  let buffer = ""
  for (;;) {
    const { value, done: ended } = await reader.read()
    if (ended) throw new Error("stream ended")
    buffer += new TextDecoder().decode(value)
    let cut: number
    while ((cut = buffer.indexOf("\n\n")) >= 0) {
      const block = buffer.slice(0, cut)
      buffer = buffer.slice(cut + 2)
      if (!block.startsWith("data: ")) continue
      const frame = JSON.parse(block.slice(6)) as T
      if (done(frame)) {
        await reader.cancel()
        return frame
      }
    }
  }
}

test("serves the startup snapshot with the bundle TUIs to a real client", async () => {
  const client = new HyaClient(server.url, "/workspace")
  const hydrated = await client.hydrateTui({ directory: "/workspace", ensureProject: true, createEphemeralIfNone: true })
  expect(hydrated?.initialSessionCreated).toBe(true)
  expect((await client.listTuiExtensions()).map((row) => (row as { bundleId: string }).bundleId)).toEqual(["hya/plan"])
  expect(server.state().bundles.map((b) => [b.id, Boolean(b.digest)])).toEqual([["hya/plan", true]])
})

test("streams the request log and remembers the session the TUI has open", async () => {
  const log = await fetch(`${server.url}/__dev/log`)
  const session = server.backend.createSession({})
  const child = server.backend.createSession({})
  const path = `/v2/sessions/${session.id}/events/stream?includeDescendants=true`
  const stream = await fetch(`${server.url}${path}`)
  const entry = await readUntil<LogEntry>(log, (e) => e.kind === "request" && e.path === path)
  expect(entry).toMatchObject({ status: 200 })
  expect(server.state().session).toBe(session.id)
  // A pane following a child session streams it without descendants; the open session stays.
  const childStream = await fetch(`${server.url}/v2/sessions/${child.id}/events/stream`)
  expect(server.state().session).toBe(session.id)
  await stream.body?.cancel()
  await childStream.body?.cancel()
})

test("reloadBundles announces catalogUpdated only when a digest changed", async () => {
  const global = await fetch(`${server.url}/v2/events/stream`)
  expect(server.reloadBundles()).toEqual([])
  writeFileSync(join(temp, "plan/tui/main.ts"), "export default {}\n")
  expect(server.reloadBundles()).toEqual(["hya/plan"])
  const frame = await readUntil<StreamFrame>(global, (f) => f.event?.catalogUpdated !== undefined)
  expect(frame.event?.catalogUpdated).toEqual({})
})

test("a broken bundle.yaml is reported and left out of the catalog", async () => {
  writeFileSync(join(temp, "plan/bundle.yaml"), "identity:\n  id: hya/plan\n")
  expect(server.reloadBundles()).toEqual(["hya/plan"])
  expect(server.state().bundles[0]?.error).toContain("no tui block")
  expect(server.backend.tuiExtensions).toEqual([])
})

test("watching rebuilds an edited bundle, announces it, and logs it", async () => {
  const dir = mkdtempSync(join(tmpdir(), "hya-dev-watch-"))
  cpSync(join(fixtures, "plan"), join(dir, "plan"), { recursive: true })
  const watched = startDevServer({ bundles: discoverTuiBundles(dir), watch: true })
  try {
    const global = await fetch(`${watched.url}/v2/events/stream`)
    const log = await fetch(`${watched.url}/__dev/log`)
    const before = watched.state().bundles[0]!.digest
    writeFileSync(join(dir, "plan/tui/main.ts"), "export default {}\n")
    writeFileSync(join(dir, "plan/tui/main.ts"), "export default { edited: true }\n")
    await readUntil<StreamFrame>(global, (f) => f.event?.catalogUpdated !== undefined)
    const entry = await readUntil<LogEntry>(log, (e) => e.kind === "bundle")
    expect(entry).toMatchObject({ kind: "bundle", id: "hya/plan" })
    expect(watched.state().bundles[0]!.digest).not.toBe(before)
    const rows = await new HyaClient(watched.url, "/workspace").listTuiExtensions() as { files: { content: string }[] }[]
    expect(rows[0]!.files.some((f) => f.content.includes("edited: true"))).toBe(true)
  } finally {
    await watched.stop()
    rmSync(dir, { recursive: true, force: true })
  }
})
