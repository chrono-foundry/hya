// Shared isolated backend setup for browser and direct-PTY TUI tests.
import { execFileSync, spawn, type ChildProcess } from "node:child_process"
import { existsSync, readFileSync, readdirSync } from "node:fs"
import { mkdir, realpath, writeFile } from "node:fs/promises"
import { dirname, join } from "node:path"
import { fileURLToPath } from "node:url"
import type { FakeModel, Protocol } from "./fake-model"

export const repoRoot = fileURLToPath(new URL("../../..", import.meta.url))

/** TUI entry under test: `HYA_TUI_MAIN` (e.g. an older checkout, to show a spec fails without a change), else this repository's. */
export const tuiMain = process.env.HYA_TUI_MAIN ?? join(repoRoot, "packages/hya-tui/src/main.ts")

/** `hya` binary under test: `HYA_BIN`, else the workspace debug build. */
export const hyaBin = process.env.HYA_BIN ?? join(repoRoot, "target/debug/hya")

export type Backend = {
  url: string
  /** Isolated workspace directory, passed to the TUI as `--dir`. */
  dir: string
}

/** Provider/model id the fake model is registered under when `model` is set. */
export const fakeModelRef = "fake/model"

/** hya provider kind that speaks each fake-model protocol. */
const providerKinds: Record<Protocol, string> = { chat: "openai-compatible", responses: "openai-response" }

/** `default_mode` written to `permissions.toml` for the isolated backend. */
export type PermissionModel = "default" | "accept_edits" | "plan" | "dont_ask" | "bypass"

/** Files of one bundle source directory, by path relative to it (`bundle.yaml`, …). */
export type BundleFiles = Record<string, string>

/** Local TUI-only fixture for specs that open the workspace sidebars. */
export function basicTuiComponents(): BundleFiles {
  const source = join(repoRoot, "packages/hya-tui/test/fixtures/registry-bundles/basic-tui-components")
  const files = ["bundle.yaml", ...readdirSync(join(source, "tui")).map((file) => `tui/${file}`)]
  return Object.fromEntries(files.map((file) => [file, readFileSync(join(source, file), "utf8")]))
}

export const workspaceFilesFixture: BundleFiles = {
  "bundle.yaml": `kind: Bundle
schema_version: 2
identity: { id: hya/workspace-files, version: 1.0.0, publisher: hya }
runtime: { kind: js, mode: process, command: [bun, '\${BUNDLE_ROOT}/main.ts'] }
assets: [{ id: runtime, path: main.ts }]
apis:
  - { id: find, method: GET, scope: global, path: /fs/find }
  - { id: read, method: GET, scope: global, path: /fs/read }
`,
  "main.ts": `import { createInterface } from "node:readline"
import { join } from "node:path"

async function request(method, params) {
  if (method === "initialize") return {
    protocol_version: 1, plugin: { id: "workspace-files", version: "1.0.0", kind: "bun" },
    tools: [], hooks: [], apis: [{ name: "find" }, { name: "read" }],
  }
  if (method !== "api/request") return {}
  const { directory, pattern, path } = params.query
  if (params.api === "find") return { body: { paths: pattern.includes("workspace") ? ["workspace-file.txt"] : [] } }
  const missing = { status: 404, body: { error: { code: "path_not_found", message: "path not found" } } }
  if (!directory || path !== "shots/remote-ui.png") return missing
  const file = Bun.file(join(directory, path))
  if (!await file.exists()) return missing
  const content = Buffer.from(await file.arrayBuffer()).toString("base64")
  return { body: { content, text: false, mime: "image/png" } }
}

for await (const line of createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line)
  if (id !== undefined) console.log(JSON.stringify({ jsonrpc: "2.0", id, result: await request(method, params) }))
  if (method === "shutdown") break
}
`,
}

/** The Bun adapter entry (`crates/hya-plugin-bun/adapter`) that hosts a bundle's JS extension. */
export const bunAdapterMain = join(repoRoot, "crates/hya-plugin-bun/adapter/src/main.ts")

/** Materialize a fixture bundle's declared source files. */
async function writeBundleFiles(dir: string, files: BundleFiles): Promise<void> {
  for (const [path, content] of Object.entries(files)) {
    const target = join(dir, path)
    await mkdir(dirname(target), { recursive: true })
    await writeFile(target, content)
  }
}

