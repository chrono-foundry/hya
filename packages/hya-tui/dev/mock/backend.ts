/**
 * In-memory hya.v2 HTTP+SSE backend shared by the `renderApp` test harness
 * (test/support/appHarness.tsx) and the TUI dev server (dev/server.ts).
 * Route groups live in ./routes; state and stream fan-out live here.
 */
import type {
  AgentModelState,
  AgentSummary,
  Bootstrap,
  BundleSummary,
  CatalogDiagnostic,
  CommandSummary,
  FetchLike,
  Interaction,
  McpServerStatus,
  MessageInfo,
  ModelEffortPreference,
  ModelSummary,
  ProjectInfo,
  ProviderInfo,
  ProviderProtocol,
  ProviderSummary,
  ProviderTestResponse,
  SavedRule,
  SessionInfo,
  SkillDiagnostic,
  SkillSummary,
  StreamEvent,
  StreamFrame,
  TodoItem,
  TurnInfo,
  VcsStatus,
} from "../../src/client"
import { basename } from "node:path"
import { minimumBackendVersion } from "../../frontend-version"
import type { PermissionModeInfo } from "../../src/state/modes"
import { bundleApiRoutes, type BundleApiRoutes } from "./bundleApi"
import { Faults } from "./faults"
import { officialBundleApi } from "./officialBundles"
import { catalogRoutes } from "./routes/catalog"
import { hydrateRoutes } from "./routes/hydrate"
import { sessionRoutes } from "./routes/sessions"

export interface WorkflowSummary {
  name: string
  description?: string
}

export interface RecordedCall {
  method: string
  path: string
  body?: unknown
}

export interface FakeBackendSeed {
  version?: string
  pid?: number
  directory?: string
  projects?: ProjectInfo[]
  sessions?: SessionInfo[]
  messages?: Record<string, MessageInfo[]>
  interactions?: Interaction[]
  models?: ModelSummary[]
  agents?: AgentSummary[]
  providers?: ProviderSummary[]
  /** `ListProvidersResponse.protocols` (default: the core `openai` kind plus `anthropic` and the OAuth `openai-codex`). */
  protocols?: ProviderProtocol[]
  providerDetails?: Record<string, ProviderInfo>
  workflows?: WorkflowSummary[]
  workflowState?: Record<string, Record<string, unknown>>
  commands?: CommandSummary[]
  commandDiagnostics?: CatalogDiagnostic[]
  skills?: SkillSummary[]
  skillDiagnostics?: SkillDiagnostic[]
  contextFiles?: NonNullable<Bootstrap["contextFiles"]>
  permissionModes?: PermissionModeInfo[]
  todos?: Record<string, TodoItem[]>
  mcpServers?: McpServerStatus[]
  savedRules?: SavedRule[]
  agentModels?: AgentModelState[]
  modelEffortPrefs?: ModelEffortPreference[]
  bundles?: BundleSummary[]
  /** Raw rows served by `GET /v2/tui-extensions` (default `[]`). */
  tuiExtensions?: unknown[]
  /** Bundle API mocks by bundle ID, replacing the official defaults route by route (dev/mock/officialBundles.ts). */
  bundleApi?: Record<string, BundleApiRoutes>
  /** Serve `POST /v2/tui-hydrate` (the real startup fast path); without it the TUI falls back to per-catalog reads. */
  hydrate?: boolean
  /** Simulate `hya --bare` where `hya/workflow` is not loaded (workflow bundle routes return 404). */
  workflowsUnavailable?: boolean
  vcs?: VcsStatus
  diff?: string
  files?: Record<string, string | Uint8Array>
  /** When set, prompt turns automatically emit a user + assistant message with this reply. */
  autoReply?: string | ((text: string, sessionId: string) => string | { text: string; reasoning?: string; finish?: string })
  onTurn?: (sessionId: string, body: Record<string, unknown>, backend: FakeBackend) => TurnInfo | Promise<TurnInfo>
  onRespond?: (id: string, body: Record<string, unknown>, backend: FakeBackend) => void | Promise<void>
  onTestProviderModel?: (provider: string, modelId: string) => ProviderTestResponse | Promise<ProviderTestResponse>
  onRequest?: (method: string, path: string, body: unknown, backend: FakeBackend) => Response | undefined | Promise<Response | undefined>
}

