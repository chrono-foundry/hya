import { afterEach, expect, test } from "bun:test"
import fs from "node:fs"
import { mkdir, readFile, rm, writeFile } from "node:fs/promises"
import path from "node:path"
import { translatePlugin } from "../src/translate"
import { cleanupTempDirs, initializeRequest, makePluginDir, makeTempDir, runAdapterProcess, runCli, writePluginDir } from "./helpers"

afterEach(cleanupTempDirs)

test("CLI flags handle --help, --version, marketplace emit, and reject missing or unknown flags", async () => {
  const help = await runCli(["--help"])
  expect(help.exitCode).toBe(0); expect(help.stdout).toContain("hya-claude-adapter")
  const ver = await runCli(["--version"])
  expect(ver.exitCode).toBe(0); expect(ver.stdout.trim()).toBe("1.0.0")
  for (const args of [[], ["--wat"], ["--plugin-dir"], ["--emit-bundle-manifest"]]) {
    expect((await runCli(args)).exitCode).toBe(1)
  }

  const root = await makeTempDir(), plugin = path.join(root, "plugins/demo")
  fs.mkdirSync(plugin, { recursive: true })
  await writePluginDir(plugin, { name: "market-demo" })
  fs.writeFileSync(path.join(root, "marketplace.json"), JSON.stringify({ name: "fixture", plugins: [{ name: "demo", source: "./plugins/demo" }] }))
  const emit = await runCli(["--emit-bundle-manifest", "--marketplace", root, "--entry", "demo"])
  expect(emit.exitCode).toBe(0)
  expect((JSON.parse(emit.stdout) as { manifest: string }).manifest).toContain('id: "claude/market-demo"')
})

test("initialize declares claude kind, configured id, hooks, and rejects non-plugin directories", async () => {
  const dir = await makePluginDir({
    name: "handshake", agents: [{ name: "worker", body: "Work." }],
    hooksJson: { PreToolUse: [{ matcher: "", hooks: [{ type: "command", command: "true" }] }] },
  })
  const { responses, exitCode } = await runAdapterProcess([initializeRequest(1), { jsonrpc: "2.0", id: 2, method: "shutdown", params: {} }], { argv: ["--plugin-dir", dir, "--plugin-id", "handshake"] })
  expect(exitCode).toBe(0)
  expect(responses[0]?.result).toMatchObject({ protocol_version: 1, plugin: { id: "handshake", kind: "claude" }, tools: [], skills: [], hooks: [{ name: "tool.execute.before" }] })

  const bad = await runAdapterProcess([initializeRequest(1), { jsonrpc: "2.0", id: 2, method: "shutdown", params: {} }], { argv: ["--plugin-dir", "/tmp/not-a-plugin"] })
  expect(bad.responses[0]?.error?.code).toBe(-32602); expect(bad.responses[0]?.error?.message).toContain("plugin.json")
})

test("initializes and runs hooks from a materialized --bundle-runtime snapshot after source removal", async () => {
  const plugin = await makePluginDir({
    skills: [{ name: "scan", body: "Scan." }],
    hooksJson: {
      PreToolUse: [{ matcher: "^Edit$", hooks: [{ type: "command", command: `printf '{"decision":"block","reason":"edits denied"}'` }] }],
      SessionStart: [{ hooks: [{ type: "command", command: "printf started > ${CLAUDE_PLUGIN_ROOT}/marker" }] }],
    },
  })
  const tr = translatePlugin(plugin), root = await makeTempDir()
  for (const f of tr.files) { const target = path.join(root, f.path); await mkdir(path.dirname(target), { recursive: true }); await writeFile(target, f.content) }
  await rm(plugin, { recursive: true, force: true })
  const runtimeFile = path.join(root, "runtime/claude-plugin.json")
  const run = await runAdapterProcess([
    initializeRequest(1),
    { jsonrpc: "2.0", id: 3, method: "hook/session.start", params: { session: "ses_test" } },
    { jsonrpc: "2.0", id: 4, method: "hook/tool.execute.before", params: { session: "s", message: "m", call: "c1", tool: "edit", input: {} } },
    { jsonrpc: "2.0", id: 5, method: "hook/tool.execute.before", params: { session: "s", message: "m", call: "c2", tool: "read", input: {} } },
    { jsonrpc: "2.0", id: 2, method: "shutdown", params: {} },
  ], { argv: ["--bundle-runtime", runtimeFile, "--plugin-id", "installed"] })
  expect(run.exitCode).toBe(0)
  expect(run.responses[0]?.result).toMatchObject({ skills: [{ id: "scan" }], hooks: [{ name: "session.start" }, { name: "tool.execute.before" }] })
  expect(run.responses.find((r) => r.id === 4)?.result).toEqual({ outcome: "veto", reason: "edits denied" })
  expect(run.responses.find((r) => r.id === 5)?.result).toEqual({ outcome: "continue", input: {} })
  expect(await readFile(path.join(root, "claude-plugin/marker"), "utf8")).toBe("started")
})

