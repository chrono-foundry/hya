/**
 * The TUI dev server: the mock hya.v2 backend over real HTTP+SSE, so an
 * unmodified TUI can run against it with `--server`, plus `/__dev/*` for the
 * dev tools (state, request log, scenarios). It outlives TUI restarts, so
 * the mock state does too; switching scenarios starts a fresh backend.
 */
import { join } from "node:path"
import { tuiCatalogEntry, type BundleSource, type TuiCatalogEntry } from "./bundles"
import type { FakeBackend, FakeBackendSeed } from "./mock/backend"
import { MockUnreachable } from "./mock/faults"
import { Recorder } from "./record"
import { ScenarioRunner, type RunnerEvent, type ScenarioEntry, type ScenarioRunState } from "./scenarioRunner"
import { watchTrees } from "./watch"

/**
 * One line of the dev log: an HTTP request the TUI made, a bundle TUI
 * rebuilt after its files changed, a scenario started (the TUI restarts),
 * a gallery run, a saved recording, or a scenario action, timeline step,
 * or error.
 */
export type LogEntry =
  | { kind: "request"; at: string; method: string; path: string; status: number; ms: number }
  | ({ kind: "bundle"; at: string } & BundleState)
  | { kind: "scenario"; at: string; id: string }
  | { kind: "gallery"; at: string; state: "started" | "done" | "failed"; ms?: number; error?: string }
  | { kind: "recorded"; at: string; file: string }
  | ({ at: string } & RunnerEvent)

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
  /** The real server the TUI's requests go to instead of the mock (recording mode). */
  proxy?: string
  /** The session the TUI has open (its latest stream with descendants), which a restarted TUI reopens. */
  session?: string
  bundles: BundleState[]
  /** The running scenario, if any. */
  scenario?: ScenarioRunState
  scenarios: { id: string; file: string; description?: string; error?: string }[]
  /** The open session's bundle state (`SessionInfo.extensions`). */
  extensions?: Record<string, unknown>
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
  scenarios?: ScenarioEntry[]
  /** The scenario to start in (default `empty` when it is among `scenarios`). */
  scenario?: string
  /** Where dev/gallery.ts writes the gallery served at `/__dev/gallery/`. */
  galleryDir?: string
  /** Forward `/v2` to this server instead of the mock, and save what the TUI saw as a scenario (dev/record.ts). */
  proxy?: string
}

export interface DevServer {
  url: string
  /** The running scenario's backend; replaced by `selectScenario`. */
  readonly backend: FakeBackend
  state(): DevState
  /** Start scenario `id` over; a TUI run by dev/tui.ts restarts into it. */
  selectScenario(id: string): void
  /** Rebuild every bundle row; announce `catalogUpdated` when any digest changed. Returns the changed IDs. */
  reloadBundles(): string[]
  stop(): Promise<void>
}

const logLimit = 500
const sessionStream = /^\/v2\/sessions\/([^/]+)\/events\/stream$/

