// Consolidated real-process lifecycle seam suite for the persistent backend
// daemon (ADR-0022, ADR-0023): launch errors, auto-start, archive/resume,
// empty session reaping, Ctrl+D/SIGKILL orphan cleanup, cold startup trace,
// stop+/reconnect, restart hot-update, and multi-client crash recovery.
import { execFileSync } from "node:child_process"
import { chmod, readFile, writeFile } from "node:fs/promises"
import { createServer } from "node:net"
import { join, resolve } from "node:path"
import { fileURLToPath } from "node:url"
import { Tui, terminalDriver } from "./harness"
import {
  api, createSession, daemon, daemonStatus, expect, expectStatus, fakeModelRef, hangStep, hyaBin,
  launchTest as test, pollIntervals, selfLaunch, showStatusView, statusSessionId, textStep, tuiInstances, tuiMain,
  workspaceDb, type Backend, type Workspace,
} from "./hya"

async function prompt(term: Tui, text: string): Promise<void> { await term.type(text); await term.waitForText(text); await term.press("Enter") }
const alive = (pid: number): boolean => { try { process.kill(pid, 0); return true } catch { return false } }

async function statusField(term: Tui, pattern: RegExp, expected?: string): Promise<string> {
  let value: string | undefined
  await expect.poll(async () => {
    await showStatusView(term)
    value = pattern.exec(await term.text())?.[1]
    return value !== undefined && (expected === undefined || value === expected)
  }, { timeout: 30_000, message: `status never showed ${expected ?? pattern}` }).toBe(true)
  return value!
}
const statusPid = async (term: Tui, expected?: number) => Number(await statusField(term, /Backend\s+daemon · pid (\d+)/, expected?.toString()))
const backendOf = async (w: Workspace): Promise<Backend> => ({ url: (await daemonStatus(w))!.url, dir: w.dir })
const sessionInfo = (b: Backend, id: string) => api<{ id: string; title?: string; archived?: boolean; busy?: boolean }>(b, "GET", `/v2/sessions/${id}`)
const listedIds = async (url: string, q = "") => ((await (await fetch(`${url}/v2/sessions${q}`)).json()) as { sessions?: { id: string }[] }).sessions?.map((r) => r.id) ?? []

function tuiPids(dir: string): number[] {
  return execFileSync("ps", ["-axo", "pid=,command="]).toString().split("\n")
    .map((l) => l.trim().split(/\s+/)).filter((a) => a[2] === tuiMain && a.join(" ").includes(`--dir ${dir}`)).map((a) => Number(a[0]))
}
function servePids(w: Workspace): number[] {
  try {
    const db = workspaceDb(w).replace(/[.*+?^${}()|[\]\\]/g, "\\$&")
    return execFileSync("pgrep", ["-f", `server run .*--db ${db}`]).toString().split("\n").filter(Boolean).map(Number)
  } catch { return [] }
}
function tabTuis(w: Workspace): number[] {
  return execFileSync("ps", ["-axo", "pid=,command="]).toString().split("\n")
    .filter((l) => l.includes("--web-tab") && l.includes(w.dir) && !l.includes("--cwd")).map((l) => Number(l.trim().split(/\s+/)[0]))
}
function freePort(): Promise<number> {
  return new Promise((res, rej) => {
    const s = createServer(); s.once("error", rej)
    s.listen(0, "127.0.0.1", () => { const a = s.address(); s.close(() => res(typeof a === "object" && a ? a.port : 0)) })
  })
}

const repoRoot = fileURLToPath(new URL("../../..", import.meta.url))
// See hya-bare.spec.ts: a prebuilt binary may carry another checkout's compile-time path.
const checkoutPackageEnv: Record<string, string> = { HYA_TUI_DIR: resolve(repoRoot, "packages/hya-tui"), HYA_TUI_WEB_DIR: resolve(repoRoot, "packages/hya-tui-web") }
function bareHya(w: Workspace, port: number): [string[], { cwd: string; env: Record<string, string> }] {
  const { HYA_TUI_DIR: _t, HYA_TUI_WEB_DIR: _w, ...env } = w.env
  return [[hyaBin, "--web-port", String(port)], { cwd: w.dir, env: { ...env, ...checkoutPackageEnv } }]
}

test.describe("daemon launch errors", () => {
  test("reports missing HYA_BIN and failing server startup with exit code 1", async ({ tui, workspace }) => {
    const missing = await tui(...selfLaunch(workspace, [], { env: { HYA_BIN: join(workspace.root, "no-such-hya") } }))
    await missing.waitForText("could not reach or start the hya server: hya binary not found: HYA_BIN=")
    expect(await missing.waitForExit()).toBe(1)

    const broken = join(workspace.root, "broken-hya")
    await writeFile(broken, "#!/bin/sh\necho 'error: config is broken at line 3' >&2\nexit 2\n")
    await chmod(broken, 0o755)
    const failed = await tui(...selfLaunch(workspace, [], { env: { HYA_BIN: broken } }))
    await failed.waitForText("hya server start exited with code 2")
    await failed.waitForText("error: config is broken at line 3")
    expect(await failed.waitForExit()).toBe(1)
  })
})

