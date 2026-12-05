/** Scenarios on the dev server: discovery, switching, actions, the timeline, and faults over HTTP. */
import { afterAll, expect, test } from "bun:test"
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { builtinScenarios, loadScenarios, scenarioFiles } from "../dev/scenarioRunner"
import { startDevServer, type DevState } from "../dev/server"

const temp = mkdtempSync(join(tmpdir(), "hya-dev-scenarios-"))
afterAll(() => rmSync(temp, { recursive: true, force: true }))

// A bundle outside this package with its own scenario, importing the dev types by package name.
const bundleDir = join(temp, "acme-probe")
mkdirSync(join(bundleDir, "tui"), { recursive: true })
writeFileSync(join(bundleDir, "tui/probe.scenario.ts"), `import { defineScenario } from "@hya/tui-dev"
export default defineScenario({
  name: "busy",
  description: "probe bundle scenario",
  seed: { sessions: [{ id: "hysec_7", agent: "hya-main", workdir: "/workspace" }] },
  actions: { "Say hi": (ctx) => ctx.streamReply("hi from the probe", { delayMs: 0 }) },
  timeline: [{ label: "first", run: (ctx) => ctx.streamReply("step one", { delayMs: 0 }) }, { label: "second", delayMs: 5, run: (ctx) => ctx.streamReply("step two", { delayMs: 0 }) }],
})
`)
writeFileSync(join(bundleDir, "tui/broken.scenario.ts"), "export default { name: 'Broken' }\n")

const scenarios = await loadScenarios(scenarioFiles(builtinScenarios, [{ id: "acme/probe", dir: bundleDir }]))

async function post(url: string, what: string, body: unknown): Promise<Response> {
  return fetch(`${url}/__dev/${what}`, { method: "POST", body: JSON.stringify(body) })
}

test("built-in and bundle-owned scenarios are discovered; a broken file is listed with its error", () => {
  const ids = scenarios.map((e) => e.id)
  expect(ids).toEqual(expect.arrayContaining(["empty", "chat-streaming", "subagents", "acme/probe:busy"]))
  const broken = scenarios.find((e) => e.file.endsWith("broken.scenario.ts"))!
  expect(broken.id).toBe("acme/probe:broken.scenario.ts")
  expect(broken.error).toContain(`${join(bundleDir, "tui/broken.scenario.ts")}: name: expected lowercase words joined by "-"`)
})

test("the server starts in empty, switches scenarios, runs actions and timeline steps", async () => {
  const server = startDevServer({ scenarios })
  try {
    expect(server.state().scenario?.id).toBe("empty")
    const switched = await post(server.url, "scenario", { id: "acme/probe:busy" })
    expect(((await switched.json()) as DevState).scenario).toMatchObject({ id: "acme/probe:busy", actions: ["Say hi"], timeline: { steps: ["first", "second"], next: 0, playing: false } })
    expect(server.backend.sessions.map((s) => s.id)).toEqual(["hysec_7"])

    expect((await post(server.url, "action", { label: "Say hi" })).status).toBe(200)
    await Bun.sleep(10)
    expect(server.backend.messages.get("hysec_7")!.at(-1)!.parts![0]!.text!.text).toBe("hi from the probe")

    await post(server.url, "timeline", { op: "play" })
    while (server.state().scenario!.timeline.playing) await Bun.sleep(5)
    expect(server.state().scenario!.timeline.next).toBe(2)
    expect(server.backend.messages.get("hysec_7")!.map((m) => m.parts![0]!.text!.text)).toEqual(["hi from the probe", "step one", "step two"])

    const unknown = await post(server.url, "scenario", { id: "nope" })
    expect(unknown.status).toBe(400)
    expect(await unknown.text()).toContain("no scenario nope")
    expect((await post(server.url, "scenario", { id: "acme/probe:broken.scenario.ts" })).status).toBe(400)
  } finally {
    await server.stop()
  }
})

test("an unreachable mock answers HTTP clients with 502", async () => {
  const server = startDevServer({ scenarios, scenario: "reconnect" })
  try {
    await post(server.url, "action", { label: "Disconnect for 3 s" })
    await Bun.sleep(10)
    const response = await fetch(`${server.url}/v2/bootstrap`)
    expect(response.status).toBe(502)
    await post(server.url, "action", { label: "Restore" })
    await Bun.sleep(10)
    expect((await fetch(`${server.url}/v2/bootstrap`)).status).toBe(200)
  } finally {
    await server.stop()
  }
})
