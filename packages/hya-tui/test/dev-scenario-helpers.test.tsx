/** Each scenario helper produces what the TUI shows for the real server's events. */
import { afterEach, expect, test } from "bun:test"
import type { Scenario } from "../dev/scenario"
import { renderApp, type RenderedApp } from "./support/appHarness"

let app: RenderedApp | undefined
afterEach(async () => {
  await app?.dispose()
  app = undefined
})

const world: Scenario = {
  name: "helpers",
  description: "one open session",
  seed: { sessions: [{ id: "hysec_1", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", kind: "SESSION_KIND_PROJECT" }] },
}

// The status line's `connection` segment shows `reconnecting` while the streams are down.
const tuiToml = '[statusline]\nsegments = ["model", "connection"]\n'

async function open(scenario: Partial<Scenario> = {}): Promise<RenderedApp> {
  app = await renderApp({ scenario: { ...world, ...scenario }, startup: { continue: false, session: "hysec_1" }, tuiToml })
  await app.waitForText("Message, !shell")
  return app
}

/** In the harness the first key into a fresh composer bypasses the prompt dock; send one before answering asks. */
async function warmComposer(app: RenderedApp): Promise<void> {
  await app.type("x")
  await app.press("c", { ctrl: true })
  await app.waitForText("Message, !shell")
}

test("streamReply streams chunks and the turn runs until it finishes", async () => {
  let release!: () => void
  const gate = new Promise<void>((resolve) => { release = resolve })
  const app = await open({
    async onPrompt(ctx) {
      await ctx.streamReply("first half ", { delayMs: 0, finish: "FINISH_REASON_TOOL_CALLS" })
      await gate
      await ctx.streamReply("second half", { chunk: 3, delayMs: 5 })
    },
  })
  await app.submit("go")
  await app.waitForText("first half")
  await app.waitForText("Esc to interrupt")
  release()
  await app.waitForText("second half")
  await app.waitForGone("Esc to interrupt")
})

test("toolCall shows a running card, then its result or error", async () => {
  const app = await open()
  const ctx = app.scenario!
  const running = ctx.toolCall("bash", { command: "make test" }, { runMs: 300, output: { stdout: "ok" } })
  await app.waitForText("make test")
  expect(app.frame()).not.toContain("✓")
  await running
  await app.waitForText("✓")
  await ctx.toolCall("bash", { command: "make lint" }, { runMs: 0, error: "lint failed" })
  await app.waitForText("make lint")
  await app.waitForText("✗")
})

test("askPermission shows the ask and resolves with the TUI's answer", async () => {
  const app = await open()
  await warmComposer(app)
  const answer = app.scenario!.askPermission({ resource: "rm -rf build" })
  await app.waitForText("1-3 or ↑↓ Enter")
  expect(app.frame()).toContain("│ rm -rf build")
  await app.press("1")
  expect(await answer).toEqual({ permission: { allowed: true, persist: false } })
  await app.waitForGone("rm -rf build")
})

test("askQuestion shows the question and resolves with the chosen answer", async () => {
  const app = await open()
  await warmComposer(app)
  const answer = app.scenario!.askQuestion("Color: Which color?", ["red", "blue"])
  await app.waitForText("1-4 or ↑↓ Enter")
  expect(app.frame()).toContain("Color: Which color?")
  await app.press("2")
  expect(await answer).toEqual({ question: { answer: "blue" } })
})

test("setLatency delays every request", async () => {
  const app = await open({ async onPrompt(ctx) { await ctx.streamReply("late reply", { delayMs: 0 }) } })
  app.scenario!.setLatency(300)
  const sent = Date.now()
  await app.submit("hello")
  await app.waitForText("late reply")
  expect(Date.now() - sent).toBeGreaterThanOrEqual(300)
})

test("failRoute answers matching requests with the status", async () => {
  const app = await open()
  app.scenario!.failRoute("POST /v2/sessions/hysec_1/turns", 500, 1)
  await app.submit("hello")
  // A refused CreateTurn surfaces as the status message.
  await app.waitFor(() => app.store.state.status.includes("mock_failure: injected failure for POST /v2/sessions/hysec_1/turns"), "turn error status")
})

test("disconnect drops the streams; the TUI reconnects and sees later events", async () => {
  const app = await open()
  const ctx = app.scenario!
  ctx.disconnect(1_500)
  await app.waitForText("reconnecting")
  await app.waitForGone("reconnecting", 5_000)
  await ctx.toolCall("read", { path: "after.ts" }, { runMs: 0 })
  await app.waitForText("after.ts")
})

test("serverShutdown ends the streams with serverStopping", async () => {
  const app = await open()
  const ctx = app.scenario!
  ctx.serverShutdown()
  await app.waitForText("reconnecting")
  // Down until restored, unlike a timed disconnect.
  await Bun.sleep(1_000)
  expect(app.frame()).toContain("reconnecting")
  ctx.restore()
  await app.waitForGone("reconnecting", 5_000)
})