export function startDevServer(options: DevServerOptions = {}): DevServer {
  const sources = options.bundles ?? []
  const bundles = new Map<string, BundleState>()
  const rows = new Map<string, TuiCatalogEntry>()
  const log: LogEntry[] = []
  const logSinks = new Set<ReadableStreamDefaultController<Uint8Array>>()
  const encoder = new TextEncoder()
  const runner = new ScenarioRunner(options.scenarios ?? [], { hydrate: true, ...options.seed }, (event) => record({ at: new Date().toISOString(), ...event }), options.scenario)
  let seededRows = runner.backend.tuiExtensions
  let session: string | undefined
  const recorder = options.proxy ? new Recorder(options.proxy.replace(/\/$/, "")) : undefined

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
    runner.backend.tuiExtensions = [...seededRows, ...rows.values()]
    return changed
  }

  function record(entry: LogEntry): void {
    log.push(entry)
    if (log.length > logLimit) log.shift()
    const frame = encoder.encode(`data: ${JSON.stringify(entry)}\n\n`)
    for (const sink of logSinks) sink.enqueue(frame)
  }

  /** The log as SSE: the buffered entries first unless `replay` is false, then live ones. */
  function logStream(signal: AbortSignal, replay: boolean): Response {
    let sink: ReadableStreamDefaultController<Uint8Array> | undefined
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        sink = controller
        controller.enqueue(encoder.encode(": open\n\n"))
        if (replay) for (const entry of log) controller.enqueue(encoder.encode(`data: ${JSON.stringify(entry)}\n\n`))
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
    if (changed.length) runner.backend.emitGlobal({ catalogUpdated: {} })
    return changed
  }

  function selectScenario(id: string): void {
    runner.select(id)
    seededRows = runner.backend.tuiExtensions
    rebuild()
    session = undefined
    record({ kind: "scenario", at: new Date().toISOString(), id })
  }
  const unwatch = options.watch && sources.length ? watchTrees(sources.map((s) => s.dir), () => reloadBundles()) : undefined
  rebuild()

  const gallery = galleryRunner(options.galleryDir, sources, record)

  const state = (): DevState => {
    const scenario = runner.state()
    const extensions = runner.backend.sessions.find((s) => s.id === session)?.extensions
    return {
      ...(options.tuiUrl ? { tui: options.tuiUrl } : {}),
      ...(recorder ? { proxy: recorder.upstream } : {}),
      ...(session ? { session } : {}),
      bundles: [...bundles.values()],
      ...(scenario ? { scenario } : {}),
      scenarios: runner.entries.map((e) => ({ id: e.id, file: e.file, ...(e.scenario ? { description: e.scenario.description } : {}), ...(e.error ? { error: e.error } : {}) })),
      ...(extensions ? { extensions } : {}),
    }
  }

  /** `POST /__dev/<what>` with a JSON body; a bad request answers 400 with the reason. */
  async function control(what: string, request: Request): Promise<Response> {
    if (request.method !== "POST") return new Response("POST only", { status: 405 })
    const body = await request.json() as { id?: unknown; label?: unknown; op?: unknown; name?: unknown }
    try {
      if (what === "record" && recorder && typeof body.name === "string") {
        const file = await recorder.save(body.name)
        record({ kind: "recorded", at: new Date().toISOString(), file })
        return Response.json({ file })
      }
      if (recorder) return new Response(`/__dev/${what} is off while proxying to ${recorder.upstream}`, { status: 400 })
      if (what === "scenario" && typeof body.id === "string") selectScenario(body.id)
      else if (what === "action" && typeof body.label === "string") void runner.action(body.label)
      else if (what === "timeline" && body.op === "step") void runner.step()
      else if (what === "timeline" && body.op === "play") void runner.play()
      else if (what === "timeline" && body.op === "pause") runner.pause()
      else return new Response(`bad /__dev/${what} body: ${JSON.stringify(body)}`, { status: 400 })
    } catch (error) {
      return new Response(error instanceof Error ? error.message : String(error), { status: 400 })
    }
    return Response.json(state())
  }

  const server = Bun.serve({
    hostname: options.hostname ?? "127.0.0.1",
    port: options.port ?? 0,
    // SSE streams stay open for the TUI's whole life.
    idleTimeout: 0,
    async fetch(request) {
      const url = new URL(request.url)
      if (url.pathname === "/") return new Response(Bun.file(join(import.meta.dir, "page.html")))
      if (url.pathname === "/__dev/state") return Response.json(state())
      if (url.pathname === "/__dev/log") return logStream(request.signal, url.searchParams.get("replay") !== "0")
      if (url.pathname === "/__dev/gallery" || url.pathname.startsWith("/__dev/gallery/")) return gallery.serve(url.pathname.slice("/__dev/gallery".length))
      const controlPath = /^\/__dev\/(scenario|action|timeline|record)$/.exec(url.pathname)
      if (controlPath) return control(controlPath[1]!, request)
      if (!url.pathname.startsWith("/v2/")) return new Response("not found", { status: 404 })
      const started = performance.now()
      const body = request.method === "GET" || request.method === "HEAD" ? undefined : await request.text()
      recorder?.saw(request.method, url)
      const response = recorder ? await forward(recorder.upstream, request, url, body) : await runner.backend.fetcher(request.url, { method: request.method, ...(body ? { body } : {}), signal: request.signal })
        // HTTP cannot refuse a connection it already accepted; the nearest is a gateway error.
        .catch((error: unknown) => {
          if (error instanceof MockUnreachable) return new Response(error.message, { status: 502 })
          throw error
        })
      // The open session's stream includes its descendants; a pane following one child does not.
      const opened = sessionStream.exec(url.pathname)
      if (opened && response.ok && url.searchParams.get("includeDescendants") === "true") session = decodeURIComponent(opened[1]!)
      record({ kind: "request", at: new Date().toISOString(), method: request.method, path: `${url.pathname}${url.search}`, status: response.status, ms: Math.round(performance.now() - started) })
      return response
    },
  })

  return {
    url: server.url.href.replace(/\/$/, ""),
    get backend() {
      return runner.backend
    },
    state,
    selectScenario,
    reloadBundles() {
      return reloadBundles()
    },
    async stop() {
      unwatch?.()
      await gallery.stop()
      runner.pause()
      runner.backend.closeAllStreams()
      for (const sink of logSinks) sink.close()
      logSinks.clear()
      await server.stop(true)
    },
  }
}