interface StreamSink {
  push(frame: StreamFrame): void
  close(): void
}

const encoder = new TextEncoder()

export function jsonResponse(data: unknown, status = 200): Response {
  return new Response(JSON.stringify(data), { status, headers: { "content-type": "application/json" } })
}

export function errorResponse(status: number, code: string, message: string): Response {
  return jsonResponse({ error: { code, message } }, status)
}

function makeSseResponse(register: (sink: StreamSink) => () => void, signal?: AbortSignal): Response {
  let cleanup: (() => void) | undefined
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      let closed = false
      const close = () => {
        if (closed) return
        closed = true
        cleanup?.()
        cleanup = undefined
        try { controller.close() } catch { /* already closed */ }
      }
      const sink: StreamSink = {
        push(frame) {
          if (closed) return
          try { controller.enqueue(encoder.encode(`data: ${JSON.stringify(frame)}\n\n`)) } catch { close() }
        },
        close,
      }
      // An SSE comment first: over HTTP, Bun sends no headers before a stream's first chunk.
      controller.enqueue(encoder.encode(": open\n\n"))
      cleanup = register(sink)
      if (signal) {
        if (signal.aborted) close()
        else signal.addEventListener("abort", close, { once: true })
      }
    },
    cancel() {
      cleanup?.()
      cleanup = undefined
    },
  })
  return new Response(stream, { status: 200, headers: { "content-type": "text/event-stream" } })
}


export class FakeBackend {
  version: string
  pid: number
  directory: string
  projects: ProjectInfo[]
  sessions: SessionInfo[]
  messages = new Map<string, MessageInfo[]>()
  interactions: Interaction[]
  models: ModelSummary[]
  agents: AgentSummary[]
  providers: ProviderSummary[]
  protocols: ProviderProtocol[]
  providerDetails = new Map<string, ProviderInfo>()
  workflows: WorkflowSummary[]
  workflowState = new Map<string, Record<string, unknown>>()
  commands: CommandSummary[]
  commandDiagnostics: CatalogDiagnostic[]
  skills: SkillSummary[]
  skillDiagnostics: SkillDiagnostic[]
  contextFiles: NonNullable<Bootstrap["contextFiles"]>
  permissionModes: PermissionModeInfo[]
  todos = new Map<string, TodoItem[]>()
  mcpServers: McpServerStatus[]
  savedRules: SavedRule[]
  agentModels: AgentModelState[]
  modelEffortPrefs: ModelEffortPreference[]
  bundles: BundleSummary[]
  tuiExtensions: unknown[]
  workflowsUnavailable: boolean
  vcs: VcsStatus
  diff: string
  files = new Map<string, Uint8Array>()
  calls: RecordedCall[] = []
  bundleApi = new Map<string, BundleApiRoutes>()
  faults = new Faults()
  /** Running turn per session; `CreateTurn` answers `409 session_busy` meanwhile, as the server's run guard does. */
  busy = new Map<string, string>()
  readonly seed: FakeBackendSeed
  private sessionStreams = new Map<string, Set<StreamSink>>()
  private globalStreams = new Set<StreamSink>()
  private seq = 10
  sessionCounter = 0
  messageCounter = 0

