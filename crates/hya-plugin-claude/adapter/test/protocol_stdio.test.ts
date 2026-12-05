import { afterEach, expect, test } from "bun:test"
import { writeFile } from "node:fs/promises"
import path from "node:path"
import { Writable } from "node:stream"
import { runAdapter } from "../src/main"
import { errorResponse, okResponse } from "../src/protocol"
import { MAX_IN_FLIGHT, MAX_LINE_BYTES, readLines, runStdio, writeWithDrain } from "../src/stdio"
import { HOOK_NAMES, isHookParams, isWireCompletionRequest } from "../src/wire.gen"
import { cleanupTempDirs, initializeRequest, makePluginDir } from "./helpers"

afterEach(cleanupTempDirs)

function deferred() {
  let resolve!: () => void
  const promise = new Promise<void>((done) => { resolve = done })
  return { promise, resolve }
}

function fixture() {
  let ctrl!: ReadableStreamDefaultController<Uint8Array>
  const input = new ReadableStream<Uint8Array>({ start(c) { ctrl = c } })
  const responses: { id: number; result?: unknown; error?: { code: number; message?: string } }[] = []
  const errors: string[] = []
  const enc = new TextEncoder()
  return {
    input, responses, errors,
    stdout: { write: (line: string) => { responses.push(JSON.parse(line)) } },
    stderr: { write: (line: string) => { errors.push(line) } },
    send: (id: number | undefined, method: string) => ctrl.enqueue(enc.encode(JSON.stringify({ jsonrpc: "2.0", id, method, params: {} }) + "\n")),
    sendRaw: (line: string) => ctrl.enqueue(enc.encode(line)),
    close: () => ctrl.close(),
  }
}

test("wire guards accept Rust golden payloads, explicit nulls, and reject invalid nested fields", async () => {
  const fixtures = await Bun.file(new URL("../../../hya-backend/tests/fixtures/plugin/hook-wire.json", import.meta.url)).json()
  expect(Object.keys(fixtures).sort()).toEqual([...HOOK_NAMES].sort())
  for (const name of HOOK_NAMES) {
    for (const params of [fixtures[name].params, ...(fixtures[name].other_params ?? [])]) {
      const before = JSON.stringify(params)
      expect(isHookParams(name, params)).toBe(true)
      expect(JSON.stringify(params)).toBe(before)
    }
  }
  expect(isHookParams("tool.execute.before", { session: "s", message: "m", call: "c", tool: "echo" })).toBe(false)
  expect(isHookParams("permission.ask", { action: "read", resource: { type: "path" } })).toBe(false)
  expect(isHookParams("compaction.before", { session: "s", trigger: "overflow", messages_token_estimate: 10 })).toBe(false)
  expect(isWireCompletionRequest({ model: "dev/echo", messages: [], tools: [], extra: { "x-test": 5 } })).toBe(false)
  expect(isWireCompletionRequest({ model: "dev/echo", messages: [], tools: [], system: null })).toBe(true)
})

test("stdio initialization barrier, retry on response/throw, error isolation, and shutdown drain", async () => {
  const f = fixture(), init = deferred(), entered = deferred(), held = deferred(), quick = deferred()
  const invoked: string[] = []
  const run1 = runStdio(f, async (req) => {
    invoked.push(req.method)
    if (req.method === "initialize") { entered.resolve(); await init.promise }
    if (req.method === "held") await held.promise
    if (req.method === "fail") throw new Error("boom")
    if (req.method === "quick") quick.resolve()
    return { response: req.id === undefined ? "" : okResponse(req.id, {}), ok: req.id !== undefined }
  })
  f.send(1, "initialize"); f.send(2, "held"); f.send(3, "fail"); f.send(4, "quick"); f.send(5, "shutdown"); f.send(6, "after")
  await entered.promise; expect(invoked).not.toContain("held")
  init.resolve(); await quick.promise; expect(invoked).not.toContain("shutdown")
  held.resolve(); f.close(); await run1
  expect(invoked).toEqual(["initialize", "held", "fail", "quick", "shutdown"])
  expect(f.responses.find((r) => r.id === 3)?.error?.code).toBe(-32603)
  expect(f.responses.find((r) => r.id === 4)?.result).toEqual({})

  for (const mode of ["response", "throw"] as const) {
    const g = fixture(); let n = 0
    const run2 = runStdio(g, async (req) => {
      if (req.method === "initialize" && n++ === 0) {
        if (mode === "throw") throw new Error("fail")
        return { response: errorResponse(req.id!, -32602, "fail"), ok: false }
      }
      return { response: okResponse(req.id!, {}), ok: true }
    })
    g.send(1, "early"); g.send(undefined, "event"); g.send(2, "initialize"); g.send(3, "initialize"); g.send(4, "ready"); g.close(); await run2
    expect(g.responses.filter((r) => r.error).map((r) => r.id)).toEqual([1, 2])
    expect(g.responses.find((r) => r.id === 4)?.result).toEqual({})
  }
})

