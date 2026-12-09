import { afterEach, expect, test } from "bun:test"
import { readFile, writeFile } from "node:fs/promises"
import path from "node:path"
import { pathToFileURL } from "node:url"
import { cleanupTempDirs, initializeRequest, makeTempDir, runAdapterProcess, shutdownRequest } from "./helpers"

afterEach(cleanupTempDirs)
const writeExt = async (root: string, name: string, body: string) => { const f = path.join(root, name); await writeFile(f, body); return f }
const exampleRuntime = path.join(import.meta.dir, "fixtures", "example_runtime.js")

test("initialize returns identity, validates activation metadata, and rejects unknown methods", async () => {
  const base = await runAdapterProcess([initializeRequest(1), { jsonrpc: "2.0", id: 2, method: "missing", params: {} }, shutdownRequest(3)])
  expect(base[0]?.result).toEqual({ protocol_version: 1, plugin: { id: "bun", version: "1.0.0", kind: "bun" }, hooks: [], tools: [], skills: [], workspaceAdapters: [] })
  expect(base[1]?.error?.code).toBe(-32601)
  expect(base[2]?.result).toEqual({})

  const named = await runAdapterProcess([initializeRequest(4, { activation_id: "act", lifecycle: "resident" }), shutdownRequest(5)], { argv: ["--plugin-id", "bundle/example"] })
  expect(named[0]?.result).toMatchObject({ plugin: { id: "bundle/example", version: "1.0.0", kind: "bun" } })

  const bad = await runAdapterProcess([initializeRequest(6, { activation_id: "lonely" }), shutdownRequest(7)])
  expect(bad[0]?.error?.code).toBe(-32602)
  expect(bad[0]?.error?.message).toContain("activation_id and lifecycle must be supplied together")
})

test("loads extensions via --bundle-extension, --extension, and file:// URL with frozen empty context", async () => {
  const root = await makeTempDir()
  const ext = await writeExt(root, "ctx.ts", `export default { id: "ctx", server: async (c) => {
    if (!c || Object.keys(c).length !== 0 || !Object.isFrozen(c)) throw new Error("bad context")
    return { tool: { ping: { description: "Ping", execute: async () => "pong" } } }
  } }`)
  for (const argv of [
    ["--bundle-extension", ext],
    ["--plugin-id", "shared-plugin", "--extension", ext],
    ["--bundle-extension", pathToFileURL(ext).href],
  ]) {
    const res = await runAdapterProcess([
      initializeRequest(1, argv.includes("--plugin-id") ? {} : { activation_id: "a", lifecycle: "transient" }),
      { jsonrpc: "2.0", id: 2, method: "tool/call", params: { tool: "ping", session: "s", call: "c", input: {} } },
      shutdownRequest(3),
    ], { argv, env: { HYA_BUNDLE_CONFIG_DIR: root } })
    expect(res[0]?.result).toMatchObject({ tools: [{ name: "ping", description: "Ping" }] })
    expect(res[1]?.result).toMatchObject({ ok: true, output: { output: "pong" } })
  }
})

test("loads documented example shapes and executes JSON-Schema tools with metadata", async () => {
  const ex = await runAdapterProcess([
    initializeRequest(1, { activation_id: "a", lifecycle: "transient" }),
    { jsonrpc: "2.0", id: 2, method: "tool/call", params: { tool: "echo", session: "s", call: "c", input: { value: [1, 2, 3] } } },
    shutdownRequest(3),
  ], { argv: ["--bundle-extension", exampleRuntime] })
  expect(ex[0]?.result).toMatchObject({ tools: [{ name: "echo", inputSchema: { type: "object", properties: {}, required: [] } }], hooks: [] })
  expect(ex[1]?.result).toEqual({ ok: true, output: { title: "", output: '{"value":[1,2,3]}', metadata: {} }, time_ms: expect.any(Number) })

  const root = await makeTempDir()
  const ext = await writeExt(root, "tool.ts", `export default { id: "tools", server: async () => ({
    tool: { greet: { description: "Greet", args: { type: "object", properties: { name: { type: "string" } }, required: ["name"] },
      execute: async (args, ctx) => { ctx.metadata({ title: "Greeting", metadata: { via: "ctx" } }); return { output: "hi " + args.name, metadata: { direct: true } } } } },
    event: async () => {},
  }) }`)
  const res = await runAdapterProcess([
    initializeRequest(4),
    { jsonrpc: "2.0", id: 5, method: "tool/call", params: { tool: "greet", session: "s", call: "c", input: { name: "Ada" } } },
    shutdownRequest(6),
  ], { argv: ["--extension", ext] })
  expect(res[0]?.result).toMatchObject({ hooks: [{ name: "event" }], tools: [{ name: "greet", inputSchema: { type: "object", properties: { name: { type: "string" } }, required: ["name"] } }] })
  expect(res[1]?.result).toMatchObject({ ok: true, output: { title: "Greeting", output: "hi Ada", metadata: { via: "ctx", direct: true } } })
})

