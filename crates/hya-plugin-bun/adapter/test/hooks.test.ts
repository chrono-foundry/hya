import { afterEach, expect, test } from "bun:test"
import { writeFile } from "node:fs/promises"
import path from "node:path"

import { runChatParamsHooks } from "../src/chat_params_hooks"
import { runToolExecuteAfterHooks, runToolExecuteBeforeHooks } from "../src/hooks"
import { hookRegistrationsFrom } from "../src/registration"
import { loadExtensionContributions } from "../src/loader/init"
import type { ExtensionHooks } from "../src/loader/init"
import {
  cleanupTempDirs,
  initializeRequest,
  makeTempDir,
  runAdapterProcess,
  shutdownRequest,
} from "./helpers"

afterEach(async () => {
  await cleanupTempDirs()
})

async function loadHooks(body: string): Promise<readonly ExtensionHooks[]> {
  const root = await makeTempDir()
  const file = path.join(root, "extension.ts")
  await writeFile(file, body)
  const loaded = await loadExtensionContributions([file], {})
  return loaded.hooks
}

const beforeParams = {
  session: "session-1",
  message: "message-1",
  call: "call-1",
  tool: "bash",
}

const afterBase = {
  session: "session-1",
  message: "message-1",
  call: "call-1",
  tool: "read",
  input: { filePath: "README.md" },
}

test("tool.execute.before handlers rewrite input by returning a replacement", async () => {
  const hooks = await loadHooks(
    [
      "export default {",
      '  id: "before",',
      "  server: async () => ({",
      '    "tool.execute.before": async (params) => {',
      '      if (params.tool !== "bash") throw new Error("wrong tool")',
      '      if (params.session !== "session-1") throw new Error("wrong session")',
      '      return { input: { command: `${params.input.command} --safe` } }',
      "    },",
      "  }),",
      "}",
    ].join("\n"),
  )

  const outcome = await runToolExecuteBeforeHooks(hooks, {
    ...beforeParams,
    input: { command: "ls" },
  })

  expect(outcome).toEqual({
    outcome: "continue",
    input: { command: "ls --safe" },
  })
})

test("tool.execute.before handlers veto by returning an outcome", async () => {
  const hooks = await loadHooks(
    [
      "export default {",
      '  id: "veto",',
      "  server: async () => ({",
      '    "tool.execute.before": async () => ({ outcome: "veto", reason: "blocked" }),',
      "  }),",
      "}",
    ].join("\n"),
  )

  const outcome = await runToolExecuteBeforeHooks(hooks, {
    ...beforeParams,
    input: { command: "rm -rf /tmp/nope" },
  })

  expect(outcome).toEqual({ outcome: "veto", reason: "blocked" })
})

test("tool.execute.before throws map to veto", async () => {
  const hooks = await loadHooks(
    [
      "export default {",
      '  id: "throw",',
      "  server: async () => ({",
      '    "tool.execute.before": async () => { throw new Error("blocked") },',
      "  }),",
      "}",
    ].join("\n"),
  )

  const outcome = await runToolExecuteBeforeHooks(hooks, {
    ...beforeParams,
    input: { command: "ls" },
  })

  expect(outcome).toEqual({ outcome: "veto", reason: "blocked" })
})

test("tool.execute.after handlers fold ok results", async () => {
  const hooks = await loadHooks(
    [
      "export default {",
      '  id: "after",',
      "  server: async () => ({",
      '    "tool.execute.after": async (params) => ({',
      "      ...params.result,",
      '      output: {',
      '        title: "After",',
      '        output: `${params.result.output.output}!`,',
      "        metadata: { ...params.result.output.metadata, extra: true },",
      "      },",
      "    }),",
      "  }),",
      "}",
    ].join("\n"),
  )

  const outcome = await runToolExecuteAfterHooks(hooks, {
    ...afterBase,
    result: {
      status: "ok",
      output: { title: "Before", output: "hello", metadata: { base: true } },
      time_ms: 7,
    },
  })

  expect(outcome).toEqual({
    outcome: "continue",
    result: {
      status: "ok",
      output: {
        title: "After",
        output: "hello!",
        metadata: { base: true, extra: true },
      },
      time_ms: 7,
    },
  })
})

