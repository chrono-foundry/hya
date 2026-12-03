/** Shared stdio runtime. `xtask gen-plugin` checks the Claude adapter copy. */
import { Buffer } from "node:buffer"
import type { Writable } from "node:stream"
import { HOOK_METHODS } from "./wire.gen"
import { ERROR_CODES, errorResponse, parseJsonRpcRequest, type JsonRpcMessage } from "./protocol"

export type TextSink = { readonly write: (data: string) => unknown }
export type HandledRequest = { readonly response: string; readonly ok: boolean }

export const MAX_IN_FLIGHT = 64
const DEFAULT_LINE_BYTES = 1024 * 1024
export const MAX_LINE_BYTES = 16 * 1024 * 1024

export function writeWithDrain(stdout: Writable, line: string): void | Promise<void> {
  if (stdout.destroyed || stdout.writableEnded) {
    throw stdout.errored ?? new Error("adapter stdout closed")
  }
  if (stdout.write(line)) return

  return new Promise((resolve, reject) => {
    const cleanup = () => {
      stdout.off("drain", onDrain)
      stdout.off("error", onError)
      stdout.off("close", onClose)
    }
    const onDrain = () => { cleanup(); resolve() }
    const onError = (error: Error) => { cleanup(); reject(error) }
    const onClose = () => onError(new Error("adapter stdout closed before drain"))
    stdout.once("drain", onDrain)
    stdout.once("error", onError)
    stdout.once("close", onClose)
  })
}

export async function* readLines(input: ReadableStream<Uint8Array>, signal?: AbortSignal): AsyncGenerator<{ line: string; bytes: number }> {
  const reader = input.getReader()
  const decoder = new TextDecoder()
  let cancelled: Promise<void> | undefined
  const cancel = () => { cancelled = reader.cancel() }
  signal?.addEventListener("abort", cancel, { once: true })
  let buffered = ""
  let bytes = 0
  try {
    while (true) {
      signal?.throwIfAborted()
      const { value: chunk, done } = await reader.read()
      signal?.throwIfAborted()
      if (done) break
      for (let start = 0; start < chunk.length;) {
        const newline = chunk.indexOf(10, start)
        const end = newline < 0 ? chunk.length : newline
        bytes += end - start + (newline < 0 ? 0 : 1)
        if (bytes > MAX_LINE_BYTES) {
          throw new Error(`adapter stdin line exceeds ${MAX_LINE_BYTES} bytes`)
        }
        if (newline < 0) {
          buffered += decoder.decode(chunk.subarray(start), { stream: true })
          break
        }
        // Include LF in the decode so the decoder ends any unfinished UTF-8 sequence.
        buffered += decoder.decode(chunk.subarray(start, newline + 1), { stream: true })
        const line = buffered.slice(0, -1).replace(/\r$/, "")
        yield { line, bytes }
        bytes = 0
        buffered = ""
        signal?.throwIfAborted()
        start = newline + 1
      }
    }
    const tail = buffered + decoder.decode()
    if (tail.length > 0) yield { line: tail.replace(/\r$/, ""), bytes }
  } finally {
    signal?.removeEventListener("abort", cancel)
    try {
      await (cancelled ?? reader.cancel())
    } finally {
      reader.releaseLock()
    }
  }
}

/** Initialize is a barrier. Shutdown stops admission and drains before disposal. */
export async function runStdio(
  options: { readonly input: ReadableStream<Uint8Array>; readonly stdout: TextSink; readonly stderr: TextSink },
  handle: (request: JsonRpcMessage) => HandledRequest | Promise<HandledRequest>,
): Promise<void> {
  const transport = new AbortController()
  let active = 0
  let requestFinished: (() => void) | undefined
  // A single waiter avoids attaching a new Promise.race to long-running requests
  // each time a faster request frees a slot.
  const waitForRequest = () => new Promise<void>((resolve) => { requestFinished = resolve })
  const drain = async () => {
    while (active > 0) {
      transport.signal.throwIfAborted()
      await waitForRequest()
    }
    transport.signal.throwIfAborted()
  }
  const ids = new Set<number>()
  let initialized = false
  let output = Promise.resolve()
  const write = (line: string) => {
    output = output.then(async () => { if (line.length > 0) await options.stdout.write(line) })
    return output
  }
  const oversized = (id: number, limit: number) => errorResponse(
    id, ERROR_CODES.INTERNAL_ERROR, `frame exceeds ${limit} bytes`,
  )
  const dispatch = async (request: JsonRpcMessage, limit: number) => {
    let handled: HandledRequest
    try {
      handled = await handle(request)
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      if (request.id === undefined) {
        await options.stderr.write(`notification ${request.method}: ${message}\n`)
        return false
      }
      handled = { response: errorResponse(request.id, ERROR_CODES.INTERNAL_ERROR, message), ok: false }
    }
    if (Buffer.byteLength(handled.response) > limit) {
      if (request.id !== undefined) await write(oversized(request.id, limit))
      return false
    }
    await write(handled.response)
    return handled.ok
  }
  for await (const { line, bytes } of readLines(options.input, transport.signal)) {
    if (line.length === 0) continue
    const parsed = parseJsonRpcRequest(line)
    if (!parsed.ok) {
      await options.stderr.write(`invalid JSON-RPC request: ${parsed.message}\n`)
      continue
    }
    const request = parsed.request
    const params = request.params
    const limit = request.method === HOOK_METHODS.ChatParams
      && typeof params === "object" && params !== null
      && "scope" in params && params.scope === "full_history"
      ? MAX_LINE_BYTES : DEFAULT_LINE_BYTES
    if (bytes > limit) {
      if (request.id !== undefined) await write(oversized(request.id, limit))
      continue
    }
    if (request.id !== undefined && request.method === "initialize") {
      if (initialized) {
        await write(errorResponse(request.id, ERROR_CODES.INVALID_PARAMS, "adapter already initialized"))
        continue
      }
      initialized = await dispatch(request, limit)
      continue
    }
    if (request.id !== undefined && request.method === "shutdown") {
      await drain()
      await dispatch(request, limit)
      return
    }
    if (!initialized) {
      if (request.id === undefined) {
        await options.stderr.write(`notification ${request.method}: adapter not initialized; ignored\n`)
      } else {
        await write(errorResponse(request.id, ERROR_CODES.INVALID_PARAMS, "adapter not initialized"))
      }
      continue
    }
    if (request.id !== undefined && ids.has(request.id)) {
      await write(errorResponse(request.id, ERROR_CODES.INVALID_PARAMS, "duplicate active request id"))
      continue
    }
    if (request.id !== undefined) ids.add(request.id)
    active++
    void dispatch(request, limit).catch((error) => transport.abort(error)).finally(() => {
      active--
      if (request.id !== undefined) ids.delete(request.id)
      requestFinished?.()
      requestFinished = undefined
    })
    if (active === MAX_IN_FLIGHT) {
      await waitForRequest()
      transport.signal.throwIfAborted()
    }
  }
  await drain()
}
