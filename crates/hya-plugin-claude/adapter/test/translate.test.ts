import { afterEach, expect, test } from "bun:test"
import fs from "node:fs"
import path from "node:path"
import { agentMetaFrom, MarketplaceError, parseFrontmatter, readMarketplace, readPluginJson, resolveMarketplaceEntry, sanitizeToken, TranslateError, translatePlugin, withResolvedMarketplaceEntry } from "../src/translate"
import { cleanupTempDirs, makePluginDir, makeTempDir, runEmitManifest } from "./helpers"

afterEach(cleanupTempDirs)

test("readPluginJson reads flat and .claude-plugin layouts, defaults version, and rejects invalid JSON", async () => {
  const flat = readPluginJson(await makePluginDir({ name: "flat", version: "2.1.0", description: "Flat" }))
  expect(flat?.manifest).toEqual({ name: "flat", version: "2.1.0", description: "Flat" })
  expect(flat?.manifestPath).toBe("plugin.json")

  const nested = readPluginJson(await makePluginDir({ name: "nested", nested: true }))
  expect(nested?.manifestPath).toBe(path.join(".claude-plugin", "plugin.json"))
  expect(nested?.manifest.version).toBe("0.0.0")

  expect(readPluginJson(await makeTempDir())).toBeUndefined()
  const broken = await makeTempDir()
  fs.writeFileSync(path.join(broken, "plugin.json"), "{not json")
  expect(() => readPluginJson(broken)).toThrow()
})

test("parseFrontmatter and agentMetaFrom parse scalars, inline/block lists, plain bodies, and stem fallbacks", () => {
  const parsed = parseFrontmatter("---\nname: Reviewer\ndescription: Reviews code\ntools: Read, Grep, Glob\nmodel: sonnet\n---\nBody text\n")
  expect(parsed.scalars).toEqual({ name: "Reviewer", description: "Reviews code", model: "sonnet" })
  expect(parsed.lists.tools).toEqual(["Read", "Grep", "Glob"])
  expect(parsed.body).toBe("Body text\n")
  expect(parseFrontmatter("---\ntools:\n  - Read\n  - Bash\n---\nBody\n").lists.tools).toEqual(["Read", "Bash"])
  expect(parseFrontmatter("Just a body\n")).toEqual({ scalars: {}, lists: {}, body: "Just a body\n" })
  expect(agentMetaFrom("---\nname: planner\ndescription: Plans work\n---\nDo planning.\n", "fallback")).toEqual({ name: "planner", description: "Plans work", tools: [], model: "inherit" })
  expect(agentMetaFrom("No frontmatter\n", "worker")).toEqual({ name: "worker", description: "", tools: [], model: "inherit" })
})

test("translatePlugin translates identity, agents, skills, commands, mcp, and emits a sorted manifest referencing all files", async () => {
  const dir = await makePluginDir({
    name: "Code Review", version: "1.2.3", description: "Reviews code",
    agents: [{ name: "reviewer", body: "Review the diff.", tools: ["Read", "Bash"], model: "anthropic/claude-sonnet" }],
    skills: [{ name: "audit", body: "Audit a project." }],
    commands: [{ name: "review", body: "Run a review pass." }],
    mcpServers: { vecdb: { command: ["python3", "vecdb.py"], env: { TOKEN: "t" } }, remote: { url: "https://example.com/mcp" } },
  })
  const tr = translatePlugin(dir)
  expect(tr.namespace).toBe("code-review")
  expect(tr.identity).toEqual({ id: "claude/code-review", version: "1.2.3", publisher: "claude" })
  expect(tr.skills.map((s) => s.id)).toEqual(["audit", "review"])
  for (const s of tr.skills) { expect(s.digest).toMatch(/^[0-9a-f]{64}$/); expect(s.path).toBe(`skills/${s.id}.md`) }
  expect(tr.mcp.map((e) => e.id)).toEqual(["remote", "vecdb"])
  expect(tr.agents[0]).toMatchObject({ id: "reviewer", promptPath: "prompts/reviewer.md", tools: ["harness:tool/read", "harness:tool/bash"] })
  const paths = tr.files.map((f) => f.path)
  for (const [, p] of tr.manifestYaml.matchAll(/path: "(.+?)"/g)) expect(paths).toContain(p!)
  expect(tr.manifestYaml).toContain('kind: Bundle')
  expect(tr.manifestYaml).toContain('id: "claude/code-review"')
  expect(tr.manifestYaml).toContain('model: "anthropic/claude-sonnet"')
  expect(tr.manifestYaml).toContain("mode: claude")
})

test("translatePlugin handles agentless plugins, multi-agent bundles, nested layout dedup, and sanitizeToken", async () => {
  const bare = translatePlugin(await makePluginDir({ name: "bare", description: "Bare" }))
  expect(bare.agents).toHaveLength(0)
  expect(bare.manifestYaml).not.toContain("\nagents:")

  const team = translatePlugin(await makePluginDir({ name: "team", agents: [{ name: "reviewer", body: "Review." }, { name: "tester", body: "Test." }] }))
  expect(team.agents.map((a) => a.id)).toEqual(["reviewer", "tester"])
  expect(team.manifestYaml.match(/role: subagent/g)).toHaveLength(2)

  const collide = translatePlugin(await makePluginDir({ name: "collide", nested: true, skills: [{ name: "tool", body: "S" }], commands: [{ name: "tool", body: "C" }] }))
  expect(collide.skills.map((s) => s.id)).toEqual(["tool", "tool-2"])

  expect([sanitizeToken("Code Review"), sanitizeToken("My__Plugin"), sanitizeToken("--v2--"), sanitizeToken("工具")]).toEqual(["code-review", "my-plugin", "v2", ""])
})

