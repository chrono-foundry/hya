/**
 * The transient streaming overlay: stream frames folded by message and part
 * id, shown on top of the server projection until the projection catches up.
 *
 * The projection (`ListMessages`) stays authoritative. The overlay only
 * covers what the projection cannot show yet — above all the live assistant
 * text of the in-flight round, which is not in the projection until the
 * round's durable `partReplaced`. Fold rules (docs/protocol/README.md "Live
 * and durable frames"):
 *
 * - Durable frames carry `seq`; one at or below the last applied seq is a
 *   duplicate (reconnect / gap-fill overlap) and is ignored. Live frames have
 *   no `seq` and are always applied.
 * - `partStarted` for a known part id is not a new part (live + durable start).
 * - `partAppended` appends `textDelta`; `partReplaced` sets the whole text.
 * - After reconnect or `resync` (`markLiveLost`), live deltas of parts that were already
 *   streaming are dropped until the durable `partReplaced` sets their text,
 *   so a gap never garbles the text.
 * - Tool calls (docs/protocol/README.md "Tool calls"):
 *   argument fragments are live-only; start and state changes are durable.
 *   `partStarted{kind: "tool_call", tool, callId}` starts a pending tool
 *   part, each `partAppended` appends an argument fragment to its input,
 *   and `toolStateChanged` sets the state and every field it carries
 *   (`inputJson` replaces the fragments), keeping the fields it does not.
 *   An overwrite frame (empty `callId`) keeps the part's call id. When the
 *   projection has the same part, the more advanced state wins the merge;
 *   live fragments fill an unknown pending input.
 *
 * Pure TypeScript (no Solid): the store wraps it and publishes snapshots.
 */
import type { AttachmentPart, MessageError, MessageInfo, MessagePart, StreamEvent, ToolCallPart } from "../client"

interface OverlayPart {
  id: string
  kind: "text" | "reasoning" | "tool_call" | "attachment"
  /** Text, reasoning, or (tool calls) the argument fragments so far. */
  text: string
  /** Tool calls: the folded state (`inputJson` once the arguments are complete). */
  tool?: ToolCallPart
  /** `attachment` parts only (`partsAdded`). */
  attachment?: AttachmentPart
  /** Text was set by a durable frame; later live deltas are late duplicates. */
  durable: boolean
  /** Live deltas were lost (resync) before the durable text arrived. */
  liveLost: boolean
  view?: MessagePart
}

interface PublishedParts {
  projection: MessageInfo | undefined
  parts: MessagePart[]
  projected: Map<string, MessagePart>
  indices: Map<string, number>
}

const emptyProjection: MessageInfo[] = []

interface OverlayMessage {
  id: string
  role: string | undefined
  finish?: string
  cause?: string
  error?: MessageError
  parts: Map<string, OverlayPart>
  dirtyParts: Set<string>
  deletedParts?: Set<string>
  published?: PublishedParts
  view?: MessageInfo
}

/** A message's terminal frame, as reported by `apply`. */
export interface FinishedInfo {
  message: string
  role: string | undefined
  finish: string | undefined
  cause?: string
}

export interface OverlayEffect {
  /** The overlay's visible content changed (a flush is due). */
  changed: boolean
  /** A durable frame newer than the last applied seq was applied. */
  durable: boolean
  /** Message addressed by a part start or tool update folded into the overlay. */
  foldedPartMessage?: string
  /** Set for `messageFinished`. */
  finished?: FinishedInfo
}

const none: OverlayEffect = { changed: false, durable: false }

export const assistantRole = "ROLE_ASSISTANT"
export const toolCallsFinish = "FINISH_REASON_TOOL_CALLS"

export class TranscriptOverlay {
  private seq: bigint
  private readonly byId = new Map<string, OverlayMessage>()

  constructor(lastSeq = "0") {
    this.seq = BigInt(lastSeq || "0")
  }

  /** Last applied durable sequence, as a decimal string (64-bit safe). */
  get lastSeq(): string { return this.seq.toString() }

  /** Forget everything (session switch) and continue after `lastSeq`. */
  reset(lastSeq = "0"): void {
    this.byId.clear()
    this.seq = BigInt(lastSeq || "0")
  }

  /** Whether the overlay has seen `messageStarted` (or any frame) for `id`. */
  knows(id: string): boolean { return this.byId.has(id) }

  role(id: string): string | undefined { return this.byId.get(id)?.role }

