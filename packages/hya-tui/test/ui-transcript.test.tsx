import { afterEach, describe, expect, test } from "bun:test"
import { TextAttributes } from "@opentui/core"
import type { MessagePart } from "../src/client"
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
})
