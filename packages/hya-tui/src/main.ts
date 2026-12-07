import { existsSync, statSync } from "node:fs"
import { join } from "node:path"
import { reloadFileEnv, startupMark, supervisedEnv, takeExitFile, takeReloadState, takeSupervision } from "./reload"

function useCompiledBundle(compiled: string): boolean {
  if (process.env.HYA_TUI_SOURCE === "1") return false
  let mtime: number; try { mtime = statSync(compiled).mtimeMs } catch { return false }
  const root = join(import.meta.dir, ".."); if (!existsSync(join(root, "test"))) return true
  for (const rel of ["build.ts", "src/tui.ts", "src/cli.ts", "src/reload.ts", "src/app/run.tsx", "src/app/controller.ts"]) { try { if (statSync(join(root, rel)).mtimeMs > mtime) return false } catch {} }
  return true
}
const isApp = Boolean(process.env[reloadFileEnv] || process.env[supervisedEnv] === "1")
startupMark(isApp ? "tui_app_entry" : "tui_supervisor_entry")
const run = isApp ? async () => {
  const supervision = takeSupervision(process.env), exitFile = takeExitFile(process.env), reloaded = takeReloadState(process.env), compiled = join(import.meta.dir, "../dist/app.js")
  const { app } = await import(useCompiledBundle(compiled) ? compiled : "./source")
  await app({ argv: process.argv.slice(2), ...(supervision ? { supervision } : {}), ...(exitFile ? { exitFile } : {}), ...(reloaded ? { reloaded } : {}) })
} : async () => {
  const [{ randomUUID }, { tmpdir }, { supervise }] = await Promise.all([import("node:crypto"), import("node:os"), import("./reload")])
  process.exit(await supervise({ bun: process.execPath, entry: import.meta.path, argv: process.argv.slice(2), env: process.env, file: join(tmpdir(), `hya-tui-reload-${process.pid}-${randomUUID()}.json`) }))
}
void run().catch((e: unknown) => { process.stderr.write(`hya-tui: ${String(e)}\n`); process.exitCode = 1 })
