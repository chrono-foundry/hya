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
import { minimumBackendVersion } from "../../frontend-version"
import type { PermissionModeInfo } from "../../src/state/modes"
import { catalogRoutes } from "./routes/catalog"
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
      { id: "prj_work", name: "workspace", roots: [this.directory], sessionCount: seed.sessions?.length ?? 0, busy: false },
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

  closeAllStreams(): void {
    for (const set of this.sessionStreams.values()) for (const sink of set) sink.close()
    this.sessionStreams.clear()
    for (const sink of this.globalStreams) sink.close()
    this.globalStreams.clear()
  }

  /** Append a completed user+assistant exchange to `sessionId` and notify streams. */
  emitReply(sessionId: string, userText: string, reply: { text: string; reasoning?: string; finish?: string; model?: string; agent?: string }): void {
    const session = this.sessions.find((s) => s.id === sessionId)
    const userId = `msg_u${++this.messageCounter}`
    const asstId = `msg_a${++this.messageCounter}`
    const model = reply.model ?? (session?.model?.providerId && session.model.modelId ? `${session.model.providerId}/${session.model.modelId}` : "fake/model")
    const agent = reply.agent ?? session?.agent ?? "hya-main"
    const finish = reply.finish ?? "FINISH_REASON_STOP"
    const parts: NonNullable<MessageInfo["parts"]> = []
    if (reply.reasoning !== undefined) parts.push({ id: `${asstId}_r`, reasoning: { text: reply.reasoning } })
    parts.push({ id: `${asstId}_t`, text: { text: reply.text } })
    const list = this.messages.get(sessionId) ?? []
    list.push(
      { id: userId, role: "ROLE_USER", parts: [{ id: `${userId}_t`, text: { text: userText } }], finish: "FINISH_REASON_STOP" },
      { id: asstId, role: "ROLE_ASSISTANT", agent, model, parts, finish },
    )
    this.messages.set(sessionId, list)
    this.emitSession(sessionId, { messageStarted: { message: userId, role: "ROLE_USER" } })
    this.emitSession(sessionId, { partStarted: { message: userId, part: `${userId}_t`, kind: "text" } })
    this.emitSession(sessionId, { partAppended: { message: userId, part: `${userId}_t`, textDelta: userText } })
    this.emitSession(sessionId, { messageFinished: { message: userId, finish: "FINISH_REASON_STOP" } })
    this.emitSession(sessionId, { messageStarted: { message: asstId, role: "ROLE_ASSISTANT" } })
    if (reply.reasoning !== undefined) {
      this.emitSession(sessionId, { partStarted: { message: asstId, part: `${asstId}_r`, kind: "reasoning" } })
      this.emitSession(sessionId, { partAppended: { message: asstId, part: `${asstId}_r`, textDelta: reply.reasoning } })
    }
    this.emitSession(sessionId, { partStarted: { message: asstId, part: `${asstId}_t`, kind: "text" } })
    this.emitSession(sessionId, { partAppended: { message: asstId, part: `${asstId}_t`, textDelta: reply.text } })
    this.emitSession(sessionId, { messageFinished: { message: asstId, finish } })
  }

  fetcher: FetchLike = async (input: string, init?: RequestInit): Promise<Response> => {
    const url = new URL(input)
    const method = (init?.method ?? "GET").toUpperCase()
    const pathname = url.pathname
    const bodyText = typeof init?.body === "string" ? init.body : undefined
    const body = bodyText ? JSON.parse(bodyText) as Record<string, unknown> : undefined
    const pathWithQuery = `${pathname}${url.search}`
    this.calls.push({ method, path: pathWithQuery, ...(body === undefined ? {} : { body }) })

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
    if (method === "GET" && pathname === "/v2/bootstrap") {
      return jsonResponse({
        location: { version: this.version, directory: this.directory, pid: this.pid },
        agents: this.agents,
        models: this.models,
        interactions: this.interactions,
        skills: this.skills,
        commands: this.commands,
        contextFiles: this.contextFiles,
      })
    }

    const request: MockRequest = { method, url, pathname, body, signal: init?.signal ?? undefined }
    return await sessionRoutes(this, request)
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
