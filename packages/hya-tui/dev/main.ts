import { existsSync, mkdtempSync, rmSync, watch } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { discoverTuiBundles, FakeBackend, tuiCatalogEntry } from "../test/support/mockBackend"

const root = resolve(import.meta.dir, ".."), defaultBundles = resolve(root, "../../../hya-bundles/bundles")
const usage = "Usage: bun run dev [--terminal] [--port 7680] [--tui-port PORT] [--bundles DIR] [--bundle DIR]... [--dir DIR]\n"
let port = 7680, tuiPort: number | undefined, bundlesRoot: string | undefined, dir = process.cwd(), terminal = false
const bundleDirs: string[] = []
for (let i = 2; i < process.argv.length; i++) {
  const f = process.argv[i]
  if (f === "-h" || f === "--help") { process.stdout.write(usage); process.exit(0) }
  if (f === "--terminal") { terminal = true; continue }
  const v = process.argv[++i]; if (!v) { process.stderr.write(`${f} needs a value\n${usage}`); process.exit(2) }
  if (f === "--port" && /^\d+$/.test(v)) port = Number(v)
  else if (f === "--tui-port" && /^\d+$/.test(v)) tuiPort = Number(v)
  else if (f === "--bundles") bundlesRoot = resolve(v)
  else if (f === "--bundle") bundleDirs.push(resolve(v))
  else if (f === "--dir") dir = resolve(v)
  else { process.stderr.write(`unknown option ${f}\n${usage}`); process.exit(2) }
}
tuiPort ??= port + 1
const bRoot = bundlesRoot ?? (existsSync(defaultBundles) ? defaultBundles : undefined)
const bundles = bundleDirs.length ? bundleDirs.flatMap((d) => discoverTuiBundles(d)) : bRoot ? discoverTuiBundles(bRoot) : []
const backend = new FakeBackend({ directory: dir, autoReply: (text) => `(mock reply) ${text}`, tuiExtensions: bundles.map((b) => tuiCatalogEntry(b.dir)) })
const server = Bun.serve({ port, hostname: "127.0.0.1", idleTimeout: 0, fetch: async (req) => backend.fetcher(req.url, { method: req.method, headers: req.headers, body: req.method === "GET" || req.method === "HEAD" ? undefined : await req.text(), signal: req.signal }) })
const home = mkdtempSync(join(tmpdir(), "hya-tui-dev-")), env = { ...process.env, HYA_HOME: home, HYA_TUI_SOURCE: "1" }
const tuiCmd = [process.execPath, join(root, "src/main.ts"), "--server", server.url.toString().replace(/\/$/, ""), "--dir", dir]
process.stdout.write(`hya TUI dev: mock backend ${server.url}${terminal ? "" : ` · open http://127.0.0.1:${tuiPort}/`}\n`)
const spawnHost = () => terminal ? Bun.spawn(tuiCmd, { env, stdin: "inherit", stdout: "inherit", stderr: "inherit" }) : Bun.spawn([process.execPath, resolve(root, "../hya-tui-web/src/main.ts"), "--port", String(tuiPort), "--cwd", dir, "--", ...tuiCmd], { env, stdout: "inherit", stderr: "inherit" })
let host: Bun.Subprocess | undefined, stopping = false, restarting = false, timer: Timer | undefined, restartChain: Promise<void> = Promise.resolve()
const stop = async (code: number) => {
  if (stopping) return
  stopping = true
  watcher.close()
  if (timer) clearTimeout(timer)
  const proc = host
  if (proc) { proc.kill("SIGTERM"); await proc.exited }
  server.stop(true)
  rmSync(home, { recursive: true, force: true })
  process.exit(code)
}
const startHost = () => {
  const proc = spawnHost()
  host = proc
  void proc.exited.then((code) => {
    if (!stopping && !restarting && host === proc) void stop(terminal ? code : 1)
  })
  return proc
}
const restartHost = () => {
  restartChain = restartChain.then(async () => {
    if (stopping) return
    restarting = true
    const prev = host
    if (prev) { prev.kill("SIGTERM"); await prev.exited }
    if (!stopping) startHost()
    restarting = false
  })
}
const watcher = watch(join(root, "src"), { recursive: true }, () => { if (stopping) return; if (timer) clearTimeout(timer); timer = setTimeout(restartHost, 150) })
for (const sig of ["SIGINT", "SIGTERM", "SIGHUP"] as const) process.on(sig, () => void stop(0))
startHost()
