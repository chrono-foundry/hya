/**
 * `bun run dev`: the TUI against a mock backend, reloading as you edit.
 * Starts the dev server (mock hya.v2 + the dev page) and dev/tui.ts, which
 * restarts the TUI on source changes, either in the WebUI host shown on the
 * page or, with --terminal, in this terminal. Bundle TUIs reload in place
 * when their folder changes. Scenarios (dev/scenario.ts) come from
 * dev/scenarios/ and each loaded bundle's tui/ folder. With --proxy the TUI
 * talks to a real server instead, and the page saves what it saw as a
 * scenario (dev/record.ts).
 *
 * Usage: bun run dev [--terminal] [--scenario NAME | --proxy URL] [--port 7680] [--tui-port PORT] [--bundles DIR] [--bundle DIR]... [--dir DIR]
 *        bun run dev sync-fixtures [--bundles DIR]   (dev/syncFixtures.ts)
 */
import { existsSync, mkdtempSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { discoverTuiBundles, type BundleSource } from "./bundles"
import { builtinScenarios, loadScenarios, scenarioFiles } from "./scenarioRunner"
import { startDevServer } from "./server"
import { syncFixtures } from "./syncFixtures"

const usage = `Usage: bun run dev [options]
       bun run dev sync-fixtures [--bundles DIR]   refresh test/fixtures/registry-bundles

  --terminal      run the TUI in this terminal instead of the dev page
  --scenario NAME start in this scenario (default: empty); the page switches scenarios
  --proxy URL     send the TUI's requests to the hya server at URL instead of the
                  mock; the page saves what the TUI saw as a scenario
  --port N        dev page and mock backend port (default 7680; 0 picks a free one)
  --tui-port N    terminal page port (default: --port + 1)
  --bundles DIR   load every bundle with a TUI under DIR
                  (default: hya-bundles/bundles beside this checkout, if present)
  --bundle DIR    load the bundle in DIR (repeatable; replaces the --bundles default)
  --dir DIR       the TUI's working directory (default: the current directory)
`

const root = resolve(import.meta.dir, "..")
const defaultBundles = resolve(root, "../../../hya-bundles/bundles")

function parse(argv: string[]) {
  let port = 7680
  let tuiPort: number | undefined
  let bundlesRoot: string | undefined
  const bundleDirs: string[] = []
  let dir = process.cwd()
  let terminal = false
  let scenario: string | undefined
  let proxy: string | undefined
  for (let i = 0; i < argv.length; i++) {
    const flag = argv[i]
    if (flag === "-h" || flag === "--help") return undefined
    if (flag === "--terminal") {
      terminal = true
      continue
    }
    const value = argv[++i]
    if (value === undefined) throw new Error(`${flag} needs a value`)
    if (flag === "--port" && /^\d+$/.test(value)) port = Number(value)
    else if (flag === "--tui-port" && /^\d+$/.test(value)) tuiPort = Number(value)
    else if (flag === "--bundles") bundlesRoot = resolve(value)
    else if (flag === "--bundle") bundleDirs.push(resolve(value))
    else if (flag === "--dir") dir = resolve(value)
    else if (flag === "--scenario") scenario = value
    else if (flag === "--proxy" && URL.canParse(value)) proxy = value
    else throw new Error(`unknown or invalid option ${flag} ${value}`)
  }
  if (proxy && scenario) throw new Error("--proxy and --scenario cannot be combined")
  return { port, tuiPort: tuiPort ?? port + 1, bundlesRoot, bundleDirs, dir, terminal, scenario, proxy }
}

function bundleSources(options: NonNullable<ReturnType<typeof parse>>): BundleSource[] {
  if (options.bundleDirs.length) return options.bundleDirs.flatMap((dir) => discoverTuiBundles(dir))
  const rootDir = options.bundlesRoot ?? (existsSync(defaultBundles) ? defaultBundles : undefined)
  if (!rootDir) return []
  if (!existsSync(rootDir)) throw new Error(`--bundles ${rootDir} does not exist`)
  return discoverTuiBundles(rootDir)
}

if (process.argv[2] === "sync-fixtures") {
  const [flag, value] = process.argv.slice(3)
  if (flag !== undefined && (flag !== "--bundles" || !value)) {
    process.stderr.write(usage)
    process.exit(2)
  }
  const root = resolve(value ?? defaultBundles)
  const head = Bun.spawnSync(["git", "-C", root, "log", "-1", "--format=%h %s"]).stdout.toString().trim()
  for (const [id, files] of Object.entries(syncFixtures(root))) process.stdout.write(`${id}: ${files.join(" ")}\n`)
  process.stdout.write(`synced from ${root}${head ? ` at ${head}` : ""}\n`)
  process.exit(0)
}

let options: ReturnType<typeof parse>
try {
  options = parse(process.argv.slice(2))
} catch (error) {
  process.stderr.write(`${error instanceof Error ? error.message : String(error)}\n${usage}`)
  process.exit(2)
}
if (!options) {
  process.stdout.write(usage)
  process.exit(0)
}

// With --proxy the real server serves the bundle TUIs.
const bundles = options.proxy ? [] : bundleSources(options)
const scenarios = await loadScenarios(scenarioFiles(builtinScenarios, bundles))
for (const entry of scenarios) if (entry.error) process.stderr.write(`hya TUI dev: scenario not loaded: ${entry.error}\n`)
if (options.scenario && !scenarios.some((e) => e.id === options.scenario && e.scenario)) {
  process.stderr.write(`--scenario ${options.scenario}: no such loaded scenario; loaded: ${scenarios.filter((e) => e.scenario).map((e) => e.id).join(", ")}\n`)
  process.exit(2)
}
const home = mkdtempSync(join(tmpdir(), "hya-tui-dev-home-"))
const server = startDevServer({
  port: options.port,
  bundles,
  scenarios,
  ...(options.scenario ? { scenario: options.scenario } : {}),
  watch: true,
  tuiUrl: options.terminal ? undefined : `http://127.0.0.1:${options.tuiPort}/`,
  seed: { directory: options.dir, autoReply: (text) => `(mock reply) ${text}` },
  galleryDir: join(home, "gallery"),
  ...(options.proxy ? { proxy: options.proxy } : {}),
})
process.stdout.write(`hya TUI dev: ${options.terminal ? "controls at" : "open"} ${server.url}/\n`)
if (options.proxy) process.stdout.write(`  proxying to ${options.proxy}; save a recording on the page\n`)
process.stdout.write(`  gallery ${server.url}/__dev/gallery/ (frames as text in ${join(home, "gallery")})\n`)
process.stdout.write(`  ${bundles.length} bundle TUI${bundles.length === 1 ? "" : "s"}${bundles.length ? `: ${bundles.map((b) => b.id).join(", ")}` : ""}\n`)

const tui = [process.execPath, join(import.meta.dir, "tui.ts"), "--server", server.url, "--dir", options.dir]
const env = { ...process.env, HYA_HOME: home }
// In the terminal the TUI owns stdin and the user quits it there; its exit ends the run.
const host = options.terminal
  ? Bun.spawn(tui, { env, stdin: "inherit", stdout: "inherit", stderr: "inherit" })
  : Bun.spawn([process.execPath, resolve(root, "../hya-tui-web/src/main.ts"), "--port", String(options.tuiPort), "--cwd", options.dir, "--", ...tui], { env, stdout: "inherit", stderr: "inherit" })

let stopping = false
// A closing terminal sends more signals while this runs; only the first one stops.
async function stop(code: number): Promise<void> {
  if (stopping) return
  stopping = true
  host.kill("SIGTERM")
  await host.exited
  await server.stop()
  rmSync(home, { recursive: true, force: true })
  process.exit(code)
}
for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"] as const) process.on(signal, () => void stop(0))
void host.exited.then((code) => {
  if (stopping) return
  if (options.terminal) return void stop(code)
  process.stderr.write(`hya TUI dev: the terminal host exited (${code})\n`)
  void stop(1)
})