test("stdio frame limits enforce UTF-8 reply cap, CRLF request cap, and split UTF-8 line reading", async () => {
  const f = fixture(), limit = 1024 * 1024
  const run1 = runStdio(f, (req) => ({ response: okResponse(req.id!, req.method === "big" ? "é".repeat(530_000) : true), ok: true }))
  const frame = (id: number, bytes: number) => { const j = JSON.stringify({ jsonrpc: "2.0", id, method: "ok", params: {} }); return j + " ".repeat(bytes - j.length - 2) + "\r\n" }
  f.send(1, "initialize"); f.send(2, "big"); f.sendRaw(frame(3, limit)); f.sendRaw(frame(4, limit + 1)); f.send(5, "ok"); f.close(); await run1
  expect(f.responses.find((r) => r.id === 2)).toMatchObject({ error: { code: -32603, message: "frame exceeds 1048576 bytes" } })
  expect(f.responses.find((r) => r.id === 3)?.result).toBe(true)
  expect(f.responses.find((r) => r.id === 4)).toMatchObject({ error: { code: -32603, message: "frame exceeds 1048576 bytes" } })
  expect(f.responses.find((r) => r.id === 5)?.result).toBe(true)

  const enc = new TextEncoder()
  const split = new ReadableStream<Uint8Array>({ start(c) { for (const b of enc.encode("é\r\n\n尾")) c.enqueue(Uint8Array.of(b)); c.close() } })
  const lines = []; for await (const l of readLines(split)) lines.push(l)
  expect(lines).toEqual([{ line: "é", bytes: 4 }, { line: "", bytes: 1 }, { line: "尾", bytes: 3 }])
  const chunk = enc.encode("é".repeat(512 * 1024)); let pulls = 0
  const huge = new ReadableStream<Uint8Array>({ pull(c) { pulls++; c.enqueue(pulls <= 16 ? chunk : enc.encode("é")) } })
  await expect(readLines(huge).next()).rejects.toThrow(`line exceeds ${MAX_LINE_BYTES} bytes`)
  expect(huge.locked).toBe(false)
})

test("stdio backpressure enforces MAX_IN_FLIGHT, stdout drain, and rejects on stdout error/close", async () => {
  const f = fixture(), writing = deferred(); let finish!: () => void
  const written: number[] = [], admitted: number[] = []
  const sink = new Writable({ highWaterMark: 1, write(line, _e, cb) { const { id } = JSON.parse(line.toString()); written.push(id); if (id !== 1) cb(); else { finish = cb; writing.resolve() } } })
  const running = runStdio({ ...f, stdout: { write: (l) => writeWithDrain(sink, l) } }, (req) => { admitted.push(req.id!); return { response: okResponse(req.id!, {}), ok: true } })
  f.send(0, "initialize"); for (let id = 1; id <= MAX_IN_FLIGHT + 1; id++) f.send(id, "tool/call"); f.send(MAX_IN_FLIGHT + 2, "shutdown"); f.close()
  await writing.promise; await new Promise<void>((r) => setImmediate(r))
  try { expect(admitted).toEqual(Array.from({ length: MAX_IN_FLIGHT + 1 }, (_, i) => i)); expect(written).toEqual([0, 1]) } finally { finish() }
  await running
  expect(written).toEqual(Array.from({ length: MAX_IN_FLIGHT + 3 }, (_, i) => i))

  for (const ev of ["error", "close"] as const) {
    const g = fixture(), w = deferred()
    const s = new Writable({ highWaterMark: 1, write(line, _e, cb) { if (JSON.parse(line.toString()).id === 0) cb(); else w.resolve() } })
    const r = runStdio({ ...g, stdout: { write: (l) => writeWithDrain(s, l) } }, (req) => ({ response: okResponse(req.id!, {}), ok: true }))
    g.send(0, "initialize"); g.send(1, "tool/call"); await w.promise
    const err = ev === "error" ? new Error("EPIPE") : undefined
    s.destroy(err)
    await expect(r).rejects.toThrow(err?.message ?? "stdout closed before drain")
    expect(g.input.locked).toBe(false)
  }
})

test("a second request completes while a Claude hook command is pending", async () => {
  const root = await makePluginDir({ hooksJson: { PreToolUse: [{ hooks: [{ type: "command", command: 'read release < "$CLAUDE_PLUGIN_ROOT/release"' }] }] } })
  const fifo = path.join(root, "release")
  await writeFile(path.join(root, "hooks/hooks.json"), JSON.stringify({ PreToolUse: [{ hooks: [{ type: "command", command: `read release < ${JSON.stringify(fifo)}` }] }] }))
  expect(Bun.spawnSync(["mkfifo", fifo]).exitCode).toBe(0)
  let ctrl!: ReadableStreamDefaultController<Uint8Array>
  const input = new ReadableStream<Uint8Array>({ start(c) { ctrl = c } }), enc = new TextEncoder(), second = deferred(), ids: number[] = []
  const send = (id: number, method: string, params: unknown) => ctrl.enqueue(enc.encode(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n"))
  const running = runAdapter({ input, version: "test", pluginId: "test", pluginDir: root, stderr: { write: () => {} }, stdout: { write: (l) => { const id = JSON.parse(l).id; ids.push(id); if (id === 3) second.resolve() } } })
  ctrl.enqueue(enc.encode(JSON.stringify(initializeRequest(1)) + "\n"))
  send(2, "hook/tool.execute.before", { session: "s", message: "m", call: "c", tool: "bash", input: {} })
  send(3, "tool/call", { session: "s", call: "c2", tool: "missing", input: {} })
  let timer: ReturnType<typeof setTimeout> | undefined
  try {
    await Promise.race([second.promise, new Promise((_, rej) => { timer = setTimeout(() => rej(new Error("second request blocked")), 1000) })])
    expect(ids).toEqual([1, 3])
  } finally {
    clearTimeout(timer); await writeFile(fifo, "release\n"); send(4, "shutdown", {}); ctrl.close(); await running
  }
})