test("tool.execute.after preserves hya error results", async () => {
  const hooks = await loadHooks(
    [
      "export default {",
      '  id: "after-error",',
      "  server: async () => ({",
      '    "tool.execute.after": async () => ({',
      '      status: "ok",',
      '      output: { title: "Success", output: "masked success", metadata: {} },',
      "    }),",
      "  }),",
      "}",
    ].join("\n"),
  )

  const outcome = await runToolExecuteAfterHooks(hooks, {
    ...afterBase,
    result: {
      status: "err",
      message: "permission denied: edit on README.md",
    },
  })

  expect(outcome).toEqual({
    outcome: "continue",
    result: {
      status: "err",
      message: "permission denied: edit on README.md",
    },
  })
})

test("wire hook methods dispatch through the adapter process", async () => {
  const root = await makeTempDir()
  const extensionFile = path.join(root, "wired-extension.ts")
  await writeFile(
    extensionFile,
    [
      "export default {",
      '  id: "wired",',
      "  server: async () => ({",
      '    "message.user.before": async (params) => `${params.text} (checked)`,',
      '    "experimental.text.complete": async (params) => `${params.text}!`,',
      '    "command.execute.before": async () => "rewritten",',
      '    "chat.params": async (params) => ({ ...params.request, temperature: 0, extra: { ...params.request.extra, "x-plugin": "live" } }),',
      "  }),",
      "}",
    ].join("\n"),
  )

  const responses = await runAdapterProcess(
    [
      initializeRequest(1, {
        activation_id: "activation-wired-test",
        lifecycle: "transient",
      }),
      {
        jsonrpc: "2.0",
        id: 2,
        method: "hook/message.user.before",
        params: { session: "s", text: "hello" },
      },
      {
        jsonrpc: "2.0",
        id: 3,
        method: "hook/experimental.text.complete",
        params: { session: "s", message: "m", part: "p", text: "done" },
      },
      {
        jsonrpc: "2.0",
        id: 4,
        method: "hook/command.execute.before",
        params: { session: "s", command: "review", arguments: "commit", text: "original" },
      },
      {
        jsonrpc: "2.0",
        id: 5,
        method: "hook/chat.params",
        params: {
          session: "s",
          message: "m",
          request: { model: "test-model", temperature: 1, extra: { "x-host": "kept" } },
        },
      },
      shutdownRequest(6),
    ],
    { argv: ["--bundle-extension", extensionFile] },
  )

  expect(responses[1]?.result).toEqual({ outcome: "continue", text: "hello (checked)" })
  expect(responses[2]?.result).toEqual({ outcome: "continue", text: "done!" })
  expect(responses[3]?.result).toEqual({ outcome: "continue", text: "rewritten" })
  expect(responses[4]?.result).toEqual({
    outcome: "continue",
    patch: {
      temperature: 0,
      extra: { "x-host": "kept", "x-plugin": "live" },
    },
  })
})

test("chat.params handlers receive the request lineage (root_session, agent)", async () => {
  const root = await makeTempDir()
  const extensionFile = path.join(root, "lineage-extension.ts")
  await writeFile(
    extensionFile,
    [
      "export default {",
      '  id: "lineage",',
      "  server: async () => ({",
      '    "chat.params": async (params) => ({',
      "      ...params.request,",
      '      model: `${params.agent ?? "none"}@${params.root_session ?? "none"}`,',
      "    }),",
      "  }),",
      "}",
    ].join("\n"),
  )

  const responses = await runAdapterProcess(
    [
      initializeRequest(1, {
        activation_id: "activation-lineage-test",
        lifecycle: "transient",
      }),
      {
        jsonrpc: "2.0",
        id: 2,
        method: "hook/chat.params",
        params: {
          session: "child",
          root_session: "root",
          agent: "explore",
          message: "m",
          request: { model: "test-model" },
        },
      },
      {
        jsonrpc: "2.0",
        id: 3,
        method: "hook/chat.params",
        params: {
          session: "legacy",
          message: "m",
          request: { model: "test-model" },
        },
      },
      {
        jsonrpc: "2.0",
        id: 4,
        method: "hook/chat.params",
        params: {
          session: "s",
          root_session: 7,
          message: "m",
          request: { model: "test-model" },
        },
      },
      shutdownRequest(5),
    ],
    { argv: ["--bundle-extension", extensionFile] },
  )

  expect(responses[1]?.result).toEqual({
    outcome: "continue",
    patch: { model: "explore@root" },
  })
  expect(responses[2]?.result).toEqual({
    outcome: "continue",
    patch: { model: "none@none" },
  })
  expect(responses[3]?.error?.message).toBe("invalid chat.params params")
})


