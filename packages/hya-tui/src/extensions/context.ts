import { contextUsage, modelEffortLabel, modelReference, sessionTokens, todoStatusText, webLabel } from "../state/format"
import { effectiveMode, modeDisplay } from "../state/modes"
import { sessionsInScope } from "../state/projects"
import { waitingKind } from "../state/prompts"
import { forkSourceText } from "../state/revert"
import type { AppState } from "../state/store"
import { tuiVersion } from "../version"
import { defined, isJson, type ExtensionContext, type JsonValue } from "./wire"

export interface ExtensionStatusFeed { readonly server: string; readonly items: readonly { readonly label: string; readonly text: string; readonly priority: number }[] }
const hostOf = (url: string) => url.replace(/^https?:\/\//, "").replace(/\/$/, ""), todoStatuses: readonly string[] = ["pending", "in_progress", "blocked", "completed"]
export function extensionContext(state: AppState, terminal: { width: number; height: number }, feed: ExtensionStatusFeed): ExtensionContext {
  const s = state.selected, proj = state.projects.find((r) => r.id === state.activeProjectId), dir = s?.workdir || proj?.roots[0] || "", mode = modeDisplay(effectiveMode(state), state.permissionModes), extRaw = s?.extensions && typeof s.extensions === "object" && !Array.isArray(s.extensions) ? Object.entries(s.extensions).filter(([, v]) => isJson(v)) : []
  return defined({
    terminal: { columns: terminal.width, rows: terminal.height },
    session: s ? defined({ id: s.id, busy: state.running, agent: s.agent, title: s.title || undefined, model: modelReference(s), mode: s.permissionMode || undefined, workdir: s.workdir || undefined }) : undefined,
    transcript: s ? state.mergedTranscript.slice(-50).map((m) => ({ role: m.role.replace(/^ROLE_/, "").toLowerCase(), text: (m.parts ?? []).map((p) => p.text?.text ?? "").join("").slice(0, 4_000) })) : undefined,
    workspace: dir ? defined({ directory: dir, project: proj ? { id: proj.id, name: proj.name } : undefined }) : undefined,
    git: state.vcs ? defined({ branch: state.vcs.branch || undefined, head: state.vcs.head || undefined, dirty: state.vcs.dirty ?? 0, ahead: state.vcs.ahead ?? 0, behind: state.vcs.behind ?? 0 }) : undefined,
    sessions: defined({ ready: state.ready, selected: s?.id, items: sessionsInScope(state.sessions, state.activeProjectId, false).map((r) => defined({ id: r.id, title: r.title || undefined, agent: r.agent, temporary: r.kind === "SESSION_KIND_TEMPORARY", archived: r.archived === true, busy: r.busy === true, waiting: Boolean(waitingKind(state.interactions, r.id)), parent: r.parent || undefined, created: Number.isFinite(Date.parse(r.timeCreated ?? "")) ? Date.parse(r.timeCreated ?? "") : undefined })) }),
    projects: defined({ ready: state.ready, active: state.activeProjectId || undefined, error: state.projectsError || undefined, items: state.projects.map((r) => defined({ id: r.id, name: r.name, roots: r.roots, busy: r.busy === true, sessionCount: r.sessionCount })) }),
    todos: state.todos.flatMap((t) => { const st = todoStatusText(t.status); return todoStatuses.includes(st) ? [{ status: st as NonNullable<ExtensionContext["todos"]>[number]["status"], content: t.content }] : [] }),
    status: defined({ ready: state.ready, vim: state.vim ? defined({ normal: state.vimMode === "normal", pending: state.vimPending || undefined }) : undefined, mode: { text: mode.text, tone: (mode.tone === "error" ? "error" : mode.tone === "accent" ? "accent" : "strong") as "strong" | "accent" | "error" }, session: s ? defined({ id: s.id, title: s.title || undefined, agent: s.agent, forked: forkSourceText(s.forkedFrom, state.sessions) || undefined, model: modelEffortLabel(s), modelShort: modelEffortLabel(s, true), messages: state.mergedTranscript.length, workdir: s.workdir || undefined, context: contextUsage(state), tokens: sessionTokens(s.usage) }) : undefined, branch: state.gitBranch || undefined, todos: state.todos.length ? { done: state.todos.filter((t) => todoStatusText(t.status) === "completed").length, total: state.todos.length } : undefined, items: feed.items, server: hostOf(feed.server), web: state.web ? defined({ host: state.web.url ? hostOf(state.web.url) : undefined, label: webLabel(state.web) ?? "" }) : undefined, versions: defined({ tui: tuiVersion, backend: state.serverVersion || undefined }), connection: (state.backendStopped ? "stopped" : state.connected ? "connected" : "disconnected") as "connected" | "disconnected" | "stopped" }),
    extension_state: extRaw.length ? Object.fromEntries(extRaw) as Record<string, JsonValue> : undefined,
  })
}