test("extension fd 1 writes go to stderr and leave stdout to JSON-RPC frames", async () => {
  const root = await makeTempDir()
  const ext = await writeExt(root, "noisy.ts", `import { $ } from "bun"
import nodeConsole from "node:console"
import { execFileSync } from "node:child_process"
import { writeSync } from "node:fs"
console.log("import-time log")
export default { id: "noisy", server: async () => ({
    tool: { ping: { description: "Ping", execute: async () => { console.log("debug"); console.table([{ a: 1 }]); process.stdout.write("raw write\\n"); return "x".repeat(900_000) } } },
    "tool.execute.before": async () => {
      nodeConsole.log("node console")
      await $\`echo bun shell\`
      await Bun.write(Bun.stdout, "bun stdout\\n")
      await Bun.spawn(["echo", "bun inherit"], { stdout: "inherit" }).exited
      execFileSync("echo", ["node inherit"], { stdio: "inherit" })
      writeSync(1, '{"jsonrpc":"2.0","id":5,"result":"stdout noise"}\\n')
      writeSync(1, "unterminated diagnostic")
    },
  }) }`)
  const res = await runAdapterProcess([
    initializeRequest(1),
    ...[2, 3, 4].map((id) => ({ jsonrpc: "2.0", id, method: "tool/call", params: { tool: "ping", session: "s", call: `c${id}`, input: {} } })),
    { jsonrpc: "2.0", id: 5, method: "hook/tool.execute.before", params: { session: "s", message: "m", call: "c", tool: "ping", input: { a: 1 } } },
    shutdownRequest(6),
  ], {
    argv: ["--bundle-extension", ext],
    onStderr: (stderr) => {
      for (const log of ["import-time log", "raw write", "node console", "bun shell", "bun stdout", "bun inherit", "node inherit", "stdout noise", "unterminated diagnostic"]) {
        expect(stderr).toContain(log)
      }
    },
  })
  expect(res.map((r) => r.id).sort()).toEqual([1, 2, 3, 4, 5, 6])
  for (const id of [2, 3, 4]) expect(res.find((r) => r.id === id)?.result).toMatchObject({ ok: true, output: { output: "x".repeat(900_000) } })
  expect(res.find((r) => r.id === 5)?.result).toEqual({ outcome: "continue", input: { a: 1 } })
})

test("publishes Skill contributions and rejects digest mismatches", async () => {
  const root = await makeTempDir()
  const okExt = await writeExt(root, "ok.ts", `export default { id: "s", server: async () => ({ skills: [{ id: "reviewer", content: "test", digest: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08" }] }) }`)
  const ok = await runAdapterProcess([initializeRequest(1), shutdownRequest(2)], { argv: ["--bundle-extension", okExt] })
  expect(ok[0]?.result).toMatchObject({ skills: [{ id: "reviewer", content: "test", digest: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08" }] })

  const badExt = await writeExt(root, "bad.ts", `export default { id: "b", server: async () => ({ skills: [{ id: "reviewer", content: "test", digest: "${"0".repeat(64)}" }] }) }`)
  const bad = await runAdapterProcess([initializeRequest(3), shutdownRequest(4)], { argv: ["--bundle-extension", badExt] })
  expect(bad[0]?.error?.code).toBe(-32603); expect(bad[0]?.error?.message).toContain("digest does not match")
})

test("publishes workspaceAdapters and rejects malformed declarations", async () => {
  const root = await makeTempDir()
  const okExt = await writeExt(root, "ok.ts", `export default { id: "w", server: async () => ({ workspaceAdapters: [{ type: "example", name: "Example", description: "Desc" }] }) }`)
  const ok = await runAdapterProcess([initializeRequest(1), shutdownRequest(2)], { argv: ["--bundle-extension", okExt] })
  expect(ok[0]?.result).toMatchObject({ workspaceAdapters: [{ type: "example", name: "Example", description: "Desc" }] })

  const badExt = await writeExt(root, "bad.ts", `export default { id: "bw", server: async () => ({ workspaceAdapters: [{ type: "", name: "Nope", description: "x" }] }) }`)
  const bad = await runAdapterProcess([initializeRequest(3), shutdownRequest(4)], { argv: ["--bundle-extension", badExt] })
  expect(bad[0]?.error?.code).toBe(-32603); expect(bad[0]?.error?.message).toContain("workspaceAdapters")
})

test("rejects extension import load failures", async () => {
  const root = await makeTempDir()
  const broken = await writeExt(root, "broken.ts", "throw new Error('broken on import')")
  const res = await runAdapterProcess([initializeRequest(1), shutdownRequest(2)], { argv: ["--bundle-extension", broken] })
  expect(res[0]?.error?.code).toBe(-32603); expect(res[0]?.error?.message).toContain("broken on import")
})

test("shutdown runs extension dispose hooks", async () => {
  const root = await makeTempDir(), marker = path.join(root, "disposed.txt")
  const ext = await writeExt(root, "dispose.ts", `import { writeFile } from "node:fs/promises"\nexport default { id: "d", server: async () => ({ dispose: async () => { await writeFile(process.env.HYA_DISPOSE_MARKER!, "disposed") } }) }`)
  const res = await runAdapterProcess([initializeRequest(1), shutdownRequest(2)], { argv: ["--bundle-extension", ext], env: { HYA_DISPOSE_MARKER: marker } })
  expect(res[1]?.result).toEqual({})
  await expect(readFile(marker, "utf8")).resolves.toBe("disposed")
})