/** Install a fixture into an isolated user registry so it can expose global APIs. */
export async function installBundleFixture(root: string, name: string, files: BundleFiles, isolated: Record<string, string>): Promise<void> {
  const source = join(root, name)
  const archive = join(root, `${name}.hyabundle`)
  await writeBundleFiles(source, files)
  const { HYA_HOME: _hyaHome, ...inherited } = process.env
  const env = { ...inherited, ...isolated }
  execFileSync(hyaBin, ["bundle", "pack", source, archive], { env })
  execFileSync(hyaBin, ["bundle", "install", "-y", archive], { env })
}

/** Settings of the isolated backend (the `model` and `projectBundles` options). */
export type BackendSetup = {
  fakeModel: FakeModel | undefined
  protocol: Protocol
  permission: PermissionModel
  bundles: Record<string, BundleFiles> | undefined
  userBundles?: Record<string, BundleFiles>
  modelIds?: string[]
  contextLimit?: number
  /** `modalities.input` per model id (docs/configuration.md), e.g. `{ model: ["text"] }` to make a model refuse image attachments. */
  modelModalities?: Record<string, string[]>
  /** `agents.<id>.model` pins in the backend config, by agent id (docs/configuration.md). */
  agentModels?: Record<string, string>
  mcpServers?: Record<string, McpServerOption>
  /** Pass `--bare` to `hya server` (zero built-in bundles, `hya-bare` agent). */
  bare?: boolean
  /** Pre-trust the isolated workspace directory in `permissions.toml` (default `true`). Set `false` to exercise untrusted startup. */
  trustProject?: boolean
}

/** One stdio MCP server of the backend config's `mcp:` map (docs/configuration.md). */
export type McpServerOption = {
  /** argv of the server process, e.g. `mcpToolsServer(40)`. */
  command: string[]
}

/** argv of the fixture stdio MCP server (e2e/fixtures/mcp-tools-server.ts) listing `count` tools `tool_01`…. */
export function mcpToolsServer(count: number): string[] {
  return ["bun", fileURLToPath(new URL("./fixtures/mcp-tools-server.ts", import.meta.url)), String(count)]
}

/** The backend config's `[agents.*]` map of pinned models; empty when no agent is pinned. */
function agentsToml(models: Record<string, string> | undefined): string {
  const entries = Object.entries(models ?? {})
  if (entries.length === 0) return ""
  return "\n" + entries.map(([agent, model]) => `[agents.${JSON.stringify(agent)}]\nmodel = ${JSON.stringify(model)}\n`).join("\n")
}

/** The backend config's `[mcp.*]` map; JSON arrays and strings are valid TOML basic strings/arrays. */
function mcpToml(servers: Record<string, McpServerOption> | undefined): string {
  const entries = Object.entries(servers ?? {})
  if (entries.length === 0) return "\n[mcp]\n"
  return "\n" + entries.map(([name, server]) => `[mcp.${JSON.stringify(name)}]\ncommand = ${JSON.stringify(server.command)}\n`).join("\n")
}

/**
 * Create the isolated HOME/XDG directories, the workspace `dir`, project
 * bundles, and (with a fake model) the backend config under `root`; returns
 * the environment a `hya` process needs to use them.
 */
