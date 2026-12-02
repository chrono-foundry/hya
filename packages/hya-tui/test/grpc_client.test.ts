import { expect, test } from "bun:test"
import * as grpc from "@grpc/grpc-js"
import * as protoLoader from "@grpc/proto-loader"
import { readFileSync, readdirSync } from "node:fs"
import { resolve } from "node:path"
import { GrpcHyaClient, resolveGrpcOperation } from "../src/grpc_client"
import { createTurnRunner } from "../src/app/turns"
import { parseArguments } from "../src/cli"
import catalog from "../src/operations.json"
import { HttpError, type MessagePart } from "../src/client"
import { TranscriptOverlay } from "../src/state/overlay"
import { createAppStore } from "../src/state/store"

test("maps a frontend request to the v2 gRPC operation and protobuf fields", () => {
  expect(resolveGrpcOperation("GET", "/v2/sessions/hysec_1/events?sinceSeq=12", undefined, "/work")).toEqual({
    service: "Events",
    method: "ListEvents",
    request: { directory: "/work", session: "hysec_1", sinceSeq: "12" },
    streaming: false,
  })
  expect(resolveGrpcOperation("DELETE", "/v2/bundles/hya%2Fworkspace-files/api/worktrees/%2Ftmp%2Fw?directory=%2Fwork", undefined, "/unused")).toEqual({
    service: "BundleApi", method: "InvokeGlobalBundleApi", streaming: false,
    request: { bundle: "hya/workspace-files", method: "DELETE", path: "/worktrees/%2Ftmp%2Fw", query: { directory: "/work" } },
  })
  expect(resolveGrpcOperation("GET", "/v2/bundles/acme%2Ftools/api/items?tag=alpha&tag=beta&tag=gamma&limit=10", undefined, "/unused")).toEqual({
    service: "BundleApi", method: "InvokeGlobalBundleApi", streaming: false,
    request: { bundle: "acme/tools", method: "GET", path: "/items", query: { tag: "alpha,beta,gamma", limit: "10" } },
  })
  expect(resolveGrpcOperation("GET", "/v2/sessions/hysec_1/bundles/acme%2Ftools/items?filter=a&filter=b", undefined, "/unused")).toEqual({
    service: "BundleApi", method: "InvokeSessionBundleApi", streaming: false,
    request: { bundle: "acme/tools", session: "hysec_1", method: "GET", path: "/items", query: { filter: "a,b" } },
  })
})

test("resolves both trust routes to Project unary methods", () => {
  expect(resolveGrpcOperation("GET", "/v2/projects/trust?path=%2Fwork%20repo", undefined, "")).toMatchObject({
    service: "Project", method: "GetProjectTrust", request: { path: "/work repo" }, streaming: false,
  })
  expect(resolveGrpcOperation("PUT", "/v2/projects/trust", { path: "/work", trust: "limited" }, "")).toMatchObject({
    service: "Project", method: "SetProjectTrust", request: { path: "/work", trust: "limited" }, streaming: false,
  })
})

test("reads workspace files through the gRPC BundleApi envelope", async () => {
  const calls: unknown[] = []
  const client = new GrpcHyaClient("backend:8080", "/work", {
    unary: async (service, method, request) => {
      calls.push([service, method, request])
      if (calls.length > 1) throw { code: grpc.status.NOT_FOUND, details: "no such bundle API" }
      return { status: 200, body: { structValue: { fields: {
        paths: { listValue: { values: [{ stringValue: "src/main.ts" }] } },
      } } } }
    },
    stream: async () => {},
    close: () => {},
  })
  expect(await client.findFiles("**/*.ts", 5)).toEqual(["src/main.ts"])
  expect(await client.findFiles("**/*.ts", 5)).toEqual([])
  expect(await client.readFile("src/main.ts")).toBeUndefined()
  expect(calls).toEqual(Array.from({ length: 2 }, () => ["BundleApi", "InvokeGlobalBundleApi", {
    bundle: "hya/workspace-files", method: "GET", path: "/fs/find",
    query: { directory: "/work", pattern: "**/*.ts", limit: "5" },
  }]))
})

