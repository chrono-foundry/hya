// Browser-safe PTY framing (hya.v2 protojson), title, upload text, and OSC notification helpers.
export type Upload = { id: string; name: string; mime: string; data: Uint8Array }
export type ClientFrame = { input: Uint8Array } | { resize: { cols: number; rows: number } } | { ping: true } | { upload: Upload }
export type ServerFrame = { output: Uint8Array } | { exit: number } | { pong: true } | { uploaded: { id: string; path: string } } | { uploadFailed: { id: string; reason: string } }
export type NotificationRequest = { title: string; body: string }
export const maxUploadBytes = 20 * 1024 * 1024

const toB64 = (b: Uint8Array): string => typeof Buffer === "function" ? Buffer.from(b.buffer, b.byteOffset, b.byteLength).toString("base64") : (() => { let s = ""; for (let i = 0; i < b.length; i += 0x8000) s += String.fromCharCode(...b.subarray(i, i + 0x8000)); return btoa(s) })()
const tryB64 = (t: string): Uint8Array | null => { try { return Uint8Array.from(atob(t), (c) => c.charCodeAt(0)) } catch { return null } }
const obj = (v: unknown): Record<string, unknown> | null => v && typeof v === "object" && !Array.isArray(v) ? v as Record<string, unknown> : null
const parseObj = (t: string): Record<string, unknown> | null => { try { return obj(JSON.parse(t)) } catch { return null } }
const dim = (v: unknown): number | null => typeof v === "number" && Number.isInteger(v) && v > 0 && v <= 4096 ? v : null
const str = (v: unknown): string | null => typeof v === "string" ? v : v === undefined ? "" : null

export const encodeClientFrame = (f: ClientFrame): string => JSON.stringify("input" in f ? { input: toB64(f.input) } : "upload" in f ? { upload: { ...f.upload, data: toB64(f.upload.data) } } : f)
export const encodeServerFrame = (f: ServerFrame): string => JSON.stringify("output" in f ? { output: toB64(f.output) } : f)

export function decodeClientFrame(text: string): ClientFrame | null {
  const v = parseObj(text)
  if (!v) return null
  if (typeof v.input === "string") { const b = tryB64(v.input); return b ? { input: b } : null }
  const r = obj(v.resize)
  if (r) { const cols = dim(r.cols), rows = dim(r.rows); return cols && rows ? { resize: { cols, rows } } : null }
  if (v.ping === true) return { ping: true }
  const u = obj(v.upload), [id, name, mime, raw] = u ? [str(u.id), str(u.name), str(u.mime), str(u.data)] : [null, null, null, null]
  const data = raw !== null ? tryB64(raw) : null
  return id !== null && name !== null && mime !== null && data ? { upload: { id, name, mime, data } } : null
}

export function decodeServerFrame(text: string): ServerFrame | null {
  const v = parseObj(text)
  if (!v) return null
  if (typeof v.output === "string") { const b = tryB64(v.output); return b ? { output: b } : null }
  if (typeof v.exit === "number") return { exit: v.exit }
  if (v.pong === true) return { pong: true }
  const up = obj(v.uploaded), fail = obj(v.uploadFailed)
  if (up) { const id = str(up.id), path = str(up.path); return id !== null && path !== null ? { uploaded: { id, path } } : null }
  if (fail) { const id = str(fail.id), reason = str(fail.reason); return id !== null && reason !== null ? { uploadFailed: { id, reason } } : null }
  return null
}

export const pastedPathsText = (paths: readonly string[]): string => paths.map((p) => `'${p.replace(/'/g, `'\\''`)}'`).join(" ")
export const pageTitle = (t: string, fallback: string): string => t.trim() || fallback
export const osc9Notification = (body: string): NotificationRequest => ({ title: "", body })
export const osc777Notification = (p: string): NotificationRequest | undefined => { const a = p.split(";"); return a[0] === "notify" && a.length >= 2 ? { title: a[1] ?? "", body: a.slice(2).join(";") } : undefined }
export const shouldShowNotification = (p: { hidden: boolean; focused: boolean }): boolean => p.hidden || !p.focused
export const notificationTag = (r: NotificationRequest): string => `${r.title}\u0000${r.body}`

export function createNotificationDeduper(windowMs = 250) {
  const seen = new Map<string, number>()
  return { shouldShow(body: string, now: number): boolean {
    for (const [k, at] of seen) if (now - at > windowMs) seen.delete(k)
    if ((seen.get(body) ?? -Infinity) >= now - windowMs) return false
    seen.set(body, now); return true
  } }
}
