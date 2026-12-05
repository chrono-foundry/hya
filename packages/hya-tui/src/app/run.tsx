/**
 * Start the TUI: the backend (src/launch.ts; ADR-0023: the database's
 * running daemon, else one started with `hya server start`) unless
 * `--server` names one, the preferences file (src/prefs.ts: the saved theme
 * and vim mode), `tui.toml` (app/structure.ts: the component structure and
 * pane tree), then the renderer, store, controller, Solid tree, and the
 * initial load.
 *
 * `--server` with `--db` (bare `hya` passes both to every TUI it starts,
 * WebUI tabs included): the URL is tried first; when it does not answer, the
 * database's daemon is found or started instead.
 *
 * When the TUI knows its database it also replaces a lost server
 * (app/reconnect.ts). A fixed `--server` without `--db` is never replaced.
 *
 * `/connect-remote` runs `hya bridge` (the same binary lookup as the daemon
 * start: `--hya`, `HYA_BIN`, PATH; src/bridge.ts) and moves to its loopback
 * URL; `/disconnect-remote` comes back to the database's daemon (found or
 * started) or to a fixed local `--server`. A TUI started remote (bare
 * `hya --connect`: `--remote --server-label`, no `--db`) has no local
 * backend to come back to. Its `--server` is bare `hya --connect`'s bridge,
 * whose token comes in `HYA_SERVER_TOKEN` (never argv): read once at
 * startup and removed from the environment together with `HYA_RELAY_LINK`,
 * so no child (editor, shell, bridge) inherits either.
 *
 * Lifecycle: every way out runs `shutdown()` once: restore the terminal,
 * settle the open session (app/sessionKeeper.ts: archive a used one on a
 * graceful exit, at most 2 s), then exit.
 * The backend daemon keeps running. The way out decides the session's fate:
 * Ctrl+C twice or `/exit` archive it (graceful); Ctrl+D or `/to-background`
 * leave it running; a signal (SIGINT, SIGTERM, SIGHUP; the WebUI host sends
 * SIGHUP when its tab closes) never archives. An unused session this client
 * created costs nothing on the way out: the daemon drops it once no client
 * watches it (a kill included). A backend that
 * cannot be reached or started is reported on stderr with the tail of its
 * output, and the TUI exits with status 1 before it takes over the terminal.
 * After `hya server restart` a supervised TUI (src/main.ts) reloads: it asks
 * its supervisor to start it again on the open session with the unsent
 * draft (src/reload.ts) and exits with status 75, leaving the session as a
 * signal does. A supervisor that disappears ends the TUI (SIGHUP's status).
 */
import { existsSync, readFileSync, watch as watchFs, type FSWatcher } from "node:fs"
import { basename, dirname } from "node:path"
import { startupMark } from "../startup"
import { extensionManager } from "../extensions/manager"
import { extensionCacheRoot } from "../extensions/install"
import { createCliRenderer, type CliRenderer } from "@opentui/core"
import { render } from "@opentui/solid"
import type { Options, WebInfo } from "../cli"
import { HyaClient } from "../client"
import type { GrpcHyaClient } from "../grpc_client"
import { BackendError, connectOrStart, defaultDatabase, findRunningServer, probeHealth, resolveHyaBinary, type Connection } from "../launch"
import { startBridge, takeServerToken } from "../bridge"
import { loadPreferences, preferencesPath } from "../prefs"
import { tuiConfigPath } from "../config/tuiConfig"
import { editFile } from "../composer/editor"
import { createStructureController } from "./structure"
import { colors, setTerminalThemeMode, terminalModeFromEnv } from "../theme"
import { webNotice } from "../state/format"
import { createAppStore, type BackendInfo } from "../state/store"
import { TitleWriter, titleFromState } from "../title"
import { createEffect, createRoot } from "solid-js"
import { App } from "./App"
import { AppContext } from "./context"
import { createController, type Controller } from "./controller"
import type { ExitMode } from "./sessionKeeper"
import { reloadArguments, reloadExitCode, requestReload, type ReloadState, type Supervision } from "../reload"