test("selects the gRPC listener without treating it as an HTTP URL", () => {
  expect(parseArguments(["--grpc", "127.0.0.1:22104", "--dir", "/work"])).toEqual({
    grpc: "127.0.0.1:22104", directory: "/work", continue: false,
  })
  expect(() => parseArguments(["--grpc", "127.0.0.1:22104", "--server", "http://127.0.0.1:22103"])).toThrow()
})

test("packaged protobuf filenames and bytes match the server contract (run cargo run -p xtask -- gen-api)", () => {
  const bundled = resolve(import.meta.dir, "../src/proto/hya/v2")
  const contract = resolve(import.meta.dir, "../../../proto/hya/v2")
  const protoFiles = (dir: string) => readdirSync(dir).filter(name => name.endsWith(".proto")).sort()
  const files = protoFiles(contract)
  expect(protoFiles(bundled)).toEqual(files)
  const mismatches = files.filter(name => !readFileSync(resolve(bundled, name)).equals(readFileSync(resolve(contract, name))))
  expect(mismatches).toEqual([])
})

test("every API command maps to a method in the packaged gRPC contract", () => {
  const protoRoot = resolve(import.meta.dir, "../src/proto")
  const protoDir = resolve(protoRoot, "hya/v2")
  const definitions = protoLoader.loadSync(
    readdirSync(protoDir).filter((name) => name.endsWith(".proto")).map((name) => resolve(protoDir, name)),
    { includeDirs: [protoRoot], keepCase: false, longs: String, enums: String, defaults: false },
  )
  for (const row of catalog) {
    const path = row.path.replace(/\{[^}]+\}/g, "example")
    const call = resolveGrpcOperation(row.method, path, undefined, "/work")
    const service = definitions[`hya.v2.${call.service}`] as Record<string, unknown> | undefined
    expect(service?.[call.method], `${row.method} ${row.path} → ${call.service}.${call.method}`).toBeDefined()
    expect(call.streaming).toBe(row.streaming)
  }
})

test("native gRPC bootstraps and applies a streamed part deletion before message finish", async () => {
  const protoRoot = resolve(import.meta.dir, "../../../proto")
  const protoDir = resolve(protoRoot, "hya/v2")
  const definitions = protoLoader.loadSync(
    readdirSync(protoDir).filter((name) => name.endsWith(".proto")).map((name) => resolve(protoDir, name)),
    { includeDirs: [protoRoot], keepCase: false, longs: String, enums: String, defaults: false },
  )
  const message = "msg_1"
  const part = "part_1"
  const session = "hysec_1"
  const frames = [
    { event: { session, seq: "12", messageStarted: { message, role: "ROLE_ASSISTANT" } } },
    { event: { session, partStarted: { message, part, kind: "text" } } },
    { event: { session, partAppended: { message, part, textDelta: "partial reply" } } },
    { event: { session, seq: "13", partDeleted: { message, part } } },
  ]
  const server = new grpc.Server()
  const requests: Record<string, unknown>[] = []
  server.addService(definitions["hya.v2.Process"] as grpc.ServiceDefinition, {
    GetBootstrap(call: grpc.ServerUnaryCall<Record<string, unknown>, unknown>, callback: grpc.sendUnaryData<unknown>) {
      requests.push(call.request)
      callback(null, { location: { version: "grpc-test" }, agents: [], models: [] })
    },
  })
  const rule = { id: "r1", permission: "RULE_PERMISSION_DENY", rule: "Read(.env)", bucket: "deny", projectPath: "/work" }
  server.addService(definitions["hya.v2.Project"] as grpc.ServiceDefinition, {
    GetProjectTrust(call: grpc.ServerUnaryCall<{ path: string }, unknown>, callback: grpc.sendUnaryData<unknown>) {
      callback(null, { canonicalPath: call.request.path, detectedArtifacts: [".hya/config.toml"] })
    },
    SetProjectTrust(call: grpc.ServerUnaryCall<{ path: string; trust: string }, unknown>, callback: grpc.sendUnaryData<unknown>) {
      callback(null, { canonicalPath: call.request.path, trust: call.request.trust })
    },
  })
  server.addService(definitions["hya.v2.Interactions"] as grpc.ServiceDefinition, {
    ListSavedRules(_call: grpc.ServerUnaryCall<unknown, unknown>, callback: grpc.sendUnaryData<unknown>) {
      callback(null, { rules: [rule] })
    },
  })
  server.addService(definitions["hya.v2.Events"] as grpc.ServiceDefinition, {
    StreamSessionEvents(call: grpc.ServerWritableStream<Record<string, unknown>, unknown>) {
      requests.push(call.request)
      for (const frame of frames) call.write(frame)
      call.end()
    },
    StreamGlobalEvents(call: grpc.ServerWritableStream<Record<string, unknown>, unknown>) {
      requests.push(call.request)
      call.write({ event: { session: "hysec_2", catalogUpdated: {} } })
      call.end()
    },
  })
  const port = await new Promise<number>((done, fail) => {
    server.bindAsync("127.0.0.1:0", grpc.ServerCredentials.createInsecure(), (error, boundPort) => {
      if (error) fail(error)
      else done(boundPort)
    })
  })
  const client = new GrpcHyaClient(`127.0.0.1:${port}`, "/work")
  try {
    expect((await client.bootstrap()).location?.version).toBe("grpc-test")
    expect(await client.getProjectTrust("/work")).toEqual({ canonicalPath: "/work", detectedArtifacts: [".hya/config.toml"] })
    expect(await client.setProjectTrust("/work", "all")).toEqual({ canonicalPath: "/work", trust: "all" })
    expect(await client.listSavedRules()).toEqual([rule])
    const overlay = new TranscriptOverlay("11")
    const snapshots: (MessagePart[] | undefined)[] = []
    let opened = false
    await client.streamSession(session, "11", ({ event }) => {
      if (event) {
        overlay.apply(event)
        snapshots.push(overlay.messages()[0]?.parts?.slice())
      }
    }, new AbortController().signal, () => { opened = true })
    expect(opened).toBe(true)
    expect(snapshots.at(-2)).toEqual([{ id: part, text: { text: "partial reply" } }])
    expect(snapshots.at(-1)).toEqual([])
    expect(overlay.lastSeq).toBe("13")
    expect(overlay.messages()[0]?.finish).toBeUndefined()
    const global: unknown[] = []
    await client.streamGlobal((frame) => { global.push(frame) }, new AbortController().signal)
    expect(global).toEqual([{ event: { session: "hysec_2", catalogUpdated: {} } }])
    expect(requests).toEqual([{ directory: "/work" }, { session: "hysec_1", sinceSeq: "11" }, { interactionsOnly: true }])
  } finally {
    client.close()
    server.forceShutdown()
  }
})

