import { afterAll, afterEach, describe, expect, spyOn, test } from "bun:test"
import { extensionManager } from "../src/extensions/manager"
import { chatPaneLayout } from "../src/state/panes"
import { promptArmMs, statusLineShown, turnActive } from "../src/state/store"
import { loadBasicComponents, renderApp, resetBasicComponents, type RenderedApp } from "./support/appHarness"

let app: RenderedApp | undefined
afterEach(async () => { await app?.dispose(); app = undefined })
afterAll(async () => { await resetBasicComponents() })

async function runCmd(rendered: RenderedApp, text: string) {
  rendered.controller.ui.command?.open(text)
  await rendered.render()
  await rendered.press("RETURN")
  await rendered.waitForGone("Commands")
}

describe("UI Sessions, Prompts, Permissions, Trust, Revert, and Extensions", () => {
  test("creates new & temporary sessions, renames, and switches via /open", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", title: "Original", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await runCmd(app, "/rename Renamed Title")
    await app.waitFor(() => app!.store.state.selected?.title === "Renamed Title", "renamed")
    await runCmd(app, "/new --temp")
    await app.waitFor(() => app!.store.state.selected?.kind === "SESSION_KIND_TEMPORARY", "temp session")
    await runCmd(app, "/open s1")
    await app.waitFor(() => app!.store.state.selected?.id === "s1", "open s1")
  })

  test("a reopened turn stays busy through tool calls until the session becomes idle", async () => {
    app = await renderApp({ seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", busy: true }] } })
    expect(turnActive(app.store.state)).toBe(true)

    app.backend.emitSession("s1", { messageStarted: { message: "a1", role: "ROLE_ASSISTANT" } })
    app.backend.emitSession("s1", { messageFinished: { message: "a1", finish: "FINISH_REASON_TOOL_CALLS" } })
    await app.waitFor(() => app!.store.state.mergedTranscript.some((m) => m.id === "a1" && m.finish === "FINISH_REASON_TOOL_CALLS"), "tool-call message finished")
    expect(turnActive(app.store.state)).toBe(true)
    await app.waitForText("Esc to interrupt")

    app.backend.emitSession("s1", { messageStarted: { message: "a2", role: "ROLE_ASSISTANT" } })
    app.backend.emitSession("s1", { messageFinished: { message: "a2", finish: "FINISH_REASON_STOP" } })
    await app.waitFor(() => app!.store.state.mergedTranscript.some((m) => m.id === "a2" && m.finish === "FINISH_REASON_STOP"), "final assistant message finished")
    expect(turnActive(app.store.state)).toBe(true)

    app.backend.emitGlobal({ session: "s1", sessionUpdated: { busy: false } })
    await app.waitForGone("Esc to interrupt")
    expect(turnActive(app.store.state)).toBe(false)
  })

  test("renders permission prompt and approves via keyboard shortcut", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        interactions: [{
          id: "perm-1",
          session: "s1",
          type: "INTERACTION_TYPE_PERMISSION",
          title: "Run bash command?",
          detail: "git status",
        }],
      },
    })
    await app.waitForText("Run bash command?")
    await Bun.sleep(promptArmMs)
    await app.press("1")
    await app.waitForGone("Run bash command?")
  })

  test("a digit typed as a permission prompt appears goes to the composer, not to the prompt", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        interactions: [{ id: "perm-1", session: "s1", type: "INTERACTION_TYPE_PERMISSION", title: "Run bash command?", detail: "git status" }],
      },
    })
    await app.waitForText("Run bash command?")
    await app.press("1")
    await app.waitFor(() => app!.controller.ui.composerInput?.text === "1", "digit in the composer draft")
    await Bun.sleep(promptArmMs)
    await app.press("1")
    expect(app.store.state.interactions.map((i) => i.id)).toEqual(["perm-1"])
  })

  test("transcript updates while a prompt is on screen do not restart its arming delay", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        interactions: [{ id: "perm-1", session: "s1", type: "INTERACTION_TYPE_PERMISSION", title: "Run bash command?", detail: "git status" }],
      },
    })
    await app.waitForText("Run bash command?")
    await Bun.sleep(promptArmMs)
    app.store.setMessages("s1", [{ id: "m1", role: "ROLE_USER", parts: [{ id: "p1", text: { text: "streamed meanwhile" } }] }])
    await app.waitForText("streamed meanwhile")
    await app.press("1")
    await app.waitForGone("Run bash command?")
  })

  test("renders question prompt and submits chosen option", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        interactions: [{
          id: "q-1",
          session: "s1",
          type: "INTERACTION_TYPE_QUESTION",
          title: "Which target?",
          options: ["Staging", "Production"],
        }],
      },
    })
    await app.waitForText("Which target?")
    await Bun.sleep(promptArmMs)
    await app.press("1")
    await app.waitForGone("Which target?")
  })

  test.each(["switching sessions", "opening a full-screen overlay"] as const)("a question re-arms after %s", async (hide) => {
    let now = Date.now()
    const clock = spyOn(Date, "now").mockImplementation(() => now)
    try {
      app = await renderApp({
        startup: { continue: false, session: "a" },
        seed: {
          sessions: [
            { id: "a", agent: "hya-main", workdir: "/workspace", projectId: "prj_work" },
            { id: "b", agent: "hya-main", workdir: "/workspace", projectId: "prj_work" },
          ],
          interactions: [{ id: "q1", session: "a", type: "INTERACTION_TYPE_QUESTION", title: "Which color?", options: ["Blue", "Green"] }],
        },
      })
      const answers = () => app!.backend.calls.filter((c) => c.method === "POST" && c.path === "/v2/interactions/q1/respond")
      expect(app.frame()).toContain("1  Blue")
      now += promptArmMs + 1

      if (hide === "switching sessions") expect(await app.controller.openSession("b")).toBe(true)
      else await app.controller.submit("/diff", "command")
      await app.render()
      expect(app.frame()).not.toContain("1  Blue")
      if (hide === "switching sessions") expect(await app.controller.openSession("a")).toBe(true)
      else app.controller.closeView()
      await app.render()
      expect(app.frame()).toContain("1  Blue")
      await app.press("1")
      expect(app.store.state.interactions.map((i) => i.id)).toEqual(["q1"])
      expect(answers()).toEqual([])
      expect(app.controller.ui.composerInput?.text).toBe("1")
      await app.press("BACKSPACE")

      now += promptArmMs + 1
      app.store.setInteractions([
        ...app.store.state.interactions,
        { id: "q2", session: "b", type: "INTERACTION_TYPE_QUESTION", title: "Another session's question", options: ["Yes", "No"] },
      ])
      await app.render()
      expect(app.frame()).toContain("Another session's question")
      await app.press("1")
      expect(answers().map((c) => c.body)).toEqual([{ question: { answer: "Blue" } }])
      expect(app.frame()).not.toContain("1  Blue")
    } finally {
      clock.mockRestore()
    }
  })

  test.each([
    ["/diff", "Diff", true],
    ["/help", "Help · keys and commands", true],
    ["/permissions bypass", "Enable bypass?", false],
    ["/connect-remote", "Relay link", false],
    ["command palette", "Commands", false],
    ["file suggestions", "Files", false],
    ["/layout tree", "Layout tree", false],
  ] as const)("Enter preserves the composer draft after closing %s", async (surface, title, occludesCard) => {
    app = await renderApp({
      width: 80,
      height: 24,
      preset: "workspace",
      seed: {
        files: { "report.txt": "" },
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work" }],
      },
    })
    const draft = surface === "file suggestions" ? "show logs @report" : "show logs"
    await app.type(draft)
    const composerPane = app.store.state.paneLayout.active
    if (surface === "command palette") {
      await app.press("x", { ctrl: true })
      await app.press("/")
    } else if (surface !== "file suggestions") {
      await runCmd(app, surface)
    }
    await app.waitForText(title)
    if (surface === "/help") expect(app.store.state.picker).toBeDefined()
    expect(app.controller.ui.composerInput?.text).toBe(draft)
    let now = Date.now()
    const clock = spyOn(Date, "now").mockImplementation(() => now)
    try {
      app.store.setInteractions([{ id: "q1", session: "s1", type: "INTERACTION_TYPE_QUESTION", title: "Which color?", options: ["Blue"] }])
      await app.render()
      if (occludesCard) expect(app.frame()).not.toContain("Which color?")
      now += promptArmMs + 1

      if (surface === "/layout tree") {
        await app.controller.submit(`/layout focus ${composerPane}`, "command")
        expect(app.store.state.paneLayout.active).toBe(composerPane)
        await app.render()
      } else {
        await app.press("ESCAPE")
        expect(app.frame()).not.toContain(title)
      }
      expect(app.frame()).toContain("Which color?")
      const answers = () => app!.backend.calls.filter((c) => c.method === "POST" && c.path === "/v2/interactions/q1/respond")
      const turns = () => app!.backend.calls.filter((c) => c.method === "POST" && c.path.endsWith("/turns"))
      await app.press("RETURN")
      expect(answers()).toEqual([])
      expect(turns()).toEqual([])
      expect(app.controller.ui.composerInput?.text).toBe(draft)
      expect(app.store.state.interactions.map((i) => i.id)).toEqual(["q1"])

      now += promptArmMs
      await app.press("RETURN")
      expect(answers().map((c) => c.body)).toEqual([{ question: { answer: draft } }])
      expect(turns()).toEqual([])
      expect(app.store.state.interactions).toEqual([])
    } finally {
      clock.mockRestore()
    }
  })

  test.each([
    ["terminal refocus", 24],
    ["resize from 80×11 to 80×24", 11],
    ["resize from 80×12 to 80×24", 12],
  ] as const)("a question re-arms after %s", async (_reveal, height) => {
    const resize = height < 24
    app = await renderApp({
      width: 80,
      height,
      preset: "workspace",
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work" }] },
    })
    const draft = resize ? Array.from({ length: 8 }, (_, i) => `draft line ${i + 1}`).join("\n") : "show logs"
    if (resize) await app.paste(draft)
    else {
      await app.type(draft)
      expect(app.store.state.focused).toBe(true)
      app.terminal.setFocused(false)
      expect(app.store.state.focused).toBe(false)
    }
    expect(app.controller.ui.composerInput?.text).toBe(draft)

    let now = Date.now()
    const clock = spyOn(Date, "now").mockImplementation(() => now)
    try {
      const answers = () => app!.backend.calls.filter((c) => c.method === "POST" && c.path === "/v2/interactions/q1/respond")
      const turns = () => app!.backend.calls.filter((c) => c.method === "POST" && c.path.endsWith("/turns"))
      app.store.setInteractions([{ id: "q1", session: "s1", type: "INTERACTION_TYPE_QUESTION", title: "Which color?", options: ["Blue", "Green"] }])
      await app.render()
      if (height === 11) expect(app.frame()).not.toMatch(/Question|Which color\?|Blue|Green|q1/)
      now += 650
      if (height === 12) {
        await app.press("RETURN")
        expect(answers()).toEqual([])
        expect(turns()).toEqual([])
        expect(app.controller.ui.composerInput?.text).toBe(draft)
        const frame = app.frame()
        expect(frame).not.toMatch(/Question|Which color\?|Blue|Green/)
        expect(frame).not.toContain("Enter sends the input as the answer")
        expect(frame).toContain("Resize taller to view and answer · q1")
      }

      if (resize) await app.resize(80, 24)
      else {
        app.terminal.setFocused(true)
        expect(app.store.state.focused).toBe(true)
        await app.render()
      }
      expect(app.frame()).toContain("Which color?")
      expect(app.frame()).toContain("Enter sends the input as the answer · q1")
      await app.press("RETURN")
      expect(answers()).toEqual([])
      expect(turns()).toEqual([])
      expect(app.controller.ui.composerInput?.text).toBe(draft)
      expect(app.store.state.interactions.map((i) => i.id)).toEqual(["q1"])

      now += promptArmMs
      await app.press("RETURN")
      expect(answers().map((c) => c.body)).toEqual([{ question: { answer: draft } }])
      expect(turns()).toEqual([])
      expect(app.store.state.interactions).toEqual([])
    } finally {
      clock.mockRestore()
    }
  })

  test("renders grouped permission prompt and handles group approval", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        interactions: [{
          id: "grp-1",
          session: "s1",
          type: "INTERACTION_TYPE_PERMISSION_GROUP",
          title: "Approve 2 file edits?",
          group: {
            groupKey: "edit:workspace",
            effectClass: "workspace_write",
            memberCount: 2,
            sampleMembers: [
              { id: "m1", action: "edit", resource: "a.ts" },
              { id: "m2", action: "edit", resource: "b.ts" },
            ],
            availableScopes: ["APPROVAL_SCOPE_CALL", "APPROVAL_SCOPE_SESSION"],
          },
        }],
      },
    })
    await app.waitForText("edit · 2 calls")
    await Bun.sleep(promptArmMs)
    await app.press("3")
    await app.waitForGone("edit · 2 calls")
  })

  test("permission mode cycling prompts confirmation before enabling bypass", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", permissionMode: "default", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await runCmd(app, "/permissions bypass")
    await app.waitForText("Enable bypass?")
    await app.press("RETURN")
    await app.waitForGone("Enable bypass?")
    await app.waitFor(() => app!.store.state.selected?.permissionMode === "bypass", "bypass active")
  })

  test("/trust opens project trust selector for the active workspace", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await runCmd(app, "/trust")
    await app.waitFor(() => app!.store.state.status.toLowerCase().includes("trust"), "trust status")
  })

  test("/undo reverts the last message into composer, /redo restores, and /fork opens fork picker", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        messages: {
          s1: [
            { id: "m1", role: "ROLE_USER", parts: [{ id: "p1", text: { text: "revertable prompt" } }] },
            { id: "m2", role: "ROLE_ASSISTANT", finish: "FINISH_REASON_STOP", parts: [{ id: "p2", text: { text: "reply" } }] },
          ],
        },
      },
    })
    await runCmd(app, "/undo")
    await app.waitForText("revertable prompt")
    await runCmd(app, "/redo")
    await app.waitForText("reply")
    await runCmd(app, "/fork")
    await app.waitForText("Fork at the latest message")
    await app.press("ESCAPE")
  })

  test("bare mode (zero TUI bundles) settles immediately with chatPaneLayout and status line", async () => {
    app = await renderApp({
      loadExtensions: true,
      seed: {
        bundles: [],
        tuiExtensions: [],
        workflowsUnavailable: true,
        sessions: [{ id: "s_bare", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await extensionManager.settled()
    expect(extensionManager.bare()).toBe(true)
    expect(app.store.state.paneLayout).toEqual(chatPaneLayout())
    expect(statusLineShown(app.store.state, 156)).toBe(true)
    expect(app.frame()).not.toContain("Loading…")
    expect(app.frame()).not.toContain("is not available")
  })

  test("first-party basic-tui-components bundle renders workspace sidebars cleanly", async () => {
    await loadBasicComponents()
    app = await renderApp({
      preset: "workspace",
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", title: "Workspace Chat", model: { providerId: "fake", modelId: "model" } }],
        todos: { s1: [{ id: "t1", content: "Bundle todo", status: "TODO_STATUS_PENDING" }] },
      },
    })
    await app.waitForText("Workspace Chat")
    await app.waitForText("Bundle todo")
  })
})

describe("session keeper", () => {
  test("/exit archives a session whose only turn came from a backend command", async () => {
    app = await renderApp({ seed: { commands: [{ name: "init", description: "guided AGENTS.md setup", source: "command" }] } })
    await runCmd(app, "/init")
    await app.waitFor(() => app!.backend.calls.some((c) => c.method === "POST" && c.path.endsWith("/turns")), "command turn created")
    const sid = app.store.state.selected!.id
    await app.controller.close("archive")
    expect(app.backend.calls.some((c) => c.method === "PATCH" && c.path.startsWith(`/v2/sessions/${sid}`) && (c.body as { archived?: boolean })?.archived === true)).toBe(true)
  })

  test("/exit archives a command's session while its turn request is still pending", async () => {
    // The daemon creates the turn, but its response never reaches the TUI before /exit.
    let held = false, created = false
    app = await renderApp({ seed: {
      commands: [{ name: "init", description: "guided AGENTS.md setup", source: "command" }],
      onRequest: async (method, path, body, b) => { if (held || method !== "POST" || !path.endsWith("/turns")) return undefined; held = true; await b.fetcher(`http://127.0.0.1:9999${path}`, { method, body: JSON.stringify(body) }); created = true; await new Promise(() => undefined); return undefined },
    } })
    const sid = app.store.state.selected!.id
    await runCmd(app, "/init")
    await app.waitFor(() => created, "command turn created on the daemon")
    await app.controller.close("archive")
    expect(app.backend.calls.some((c) => c.method === "PATCH" && c.path.startsWith(`/v2/sessions/${sid}`) && (c.body as { archived?: boolean })?.archived === true)).toBe(true)
  })

  test("marks the session the command ran in, even after switching away while it was pending", async () => {
    let release!: () => void; const gate = new Promise<void>((r) => { release = r }); let held = false
    app = await renderApp({ seed: {
      commands: [{ name: "init", description: "guided AGENTS.md setup", source: "command" }],
      onRequest: async (method, path) => { if (held || method !== "POST" || !path.endsWith("/turns")) return undefined; held = true; await gate; return undefined },
    } })
    const a = app.store.state.selected!.id
    await runCmd(app, "/init")
    await app.waitFor(() => held, "command turn requested")
    await runCmd(app, "/new")
    await app.waitFor(() => app!.store.state.selected?.id !== a, "switched to a new session")
    release()
    await app.waitFor(() => app!.store.state.turnId !== undefined, "command turn created")
    await runCmd(app, `/open ${a}`)
    await app.waitFor(() => app!.store.state.selected?.id === a, "back in the command's session")
    await app.controller.close("archive")
    expect(app.backend.calls.some((c) => c.method === "PATCH" && c.path.startsWith(`/v2/sessions/${a}`) && (c.body as { archived?: boolean })?.archived === true)).toBe(true)
  })

  test("controller.close emits resumable exit metadata for persisted archive/background exits and resolves subagents to root", async () => {
    app = await renderApp({
      seed: {
        sessions: [
          { id: "root_1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", title: "Root", kind: "SESSION_KIND_PROJECT", ephemeral: false },
          { id: "sub_1", agent: "hya-sub", workdir: "/workspace", projectId: "prj_work", parent: "root_1", title: "Subagent", kind: "SESSION_KIND_PROJECT", ephemeral: false },
        ],
      },
      startup: { continue: false, session: "sub_1" },
    })
    await app.waitFor(() => app!.store.state.selected?.id === "sub_1", "opened subagent session")
    const bgMeta = await app.controller.close("background")
    expect(bgMeta).toEqual({ session_id: "root_1", resumable: true, exit_mode: "background" })
    expect(app.backend.calls.some((c) => c.method === "PATCH" && c.path.startsWith("/v2/sessions/root_1"))).toBe(false)
    await app.dispose()
    app = undefined

    app = await renderApp({
      seed: {
        sessions: [
          { id: "root_2", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", title: "Root 2", kind: "SESSION_KIND_PROJECT", ephemeral: false },
        ],
      },
      startup: { continue: false, session: "root_2" },
    })
    await app.waitFor(() => app!.store.state.selected?.id === "root_2", "opened root_2")
    const archiveMeta = await app.controller.close("archive")
    expect(archiveMeta).toEqual({ session_id: "root_2", resumable: true, exit_mode: "archive" })
    expect(app.backend.calls.some((c) => c.method === "PATCH" && c.path.startsWith("/v2/sessions/root_2") && (c.body as { archived?: boolean })?.archived === true)).toBe(true)
  })

  test("/exit archives the connected bridge session without a resume hint", async () => {
    const url = "http://127.0.0.1:9998"
    app = await renderApp({
      seed: { sessions: [{ id: "remote_root", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", kind: "SESSION_KIND_PROJECT", ephemeral: false }] },
      bridge: async () => ({
        url, room: "room", proxy: "grpc", label: "remote", exited: new Promise<number>(() => {}),
        stopping: false, lastLine: () => undefined, stop: async () => {},
      }),
    })
    await app.controller.submit("/connect-remote hya+insecure://127.0.0.1:9000/room#key")
    expect(app.client.baseUrl).toBe(url)
    expect(await app.controller.openSession("remote_root")).toBe(true)
    await app.controller.submit("/exit")
    expect(app.quitCalls).toEqual(["archive"])
    const meta = await app.controller.close(app.quitCalls[0])
    expect(app.backend.calls.some((c) => c.method === "PATCH" && c.path.startsWith("/v2/sessions/remote_root") && (c.body as { archived?: boolean })?.archived === true)).toBe(true)
    expect(meta?.resumable).toBe(false)
  })

  test("controller.close marks unused ephemeral, temporary, and signal exits as non-resumable", async () => {
    // Fresh ephemeral session created on startup is not resumable.
    app = await renderApp()
    const freshId = app.store.state.selected!.id
    expect(await app.controller.close("archive")).toEqual({ session_id: freshId, resumable: false, exit_mode: "archive" })
    await app.dispose()
    app = undefined

    // Temporary session is not resumable even when persisted.
    app = await renderApp({
      seed: {
        sessions: [
          { id: "temp_1", agent: "hya-main", workdir: "/tmp/scratch", title: "Temp", kind: "SESSION_KIND_TEMPORARY", ephemeral: false },
        ],
      },
      startup: { continue: false, session: "temp_1" },
    })
    await app.waitFor(() => app!.store.state.selected?.id === "temp_1", "opened temporary session")
    expect(await app.controller.close("background")).toEqual({ session_id: "temp_1", resumable: false, exit_mode: "background" })
    await app.dispose()
    app = undefined

    // Signal exit emits no exit metadata.
    app = await renderApp({
      seed: {
        sessions: [
          { id: "root_sig", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", title: "Signal", kind: "SESSION_KIND_PROJECT", ephemeral: false },
        ],
      },
      startup: { continue: false, session: "root_sig" },
    })
    await app.waitFor(() => app!.store.state.selected?.id === "root_sig", "opened root_sig")
    expect(await app.controller.close("signal")).toBeUndefined()
  })
})

describe("startup trust prompt", () => {
  test("rehydrates after the user trusts a new project, keeping its skills", async () => {
    let asked = false
    app = await renderApp({
      skipStart: true,
      seed: {
        skills: [{ name: "review", description: "Review code", source: "workspace", content: "# Review" }],
        // The daemon's untrusted response: proto3 drops `trusted: false`.
        onRequest: (method, path, _body, b) => {
          if (asked || method !== "POST" || path !== "/v2/tui-hydrate") return undefined
          asked = true
          return Response.json({ location: { version: b.version }, trust: [{ canonicalPath: b.directory, trust: "", detectedArtifacts: [] }] })
        },
      },
    })
    const started = app.controller.start()
    await app.waitForText("Project Trust")
    await app.press("RETURN")
    await started
    expect(app.store.state.skills.map((s) => s.name)).toEqual(["review"])
    expect(app.backend.calls.filter((c) => c.path === "/v2/tui-hydrate")).toHaveLength(2)
  })
})
