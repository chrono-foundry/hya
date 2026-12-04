/**
 * `bun run dev`: the TUI against a mock backend in the browser, reloading as
 * you edit. Starts the dev server (mock hya.v2 + the dev page) and the WebUI
 * host running dev/tui.ts, which restarts the TUI on source changes; bundle
 * TUIs reload in place when their folder changes.
 *
 * Usage: bun run dev [--port 7680] [--tui-port PORT] [--bundles DIR] [--bundle DIR]... [--dir DIR]
 */
import { existsSync, mkdtempSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { discoverTuiBundles, type BundleSource } from "./bundles"
import { startDevServer } from "./server"

const usage = `Usage: bun run dev [options]

  --port N        dev page and mock backend port (default 7680)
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
  for (let i = 0; i < argv.length; i++) {
    const flag = argv[i]
    if (flag === "-h" || flag === "--help") return undefined
    const value = argv[++i]
    if (value === undefined) throw new Error(`${flag} needs a value`)
    if (flag === "--port" && /^\d+$/.test(value)) port = Number(value)
    else if (flag === "--tui-port" && /^\d+$/.test(value)) tuiPort = Number(value)
    else if (flag === "--bundles") bundlesRoot = resolve(value)
    else if (flag === "--bundle") bundleDirs.push(resolve(value))
    else if (flag === "--dir") dir = resolve(value)
    else throw new Error(`unknown or invalid option ${flag} ${value}`)
  }
  return { port, tuiPort: tuiPort ?? port + 1, bundlesRoot, bundleDirs, dir }
}

function bundleSources(options: NonNullable<ReturnType<typeof parse>>): BundleSource[] {
  if (options.bundleDirs.length) return options.bundleDirs.flatMap((dir) => discoverTuiBundles(dir))
  const rootDir = options.bundlesRoot ?? (existsSync(defaultBundles) ? defaultBundles : undefined)
  if (!rootDir) return []
  if (!existsSync(rootDir)) throw new Error(`--bundles ${rootDir} does not exist`)
  return discoverTuiBundles(rootDir)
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

const bundles = bundleSources(options)
const home = mkdtempSync(join(tmpdir(), "hya-tui-dev-home-"))
const tuiUrl = `http://127.0.0.1:${options.tuiPort}/`
const server = startDevServer({
  port: options.port,
  bundles,
  watch: true,
  tuiUrl,
  seed: { directory: options.dir, autoReply: (text) => `(mock reply) ${text}` },
})
const host = Bun.spawn([
  process.execPath, resolve(root, "../hya-tui-web/src/main.ts"), "--port", String(options.tuiPort), "--cwd", options.dir, "--",
  process.execPath, join(import.meta.dir, "tui.ts"), "--server", server.url, "--dir", options.dir,
], { env: { ...process.env, HYA_HOME: home }, stdout: "inherit", stderr: "inherit" })

process.stdout.write(`hya TUI dev: open ${server.url}/\n`)
process.stdout.write(`  ${bundles.length} bundle TUI${bundles.length === 1 ? "" : "s"}${bundles.length ? `: ${bundles.map((b) => b.id).join(", ")}` : ""}\n`)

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
  process.stderr.write(`hya TUI dev: the terminal host exited (${code})\n`)
  void stop(1)
})