const packageDir = join(import.meta.dir, "..")

/**
 * Runs dev/gallery.ts into `dir` on the first visit to `/__dev/gallery`, then
 * again whenever the TUI source, the dev scenarios, or a bundle changes (one
 * run at a time; changes during a run queue one more).
 */
function galleryRunner(dir: string | undefined, sources: BundleSource[], record: (entry: LogEntry) => void) {
  let running: ReturnType<typeof Bun.spawn> | undefined
  let again = false
  let unwatch: (() => void) | undefined
  let stopped = false
  const now = () => new Date().toISOString()

  function run(): void {
    if (running) return void (again = true)
    const started = performance.now()
    record({ kind: "gallery", at: now(), state: "started" })
    const child = Bun.spawn([process.execPath, join(import.meta.dir, "gallery.ts"), "--out", dir!, ...sources.flatMap((s) => ["--bundle", s.dir])], { cwd: packageDir, stdout: "ignore", stderr: "pipe" })
    running = child
    void Promise.all([child.exited, new Response(child.stderr).text()]).then(([code, stderr]) => {
      running = undefined
      if (stopped) return
      const ms = Math.round(performance.now() - started)
      if (code === 0) record({ kind: "gallery", at: now(), state: "done", ms })
      else record({ kind: "gallery", at: now(), state: "failed", ms, error: stderr.trim().split("\n").slice(-5).join("\n") || `exit ${code}` })
      if (again) {
        again = false
        run()
      }
    })
  }

  return {
    async serve(rest: string): Promise<Response> {
      if (!dir) return new Response("the gallery is off (no galleryDir)", { status: 404 })
      // The gallery's links are relative, so it lives under a trailing slash.
      if (!rest) return new Response(null, { status: 308, headers: { location: "/__dev/gallery/" } })
      if (!unwatch) {
        unwatch = watchTrees([join(packageDir, "src"), join(packageDir, "dev"), ...sources.map((s) => s.dir)], () => run(), 300)
        run()
      }
      if (rest !== "/" && !/^\/[\w.-]+\.txt$/.test(rest)) return new Response("not found", { status: 404 })
      const file = Bun.file(join(dir, rest === "/" ? "index.html" : rest))
      if (await file.exists()) return new Response(file, { headers: { "cache-control": "no-store" } })
      if (rest !== "/") return new Response("not found", { status: 404 })
      return new Response(`<!doctype html><meta charset="utf-8"><title>hya TUI gallery</title>
<body style="background:#0f1115;color:#8b93a1;font:13px sans-serif;padding:16px">Rendering every scenario; this page reloads when the gallery is ready.
<pre id="error" style="color:#e5737a"></pre>
<script>new EventSource("/__dev/log?replay=0").onmessage = (e) => {
  const entry = JSON.parse(e.data)
  if (entry.kind === "gallery" && entry.state === "done") location.reload()
  if (entry.kind === "gallery" && entry.state === "failed") document.getElementById("error").textContent = entry.error
}</script>`, { headers: { "content-type": "text/html; charset=utf-8" } })
    },
    async stop(): Promise<void> {
      unwatch?.()
      stopped = true
      running?.kill()
      await running?.exited
    },
  }
}

/** `request` sent on to `upstream` as is; the response streams back. */
async function forward(upstream: string, request: Request, url: URL, body: string | undefined): Promise<Response> {
  const headers = new Headers(request.headers)
  headers.delete("host")
  const response = await fetch(`${upstream}${url.pathname}${url.search}`, { method: request.method, headers, ...(body ? { body } : {}), signal: request.signal, redirect: "manual" })
  // fetch already decoded the body.
  const out = new Headers(response.headers)
  out.delete("content-encoding")
  out.delete("content-length")
  return new Response(response.body, { status: response.status, headers: out })
}
