import { afterEach, describe, expect, test } from "bun:test"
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
    expect(app.frame()).toContain("Thinking")
    expect(app.frame()).not.toContain("Deep internal chain")
    await runCmd(app, "/thinking on")
    await app.waitForText("Deep internal chain")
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
    const frame = app.frame()
    expect(frame).toContain("/skill:review")
    expect(frame).toContain("Please run")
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
})
