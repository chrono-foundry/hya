import { afterEach, describe, expect, test } from "bun:test"
import { TextAttributes } from "@opentui/core"
import { testRender } from "@opentui/solid"
import { batch, createEffect, createRoot, createSignal, on } from "solid-js"
import { AppContext } from "../src/app/context"
import type { TranscriptScroller } from "../src/app/controller"
import type { MessageInfo, MessagePart } from "../src/client"
import { Markdown } from "../src/components/Transcript"
import { EmbeddedTranscript } from "../src/extensions/ui"
import { syntaxColors } from "../src/theme"
import { renderApp, type RenderedApp } from "./support/appHarness"

let app: RenderedApp | undefined
afterEach(async () => { await app?.dispose(); app = undefined })

async function runCmd(rendered: RenderedApp, text: string) {
  rendered.controller.ui.command?.open(text)
  await rendered.render()
  await rendered.press("RETURN")
  await rendered.waitForGone("Commands")
}

describe("UI Transcript, Markdown, Tool Cards, and Startup", () => {
  test("renders startup resources block and user/assistant markdown turns", async () => {
    app = await renderApp({
      seed: {
        contextFiles: [{ path: "/workspace/AGENTS.md", scope: "project", bytes: "128" }],
        skills: [{ name: "review", description: "Review code", source: "workspace" }],
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        messages: {
          s1: [
            { id: "m1", role: "ROLE_USER", parts: [{ id: "p1", text: { text: "Show code" } }] },
            { id: "m2", role: "ROLE_ASSISTANT", finish: "FINISH_REASON_STOP", parts: [{ id: "p2", text: { text: "# Heading\n\n```ts\nconst answer = 42\n```\n" } }] },
          ],
        },
      },
    })
    await app.waitForText("AGENTS.md")
    await app.waitForText("Heading")
    await app.waitForText("const answer = 42")
    const frame = app.frame()
    expect(frame).toContain("AGENTS.md")
    expect(frame).toContain("Show code")
    expect(frame).toContain("Heading")
    expect(frame).toContain("const answer = 42")
    expect(app.span("const")!.fg).toBe(syntaxColors.keyword.toLowerCase())
  })

  test("submitting a prompt streams the assistant reply into the transcript", async () => {
    app = await renderApp({
      seed: {
        autoReply: "Streamed hello back",
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await app.submit("hello model")
    const frame = await app.waitForText("Streamed hello back")
    expect(frame).toContain("hello model")
    expect(frame).toContain("Streamed hello back")
  })

  test("shows the refusal text, notice, and ready status after a refused turn", async () => {
    app = await renderApp({
      seed: {
        autoReply: () => ({ text: "I can't help with that request.", finish: "FINISH_REASON_REFUSAL" }),
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await app.submit("example prompt")
    const frame = await app.waitForText("! The model refused to answer")
    await app.waitFor(() => app!.store.state.status === "Ready · the model refused to answer", "refusal ready status")
    expect(frame).toContain("I can't help with that request.")
  })

  test("renders tool cards and toggles expansion with /tools", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        messages: {
          s1: [
            { id: "m1", role: "ROLE_USER", parts: [{ id: "p1", text: { text: "Edit file" } }] },
            {
              id: "m2", role: "ROLE_ASSISTANT", finish: "FINISH_REASON_STOP",
              parts: [
                { id: "tc1", toolCall: { callId: "c1", tool: "edit", state: "TOOL_EXECUTION_STATE_OK", inputJson: JSON.stringify({ path: "src/a.ts" }), outputJson: JSON.stringify({ metadata: { diff: "@@ -1 +1 @@\n-oldLine\n+newLine" } }), durationMs: "420" } },
                { id: "p2", text: { text: "Updated src/a.ts" } },
              ],
            },
          ],
        },
      },
    })
    expect(app.frame()).toContain("edit")
    await runCmd(app, "/tools on")
    await app.waitForText("newLine")
    expect(app.frame()).toContain("oldLine")
  })

  test("toggles reasoning blocks with /thinking", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        messages: {
          s1: [
            { id: "m1", role: "ROLE_USER", parts: [{ id: "p1", text: { text: "Think" } }] },
            {
              id: "m2", role: "ROLE_ASSISTANT", finish: "FINISH_REASON_STOP",
              parts: [
                { id: "r1", reasoning: { text: "Deep internal chain of thought" } },
                { id: "p2", text: { text: "Final answer" } },
              ],
            },
          ],
        },
      },
    })
    await app.waitForText("Final answer")
    expect(app.frame()).toContain("▸ Thinking · 5 words · Deep internal chain of thought")
    await runCmd(app, "/thinking on")
    await app.waitForText("▾ Thinking")
    expect(app.frame()).toMatch(/│ Deep internal chain of thought/)
  })

  test("folds skill blocks and pasted attachment blocks in user messages", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        messages: {
          s1: [
            { id: "m1", role: "ROLE_USER", parts: [{ id: "p1", text: { text: '<skill name="review" location="/workspace/.hya/skills/review/SKILL.md">\nCheck everything\n</skill>\n\nPlease run' } }] },
            { id: "m2", role: "ROLE_USER", parts: [{ id: "p2", text: { text: 'Inspect:\n<attachment kind="paste" id="1" lines="3">\na\nb\nc\n</attachment>' } }] },
          ],
        },
      },
    })
    await app.waitForText("Please run")
    const frame = app.frame()
    expect(frame).toContain("/skill:review")
    expect(frame).toContain("[paste #1 · 3 lines]")
  })

  test("/copy copies the last assistant reply via terminal OSC 52", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        messages: {
          s1: [
            { id: "m1", role: "ROLE_ASSISTANT", finish: "FINISH_REASON_STOP", parts: [{ id: "p1", text: { text: "Copyable reply" } }] },
          ],
        },
      },
    })
    await runCmd(app, "/copy")
    expect(app.terminal.copied).toEqual(["Copyable reply"])
  })

  test("/status shows the current instructions' UTF-8 length and first line only", async () => {
    app = await renderApp({
      seed: { sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", instructions: "Old instructions" }] },
    })
    app.backend.sessions[0]!.instructions = "Use café.\nSecond line"
    await runCmd(app, "/status")
    const frame = await app.waitForText(/Instructions\s+22 bytes · Use café\./)
    expect(frame).not.toContain("Old instructions")
    expect(frame).not.toContain("Second line")

    delete app.backend.sessions[0]!.instructions
    await runCmd(app, "/status")
    await app.waitForGone("Instructions")
  })

  test("/status opens from the store while the session request is unanswered", async () => {
    let unanswered = 0
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", instructions: "Stored instructions" }],
        onRequest: (method, path) => method === "GET" && path === "/v2/sessions/s1" && app ? (unanswered++, new Promise<Response>(() => {})) : undefined,
      },
    })
    await runCmd(app, "/status")
    await app.waitForText(/Instructions\s+19 bytes · Stored instructions/)
    expect(unanswered).toBe(1)
    // The PTY e2e helper `statusField` reads each row as one word, two or more spaces, then the value.
    for (const row of app.store.state.statusText.split("\n")) expect(row).toMatch(/^[A-Z][A-Za-z]*\s{2,}\S/)
  })

  test("/resources prints loaded context, skills, and bundles into transcript", async () => {
    app = await renderApp({
      seed: {
        contextFiles: [{ path: "/workspace/AGENTS.md", scope: "project" }],
        skills: [{ name: "deploy", description: "Deploy app", source: "workspace" }],
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
      },
    })
    await runCmd(app, "/resources")
    await app.waitForText("deploy")
    expect(app.frame()).toContain("AGENTS.md")
  })

  test("a run shows its label once at the end; a tool card keeps state, summary, and duration on one row above the failure", async () => {
    const reply = (id: string, finish: string, parts: MessagePart[]) => ({ id, role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model", finish, parts })
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        messages: {
          s1: [
            { id: "u1", role: "ROLE_USER", parts: [{ id: "u1p", text: { text: "Fix **the build**" } }] },
            reply("a1", "FINISH_REASON_TOOL_CALLS", [{ id: "a1c", toolCall: { tool: "bash", callId: "c1", inputJson: JSON.stringify({ command: "ls missing" }), state: "TOOL_EXECUTION_STATE_OK", outputJson: JSON.stringify({ output: "ls: missing: No such file or directory", metadata: { exit: 2 } }), durationMs: "40" } }, { id: "a1d", toolCall: { tool: "bash", callId: "c2", inputJson: JSON.stringify({ command: `echo ${"x".repeat(300)}` }), state: "TOOL_EXECUTION_STATE_OK", outputJson: "{}", durationMs: "7" } }, { id: "a1e", toolCall: { tool: "mcp_note", callId: "c3", inputJson: JSON.stringify({ text: "first line\nsecond line" }), state: "TOOL_EXECUTION_STATE_OK", outputJson: "{}" } }]),
            reply("a2", "FINISH_REASON_STOP", [{ id: "a2t", text: { text: "Done:\n\n```ts\nconst answer = 42\n```" } }]),
          ],
        },
      },
    })
    await app.waitForText("const answer = 42")
    const lines = app.lines()
    expect(lines.filter((l) => l.includes("● hya-main · fake/model"))).toHaveLength(1)
    expect(lines.some((l) => /✗ ls missing +40ms/.test(l))).toBe(true)
    // A summary wider than the card is cut at its own edge, short of the duration and the border.
    expect(lines.some((l) => /x 7ms │ *$/.test(l))).toBe(true)
    // Collapsed, a summary keeps to one row even with line breaks in it.
    expect(lines.some((l) => l.includes("text: first line"))).toBe(true)
    expect(app.frame()).not.toContain("second line")
    // Expanded, the header wraps the whole command.
    await runCmd(app, "/tools on")
    await app.waitFor(() => (app!.frame().match(/x/g) ?? []).length >= 300, "the whole command")
    expect(app.frame()).toContain("exit 2 · ls: missing: No such file or directory")
    expect(lines.some((l) => /┌─ bash ─/.test(l)) && lines.some((l) => /│ ┌─ ts ─/.test(l))).toBe(true)
    expect(app.span("the build")!.attributes & TextAttributes.BOLD).toBeTruthy()
  })

  test("a click toggles a card without selecting text; a drag selects without toggling", async () => {
    app = await renderApp({
      seed: {
        sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }],
        messages: { s1: [{ id: "a1", role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model", finish: "FINISH_REASON_STOP", parts: [{ id: "a1c", toolCall: { tool: "bash", callId: "c1", inputJson: JSON.stringify({ command: "echo steps" }), state: "TOOL_EXECUTION_STATE_OK", outputJson: JSON.stringify({ output: "out 1\nout 2\nout 3" }), durationMs: "5" } }] }] },
      },
    })
    await app.clickText("echo steps")
    await app.waitForText("out 3")
    expect(app.setup.renderer.getSelection()).toBeNull()
    const line = app.find("out 2")!
    await app.setup.mockMouse.drag(line.col, line.row, line.col + 4, line.row)
    await app.render()
    expect(app.setup.renderer.getSelection()?.getSelectedText()).toBe("out 2")
    expect(app.find("out 3")).not.toBeNull()
  })

  test("streaming Markdown keeps trailing punctuation in one paragraph across all finish orderings", async () => {
    const sentence = "Alpha bravo charlie delta echo."
    const prefix = sentence.slice(0, -1)

    for (const ordering of ["chunk-before-finish", "chunk-with-finish", "chunk-after-finish"] as const) {
      const [text, setText] = createSignal("")
      const [streaming, setStreaming] = createSignal(true)
      const setup = await testRender(() => <box width={60}><Markdown text={text()} streaming={streaming()} /></box>, { width: 60, height: 8 })
      try {
        // Stream 3-char chunks up to the final "."
        for (let i = 3; i <= prefix.length; i += 3) {
          setText(prefix.slice(0, i))
          await setup.renderOnce()
        }
        setText(prefix)
        await setup.renderOnce()

        if (ordering === "chunk-before-finish") {
          setText(sentence)
          await setup.renderOnce()
          setStreaming(false)
          await setup.renderOnce()
        } else if (ordering === "chunk-with-finish") {
          batch(() => {
            setText(sentence)
            setStreaming(false)
          })
          await setup.renderOnce()
        } else {
          setStreaming(false)
          await setup.renderOnce()
          setText(sentence)
          await setup.renderOnce()
        }

        const lines = setup.captureCharFrame().split("\n").map((l) => l.trim()).filter(Boolean)
        expect(lines, `ordering=${ordering}`).toEqual([sentence])
      } finally {
        setup.renderer.destroy()
      }
    }
  })

  // The reply's final re-render replaces its text renderables; landing it after the turn reads idle let a drag started then miss the text.
  test("the turn ends with its reply already published as finished", async () => {
    app = await renderApp({ seed: { autoReply: "Done here.", sessions: [{ id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } }] } })
    const { store } = app, finishedAtIdle: boolean[] = []
    const dispose = createRoot((d) => { createEffect(on(() => store.state.running, (running, was) => { if (was && !running) finishedAtIdle.push(Boolean(store.state.mergedTranscript.findLast((m) => m.role === "ROLE_ASSISTANT")?.finish)) }, { defer: true })); return d })
    try {
      await app.submit("hello")
      await app.waitFor(() => finishedAtIdle.length > 0, "turn idle", 2_000)
      expect(finishedAtIdle).toEqual([true])
    } finally { dispose() }
  })

  test("secondary/subagent transcript pane paginates earlier messages for an idle sub-session with >50 messages", async () => {
    const subMessages: MessageInfo[] = Array.from({ length: 85 }, (_, i) => {
      const n = String(i + 1).padStart(2, "0")
      return {
        id: `sub_m_${n}`,
        role: i % 2 === 0 ? "ROLE_USER" : "ROLE_ASSISTANT",
        agent: "hya-scout",
        model: "fake/model",
        finish: "FINISH_REASON_STOP",
        parts: [{ id: `sub_p_${n}`, text: { text: `sub-entry-${n}` } }],
      }
    })
    app = await renderApp({
      seed: {
        sessions: [
          { id: "s1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } },
          { id: "sub1", parent: "s1", agent: "hya-scout", workdir: "/workspace", projectId: "prj_work", model: { providerId: "fake", modelId: "model" } },
        ],
        messages: {
          s1: [{ id: "root_m_1", role: "ROLE_USER", finish: "FINISH_REASON_STOP", parts: [{ id: "root_p_1", text: { text: "primary-session-only" } }] }],
          sub1: subMessages,
        },
      },
    })

    let secondaryScroller: TranscriptScroller | undefined
    const secondarySetup = await testRender(
      () => (
        <AppContext.Provider value={{ store: app!.store, controller: app!.controller, server: "http://127.0.0.1", ui: {} }}>
          <box width={80} height={24} flexDirection="column">
            <EmbeddedTranscript
              node={{ type: "transcript", sessionId: "sub1" }}
              scroller={(sc, mounted) => { secondaryScroller = mounted ? sc : undefined }}
            />
          </box>
        </AppContext.Provider>
      ),
      { width: 80, height: 24 },
    )

    try {
      const waitSecondary = async (pred: () => boolean, what: string) => {
        const deadline = Date.now() + 5_000
        while (!pred()) {
          await secondarySetup.renderOnce()
          if (Date.now() > deadline) throw new Error(`Timed out waiting for ${what}\n${secondarySetup.captureCharFrame()}`)
          await Bun.sleep(10)
        }
      }

      // Initial load fetches only the tail (50 messages: sub-entry-36..sub-entry-85).
      await waitSecondary(() => secondarySetup.captureCharFrame().includes("sub-entry-85") && secondaryScroller !== undefined, "sub-session tail")
      expect(secondarySetup.captureCharFrame()).not.toContain("sub-entry-01")
      expect(app.backend.calls.some((c) => c.method === "GET" && c.path.startsWith("/v2/sessions/sub1/messages?tail="))).toBe(true)

      // Scroll to top: first reveals locally windowed messages (36..45), then paginates sub1's earlier page (01..35).
      secondaryScroller!.top()
      await secondarySetup.renderOnce()
      secondaryScroller!.top()
      await waitSecondary(
        () => app!.backend.calls.some((c) => c.method === "GET" && c.path.startsWith("/v2/sessions/sub1/messages?before=")),
        "sub1 before-cursor request",
      )
      await waitSecondary(() => {
        secondaryScroller!.top()
        return secondarySetup.captureCharFrame().includes("sub-entry-01")
      }, "sub-entry-01 rendered after pagination")

      expect(secondarySetup.captureCharFrame()).toContain("sub-entry-01")
      // Pagination bound strictly to sub1; primary session s1 was never paginated.
      expect(app.backend.calls.some((c) => c.path.startsWith("/v2/sessions/s1/messages?before="))).toBe(false)
      expect(app.store.state.messages.map((m) => m.id)).toEqual(["root_m_1"])
    } finally {
      secondarySetup.renderer.destroy()
    }
  })
})
