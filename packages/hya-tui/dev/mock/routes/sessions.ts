import type { SessionInfo } from "../../../src/client"
import { errorResponse, jsonResponse, type FakeBackend, type MockRequest } from "../backend"

export async function sessionRoutes(b: FakeBackend, { method, url, pathname, body }: MockRequest): Promise<Response | undefined> {
  // Sessions
  if (method === "GET" && pathname === "/v2/sessions") {
    const projectId = url.searchParams.get("projectId")
    const includeArchived = url.searchParams.get("includeArchived") === "true"
    const rows = b.sessions.filter((s) => (!projectId || s.projectId === projectId) && (includeArchived || !s.archived))
    return jsonResponse({ sessions: rows })
  }
  if (method === "POST" && pathname === "/v2/sessions") return jsonResponse({ session: b.createSession(body) })

  const sessionAction = /^\/v2\/sessions\/([^/]+)(?:\/(.*))?$/.exec(pathname)
  if (sessionAction) {
    const id = decodeURIComponent(sessionAction[1]!)
    const tail = sessionAction[2] ?? ""
    const session = b.sessions.find((s) => s.id === id)
    if (!session) return errorResponse(404, "not_found", `session ${id} not found`)
    if (tail === "") {
      if (method === "GET") return jsonResponse(session)
      if (method === "PATCH") {
        if (typeof body?.title === "string") session.title = body.title
        if (typeof body?.agent === "string") session.agent = body.agent
        if (typeof body?.permissionMode === "string") session.permissionMode = body.permissionMode
        if (typeof body?.archived === "boolean") session.archived = body.archived
        if (typeof body?.model === "string") {
          const [providerId, ...rest] = body.model.split("/")
          const full = rest.join("/")
          const [modelId, variant] = full.includes("#") ? full.split("#") : [full, undefined]
          session.model = { providerId, modelId, ...(variant ? { variant } : {}) }
          session.effectiveEffort = variant ?? "default"
          session.effortSource = variant ? "session" : "default"
        }
        return jsonResponse(session)
      }
      if (method === "DELETE") {
        b.sessions = b.sessions.filter((s) => s.id !== id)
        b.messages.delete(id)
        return jsonResponse({})
      }
    }
    if (tail === "messages" && method === "GET") return jsonResponse({ messages: b.messages.get(id) ?? [] })
    if (tail === "events" && method === "GET") return jsonResponse({ events: [], nextSeq: session.lastSeq ?? "0" })
    if (tail === "todo" && method === "GET") return jsonResponse({ items: b.todos.get(id) ?? [] })
    if (tail === "workflow" && method === "GET") return jsonResponse(b.workflowState.get(id) ?? {})
    if (tail === "workflow" && method === "POST") return jsonResponse({ ok: true })
    if (tail === "turns" && method === "POST") {
      session.ephemeral = false
      if (b.busy.has(id)) return errorResponse(409, "session_busy", `session_busy: turn ${b.busy.get(id)} is running`)
      if (b.seed.onTurn) return jsonResponse({ turn: await b.seed.onTurn(id, body ?? {}, b) })
      const prompt = body?.prompt as { text?: string } | undefined
      const shell = body?.shell as { command?: string } | undefined
      const cmd = body?.command as { command?: string; arguments?: string } | undefined
      if (shell) {
        const userId = `msg_shell_u_${++b.messageCounter}`
        const msgId = `msg_shell_${++b.messageCounter}`
        const inputJson = JSON.stringify({ command: shell.command })
        const outputJson = JSON.stringify({ stdout: `${shell.command}\n` })
        const list = b.messages.get(id) ?? []
        list.push(
          { id: userId, role: "ROLE_USER", parts: [{ id: `${userId}_t`, text: { text: "The following tool was executed by the user" } }], finish: "FINISH_REASON_STOP" },
          {
            id: msgId, role: "ROLE_ASSISTANT", agent: session.agent,
            parts: [{ id: `${msgId}_p`, toolCall: { tool: "bash", state: "TOOL_EXECUTION_STATE_OK", inputJson, outputJson, durationMs: "5" } }],
            finish: "FINISH_REASON_STOP",
          },
        )
        b.messages.set(id, list)
        b.emitSession(id, { messageStarted: { message: userId, role: "ROLE_USER" } })
        b.emitSession(id, { partStarted: { message: userId, part: `${userId}_t`, kind: "text" } })
        b.emitSession(id, { partAppended: { message: userId, part: `${userId}_t`, textDelta: "The following tool was executed by the user" } })
        b.emitSession(id, { messageFinished: { message: userId, finish: "FINISH_REASON_STOP" } })
        b.emitSession(id, { messageStarted: { message: msgId, role: "ROLE_ASSISTANT" } })
        b.emitSession(id, { partStarted: { message: msgId, part: `${msgId}_p`, kind: "tool_call", tool: "bash" } })
        b.emitSession(id, { toolStateChanged: { message: msgId, part: `${msgId}_p`, tool: "bash", state: "TOOL_EXECUTION_STATE_OK", inputJson, outputJson, durationMs: "5" } })
        b.emitSession(id, { messageFinished: { message: msgId, finish: "FINISH_REASON_STOP" } })
        return jsonResponse({ turn: { id: msgId, state: "TURN_STATE_FINISHED", finish: "FINISH_REASON_STOP" } })
      }
      const turnId = `msg_u${++b.messageCounter}`
      const text = prompt?.text ?? (cmd ? `/${cmd.command}${cmd.arguments ? ` ${cmd.arguments}` : ""}` : "")
      if (b.seed.autoReply !== undefined) {
        const out = typeof b.seed.autoReply === "function" ? b.seed.autoReply(text, id) : b.seed.autoReply
        const replyObj = typeof out === "string" ? { text: out } : out
        b.busy.set(id, turnId)
        queueMicrotask(() => b.emitReply(id, text, replyObj, turnId))
      }
      return jsonResponse({ turn: { id: turnId, state: "TURN_STATE_RUNNING" } })
    }
    const cancelMatch = /^turns\/([^/]+)\/cancel$/.exec(tail)
    if (cancelMatch && method === "POST") {
      const msgId = `msg_cancel_${++b.messageCounter}`
      const list = b.messages.get(id) ?? []
      list.push({ id: msgId, role: "ROLE_ASSISTANT", agent: session.agent, parts: [], finish: "FINISH_REASON_CANCELLED" })
      b.messages.set(id, list)
      b.emitSession(id, { messageStarted: { message: msgId, role: "ROLE_ASSISTANT" } })
      b.emitSession(id, { messageFinished: { message: msgId, finish: "FINISH_REASON_CANCELLED" } })
      b.busy.delete(id)
      return jsonResponse({})
    }
    if (tail === "revert" && method === "POST") {
      const list = b.messages.get(id) ?? []
      if (body?.undo) {
        session.revert = undefined
        return jsonResponse({ session, files: [] })
      }
      const target = body?.messageId
        ? list.find((m) => m.id === body.messageId)
        : [...list].reverse().find((m) => m.role === "ROLE_USER")
      if (!target) return errorResponse(400, "invalid_argument", "nothing to revert")
      const idx = list.indexOf(target)
      const text = target.parts?.map((p) => p.text?.text ?? "").join("") ?? ""
      session.revert = { messageId: target.id, text, hiddenMessages: list.length - idx, files: [] }
      return jsonResponse({ session, files: [] })
    }
    if (tail === "fork" && method === "POST") {
      const list = b.messages.get(id) ?? []
      const cut = body?.messageId ? list.findIndex((m) => m.id === body.messageId) : list.length
      const target = cut >= 0 && cut < list.length ? list[cut] : undefined
      const promptText = target?.parts?.map((p) => p.text?.text ?? "").join("") ?? ""
      const forked: SessionInfo = {
        ...structuredClone(session),
        id: `hysec_${++b.sessionCounter}`,
        title: undefined,
        forkedFrom: { session: id, ...(body?.messageId ? { messageId: String(body.messageId) } : {}) },
      }
      b.sessions.push(forked)
      b.messages.set(forked.id, structuredClone(list.slice(0, cut < 0 ? list.length : cut)))
      return jsonResponse({ session: forked, ...(promptText ? { promptText } : {}) })
    }
    if (tail === "compact" && method === "POST") {
      const seq = b.nextSeq()
      b.emitSession(id, { seq, compactionApplied: { untilSeq: seq, strategy: "rewrite", foldedCount: 2, manual: true } })
      return jsonResponse({ compactedUntilSeq: seq, strategy: "rewrite" })
    }
    if (tail === "summarize" && method === "POST") return jsonResponse({ summaryMessage: "msg_sum" })
    if (tail === "refresh-context" && method === "POST") return jsonResponse({ pending: true })
  }

  return undefined
}