  constructor(seed: FakeBackendSeed = {}) {
    this.seed = seed
    this.version = seed.version ?? minimumBackendVersion
    this.pid = seed.pid ?? 4242
    this.directory = seed.directory ?? "/workspace"
    this.projects = seed.projects ? structuredClone(seed.projects) : [
      { id: "prj_work", name: basename(this.directory), roots: [this.directory], sessionCount: seed.sessions?.length ?? 0, busy: false },
    ]
    this.sessions = seed.sessions ? structuredClone(seed.sessions) : []
    for (const s of this.sessions) {
      const m = /^hysec_(\d+)$/.exec(s.id)
      if (m) this.sessionCounter = Math.max(this.sessionCounter, Number(m[1]))
    }
    for (const [id, list] of Object.entries(seed.messages ?? {})) this.messages.set(id, structuredClone(list))
    this.interactions = seed.interactions ? structuredClone(seed.interactions) : []
    this.models = seed.models ? structuredClone(seed.models) : [
      { id: "fake/model", providerId: "fake", modelId: "model", displayName: "Fake Model", contextLimit: "100000", reasoning: true, reasoningVariants: ["none", "low", "medium", "high"], source: "config" },
      { id: "fake/beta", providerId: "fake", modelId: "beta", displayName: "Fake Beta", contextLimit: "100000", source: "config" },
      { id: "hya/offline", providerId: "hya", modelId: "offline", source: "offline" },
    ]
    this.agents = seed.agents ? structuredClone(seed.agents) : [
      { name: "hya-main", description: "Main coding agent", model: { providerId: "fake", modelId: "model" } },
      { name: "hya-plan", description: "Planning agent" },
      { name: "hya-task", description: "Subagent task runner" },
    ]
    this.providers = seed.providers ? structuredClone(seed.providers) : [
      { id: "fake", kind: "openai-compatible", baseUrl: "http://127.0.0.1:1/v1", auth: "AUTH_STATUS_CREDENTIALED", keySource: "config", modelCount: 2, result: "models" },
      { id: "hya", auth: "AUTH_STATUS_NOT_APPLICABLE", keySource: "none", modelCount: 1 },
    ]
    this.protocols = seed.protocols ? structuredClone(seed.protocols) : [
      { kind: "anthropic", description: "Anthropic Messages (<base>/messages)" },
      { kind: "openai", description: "OpenAI Chat Completions (<base>/chat/completions)" },
      { kind: "openai-codex", description: "ChatGPT Codex subscription (<base>/responses)", supportsOauth: true },
    ]
    for (const [id, info] of Object.entries(seed.providerDetails ?? {})) this.providerDetails.set(id, structuredClone(info))
    this.workflows = seed.workflows ? structuredClone(seed.workflows) : []
    for (const [id, st] of Object.entries(seed.workflowState ?? {})) this.workflowState.set(id, structuredClone(st))
    this.commands = seed.commands ? structuredClone(seed.commands) : []
    this.commandDiagnostics = seed.commandDiagnostics ? structuredClone(seed.commandDiagnostics) : []
    this.skills = seed.skills ? structuredClone(seed.skills) : []
    this.skillDiagnostics = seed.skillDiagnostics ? structuredClone(seed.skillDiagnostics) : []
    this.contextFiles = seed.contextFiles ? structuredClone(seed.contextFiles) : []
    this.permissionModes = seed.permissionModes ? structuredClone(seed.permissionModes) : [
      { id: "manual", title: "Manual", source: "builtin", description: "Ask before shell or writes" },
      { id: "yolo", title: "Yolo", source: "builtin", description: "Bypass all permission checks" },
    ]
    for (const [id, list] of Object.entries(seed.todos ?? {})) this.todos.set(id, structuredClone(list))
    this.mcpServers = seed.mcpServers ? structuredClone(seed.mcpServers) : []
    this.savedRules = seed.savedRules ? structuredClone(seed.savedRules) : []
    this.agentModels = seed.agentModels ? structuredClone(seed.agentModels) : [
      { agentId: "hya-main", mode: "primary", description: "Main coding agent", settable: true, effective: { providerId: "fake", modelId: "model" }, source: "AGENT_MODEL_SOURCE_DEFAULT", effortSource: "AGENT_EFFORT_SOURCE_NONE" },
      { agentId: "hya-plan", mode: "primary", description: "Planning agent", settable: true, effective: { providerId: "fake", modelId: "model" }, source: "AGENT_MODEL_SOURCE_DEFAULT", effortSource: "AGENT_EFFORT_SOURCE_NONE" },
      { agentId: "hya-task", mode: "subagent", description: "Subagent task runner", settable: true, effective: { providerId: "fake", modelId: "model" }, source: "AGENT_MODEL_SOURCE_DEFAULT", effortSource: "AGENT_EFFORT_SOURCE_NONE" },
    ]
    this.modelEffortPrefs = seed.modelEffortPrefs ? structuredClone(seed.modelEffortPrefs) : []
    this.bundles = seed.bundles ? structuredClone(seed.bundles) : []
    this.tuiExtensions = seed.tuiExtensions ? structuredClone(seed.tuiExtensions) : []
    this.workflowsUnavailable = seed.workflowsUnavailable === true
    this.vcs = seed.vcs ? structuredClone(seed.vcs) : { branch: "main" }
    this.diff = seed.diff ?? ""
    for (const [path, data] of Object.entries(seed.files ?? {})) {
      this.files.set(path, typeof data === "string" ? encoder.encode(data) : data)
    }
    for (const [id, routes] of Object.entries(officialBundleApi)) this.mockBundleApi(id, routes)
    for (const [id, routes] of Object.entries(seed.bundleApi ?? {})) this.mockBundleApi(id, routes)
  }

