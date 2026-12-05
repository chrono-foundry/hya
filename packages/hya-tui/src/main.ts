/**
 * Entry point: `bun packages/hya-tui/src/main.ts [--server URL | --grpc HOST:PORT] [--dir PATH] [--hya PATH] [--db PATH] [--continue | --session ID | --resume [ID]] [--web-tab]`
 * (src/cli.ts `usage`). Without either explicit transport the TUI starts its own `hya server` (src/launch.ts).
 *
 * One file, two roles (src/reload.ts): the Bun supervisor (src/supervisor.ts)
 * starts this file again as the app and reloads it after `hya server restart`.
 * The supervisor sets `HYA_TUI_RELOAD_FILE` to mark the app process.
 */
import { startupMark } from "./startup"
import { existsSync, statSync } from "node:fs"
import { join } from "node:path"
import { reloadFileEnv, supervisedEnv, takeReloadState, takeSupervision } from "./reload"

/** Check whether the precompiled bundle is present and fresh (dev checkouts fall back to source if stale). */
function useCompiledBundle(compiled: string): boolean {
  if (process.env.HYA_TUI_SOURCE === "1") return false
  let builtMtime: number
  try {
    builtMtime = statSync(compiled).mtimeMs
  } catch {
    return false
  }
  // Releases ship without `test/`; skip staleness checks there.
  const root = join(import.meta.dir, "..")
  if (!existsSync(join(root, "test"))) return true
  const watch = ["build.ts", "src/tui.ts", "src/cli.ts", "src/app/run.tsx", "src/app/App.tsx", "src/app/controller.ts", "src/app/backendLifecycle.ts"]
  for (const rel of watch) {
    try {
      if (statSync(join(root, rel)).mtimeMs > builtMtime) return false
    } catch { /* ignore missing */ }
  }
  return true
}

async function app(): Promise<void> {
  const argv = process.argv.slice(2)
  const supervision = takeSupervision(process.env)
  const reloaded = takeReloadState(process.env)
  // Dynamic on purpose: the supervisor never loads the renderer, Solid, or the app.
  const compiled = join(import.meta.dir, "../dist/app.js")
  const built = useCompiledBundle(compiled)
  const { app: start } = await import(built ? compiled : "./source")
  await start({ argv, ...(supervision ? { supervision } : {}), ...(reloaded ? { reloaded } : {}) })
}

async function supervisor(): Promise<void> {
  const [{ randomUUID }, { tmpdir }, { supervise }] = await Promise.all([
    import("node:crypto"),
    import("node:os"),
    import("./supervisor"),
  ])
  const code = await supervise({
    bun: process.execPath,
    entry: import.meta.path,
    argv: process.argv.slice(2),
    env: process.env,
    file: join(tmpdir(), `hya-tui-reload-${process.pid}-${randomUUID()}.json`),
  })
  process.exit(code)
}

const isApp = Boolean(process.env[reloadFileEnv] || process.env[supervisedEnv] === "1")
startupMark(isApp ? "tui_app_entry" : "tui_supervisor_entry")
const role = isApp ? app : supervisor
void role().catch((error: unknown) => {
  process.stderr.write(`hya-tui: ${String(error)}\n`)
  process.exitCode = 1
})