for (const errors of [[], [{ bundleId: "acme/tools", message: "bad config" }]]) {
  test(`refreshBundles uses Catalog.RefreshBundles over gRPC (${errors.length})`, async () => {
    const calls: unknown[] = []
    const client = new GrpcHyaClient("backend:8080", "/work", {
      unary: async (service, method, request) => { calls.push([service, method, request]); return { generation: "2", errors } },
      stream: async () => {},
      close: () => {},
    })
    try {
      if (errors.length) await expect(client.refreshBundles()).rejects.toThrow("acme/tools: bad config")
      else await client.refreshBundles()
      expect(calls).toEqual([["Catalog", "RefreshBundles", { directory: "/work" }]])
    } finally { client.close() }
  })
}

test("native gRPC preserves x-hya-error-code metadata so session_busy retries and retains queued prompts while other FAILED_PRECONDITION errors do not", async () => {
  const protoRoot = resolve(import.meta.dir, "../../../proto")
  const protoDir = resolve(protoRoot, "hya/v2")
  const definitions = protoLoader.loadSync(
    readdirSync(protoDir).filter((name) => name.endsWith(".proto")).map((name) => resolve(protoDir, name)),
    { includeDirs: [protoRoot], keepCase: false, longs: String, enums: String, defaults: false },
  )
  let wakeActive = true
  let mode: "busy" | "precondition" = "busy"
  const attempts: string[] = []
  const server = new grpc.Server()
  server.addService(definitions["hya.v2.Turn"] as grpc.ServiceDefinition, {
    CreateTurn(call: grpc.ServerUnaryCall<{ session?: string; prompt?: { text?: string } }, unknown>, callback: grpc.sendUnaryData<unknown>) {
      const text = call.request.prompt?.text ?? ""
      attempts.push(text)
      if (mode === "precondition") {
        const metadata = new grpc.Metadata()
        metadata.set("x-hya-error-code", "failed_precondition")
        callback({
          code: grpc.status.FAILED_PRECONDITION,
          message: "TURN_ALREADY_ACTIVE or project precondition failed",
          metadata,
        })
        return
      }
      if (wakeActive) {
        const metadata = new grpc.Metadata()
        metadata.set("x-hya-error-code", "session_busy")
        callback({
          code: grpc.status.FAILED_PRECONDITION,
          message: "session busy",
          metadata,
        })
        return
      }
      callback(null, { turn: { id: "msg_user_after_wake", state: "TURN_STATE_RUNNING" } })
    },
  })
  const port = await new Promise<number>((done, fail) => {
    server.bindAsync("127.0.0.1:0", grpc.ServerCredentials.createInsecure(), (error, boundPort) => {
      if (error) fail(error)
      else done(boundPort)
    })
  })
  const client = new GrpcHyaClient(`127.0.0.1:${port}`, "/work")
  try {
    const store = createAppStore()
    const session = "hysec_lead"
    store.openSession({ id: session, agent: "hya-main", workdir: "/work", model: { providerId: "fake", modelId: "model" } })
    const delays: number[] = []
    let seq = 0
    const runner = createTurnRunner({
      store,
      client,
      sleep: async (ms) => {
        delays.push(ms)
      },
      backoffMs: [10, 20],
    })
    // 1. Prompt submitted while a lead wake holds the turn lease: retries, stays queued, zero lost text.
    await runner.submit("keep my exact prompt")
    expect(delays).toEqual([10, 20])
    expect(attempts).toEqual(["keep my exact prompt", "keep my exact prompt", "keep my exact prompt"])
    expect(store.state.queued.map((item) => [item.text, item.state])).toEqual([["keep my exact prompt", "queued"]])
    expect(store.state.status).toBe("Session busy · 1 queued prompt waits for the running turn")

    // 2. Wake finishes -> runner drains queued prompt and completes with exact prompt text.
    wakeActive = false
    const emit = (payload: Record<string, unknown>) => {
      const effect = store.applyEvent({ seq: String(++seq), session, ...payload })
      runner.observe(effect)
    }
    emit({ messageStarted: { message: "msg_wake_u", role: "ROLE_USER" } })
    emit({ messageFinished: { message: "msg_wake_u", finish: "FINISH_REASON_STOP" } })
    emit({ messageStarted: { message: "msg_wake_a", role: "ROLE_ASSISTANT" } })
    emit({ messageFinished: { message: "msg_wake_a", finish: "FINISH_REASON_STOP" } })
    await runner.idle()
    expect(attempts).toEqual(["keep my exact prompt", "keep my exact prompt", "keep my exact prompt", "keep my exact prompt"])
    expect(store.state.queued).toEqual([])
    expect(store.state.running).toBe(true)
    expect(store.state.turnId).toBe("msg_user_after_wake")

    // Complete that turn so the runner is idle for the non-busy FAILED_PRECONDITION check.
    emit({ messageStarted: { message: "msg_user_after_wake", role: "ROLE_USER" } })
    emit({ messageFinished: { message: "msg_user_after_wake", finish: "FINISH_REASON_STOP" } })
    emit({ messageStarted: { message: "msg_asst_after_wake", role: "ROLE_ASSISTANT" } })
    emit({ messageFinished: { message: "msg_asst_after_wake", finish: "FINISH_REASON_STOP" } })
    await runner.idle()
    expect(store.state.running).toBe(false)

    // 3. Non-busy FAILED_PRECONDITION error is NOT misclassified as session_busy (no retries, dequeued with error).
    mode = "precondition"
    delays.length = 0
    attempts.length = 0
    await runner.submit("do not retry me")
    expect(attempts).toEqual(["do not retry me"])
    expect(delays).toEqual([])
    expect(store.state.queued).toEqual([])
    expect(store.state.status).toContain("failed_precondition:")

    // Direct request also surfaces exact wire code in HttpError.detail.
    let caught: unknown
    try {
      await client.createTurn(session, "direct check")
    } catch (error) {
      caught = error
    }
    expect(caught).toBeInstanceOf(HttpError)
    expect((caught as HttpError).status).toBe(409)
    expect((caught as HttpError).detail).toBe("failed_precondition: TURN_ALREADY_ACTIVE or project precondition failed")
  } finally {
    client.close()
    server.forceShutdown()
  }
})
