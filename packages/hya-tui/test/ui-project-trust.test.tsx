import { expect, test } from "bun:test"
import { builtinModes } from "../src/state/modes"
import { renderApp } from "./support/appHarness"

const trustRoute = "/v2/projects/trust"
const project = { id: "prj_other", name: "Other", roots: ["/other"] }
const undecided = { canonicalPath: "/canonical/work", detectedArtifacts: [".hya/config.toml", ".agents/skills"] }

for (const [choice, key] of [["all", "ARROW_DOWN"], ["limited", undefined], ["decline", "ARROW_UP"], ["escape", "ESCAPE"]] as const) {
  test(`startup Project Trust · ${choice}`, async () => {
    let decision: unknown
    const app = await renderApp({
      skipStart: true,
      seed: { onRequest: (method, path, body) => {
        if (method === "PUT" && path === trustRoute) decision = (body as { trust: string }).trust
        if (method === "GET" && path.startsWith(trustRoute)) return Response.json({ ...undecided, trust: decision })
      } },
    })
    try {
      const start = app.controller.start()
      await app.waitForText("Project Trust")
      await app.waitForText("/canonical/work")
      await app.waitForText(".agents/skills")
      expect(app.backend.calls.map((call) => call.path)).not.toContain("/v2/projects/ensure")
      expect(app.backend.calls.filter((call) => call.path.startsWith("/v2/bootstrap")).map((call) => call.path)).toEqual(["/v2/bootstrap"])
      if (key) await app.press(key)
      if (key !== "ESCAPE") await app.press("RETURN")
      await start
      const writes = app.backend.calls.filter((call) => call.method === "PUT" && call.path === trustRoute)
      if (choice === "all" || choice === "limited") {
        expect(writes.map((call) => call.body)).toEqual([{ path: "/canonical/work", trust: choice }])
        const ensure = app.backend.calls.findIndex((call) => call.path === "/v2/projects/ensure")
        expect(ensure).toBeGreaterThan(app.backend.calls.indexOf(writes[0]!))
        expect(app.store.state.selected).toBeDefined()
      } else {
        expect(writes).toEqual([])
        expect(app.quitCalls).toEqual(["background"])
        expect(app.backend.calls.map((call) => call.path)).not.toContain("/v2/projects/ensure")
        expect(app.store.state.selected).toBeUndefined()
      }
    } finally {
      await app.dispose()
    }
  })
}

test("persisted none exits startup with instructions before opening a Project", async () => {
  const app = await renderApp({
    seed: { onRequest: (_method, path) => path.startsWith(trustRoute) ? Response.json({ ...undecided, trust: "none" }) : undefined },
  })
  try {
    expect(app.quitCalls).toEqual(["background"])
    expect(app.store.state.picker).toBeUndefined()
    expect(app.store.state.status).toContain('permissions.toml · run hya trust "/canonical/work" limited|all')
    expect(app.backend.calls.map((call) => call.path)).not.toContain("/v2/projects/ensure")
    expect(app.store.state.selected).toBeUndefined()
  } finally {
    await app.dispose()
  }
})

test("declining a Project switch preserves the open Project and session", async () => {
  const app = await renderApp({
    seed: {
      projects: [project],
      onRequest: (method, path) => method === "GET" && path === `${trustRoute}?path=%2Fother`
        ? Response.json({ canonicalPath: "/other" }) : undefined,
    },
  })
  try {
    const initial = app.store.state.selected?.id
    const initialProject = app.store.state.activeProjectId
    const switching = app.controller.switchProject(project.id)
    await app.waitForText("Project Trust")
    await app.press("ESCAPE")
    await switching
    expect(app.store.state.activeProjectId).toBe(initialProject)
    expect(app.store.state.selected?.id).toBe(initial)
    expect(app.quitCalls).toEqual([])
    expect(app.backend.calls.some((call) => call.method === "PUT" && call.path === trustRoute)).toBe(false)
  } finally {
    await app.dispose()
  }
})

test("/trust shows project trust and persists all, limited, and an explicit block", async () => {
  const app = await renderApp({
    seed: { onRequest: (method, path) => method === "GET" && path.startsWith(trustRoute)
      ? Response.json({ ...undecided, trust: "all" }) : undefined },
  })
  try {
    await app.controller.submit("/trust", "command")
    expect(app.store.state.status).toContain("all · /canonical/work · detected artifacts: .hya/config.toml")
    for (const level of ["all", "limited", "none"]) {
      const before = app.backend.calls.length
      await app.controller.submit(`/trust ${level}`, "command")
      const calls = app.backend.calls.slice(before)
      expect(calls).toContainEqual({ method: "PUT", path: trustRoute, body: { path: "/workspace", trust: level } })
      expect(app.store.state.status).toContain(level)
      if (level !== "none") expect(calls.some((call) => call.path.startsWith("/v2/permission-modes"))).toBe(true)
    }
    expect(app.quitCalls).toEqual(["background"])
  } finally {
    await app.dispose()
  }
})

