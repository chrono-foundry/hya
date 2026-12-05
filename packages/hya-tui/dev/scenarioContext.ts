/**
 * What scenario code (onPrompt, actions, timeline steps) works with: the mock
 * backend plus helpers that emit what the real server would, in its order.
 */
import type { Interaction, MessageInfo, ToolCallPart } from "../src/client"
import type { FakeBackend } from "./mock/backend"

type Part = NonNullable<MessageInfo["parts"]>[number]

export interface ReplyOptions {
  session?: string
  /** Characters per streamed chunk. */
  chunk?: number
  /** Pause between chunks. */
  delayMs?: number
  /** Streamed as a reasoning part before the text. */
  reasoning?: string
  /** `FINISH_REASON_TOOL_CALLS` keeps the turn running. */
  finish?: string
}

export interface ToolCallOptions {
  session?: string
  /** How long the call shows as running. */
  runMs?: number
  /** Stored output; serialized as JSON. */
  output?: unknown
  /** Ends the call in `TOOL_EXECUTION_STATE_ERROR` with this message. */
  error?: string
}

export interface PermissionAsk {
  session?: string
  tool?: string
  /** What the tool acts on, such as the command line or a path. */
  resource: string
  title?: string
  options?: string[]
}

/** Thrown by a prompt's helpers once its turn is over (cancelled); it ends the prompt handler quietly. */
export class TurnEnded extends Error {}

/** State every context of one scenario shares. */
interface Shared {
  lastPrompted?: string
  waiting: Map<string, (body: Record<string, unknown>) => void>
  asks: number
}

export class ScenarioContext {
  constructor(
    readonly backend: FakeBackend,
    private readonly onError: (error: unknown) => void = (error) => { throw error },
    private readonly shared: Shared = { waiting: new Map(), asks: 0 },
    /** Set for the context an `onPrompt` gets: its helpers default to the prompt's session and stop when its turn ends. */
    private readonly turn?: { session: string; id: string },
  ) {}

  /** The session helpers act on by default: the prompt's own in `onPrompt`, else the last one prompted, else the newest. */
  get session(): string {
    const id = this.turn?.session ?? this.shared.lastPrompted ?? this.backend.sessions.at(-1)?.id
    if (!id) throw new Error("scenario: no session yet; seed one in seed.sessions or send a prompt first")
    return id
  }

  /** @internal The context for one prompt's handler. */
  forTurn(session: string, id: string): ScenarioContext {
    this.shared.lastPrompted = session
    return new ScenarioContext(this.backend, this.onError, this.shared, { session, id })
  }

  /** @internal Called when the TUI answers an interaction. */
  answered(id: string, body: Record<string, unknown>): void {
    this.shared.waiting.get(id)?.(body)
    this.shared.waiting.delete(id)
  }

  /** Run scenario code; a failure goes to the error handler with `label`. */
  async run(label: string, fn: () => void | Promise<void>): Promise<void> {
    try {
      await fn()
    } catch (error) {
      if (error instanceof TurnEnded) return
      this.onError(new Error(`${label}: ${error instanceof Error ? error.message : String(error)}`, { cause: error }))
    }
  }

  /** In a prompt's context, stop before touching its session once its turn is no longer the running one. */
  private live(session: string): void {
    if (this.turn?.session === session && this.backend.busy.get(session) !== this.turn.id) throw new TurnEnded(`turn ${this.turn.id} ended`)
  }

  sleep(ms: number): Promise<void> {
    return Bun.sleep(ms)
  }

  private startAssistant(session: string, parts: Part[] = []): MessageInfo {
    this.live(session)
    const b = this.backend
    const row = b.sessions.find((s) => s.id === session)
    if (!row) throw new Error(`scenario: no session ${session}`)
    const message: MessageInfo = {
      id: `msg_a${++b.messageCounter}`, role: "ROLE_ASSISTANT", agent: row.agent ?? "hya-main",
      model: row.model ? `${row.model.providerId}/${row.model.modelId}` : "fake/model", parts,
    }
    const list = b.messages.get(session) ?? []
    list.push(message)
    b.messages.set(session, list)
    b.emitSession(session, { messageStarted: { message: message.id, role: "ROLE_ASSISTANT" } })
    return message
  }

  private finish(session: string, message: MessageInfo, finish: string): void {
    this.live(session)
    message.finish = finish
    this.backend.emitSession(session, { messageFinished: { message: message.id, finish } })
    // Only a prompt's own reply ends its turn.
    if (finish !== "FINISH_REASON_TOOL_CALLS" && this.turn?.session === session) this.backend.busy.delete(session)
  }

