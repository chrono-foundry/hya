import { describe, expect, test } from "bun:test"
import { hangStep, httpErrorStep, reasoningStep, startFakeModel, textStep, toolStep, type FakeModel } from "../e2e/fake-model"

async function postSse(fake: FakeModel, path: string, body: unknown = {}, signal?: AbortSignal) {
  const res = await fetch(`${fake.baseUrl}/${path}`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body), ...(signal ? { signal } : {}) })
  const text = await res.text()
  const frames = text.split("\n").filter((l) => l.startsWith("data: ")).map((l) => l.slice(6).trim()).filter((d) => d && d !== "[DONE]").map((d) => JSON.parse(d))
  return { status: res.status, body: text, frames }
}

async function pollUntil(fn: () => number, expected: number, timeoutMs = 2_000) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline && fn() !== expected) await Bun.sleep(5)
  expect(fn()).toBe(expected)
}

describe("fake-model protocol framing, routing, and hang lifecycle", () => {
  test("chat/completions streams text, tool calls, usage, and HTTP errors while recording requests", async () => {
    const fake = await startFakeModel([textStep("hello-e2e-9f3c", { chunkSize: 5 }), toolStep("read", { path: "note.txt" }), httpErrorStep(503)])
    fake.setUsage({ prompt: 12, completion: 7, reasoning: 0 })
    try {
      const first = await postSse(fake, "chat/completions", { messages: [{ role: "user", content: "say hi" }] })
      expect(first.status).toBe(200)
      expect(first.body).toContain("data: [DONE]")
      expect(first.frames.map((f: any) => f.choices?.[0]?.delta?.content ?? "").join("")).toBe("hello-e2e-9f3c")
      expect(first.frames.at(-1)).toMatchObject({ choices: [{ finish_reason: "stop" }], usage: { prompt_tokens: 12, completion_tokens: 7 } })

      const second = await postSse(fake, "chat/completions", { messages: [{ role: "user", content: "read note" }] })
      const toolDeltas = second.frames.flatMap((f: any) => f.choices?.[0]?.delta?.tool_calls ?? [])
      expect(toolDeltas[0]?.function?.name).toBe("read")
      expect(JSON.parse(toolDeltas[1]?.function?.arguments ?? "{}")).toEqual({ path: "note.txt" })
      expect((second.frames.at(-1) as any).choices?.[0]?.finish_reason).toBe("tool_calls")

      const third = await postSse(fake, "chat/completions", { messages: [{ role: "user", content: "fail" }] })
      expect(third.status).toBe(503)
      expect(third.body).toContain("scripted pre-stream failure")
      expect(fake.requests()).toHaveLength(3)
    } finally { await fake.stop() }
  })

  test("responses streams reasoning, answer, length incomplete, and function_call without [DONE]", async () => {
    const fake = await startFakeModel([reasoningStep("weighing options quietly", "reason-e2e-4c1d", { chunkSize: 8 }), textStep("cut short here", { finish: "length" }), toolStep("glob", { pattern: "*.ts" })])
    try {
      const first = await postSse(fake, "responses", { instructions: "system prompt", input: [{ role: "user", content: "think" }] })
      expect(first.body).not.toContain("[DONE]")
      const types = first.frames.map((f: any) => f.type)
      expect(types[0]).toBe("response.output_item.added")
      expect(types.at(-1)).toBe("response.completed")
      expect(first.frames.filter((f: any) => f.type === "response.reasoning_summary_text.delta").map((f: any) => f.delta ?? "").join("")).toBe("weighing options quietly")
      expect(first.frames.filter((f: any) => f.type === "response.output_text.delta").map((f: any) => f.delta ?? "").join("")).toBe("reason-e2e-4c1d")

      const second = await postSse(fake, "responses", { input: [] })
      expect(second.frames.at(-1)).toMatchObject({ type: "response.incomplete", response: { status: "incomplete" } })

      const third = await postSse(fake, "responses", { input: [] })
      expect((third.frames.find((f: any) => f.type === "response.output_item.done") as any)?.item).toMatchObject({
        type: "function_call", name: "glob", arguments: JSON.stringify({ pattern: "*.ts" }),
      })
      expect(fake.requests()).toHaveLength(3)
    } finally { await fake.stop() }
  })

  test("routes by system marker, isolates title requests, and serves GET /v1/models", async () => {
    const fake = await startFakeModel([textStep("shared-reply")])
    fake.route("CHILD_MARKER", [textStep("child-reply")])
    fake.setTitleReply("Generated Title")
    fake.setModelList(["alpha", "beta"])
    try {
      expect((await postSse(fake, "chat/completions", { messages: [{ role: "system", content: "You are a title generator." }] })).body).toContain("Generated Title")
      expect(fake.titleRequests()).toHaveLength(1)
      expect(fake.requests()).toHaveLength(0)

      expect((await postSse(fake, "chat/completions", { messages: [{ role: "system", content: "role: CHILD_MARKER" }] })).body).toContain("child-reply")
      expect(fake.routeRequests("CHILD_MARKER")).toHaveLength(1)
      expect((await postSse(fake, "chat/completions", { messages: [{ role: "system", content: "role: CHILD_MARKER" }] })).body).not.toContain("shared-reply")
      expect((await postSse(fake, "chat/completions", { messages: [{ role: "user", content: "main" }] })).body).toContain("shared-reply")

      const models = await fetch(`${fake.baseUrl}/models`, { headers: { authorization: "Bearer test-key" } })
      expect(models.status).toBe(200)
      expect(((await models.json()) as { data: Array<{ id: string }> }).data.map((m) => m.id)).toEqual(["alpha", "beta"])
      expect(fake.modelListRequests()).toBe(1)
      expect(fake.modelListAuth()).toEqual(["Bearer test-key"])
    } finally { await fake.stop() }
  })

  test("hang lifecycle (timeout, abort cancellation, stop cleanup) on chat/completions and responses", async () => {
    for (const path of ["chat/completions", "responses"] as const) {
      const send = (fake: FakeModel, signal: AbortSignal) => fetch(`${fake.baseUrl}/${path}`, { method: "POST", headers: { "content-type": "application/json" }, body: "{}", signal }).then((r) => r.text())

      const tFake = await startFakeModel([hangStep(1)])
      try { await send(tFake, AbortSignal.timeout(5_000)); expect(tFake.pendingHangs()).toBe(0) } finally { await tFake.stop() }

      const cFake = await startFakeModel([hangStep(), hangStep()])
      const abort = new AbortController()
      const cancelled = send(cFake, abort.signal).catch(() => "cancelled")
      try {
        await pollUntil(() => cFake.pendingHangs(), 1)
        abort.abort()
        expect(await cancelled).toBe("cancelled")
        await pollUntil(() => cFake.pendingHangs(), 0)
        const next = send(cFake, AbortSignal.timeout(5_000))
        await pollUntil(() => cFake.pendingHangs(), 1)
        cFake.release()
        expect(await next).toContain("data: ")
        expect(cFake.pendingHangs()).toBe(0)
      } finally { abort.abort(); cFake.release(); await cFake.stop() }

      const sFake = await startFakeModel([hangStep()])
      const sAbort = new AbortController()
      const pending = send(sFake, sAbort.signal).catch(() => "disconnected")
      let stopping: Promise<void> | undefined
      try {
        await pollUntil(() => sFake.pendingHangs(), 1)
        stopping = sFake.stop()
        await pollUntil(() => sFake.pendingHangs(), 0)
        await stopping
        await pending
      } finally { sAbort.abort(); await (stopping ?? sFake.stop()) }
    }
  })
})