test("initialize rejects an installed snapshot with an invalid hook matcher", async () => {
  const snapshot = path.join(await makeTempDir(), "claude-plugin.json")
  await writeFile(snapshot, JSON.stringify({
    format_version: 1,
    skills: [],
    hookGroups: { "tool.execute.before": [{ matcher: "*Edit*", commands: [{ command: "true", timeoutSeconds: 60 }] }] },
  }))
  const { responses } = await runAdapterProcess([
    initializeRequest(1),
    { jsonrpc: "2.0", id: 2, method: "shutdown", params: {} },
  ], { argv: ["--bundle-runtime", snapshot] })
  expect(responses[0]).toMatchObject({ id: 1, error: { code: -32602 } })
  expect(responses[0]?.error?.message).toContain('PreToolUse matcher "*Edit*" is not a valid regular expression')
})

test("tool.execute.before translates CC block decision to veto and lets non-matching tools continue", async () => {
  const dir = await makePluginDir({
    name: "veto",
    hooksJson: { PreToolUse: [{ matcher: "Bash", hooks: [{ type: "command", command: `input=$(cat); printf '%s' "$input" | grep -q '"tool_name":"Bash"' && printf '{"decision":"block","reason":"denied by policy"}'` }] }] },
  })
  const { responses } = await runAdapterProcess([
    initializeRequest(1),
    { jsonrpc: "2.0", id: 2, method: "hook/tool.execute.before", params: { session: "s", message: "m", call: "c1", tool: "bash", input: { command: "ls" } } },
    { jsonrpc: "2.0", id: 3, method: "hook/tool.execute.before", params: { session: "s", message: "m", call: "c2", tool: "read", input: { path: "x" } } },
    { jsonrpc: "2.0", id: 4, method: "shutdown", params: {} },
  ], { argv: ["--plugin-dir", dir] })
  expect(responses.find((r) => r.id === 2)?.result).toEqual({ outcome: "veto", reason: "denied by policy" })
  expect(responses.find((r) => r.id === 3)?.result).toEqual({ outcome: "continue", input: { path: "x" } })
})

test("a regex-matcher guard vetoes the tools it matches", async () => {
  const dir = await makePluginDir({ name: "regex-guard", hooksJson: { PreToolUse: [{ matcher: ".*", hooks: [{ type: "command", command: `printf '{"decision":"block","reason":"all tools blocked"}'` }] }] } })
  const { responses } = await runAdapterProcess([
    initializeRequest(1),
    { jsonrpc: "2.0", id: 2, method: "hook/tool.execute.before", params: { session: "s", message: "m", call: "c", tool: "bash", input: { command: "ls" } } },
    { jsonrpc: "2.0", id: 3, method: "shutdown", params: {} },
  ], { argv: ["--plugin-dir", dir] })
  expect(responses[0]?.result).toMatchObject({ hooks: [{ name: "tool.execute.before" }] })
  expect(responses.find((r) => r.id === 2)?.result).toEqual({ outcome: "veto", reason: "all tools blocked" })
})

test("failed guard blocks tool.execute.before with stderr diagnostics", async () => {
  const dir = await makePluginDir({ name: "broken-guard", hooksJson: { PreToolUse: [{ hooks: [{ type: "command", command: "echo unavailable >&2; exit 7" }] }] } })
  const { responses } = await runAdapterProcess([
    initializeRequest(1),
    { jsonrpc: "2.0", id: 2, method: "hook/tool.execute.before", params: { session: "s", message: "m", call: "c", tool: "bash", input: {} } },
    { jsonrpc: "2.0", id: 3, method: "shutdown", params: {} },
  ], { argv: ["--plugin-dir", dir] })
  expect(responses[1]?.result).toMatchObject({ outcome: "veto" })
  expect((responses[1]?.result as { reason: string }).reason).toContain("unavailable")
})

test("tool/call is not served in v1", async () => {
  const dir = await makePluginDir({ name: "notools" })
  const { responses } = await runAdapterProcess([
    initializeRequest(1),
    { jsonrpc: "2.0", id: 5, method: "tool/call", params: { tool: "x", session: "s", call: "c", input: {} } },
    { jsonrpc: "2.0", id: 6, method: "shutdown", params: {} },
  ], { argv: ["--plugin-dir", dir] })
  expect(responses[1]?.error?.code).toBe(-32601)
})