test.describe("daemon lifecycle, archive/resume, and empty-session reap", () => {
  test.use({ model: { steps: [textStep("Launched and replying."), textStep("Second reply."), textStep("Spare.")] } })

  test("auto-starts daemon and drops unused empty sessions on /exit while keeping daemon alive", async ({ tui, workspace }) => {
    const term = await tui(...selfLaunch(workspace))
    await term.waitForText("Message, !shell, or @file · / commands", 30_000)
    const id = await statusSessionId(term), pid = await statusPid(term), backend = await backendOf(workspace)

    await prompt(term, "remember this")
    await term.waitForText("Launched and replying.", 20_000)
    await term.waitForIdle()

    const empty = await createSession(term, { previousId: id })
    await term.waitForText("No messages yet")
    expect(empty).not.toBe(id)
    expect(await listedIds(backend.url)).toContain(empty)
    await prompt(term, "/exit")
    expect(await term.waitForExit(20_000)).toBe(0)
    expect((await daemonStatus(workspace))?.pid).toBe(pid)
    await expect.poll(() => listedIds(backend.url), { timeout: 20_000, intervals: pollIntervals }).not.toContain(empty)
  })

  test("archives used session on /exit, skips archived on --continue, and unarchives on --resume", async ({ tui, workspace }) => {
    test.setTimeout(60_000)
    const term = await tui(...selfLaunch(workspace))
    await term.waitForText("Message, !shell, or @file · / commands", 30_000)
    const id = await statusSessionId(term), pid = await statusPid(term), backend = await backendOf(workspace)
    const { session: older } = await api<{ session: { id: string } }>(backend, "POST", "/v2/sessions", { model: fakeModelRef, workdir: backend.dir })
    await api(backend, "PATCH", `/v2/sessions/${older.id}`, { title: "Older work" })

    await prompt(term, "remember this")
    await term.waitForText("Launched and replying.", 20_000)
    await term.waitForIdle()
    await prompt(term, "/exit")
    expect(await term.waitForExit(20_000)).toBe(0)
    expect((await sessionInfo(backend, id)).archived).toBe(true)

    const cont = await tui(...selfLaunch(workspace, ["--continue"]))
    await expectStatus(cont, "Session", "Older work")
    expect(await statusPid(cont)).toBe(pid)

    const resumed = await tui(...selfLaunch(workspace, ["--resume", id]))
    await resumed.waitForText("Launched and replying.", 30_000)
    expect((await sessionInfo(backend, id)).archived ?? false).toBe(false)
  })
})

test.describe("background exit with running turn", () => {
  test.use({ model: { steps: [hangStep(60_000), textStep("Spare.")] } })

  test("Ctrl+D leaves running turn unarchived and running in the daemon", async ({ tui, workspace, fakeModel }) => {
    const term = await tui(...selfLaunch(workspace))
    await term.waitForText("Message, !shell, or @file · / commands", 30_000)
    const id = await statusSessionId(term), backend = await backendOf(workspace)
    await prompt(term, "a long job")
    await expect.poll(() => fakeModel!.pendingHangs(), { timeout: 20_000, intervals: pollIntervals }).toBe(1)
    await term.press("Control+d")
    expect(await term.waitForExit(20_000)).toBe(0)
    expect((await sessionInfo(backend, id)).busy).toBe(true)
    expect((await sessionInfo(backend, id)).archived ?? false).toBe(false)
    fakeModel!.release()
    await expect.poll(async () => (await sessionInfo(backend, id)).busy ?? false, { timeout: 20_000, intervals: pollIntervals }).toBe(false)
    expect(await listedIds(backend.url)).toContain(id)
  })
})

test.describe("SIGKILL orphan cleanup", () => {
  test.use({ model: { steps: [textStep("Kept reply.")] } })

  test("SIGKILLed TUI has its unused empty session reaped by the daemon", async ({ tui, workspace }) => {
    const victim = await tui(...selfLaunch(workspace))
    await victim.waitForText("Message, !shell, or @file · / commands", 30_000)
    const id = await statusSessionId(victim), backend = await backendOf(workspace)
    await prompt(victim, "a long job")
    await victim.waitForText("Kept reply.", 20_000)
    await victim.waitForIdle()
    const empty = await createSession(victim, { previousId: id })
    expect(empty).not.toBe(id)
    await victim.waitForText("No messages yet")
    expect(await listedIds(backend.url)).toContain(empty)
    const supervisors = tuiInstances(tuiPids(workspace.dir))
    expect(supervisors).toHaveLength(1)
    process.kill(supervisors[0]!, "SIGKILL")
    await expect.poll(() => tuiPids(workspace.dir).length, { timeout: 10_000, intervals: pollIntervals }).toBe(0)
    await expect.poll(() => listedIds(backend.url), { timeout: 20_000, intervals: pollIntervals }).not.toContain(empty)
  })
})

