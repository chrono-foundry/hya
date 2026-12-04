/**
 * The shared mock backend (dev/mock): the `tui-hydrate` startup snapshot,
 * bundle API dispatch, and bundle state updates.
 */
import { afterEach, describe, expect, test } from "bun:test"
import { HyaClient, SseDecoder, type MessageInfo, type SessionInfo, type StreamFrame } from "../src/client"
import { buildBundleApiUrlPath } from "../src/extensions/wire"
import { FakeBackend } from "../dev/mock/backend"
import { renderApp, type RenderedApp } from "./support/appHarness"

const base = "http://127.0.0.1:9999"
const root = (id: string, timeUpdated: string, extra: Partial<SessionInfo> = {}): SessionInfo =>
  ({ id, agent: "hya-main", projectId: "prj_work", workdir: "/workspace", timeUpdated, ...extra })
const said = (id: string, text: string): MessageInfo =>
  ({ id, role: "ROLE_ASSISTANT", parts: [{ id: `${id}_t`, text: { text } }], finish: "FINISH_REASON_STOP" })

function bundleUrl(bundleId: string, path: string, sessionId?: string): string {
  const built = buildBundleApiUrlPath(bundleId, path, sessionId ? { sessionId } : undefined)
  if (!built.ok) throw new Error(built.error)
  return `${base}${built.urlPath}`
}

async function firstFrame(response: Response): Promise<StreamFrame> {
  const reader = response.body!.getReader()
  const decoder = new SseDecoder()
  for (;;) {
    const { value } = await reader.read()
    const [frame] = decoder.push(new TextDecoder().decode(value))
    if (frame) {
      await reader.cancel()
      return frame
    }
  }
}

describe("tui-hydrate", () => {
  test("resumes the newest durable root of the Project with its tail messages", async () => {
    const backend = new FakeBackend({
      hydrate: true,
      sessions: [root("hysec_1", "2026-01-01T00:00:00Z"), root("hysec_2", "2026-02-01T00:00:00Z"), root("hysec_3", "2026-03-01T00:00:00Z", { ephemeral: true })],
      messages: { hysec_2: [said("m1", "one"), said("m2", "two"), said("m3", "three")] },
    })
    const client = new HyaClient(base, backend.directory, backend.fetcher)
    const hydrated = await client.hydrateTui({ directory: backend.directory, tailMessages: 2, ensureProject: true, createEphemeralIfNone: true })
    expect(hydrated?.initialSession?.id).toBe("hysec_2")
    expect(hydrated?.initialSessionResumed).toBe(true)
    expect(hydrated?.initialMessages?.map((m) => m.id)).toEqual(["m2", "m3"])
    expect(hydrated?.hasOlderMessages).toBe(true)
    expect(hydrated?.activeProject?.id).toBe("prj_work")
  })

  test("creates an ephemeral session when the Project has none", async () => {
    const backend = new FakeBackend({ hydrate: true })
    const client = new HyaClient(base, backend.directory, backend.fetcher)
    const hydrated = await client.hydrateTui({ directory: backend.directory, ensureProject: true, createEphemeralIfNone: true })
    expect(hydrated?.initialSessionCreated).toBe(true)
    expect(hydrated?.initialSession?.ephemeral).toBe(true)
    expect(backend.sessions).toHaveLength(1)
  })

  test("names a missing --session", async () => {
    const backend = new FakeBackend({ hydrate: true })
    const client = new HyaClient(base, backend.directory, backend.fetcher)
    const hydrated = await client.hydrateTui({ directory: backend.directory, session: "hysec_404" })
    expect(hydrated?.initialSession).toBeUndefined()
    expect(hydrated?.initialSessionMissing).toBe(" · session hysec_404 not found")
  })

  test("is off unless the seed asks for it, so the TUI falls back to per-catalog reads", async () => {
    const backend = new FakeBackend()
    const client = new HyaClient(base, backend.directory, backend.fetcher)
    expect(await client.hydrateTui({ directory: backend.directory })).toBeUndefined()
  })
})

describe("TUI startup through tui-hydrate", () => {
  let app: RenderedApp | undefined
  afterEach(async () => {
    await app?.dispose()
    app = undefined
  })

  test("opens the resumed session from the snapshot without listing sessions", async () => {
    app = await renderApp({
      seed: { hydrate: true, sessions: [root("hysec_7", "2026-02-01T00:00:00Z", { title: "Hydrated" })], messages: { hysec_7: [said("m1", "hello from the snapshot")] } },
    })
    await app.waitForText("hello from the snapshot")
    expect(app.backend.calls.some((call) => call.path.startsWith("/v2/tui-hydrate"))).toBe(true)
    expect(app.backend.calls.some((call) => call.method === "GET" && call.path.startsWith("/v2/sessions?"))).toBe(false)
  })
})

describe("bundle API mocks", () => {
  test("dispatches global and session-scoped calls to the bundle's handlers", async () => {
    const backend = new FakeBackend({
      sessions: [root("hysec_1", "2026-01-01T00:00:00Z")],
      bundleApi: {
        "acme/board": {
          "GET /cards": ({ query }) => ({ cards: [query.get("lane")] }),
          "POST /move": ({ session, body }) => ({ session: session?.id, moved: body?.card }),
        },
      },
    })
    const global = await backend.fetcher(`${bundleUrl("acme/board", "/cards")}?lane=todo`)
    expect(await global.json()).toEqual({ cards: ["todo"] })
    const scoped = await backend.fetcher(bundleUrl("acme/board", "/move", "hysec_1"), { method: "POST", body: JSON.stringify({ card: "c1" }) })
    expect(await scoped.json()).toEqual({ session: "hysec_1", moved: "c1" })
  })

  test("a missing mock answers 404 naming the bundle, method, and path", async () => {
    const backend = new FakeBackend()
    const response = await backend.fetcher(bundleUrl("acme/board", "/cards"))
    expect(response.status).toBe(404)
    const { error } = await response.json() as { error: { message: string } }
    expect(error.message).toContain("no mock for GET /cards of bundle acme/board")
  })

  test("seeded handlers replace one official default and keep the others", async () => {
    const backend = new FakeBackend({
      sessions: [root("hysec_1", "2026-01-01T00:00:00Z")],
      bundleApi: { "hya/multi-agent": { "GET /members": () => ({ members: [{ member: "custom" }] }) } },
    })
    const members = await backend.fetcher(bundleUrl("hya/multi-agent", "/members", "hysec_1"))
    expect(await members.json()).toEqual({ members: [{ member: "custom" }] })
    const steer = await backend.fetcher(bundleUrl("hya/multi-agent", "/steer", "hysec_1"), { method: "POST", body: "{}" })
    expect(await steer.json()).toEqual({ from: "user" })
  })
})

describe("bundle state", () => {
  test("setExtensionState updates the session projection and announces it on the session stream", async () => {
    const backend = new FakeBackend({ sessions: [root("hysec_1", "2026-01-01T00:00:00Z")] })
    const stream = await backend.fetcher(`${base}/v2/sessions/hysec_1/events/stream`)
    backend.setExtensionState("hysec_1", "acme/board", { cards: 3 })
    const session = await (await backend.fetcher(`${base}/v2/sessions/hysec_1`)).json() as SessionInfo
    expect(session.extensions?.["acme/board"]).toEqual({ cards: 3 })
    const frame = await firstFrame(stream)
    expect(frame.event?.extensionEvent).toEqual({ bundle: "acme/board", kind: "state_changed", payload: {} })
  })
})
