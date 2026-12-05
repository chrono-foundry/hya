/**
 * The command the dev page's terminal runs: the TUI from source against the
 * dev server, started again whenever its source changes.
 *
 * Usage: bun dev/tui.ts --server URL [TUI arguments...]
 *
 * Like src/supervisor.ts it is the app's parent on the same terminal and
 * forwards SIGINT, SIGTERM, and SIGHUP; the app ends itself when this
 * process goes away. A restart reopens the session the TUI had open (the
 * dev server knows it), so only the unsent draft and view state are lost.
 * The mock state lives in the dev server and survives.
 */
import { randomUUID } from "node:crypto"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { reloadFileEnv, supervisorEnv } from "../src/reload"
import type { DevState } from "./server"
import { watchTrees } from "./watch"

const root = resolve(import.meta.dir, "..")
const entry = join(root, "src/main.ts")
const watched = [join(root, "src"), resolve(root, "../hya-tui-sdk/src")]

const argv = process.argv.slice(2)
const serverAt = argv.indexOf("--server")
const server = serverAt >= 0 ? argv[serverAt + 1] : undefined
if (!server) {
  process.stderr.write("usage: bun dev/tui.ts --server URL [TUI arguments...]\n")
  process.exit(2)
}

const env = {
  ...process.env,
  // Run src/, never a dist/app.js build that predates the edit (main.ts checks only a few files' mtimes).
  HYA_TUI_SOURCE: "1",
  // The app role, and its exit when this process is gone.
  [reloadFileEnv]: join(tmpdir(), `hya-tui-dev-${process.pid}-${randomUUID()}.json`),
  [supervisorEnv]: String(process.pid),
}

async function openSession(): Promise<string | undefined> {
  const state = await (await fetch(`${server}/__dev/state`)).json() as DevState
  return state.session
}

/** `argv` with `--session` set to `session` (and no `--continue`/`--resume`, which it replaces). */
function withSession(args: string[], session: string | undefined): string[] {
  const out: string[] = []
  for (let i = 0; i < args.length; i++) {
    if (args[i] === "--session") { i++; continue }
    if (args[i] === "--continue" || args[i] === "--resume") {
      if (args[i] === "--resume" && args[i + 1] && !args[i + 1]!.startsWith("--")) i++
      continue
    }
    out.push(args[i]!)
  }
  return session ? [...out, "--session", session] : out
}

let app = Bun.spawn([process.execPath, entry, ...argv], { env, stdin: "inherit", stdout: "inherit", stderr: "inherit" })
let restarting = false
let stopping = false

for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"] as const) {
  process.on(signal, () => {
    stopping = true
    // After a crash there is no app to end, and the terminal sends the signal here.
    if (app.exitCode !== null || app.signalCode !== null) process.exit(130)
    app.kill(signal)
  })
}

const unwatch = watchTrees(watched, async () => {
  if (restarting || stopping) return
  restarting = true
  const session = await openSession()
  app.kill("SIGTERM")
  await app.exited
  // Clear what the old app left before the new one draws.
  process.stdout.write("\x1b[2J\x1b[H")
  app = Bun.spawn([process.execPath, entry, ...withSession(argv, session)], { env, stdin: "inherit", stdout: "inherit", stderr: "inherit" })
  restarting = false
  void watchExit()
}, 150)

async function watchExit(): Promise<void> {
  const current = app
  const code = await current.exited
  if (current !== app || restarting) return
  if (stopping || code === 0) {
    unwatch()
    process.exit(code)
  }
  // A crash (often the edit itself): wait for the next save instead of leaving the tab dead.
  process.stdout.write(`\r\nhya-tui-dev: the TUI exited with code ${code}; it restarts on the next source change (Ctrl+C quits).\r\n`)
}
void watchExit()