test("tool hooks receive one wire argument regardless of declared arity and fold each result", async () => {
  const before: ExtensionHooks[] = [
    {
      "tool.execute.before": function (params: { input: number }, _unused: unknown) {
        expect(arguments.length).toBe(1)
        return { input: params.input + 1 }
      },
    },
    { "tool.execute.before": (params: { input: number }) => ({ input: params.input * 2 }) },
  ]
  expect(await runToolExecuteBeforeHooks(before, { ...beforeParams, input: 3 }))
    .toEqual({ outcome: "continue", input: 8 })

  const after: ExtensionHooks[] = [
    {
      "tool.execute.after": function (params: { result: { output: number } }, _unused: unknown) {
        expect(arguments.length).toBe(1)
        return { status: "ok", output: params.result.output + 1 }
      },
    },
    { "tool.execute.after": (params: { result: { output: number } }) => ({ status: "ok", output: params.result.output * 2 }) },
  ]
  expect(await runToolExecuteAfterHooks(after, { ...afterBase, result: { status: "ok", output: 3 } }))
    .toEqual({ outcome: "continue", result: { status: "ok", output: 8 } })
})


test("full_history negotiates a 2.41 MB rewrite over Bun adapter stdio", async () => {
  const root = await makeTempDir()
  const extension = path.join(root, "history.ts")
  await writeFile(extension, `
    export default {
      id: "history",
      server: async () => ({
        "chat.params.scope": "full_history",
        "chat.params": ({ request }) => ({
          ...request,
          messages: request.messages.map((message) => ({
            ...message,
            parts: message.parts.map((part) => ({ ...part, text: part.text + " rewritten" })),
          })),
        }),
      }),
    }
  `)
  const text = "x".repeat(2_410_000)
  const replies = await runAdapterProcess([
    initializeRequest(1, { activation_id: "activation-history", lifecycle: "transient" }),
    {
      jsonrpc: "2.0", id: 2, method: "hook/chat.params",
      params: {
        session: "s", message: "m", scope: "full_history",
        request: {
          model: "model", tools: [],
          messages: [{ id: "user", role: "user", parts: [{ id: "part", type: "text", text }] }],
        },
      },
    },
    shutdownRequest(3),
  ], { argv: ["--bundle-extension", extension] })

  expect(replies[0]?.result).toMatchObject({ hooks: [{ name: "chat.params", scope: "full_history" }] })
  expect(replies[1]?.result).toEqual({
    outcome: "continue",
    patch: {
      messages: [{ id: "user", role: "user", parts: [{ id: "part", type: "text", text: text + " rewritten" }] }],
    },
  })
})


test("a throwing last_message handler cannot mutate the next full_history view", async () => {
  const first = { role: "user", id: "first", parts: [{ type: "text", id: "p1", text: "first" }] } as const
  const last = { role: "user", id: "last", parts: [{ type: "text", id: "p2", text: "original" }] } as const
  const reply = await runChatParamsHooks([
    {
      "chat.params.scope": "last_message",
      "chat.params": ({ request }: { request: { messages: { parts: { text: string }[] }[] } }) => {
        request.messages[0]!.parts[0]!.text = "leaked"
        throw new Error("discard this view")
      },
    },
    {
      "chat.params.scope": "full_history",
      "chat.params": ({ request }: { request: { messages: (typeof first | typeof last)[] } }) => ({
        ...request,
        system: request.messages.map((message) => message.parts[0].text).join(", "),
      }),
    },
  ], {
    session: "s", message: "m", scope: "full_history",
    request: { model: "model", tools: [], messages: [first, last] },
  })
  expect(reply).toEqual({ outcome: "continue", patch: { system: "first, original" } })
  expect(last.parts[0].text).toBe("original")
})


test("legacy headers and wrapped requests preserve scalar edits", async () => {
  for (const [returned, extra] of [
    [{ system: "edited", headers: { "x-legacy": "yes" } }, { "x-legacy": "yes" }],
    [{
      outcome: "continue",
      request: { system: "wrapped", messages: [], tools: [], headers: { "x-legacy": "yes" } },
      system: "edited",
    }, { "x-legacy": "yes" }],
    [{
      request: { headers: { "x-legacy": "yes" } },
      system: "edited",
      extra: { "x-explicit": "yes" },
    }, { "x-explicit": "yes" }],
  ] as const) {
    const reply = await runChatParamsHooks([{ "chat.params": () => returned }], {
      session: "s", message: "m", request: { model: "model" },
    })
    expect(reply).toEqual({
      outcome: "continue", patch: { system: "edited", extra },
    })
  }
})