const exitSignals = { SIGINT: 130, SIGTERM: 143, SIGHUP: 129 } as const

const sameUrl = (a: string, b: string): boolean => a.replace(/\/+$/, "") === b.replace(/\/+$/, "")

interface ServerReadyPayload {
  url?: string
  pid?: number
  version?: string
  startedAt?: number
  db?: string
  started?: boolean
  error?: string
}

function tryReadJsonSync<T>(filePath: string): T | undefined {
  try {
    const text = readFileSync(filePath, "utf8")
    if (!text.trim()) return undefined
    return JSON.parse(text) as T
  } catch {
    return undefined
  }
}

/**
 * Wait until an atomically written JSON readiness file appears and parses,
 * using `fs.watch` on its parent directory plus a lightweight fallback poll.
 *
 * Checks synchronously and attaches the watcher synchronously before returning
 * so callers can overlap file waiting with `createCliRenderer()` without
 * missing an atomic rename or incurring a microtask delay.
 */
function waitForJsonFile<T>(filePath: string, timeoutMs: number, signal: AbortSignal): Promise<T | undefined> {
  const immediate = tryReadJsonSync<T>(filePath)
  if (immediate !== undefined || signal.aborted) return Promise.resolve(immediate)
  const dir = dirname(filePath)
  const target = basename(filePath)
  return new Promise<T | undefined>((resolve) => {
    let settled = false
    let watcher: FSWatcher | undefined
    const finish = (value: T | undefined): void => {
      if (settled) return
      settled = true
      clearTimeout(deadline)
      clearInterval(poll)
      signal.removeEventListener("abort", onAbort)
      try { watcher?.close() } catch { /* ignore */ }
      resolve(value)
    }
    const onAbort = () => finish(undefined)
    const check = () => {
      const value = tryReadJsonSync<T>(filePath)
      if (value !== undefined) finish(value)
    }
    signal.addEventListener("abort", onAbort, { once: true })
    const deadline = setTimeout(() => finish(undefined), timeoutMs)
    deadline.unref?.()
    let watching = false
    try {
      watcher = watchFs(dir, (_event, name) => {
        if (!name || name === target) check()
      })
      watcher.on("error", () => { /* fallback poll continues */ })
      watching = true
    } catch { /* parent may not be watchable; fallback poll continues */ }
    const poll = setInterval(check, watching ? 25 : 5)
    poll.unref?.()
    // Re-check once synchronously after attaching the watcher to close the check-then-watch race.
    check()
  })
}

function takeVerifiedServerMeta(env: Record<string, string | undefined>): { verified: boolean; pid?: number; startedAt?: number } {
  const verified = env.HYA_SERVER_VERIFIED === "1"
  const rawPid = Number(env.HYA_SERVER_PID)
  const rawStartedAt = Number(env.HYA_SERVER_STARTED_AT)
  delete env.HYA_SERVER_VERIFIED
  delete env.HYA_SERVER_PID
  delete env.HYA_SERVER_STARTED_AT
  return {
    verified,
    ...(Number.isInteger(rawPid) && rawPid > 0 ? { pid: rawPid } : {}),
    ...(Number.isFinite(rawStartedAt) && rawStartedAt > 0 ? { startedAt: rawStartedAt } : {}),
  }
}

/** How this app process was started (src/main.ts). */
export interface Launch {
  /** The command line after the entry script: the base of a reload's (src/reload.ts `reloadArguments`). */
  argv: string[]
  /** Run by the supervisor (src/supervisor.ts): only then can the app reload itself. */
  supervision?: Supervision
  /** Started by a reload: the draft to put back. */
  reloaded?: ReloadState
}

/** The status notice of an app a reload started. */
export const reloadedNotice = "TUI reloaded (hya server restart)"