test.describe("cold startup trace", () => {
  test("cold startup via bare hya loads extensions cleanly without connection errors", async ({ tui, workspace }) => {
    test.setTimeout(60_000)
    const trace = join(workspace.dir, "cold.jsonl")
    const cold = await tui(["bun", resolve("e2e/fixtures/startup-launch.ts"), hyaBin, "--web-port", "0"], {
      cwd: workspace.dir,
      env: { ...workspace.env, HYA_TUI_DIR: resolve("../hya-tui"), HYA_TUI_WEB_DIR: resolve("."), HYA_STARTUP_TRACE_FILE: trace },
    })
    await cold.waitForText("Message, !shell, or @file · / commands", 60_000)
    await expect.poll(async () => await readFile(trace, "utf8").catch(() => ""), { timeout: 30_000, intervals: pollIntervals }).toMatch(/tui_extensions_(loaded|failed)/)
    const raw = await readFile(trace, "utf8")
    expect(raw).not.toContain("tui_extensions_failed")
    expect(raw).not.toContain("Connection failed")
    await cold.press("Control+d")
    expect(await cold.waitForExit(20_000)).toBe(0)
  })
})

test.describe("daemon stop and /reconnect", () => {
  test.use({ model: { steps: [textStep("Before the stop."), textStep("After the new server.")] } })

  test("hya server stop pauses the TUI until /reconnect starts a new daemon", async ({ tui, workspace }) => {
    await writeFile(join(workspace.env.XDG_CONFIG_HOME!, "hya", "tui.toml"), 'version = 2\n[statusline]\nsegments = ["model", "connection"]\n')
    const term = await tui(...selfLaunch(workspace))
    await term.waitForText("Message, !shell, or @file · / commands", 30_000)
    const beforeStop = await statusPid(term)
    await prompt(term, "first prompt")
    await term.waitForText("Before the stop.", 20_000)
    await term.waitForIdle()

    expect((await daemon(workspace, ["stop"])).code).toBe(0)
    await expect.poll(() => daemonStatus(workspace), { timeout: 20_000, intervals: pollIntervals }).toBeUndefined()
    await expect.poll(() => servePids(workspace), { timeout: 20_000, intervals: pollIntervals }).toEqual([])
    await prompt(term, "lost prompt")
    await expect.poll(() => term.find("lost prompt"), { intervals: pollIntervals }).toBeNull()
    expect(await daemonStatus(workspace)).toBeUndefined()

    await prompt(term, "/reconnect")
    let afterStop = beforeStop
    await expect.poll(async () => { afterStop = (await daemonStatus(workspace))?.pid ?? beforeStop; return afterStop }, { timeout: 30_000, intervals: pollIntervals }).not.toBe(beforeStop)
    expect(await statusPid(term, afterStop)).toBe(afterStop)
    await expectStatus(term, "Directory", workspace.dir)
    await expect.poll(async () => (await term.lines()).at(-1)?.trim(), { intervals: pollIntervals }).toBe("model")
    await prompt(term, "second prompt")
    await term.waitForText("After the new server.", 20_000)
    await term.waitForIdle()
  })
})

test.describe("daemon restart hot-update", () => {
  test.use({ model: { steps: [textStep("Before restart."), textStep("After hot reload.")] } })

  test("hya server restart hot-updates bare hya preserving session and unsent draft", async ({ tui, workspace }) => {
    test.setTimeout(60_000)
    const trace = join(workspace.dir, "reload.jsonl")
    const reloaded = await tui([hyaBin, "--web-port", "0"], {
      cwd: workspace.dir,
      env: { ...workspace.env, HYA_TUI_DIR: resolve("../hya-tui"), HYA_TUI_WEB_DIR: resolve("."), HYA_STARTUP_TRACE_FILE: trace },
    })
    await reloaded.waitForText("Message, !shell, or @file · / commands", 30_000)
    await prompt(reloaded, "before restart")
    await reloaded.waitForText("Before restart.", 20_000)
    await reloaded.waitForIdle()
    const reloadSession = await statusSessionId(reloaded)
    const beforeRestart = (await daemonStatus(workspace))!.pid
    await reloaded.type("preserved draft")
    await reloaded.waitForText("preserved draft")
    expect((await daemon(workspace, ["restart", "--json"])).code).toBe(0)
    await expect.poll(async () => (await daemonStatus(workspace))?.pid ?? beforeRestart, { timeout: 30_000, intervals: pollIntervals }).not.toBe(beforeRestart)
    await expect.poll(async () => (await readFile(trace, "utf8")).match(/tui_app_entry/g)?.length, { timeout: 30_000, intervals: pollIntervals }).toBe(2)
    expect((await readFile(trace, "utf8")).match(/tui_supervisor_entry/g)).toHaveLength(1)
    await reloaded.waitForText("preserved draft")
    await reloaded.waitForText("Before restart.")
    await reloaded.press("Enter")
    await reloaded.waitForText("After hot reload.", 20_000)
    expect(await statusSessionId(reloaded)).toBe(reloadSession)
    await reloaded.press("Control+d")
    expect(await reloaded.waitForExit(20_000)).toBe(0)
    expect(await daemonStatus(workspace)).toBeDefined()
  })
})