test("Shift+Tab cycles mainstream modes, confirms bypass, then reaches bundle modes", async () => {
  const app = await renderApp({
    seed: { permissionModes: [...builtinModes, { id: "test/tools/review", title: "Review" }] },
  })
  try {
    for (const mode of ["accept_edits", "plan", "dont_ask"]) {
      await app.press("TAB", { shift: true })
      await app.waitFor(() => app.store.state.selected?.permissionMode === mode, mode)
    }
    await app.press("TAB", { shift: true })
    await app.waitForText("Enable bypass?")
    expect(app.store.state.selected?.permissionMode).toBe("dont_ask")
    await app.press("RETURN")
    await app.waitForText("⚠ bypass")
    await app.press("TAB", { shift: true })
    await app.waitFor(() => app.store.state.selected?.permissionMode === "test/tools/review", "bundle mode")
    await app.press("TAB", { shift: true })
    await app.waitFor(() => app.store.state.selected?.permissionMode === "default", "default mode")
  } finally {
    await app.dispose()
  }
})

test("a persisted block on a secondary root refuses the whole Project switch", async () => {
  const app = await renderApp({
    seed: {
      projects: [{ ...project, roots: ["/other", "/blocked"] }],
      onRequest: (method, path) => method === "GET" && path === `${trustRoute}?path=%2Fblocked`
        ? Response.json({ canonicalPath: "/blocked", trust: "none" }) : undefined,
    },
  })
  try {
    const selected = app.store.state.selected?.id
    await app.controller.switchProject(project.id)
    expect(app.store.state.selected?.id).toBe(selected)
    expect(app.store.state.picker).toBeUndefined()
    expect(app.store.state.status).toContain("Project blocked by permissions.toml")
    expect(app.quitCalls).toEqual([])
  } finally {
    await app.dispose()
  }
})

test("startup fails closed when the backend has no trust route", async () => {
  const app = await renderApp({
    seed: { onRequest: (_method, path) => path.startsWith(trustRoute) ? new Response(null, { status: 404 }) : undefined },
  })
  try {
    expect(app.quitCalls).toEqual(["background"])
    expect(app.store.state.picker).toBeUndefined()
    expect(app.store.state.status).toContain("Could not check or save Project trust")
    expect(app.backend.calls.map((call) => call.path)).not.toContain("/v2/projects/ensure")
  } finally {
    await app.dispose()
  }
})

test("an incompatible backend fails global bootstrap before Project trust", async () => {
  const app = await renderApp({ seed: { version: "0.0.0" } })
  try {
    expect(app.store.state.status).toContain("incompatible with frontend")
    const paths = app.backend.calls.map((call) => call.path)
    expect(paths.filter((path) => path.startsWith("/v2/bootstrap"))).toEqual(["/v2/bootstrap"])
    expect(paths.some((path) => path.startsWith(trustRoute))).toBe(false)
    expect(paths).not.toContain("/v2/projects/ensure")
  } finally {
    await app.dispose()
  }
})

test("dismissing the first remote Project keeps the TUI open and saves no trust", async () => {
  const app = await renderApp({
    remote: true,
    seed: {
      projects: [project],
      onRequest: (method, path) => method === "GET" && path.startsWith(trustRoute)
        ? Response.json({ canonicalPath: "/other" }) : undefined,
    },
  })
  try {
    const switching = app.controller.switchProject(project.id)
    await app.waitForText("Project Trust")
    await app.press("ESCAPE")
    expect(await switching).toBe(false)
    expect(app.store.state.activeProjectId).toBeUndefined()
    expect(app.quitCalls).toEqual([])
    expect(app.backend.calls.some((call) => call.method === "PUT" && call.path === trustRoute)).toBe(false)
  } finally {
    await app.dispose()
  }
})

for (const blocked of [true, false]) {
  test(`resuming an archived session leaves it archived when trust is ${blocked ? "blocked" : "declined"}`, async () => {
    const app = await renderApp({
      remote: true,
      seed: {
        projects: [project],
        sessions: [{ id: "archived", agent: "hya-main", workdir: "/other", projectId: project.id, archived: true }],
        onRequest: (method, path) => method === "GET" && path.startsWith(trustRoute)
          ? Response.json({ canonicalPath: "/other", ...(blocked ? { trust: "none" } : {}) }) : undefined,
      },
    })
    try {
      const resume = app.controller.resume("archived")
      if (!blocked) {
        await app.waitForText("Project Trust")
        await app.press("ESCAPE")
      }
      await resume
      expect(app.backend.calls.some((call) => call.method === "PATCH" && call.path === "/v2/sessions/archived")).toBe(false)
      expect(app.store.state.selected).toBeUndefined()
      expect(app.quitCalls).toEqual([])
    } finally {
      await app.dispose()
    }
  })
}

test("cancelling a second Project root saves neither trust decision", async () => {
  const app = await renderApp({
    seed: {
      projects: [{ ...project, roots: ["/other", "/second"] }],
      onRequest: (method, path) => method === "GET" && path.startsWith(trustRoute) && !path.endsWith("%2Fworkspace")
        ? Response.json({ canonicalPath: new URLSearchParams(path.split("?")[1]).get("path") }) : undefined,
    },
  })
  try {
    const switching = app.controller.switchProject(project.id)
    await app.waitForText("/other")
    await app.press("RETURN")
    await app.waitForText("/second")
    await app.press("ESCAPE")
    expect(await switching).toBe(false)
    expect(app.backend.calls.some((call) => call.method === "PUT" && call.path === trustRoute)).toBe(false)
  } finally {
    await app.dispose()
  }
})

