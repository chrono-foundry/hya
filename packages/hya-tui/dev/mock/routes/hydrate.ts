/**
 * `POST /v2/tui-hydrate`: the one-round-trip startup snapshot, choosing the
 * initial session the way `hydrate_tui` in crates/hya-server/src/v2/process.rs
 * does (resume > explicit session > --continue > newest durable root, waiting
 * roots first > a new ephemeral session). Trust is always granted here.
 */
import type { HydrateTuiRequest, HydrateTuiResponse, SessionInfo } from "../../../src/client"
import { jsonResponse, type FakeBackend, type MockRequest } from "../backend"

const newest = (rows: SessionInfo[]): SessionInfo | undefined =>
  rows.reduce<SessionInfo | undefined>((best, row) => (best && (best.timeUpdated ?? "") >= (row.timeUpdated ?? "") ? best : row), undefined)

/** Root sessions of `roots` whose tree has a pending interaction. */
function waitingRoots(b: FakeBackend, roots: SessionInfo[], projectRows: SessionInfo[]): SessionInfo[] {
  const asked = new Set(b.interactions.flatMap((ask) => (ask.session ? [ask.session] : [])))
  if (asked.size === 0) return []
  return roots.filter((root) => {
    const tree = new Set([root.id])
    for (let grew = true; grew;) {
      grew = false
      for (const row of projectRows) {
        if (row.parent && tree.has(row.parent) && !tree.has(row.id)) {
          tree.add(row.id)
          grew = true
        }
      }
    }
    return [...tree].some((id) => asked.has(id))
  })
}

export async function hydrateRoutes(b: FakeBackend, { method, pathname, body }: MockRequest): Promise<Response | undefined> {
  if (method !== "POST" || pathname !== "/v2/tui-hydrate") return undefined
  const request = (body ?? {}) as HydrateTuiRequest
  const directory = request.remote ? "" : (request.directory || "")
  const { project, created } = directory && request.ensureProject
    ? b.ensureProject(directory)
    : { project: directory ? b.projects.find((p) => p.roots.some((r) => directory === r || directory.startsWith(`${r}/`))) : undefined, created: false }
  const sessions = b.sessions.filter((s) => !s.archived)

  let initial: SessionInfo | undefined
  let initialCreated = false
  let initialResumed = false
  let missing = ""
  const byId = (id: string | undefined) => b.sessions.find((s) => s.id === id?.trim())
  if (request.resumeSession) {
    initial = byId(request.resumeSession)
    if (!initial) missing = ` · session ${request.resumeSession} not found`
    else {
      if (request.unarchiveInitial) initial.archived = false
      initialResumed = true
      if (!sessions.includes(initial)) sessions.unshift(initial)
    }
  } else if (request.resumePicker) {
    // The TUI opens its picker.
  } else if (request.session) {
    initial = byId(request.session)
    if (!initial) missing = ` · session ${request.session} not found`
  } else if (request.continueSession) {
    initial = project ? newest(b.sessions.filter((s) => !s.parent && !s.archived && s.projectId === project.id)) : undefined
    if (!initial) missing = !project && request.remote ? " · --continue needs a project" : " · no earlier session in this project"
  } else if (!request.remote && project) {
    const projectRows = b.sessions.filter((s) => s.projectId === project.id)
    const durableRoots = projectRows.filter((s) => !s.parent && !s.ephemeral)
    initial = newest(waitingRoots(b, durableRoots, projectRows)) ?? newest(durableRoots)
    if (initial) {
      if (initial.archived && request.unarchiveInitial) initial.archived = false
      if (!sessions.includes(initial)) sessions.unshift(initial)
      initialResumed = true
    } else if (request.createEphemeralIfNone) {
      initial = b.createSession({ projectId: project.id, workdir: directory, ephemeral: true })
      sessions.unshift(initial)
      initialCreated = true
    }
  }

  const all = initial ? b.messages.get(initial.id) ?? [] : []
  const tail = request.tailMessages && request.tailMessages > 0 ? all.slice(-request.tailMessages) : all
  const response: HydrateTuiResponse = {
    location: { version: b.version, directory: directory || b.directory, pid: b.pid },
    trusted: true,
    ...(project ? { activeProject: project } : {}),
    projectCreated: created,
    trust: directory ? [{ canonicalPath: directory, trust: "all", detectedArtifacts: [] }] : [],
    bootstrap: { ...b.bootstrap(), providers: b.providers },
    projects: b.projects,
    protocols: b.protocols,
    permissionModes: b.permissionModes,
    commandDiagnostics: b.commandDiagnostics,
    skillDiagnostics: b.skillDiagnostics,
    sessions,
    ...(initial ? {
      initialSession: initial,
      initialMessages: tail,
      hasOlderMessages: tail.length < all.length,
      initialTodos: { items: b.todos.get(initial.id) ?? [] },
    } : {}),
    initialSessionCreated: initialCreated,
    initialSessionResumed: initialResumed,
    initialSessionMissing: missing,
    tuiExtensions: b.tuiExtensions,
    bundles: b.bundles,
  }
  return jsonResponse(response)
}
