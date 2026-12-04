import type { ModelSummary, ProjectInfo, ProviderSummary } from "../../../src/client"
import { errorResponse, jsonResponse, type FakeBackend, type MockRequest } from "../backend"

function globMatch(path: string, pattern: string): boolean {
  if (!pattern || pattern === "*" || pattern === "**/*") return true
  const normalized = pattern.replace(/^\*\*\//, "")
  const escaped = normalized.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*\*/g, "§§").replace(/\*/g, "[^/]*").replace(/§§/g, ".*")
  const needle = normalized.replace(/\*/g, "").toLowerCase()
  return new RegExp(`^${escaped}$`, "i").test(path) || (needle.length > 0 && path.toLowerCase().includes(needle))
}

export async function catalogRoutes(b: FakeBackend, { method, url, pathname, body }: MockRequest): Promise<Response | undefined> {
  // Projects
  if (pathname === "/v2/projects/trust") {
    if (method === "GET") return jsonResponse({ canonicalPath: url.searchParams.get("path"), trust: "all", detectedArtifacts: [] })
    if (method === "PUT") return jsonResponse({ canonicalPath: body?.path, trust: body?.trust })
  }
  if (method === "POST" && pathname === "/v2/projects/ensure") {
    const path = String(body?.path ?? b.directory)
    let project = b.projects.find((p) => p.roots.some((r) => path === r || path.startsWith(`${r}/`)))
    let created = false
    if (!project) {
      project = { id: `prj_${b.projects.length + 1}`, name: path.split("/").filter(Boolean).at(-1) ?? "project", roots: [path], sessionCount: 0, busy: false }
      b.projects.push(project)
      created = true
    }
    return jsonResponse({ project, created })
  }
  if (method === "GET" && pathname === "/v2/projects/resolve") {
    const path = url.searchParams.get("path") ?? ""
    const project = b.projects.find((p) => p.roots.some((r) => path === r || path.startsWith(`${r}/`)))
    return jsonResponse({ ...(project ? { project } : {}) })
  }
  if (method === "GET" && pathname === "/v2/projects") return jsonResponse({ projects: b.projects })
  if (method === "POST" && pathname === "/v2/projects") {
    const project: ProjectInfo = { id: `prj_${b.projects.length + 1}`, name: String(body?.name ?? "project"), roots: (body?.roots as string[]) ?? [], sessionCount: 0, busy: false }
    b.projects.push(project)
    return jsonResponse(project)
  }
  const projectMatch = /^\/v2\/projects\/([^/]+)$/.exec(pathname)
  if (projectMatch) {
    const id = decodeURIComponent(projectMatch[1]!)
    const index = b.projects.findIndex((p) => p.id === id)
    if (index < 0) return errorResponse(404, "not_found", `project ${id} not found`)
    if (method === "GET") return jsonResponse(b.projects[index])
    if (method === "PATCH") {
      const next = { ...b.projects[index]!, ...(body?.name !== undefined ? { name: String(body.name) } : {}), ...(Array.isArray(body?.roots) ? { roots: body.roots as string[] } : {}) }
      b.projects[index] = next
      return jsonResponse(next)
    }
    if (method === "DELETE") {
      if (b.sessions.some((s) => s.projectId === id && !s.archived)) return errorResponse(409, "failed_precondition", "project has live sessions")
      b.projects.splice(index, 1)
      return jsonResponse({})
    }
  }

  // Interactions
  if (method === "GET" && pathname === "/v2/interactions") return jsonResponse({ interactions: b.interactions })
  const respondMatch = /^\/v2\/interactions\/([^/]+)\/respond$/.exec(pathname)
  if (method === "POST" && respondMatch) {
    const id = decodeURIComponent(respondMatch[1]!)
    const existing = b.interactions.find((i) => i.id === id)
    b.interactions = b.interactions.filter((i) => i.id !== id)
    await b.seed.onRespond?.(id, body ?? {}, b)
    if (existing?.session) b.emitSession(existing.session, { interactionResolved: { request: id } })
    b.emitGlobal({ interactionResolved: { request: id } })
    return jsonResponse({ applied: true })
  }

  // Catalogs & views
  if (method === "GET" && pathname === "/v2/models") return jsonResponse({ models: b.models })
  if (method === "GET" && pathname === "/v2/agents") return jsonResponse({ agents: b.agents })
  if (method === "GET" && (pathname === "/v2/workflows" || pathname === "/v2/bundles/hya%2Fworkflow/api/workflows")) {
    if (b.workflowsUnavailable) return errorResponse(404, "not_found", "bundle hya/workflow is not loaded")
    return jsonResponse({ workflows: b.workflows })
  }
  if (method === "GET" && pathname === "/v2/providers") return jsonResponse({ providers: b.providers, protocols: b.protocols })
  if (method === "GET" && pathname === "/v2/commands") return jsonResponse({ commands: b.commands, diagnostics: b.commandDiagnostics })
  if (method === "GET" && pathname === "/v2/skills") return jsonResponse({ skills: b.skills, diagnostics: b.skillDiagnostics })
  if (method === "GET" && pathname === "/v2/permission-modes") return jsonResponse({ modes: b.permissionModes })
  if (method === "GET" && pathname === "/v2/tui-extensions") return jsonResponse({ extensions: b.tuiExtensions })
  if (method === "GET" && pathname === "/v2/vcs") return jsonResponse(b.vcs)
  if (method === "GET" && pathname === "/v2/vcs/diff") return jsonResponse({ diff: b.diff })

  // Providers write/test
  const authMatch = /^\/v2\/auth\/([^/]+)$/.exec(pathname)
  if (authMatch) {
    const id = decodeURIComponent(authMatch[1]!)
    const row = b.providers.find((p) => p.id === id)
    if (method === "PUT") {
      if (row) { row.keySource = "saved"; row.auth = "AUTH_STATUS_CREDENTIALED" }
      return jsonResponse({ status: "saved", discovery: { ok: true, result: "models", modelCount: row?.modelCount ?? 0 } })
    }
    if (method === "DELETE") {
      if (row) { row.keySource = "none"; row.auth = "AUTH_STATUS_UNAUTHENTICATED" }
      return jsonResponse({})
    }
  }
  const providerMatch = /^\/v2\/providers\/([^/]+)(?:\/(.*))?$/.exec(pathname)
  if (providerMatch) {
    const id = decodeURIComponent(providerMatch[1]!)
    const tail = providerMatch[2] ?? ""
    if (tail === "" && method === "PUT") {
      const existing = b.providers.find((p) => p.id === id)
      const next: ProviderSummary = {
        id, kind: String(body?.kind ?? "openai"), baseUrl: String(body?.baseUrl ?? ""),
        keySource: body?.apiKey ? "saved" : "none", auth: body?.apiKey ? "AUTH_STATUS_CREDENTIALED" : "AUTH_STATUS_UNAUTHENTICATED",
        modelCount: existing?.modelCount ?? 1, result: "models",
      }
      if (existing) Object.assign(existing, next)
      else b.providers.unshift(next)
      if (!b.models.some((m) => m.providerId === id)) {
        b.models.push({ id: `${id}/alpha`, providerId: id, modelId: "alpha", source: "remote" })
      }
      return jsonResponse({ discovery: { ok: true, result: "models", modelCount: b.models.filter((m) => m.providerId === id).length } })
    }
    if (tail === "refresh" && method === "POST") {
      return jsonResponse({ discovery: { ok: true, result: "models", modelCount: b.models.filter((m) => m.providerId === id).length } })
    }
    if (tail === "models" && method === "PUT") {
      const modelId = String(body?.modelId ?? "")
      const fullId = `${id}/${modelId}`
      const existing = b.models.find((m) => m.id === fullId)
      const patch: Partial<ModelSummary> = {
        ...(body?.displayName ? { displayName: String(body.displayName) } : {}),
        ...(body?.contextLimit ? { contextLimit: String(body.contextLimit) } : {}),
        ...(body?.outputLimit ? { outputLimit: String(body.outputLimit) } : {}),
        ...(typeof body?.reasoning === "boolean" ? { reasoning: body.reasoning } : {}),
      }
      if (existing) { Object.assign(existing, patch); existing.source = existing.source === "remote" ? "override" : "config" }
      else b.models.push({ id: fullId, providerId: id, modelId, source: "config", ...patch })
      return jsonResponse({})
    }
    if (tail === "models" && method === "DELETE") {
      const modelId = url.searchParams.get("modelId") ?? ""
      b.models = b.models.filter((m) => m.id !== `${id}/${modelId}`)
      return jsonResponse({})
    }
    if (tail === "test" && method === "POST") {
      const modelId = String(body?.modelId ?? "")
      if (b.seed.onTestProviderModel) return jsonResponse(await b.seed.onTestProviderModel(id, modelId))
      return jsonResponse({ ok: true, text: "hi", finishReason: "stop", latencyMs: 12 })
    }
  }

  // Bundles
  if (method === "GET" && pathname === "/v2/bundles") return jsonResponse({ bundles: b.bundles })
  if (method === "POST" && pathname === "/v2/bundles:refresh") return jsonResponse({ bundles: b.bundles, errors: [] })
  if (method === "POST" && pathname === "/v2/bundles:install") {
    const path = String(body?.path ?? "")
    const id = path.split("/").at(-1)?.replace(/\.hyabundle$/, "") || "user/bundle"
    b.bundles.push({ id: `e2e/${id}`, version: "1.0.0", scope: body?.project ? "project" : "user", state: "active", enabled: true, removable: true })
    return jsonResponse({ refresh: { bundles: b.bundles, errors: [] } })
  }
  if (method === "POST" && pathname === "/v2/bundles:uninstall") {
    const id = String(body?.bundleId ?? "")
    b.bundles = b.bundles.filter((b) => b.id !== id)
    return jsonResponse({})
  }
  if (method === "POST" && pathname === "/v2/bundles:set-enabled") {
    const id = String(body?.bundleId ?? "")
    const enabled = body?.enabled === true
    for (const row of b.bundles) if (row.id === id) { row.enabled = enabled; row.state = enabled ? "active" : "disabled" }
    return jsonResponse({})
  }

  // MCP
  if (method === "GET" && pathname === "/v2/mcp") return jsonResponse({ servers: b.mcpServers })
  const mcpMatch = /^\/v2\/mcp\/([^/]+)\/(connect|disconnect|auth|auth\/complete)$/.exec(pathname)
  if (mcpMatch) {
    const name = decodeURIComponent(mcpMatch[1]!)
    const row = b.mcpServers.find((s) => s.name === name) ?? { name }
    if (mcpMatch[2] === "connect") { row.state = "MCP_SERVER_STATE_CONNECTED"; return jsonResponse(row) }
    if (mcpMatch[2] === "disconnect") { row.state = "MCP_SERVER_STATE_DISCONNECTED"; return jsonResponse(row) }
    return jsonResponse(row)
  }

  // Saved rules
  if (method === "GET" && pathname === "/v2/permissions/grants") return jsonResponse({ grants: [] })
  if (method === "GET" && pathname === "/v2/permissions/rules") return jsonResponse({ rules: b.savedRules })
  const ruleMatch = /^\/v2\/permissions\/rules\/([^/]+)$/.exec(pathname)
  if (method === "DELETE" && ruleMatch) {
    const id = decodeURIComponent(ruleMatch[1]!)
    b.savedRules = b.savedRules.filter((r) => r.id !== id)
    return jsonResponse({})
  }

  // Agent models & efforts
  if (method === "GET" && pathname === "/v2/agent-models") return jsonResponse({ agents: b.agentModels })
  const agentConfigMatch = /^\/v2\/agent-models\/([^/]+)\/configuration$/.exec(pathname)
  if (method === "PUT" && agentConfigMatch) {
    const agentId = decodeURIComponent(agentConfigMatch[1]!)
    const row = b.agentModels.find((a) => a.agentId === agentId)
    if (!row) return errorResponse(404, "not_found", `agent ${agentId} not found`)
    const model = body?.model as { providerId?: string; modelId?: string } | undefined
    row.configuration = model
    row.configured = Boolean(model)
    row.effective = model ?? { providerId: "fake", modelId: "model" }
    row.source = model ? "AGENT_MODEL_SOURCE_CONFIGURED" : "AGENT_MODEL_SOURCE_DEFAULT"
    return jsonResponse(row)
  }
  const agentModelMatch = /^\/v2\/agent-models\/([^/]+)$/.exec(pathname)
  if (method === "PUT" && agentModelMatch) {
    const agentId = decodeURIComponent(agentModelMatch[1]!)
    const row = b.agentModels.find((a) => a.agentId === agentId)
    if (!row) return errorResponse(404, "not_found", `agent ${agentId} not found`)
    const pref = body?.preference as { providerId?: string; modelId?: string } | undefined
    row.preference = pref
    row.preferenceAvailable = Boolean(pref)
    row.effective = pref ?? { providerId: "fake", modelId: "model" }
    row.source = pref ? "AGENT_MODEL_SOURCE_REMEMBERED" : "AGENT_MODEL_SOURCE_DEFAULT"
    return jsonResponse(row)
  }
  if (method === "GET" && pathname === "/v2/model-effort-preferences") return jsonResponse({ preferences: b.modelEffortPrefs })
  const modelEffortMatch = /^\/v2\/model-effort-preferences\/([^/]+)\/([^/]+)$/.exec(pathname)
  if (method === "PUT" && modelEffortMatch) {
    const providerId = decodeURIComponent(modelEffortMatch[1]!)
    const modelId = decodeURIComponent(modelEffortMatch[2]!)
    const effort = String(body?.effort ?? "")
    const existing = b.modelEffortPrefs.find((p) => p.providerId === providerId && p.modelId === modelId)
    if (existing) existing.effort = effort || undefined
    else if (effort) b.modelEffortPrefs.push({ providerId, modelId, effort })
    for (const s of b.sessions) {
      if (s.model?.providerId === providerId && s.model?.modelId === modelId && !s.model?.variant) {
        s.effectiveEffort = effort || "default"
        s.effortSource = effort ? "EFFORT_SOURCE_MODEL_PREFERENCE" : "EFFORT_SOURCE_DEFAULT"
      }
    }
    return jsonResponse({ providerId, modelId, ...(effort ? { effort } : {}) })
  }
  const agentEffortMatch = /^\/v2\/agent-efforts\/([^/]+)$/.exec(pathname)
  if (method === "PUT" && agentEffortMatch) {
    const agentId = decodeURIComponent(agentEffortMatch[1]!)
    const effort = String(body?.effort ?? "")
    const row = b.agentModels.find((a) => a.agentId === agentId)
    if (row) {
      row.effort = effort || undefined
      row.effortSource = effort ? "AGENT_EFFORT_SOURCE_PREFERENCE" : "AGENT_EFFORT_SOURCE_NONE"
    }
    for (const s of b.sessions) {
      if (s.agent === agentId) {
        s.effectiveEffort = effort || "default"
        s.effortSource = effort ? "EFFORT_SOURCE_AGENT" : "EFFORT_SOURCE_DEFAULT"
      }
    }
    return jsonResponse({ agentId, ...(effort ? { effort } : {}) })
  }

  // Files
  if (method === "GET" && pathname === "/v2/bundles/hya%2Fworkspace-files/api/fs/find") {
    const pattern = url.searchParams.get("pattern") ?? "*"
    const limit = Number(url.searchParams.get("limit") ?? "50")
    const paths = [...b.files.keys()].filter((p) => globMatch(p, pattern)).slice(0, limit)
    return jsonResponse({ paths })
  }
  if (method === "GET" && pathname === "/v2/bundles/hya%2Fworkspace-files/api/fs/read") {
    const path = url.searchParams.get("path") ?? ""
    const bytes = b.files.get(path)
    if (!bytes) return errorResponse(404, "not_found", `file not found: ${path}`)
    const mime = path.endsWith(".png") ? "image/png" : path.endsWith(".bmp") ? "image/bmp" : "text/plain"
    return jsonResponse({ content: Buffer.from(bytes).toString("base64"), text: mime === "text/plain", mime })
  }

  return undefined
}
