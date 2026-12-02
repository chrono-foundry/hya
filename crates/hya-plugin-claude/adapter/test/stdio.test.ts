import { expect, test } from "bun:test"
import { Writable } from "node:stream"
import { MAX_IN_FLIGHT, MAX_LINE_BYTES, readLines, runStdio, writeWithDrain } from "../src/stdio"
import { errorResponse, okResponse } from "../src/protocol"

function deferred() {
  let resolve!: () => void
  const promise = new Promise<void>((done) => { resolve = done })
  return { promise, resolve }
}

function fixture() {
  let controller!: ReadableStreamDefaultController<Uint8Array>
  const input = new ReadableStream<Uint8Array>({ start(value) { controller = value } })
  const responses: { id: number; result?: unknown; error?: { code: number } }[] = []
  const errors: string[] = []
  return {
    input, responses, errors,
    stdout: { write: (line: string) => { responses.push(JSON.parse(line)) } },
    stderr: { write: (line: string) => { errors.push(line) } },
    send: (id: number | undefined, method: string) => controller.enqueue(new TextEncoder().encode(JSON.stringify({ jsonrpc: "2.0", id, method, params: {} }) + "\n")),
    sendRaw: (line: string) => controller.enqueue(new TextEncoder().encode(line)),
    close: () => controller.close(),
  }
}

test("initialization is a barrier, shutdown drains calls and notifications before disposal", async () => {
  const f = fixture()
  const initialize = deferred()
  const entered = deferred()
  const held = deferred()
  const observe = deferred()
  const quick = deferred()
  const invoked: string[] = []
  const running = runStdio(f, async (request) => {
    invoked.push(request.method)
    if (request.method === "initialize") { entered.resolve(); await initialize.promise }
    if (request.method === "held") await held.promise
    if (request.method === "event") await observe.promise
    if (request.method === "quick") quick.resolve()
    return { response: request.id === undefined ? "" : okResponse(request.id, {}), ok: request.id !== undefined }
  })
  f.send(1, "initialize")
  f.send(2, "held")
  f.send(undefined, "event")
  f.send(3, "quick")
  f.send(4, "shutdown")
  f.send(5, "after-shutdown")
  await entered.promise
  expect(invoked).not.toContain("held")
  initialize.resolve()
  await quick.promise
  expect(invoked).not.toContain("shutdown")
  expect(invoked).toContain("event")
  held.resolve()
  observe.resolve()
  f.close()
  await running
  expect(invoked).toEqual(["initialize", "held", "event", "quick", "shutdown"])
  expect(f.responses.map((r) => r.id)).toEqual([1, 3, 2, 4])
})

test("an oversized UTF-8 reply returns one RPC error and keeps pipelined peers", async () => {
  const f = fixture()
  const running = runStdio(f, (request) => ({
    response: okResponse(request.id!, request.method === "oversized" ? "é".repeat(530_000) : true),
    ok: true,
  }))
  f.send(1, "initialize")
  f.send(2, "oversized")
  f.send(3, "peer")
  f.send(4, "shutdown")
  f.close()
  await running
  expect(f.responses.find((reply) => reply.id === 2)).toMatchObject({
    error: { code: -32603, message: "frame exceeds 1048576 bytes" },
  })
  expect(f.responses.find((reply) => reply.id === 3)?.result).toBe(true)
  expect(f.responses.find((reply) => reply.id === 4)?.result).toBe(true)
})

test("ordinary request limit counts both CRLF bytes", async () => {
  const f = fixture()
  const invoked: number[] = []
  const running = runStdio(f, (request) => {
    invoked.push(request.id!)
    return { response: okResponse(request.id!, true), ok: true }
  })
  const limit = 1024 * 1024
  const prefix = (id: number) => JSON.stringify({ jsonrpc: "2.0", id, method: "ordinary", params: {} })
  const frame = (id: number, bytes: number) => {
    const json = prefix(id)
    return json + " ".repeat(bytes - json.length - 2) + "\r\n"
  }
  f.send(1, "initialize")
  f.sendRaw(frame(2, limit))
  f.sendRaw(frame(3, limit + 1))
  f.send(4, "ordinary")
  f.close()
  await running
  expect(invoked).toEqual([1, 2, 4])
  expect(f.responses.find((reply) => reply.id === 2)?.result).toBe(true)
  expect(f.responses.find((reply) => reply.id === 3)).toMatchObject({
    error: { code: -32603, message: "frame exceeds 1048576 bytes" },
  })
  expect(f.responses.find((reply) => reply.id === 4)?.result).toBe(true)
})