export async function prepareBackend(root: string, setup: BackendSetup): Promise<{ dir: string; env: Record<string, string> }> {
  const { fakeModel, protocol, permission, bundles, modelIds = ["model"], contextLimit, modelModalities, agentModels, mcpServers, trustProject = true } = setup
  const dir = join(root, "work")
  const env: Record<string, string> = {}
  for (const name of ["home", "config", "data", "state", "cache"]) {
    env[name] = join(root, name)
    await mkdir(env[name]!, { recursive: true })
  }
  await mkdir(dir, { recursive: true })
  const realDir = await realpath(dir)
  const hyaCfgDir = join(env.config!, "hya")
  await mkdir(hyaCfgDir, { recursive: true })
  const trustToml = trustProject ? `\n[projects.${JSON.stringify(realDir)}]\ntrust = "all"\n` : ""
  await writeFile(
    join(hyaCfgDir, "permissions.toml"),
    `schema_version = 1\ndefault_mode = ${JSON.stringify(permission)}\n${trustToml}`,
  )
  for (const [name, files] of Object.entries(bundles ?? {})) {
    await writeBundleFiles(join(dir, ".hya/bundles", name), files)
  }
  if (fakeModel) {
    const hyaDataDir = join(env.data!, "hya")
    await mkdir(hyaDataDir, { recursive: true })
    const limit = contextLimit ? `limit = { context = ${contextLimit} }\n` : ""
    const modelsToml = modelIds.map((id) => {
      const modalities = modelModalities?.[id]
      const modalitiesToml = modalities ? `modalities = { input = ${JSON.stringify(modalities)} }\n` : ""
      return `\n[[providers.fake.models]]\nid = ${JSON.stringify(id)}\n${limit}${modalitiesToml}`
    }).join("")
    await writeFile(
      join(hyaCfgDir, "config.toml"),
      `schema_version = 3\ndefault_model = ${JSON.stringify(fakeModelRef)}\n` +
        agentsToml(agentModels) +
        mcpToml(mcpServers) +
        "\n[plugins]\n",
    )
    await writeFile(
      join(hyaCfgDir, "models.toml"),
      "schema_version = 1\n\n" +
        "[providers.fake]\n" +
        `kind = ${JSON.stringify(providerKinds[protocol])}\n` +
        `base_url = ${JSON.stringify(fakeModel.baseUrl)}\n` +
        `api_key = "e2e-test-key"\n` +
        modelsToml,
    )
    await writeFile(
      join(hyaDataDir, "auth.json"),
      JSON.stringify({ fake: { type: "api", token: "e2e-test-key" } }) + "\n",
    )
  } else if (mcpServers) {
    // No fake model: the offline echo model, plus the MCP servers.
    await writeFile(join(hyaCfgDir, "config.toml"), `schema_version = 3\n${mcpToml(mcpServers)}`)
  }
  const isolated = {
    HOME: env.home!,
    XDG_CONFIG_HOME: env.config!,
    XDG_DATA_HOME: env.data!,
    XDG_STATE_HOME: env.state!,
    XDG_CACHE_HOME: env.cache!,
    HYA_DISABLE_LOCAL_DISCOVERY: "1",
    HYA_DISABLE_MODELS_FETCH: "1",
    HYA_EPHEMERAL_UNWATCHED_GRACE_MS: "150",
  }
  for (const [name, files] of Object.entries(setup.userBundles ?? {})) {
    await installBundleFixture(root, name, files, isolated)
  }
  return { dir, env: isolated }
}

export async function startBackend(root: string, setup: BackendSetup): Promise<{ child: ChildProcess; backend: Backend }> {
  const { dir, env } = await prepareBackend(root, setup)
  const { HYA_MODEL: _model, HYA_HOME: _hyaHome, ...inherited } = process.env
  const args = ["server", "run", "--bind", "127.0.0.1:0", "--db", join(root, "hya.db"), ...(setup.bare ? ["--bare"] : [])]
  const child = spawn(hyaBin, args, {
    cwd: dir,
    env: { ...inherited, ...env },
    stdio: ["ignore", "pipe", "pipe"],
  })
  return new Promise((resolve, reject) => {
    let output = ""
    const onData = (chunk: Buffer) => {
      output += chunk.toString()
      const match = /hya server listening on (\S+)/.exec(output)
      if (match) resolve({ child, backend: { url: match[1]!, dir } })
    }
    child.stdout!.on("data", onData)
    child.stderr!.on("data", (chunk: Buffer) => (output += chunk.toString()))
    child.once("error", reject)
    child.once("exit", (code) => reject(new Error(`hya server exited (${code}): ${output.slice(-2000)}`)))
  })
}

export function requireHya(): void {
  if (!existsSync(hyaBin)) {
    throw new Error(`hya binary not found at ${hyaBin}; run \`cargo build -p hya-backend --bin hya\` or set HYA_BIN`)
  }
}


/** One v1 HTTP/JSON call against `backend` (a second client next to the TUI); a scoped rpc names `backend.dir` in its `directory` field. */
export async function api<T>(backend: Backend, method: string, path: string, body?: unknown): Promise<T> {
  const response = await fetch(`${backend.url}${path}`, {
    method,
    headers: body === undefined ? {} : { "content-type": "application/json" },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  })
  const text = await response.text()
  if (!response.ok) throw new Error(`${method} ${path}: HTTP ${response.status} ${text}`)
  return text ? (JSON.parse(text) as T) : (undefined as T)
}


/** argv that runs packages/hya-tui against `backend`. */
export function hyaTui(backend: Backend): string[] {
  return ["bun", tuiMain, "--server", backend.url, "--dir", backend.dir]
}