  private async streamPart(session: string, message: MessageInfo, kind: "text" | "reasoning", text: string, chunk: number, delayMs: number): Promise<void> {
    const part: Part = { id: `${message.id}_${message.parts!.length}`, ...(kind === "text" ? { text: { text: "" } } : { reasoning: { text: "" } }) }
    message.parts!.push(part)
    this.backend.emitSession(session, { partStarted: { message: message.id, part: part.id, kind } })
    for (let at = 0; at < text.length; at += chunk) {
      this.live(session)
      const delta = text.slice(at, at + chunk)
      const body = kind === "text" ? part.text! : part.reasoning!
      body.text += delta
      this.backend.emitSession(session, { partAppended: { message: message.id, part: part.id, textDelta: delta } })
      if (delayMs > 0 && at + chunk < text.length) await this.sleep(delayMs)
    }
  }

  /** An assistant message streamed in chunks. */
  async streamReply(text: string, options: ReplyOptions = {}): Promise<void> {
    const { session = this.session, chunk = 6, delayMs = 30, reasoning, finish = "FINISH_REASON_STOP" } = options
    const message = this.startAssistant(session)
    if (reasoning !== undefined) await this.streamPart(session, message, "reasoning", reasoning, chunk, delayMs)
    await this.streamPart(session, message, "text", text, chunk, delayMs)
    this.finish(session, message, finish)
  }

  /** An assistant message with one tool call: running for `runMs`, then done or failed. The turn continues. */
  async toolCall(tool: string, input: Record<string, unknown>, options: ToolCallOptions = {}): Promise<void> {
    const { session = this.session, runMs = 400, output, error } = options
    const message = this.startAssistant(session)
    const id = `${message.id}_0`
    const call: ToolCallPart = { tool, callId: `call_${id}`, state: "TOOL_EXECUTION_STATE_RUNNING", inputJson: JSON.stringify(input) }
    message.parts!.push({ id, toolCall: call })
    this.backend.emitSession(session, { partStarted: { message: message.id, part: id, kind: "tool_call", tool, callId: call.callId } })
    this.backend.emitSession(session, { toolStateChanged: { message: message.id, part: id, ...call } })
    await this.sleep(runMs)
    this.live(session)
    Object.assign(call, error === undefined
      ? { state: "TOOL_EXECUTION_STATE_OK", outputJson: JSON.stringify(output ?? {}), durationMs: String(runMs) }
      : { state: "TOOL_EXECUTION_STATE_ERROR", errorCode: "tool_error", errorMessage: error })
    this.backend.emitSession(session, { toolStateChanged: { message: message.id, part: id, ...call } })
    this.finish(session, message, "FINISH_REASON_TOOL_CALLS")
  }

  private ask(session: string, interaction: Omit<Interaction, "id" | "session">, event: "permissionRequested" | "questionRequested"): Promise<Record<string, unknown>> {
    this.live(session)
    const full: Interaction = { id: `ask_${++this.shared.asks}`, session, ...interaction }
    this.backend.interactions.push(full)
    const answer = new Promise<Record<string, unknown>>((resolve) => this.shared.waiting.set(full.id, resolve))
    this.backend.emitSession(session, { [event]: { interaction: full } })
    this.backend.emitGlobal({ session, [event]: { interaction: full } })
    return answer
  }

  /** A permission ask; resolves with the TUI's answer (`{ permission: { allowed, persist? } }`). */
  askPermission(ask: PermissionAsk): Promise<Record<string, unknown>> {
    const { session = this.session, tool = "bash", resource, title = `Run ${tool}`, options = ["Allow once", "Always allow", "Deny"] } = ask
    return this.ask(session, {
      type: "INTERACTION_TYPE_PERMISSION", title, detail: resource, options,
      payload: { tool, action: tool, resource, always: [resource], agent: "hya-main" },
    }, "permissionRequested")
  }

  /** A question; resolves with the TUI's answer (`{ question: { answer } }`). */
  askQuestion(title: string, options: string[] = [], session = this.session): Promise<Record<string, unknown>> {
    return this.ask(session, { type: "INTERACTION_TYPE_QUESTION", title, options }, "questionRequested")
  }

  /** Delay every request by `ms`. */
  setLatency(ms: number): void {
    this.backend.faults.latencyMs = ms
  }

  /** Answer requests matching `match` (a substring of `METHOD /path?query`, or a pattern) with `status`. */
  failRoute(match: string | RegExp, status: number, times?: number): void {
    this.backend.faults.failRoute({ match, status, ...(times === undefined ? {} : { times }) })
  }

  /** Drop every stream and refuse connections for `ms`, as a lost network does. */
  disconnect(ms: number): void {
    this.backend.faults.down(ms)
    this.backend.closeAllStreams()
  }

  /** Stop the server as `hya server stop` does (`serverStopping {reason}`); it stays down until `restore()`. */
  serverShutdown(reason = "stop"): void {
    this.backend.stopStreams(reason)
    this.backend.faults.down(Number.POSITIVE_INFINITY)
  }

  /** Clear latency, failing routes, and downtime. */
  restore(): void {
    this.backend.faults.clear()
  }
}
