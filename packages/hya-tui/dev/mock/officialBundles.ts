/**
 * Default bundle API mocks for the official bundles whose TUIs or the core
 * TUI call them. They read the bundle's state from `session.extensions`, the
 * same place the real reducers project it to. Scenarios replace them with
 * `backend.mockBundleApi`.
 */
import type { FakeBackend } from "./backend"
import { errorResponse, jsonResponse } from "./backend"
import type { BundleApiRoutes } from "./bundleApi"

type MultiAgentState = {
  members?: Array<Record<string, unknown>>
  roster?: Record<string, Record<string, unknown>>
  archived?: Record<string, unknown>
}

function multiAgentParent(b: FakeBackend, child: string) {
  const parent = b.sessions.find((s) => (s.extensions?.["hya/multi-agent"] as MultiAgentState | undefined)?.members?.some((m) => m.child === child))
  const member = (parent?.extensions?.["hya/multi-agent"] as MultiAgentState | undefined)?.members?.find((m) => m.child === child)
  return { parent, member }
}

function globMatch(path: string, pattern: string): boolean {
  if (!pattern || pattern === "*" || pattern === "**/*") return true
  const normalized = pattern.replace(/^\*\*\//, "")
  const escaped = normalized.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*\*/g, "§§").replace(/\*/g, "[^/]*").replace(/§§/g, ".*")
  const needle = normalized.replace(/\*/g, "").toLowerCase()
  return new RegExp(`^${escaped}$`, "i").test(path) || (needle.length > 0 && path.toLowerCase().includes(needle))
}

export const officialBundleApi: Record<string, BundleApiRoutes> = {
  "hya/agent-channels": {
    "GET /inbox": ({ session }) => {
      const ext = session?.extensions?.["hya/agent-channels"] as { inboxes?: Record<string, number[]>; cursors?: Record<string, number>; mail?: { from?: string; body?: string }[] } | undefined
      const unread: { from: string; channel: string; body: string }[] = []
      for (const [handle, indices] of Object.entries(ext?.inboxes ?? {})) {
        const cursor = ext?.cursors?.[handle] ?? 0
        for (const idx of indices) {
          if (idx < cursor) continue
          const msg = ext?.mail?.[idx]
          unread.push({ from: msg?.from ?? "peer", channel: handle, body: msg?.body ?? "" })
        }
      }
      return { handle: "lead", cursor: 0, total: unread.length, unread }
    },
  },
  "hya/multi-agent": {
    "GET /members": ({ session }) => {
      const ext = session?.extensions?.["hya/multi-agent"] as MultiAgentState | undefined
      const roster = ext?.roster ?? {}
      const archived = ext?.archived ?? {}
      const handleByChild = new Map<string, string>()
      for (const [handle, row] of Object.entries(roster)) {
        if (typeof row?.session === "string") handleByChild.set(row.session, handle)
      }
      const members = (ext?.members ?? []).map((m) => {
        const child = typeof m.child === "string" ? m.child : undefined
        const handle = typeof m.handle === "string" ? m.handle : (child ? handleByChild.get(child) : undefined)
        const archiveEntry = handle ? archived[handle] : undefined
        return {
          member: m.member,
          child: child ?? null,
          subagent_type: m.subagent_type ?? "hya-task",
          description: m.description ?? "",
          depth: m.depth ?? 0,
          status: m.status ?? "running",
          summary: m.summary ?? "",
          ...(handle ? { handle } : {}),
          archived: m.archived === true || archiveEntry !== undefined,
          ...(typeof archiveEntry === "string" ? { archive_reason: archiveEntry } : {}),
        }
      })
      return { session: session?.id, root: session?.id, members, roster, archived }
    },
    "POST /archive": ({ session }, b) => {
      const id = session!.id
      const { parent, member } = multiAgentParent(b, id)
      if (member) member.archived = true
      if (parent) b.emitExtensionEvent(parent.id, "hya/multi-agent", "member_archived", { child: id, reason: "user" })
      return { handle: typeof member?.handle === "string" ? member.handle : id, cancelledTurn: false, descendants: [] }
    },
    "POST /steer": ({ session }, b) => {
      const id = session!.id
      const { parent, member } = multiAgentParent(b, id)
      if (member?.archived) {
        member.archived = false
        if (parent) b.emitExtensionEvent(parent.id, "hya/multi-agent", "member_unarchived", { child: id })
      }
      return { from: "user" }
    },
  },
  "hya/workflow": {
    "GET /workflows": (_call, b) => b.workflowsUnavailable
      ? errorResponse(404, "not_found", "bundle hya/workflow is not loaded")
      : { workflows: b.workflows },
    "GET /state": ({ session }, b) => b.workflowState.get(session!.id) ?? {},
    "POST /command": () => ({ ok: true }),
  },
  "hya/workspace-files": {
    "GET /fs/find": ({ query }, b) => {
      const pattern = query.get("pattern") ?? "*"
      const limit = Number(query.get("limit") ?? "50")
      return { paths: [...b.files.keys()].filter((p) => globMatch(p, pattern)).slice(0, limit) }
    },
    "GET /fs/read": ({ query }, b) => {
      const path = query.get("path") ?? ""
      const bytes = b.files.get(path)
      if (!bytes) return errorResponse(404, "not_found", `file not found: ${path}`)
      const mime = path.endsWith(".png") ? "image/png" : path.endsWith(".bmp") ? "image/bmp" : "text/plain"
      return jsonResponse({ content: Buffer.from(bytes).toString("base64"), text: mime === "text/plain", mime })
    },
  },
}