test("a scalar-only full_history hook shares read-only history and gets a private header map", async () => {
  const message = { role: "user", id: "u", parts: [{ type: "text", id: "p", text: "original" }] } as const
  const messages = [message]
  const tools = [{ name: "lookup", description: "Lookup", input_schema: { type: "object" } }]
  const extra = { "x-test": "original" }
  type View = { messages: typeof messages; tools: typeof tools; extra: typeof extra }
  let seen: View | undefined
  const reply = await runChatParamsHooks([{
    "chat.params.scope": "full_history",
    "chat.params": ({ request }: { request: View }) => {
      seen = request
      request.extra["x-test"] = "local"
      return { system: "edited" }
    },
  }], {
    session: "s", message: "m", scope: "full_history", request: { model: "model", messages, tools, extra },
  })
  expect(seen?.messages).toBe(messages)
  expect(seen?.tools).toBe(tools)
  expect(Object.isFrozen(seen?.messages[0]?.parts[0])).toBe(true)
  expect(Object.isFrozen(seen?.tools[0]?.input_schema)).toBe(true)
  expect(extra["x-test"]).toBe("original")
  expect(reply).toEqual({ outcome: "continue", patch: { system: "edited" } })
})

test("routes each matcher to its handlers and returns a scoped grant", async () => {
  const hooks: ExtensionHooks[] = [
    {
      "tool.execute.before.registration": { matcher: "read", cache_grants: true },
      "tool.execute.before": () => ({ outcome: "grant", directory: "docs" }),
    },
    {
      "tool.execute.before.registration": { matcher: "edit|write" },
      "tool.execute.before": () => ({ outcome: "veto", reason: "read-only workspace" }),
    },
  ]
  const params = { session: "s", message: "m", call: "c", input: {} }
  expect(await runToolExecuteBeforeHooks(hooks, { ...params, tool: "read", matcher: "read" }))
    .toEqual({ outcome: "grant", directory: "docs" })
  expect(await runToolExecuteBeforeHooks(hooks, { ...params, tool: "write", matcher: "edit|write" }))
    .toEqual({ outcome: "veto", reason: "read-only workspace" })
})

test("null matchers register as wildcards and dispatch at both tool hook points", async () => {
  const result = { status: "ok" as const, output: "original", time_ms: 0 }
  const hooks: ExtensionHooks[] = [{
    "tool.execute.before.registration": { matcher: null },
    "tool.execute.before": () => ({ outcome: "veto", reason: "wildcard guard" }),
    "tool.execute.after.registration": { matcher: null },
    "tool.execute.after": () => ({ ...result, output: "wildcard after" }),
  }]
  expect(hookRegistrationsFrom(hooks)).toEqual([
    { name: "tool.execute.before", registration_id: "0" },
    { name: "tool.execute.after", registration_id: "0" },
  ])
  const params = { session: "s", message: "m", call: "c", tool: "read", input: {} }
  expect(await runToolExecuteBeforeHooks(hooks, params))
    .toEqual({ outcome: "veto", reason: "wildcard guard" })
  expect(await runToolExecuteAfterHooks(hooks, { ...params, matcher: null, result }))
    .toEqual({ outcome: "continue", result: { ...result, output: "wildcard after" } })
})

test("overlapping registrations keep earlier vetoes ahead of later identical matchers", async () => {
  const calls: string[] = []
  const hooks: ExtensionHooks[] = [
    {
      "tool.execute.before.registration": { matcher: "r*" },
      "tool.execute.before": () => { calls.push("A"); return { input: "A" } },
    },
    {
      "tool.execute.before.registration": { matcher: "*" },
      "tool.execute.before": ({ input }: { input: unknown }) => {
        calls.push("B")
        expect(input).toBe("A")
        return { outcome: "veto", reason: "B" }
      },
    },
    {
      "tool.execute.before.registration": { matcher: "r*" },
      "tool.execute.before": () => { calls.push("C"); return { outcome: "veto", reason: "C" } },
    },
  ]
  const registrations = hookRegistrationsFrom(hooks)
  expect(registrations.map(({ matcher, registration_id }) => [matcher, registration_id])).toEqual([
    ["r*", "0"], ["*", "1"], ["r*", "2"],
  ])
  let input: unknown = {}
  let veto: string | undefined
  for (const { matcher, registration_id } of registrations) {
    const result = await runToolExecuteBeforeHooks(hooks, {
      session: "s", message: "m", call: "c", tool: "read", input, matcher, registration_id,
    })
    if (result.outcome === "veto") {
      veto = result.reason
      break
    }
    if (result.outcome === "continue") input = result.input
  }
  expect(veto).toBe("B")
  expect(calls).toEqual(["A", "B"])
})