  /** Add or replace bundle API handlers (keys `"GET /path"`) for `bundleId`. */
  mockBundleApi(bundleId: string, routes: BundleApiRoutes): void {
    this.bundleApi.set(bundleId, { ...this.bundleApi.get(bundleId), ...routes })
  }

  /** A bundle event on `sessionId`'s stream; the TUI re-reads the session (and its `extensions`) after one. */
  emitExtensionEvent(sessionId: string, bundle: string, kind: string, payload: unknown = {}): void {
    this.emitSession(sessionId, { extensionEvent: { bundle, kind, payload } })
  }

  /** Replace `bundle`'s projected state on `sessionId` (what `api.extensionState.read` returns) and announce it. */
  setExtensionState(sessionId: string, bundle: string, state: unknown): void {
    const session = this.sessions.find((s) => s.id === sessionId)
    if (!session) throw new Error(`setExtensionState: no session ${sessionId}`)
    session.extensions = { ...session.extensions, [bundle]: state }
    this.emitExtensionEvent(sessionId, bundle, "state_changed")
  }

  /** The Project whose roots contain `path`, created if none does. */
  ensureProject(path: string): { project: ProjectInfo; created: boolean } {
    const found = this.projects.find((p) => p.roots.some((r) => path === r || path.startsWith(`${r}/`)))
    if (found) return { project: found, created: false }
    const project: ProjectInfo = { id: `prj_${this.projects.length + 1}`, name: path.split("/").filter(Boolean).at(-1) ?? "project", roots: [path], sessionCount: 0, busy: false }
    this.projects.push(project)
    return { project, created: true }
  }

  /** `POST /v2/sessions`. */
  createSession(body: Record<string, unknown> | undefined): SessionInfo {
    const id = `hysec_${++this.sessionCounter}`
    const modelStr = typeof body?.model === "string" && body.model ? body.model : "fake/model"
    const [providerId, ...rest] = modelStr.split("/")
    const modelPart = rest.join("/")
    const [modelId, variant] = modelPart.includes("#") ? modelPart.split("#") : [modelPart, undefined]
    const session: SessionInfo = {
      id,
      agent: typeof body?.agent === "string" && body.agent ? body.agent : (this.agents[0]?.name ?? "hya-main"),
      workdir: String(body?.workdir ?? (body?.kind === "SESSION_KIND_TEMPORARY" ? "/tmp/scratch" : this.directory)),
      model: providerId && modelId ? { providerId, modelId, ...(variant ? { variant } : {}) } : { providerId: "fake", modelId: "model" },
      ...(body?.projectId ? { projectId: String(body.projectId) } : {}),
      kind: (body?.kind as SessionInfo["kind"]) ?? "SESSION_KIND_PROJECT",
      ...(body?.ephemeral ? { ephemeral: true } : {}),
      permissionMode: "manual",
      lastSeq: "0",
      timeCreated: new Date().toISOString(),
      timeUpdated: new Date().toISOString(),
    }
    this.sessions.push(session)
    this.messages.set(id, [])
    return session
  }