test("a replacement backend rechecks trust before restoring the directory scope", async () => {
  let replaced = false
  const app = await renderApp({
    reconnect: async () => {
      replaced = true
      return { url: "http://127.0.0.1:9998", pid: 2, started: false }
    },
    seed: {
      onRequest: (method, path) => replaced && method === "GET" && path.startsWith(trustRoute)
        ? Response.json({ canonicalPath: "/workspace", trust: "none" }) : undefined,
    },
  })
  try {
    const before = app.backend.calls.length
    await app.controller.submit("/reconnect", "command")
    const paths = app.backend.calls.slice(before).map((call) => call.path)
    expect(paths[0]).toBe("/v2/bootstrap")
    expect(paths.some((path) => path.startsWith(trustRoute))).toBe(true)
    expect(paths.some((path) => path.includes("directory="))).toBe(false)
    expect(app.client.directory).toBe("")
    expect(app.store.state.status).toContain("Project blocked by permissions.toml")
    expect(app.quitCalls).toEqual([])
  } finally {
    await app.dispose()
  }
})

test("Enter during reconnect preserves the draft until the Project is restored", async () => {
  const bootstrapStarted = Promise.withResolvers<void>()
  const resumeBootstrap = Promise.withResolvers<void>()
  let replacing = false
  const app = await renderApp({
    reconnect: async () => {
      replacing = true
      return { url: "http://127.0.0.1:9998", pid: 2, started: true }
    },
    seed: {
      autoReply: "Successor reply",
      onRequest: async (method, path) => {
        if (replacing && method === "GET" && path === "/v2/bootstrap") {
          bootstrapStarted.resolve()
          await resumeBootstrap.promise
        }
        return undefined
      },
    },
  })
  const switching = app.controller.submit("/reconnect", "command")
  try {
    await bootstrapStarted.promise
    expect(app.client.directory).toBe("")
    await app.type("second prompt")
    await app.press("RETURN")
    expect(app.controller.ui.composerInput?.text).toBe("second prompt")
    expect(app.backend.calls.filter((call) => call.method === "POST" && call.path.endsWith("/turns"))).toEqual([])

    resumeBootstrap.resolve()
    await switching
    expect(app.controller.ui.composerInput?.text).toBe("second prompt")
    await app.press("RETURN")
    await app.waitForText("Successor reply")
    expect(app.controller.ui.composerInput?.text).toBe("")
    expect(app.backend.calls.filter((call) => call.method === "POST" && call.path.endsWith("/turns"))
      .map((call) => call.body)).toEqual([expect.objectContaining({ prompt: { text: "second prompt" } })])
  } finally {
    resumeBootstrap.resolve()
    await switching
    await app.dispose()
  }
})

test("Enter during reconnect from a stopped backend preserves the draft after the directory returns", async () => {
  const modelsRequested = Promise.withResolvers<void>()
  const resumeModels = Promise.withResolvers<void>()
  let replacing = false
  const app = await renderApp({
    tuiToml: 'version = 2\n[statusline]\nsegments = ["model", "connection"]\n',
    probe: async () => false,
    reconnect: async () => {
      replacing = true
      return { url: "http://127.0.0.1:9998", pid: 2, started: true }
    },
    seed: {
      autoReply: "Successor reply",
      onRequest: async (method, path) => {
        if (replacing && method === "GET" && path.startsWith("/v2/models?")) {
          modelsRequested.resolve()
          await resumeModels.promise
        }
        return undefined
      },
    },
  })
  let switching: Promise<void> | undefined
  try {
    await app.waitFor(() => app.store.state.connected, "session stream connected")
    app.backend.emitGlobal({ session: "", serverStopping: { reason: "stop" } })
    app.backend.closeAllStreams()
    await app.waitForText("backend stopped")

    switching = app.controller.submit("/reconnect", "command")
    await modelsRequested.promise
    expect(app.client.directory).toBe("/workspace")
    expect(app.store.state.backendStopped).toBe(true)
    await app.type("second prompt")
    await app.press("RETURN")
    expect(app.controller.ui.composerInput?.text).toBe("second prompt")
    expect(app.backend.calls.filter((call) => call.method === "POST" && call.path.endsWith("/turns"))).toEqual([])

    resumeModels.resolve()
    await switching
    expect(app.controller.ui.composerInput?.text).toBe("second prompt")
    await app.press("RETURN")
    await app.waitForText("Successor reply")
    expect(app.controller.ui.composerInput?.text).toBe("")
    expect(app.backend.calls.filter((call) => call.method === "POST" && call.path.endsWith("/turns"))
      .map((call) => call.body)).toEqual([expect.objectContaining({ prompt: { text: "second prompt" } })])
  } finally {
    resumeModels.resolve()
    await switching
    await app.dispose()
  }
})
