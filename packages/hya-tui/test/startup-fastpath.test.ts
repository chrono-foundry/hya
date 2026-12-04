import { afterEach, describe, expect, test } from "bun:test"
import { HyaClient } from "../src/client"
import { createController } from "../src/app/controller"
import { createAppStore } from "../src/state/store"

const servers: Array<ReturnType<typeof Bun.serve>> = []
afterEach(() => {
  for (const srv of servers.splice(0)) srv.stop(true)
})

function sseResponse(): Response {
  return new Response(new ReadableStream({
    start(controller) {
      controller.enqueue(new TextEncoder().encode(": ok\n\n"))
    },
  }), { headers: { "Content-Type": "text/event-stream" } })
}

describe("startup fast-path (POST /v2/tui-hydrate & tail-only message pagination)", () => {
  test("hydrates workspace in one RPC without redundant catalog/interactions/session fetches", async () => {
    const requests: string[] = []
    let trustedBody: Record<string, unknown> | undefined
    const server = Bun.serve({
      port: 0,
      async fetch(req) {
        const url = new URL(req.url)
        requests.push(`${req.method} ${url.pathname}${url.search}`)
        if (url.pathname === "/v2/tui-hydrate" && req.method === "POST") {
          trustedBody = await req.json() as Record<string, unknown>
          const directory = String(trustedBody.directory ?? "/work")
          return Response.json({
            location: { version: "0.57.2", directory, pid: 123, hostname: "localhost" },
            trusted: true,
            activeProject: { id: "proj-1", roots: [directory], name: "work" },
            trust: [{ canonicalPath: directory, trust: "all" }],
            bootstrap: {
              location: { version: "0.57.2", directory, pid: 123, hostname: "localhost" },
              agents: [{ name: "build" }],
              models: [{ id: "anthropic/claude-sonnet-4", displayName: "Claude Sonnet 4", auth: "AUTH_STATUS_CREDENTIALED" }],
              providers: [{ id: "anthropic", name: "Anthropic", auth: "AUTH_STATUS_CREDENTIALED" }],
              commands: [{ name: "help", description: "Show help", source: "command" }],
              skills: [],
              interactions: [],
              contextFiles: [],
            },
            projects: [{ id: "proj-1", roots: [directory], name: "work" }],
            protocols: [],
            permissionModes: [{ id: "ask", label: "Ask" }],
            commandDiagnostics: [],
            skillDiagnostics: [],
            sessions: [{ id: "sess-1", projectId: "proj-1", title: "Alpha", model: "anthropic/claude-sonnet-4" }],
            initialSession: { id: "sess-1", projectId: "proj-1", title: "Alpha", model: "anthropic/claude-sonnet-4" },
            initialSessionCreated: false,
            initialSessionResumed: true,
            initialMessages: [
              { id: "m-51", role: "ROLE_USER", parts: [{ id: "p-51", text: { text: "recent" } }] },
            ],
            hasOlderMessages: true,
            olderMessagesCursor: "cursor-50",
            initialTodos: { items: [{ id: "t-1", content: "Ship", status: "TODO_STATUS_PENDING" }] },
            tuiExtensions: [{ id: "hya/ext", preparedDigest: "a".repeat(64) }],
            bundles: [{ id: "hya/ext", state: "active", enabled: true }],
          })
        }
        if (url.pathname === "/v2/sessions/sess-1/messages") {
          const before = url.searchParams.get("before")
          expect(before).toBe("cursor-50")
          return Response.json({
            messages: [
              { id: "m-49", role: "ROLE_USER", parts: [{ id: "p-49", text: { text: "older-1" } }] },
              { id: "m-50", role: "ROLE_ASSISTANT", parts: [{ id: "p-50", text: { text: "older-2" } }] },
              // Duplicate id to verify prependMessages deduplication:
              { id: "m-51", role: "ROLE_USER", parts: [{ id: "p-51", text: { text: "recent" } }] },
            ],
            page: { hasMore: false, nextCursor: "" },
          })
        }
        if (url.pathname === "/v2/vcs") return Response.json({ branch: "main" })
        if (url.pathname === "/v2/mcp") return Response.json({ servers: [] })
        if (url.pathname.endsWith("/events/stream")) return sseResponse()
        return new Response("unexpected: " + url.pathname, { status: 404 })
      },
    })
    servers.push(server)

    const store = createAppStore()
    const client = new HyaClient(server.url.origin, "/work")
    const preloadedCalls: unknown[][] = []
    const controller = createController({
      client,
      store,
      directory: "/work",
      remote: false,
      quit: () => undefined,
      startup: { continue: false },
      connectionHint: "hint",
      loadPreloadedExtensions: (catalog) => { preloadedCalls.push(catalog) },
    })

    await controller.start()
    // Let global stream onOpen settle briefly to ensure skipInitialSync suppresses redundant GETs.
    await Bun.sleep(25)

    expect(trustedBody).toMatchObject({
      directory: "/work",
      remote: false,
      tailMessages: 50,
      ensureProject: true,
      createEphemeralIfNone: true,
      unarchiveInitial: true,
    })
    expect(store.state.ready).toBe(true)
    expect(store.state.activeProjectId).toBe("proj-1")
    expect(store.state.selected?.id).toBe("sess-1")
    expect(store.state.messages.map((m) => m.id)).toEqual(["m-51"])
    expect(store.state.hasOlderMessages).toBe(true)
    expect(store.state.olderMessagesCursor).toBe("cursor-50")
    expect(store.state.todos).toHaveLength(1)
    expect(store.state.bundles).toHaveLength(1)
    expect(preloadedCalls).toHaveLength(1)
    expect(preloadedCalls[0]).toHaveLength(1)

    // Verify zero redundant catalog / trust / bundle / interactions / session GETs fired.
    const paths = requests.map((r) => r.split("?")[0])
    expect(paths.filter((p) => p === "POST /v2/tui-hydrate")).toHaveLength(1)
    for (const forbidden of [
      "GET /v2/bootstrap",
      "GET /v2/projects/trust",
      "GET /v2/projects",
      "GET /v2/models",
      "GET /v2/providers",
      "GET /v2/sessions",
      "GET /v2/sessions/sess-1",
      "GET /v2/interactions",
      "GET /v2/bundles",
      "GET /v2/tui/extensions",
    ]) {
      expect(paths).not.toContain(forbidden)
    }

    // Reverse pagination on scroll-up prepends older messages and clears hasOlderMessages.
    await controller.loadOlderMessages()
    expect(store.state.messages.map((m) => m.id)).toEqual(["m-49", "m-50", "m-51"])
    expect(store.state.hasOlderMessages).toBe(false)
    expect(store.state.olderMessagesCursor).toBeUndefined()

    await controller.close("signal")
  })

  test("gates untrusted project from hydrate response, persists trust, and re-hydrates", async () => {
    let hydrateCalls = 0
    let savedTrust: { path?: string; trust?: string } | undefined
    const server = Bun.serve({
      port: 0,
      async fetch(req) {
        const url = new URL(req.url)
        if (url.pathname === "/v2/tui-hydrate" && req.method === "POST") {
          hydrateCalls++
          if (hydrateCalls === 1) {
            return Response.json({
              location: { version: "0.57.2", directory: "/untrusted" },
              trusted: false,
              trust: [{ canonicalPath: "/untrusted", detectedArtifacts: [".hya"] }],
            })
          }
          return Response.json({
            location: { version: "0.57.2", directory: "/untrusted" },
            trusted: true,
            activeProject: { id: "proj-u", roots: ["/untrusted"], name: "untrusted" },
            trust: [{ canonicalPath: "/untrusted", trust: "all" }],
            bootstrap: { location: { version: "0.57.2", directory: "/untrusted" }, agents: [], models: [], providers: [], commands: [], skills: [], interactions: [] },
            projects: [{ id: "proj-u", roots: ["/untrusted"], name: "untrusted" }],
            sessions: [],
            initialSession: { id: "sess-u", projectId: "proj-u", title: "New", ephemeral: true },
            initialSessionCreated: true,
            initialMessages: [],
            hasOlderMessages: false,
            tuiExtensions: [],
            bundles: [],
          })
        }
        if (url.pathname === "/v2/projects/trust" && req.method === "PUT") {
          savedTrust = await req.json() as { path?: string; trust?: string }
          return Response.json({ canonicalPath: "/untrusted", trust: savedTrust.trust })
        }
        if (url.pathname === "/v2/vcs") return Response.json({ branch: "main" })
        if (url.pathname === "/v2/mcp") return Response.json({ servers: [] })
        if (url.pathname.endsWith("/events/stream")) return sseResponse()
        return new Response("not found", { status: 404 })
      },
    })
    servers.push(server)

    const store = createAppStore()
    const client = new HyaClient(server.url.origin, "/untrusted")
    const controller = createController({
      client,
      store,
      directory: "/untrusted",
      remote: false,
      quit: () => undefined,
      startup: { continue: false },
      connectionHint: "hint",
    })

    const starting = controller.start()
    // Wait for the Project Trust picker to open, then accept "all".
    for (let i = 0; i < 40 && !store.state.picker; i++) await Bun.sleep(5)
    expect(store.state.picker?.title).toBe("Project Trust")
    store.state.picker!.onSelect({ id: "all", label: "Trust All" })
    store.setPicker(undefined)
    await starting

    expect(hydrateCalls).toBe(2)
    expect(savedTrust).toEqual({ path: "/untrusted", trust: "all" })
    expect(store.state.activeProjectId).toBe("proj-u")
    expect(store.state.selected?.id).toBe("sess-u")
    await controller.close("signal")
  })

  test("falls back cleanly to legacy endpoints when POST /v2/tui-hydrate returns 404", async () => {
    const counts = new Map<string, number>()
    const bump = (key: string) => counts.set(key, (counts.get(key) ?? 0) + 1)
    const server = Bun.serve({
      port: 0,
      async fetch(req) {
        const url = new URL(req.url)
        bump(`${req.method} ${url.pathname}`)
        if (url.pathname === "/v2/tui-hydrate") return new Response("not found", { status: 404 })
        if (url.pathname === "/v2/bootstrap") {
          return Response.json({
            location: { version: "0.57.2", directory: "/legacy" },
            agents: [{ name: "build" }],
            models: [],
            providers: [],
            commands: [],
            skills: [],
            interactions: [],
          })
        }
        if (url.pathname === "/v2/projects/resolve") return Response.json({ project: { id: "proj-l", roots: ["/legacy"], name: "legacy" } })
        if (url.pathname === "/v2/projects/trust") return Response.json({ canonicalPath: "/legacy", trust: "all" })
        if (url.pathname === "/v2/projects/ensure") return Response.json({ project: { id: "proj-l", roots: ["/legacy"], name: "legacy" } })
        if (url.pathname === "/v2/projects") return Response.json({ projects: [{ id: "proj-l", roots: ["/legacy"], name: "legacy" }] })
        if (url.pathname === "/v2/sessions") return Response.json({ sessions: [{ id: "sess-l", projectId: "proj-l", title: "Prior" }] })
        if (url.pathname === "/v2/sessions/sess-l") return Response.json({ id: "sess-l", projectId: "proj-l", title: "Prior" })
        if (url.pathname === "/v2/sessions/sess-l/messages") return Response.json({ messages: [], page: {} })
        if (url.pathname === "/v2/sessions/sess-l/todo") return Response.json({ items: [] })
        if (url.pathname === "/v2/interactions") return Response.json({ interactions: [] })
        if (url.pathname === "/v2/models") return Response.json({ models: [] })
        if (url.pathname === "/v2/agents") return Response.json({ agents: [{ name: "build" }] })
        if (url.pathname === "/v2/providers") return Response.json({ providers: [], protocols: [] })
        if (url.pathname === "/v2/commands") return Response.json({ commands: [], diagnostics: [] })
        if (url.pathname === "/v2/skills") return Response.json({ skills: [], diagnostics: [] })
        if (url.pathname === "/v2/permission-modes") return Response.json({ modes: [] })
        if (url.pathname === "/v2/bundles") return Response.json({ bundles: [] })
        if (url.pathname === "/v2/vcs") return Response.json({ branch: "main" })
        if (url.pathname === "/v2/mcp") return Response.json({ servers: [] })
        if (url.pathname.endsWith("/events/stream")) return sseResponse()
        return new Response("not found", { status: 404 })
      },
    })
    servers.push(server)

    const store = createAppStore()
    const client = new HyaClient(server.url.origin, "/legacy")
    const controller = createController({
      client,
      store,
      directory: "/legacy",
      remote: false,
      quit: () => undefined,
      startup: { continue: false },
      connectionHint: "hint",
    })

    await controller.start()
    expect(store.state.ready).toBe(true)
    expect(store.state.selected?.id).toBe("sess-l")
    // Duplicate catalog refresh on startup resume was eliminated: listModels / listProviders / listProjects only ran once.
    expect(counts.get("GET /v2/models")).toBe(1)
    expect(counts.get("GET /v2/providers")).toBe(1)
    expect(counts.get("GET /v2/projects/trust")).toBe(1)
    await controller.close("signal")
  })
})