  /** Fold one stream event. */
  apply(event: StreamEvent): OverlayEffect {
    const durable = Boolean(event.seq && event.seq !== "0")
    if (durable) {
      const seq = BigInt(event.seq!)
      if (seq <= this.seq) return none
      this.seq = seq
    }
    const base: OverlayEffect = { changed: false, durable }
    if (event.messageStarted) {
      const message = this.message(event.messageStarted.message, event.messageStarted.role)
      if (event.messageStarted.role && message.role !== event.messageStarted.role) {
        message.role = event.messageStarted.role
        message.view = undefined
      }
      return { ...base, changed: true }
    }
    if (event.messageFinished) {
      const { message: id, finish, cause } = event.messageFinished
      const message = this.byId.get(id)
      if (message) {
        message.finish = finish
        message.cause = cause
        message.view = undefined
      }
      return {
        ...base,
        changed: Boolean(message),
        finished: { message: id, role: message?.role, finish, ...(cause ? { cause } : {}) },
      }
    }
    if (event.partStarted) {
      const { message: id, part: partId, kind, tool, callId } = event.partStarted
      if (kind !== "text" && kind !== "reasoning" && kind !== "tool_call") return base
      const message = this.message(id, durable ? undefined : assistantRole)
      if (message.parts.has(partId)) return { ...base, foldedPartMessage: id }
      message.parts.set(partId, {
        id: partId, kind, text: "", durable: false, liveLost: false,
        ...(kind === "tool_call" ? { tool: { tool: tool ?? "", ...(callId ? { callId } : {}), state: "TOOL_EXECUTION_STATE_PENDING" } } : {}),
      })
      message.dirtyParts.add(partId)
      message.view = undefined
      return { ...base, changed: true, foldedPartMessage: id }
    }
    if (event.partAppended) {
      const { message: id, part: partId, textDelta } = event.partAppended
      const found = this.part(id, partId)
      if (!found || !textDelta) return base
      if (!durable && (found.part.durable || found.part.liveLost)) return base
      found.part.text += textDelta
      found.part.view = undefined
      found.message.dirtyParts.add(partId)
      found.message.view = undefined
      return { ...base, changed: true }
    }
    if (event.toolStateChanged) {
      const { message: id, part: partId, ...fields } = event.toolStateChanged
      let found = this.part(id, partId)
      if (!found) {
        // An overwrite of a part this overlay never saw starts it.
        const message = this.message(id, assistantRole)
        const part: OverlayPart = { id: partId, kind: "tool_call", text: "", durable: true, liveLost: false, tool: { tool: "" } }
        message.parts.set(partId, part)
        found = { message, part }
      }
      const known = Object.fromEntries(Object.entries(fields).filter(([, value]) => value !== undefined && value !== ""))
      found.part.tool = { ...(found.part.tool ?? { tool: "" }), ...known }
      found.part.view = undefined
      found.message.dirtyParts.add(partId)
      found.message.view = undefined
      return { ...base, changed: true, foldedPartMessage: id }
    }
    if (event.partDeleted) {
      const { message: id, part } = event.partDeleted
      const message = this.message(id, undefined)
      const deleted = message.deletedParts ??= new Set()
      deleted.add(part)
      message.parts.delete(part)
      // Ordered removal changes the positions of the following parts.
      message.published = undefined
      message.view = undefined
      return { ...base, changed: true }
    }
    if (event.partReplaced) {
      const { message: id, part: partId, text } = event.partReplaced
      const found = this.part(id, partId)
      if (!found) return base
      found.part.text = text ?? ""
      found.part.view = undefined
      found.message.dirtyParts.add(partId)
      if (durable) {
        found.part.durable = true
        found.part.liveLost = false
      }
      found.message.view = undefined
      return { ...base, changed: true }
    }
    if (event.partsAdded) {
      const { message: id, parts } = event.partsAdded
      const message = this.message(id, durable ? undefined : assistantRole)
      let changed = false
      for (const part of parts ?? []) {
        if (!part.attachment || message.parts.has(part.id)) continue
        message.parts.set(part.id, { id: part.id, kind: "attachment", text: "", attachment: part.attachment, durable: true, liveLost: false })
        message.dirtyParts.add(part.id)
        changed = true
      }
      if (changed) message.view = undefined
      return { ...base, changed }
    }
    if (event.errorReported?.message) {
      const { message: id, code, errorMessage } = event.errorReported
      const message = this.message(id, assistantRole)
      message.error = { code: code ?? "", message: errorMessage ?? "" }
      message.view = undefined
      return { ...base, changed: true }
    }
    return base
  }

  /** A `resync` lost frames: stop live deltas of parts that were mid-stream. */
  markLiveLost(): void {
    for (const message of this.byId.values()) {
      for (const part of message.parts.values()) if (!part.durable) part.liveLost = true
    }
  }

  /**
   * The assistant message that ended the turn started by user message
   * `userMessage`: the first later assistant `messageFinished` whose finish is
   * not `FINISH_REASON_TOOL_CALLS` (a tool-call round continues the turn).
   */
  turnEnd(userMessage: string): FinishedInfo | undefined {
    let after = false
    for (const message of this.byId.values()) {
      if (message.id === userMessage) {
        after = true
        continue
      }
      if (after && message.role === assistantRole && message.finish && message.finish !== toolCallsFinish) {
        return { message: message.id, role: message.role, finish: message.finish, ...(message.cause ? { cause: message.cause } : {}) }
      }
    }
    return undefined
  }

  error(id: string): MessageError | undefined { return this.byId.get(id)?.error }

  /** Drop messages the projection already shows finished; it is authoritative for them. */
  prune(projection: MessageInfo[]): void {
    for (const message of projection) if (message.finish) this.byId.delete(message.id)
  }

