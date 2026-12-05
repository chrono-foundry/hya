/** Scenario files load, and every problem names the file and the field. */
import { afterAll, expect, test } from "bun:test"
import { mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { loadScenarioFile, scenarioBackend, ScenarioError, type Scenario } from "../dev/scenario"

const temp = mkdtempSync(join(tmpdir(), "hya-scenario-"))
afterAll(() => rmSync(temp, { recursive: true, force: true }))

function file(name: string, source: string): string {
  const path = join(temp, name)
  writeFileSync(path, source)
  return path
}

test("a valid scenario file loads, and its mocks reach the backend", async () => {
  const path = file("ok.scenario.ts", `export default {
  name: "plan-ready",
  description: "A session with a plan",
  seed: { sessions: [{ id: "hysec_1", agent: "hya-main", workdir: "/workspace" }] },
  bundles: ["hya/plan"],
  mocks: { "hya/plan": { api: { "GET /steps": { steps: ["one"] } }, state: { hysec_1: { phase: "ready" } } } },
  actions: { "Finish": (ctx) => ctx.streamReply("done") },
  timeline: [{ label: "reply", delayMs: 10, run: (ctx) => ctx.streamReply("hi") }],
}
`)
  const [scenario] = await loadScenarioFile(path)
  expect(scenario!.name).toBe("plan-ready")
  const { backend } = scenarioBackend(scenario!)
  expect(backend.sessions[0]!.extensions).toEqual({ "hya/plan": { phase: "ready" } })
  const response = await backend.fetcher("http://mock/v2/bundles/hya%2Fplan/api/steps")
  expect(await response.json()).toEqual({ steps: ["one"] })
})

test("an array export loads every scenario", async () => {
  const path = file("many.scenario.ts", `export default [
  { name: "one", description: "first" },
  { name: "two", description: "second" },
]
`)
  expect((await loadScenarioFile(path)).map((s) => s.name)).toEqual(["one", "two"])
})

test("problems name the file and the field", async () => {
  const path = file("bad.scenario.ts", `export default {
  name: "Bad Name",
  description: "",
  bundles: ["workflow"],
  mocks: { "hya/plan": { api: { "steps": {} }, state: { hysec_9: {} } } },
  timeline: [{ label: "x", delayMs: -1 }],
  colour: "red",
}
`)
  const error = await loadScenarioFile(path).catch((e: unknown) => e)
  expect(error).toBeInstanceOf(ScenarioError)
  expect((error as ScenarioError).problems).toEqual([
    `${path}: colour: unknown field`,
    `${path}: name: expected lowercase words joined by "-", got "Bad Name"`,
    `${path}: description: expected a non-empty string`,
    `${path}: bundles[0]: expected a bundle ID like "hya/workflow", got "workflow"`,
    `${path}: mocks["hya/plan"].api["steps"]: expected "<METHOD> /path"`,
    `${path}: mocks["hya/plan"].state["hysec_9"]: no such session in seed.sessions`,
    `${path}: timeline[0].delayMs: expected a number >= 0`,
    `${path}: timeline[0].run: expected a function`,
  ])
})

test("a file without a default export says so", async () => {
  const path = file("none.scenario.ts", "export const scenario = {}\n")
  await expect(loadScenarioFile(path)).rejects.toThrow(`${path}: default export: missing`)
})

test("an array entry's problems name its index", async () => {
  const path = file("mixed.scenario.ts", `export default [{ name: "ok", description: "fine" }, { name: "x" }]\n`)
  await expect(loadScenarioFile(path)).rejects.toThrow(`${path} [1]: description: expected a non-empty string`)
})

test("onPrompt answers a prompt and the session is busy until the reply finishes", async () => {
  const scenario: Scenario = {
    name: "slow",
    description: "replies after a tool call",
    seed: { sessions: [{ id: "hysec_1", agent: "hya-main", workdir: "/workspace" }] },
    async onPrompt(ctx) {
      await ctx.toolCall("read", { path: "a.ts" }, { runMs: 5 })
      await ctx.streamReply("read it", { delayMs: 0 })
    },
  }
  const { backend } = scenarioBackend(scenario)
  const post = () => backend.fetcher("http://mock/v2/sessions/hysec_1/turns", { method: "POST", body: JSON.stringify({ prompt: { text: "go" } }) })
  expect((await post()).status).toBe(200)
  await Bun.sleep(0)
  expect((await post()).status).toBe(409)
  while (backend.busy.size) await Bun.sleep(5)
  const messages = backend.messages.get("hysec_1")!
  expect(messages.map((m) => m.finish)).toEqual(["FINISH_REASON_STOP", "FINISH_REASON_TOOL_CALLS", "FINISH_REASON_STOP"])
  expect(messages.at(-1)!.parts![0]!.text!.text).toBe("read it")
})
