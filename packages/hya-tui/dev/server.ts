/**
 * The TUI dev server: the mock hya.v2 backend over real HTTP+SSE, so an
 * unmodified TUI can run against it with `--server`, plus `/__dev/*` for the
 * dev tools (state, request log). It outlives TUI restarts, so the mock
 * state does too.
 */
import { join } from "node:path"
import { tuiCatalogEntry, type BundleSource, type TuiCatalogEntry } from "./bundles"
import { FakeBackend, type FakeBackendSeed } from "./mock/backend"
import { watchTrees } from "./watch"

/** One line of the dev log: an HTTP request the TUI made, or a bundle TUI rebuilt after its files changed. */
export type LogEntry =
  | { kind: "request"; at: string; method: string; path: string; status: number; ms: number }
  | ({ kind: "bundle"; at: string } & BundleState)

export interface BundleState {
  id: string
  dir: string
  digest?: string
  /** Why the bundle's TUI row could not be built (it is left out of the catalog). */
  error?: string
}

export interface DevState {
  /** The terminal page running the TUI. */
  tui?: string
  /** The session the TUI streams most recently, which a restarted TUI reopens. */
  session?: string
  bundles: BundleState[]
}

export interface DevServerOptions {
  hostname?: string
  port?: number
  seed?: FakeBackendSeed
  bundles?: BundleSource[]
  /** Rebuild a bundle's TUI row when a file in its folder changes. */
  watch?: boolean
  /** The terminal page running the TUI, embedded by the dev page at `/`. */
  tuiUrl?: string
}

export interface DevServer {
  url: string
  backend: FakeBackend
  state(): DevState
  /** Rebuild every bundle row; announce `catalogUpdated` when any digest changed. Returns the changed IDs. */
  reloadBundles(): string[]
  stop(): Promise<void>
}

const logLimit = 500
const sessionStream = /^\/v2\/sessions\/([^/]+)\/events\/stream$/

export function startDevServer(options: DevServerOptions = {}): DevServer {
  const backend = new FakeBackend({ hydrate: true, ...options.seed })
  const sources = options.bundles ?? []
  const seededRows = backend.tuiExtensions
  const bundles = new Map<string, BundleState>()
  const rows = new Map<string, TuiCatalogEntry>()
  const log: LogEntry[] = []
  const logSinks = new Set<ReadableStreamDefaultController<Uint8Array>>()
  const encoder = new TextEncoder()
  let session: string | undefined

  function rebuild(): string[] {
    const changed: string[] = []
    for (const source of sources) {
      const before = rows.get(source.id)?.preparedDigest
      try {
        const row = tuiCatalogEntry(source.dir)
        rows.set(source.id, row)
        bundles.set(source.id, { id: source.id, dir: source.dir, digest: row.preparedDigest })
      } catch (error) {
        rows.delete(source.id)
        bundles.set(source.id, { id: source.id, dir: source.dir, error: error instanceof Error ? error.message : String(error) })
      }
      if (rows.get(source.id)?.preparedDigest !== before) changed.push(source.id)
    }
    backend.tuiExtensions = [...seededRows, ...rows.values()]
    return changed
  }
  rebuild()

  function record(entry: LogEntry): void {
    log.push(entry)
    if (log.length > logLimit) log.shift()
    const frame = encoder.encode(`data: ${JSON.stringify(entry)}\n\n`)
    for (const sink of logSinks) sink.enqueue(frame)
  }

  function logStream(signal: AbortSignal): Response {
    let sink: ReadableStreamDefaultController<Uint8Array> | undefined
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        sink = controller
        controller.enqueue(encoder.encode(": open\n\n"))
        for (const entry of log) controller.enqueue(encoder.encode(`data: ${JSON.stringify(entry)}\n\n`))
        logSinks.add(controller)
        signal.addEventListener("abort", () => logSinks.delete(controller), { once: true })
      },
      cancel() {
        if (sink) logSinks.delete(sink)
      },
    })
    return new Response(stream, { headers: { "content-type": "text/event-stream", "cache-control": "no-store" } })
  }

  function reloadBundles(): string[] {
    const changed = rebuild()
    for (const id of changed) record({ kind: "bundle", at: new Date().toISOString(), ...bundles.get(id)! })
    if (changed.length) backend.emitGlobal({ catalogUpdated: {} })
    return changed
  }
  const unwatch = options.watch && sources.length ? watchTrees(sources.map((s) => s.dir), () => reloadBundles()) : undefined

  const state = (): DevState => ({ ...(options.tuiUrl ? { tui: options.tuiUrl } : {}), ...(session ? { session } : {}), bundles: [...bundles.values()] })

  const server = Bun.serve({
    hostname: options.hostname ?? "127.0.0.1",
    port: options.port ?? 0,
    // SSE streams stay open for the TUI's whole life.
    idleTimeout: 0,
    async fetch(request) {
      const url = new URL(request.url)
      if (url.pathname === "/") return new Response(Bun.file(join(import.meta.dir, "page.html")))
      if (url.pathname === "/__dev/state") return Response.json(state())
      if (url.pathname === "/__dev/log") return logStream(request.signal)
      if (!url.pathname.startsWith("/v2/")) return new Response("not found", { status: 404 })
      const started = performance.now()
      const body = request.method === "GET" || request.method === "HEAD" ? undefined : await request.text()
      const response = await backend.fetcher(request.url, { method: request.method, ...(body ? { body } : {}), signal: request.signal })
      const opened = sessionStream.exec(url.pathname)
      if (opened && response.ok) session = decodeURIComponent(opened[1]!)
      record({ kind: "request", at: new Date().toISOString(), method: request.method, path: `${url.pathname}${url.search}`, status: response.status, ms: Math.round(performance.now() - started) })
      return response
    },
  })

  return {
    url: server.url.href.replace(/\/$/, ""),
    backend,
    state,
    reloadBundles() {
      return reloadBundles()
    },
    async stop() {
      unwatch?.()
      backend.closeAllStreams()
      for (const sink of logSinks) sink.close()
      logSinks.clear()
      await server.stop(true)
    },
  }
}
