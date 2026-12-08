// Browser side: xterm.js fitted to the viewport, attached to `/pty` WebSocket.
import { FitAddon } from "@xterm/addon-fit"
import { Terminal } from "@xterm/xterm"
import { createNotificationDeduper, decodeServerFrame, encodeClientFrame, maxUploadBytes, notificationTag, osc777Notification, osc9Notification, pageTitle, pastedPathsText, shouldShowNotification, type NotificationRequest } from "../src/protocol"

export type HyaTermHook = { term: Terminal; connected: boolean; exitCode: number | null; frames: number }
declare global { interface Window { hyaTerm: HyaTermHook } }

const params = new URLSearchParams(location.search), el = document.getElementById("terminal")!, fit = new FitAddon()
const term = new Terminal({ allowProposedApi: true, cursorBlink: false, fontFamily: params.get("font") ?? "Menlo, 'DejaVu Sans Mono', monospace", fontSize: Number(params.get("fontSize") ?? 14), theme: { background: "#11151b" } })
term.loadAddon(fit); term.open(el); fit.fit()
const hook: HyaTermHook = (window.hyaTerm = { term, connected: false, exitCode: null, frames: 0 })
const socket = new WebSocket(Object.assign(new URL(`pty?cols=${term.cols}&rows=${term.rows}`, location.href), { protocol: location.protocol === "https:" ? "wss:" : "ws:" }))
type UploadAnswer = { path: string } | { reason: string }
const enc = new TextEncoder(), pendingUploads = new Map<string, (a: UploadAnswer) => void>()
const send = (t: string) => { if (socket.readyState === WebSocket.OPEN) socket.send(t) }
let shiftEnterLf = false, uploadIds = 0

socket.addEventListener("open", () => { hook.connected = true })
socket.addEventListener("close", (ev) => {
  hook.connected = false
  for (const settle of pendingUploads.values()) settle({ reason: "connection closed" })
  if (hook.exitCode === null) term.write(`\r\n\x1b[2m[connection closed (${ev.code})]\x1b[0m\r\n`)
})
socket.addEventListener("message", (ev) => {
  const f = decodeServerFrame(String(ev.data))
  if (!f) return
  if ("output" in f) { term.write(f.output); hook.frames++ }
  else if ("exit" in f) { hook.exitCode = f.exit; term.write(`\r\n\x1b[2m[process exited with code ${f.exit}]\x1b[0m\r\n`) }
  else pendingUploads.get("uploaded" in f ? f.uploaded.id : "uploadFailed" in f ? f.uploadFailed.id : "")?.("uploaded" in f ? { path: f.uploaded.path } : "uploadFailed" in f ? { reason: f.uploadFailed.reason } : { reason: "" })
})

void fetch("/input-config").then(async (r) => r.ok && (await r.json() as { shiftEnterLf?: unknown }).shiftEnterLf === true).then((v) => { shiftEnterLf = v }).catch(() => undefined)
el.addEventListener("keydown", (e) => { if (shiftEnterLf && !e.isComposing && e.key === "Enter" && e.shiftKey && !e.ctrlKey && !e.altKey && !e.metaKey) { e.preventDefault(); e.stopImmediatePropagation(); send(encodeClientFrame({ input: enc.encode("\n") })) } }, true)
term.onData((d) => send(encodeClientFrame({ input: enc.encode(d) })))
term.onBinary((d) => send(encodeClientFrame({ input: Uint8Array.from(d, (c) => c.charCodeAt(0)) })))
term.onResize(({ cols, rows }) => send(encodeClientFrame({ resize: { cols, rows } })))
new ResizeObserver(() => fit.fit()).observe(el); term.focus()

const deduper = createNotificationDeduper(), initialTitle = document.title
const notify = (r: NotificationRequest) => { if (typeof Notification !== "undefined" && Notification.permission === "granted" && shouldShowNotification({ hidden: document.hidden, focused: document.hasFocus() }) && deduper.shouldShow(r.body, Date.now())) new Notification(r.title || document.title || "Notification", { body: r.body, tag: notificationTag(r) }) }
const askPerm = () => { if (typeof Notification !== "undefined" && Notification.permission === "default") void Notification.requestPermission().catch(() => undefined) }
el.addEventListener("pointerdown", askPerm, { once: true }); el.addEventListener("keydown", askPerm, { once: true })
term.onTitleChange((t) => { document.title = pageTitle(t, initialTitle) })
term.parser.registerOscHandler(9, (p) => (notify(osc9Notification(p)), true))
term.parser.registerOscHandler(777, (p) => { const r = osc777Notification(p); if (r) notify(r); return true })

async function uploadAndPaste(files: readonly File[]) {
  const answers = await Promise.all(files.map(async (file): Promise<UploadAnswer> => {
    // The server closes the socket on a frame over its limit, so refuse oversized files here.
    if (file.size > maxUploadBytes) return { reason: "larger than 20 MiB" }
    const buf = await file.arrayBuffer()
    // A frame sent on a socket that is not open is dropped and never answered.
    if (socket.readyState !== WebSocket.OPEN) return { reason: "not connected" }
    return new Promise((res) => {
      const id = `u${++uploadIds}`; pendingUploads.set(id, (a) => { pendingUploads.delete(id); res(a) })
      send(encodeClientFrame({ upload: { id, name: file.name || "pasted", mime: file.type, data: new Uint8Array(buf) } }))
    })
  }))
  const paths = answers.flatMap((a) => "path" in a ? [a.path] : []), failed = answers.flatMap((a, i) => "reason" in a ? [`${files[i]!.name}: ${a.reason}`] : [])
  if (failed.length) { const div = Object.assign(document.createElement("div"), { className: "notice", textContent: `Not uploaded · ${failed.join(" · ")}` }); document.body.append(div); setTimeout(() => div.remove(), 6000) }
  if (paths.length) term.paste(pastedPathsText(paths)); term.focus()
}
const onFiles = (e: Event, list: FileList | undefined, stop = false) => { const f = [...(list ?? [])]; if (f.length) { e.preventDefault(); if (stop) e.stopImmediatePropagation(); void uploadAndPaste(f) } }
el.addEventListener("paste", (e) => onFiles(e, e.clipboardData?.files, true), true)
el.addEventListener("dragover", (e) => { if (e.dataTransfer?.types.includes("Files")) e.preventDefault() })
el.addEventListener("drop", (e) => onFiles(e, e.dataTransfer?.files))
