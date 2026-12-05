/** Proxy mode forwards to a real server; a recording reads back what the TUI looked at as a loadable scenario. */
import { afterAll, expect, test } from "bun:test"
import { mkdtempSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import type { MessageInfo, SessionInfo } from "../src/client"
import { Recorder } from "../dev/record"
import { loadScenarioFile } from "../dev/scenario"
import { startDevServer } from "../dev/server"

const temp = mkdtempSync(join(tmpdir(), "hya-dev-record-"))
const row = (id: string, parent?: string): SessionInfo => ({ id, title: id, agent: "hya-main", workdir: "/repo", projectId: "prj_real", kind: "SESSION_KIND_PROJECT", ...(parent ? { parent } : {}) })
const said = (id: string, text: string): MessageInfo => ({ id, role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model", finish: "FINISH_REASON_STOP", parts: [{ id: `${id}_t`, text: { text } }] })

// The "real server": a mock on its own port.
const upstream = startDevServer({
  seed: {
    directory: "/repo",
    sessions: [row("hysec_lead"), row("hysec_child", "hysec_lead"), row("hysec_other")],
    messages: { hysec_lead: [said("m1", "lead reply")], hysec_child: [said("m2", "child reply")], hysec_other: [said("m3", "other")] },
    bundleApi: { "acme/probe": { "GET /items": (call) => ({ items: [call.query.get("page")] }) } },
    // As the real server: the lead's messages one per page, and empty lists left out (proto3 JSON).
    onRequest(method, path, _body, backend) {
      const url = new URL(path, "http://mock")
      if (method === "GET" && url.pathname === "/v2/sessions/hysec_lead/messages") {
        const all = backend.messages.get("hysec_lead")!
        const at = Number(url.searchParams.get("page.cursor") ?? 0)
        return Response.json({ messages: [all[at]], page: at + 1 < all.length ? { hasMore: true, nextCursor: String(at + 1) } : {} })
      }
      if (method === "GET" && url.pathname === "/v2/interactions") return Response.json({})
      return undefined
    },
  },
})
const proxy = startDevServer({ proxy: upstream.url })
afterAll(async () => {
  await proxy.stop()
  await upstream.stop()
  rmSync(temp, { recursive: true, force: true })
})

test("the proxy forwards /v2 requests and answers as the upstream does", async () => {
  const direct = await (await fetch(`${upstream.url}/v2/sessions/hysec_lead/messages`)).json()
  expect(await (await fetch(`${proxy.url}/v2/sessions/hysec_lead/messages`)).json()).toEqual(direct)
  expect(await (await fetch(`${proxy.url}/v2/bundles/acme%2Fprobe/api/items?page=2`)).json()).toEqual({ items: ["2"] })
  expect((await (await fetch(`${proxy.url}/__dev/state`)).json()).proxy).toBe(upstream.url)
  const bad = await fetch(`${proxy.url}/__dev/record`, { method: "POST", body: JSON.stringify({ name: "Not A Name" }) })
  expect(bad.status).toBe(400)
  expect(await bad.text()).toContain("name: expected lowercase words")
  // Scenario controls are off while proxying.
  expect((await fetch(`${proxy.url}/__dev/scenario`, { method: "POST", body: JSON.stringify({ id: "empty" }) })).status).toBe(400)
})

test("a recording keeps the opened session with its subagents, every page of its messages, and the bundle GETs, and loads as a scenario", async () => {
  const recorder = new Recorder(upstream.url)
  await expect(recorder.scenario("nothing-yet")).rejects.toThrow("opened no session")
  recorder.saw("GET", new URL(`${upstream.url}/v2/sessions/hysec_lead/events/stream?includeDescendants=true`))
  recorder.saw("GET", new URL(`${upstream.url}/v2/bundles/acme%2Fprobe/api/items?page=3`))
  upstream.backend.messages.get("hysec_lead")!.push(said("m4", "arrived after the TUI loaded"))

  const file = await recorder.save("probe-run", temp)
  const [scenario] = await loadScenarioFile(file)
  expect(scenario!.name).toBe("probe-run")
  expect(scenario!.seed!.sessions!.map((s) => [s.id, s.projectId])).toEqual([["hysec_lead", "prj_work"], ["hysec_child", "prj_work"]])
  expect(scenario!.seed!.messages!.hysec_lead!.map((m) => m.id)).toEqual(["m1", "m4"])
  expect(scenario!.seed!.messages!.hysec_child!.map((m) => m.id)).toEqual(["m2"])
  expect(scenario!.seed!.interactions).toEqual([])
  expect(scenario!.mocks).toEqual({ "acme/probe": { api: { "GET /items": { items: ["3"] } } } })
})