test("a rejected request returns its own error and other requests still complete", async () => {
  const f = fixture()
  const running = runStdio(f, async (request) => {
    if (request.method === "fail") throw new Error("failed handler")
    return { response: okResponse(request.id!, {}), ok: true }
  })
  f.send(0, "initialize")
  f.send(1, "fail")
  f.send(2, "quick")
  f.close()
  await running
  expect(f.responses.find((r) => r.id === 1)?.error?.code).toBe(-32603)
  expect(f.responses.find((r) => r.id === 2)?.result).toEqual({})
})

for (const failure of ["response", "throw"] as const) {
  test(`initialization gates requests and notifications and permits retry after ${failure}`, async () => {
    const f = fixture()
    const invoked: string[] = []
    let attempts = 0
    const running = runStdio(f, async (request) => {
      invoked.push(request.method)
      if (request.method === "initialize" && attempts++ === 0) {
        if (failure === "throw") throw new Error("initialize failed")
        return { response: errorResponse(request.id!, -32602, "initialize failed"), ok: false }
      }
      return { response: okResponse(request.id!, {}), ok: true }
    })
    f.send(1, "early")
    f.send(undefined, "event")
    f.send(2, "initialize")
    f.send(3, "between")
    f.send(undefined, "initialize")
    f.send(4, "initialize")
    f.send(5, "ready")
    f.close()
    await running
    expect(invoked).toEqual(["initialize", "initialize", "ready"])
    expect(f.responses.filter((r) => r.error).map((r) => r.id)).toEqual([1, 2, 3])
    expect(f.errors).toHaveLength(2)
  })
}

test("sustained input admits calls in wire order and stops pulling at the limit", async () => {
  const count = 8192
  const encoder = new TextEncoder()
  let sent = 0
  const input = new ReadableStream<Uint8Array>({
    pull(controller) {
      if (sent > count + 1) {
        controller.close()
        return
      }
      const method = sent === 0 ? "initialize" : sent <= count ? "tool/call" : "shutdown"
      controller.enqueue(encoder.encode(JSON.stringify({ jsonrpc: "2.0", id: sent++, method }) + "\n"))
    },
  })
  const full = deferred()
  let batch = deferred()
  let active = 0
  let peak = 0
  const admitted: number[] = []
  const replies: string[] = []
  let shutdown: { active: number; written: number } | undefined
  const running = runStdio({
    input,
    stdout: { write: (line) => { replies.push(line) } },
    stderr: { write: (line) => { throw new Error(line) } },
  }, async (request) => {
    if (request.method === "tool/call") {
      admitted.push(request.id!)
      const entered = admitted.length
      peak = Math.max(peak, ++active)
      if (entered === MAX_IN_FLIGHT) full.resolve()
      const held = batch
      if (entered > MAX_IN_FLIGHT && entered % MAX_IN_FLIGHT === 0) {
        batch = deferred()
        held.resolve()
      }
      await held.promise
      active--
    } else if (request.method === "shutdown") {
      shutdown = { active, written: replies.length }
    }
    return { response: okResponse(request.id!, {}), ok: true }
  })

  await full.promise
  await new Promise<void>((resolve) => setImmediate(resolve))
  const paused = { active, sent }
  const held = batch
  batch = deferred()
  held.resolve()
  await running

  expect(paused.active).toBe(MAX_IN_FLIGHT)
  // Initialization, the admitted calls and at most one stream-prefetched chunk.
  expect(paused.sent).toBeLessThanOrEqual(MAX_IN_FLIGHT + 2)
  expect(admitted).toEqual(Array.from({ length: count }, (_, index) => index + 1))
  expect(peak).toBe(MAX_IN_FLIGHT)
  expect(shutdown).toEqual({ active: 0, written: count + 1 })
  expect(replies).toHaveLength(count + 2)
  for (const line of replies) {
    const reply = JSON.parse(line)
    expect(Object.hasOwn(reply, "result")).toBe(true)
    expect(Object.hasOwn(reply, "error")).toBe(false)
  }
})

