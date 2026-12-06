// Generic PTY WebUI host + CLI entrypoint (no domain knowledge of the spawned program).
import type { HTMLBundle, Server, ServerWebSocket, Subprocess } from "bun"
import { existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { createRequire } from "node:module"
import { tmpdir } from "node:os"
import { extname, join, resolve } from "node:path"
import { decodeClientFrame, encodeServerFrame, type ServerFrame, type Upload } from "./protocol"

type StaticAsset = { body: Uint8Array<ArrayBuffer>; type: string; immutable: boolean }
const pkgRoot = resolve(import.meta.dir, "..")
const defaultDistWeb = join(pkgRoot, "dist/web")
const mimeByExt: Record<string, string> = {
  ".html": "text/html; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".mjs": "application/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".ico": "image/x-icon",
  ".json": "application/json; charset=utf-8",
}

export function loadStaticWeb(dir: string): Map<string, StaticAsset> {
  const assets = new Map<string, StaticAsset>()
  const indexPath = join(dir, "index.html")
  if (!existsSync(indexPath)) return assets
  assets.set("/", { body: new Uint8Array(readFileSync(indexPath)), type: mimeByExt[".html"]!, immutable: false })
  for (const ent of readdirSync(dir, { withFileTypes: true })) {
    if (!ent.isFile()) continue
    const ext = extname(ent.name).toLowerCase()
    assets.set(`/${ent.name}`, {
      body: new Uint8Array(readFileSync(join(dir, ent.name))),
      type: mimeByExt[ext] ?? "application/octet-stream",
      immutable: ent.name !== "index.html",
    })
  }
  return assets
}

const usePrebuiltWeb = existsSync(join(defaultDistWeb, "index.html")) && (!existsSync(join(pkgRoot, "web/index.html")) || !existsSync(join(pkgRoot, "test")))
const prebuiltWeb = usePrebuiltWeb ? loadStaticWeb(defaultDistWeb) : undefined
const devPage: HTMLBundle | undefined = usePrebuiltWeb ? undefined : (createRequire(import.meta.url)("../web/index.html") as HTMLBundle)

export const maxUploadBytes = 20 * 1024 * 1024, maxUploadsPerConnection = 32
export const maxFrameBytes = Math.ceil((maxUploadBytes * 4) / 3) + 64 * 1024
export const uploadRoot = (): string => join(tmpdir(), `hya-tui-web-${process.pid}`)
export const usage = "Usage: bun packages/hya-tui-web/src/main.ts [--host 127.0.0.1] [--port 7681] [--cwd DIR] [--shift-enter-lf] -- <command> [args...]\n"
export const sanitizeUploadName = (name: string): string => {
  const s = (name.split(/[\\/]/).at(-1) ?? "").normalize("NFC").replace(/[^\p{L}\p{N} ._+@-]/gu, "_").replace(/^[.\s]+/, "").trim()
  return (s.length > 120 ? s.slice(-120) : s) || "upload"
}

export class UploadStore {
  private readonly dir: string
  private count = 0
  constructor(root: string, connection: number) { this.dir = join(root, String(connection)) }
  store(u: Upload): ServerFrame {
    const err = this.count >= maxUploadsPerConnection ? `at most ${maxUploadsPerConnection} files per tab` : u.data.byteLength > maxUploadBytes ? "larger than 20 MiB" : !u.data.byteLength ? "empty file" : null
    if (err) return { uploadFailed: { id: u.id, reason: err } }
    try {
      mkdirSync(this.dir, { recursive: true, mode: 0o700 })
      const base = sanitizeUploadName(u.name); let path = join(this.dir, base)
      for (let n = 2; existsSync(path); n++) path = join(this.dir, `${n}-${base}`)
      writeFileSync(path, u.data, { mode: 0o600 }); this.count++; return { uploaded: { id: u.id, path } }
    } catch (e) { return { uploadFailed: { id: u.id, reason: `could not store it: ${e instanceof Error ? e.message : String(e)}` } } }
  }
  clear(): void { rmSync(this.dir, { recursive: true, force: true }) }
}

export type HostOptions = { command: string[]; cwd?: string; env?: Record<string, string>; hostname?: string; port?: number; stopGraceMs?: number; shiftEnterLf?: boolean; staticDir?: string }
export type Host = { url: string; stop(): Promise<void> }
type Conn = { cols: number; rows: number; proc?: Subprocess; uploads?: UploadStore; outChunks?: Uint8Array[]; outBytes?: number; flushTimer?: ReturnType<typeof setTimeout>; flushingExit?: boolean }

const clamp = (v: string | null, fb: number): number => { const n = Number(v); return Number.isInteger(n) && n > 0 && n <= 4096 ? n : fb }
const sameOrigin = (req: Request): boolean => { const o = req.headers.get("origin"); if (!o) return true; try { return new URL(o).host === req.headers.get("host") } catch { return false } }
const alive = (p: Subprocess): boolean => p.exitCode === null && p.signalCode === null
const ptyBatchMs = 4, ptyBatchBytes = 64 * 1024, wsBackpressureBytes = 4 * 1024 * 1024

export function startHost(options: HostOptions): Host {
  const conns = new Set<ServerWebSocket<Conn>>(), procs = new Set<Subprocess>(), uploads = uploadRoot()
  const env = { ...process.env, TERM: "xterm-256color", COLORTERM: "truecolor", ...options.env }
  const staticAssets = options.staticDir ? loadStaticWeb(options.staticDir) : prebuiltWeb
  let ids = 0
  const flushOutput = (ws: ServerWebSocket<Conn>, force = false) => {
    if (ws.data.flushTimer) { clearTimeout(ws.data.flushTimer); ws.data.flushTimer = undefined }
    const chunks = ws.data.outChunks, total = ws.data.outBytes ?? 0
    if (!chunks?.length || total === 0) return
    if (ws.readyState !== WebSocket.OPEN) { chunks.length = 0; ws.data.outBytes = 0; return }
    if (!force && ws.getBufferedAmount() > wsBackpressureBytes) {
      ws.data.flushTimer = setTimeout(() => flushOutput(ws, false), 16)
      return
    }
    let merged: Uint8Array
    if (chunks.length === 1) merged = chunks[0]!
    else {
      merged = new Uint8Array(total)
      let off = 0
      for (let i = 0; i < chunks.length; i++) { const c = chunks[i]!; merged.set(c, off); off += c.byteLength }
    }
    chunks.length = 0; ws.data.outBytes = 0
    ws.send(encodeServerFrame({ output: merged }))
  }
  const enqueueOutput = (ws: ServerWebSocket<Conn>, data: Uint8Array) => {
    if (!data.byteLength || ws.readyState !== WebSocket.OPEN) return
    const copy = new Uint8Array(data.byteLength); copy.set(data)
    const chunks = (ws.data.outChunks ??= [])
    chunks.push(copy)
    const total = (ws.data.outBytes = (ws.data.outBytes ?? 0) + copy.byteLength)
    if (total >= ptyBatchBytes) flushOutput(ws, false)
    else if (!ws.data.flushTimer) ws.data.flushTimer = setTimeout(() => flushOutput(ws, false), ptyBatchMs)
  }
  const close = (ws: ServerWebSocket<Conn>) => { if (ws.data.flushTimer) { clearTimeout(ws.data.flushTimer); ws.data.flushTimer = undefined }; if (ws.data.outChunks) ws.data.outChunks.length = 0; ws.data.outBytes = 0; conns.delete(ws); ws.data.uploads?.clear(); if (ws.data.proc?.exitCode === null) ws.data.proc.kill("SIGHUP") }

  const server: Server<Conn> = Bun.serve<Conn>({
    hostname: options.hostname ?? "127.0.0.1", port: options.port ?? 7681, development: false,
    ...(staticAssets ? {} : { routes: { "/": devPage! } }),
    fetch(req, srv) {
      const url = new URL(req.url)
      if (staticAssets && (req.method === "GET" || req.method === "HEAD")) {
        const asset = staticAssets.get(url.pathname)
        if (asset) {
          return new Response(req.method === "HEAD" ? null : asset.body, {
            headers: {
              "content-type": asset.type,
              "cache-control": asset.immutable ? "public, max-age=31536000, immutable" : "no-cache",
            },
          })
        }
      }
      if (url.pathname !== "/input-config" && url.pathname !== "/pty") return new Response("Not found", { status: 404 })
      if (!sameOrigin(req)) return new Response("Forbidden", { status: 403 })
      if (url.pathname === "/input-config") return Response.json({ shiftEnterLf: options.shiftEnterLf === true })
      return srv.upgrade(req, { data: { cols: clamp(url.searchParams.get("cols"), 80), rows: clamp(url.searchParams.get("rows"), 24) } }) ? undefined : new Response("Expected a WebSocket upgrade", { status: 400 })
    },
    websocket: {
      maxPayloadLength: maxFrameBytes, close,
      open(ws) {
        conns.add(ws); ws.data.uploads = new UploadStore(uploads, ++ids)
        const proc = Bun.spawn(options.command, { cwd: options.cwd, env, terminal: { cols: ws.data.cols, rows: ws.data.rows, data: (_t, b) => enqueueOutput(ws, b) } })
        ws.data.proc = proc; procs.add(proc)
        void proc.exited.then(async (code) => {
          procs.delete(proc); await Bun.sleep(50); proc.terminal?.close()
          flushOutput(ws, true)
          if (ws.readyState === WebSocket.OPEN) { ws.send(encodeServerFrame({ exit: code })); ws.close(1000, "process exited") }
        })
      },
      message(ws, text) {
        const f = decodeClientFrame(String(text)), term = ws.data.proc?.terminal
        if (!f || !term || term.closed) return
        if ("input" in f) term.write(f.input)
        else if ("resize" in f) term.resize(f.resize.cols, f.resize.rows)
        else ws.send(encodeServerFrame("upload" in f ? ws.data.uploads!.store(f.upload) : { pong: true }))
      },
    },
  })

  return {
    url: server.url.toString(),
    async stop() {
      for (const ws of conns) close(ws)
      const running = [...procs], exited = Promise.all(running.map((p) => p.exited))
      for (const p of running) if (alive(p)) p.kill("SIGHUP")
      if (!(await Promise.race([exited.then(() => true), Bun.sleep(options.stopGraceMs ?? 3000).then(() => false)]))) {
        for (const p of running) if (alive(p)) { try { process.kill(-p.pid, "SIGKILL") } catch { p.kill("SIGKILL") } }
        await exited
      }
      if (running.length) await Bun.sleep(100)
      await server.stop(true); rmSync(uploads, { recursive: true, force: true })
    },
  }
}

export function parseArgs(argv: string[]): HostOptions | null {
  const split = argv.indexOf("--"), flags = split === -1 ? argv : argv.slice(0, split), command = split === -1 ? [] : argv.slice(split + 1)
  let hostname = "127.0.0.1", port = 7681, cwd = process.cwd(), shiftEnterLf = false
  for (let i = 0; i < flags.length; i++) {
    const f = flags[i], v = flags[i + 1]
    if (f === "--help" || f === "-h") return null
    if (f === "--shift-enter-lf") { shiftEnterLf = true; continue }
    if (f === "--host" && v) hostname = v
    else if (f === "--port" && v && /^\d+$/.test(v)) port = Number(v)
    else if (f === "--cwd" && v) cwd = resolve(v)
    else throw new Error(`Unknown or incomplete option: ${f}`)
    i++
  }
  if (!command.length) throw new Error("Missing command after --")
  return { hostname, port, cwd, shiftEnterLf, command }
}

if (import.meta.main) {
  try {
    const opts = parseArgs(process.argv.slice(2))
    if (!opts) process.stdout.write(usage)
    else {
      const host = startHost(opts)
      let stopping = false; const stop = () => { if (!stopping) { stopping = true; void host.stop().finally(() => process.exit(0)) } }
      for (const sig of ["SIGINT", "SIGTERM", "SIGHUP"] as const) process.on(sig, stop)
      process.stdout.write(`hya-tui-web listening on ${host.url}\n`)
    }
  } catch (e) { process.stderr.write(`${e instanceof Error ? e.message : String(e)}\n${usage}`); process.exit(2) }
}
