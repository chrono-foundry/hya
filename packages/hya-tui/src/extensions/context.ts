import { contextUsage, modelEffortLabel, modelReference, sessionTokens, todoStatusText, webLabel } from "../state/format"
import { effectiveMode, modeDisplay } from "../state/modes"
import { sessionsInScope } from "../state/projects"
import { forkSourceText } from "../state/revert"
import { turnActive, type AppState } from "../state/store"
import { tuiVersion } from "../version"
import { defined, isJson, type ExtensionContext, type ExtensionPermission, type JsonValue } from "./wire"

export interface ExtensionStatusFeed { readonly server: string; readonly items: readonly { readonly label: string; readonly text: string; readonly priority: number }[] }
type SessionMemberItem = NonNullable<NonNullable<ExtensionContext["sessions"]>["items"][number]["members"]>[number]
const hostOf = (url: string) => url.replace(/^https?:\/\//, "").replace(/\/$/, ""), todoStatuses: readonly string[] = ["pending", "in_progress", "blocked", "completed"]
const memberCache = new WeakMap<Record<string, unknown>, { readonly sessionId: string; readonly members: readonly SessionMemberItem[] | undefined }>()
const nonEmptyStr = (v: unknown): string | undefined => typeof v === "string" && v.trim() ? v.trim() : undefined

export function sessionMembersFromExtensions(sessionId: string, extensions: Record<string, unknown> | undefined): readonly SessionMemberItem[] | undefined {
  if (!extensions || typeof extensions !== "object" || Array.isArray(extensions)) return undefined
  const cached = memberCache.get(extensions)
  if (cached && cached.sessionId === sessionId) return cached.members
  const byChild = new Map<string, SessionMemberItem>()
  const upsert = (child: string | undefined, patch: { readonly handle?: string; readonly description?: string; readonly agent?: string }) => {
    if (!child || child === sessionId) return
    const prev = byChild.get(child)
    if (!prev) {
      byChild.set(child, defined({ child, handle: patch.handle, description: patch.description, agent: patch.agent }))
      return
    }
    byChild.set(child, defined({
      child,
      handle: prev.handle || patch.handle,
      description: prev.description || patch.description,
      agent: prev.agent || patch.agent,
    }))
  }
  for (const slice of Object.values(extensions)) {
    if (!slice || typeof slice !== "object" || Array.isArray(slice)) continue
    const st = slice as Record<string, unknown>
    if (Array.isArray(st.members)) {
      for (const raw of st.members) {
        if (!raw || typeof raw !== "object" || Array.isArray(raw)) continue
        const m = raw as Record<string, unknown>
        upsert(nonEmptyStr(m.child) ?? nonEmptyStr(m.session) ?? nonEmptyStr(m.sessionId), {
          handle: nonEmptyStr(m.handle),
          description: nonEmptyStr(m.description),
          agent: nonEmptyStr(m.agent_type) ?? nonEmptyStr(m["subagent_type"]) ?? nonEmptyStr(m.agent),
        })
      }
    }
    for (const tableKey of ["roster", "archived"] as const) {
      const table = st[tableKey]
      if (!table || typeof table !== "object" || Array.isArray(table)) continue
      for (const [handleKey, raw] of Object.entries(table as Record<string, unknown>)) {
        if (!raw || typeof raw !== "object" || Array.isArray(raw)) continue
        const e = raw as Record<string, unknown>
        upsert(nonEmptyStr(e.session) ?? nonEmptyStr(e.sessionId) ?? nonEmptyStr(e.child), {
          handle: nonEmptyStr(e.handle) ?? nonEmptyStr(handleKey),
          description: nonEmptyStr(e.description) ?? nonEmptyStr(e.current_task),
          agent: nonEmptyStr(e.agent_type) ?? nonEmptyStr(e.agent),
        })
      }
    }
  }
  const result = byChild.size ? [...byChild.values()] : undefined
  memberCache.set(extensions, { sessionId, members: result })
  return result
}

export function extensionContext(state: AppState, terminal: { width: number; height: number }, feed: ExtensionStatusFeed, perms?: ReadonlySet<ExtensionPermission>): ExtensionContext {
  const want = (p: ExtensionPermission) => !perms || perms.has(p)
  const s = state.selected, proj = want("tui.workspace.read") ? state.projects.find((r) => r.id === state.activeProjectId) : undefined, dir = s?.workdir || proj?.roots[0] || ""
  const mode = want("tui.status.read") ? modeDisplay(effectiveMode(state), state.permissionModes) : undefined
  const extRaw = want("tui.extension_state.read") && s?.extensions && typeof s.extensions === "object" && !Array.isArray(s.extensions) ? Object.entries(s.extensions).filter(([, v]) => isJson(v)) : []
  let sessionsSection: ExtensionContext["sessions"]
  if (want("tui.sessions.read")) {
    const waitingIds = state.interactions.length ? new Set(state.interactions.map((i) => i.session).filter((id): id is string => Boolean(id))) : undefined
    sessionsSection = defined({
      ready: state.ready,
      selected: s?.id,
      items: sessionsInScope(state.sessions, state.activeProjectId, false).map((r) => {
        const ts = r.timeCreated ? Date.parse(r.timeCreated) : NaN
        const members = sessionMembersFromExtensions(r.id, r.id === s?.id ? (s.extensions ?? r.extensions) : r.extensions)
        return defined({ id: r.id, title: r.title || undefined, agent: r.agent, temporary: r.kind === "SESSION_KIND_TEMPORARY", archived: r.archived === true, busy: r.busy === true, waiting: waitingIds ? waitingIds.has(r.id) : false, parent: r.parent || undefined, created: Number.isFinite(ts) ? ts : undefined, members })
      }),
    })
  }
  return defined({
    terminal: { columns: terminal.width, rows: terminal.height },
    session: want("tui.session.read") && s ? defined({ id: s.id, busy: turnActive(state), agent: s.agent, title: s.title || undefined, model: modelReference(s), mode: s.permissionMode || undefined, workdir: s.workdir || undefined }) : undefined,
    transcript: want("tui.transcript.read") && s ? state.mergedTranscript.slice(-50).map((m) => ({ role: m.role.replace(/^ROLE_/, "").toLowerCase(), text: (m.parts ?? []).map((p) => p.text?.text ?? "").join("").slice(0, 4_000) })) : undefined,
    workspace: want("tui.workspace.read") && dir ? defined({ directory: dir, project: proj ? { id: proj.id, name: proj.name } : undefined }) : undefined,
    git: want("workspace.git.read") && state.vcs ? defined({ branch: state.vcs.branch || undefined, head: state.vcs.head || undefined, dirty: state.vcs.dirty ?? 0, ahead: state.vcs.ahead ?? 0, behind: state.vcs.behind ?? 0 }) : undefined,
    sessions: sessionsSection,
    interactions: want("tui.interactions.read") ? state.interactions.map((i) => defined({ id: i.id, session: i.session || undefined, type: i.type.replace(/^INTERACTION_TYPE_/, "").toLowerCase(), title: i.title, detail: i.detail || undefined, options: i.options?.length ? i.options : undefined, followerCount: i.group ? Math.max(0, i.group.memberCount - 1) : undefined })) : undefined,
    projects: want("tui.projects.read") ? defined({ ready: state.ready, active: state.activeProjectId || undefined, error: state.projectsError || undefined, items: state.projects.map((r) => defined({ id: r.id, name: r.name, roots: r.roots, busy: r.busy === true, sessionCount: r.sessionCount })) }) : undefined,
    todos: want("tui.todos.read") ? state.todos.flatMap((t) => { const st = todoStatusText(t.status); return todoStatuses.includes(st) ? [{ status: st as NonNullable<ExtensionContext["todos"]>[number]["status"], content: t.content }] : [] }) : undefined,
    status: mode ? defined({ ready: state.ready, vim: state.vim ? defined({ normal: state.vimMode === "normal", pending: state.vimPending || undefined }) : undefined, mode: { text: mode.text, tone: (mode.tone === "error" ? "error" : mode.tone === "accent" ? "accent" : "strong") as "strong" | "accent" | "error" }, session: s ? defined({ id: s.id, title: s.title || undefined, agent: s.agent, forked: forkSourceText(s.forkedFrom, state.sessions) || undefined, model: modelEffortLabel(s), modelShort: modelEffortLabel(s, true), messages: state.mergedTranscript.length, workdir: s.workdir || undefined, context: contextUsage(state), tokens: sessionTokens(s.usage) }) : undefined, branch: state.gitBranch || undefined, todos: state.todos.length ? { done: state.todos.filter((t) => todoStatusText(t.status) === "completed").length, total: state.todos.length } : undefined, items: feed.items, server: hostOf(feed.server), web: state.web ? defined({ host: state.web.url ? hostOf(state.web.url) : undefined, label: webLabel(state.web) ?? "" }) : undefined, versions: defined({ tui: tuiVersion, backend: state.serverVersion || undefined }), connection: (state.backendStopped ? "stopped" : state.connected ? "connected" : "disconnected") as "connected" | "disconnected" | "stopped" }) : undefined,
    extension_state: extRaw.length ? Object.fromEntries(extRaw) as Record<string, JsonValue> : undefined,
  })
}