test("line reader rejects split UTF-8 input past the byte cap before EOF", async () => {
  const encoder = new TextEncoder()
  const chunk = encoder.encode("é".repeat(512 * 1024))
  let pulls = 0
  const input = new ReadableStream<Uint8Array>({
    pull(controller) {
      pulls++
      controller.enqueue(pulls <= 16 ? chunk : encoder.encode("é"))
    },
  })
  await expect(readLines(input).next()).rejects.toThrow(`line exceeds ${MAX_LINE_BYTES} bytes`)
  expect(pulls).toBeLessThanOrEqual(18)
  expect(input.locked).toBe(false)
})

test("line reader preserves split UTF-8, CRLF, and an unterminated final line", async () => {
  const input = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const byte of new TextEncoder().encode("é\r\n\n尾")) {
        controller.enqueue(Uint8Array.of(byte))
      }
      controller.close()
    },
  })
  const lines = []
  for await (const line of readLines(input)) lines.push(line)
  expect(lines).toEqual([{ line: "é", bytes: 4 }, { line: "", bytes: 1 }, { line: "尾", bytes: 3 }])
})

test("stdout drain holds admission slots and resumes input in order", async () => {
  const f = fixture()
  const writing = deferred()
  let finishWrite!: () => void
  const written: number[] = []
  const sink = new Writable({
    highWaterMark: 1,
    write(line, _encoding, callback) {
      const { id } = JSON.parse(line.toString())
      written.push(id)
      if (id !== 1) {
        callback()
        return
      }
      finishWrite = callback
      writing.resolve()
    },
  })
  const admitted: number[] = []
  const running = runStdio({ ...f, stdout: { write: (line) => writeWithDrain(sink, line) } }, (request) => {
    admitted.push(request.id!)
    return { response: okResponse(request.id!, {}), ok: true }
  })
  f.send(0, "initialize")
  for (let id = 1; id <= MAX_IN_FLIGHT + 1; id++) f.send(id, "tool/call")
  f.send(MAX_IN_FLIGHT + 2, "shutdown")
  f.close()

  await writing.promise
  await new Promise<void>((resolve) => setImmediate(resolve))
  try {
    expect(admitted).toEqual(Array.from({ length: MAX_IN_FLIGHT + 1 }, (_, id) => id))
    expect(written).toEqual([0, 1])
  } finally {
    finishWrite()
  }
  await running
  expect(written).toEqual(Array.from({ length: MAX_IN_FLIGHT + 3 }, (_, id) => id))
  for (const event of ["drain", "error", "close"]) expect(sink.listenerCount(event)).toBe(0)
})

for (const event of ["error", "close"] as const) {
  test(`stdout ${event} rejects the adapter while stdin is still open`, async () => {
    const f = fixture()
    const writing = deferred()
    const sink = new Writable({
      highWaterMark: 1,
      write(line, _encoding, callback) {
        if (JSON.parse(line.toString()).id === 0) callback()
        else writing.resolve()
      },
    })
    const running = runStdio({ ...f, stdout: { write: (line) => writeWithDrain(sink, line) } }, (request) => {
      return { response: okResponse(request.id!, {}), ok: true }
    })
    f.send(0, "initialize")
    f.send(1, "tool/call")

    await writing.promise
    const error = event === "error" ? new Error("EPIPE") : undefined
    sink.destroy(error)
    await expect(running).rejects.toThrow(error?.message ?? "stdout closed before drain")
    for (const event of ["drain", "error", "close"]) expect(sink.listenerCount(event)).toBe(0)
    expect(f.input.locked).toBe(false)
  })
}
