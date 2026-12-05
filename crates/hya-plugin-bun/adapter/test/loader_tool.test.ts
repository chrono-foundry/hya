import { afterEach, expect, test } from "bun:test"
import { mkdir, writeFile } from "node:fs/promises"
import path from "node:path"
import { buildToolRegistry, callRegisteredTool, detectServerModuleShape, resolveExtensionTarget, type ToolContext } from "../src/loader"
import { cleanupTempDirs, makeTempDir } from "./helpers"

afterEach(cleanupTempDirs)

async function runCli(args: readonly string[]) {
  const proc = Bun.spawn([process.execPath, "run", "src/main.ts", ...args], { cwd: import.meta.dir.replace(/\/test$/, ""), stdout: "pipe", stderr: "pipe" })
  const [stdout, stderr, exitCode] = await Promise.all([new Response(proc.stdout).text(), new Response(proc.stderr).text(), proc.exited])
  return { stdout, stderr, exitCode }
}

test("CLI flags handle --version, --help, and reject empty --plugin-id or relative paths", async () => {
  const ver = await runCli(["--version"])
  expect(ver.exitCode).toBe(0); expect(ver.stdout.trim()).toBe("1.0.0")
  const help = await runCli(["--help"])
  expect(help.exitCode).toBe(0); expect(help.stdout).toContain("--bundle-extension"); expect(help.stdout).toContain("--extension"); expect(help.stdout).toContain("--plugin-id")
  const badId = await runCli(["--plugin-id", ""])
  expect(badId.exitCode).toBe(1); expect(badId.stderr).toContain("--plugin-id requires a non-empty value")
  const rel = await runCli(["--bundle-extension", "relative.js"])
  expect(rel.exitCode).toBe(1); expect(rel.stderr).toContain("requires an absolute path")
})

test("resolveExtensionTarget resolves files, directory indexes, and rejects empty directories", async () => {
  const root = await makeTempDir()
  const file = path.join(root, "extension.ts")
  await writeFile(file, "export default {}")
  const resolved = await resolveExtensionTarget(file)
  expect(resolved).toMatch(/^file:\/\//); expect(resolved.endsWith("extension.ts")).toBe(true)

  const indexFile = path.join(root, "my-extension", "index.ts")
  await mkdir(path.dirname(indexFile), { recursive: true }); await writeFile(indexFile, "export default {}")
  expect((await resolveExtensionTarget(path.join(root, "my-extension"))).endsWith("my-extension/index.ts")).toBe(true)

  const empty = path.join(root, "empty"); await mkdir(empty, { recursive: true })
  await expect(resolveExtensionTarget(empty)).rejects.toThrow(/missing package\.json or index file/)
})

test("detectServerModuleShape classifies v1_server, tui_only, and invalid module exports", () => {
  const server = () => ({}), tui = () => ({})
  expect(detectServerModuleShape({ default: { id: "v1", server } }).kind).toBe("v1_server")
  expect(detectServerModuleShape({ default: { id: "ui", tui } }).kind).toBe("tui_only")
  for (const invalid of [{ default: server }, { named: { server } }, { default: { id: "mixed", server, tui } }, { named: 42 }]) {
    expect(detectServerModuleShape(invalid).kind).toBe("error")
  }
})

test("buildToolRegistry handles default/JSON-Schema/non-object args, effects, and reports duplicate or malformed tools", () => {
  const schema = { type: "object", properties: { name: { type: "string" } }, required: ["name"] }
  const reg = buildToolRegistry([
    {
      tool: {
        echo: { description: "Echo", execute: async () => "unused" },
        greet: { description: "Greet", args: schema, effects: { effect_class: "read_only", read_set: ["/name"] }, execute: async () => "unused" },
        weird: { description: "Weird", args: "not-a-schema", execute: async () => "unused" },
      },
    },
    { tool: { echo: { description: "Dup", execute: async () => "second" }, broken: { description: 42, execute: async () => "unused" } } },
  ])
  expect(reg.infos).toEqual([
    { name: "echo", description: "Echo", inputSchema: { type: "object", properties: {}, required: [] } },
    { name: "greet", description: "Greet", inputSchema: schema, effects: { effect_class: "read_only", read_set: ["/name"] } },
    { name: "weird", description: "Weird", inputSchema: { type: "object" } },
  ])
  expect(reg.errors).toHaveLength(2)
  expect(reg.errors[0]).toMatchObject({ kind: "duplicate", name: "echo" })
  expect(reg.errors[1]).toMatchObject({ kind: "malformed", name: "broken" })
})

test("callRegisteredTool executes tools, exposes sessionID+metadata context, and catches errors", async () => {
  const reg = buildToolRegistry([{
    tool: {
      echo: { description: "Echo", execute: async () => "plain text" },
      fail: { description: "Fail", execute: async () => { throw new Error("boom") } },
      inspect: {
        description: "Inspect",
        execute: (_a: unknown, ctx: ToolContext) => {
          expect(Object.keys(ctx).sort()).toEqual(["metadata", "sessionID"])
          expect(ctx.sessionID).toBe("real-session")
          ctx.metadata({ title: "Real title", metadata: { checked: true } })
          return "done"
        },
      },
    },
  }])
  const ok = await callRegisteredTool(reg.tools, { tool: "echo", session: "s", call: "c", input: {} })
  expect(ok).toMatchObject({ ok: true, output: { title: "", output: "plain text", metadata: {} } })
  const err = await callRegisteredTool(reg.tools, { tool: "fail", session: "s", call: "c", input: {} })
  expect(err).toMatchObject({ ok: false, output: "boom" })
  const insp = await callRegisteredTool(reg.tools, { tool: "inspect", session: "real-session", call: "c", input: {} })
  expect(insp.output).toEqual({ title: "Real title", output: "done", metadata: { checked: true } })
  expect((await callRegisteredTool(reg.tools, { tool: "nope", session: "s", call: "c", input: {} })).ok).toBe(false)
})
