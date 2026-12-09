import { afterEach, expect, test } from "bun:test"
import { writeFile } from "node:fs/promises"
import path from "node:path"
import { runAdapter } from "../src/main"
import { HOOK_NAMES, isHookParams } from "../src/wire.gen"
import { cleanupTempDirs, initializeRequest, makeTempDir, writePluginDir } from "./helpers"

afterEach(cleanupTempDirs)

test("wire.gen smoke check and concurrent request completion while a Claude hook command is pending", async () => {
  expect(HOOK_NAMES).toContain("tool.execute.before")
  expect(isHookParams("tool.execute.before", { session: "s", message: "m", call: "c", tool: "bash", input: {} })).toBe(true)
  expect(isHookParams("tool.execute.before", { session: "s", message: "m", call: "c", tool: "bash" })).toBe(false)

  const root = await makeTempDir(), fifo = path.join(root, "release")
  await writePluginDir(root, { hooksJson: { PreToolUse: [{ hooks: [{ type: "command", command: `read release < ${JSON.stringify(fifo)}` }] }] } })
  expect(Bun.spawnSync(["mkfifo", fifo]).exitCode).toBe(0)

  let ctrl!: ReadableStreamDefaultController<Uint8Array>
  let resolveSecond!: () => void
  const second = new Promise<void>((done) => { resolveSecond = done })
  const input = new ReadableStream<Uint8Array>({ start(c) { ctrl = c } }), enc = new TextEncoder(), ids: number[] = []
  const send = (id: number, method: string, params: unknown) => ctrl.enqueue(enc.encode(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n"))
  const running = runAdapter({
    input, version: "test", pluginId: "test", pluginDir: root,
    stderr: { write: () => {} },
    stdout: { write: (l) => { const id = JSON.parse(l).id; ids.push(id); if (id === 3) resolveSecond() } },
  })
  ctrl.enqueue(enc.encode(JSON.stringify(initializeRequest(1)) + "\n"))
  send(2, "hook/tool.execute.before", { session: "s", message: "m", call: "c", tool: "bash", input: {} })
  send(3, "tool/call", { session: "s", call: "c2", tool: "missing", input: {} })
  let timer: ReturnType<typeof setTimeout> | undefined
  try {
    await Promise.race([second, new Promise((_, rej) => { timer = setTimeout(() => rej(new Error("second request blocked")), 1000) })])
    expect(ids).toEqual([1, 3])
  } finally {
    clearTimeout(timer); await writeFile(fifo, "release\n"); send(4, "shutdown", {}); ctrl.close(); await running
  }
})