  /** `GET /v2/bootstrap`. */
  bootstrap(): Bootstrap {
    return {
      location: { version: this.version, directory: this.directory, pid: this.pid },
      agents: this.agents,
      models: this.models,
      interactions: this.interactions,
      skills: this.skills,
      commands: this.commands,
      contextFiles: this.contextFiles,
    }
  }

  nextSeq(): string {
    return String(++this.seq)
  }

  emitSession(sessionId: string, event: Omit<StreamEvent, "session"> & { session?: string }): void {
    const seq = event.seq ?? this.nextSeq()
    const full: StreamEvent = { ...event, seq, session: event.session ?? sessionId }
    const session = this.sessions.find((s) => s.id === sessionId)
    if (session && seq !== "0") session.lastSeq = seq
    for (const sink of this.sessionStreams.get(sessionId) ?? []) sink.push({ event: full })
  }

  emitSessionFrame(sessionId: string, frame: StreamFrame): void {
    for (const sink of this.sessionStreams.get(sessionId) ?? []) sink.push(frame)
  }

  emitGlobal(event: StreamEvent): void {
    for (const sink of this.globalStreams) sink.push({ event })
  }

  /** What a stopping server sends: `serverStopping` as the last frame of every stream, then the streams end. */
  stopStreams(reason: string): void {
    for (const set of this.sessionStreams.values()) for (const sink of set) sink.push({ event: { serverStopping: { reason } } })
    for (const sink of this.globalStreams) sink.push({ event: { serverStopping: { reason } } })
    this.closeAllStreams()
  }

  closeAllStreams(): void {
    for (const set of this.sessionStreams.values()) for (const sink of set) sink.close()
    this.sessionStreams.clear()
    for (const sink of this.globalStreams) sink.close()
    this.globalStreams.clear()
  }

  /**
   * Append a completed user+assistant exchange to `sessionId` and notify
   * streams. `userId` is the turn's ID when it answers a `CreateTurn` (the
   * server names a turn after its user message), so the TUI can match the
   * reply even when it arrives before the `CreateTurn` response.
   */
  emitReply(sessionId: string, userText: string, reply: { text: string; reasoning?: string; finish?: string; model?: string; agent?: string }, userId = `msg_u${++this.messageCounter}`): void {
    const session = this.sessions.find((s) => s.id === sessionId)
    const asstId = `msg_a${++this.messageCounter}`
    const model = reply.model ?? (session?.model?.providerId && session.model.modelId ? `${session.model.providerId}/${session.model.modelId}` : "fake/model")
    const agent = reply.agent ?? session?.agent ?? "hya-main"
    const finish = reply.finish ?? "FINISH_REASON_STOP"
    const parts: NonNullable<MessageInfo["parts"]> = []
    if (reply.reasoning !== undefined) parts.push({ id: `${asstId}_r`, reasoning: { text: reply.reasoning } })
    parts.push({ id: `${asstId}_t`, text: { text: reply.text } })
    this.emitUserMessage(sessionId, userText, userId)
    this.messages.get(sessionId)!.push({ id: asstId, role: "ROLE_ASSISTANT", agent, model, parts, finish })
    this.emitSession(sessionId, { messageStarted: { message: asstId, role: "ROLE_ASSISTANT" } })
    if (reply.reasoning !== undefined) {
      this.emitSession(sessionId, { partStarted: { message: asstId, part: `${asstId}_r`, kind: "reasoning" } })
      this.emitSession(sessionId, { partAppended: { message: asstId, part: `${asstId}_r`, textDelta: reply.reasoning } })
    }
    this.emitSession(sessionId, { partStarted: { message: asstId, part: `${asstId}_t`, kind: "text" } })
    this.emitSession(sessionId, { partAppended: { message: asstId, part: `${asstId}_t`, textDelta: reply.text } })
    this.emitSession(sessionId, { messageFinished: { message: asstId, finish } })
    // Only the running turn's own reply ends it; a cancelled one may already have been replaced.
    if (finish !== "FINISH_REASON_TOOL_CALLS" && this.busy.get(sessionId) === userId) this.busy.delete(sessionId)
  }