  /**
   * Publish the transcript in display order. A changed message gets a new
   * view, backed by its shared, store-owned parts array until the next
   * projection or ordered deletion rebuilds it. Individual parts are immutable.
   */
  messages(projection = emptyProjection): MessageInfo[] {
    if (this.byId.size === 0) return projection
    const messages = projection.map((row) => {
      const live = this.byId.get(row.id)
      return live && !row.finish ? publishMessage(live, row) : row
    })
    const projectedIds = new Set(projection.map((row) => row.id))
    for (const [id, live] of this.byId) {
      if (!projectedIds.has(id)) messages.push(publishMessage(live, undefined))
    }
    return messages
  }

  /** The last merged id, including messages received since the last flush. */
  lastMessageId(projection: MessageInfo[]): string {
    const projected = new Set(projection.map((message) => message.id))
    let last = projection.at(-1)?.id ?? ""
    for (const id of this.byId.keys()) if (!projected.has(id)) last = id
    return last
  }

  private message(id: string, role: string | undefined): OverlayMessage {
    let message = this.byId.get(id)
    if (!message) {
      message = { id, role, parts: new Map(), dirtyParts: new Set() }
      this.byId.set(id, message)
    }
    return message
  }

  private part(messageId: string, partId: string): { message: OverlayMessage; part: OverlayPart } | undefined {
    const message = this.byId.get(messageId)
    const part = message?.parts.get(partId)
    return message && part ? { message, part } : undefined
  }
}

function toPart(part: OverlayPart): MessagePart {
  if (part.kind === "tool_call") {
    const tool = part.tool ?? { tool: "" }
    // Until `toolStateChanged` carries the parsed input, the fragments are the input.
    return { id: part.id, toolCall: { ...tool, inputJson: tool.inputJson ?? part.text } }
  }
  if (part.kind === "attachment") return { id: part.id, attachment: part.attachment }
  return part.kind === "text" ? { id: part.id, text: { text: part.text } } : { id: part.id, reasoning: { text: part.text } }
}

const toolRank: Record<string, number> = {
  TOOL_EXECUTION_STATE_PENDING: 0, TOOL_EXECUTION_STATE_RUNNING: 1, TOOL_EXECUTION_STATE_OK: 2, TOOL_EXECUTION_STATE_ERROR: 2,
}

/** Live arguments fill pending input; otherwise the more advanced state wins. */
function mergeTool(projected: ToolCallPart, live: ToolCallPart): ToolCallPart {
  if (projected.state === "TOOL_EXECUTION_STATE_PENDING" && live.state === "TOOL_EXECUTION_STATE_PENDING" && !projected.inputJson && live.inputJson) {
    return { ...projected, inputJson: live.inputJson }
  }
  if ((toolRank[live.state ?? ""] ?? 0) <= (toolRank[projected.state ?? ""] ?? 0)) return projected
  const known = Object.fromEntries(Object.entries(live).filter(([, value]) => value !== undefined && value !== ""))
  return { ...projected, ...known }
}

function partText(part: MessagePart): string | undefined {
  return part.text?.text ?? part.reasoning?.text
}

/** Overlay text replaces a projected text/reasoning part of the same id. */
function withText(part: MessagePart, text: string): MessagePart {
  if (part.text) return { ...part, text: { ...part.text, text } }
  if (part.reasoning) return { ...part, reasoning: { ...part.reasoning, text } }
  return part
}

function mergePart(projected: MessagePart, live: MessagePart): MessagePart {
  if (projected.toolCall && live.toolCall) {
    const tool = mergeTool(projected.toolCall, live.toolCall)
    return tool === projected.toolCall ? projected : { ...projected, toolCall: tool }
  }
  const text = partText(live)
  return text !== undefined && text !== partText(projected) ? withText(projected, text) : projected
}

function publishMessage(message: OverlayMessage, projection: MessageInfo | undefined): MessageInfo {
  let published = message.published
  if (!published || published.projection !== projection) {
    published = { projection, parts: [], projected: new Map(), indices: new Map() }
    for (const part of projection?.parts ?? []) {
      if (message.deletedParts?.has(part.id)) continue
      published.projected.set(part.id, part)
      published.indices.set(part.id, published.parts.length)
      published.parts.push(part)
    }
    message.published = published
    message.view = undefined
    message.dirtyParts = new Set(message.parts.keys())
  }

  for (const id of message.dirtyParts) {
    const part = message.parts.get(id)
    if (!part) continue
    const live = part.view ??= toPart(part)
    const projected = published.projected.get(id)
    let index = published.indices.get(id)
    if (index === undefined) {
      index = published.parts.length
      published.indices.set(id, index)
    }
    published.parts[index] = projected ? mergePart(projected, live) : live
  }
  message.dirtyParts.clear()

  const finish = message.finish ?? projection?.finish
  const error = message.error ?? projection?.error
  return message.view ??= {
    id: message.id,
    role: message.role ?? assistantRole,
    ...projection,
    parts: published.parts,
    ...(finish ? { finish } : {}),
    ...(error ? { error } : {}),
  }
}