test.describe("multi-client live sync and SIGKILL crash recovery", () => {
  test.use({ model: { steps: [textStep("Reply seen by both."), textStep("Spare.")] } })

  test("two TUIs share one daemon live and elect a single successor after SIGKILL crash", async ({ tui, workspace }) => {
    test.setTimeout(60_000)
    const first = await tui(...selfLaunch(workspace))
    await first.waitForText("Message, !shell, or @file · / commands", 30_000)
    const [cmd, opts] = selfLaunch(workspace)
    const second = await tui(cmd, { ...opts, independent: true })
    try {
      await second.waitForText("Message, !shell, or @file · / commands", 30_000)
      const beforeKill = await statusPid(first)
      expect(await statusPid(second)).toBe(beforeKill)
      const shared = await statusSessionId(first)
      await prompt(second, `/open ${shared}`)
      await expectStatus(second, "Session", shared)
      await prompt(first, "/rename Shared across TUIs")
      await expectStatus(second, "Session", "Shared across TUIs")

      process.kill(beforeKill, "SIGKILL")
      let afterKill = beforeKill
      await expect.poll(async () => { afterKill = (await daemonStatus(workspace))?.pid ?? beforeKill; return afterKill }, { timeout: 30_000, intervals: pollIntervals }).not.toBe(beforeKill)
      expect(await statusPid(first, afterKill)).toBe(afterKill)
      expect(await statusPid(second, afterKill)).toBe(afterKill)
      expect(servePids(workspace)).toEqual([afterKill])

      await prompt(second, "/layout show")
      await prompt(first, "shared after crash")
      await second.waitForText("shared after crash", 20_000)
      await second.waitForText("Reply seen by both.", 20_000)
      await prompt(second, "/exit")
      await expect.poll(() => second.exitStatus(), { timeout: 15_000, intervals: pollIntervals }).toBe(0)
      expect(alive(afterKill)).toBe(true)
    } finally { await second.close() }
  })
})

test.describe("WebUI tabs (bare hya)", { tag: "@browser-only" }, () => {
  test.skip(terminalDriver === "pty", "Browser tab disconnect and WebUI-only commands require Chromium")
  test.use({ model: { steps: [hangStep(60_000), textStep("Spare.")] } })

  test("a tab offers no /to-background, Ctrl+D only shows a notice, and closing the tab leaves the session unarchived and running", async ({ tui, workspace, fakeModel }) => {
    const port = await freePort()
    const term = await tui(...bareHya(workspace, port))
    await term.waitForText("Message, !shell, or @file · / commands", 60_000)
    const webPage = await term.page.context().newPage()
    await webPage.setViewportSize({ width: 690, height: 640 })
    await webPage.goto(`http://127.0.0.1:${port}/`)
    const web = new Tui(webPage, `http://127.0.0.1:${port}/`)
    await web.waitForText("Message, !shell, or @file · / commands", 30_000)
    const id = await statusSessionId(web), backend = await backendOf(workspace)

    await prompt(web, "/to-background")
    expect(tuiInstances(tabTuis(workspace)).length).toBe(1)
    await web.press("Control+d")
    expect(tuiInstances(tabTuis(workspace)).length).toBe(1)
    await web.type("/to"); await web.waitForText("/todos")
    expect(await web.text()).not.toContain("/to-background")
    await web.press("Escape")

    await prompt(web, "a long web job")
    await expect.poll(() => fakeModel!.pendingHangs(), { timeout: 20_000, intervals: pollIntervals }).toBe(1)
    await webPage.close()
    await expect.poll(() => tabTuis(workspace).length, { timeout: 20_000, intervals: pollIntervals }).toBe(0)
    const left = await sessionInfo(backend, id)
    expect(left.archived ?? false).toBe(false)
    expect(left.busy).toBe(true)
    fakeModel!.release()
    await expect.poll(async () => (await sessionInfo(backend, id)).busy ?? false, { timeout: 20_000, intervals: pollIntervals }).toBe(false)
  })
})
