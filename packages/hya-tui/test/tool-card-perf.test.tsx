import { afterAll, afterEach, expect, test } from "bun:test"
import { createHash } from "node:crypto"
import { mkdtempSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { createMemo, createRoot, createSignal } from "solid-js"
import { ExtensionManager, extensionManager, type ToolCallInput } from "../src/extensions/manager"
import type { ChildProcess, Spawn } from "../src/extensions/hostChannel"
import { locateSdk } from "../src/extensions/install"
import { builtinTuiCatalogEntry, renderApp, type RenderedApp } from "./support/appHarness"

const temp = mkdtempSync(join(tmpdir(), "hya-tui-tool-perf-"))
afterAll(() => rmSync(temp, { recursive: true, force: true }))

let app: RenderedApp | undefined
afterEach(async () => {
  await app?.dispose()
  app = undefined
  await extensionManager.reset()
  extensionManager.configure({ spawn: undefined })
})

const sha = (text: string) => createHash("sha256").update(text).digest("hex")
const local = { enabled: () => undefined, remote: false, trusted: () => undefined }

function catalogRow(id: string, files: Record<string, string>, permissions: string[], entry = "tui/main.ts") {
  return {
    bundleId: id,
    bundleVersion: "1.0.0",
    preparedDigest: sha(`${id}:${JSON.stringify(files)}`),
    apiVersion: 2,
    entry,
    sdk: "2.1.0",
    permissions,
    files: Object.entries(files).map(([path, content]) => ({ path, sha256: sha(content), content })),
  }
}

interface RecordedRpc {
  readonly method: string
  readonly params: Record<string, unknown>
}

interface MockHostController {
  readonly spawn: Spawn
  readonly rpcs: RecordedRpc[]
  readonly renderRpcs: RecordedRpc[]
  readonly contextRpcs: RecordedRpc[]
  /** Hold all `tui/render` replies for tool renderers until `releaseNextRender()` or `releaseAllRenders()` is called. */
  holdToolRenders: boolean
  readonly pendingRenders: { readonly input: ToolCallInput; readonly release: () => void }[]
  releaseNextRender(): void
  releaseAllRenders(): void
}

/**
 * In-memory deterministic extension host speaking the exact JSON-RPC wire
 * protocol of `HostChannel` — zero sleeps, exact RPC counting, controllable
 * render latency for testing streaming flicker, context isolation, and LRU.
 */
function createMockHost(): MockHostController {
  const rpcs: RecordedRpc[] = []
  const renderRpcs: RecordedRpc[] = []
  const contextRpcs: RecordedRpc[] = []
  const pendingRenders: { readonly input: ToolCallInput; readonly release: () => void }[] = []

  const controller: MockHostController = {
    rpcs,
    renderRpcs,
    contextRpcs,
    holdToolRenders: false,
    pendingRenders,
    releaseNextRender() {
      pendingRenders.shift()?.release()
    },
    releaseAllRenders() {
      while (pendingRenders.length) pendingRenders.shift()?.release()
    },
    spawn: (): ChildProcess => {
      const encoder = new TextEncoder()
      const chunks: Uint8Array[] = []
      let notify: (() => void) | undefined
      let closed = false
      const { promise: exited, resolve: resolveExit } = Promise.withResolvers<number>()
      let buffer = ""

      const emit = (frame: object) => {
        if (closed) return
        chunks.push(encoder.encode(`${JSON.stringify(frame)}\n`))
        notify?.()
        notify = undefined
      }

      const handleLine = (line: string) => {
        const msg = JSON.parse(line) as { id: number; method: string; params: Record<string, unknown> }
        if (msg.method === "host/load" || msg.method === "host/unload") {
          emit({ jsonrpc: "2.0", id: msg.id, result: { ok: true } })
          return
        }
        if (msg.method !== "ext/call") {
          emit({ jsonrpc: "2.0", id: msg.id, result: {} })
          return
        }
        const req = msg.params.request as { id: number; method: string; params: Record<string, unknown> }
        rpcs.push({ method: req.method, params: req.params })
        const reply = (result: unknown) => {
          emit({ jsonrpc: "2.0", id: msg.id, result: { response: { jsonrpc: "2.0", id: req.id, result } } })
        }

        switch (req.method) {
          case "tui/initialize":
            reply({ api_version: 2, sdk_version: "2.1.0" })
            return
          case "tui/activate":
            reply({
              contributions: {
                panels: [{ id: "side", title: "Side", placement: "sidebar" }],
                panes: [],
                commands: [],
                status_items: [{ id: "branch", label: "Branch", priority: 3 }],
                renderers: [{ id: "custom-card", target: "tool_call", mode: "replace", priority: 10, tools: ["task"] }],
                formatters: [],
                interceptors: [],
              },
            })
            return
          case "tui/context":
            contextRpcs.push({ method: req.method, params: req.params })
            // Always return invalidate: true just like multi-agent and workflow do.
            reply({ invalidate: true })
            return
          case "tui/render": {
            renderRpcs.push({ method: req.method, params: req.params })
            const surface = req.params.surface as { kind: string; id: string }
            if (surface.kind === "renderer") {
              const input = req.params.input as ToolCallInput
              const args = (input.input ?? {}) as Record<string, unknown>
              const label = typeof args.description === "string" ? args.description : input.summary
              const finish = () => reply({
                root: { kind: "text", text: `CUSTOM_BODY:${label}:${input.status}` },
                card: { summary: `CUSTOM_SUMMARY:${label}`, statusChip: input.status, expandedByDefault: true },
              })
              if (controller.holdToolRenders) {
                pendingRenders.push({ input, release: finish })
              } else {
                finish()
              }
              return
            }
            if (surface.kind === "status") {
              reply({ root: { kind: "text", text: "ok" } })
              return
            }
            reply({ root: { kind: "text", text: "panel-ok" } })
            return
          }
          case "tui/shutdown":
            reply(null)
            return
          default:
            reply({})
        }
      }

      const stdout: AsyncIterable<Uint8Array> = {
        [Symbol.asyncIterator]: () => ({
          async next() {
            while (chunks.length === 0 && !closed) {
              await new Promise<void>((resolve) => { notify = resolve })
            }
            const value = chunks.shift()
            return value ? { value, done: false } : { value: undefined, done: true }
          },
        }),
      }
      const stderr: AsyncIterable<Uint8Array> = {
        [Symbol.asyncIterator]: () => ({
          async next() { return { value: undefined, done: true } },
        }),
      }
      return {
        stdin: {
          write(chunk: string) {
            buffer += chunk
            let idx = buffer.indexOf("\n")
            while (idx >= 0) {
              const line = buffer.slice(0, idx).trim()
              buffer = buffer.slice(idx + 1)
              if (line) handleLine(line)
              idx = buffer.indexOf("\n")
            }
          },
          end() {
            closed = true
            notify?.()
            resolveExit(0)
          },
        },
        stdout,
        stderr,
        exited,
        kill() {
          closed = true
          notify?.()
          resolveExit(0)
        },
      }
    },
  }
  return controller
}

async function flushMicrotasks(rounds = 6): Promise<void> {
  for (let i = 0; i < rounds; i++) await Promise.resolve()
}

async function waitForCondition(check: () => boolean, what: string, timeoutMs = 5_000): Promise<void> {
  const deadline = Date.now() + timeoutMs
  while (!check()) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`)
    await Bun.sleep(5)
  }
}

test("streaming deltas into a custom-rendered tool call keep the previous custom card visible with zero fallback flicker (Tier-1 testRender)", async () => {
  const mock = createMockHost()
  const extCatalog = catalogRow("acme/task-ui", { "tui/main.ts": "export default { activate() {} }" }, [
    "tui.render", "tui.panel", "tui.status_item", "tui.transcript.read",
  ])

  app = await renderApp({
    width: 100,
    height: 30,
    loadExtensions: false,
    seed: {
      sessions: [{ id: "hysec_root", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", kind: "SESSION_KIND_PROJECT" }],
      messages: {
        hysec_root: [{
          id: "m1",
          role: "ROLE_ASSISTANT",
          parts: [{
            id: "call_stream_1",
            toolCall: {
              tool: "task",
              state: "TOOL_EXECUTION_STATE_RUNNING",
              inputJson: JSON.stringify({ description: "step-1" }),
            },
          }],
        }],
      },
    },
  })

  extensionManager.configure({ cacheRoot: join(temp, "flicker-cache"), sdk: locateSdk()!, sandbox: "disabled", spawn: mock.spawn })
  await extensionManager.load([extCatalog], local)

  // Wait for initial custom card to render.
  await app.waitForText("CUSTOM_SUMMARY:step-1")
  await app.waitForText("CUSTOM_BODY:step-1:running")

  // Hold subsequent tool renders in flight to simulate async IPC latency while SSE deltas stream in!
  mock.holdToolRenders = true

  // Delta 2 arrives: custom card from step-1 MUST remain visible — NEVER flash back to raw JSON `{"description":"step-2"}`!
  app.store.setMessages("hysec_root", [{
    id: "m1",
    role: "ROLE_ASSISTANT",
    parts: [{
      id: "call_stream_1",
      toolCall: {
        tool: "task",
        state: "TOOL_EXECUTION_STATE_RUNNING",
        inputJson: JSON.stringify({ description: "step-2" }),
      },
    }],
  }])
  await app.render()
  await flushMicrotasks()

  expect(app.find("CUSTOM_SUMMARY:step-1")).not.toBeNull()
  expect(app.find('"description":"step-2"')).toBeNull()
  expect(mock.pendingRenders).toHaveLength(1)

  // Delta 3 arrives WHILE delta 2's IPC render is STILL in flight!
  app.store.setMessages("hysec_root", [{
    id: "m1",
    role: "ROLE_ASSISTANT",
    parts: [{
      id: "call_stream_1",
      toolCall: {
        tool: "task",
        state: "TOOL_EXECUTION_STATE_OK",
        inputJson: JSON.stringify({ description: "step-3" }),
        outputJson: JSON.stringify({ output: "all done" }),
      },
    }],
  }])
  await app.render()
  await flushMicrotasks()

  // Still showing step-1 custom card, zero fallback to raw JSON!
  expect(app.find("CUSTOM_SUMMARY:step-1")).not.toBeNull()
  expect(app.find('"description":"step-3"')).toBeNull()
  expect(app.find("all done")).toBeNull()

  // Release delta 2's IPC reply -> step-2 becomes visible AND follow-up IPC for delta 3 is queued!
  mock.releaseNextRender()
  await app.waitForText("CUSTOM_SUMMARY:step-2")
  expect(app.find('"description":"step-3"')).toBeNull()
  await waitForCondition(() => mock.pendingRenders.length === 1, "delta 3 follow-up render queued")

  // Release delta 3 -> final completed custom card renders cleanly!
  mock.releaseNextRender()
  await app.waitForText("CUSTOM_SUMMARY:step-3")
  await app.waitForText("CUSTOM_BODY:step-3:completed")
  expect(app.find('"description":"step-3"')).toBeNull()
})

test("real multi-agent task card streams deltas without flashing raw JSON", async () => {
  app = await renderApp({
    width: 100,
    height: 30,
    loadExtensions: true,
    seed: {
      sessions: [{ id: "hysec_root", agent: "hya-main", workdir: "/workspace", projectId: "prj_work", kind: "SESSION_KIND_PROJECT" }],
      messages: {
        hysec_root: [{
          id: "m1",
          role: "ROLE_ASSISTANT",
          parts: [{
            id: "p_task",
            toolCall: {
              tool: "task",
              state: "TOOL_EXECUTION_STATE_RUNNING",
              inputJson: JSON.stringify({ description: "scan crates", subagent_type: "hya-scout" }),
            },
          }],
        }],
      },
      tuiExtensions: [builtinTuiCatalogEntry("multi-agent")],
    },
  })

  await app.waitForText("hya-scout · scan crates")
  app.store.setMessages("hysec_root", [{
    id: "m1",
    role: "ROLE_ASSISTANT",
    parts: [{
      id: "p_task",
      toolCall: {
        tool: "task",
        state: "TOOL_EXECUTION_STATE_OK",
        inputJson: JSON.stringify({ description: "scan crates complete", subagent_type: "hya-scout" }),
        outputJson: JSON.stringify({ child_session_id: "hysec_child_1" }),
      },
    }],
  }])
  await app.render()
  // Immediately after delta (before IPC finishes), raw JSON must NOT appear!
  expect(app.find('"subagent_type":"hya-scout"')).toBeNull()
  await app.waitForText("hya-scout · scan crates complete")
  await app.waitForText("click to view · /open hysec_child_1")
})

test("10 ticks of pushContext trigger ZERO tui/render RPCs for already-completed tool cards", async () => {
  const mock = createMockHost()
  const ext = new ExtensionManager({
    cacheRoot: join(temp, "context-ticks-cache"),
    sdk: locateSdk()!,
    sandbox: "disabled",
    spawn: mock.spawn,
    contextIntervalMs: 1,
  })
  const row = catalogRow("acme/pure-cards", { "tui/main.ts": "export default { activate() {} }" }, [
    "tui.render", "tui.panel", "tui.status_item", "tui.transcript.read", "workspace.git.read",
  ])
  await ext.load([row], local)

  const cards: ToolCallInput[] = Array.from({ length: 5 }, (_, i) => ({
    id: `done_${i}`,
    tool: "task",
    status: "completed",
    summary: `task ${i}`,
    input: { description: `completed-${i}` },
  }))

  // Initial render of all 5 completed tool cards: 5 renderer RPCs.
  for (const card of cards) ext.toolCall(card)
  await waitForCondition(() => cards.every((card) => ext.toolCall(card).card?.summary === `CUSTOM_SUMMARY:completed-${card.id.split("_")[1]}`), "initial 5 cards cached")
  const toolRenderCount = () => mock.renderRpcs.filter((rpc) => (rpc.params.surface as { kind: string }).kind === "renderer").length
  expect(toolRenderCount()).toBe(5)

  // Push 10 distinct ExtensionContext updates (each returning invalidate: true from tui/context).
  for (let tick = 1; tick <= 10; tick++) {
    ext.setContext({
      terminal: { columns: 120, rows: 40 },
      git: { branch: `branch-${tick}`, dirty: tick, ahead: 0, behind: 0 },
    })
    await waitForCondition(() => mock.contextRpcs.length >= tick, `context push tick ${tick}`)
    // Re-read all 5 completed tool cards on every tick: MUST hit cache with ZERO new tui/render RPCs!
    for (const card of cards) {
      const trees = ext.toolCall(card)
      expect(trees.card?.summary).toStartWith("CUSTOM_SUMMARY:completed-")
    }
  }

  expect(mock.contextRpcs.length).toBe(10)
  expect(toolRenderCount()).toBe(5)
  await ext.stopAll()
})

test("per-slot reactivity: IPC completion for card A does not re-run mounted Solid memo for card B", async () => {
  const mock = createMockHost()
  mock.holdToolRenders = true
  const ext = new ExtensionManager({
    cacheRoot: join(temp, "slot-reactivity-cache"),
    sdk: locateSdk()!,
    sandbox: "disabled",
    spawn: mock.spawn,
  })
  const row = catalogRow("acme/narrow-react", { "tui/main.ts": "export default { activate() {} }" }, [
    "tui.render", "tui.transcript.read",
  ])
  await ext.load([row], local)

  let runsA = 0
  let runsB = 0
  const [inputA, setInputA] = createSignal<ToolCallInput>({ id: "card_A", tool: "task", status: "running", summary: "A", input: { description: "A1" } })
  const [inputB] = createSignal<ToolCallInput>({ id: "card_B", tool: "task", status: "completed", summary: "B", input: { description: "B1" } })

  let dispose!: () => void
  let memoA!: () => ReturnType<ExtensionManager["toolCall"]>
  let memoB!: () => ReturnType<ExtensionManager["toolCall"]>

  createRoot((cleanup) => {
    dispose = cleanup
    ext.retainToolSlot("card_A")
    ext.retainToolSlot("card_B")
    memoA = createMemo(() => { runsA += 1; return ext.toolCall(inputA()) })
    memoB = createMemo(() => { runsB += 1; return ext.toolCall(inputB()) })
    memoA()
    memoB()
  })

  expect(runsA).toBe(1)
  expect(runsB).toBe(1)
  await waitForCondition(() => mock.pendingRenders.length === 2, "both renders queued")

  // Release both initial renders.
  mock.releaseAllRenders()
  await waitForCondition(() => memoA().card?.summary === "CUSTOM_SUMMARY:A1" && memoB().card?.summary === "CUSTOM_SUMMARY:B1", "both initial cards rendered")
  const runsBAfterInit = runsB

  // Stream 3 updates to card A — card B's memo MUST NOT re-run even once!
  for (let i = 2; i <= 4; i++) {
    setInputA({ id: "card_A", tool: "task", status: "running", summary: `A${i}`, input: { description: `A${i}` } })
    memoA()
    await waitForCondition(() => mock.pendingRenders.length === 1, `render A${i}`)
    mock.releaseNextRender()
    await waitForCondition(() => memoA().card?.summary === `CUSTOM_SUMMARY:A${i}`, `card A${i} updated`)
  }

  expect(runsB).toBe(runsBAfterInit)
  ext.releaseToolSlot("card_A")
  ext.releaseToolSlot("card_B")
  dispose()
  await ext.stopAll()
})

test("bounded LRU eviction caps tool card cache without wiping active/recently-used cards", async () => {
  const mock = createMockHost()
  const ext = new ExtensionManager({
    cacheRoot: join(temp, "lru-cache"),
    sdk: locateSdk()!,
    sandbox: "disabled",
    spawn: mock.spawn,
    maxCachedSurfaces: 3,
  })
  const row = catalogRow("acme/lru-cards", { "tui/main.ts": "export default { activate() {} }" }, [
    "tui.render", "tui.transcript.read",
  ])
  await ext.load([row], local)

  const makeCard = (id: string): ToolCallInput => ({
    id,
    tool: "task",
    status: "completed",
    summary: id,
    input: { description: id },
  })
  const c1 = makeCard("c1")
  const c2 = makeCard("c2")
  const c3 = makeCard("c3")
  const c4 = makeCard("c4")

  const toolRenderCount = () => mock.renderRpcs.filter((rpc) => (rpc.params.surface as { kind: string }).kind === "renderer").length

  // Fill cache to capacity (3): c1 (oldest), c2, c3 (newest).
  for (const card of [c1, c2, c3]) {
    ext.toolCall(card)
    await waitForCondition(() => ext.toolCall(card).card?.summary === `CUSTOM_SUMMARY:${card.id}`, `${card.id} cached`)
  }
  expect(toolRenderCount()).toBe(3)

  // Touch c1 so it becomes MRU; now LRU order is c2 (oldest), c3, c1 (newest).
  expect(ext.toolCall(c1).card?.summary).toBe("CUSTOM_SUMMARY:c1")
  expect(toolRenderCount()).toBe(3)

  // Insert c4 -> MUST evict ONLY c2 (LRU), keeping c1, c3, c4 cached!
  ext.toolCall(c4)
  await waitForCondition(() => ext.toolCall(c4).card?.summary === "CUSTOM_SUMMARY:c4", "c4 cached")
  expect(toolRenderCount()).toBe(4)

  // Re-reading active cards c1, c3, c4 triggers ZERO additional tui/render RPCs!
  expect(ext.toolCall(c1).card?.summary).toBe("CUSTOM_SUMMARY:c1")
  expect(ext.toolCall(c3).card?.summary).toBe("CUSTOM_SUMMARY:c3")
  expect(ext.toolCall(c4).card?.summary).toBe("CUSTOM_SUMMARY:c4")
  expect(toolRenderCount()).toBe(4)

  // Re-reading evicted card c2 triggers a fresh render (proving cap was enforced).
  expect(ext.toolCall(c2).card).toBeUndefined()
  await waitForCondition(() => toolRenderCount() === 5, "evicted c2 re-rendered")
  await ext.stopAll()
})