test("translatePlugin accepts hooks wrapper and rejects missing plugin.json or unsupported hook forms", async () => {
  const empty = await makeTempDir()
  expect(() => translatePlugin(empty)).toThrow(TranslateError)
  for (const [hooksJson, msg] of [
    [{ PreToolUse: [{ hooks: [{ type: "prompt", prompt: "Decide" }] }] }, "unsupported non-command hook"],
    [{ UserPromptSubmit: [{ hooks: [{ type: "command", command: "true" }] }] }, "UserPromptSubmit"],
    [{ Stop: [{ hooks: [{ type: "command", command: "true" }] }] }, "Stop"],
  ] as const) {
    const d = await makePluginDir({ hooksJson })
    expect(() => translatePlugin(d)).toThrow(msg)
  }

  const tr = translatePlugin(await makePluginDir({ hooksJson: { hooks: { PreToolUse: [{ matcher: "Read", hooks: [{ type: "command", command: "true" }] }] } } }))
  const desc = JSON.parse(tr.files.find((f) => f.path === "hooks/hooks.json")?.content ?? "{}")
  expect(desc).toEqual({ schema_version: 1, hooks: [{ event: "tool.execute.before", matcher: "Read", handler: { kind: "rpc", method: "hook/tool.execute.before" }, failure_mode: "fail_closed", timeout_ms: 60000 }] })
})

test("readMarketplace and resolveMarketplaceEntry parse entries and reject malformed, traversal, and unsupported sources", async () => {
  const root = await makeTempDir()
  fs.writeFileSync(path.join(root, "marketplace.json"), JSON.stringify({
    name: "demo",
    plugins: [{ name: "local-one", source: "./plugins/local-one" }, { name: "default-dir" }, { name: "git-one", source: { source: "git", repo: "https://example.com/repo" } }, { name: "" }],
  }))
  const m = readMarketplace(root)
  expect(m.name).toBe("demo")
  expect(m.plugins).toEqual([{ name: "local-one", localPath: "./plugins/local-one" }, { name: "default-dir", localPath: "./default-dir" }, { name: "git-one", gitUrl: "https://example.com/repo" }])
  expect(resolveMarketplaceEntry({ root: "/tmp/market", name: "m", plugins: [] }, { name: "a", localPath: "./plugins/a" })).toBe("/tmp/market/plugins/a")
  expect(() => resolveMarketplaceEntry({ root: "/tmp/market", name: "m", plugins: [] }, { name: "bad", localPath: "../outside" })).toThrow(MarketplaceError)
  expect(() => resolveMarketplaceEntry({ root: "/tmp/market", name: "m", plugins: [] }, { name: "g", unsupportedReason: "git is not supported" })).toThrow("git is not supported")

  const empty = await makeTempDir()
  expect(() => readMarketplace(empty)).toThrow(MarketplaceError)
  const broken = await makeTempDir(); fs.writeFileSync(path.join(broken, "marketplace.json"), "{oops")
  expect(() => readMarketplace(broken)).toThrow(MarketplaceError)
})

test("withResolvedMarketplaceEntry clones only over https or ssh, even when git config allows more, and removes the checkout", async () => {
  const repo = await makeTempDir("hya-claude-git-"), tmp = await makeTempDir("hya-claude-tmp-"), marker = path.join(repo, "ext-ran")
  fs.writeFileSync(path.join(repo, "plugin.json"), JSON.stringify({ name: "cloned" }))
  for (const args of [["init"], ["add", "plugin.json"], ["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-m", "fixture"]]) {
    expect(Bun.spawnSync(["git", ...args], { cwd: repo }).exitCode).toBe(0)
  }
  const saved = { ...process.env }
  Object.assign(process.env, { TMPDIR: tmp, GIT_CONFIG_COUNT: "1", GIT_CONFIG_KEY_0: "protocol.allow", GIT_CONFIG_VALUE_0: "always" })
  try {
    for (const gitUrl of [`ext::sh -c touch% ${marker}`, `file://${repo}`, repo]) {
      let ran = false
      await expect(withResolvedMarketplaceEntry({ root: repo, name: "fixture", plugins: [] }, { name: "cloned", gitUrl }, async () => { ran = true })).rejects.toThrow(MarketplaceError)
      expect(ran).toBe(false)
    }
  } finally { for (const k of Object.keys(process.env)) if (!(k in saved)) delete process.env[k]; Object.assign(process.env, saved) }
  expect(fs.existsSync(marker)).toBe(false)
  expect(fs.readdirSync(tmp)).toEqual([])
})

test("--emit-bundle-manifest prints valid envelopes for full and resource-only plugins and fails on non-plugin dirs", async () => {
  const full = await runEmitManifest(await makePluginDir({ name: "emit-plugin", version: "4.5.6", agents: [{ name: "lead", body: "Lead." }], skills: [{ name: "scan", body: "Scan." }], mcpServers: { db: { command: ["db"] } } }))
  expect(full.exitCode).toBe(0)
  const env = JSON.parse(full.stdout) as { manifest: string; files: { path: string }[] }
  const emitted = new Set(env.files.map((f) => f.path))
  for (const [, p] of env.manifest.matchAll(/path: "(.+?)"/g)) expect(emitted.has(p!)).toBe(true)

  const resOnly = await runEmitManifest(await makePluginDir({ name: "resource-only", skills: [{ name: "scan", body: "Scan." }] }))
  expect(resOnly.exitCode).toBe(0)
  expect((JSON.parse(resOnly.stdout) as { manifest: string }).manifest).not.toContain("\nagents:")

  const missing = await runEmitManifest("/tmp/definitely-not-a-plugin-dir-12345")
  expect(missing.exitCode).toBe(1); expect(missing.stderr).toContain("plugin.json")
})