  /** Append and announce a finished user message (a turn's first message; its ID is the turn ID). */
  emitUserMessage(sessionId: string, text: string, id = `msg_u${++this.messageCounter}`): void {
    const list = this.messages.get(sessionId) ?? []
    list.push({ id, role: "ROLE_USER", parts: [{ id: `${id}_t`, text: { text } }], finish: "FINISH_REASON_STOP" })
    this.messages.set(sessionId, list)
    this.emitSession(sessionId, { messageStarted: { message: id, role: "ROLE_USER" } })
    this.emitSession(sessionId, { partStarted: { message: id, part: `${id}_t`, kind: "text" } })
    this.emitSession(sessionId, { partAppended: { message: id, part: `${id}_t`, textDelta: text } })
    this.emitSession(sessionId, { messageFinished: { message: id, finish: "FINISH_REASON_STOP" } })
  }

  fetcher: FetchLike = async (input: string, init?: RequestInit): Promise<Response> => {
    const url = new URL(input)
    const method = (init?.method ?? "GET").toUpperCase()
    const pathname = url.pathname
    const bodyText = typeof init?.body === "string" ? init.body : undefined
    const body = bodyText ? JSON.parse(bodyText) as Record<string, unknown> : undefined
    const pathWithQuery = `${pathname}${url.search}`
    this.calls.push({ method, path: pathWithQuery, ...(body === undefined ? {} : { body }) })
    if (this.faults.active) {
      const fault = await this.faults.before(method, pathWithQuery)
      if (fault) return fault
    }

    if (this.seed.onRequest) {
      const override = await this.seed.onRequest(method, pathWithQuery, body, this)
      if (override) return override
    }

    // SSE streams
    if (method === "GET" && pathname === "/v2/events/stream") {
      return makeSseResponse((sink) => {
        this.globalStreams.add(sink)
        return () => this.globalStreams.delete(sink)
      }, init?.signal ?? undefined)
    }
    const streamMatch = /^\/v2\/sessions\/([^/]+)\/events\/stream$/.exec(pathname)
    if (method === "GET" && streamMatch) {
      const id = decodeURIComponent(streamMatch[1]!)
      return makeSseResponse((sink) => {
        let set = this.sessionStreams.get(id)
        if (!set) { set = new Set(); this.sessionStreams.set(id, set) }
        set.add(sink)
        return () => set?.delete(sink)
      }, init?.signal ?? undefined)
    }

    if (method === "GET" && pathname === "/v2/health") return jsonResponse({ ok: true })
    if (method === "GET" && pathname === "/v2/bootstrap") return jsonResponse(this.bootstrap())

    const request: MockRequest = { method, url, pathname, body, signal: init?.signal ?? undefined }
    return await bundleApiRoutes(this, request)
      ?? (this.seed.hydrate ? await hydrateRoutes(this, request) : undefined)
      ?? await sessionRoutes(this, request)
      ?? await catalogRoutes(this, request)
      ?? errorResponse(404, "not_found", `unhandled fake route: ${method} ${pathname}`)
  }
}

/** One parsed request, as route groups see it. */
export interface MockRequest {
  method: string
  url: URL
  pathname: string
  body: Record<string, unknown> | undefined
  signal: AbortSignal | undefined
}