export async function run(options: Options, launch: Launch = { argv: [] }): Promise<void> {
  startupMark("tui_modules_loaded")
  // First, before anything can spawn a child. The token belongs to `--server` only.
  const envToken = takeServerToken()
  const verifiedMeta = takeVerifiedServerMeta(process.env)
  let serverToken = options.server ? envToken : undefined
  const watchAbort = new AbortController()
  let renderer: CliRenderer | undefined
  let pendingFocusAttach: ((r: CliRenderer) => void) | undefined
  let controller: Controller | undefined
  let grpcClient: GrpcHyaClient | undefined
  const store = createAppStore()
  // The terminal title (src/title.ts): written straight to stdout like the notification sequences below.
  const title = new TitleWriter((sequence) => { process.stdout.write(sequence) })
  let stopping = false
  const shutdown = async (code: number, mode: ExitMode, message?: string): Promise<void> => {
    // Once: `renderer.destroy()` re-enters here synchronously (its "destroy" event).
    if (stopping) return
    stopping = true
    watchAbort.abort()
    try {
      if (renderer && !renderer.isDestroyed) renderer.destroy()
    } catch {
      // The terminal is being torn down anyway.
    }
    // After the renderer's own teardown, which clears the title: restore the one saved at start.
    title.stop()
    if (message) process.stderr.write(`hya-tui: ${message}\n`)
    await extensionManager.stopAll().catch(() => undefined)
    await controller?.close(mode).catch(() => undefined)
    grpcClient?.close()
    process.exit(code)
  }
  // A signal is never a graceful exit: the session keeps running (no archive).
  for (const [signal, code] of Object.entries(exitSignals)) process.on(signal, () => void shutdown(code, "signal"))
  // The supervisor went away (killed outright): its terminal belongs to nobody now; leave it.
  const supervision = launch.supervision
  if (supervision) setInterval(() => { if (process.ppid !== supervision.parent) void shutdown(exitSignals.SIGHUP, "signal") }, 1000).unref()

  // The database whose daemon this TUI uses: `--db`, or the default without an explicit transport.
  const db = options.grpc ? undefined : options.db ?? (options.server ? undefined : defaultDatabase(process.env))
  const connect = (): Promise<Connection> => {
    const binary = resolveHyaBinary({ flag: options.hya, env: process.env })
    return connectOrStart({ bin: binary.path, directory: options.directory, db: db! })
  }
  const daemonInfo = (connection: Connection): BackendInfo => ({ pid: connection.pid, db: connection.db, startedAt: connection.startedAt })

  let server = options.grpc ? `grpc://${options.grpc}` : options.server
  let backend: BackendInfo | undefined
  let concurrentColdStart = !server && !options.grpc && Boolean(options.serverReadyFile)
  let serverReadyPromise: Promise<ServerReadyPayload | undefined> | undefined
  if (concurrentColdStart) {
    const readyNow = tryReadJsonSync<ServerReadyPayload>(options.serverReadyFile!)
    if (readyNow?.url) {
      server = readyNow.url
      backend = {
        ...(db ? { db } : readyNow.db ? { db: readyNow.db } : {}),
        ...(typeof readyNow.pid === "number" ? { pid: readyNow.pid } : {}),
        ...(typeof readyNow.startedAt === "number" ? { startedAt: readyNow.startedAt } : {}),
      }
      concurrentColdStart = false
      startupMark("tui_backend_connected")
    } else if (readyNow?.error) {
      process.stderr.write(`hya-tui: could not start the hya server: ${readyNow.error}\n`)
      process.exit(1)
    } else {
      serverReadyPromise = waitForJsonFile<ServerReadyPayload>(options.serverReadyFile!, 60_000, watchAbort.signal)
    }
  }

  if (!concurrentColdStart && !backend) {
    try {
      if (server && verifiedMeta.verified) {
        // Bare `hya` already verified this server URL via /v2/health just before exec:
        // skip redundant health probe and discovery file lookup on the hot path.
        backend = db
          ? { db, ...(verifiedMeta.pid !== undefined ? { pid: verifiedMeta.pid } : {}), ...(verifiedMeta.startedAt !== undefined ? { startedAt: verifiedMeta.startedAt } : {}) }
          : { explicit: true }
      } else {
        if (server && db && !(await probeHealth(server, fetch, undefined, serverToken))) {
          process.stdout.write(`hya-tui: ${server} does not answer; using the hya server daemon of ${db}…\n`)
          server = undefined
          serverToken = undefined
        }
        if (!server) {
          process.stdout.write(`hya-tui: connecting to the hya server daemon of ${db}, or starting one…\n`)
          const connection = await connect()
          server = connection.url
          backend = daemonInfo(connection)
          process.stdout.write(`hya-tui: ${connection.started ? "started" : "using"} the hya server daemon pid ${connection.pid} at ${connection.url}\n`)
        } else if (db) {
          // Bare `hya`'s TUIs: name the daemon behind the URL for `/status`.
          const found = await findRunningServer(db, options.directory)
          backend = found && sameUrl(found.url, server) ? { pid: found.pid, db, startedAt: found.startedAt } : { db }
        } else {
          backend = { explicit: true }
        }
      }
    } catch (error) {
      const detail = error instanceof BackendError && error.detail ? `\n--- hya server start output (last lines) ---\n${error.detail}\n` : ""
      process.stderr.write(`hya-tui: could not reach or start the hya server: ${error instanceof Error ? error.message : String(error)}${detail}\n`)
      process.exit(1)
    }
    startupMark("tui_backend_connected")
  } else {
    backend = db ? { db } : undefined
  }
  // Preferences first, so the first frame already uses the saved theme.
  const prefsPath = preferencesPath(process.env)
  const loaded = loadPreferences(prefsPath)
  const warnings: string[] = []
  // COLORFGBG is the first guess; the renderer's OSC 11 answer replaces it.
  setTerminalThemeMode(terminalModeFromEnv(process.env))

  // Remote: no directory scope until a Project is chosen (--dir is this machine's).
  if (options.grpc) {
    const { GrpcHyaClient } = await import("../grpc_client")
    grpcClient = new GrpcHyaClient(options.grpc, options.remote ? "" : options.directory)
  }
  const client = grpcClient ?? new HyaClient(server ?? "", options.remote ? "" : options.directory, fetch, serverToken)
  if (server) store.setServerUrl(server)
  if (options.serverLabel) store.setServerLabel(options.serverLabel)
  store.setBackend(backend)
  if (options.web) store.setWeb(options.web)
  if (options.webTab) store.setWebTab(true)
  // The structure (tui.toml, ADR-0036) before the first frame: it also picks the pane tree,
  // the saved `paneLayout` for the workspace preset or the chat column.
  const structure = createStructureController({
    store, path: tuiConfigPath(process.env), preferencesPath: prefsPath,
    onPermissionMode: (mode) => controller?.modes.setPreferredMode(mode),
    editFile: (file) => editFile(file, { env: process.env, suspend: () => renderer?.suspend(), resume: () => renderer?.resume() }),
  })
  // Cheap native confine binary hint (`hya __confine`): only check explicit paths, no PATH scan.
  const confineCandidate = options.hya ?? process.env.HYA_BIN
  const confineBin = confineCandidate && existsSync(confineCandidate) ? confineCandidate : undefined
  // Bundle TUI extensions of the backend scope (extensions/manager.ts); loaded after first frame.
  extensionManager.configure({
    cacheRoot: extensionCacheRoot(process.env),
    sandbox: loaded.preferences.extensionSandbox ?? "best-effort",
    ...(confineBin ? { confineBin } : {}),
    notice: (text) => store.setStatus(text),
  })
  // Code from a backend on another machine runs only after `/extensions enable <id>`.
  const remoteBackend = (): boolean => {
    let host = ""
    try { host = new URL(client.baseUrl).hostname } catch { /* not a URL: treat as remote */ }
    return store.state.remote || store.state.backend?.remoteBridge === true || Boolean(store.state.serverLabel) || !["127.0.0.1", "localhost", "[::1]", "::1"].includes(host)
  }
  const currentExtensionScope = (): string => `${client.baseUrl}\0${client.directory}`
  let loadedExtensionScope: string | undefined
  const applyExtensionCatalog = async (catalog: unknown[], scopeKey: string): Promise<void> => {
    loadedExtensionScope = scopeKey
    try {
      const { extensionEnabled = {}, extensionTrusted = {} } = loadPreferences(prefsPath).preferences
      const rejected = await extensionManager.load(catalog, { enabled: (id) => extensionEnabled[id], remote: remoteBackend(), trusted: (id) => extensionTrusted[id] })
      const states = extensionManager.list()
      if (!rejected.length && states.every((entry) => entry.state === "running")) startupMark("tui_extensions_loaded", states.map((entry) => entry.id).join(","))
      if (rejected.length) store.setStatus(`TUI extensions rejected: ${rejected.join(" · ")}`)
    } catch (error) {
      const reason = error instanceof Error ? error.message : String(error)
      startupMark("tui_extensions_failed", error instanceof Error ? error.stack : reason)
      extensionManager.catalogFailed(reason)
      store.setStatus(`TUI extensions unavailable: ${reason}`)
    }
  }
  const refreshExtensions = async (): Promise<void> => {
    const scopeKey = currentExtensionScope()
    try {
      const catalog = await client.listTuiExtensions()
      await applyExtensionCatalog(catalog, scopeKey)
    } catch (error) {
      const reason = error instanceof Error ? error.message : String(error)
      startupMark("tui_extensions_failed", error instanceof Error ? error.stack : reason)
      extensionManager.catalogFailed(reason)
      store.setStatus(`TUI extensions unavailable: ${reason}`)
    }
  }
  const loadPreloadedExtensions = (catalog: unknown[]): void => {
    const scopeKey = currentExtensionScope()
    loadedExtensionScope = scopeKey
    // Schedule off the current microtask so first frame & controller ready settle immediately.
    setTimeout(() => { if (!stopping) void applyExtensionCatalog(catalog, scopeKey) }, 0)
  }
  const waitForServer = serverReadyPromise
    ? async (): Promise<void> => {
        const ready = await serverReadyPromise
        if (stopping) return
        if (ready?.url) {
          server = ready.url
          client.setBaseUrl(ready.url, serverToken)
          store.setServerUrl(ready.url)
          store.setBackend({
            ...(db ? { db } : ready.db ? { db: ready.db } : {}),
            ...(typeof ready.pid === "number" ? { pid: ready.pid } : {}),
            ...(typeof ready.startedAt === "number" ? { startedAt: ready.startedAt } : {}),
          })
          startupMark("tui_backend_connected")
          return
        }
        if (ready?.error) {
          await shutdown(1, "signal", `could not start the hya server: ${ready.error}`)
          return
        }
        // Fallback if the ready file timed out without writing: use normal connectOrStart.
        const connection = await connect()
        server = connection.url
        client.setBaseUrl(connection.url, serverToken)
        store.setServerUrl(connection.url)
        store.setBackend(daemonInfo(connection))
        startupMark("tui_backend_connected")
      }
    : undefined
  // Start this TUI again from its files (src/reload.ts), on the open session with the unsent draft:
  // after `hya server restart` replaced the backend, and on `/reload-tui`.
  const reloadTui = supervision
    ? () => {
        const draft = controller?.ui.composerInput
        try {
          requestReload(supervision.file, {
            argv: reloadArguments(launch.argv, { ...(store.state.selected ? { session: store.state.selected.id } : {}), server: client.baseUrl }),
            ...(draft?.text ? { draft } : {}),
          })
        } catch (error) {
          store.setStatus(`TUI reload failed: ${error instanceof Error ? error.message : String(error)} · restart hya for the new TUI`)
          return
        }
        void shutdown(reloadExitCode, "signal")
      }
    : undefined
  const reload = db ? reloadTui : undefined
  controller = createController({
    client, store, directory: options.directory, remote: options.remote === true,
    quit: (mode, message) => void shutdown(message ? 1 : 0, mode, message),
    startup: { continue: options.continue, ...(options.session ? { session: options.session } : {}), ...(options.resume ? { resume: options.resume } : {}) },
    connectionHint: db
      ? `the hya server daemon of ${db} did not answer · hya server status`
      : options.grpc
        ? `the gRPC listener ${options.grpc} did not answer · check hya server and HYA_GRPC_BIND`
      : options.serverLabel
        ? "the remote backend did not answer · check the link and that its hya server run --relay runs"
        : "run hya server start or drop --server",
    bridge: (link, flags, onLine) => startBridge({ bin: resolveHyaBinary({ flag: options.hya, env: process.env }).path, link, flags, onLine }),
    ...(db
      ? {
          home: async () => {
            const connection = await connect()
            store.setBackend(daemonInfo(connection))
            return { url: connection.url, pid: connection.pid, started: connection.started, generation: `${connection.pid}:${connection.startedAt}`, version: connection.version, startedAt: connection.startedAt }
          },
        }
      : options.grpc && !options.remote
        ? {
            home: async () => {
              await client.request("GET", "/v2/health")
              store.setBackend({ explicit: true })
              return { url: `grpc://${options.grpc}`, pid: 0, started: false }
            },
          }
      : options.server && !options.remote
        ? {
            home: async () => {
              const fixed = options.server!
              if (!(await probeHealth(fixed))) throw new Error(`${fixed} does not answer`)
              store.setBackend({ explicit: true })
              return { url: fixed, pid: 0, started: false }
            },
          }
        : {}),
    ...(db
      ? {
          reconnect: async () => {
            const connection = await connect()
            store.setBackend(daemonInfo(connection))
            return { url: connection.url, pid: connection.pid, started: connection.started, generation: `${connection.pid}:${connection.startedAt}`, version: connection.version, startedAt: connection.startedAt }
          },
          // Never starts one: after `hya server stop` / `restart` (app/reconnect.ts).
          find: async () => {
            const found = await findRunningServer(db, options.directory)
            if (!found) return undefined
            store.setBackend({ pid: found.pid, db, startedAt: found.startedAt })
            return { url: found.url, pid: found.pid, started: false, generation: `${found.pid}:${found.startedAt}`, version: found.version, startedAt: found.startedAt }
          },
        }
      : {}),
    ...(reload ? { onRestarted: reload } : {}),
    preferencesPath: prefsPath,
    refreshExtensions,
    preferredPermissionMode: structure.preferredPermissionMode(),
    // The renderer exists once the first frame is due; these run on user actions after that.
    terminal: {
      copy: (text) => renderer?.copyToClipboardOSC52(text) ?? false,
      suspend: () => renderer?.suspend(),
      resume: () => renderer?.resume(),
      // OSC 9 / OSC 777 (src/notify.ts): no visible effect, so this can go
      // straight to stdout rather than through the renderer's own frame
      // buffer (which has no generic "write this sequence" method).
      notify: (sequence) => { process.stdout.write(sequence) },
      // CliRenderer already tracks the terminal's CSI ?1004h focus reporting
      // (FocusIn/FocusOut) and emits "focus"/"blur"; no hand-rolling needed.
      // Supports registration before `createCliRenderer` finishes so `controller.start()`
      // can overlap `POST /v2/tui-hydrate` with renderer initialization.
      onFocusChange: (handler) => {
        const onFocus = () => handler(true)
        const onBlur = () => handler(false)
        const attach = (r: CliRenderer) => {
          r.on("focus", onFocus)
          r.on("blur", onBlur)
        }
        if (renderer) {
          attach(renderer)
        } else {
          pendingFocusAttach = attach
        }
        return () => {
          if (pendingFocusAttach === attach) pendingFocusAttach = undefined
          renderer?.off("focus", onFocus)
          renderer?.off("blur", onBlur)
        }
      },
    },
    onScopeChanged: refreshExtensions,
    ...(waitForServer ? { waitForServer } : {}),
    loadPreloadedExtensions,
    ...(reloadTui ? { reloadTui } : {}),
    interceptSubmit: (text) => extensionManager.interceptSubmit(text),
    structure,
  })
  // Start backend hydration immediately so `POST /v2/tui-hydrate` (and cold `--server-ready-file` wait)
  // overlaps `createCliRenderer()` and initial Solid tree mount.
  const starting = controller.start()
  // autoFocus off: a click (on the transcript, a Thinking line, the sidebar)
  // must not move focus from the one input to a scrollbox. Ctrl+C is the
  // composer's double-press quit (components/Composer.tsx), not the renderer's.
  renderer = await createCliRenderer({ backgroundColor: colors.bg, exitOnCtrlC: false, targetFps: 30, autoFocus: false })
  pendingFocusAttach?.(renderer)
  pendingFocusAttach = undefined
  startupMark("tui_renderer_created")
  // The terminal's background, light or dark (OSC 11 now, DEC 2031 on a change): an `auto` theme follows it.
  renderer.on("theme_mode", (mode: "dark" | "light") => setTerminalThemeMode(mode))
  void renderer.waitForThemeMode(1000).then((mode) => { if (mode) setTerminalThemeMode(mode) })
  // Every full-screen view and the main layout follow the terminal size
  // (`useTerminalDimensions`, one "resize" listener each, all mounted at
  // once). Past Node's default of 10 its MaxListenersExceededWarning would be
  // printed on stderr, over the TUI.
  renderer.setMaxListeners(64)
  // OpenTUI's own signal handlers destroy the renderer; finish the shutdown from there.
  // Only reached when nothing above started the shutdown (a signal OpenTUI caught first): never archive.
  renderer.once("destroy", () => void shutdown(0, "signal"))
  title.start()
  createRoot(() => createEffect(() => title.update(titleFromState(store.state, options.directory))))
  const active = controller
  if (launch.reloaded?.draft) active.ui.composerInput = launch.reloaded.draft
  const contextValue = {
    store,
    controller: active,
    get server() { return server ?? client.baseUrl },
    ui: active.ui,
  }
  await render(() => (
    <AppContext.Provider value={contextValue}>
      <App />
    </AppContext.Provider>
  ), renderer)
  startupMark("tui_tree_mounted")
  // Non-blocking WebUI URL handoff: watch asynchronously after the first frame is painted.
  if (options.webStatusFile && !options.web) {
    void waitForJsonFile<WebInfo>(options.webStatusFile, 25_000, watchAbort.signal).then((web) => {
      if (stopping || !web) return
      if (typeof web.url === "string" || typeof web.error === "string") {
        const info: WebInfo = web.url ? { url: web.url } : { error: web.error }
        store.setWeb(info)
        const notice = webNotice(info)
        if (notice && store.state.status.startsWith("Connected to hya ")) store.setStatus(notice)
      }
    })
  }
  await starting
  if (stopping || !store.state.ready || (!store.state.remote && !store.state.activeProjectId)) return
  startupMark("tui_controller_ready", store.state.status)
  if (loadedExtensionScope !== currentExtensionScope()) void refreshExtensions()
  if (launch.reloaded) warnings.unshift(reloadedNotice)
  if (warnings.length) store.setStatus([store.state.status, ...warnings].filter(Boolean).join(" · "))
}
