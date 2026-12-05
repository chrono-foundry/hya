import { Buffer } from "node:buffer"
import { stat } from "node:fs/promises"
import path from "node:path"
import { fileURLToPath, pathToFileURL } from "node:url"
import { errMsg, isNonEmptyString, isRecord } from "./protocol"
import type { ToolCallParams } from "./wire.gen"

export type ExtensionHooks = Readonly<Record<string, unknown>>
export type ToolContext = { readonly sessionID: string; readonly metadata: (input: { readonly title?: string; readonly metadata?: Readonly<Record<string, unknown>> }) => void }
export type ExtensionToolDefinition = { readonly description: string; readonly args?: unknown; readonly effects?: unknown; readonly execute: (args: unknown, ctx: ToolContext) => unknown | Promise<unknown> }
export class ExtensionDeclarationError extends Error { readonly name = "ExtensionDeclarationError" }

const INDEX_FILES = ["index.ts", "index.tsx", "index.js", "index.mjs", "index.cjs"] as const
const specs = new WeakMap<ExtensionHooks, string>()
export const extensionSpec = (h: ExtensionHooks): string | undefined => specs.get(h)
const statOr = (p: string) => stat(p).catch((e: unknown) => { if (e instanceof Error) return undefined; throw e })
const bounded = (v: string, max: number) => v.length > 0 && Buffer.byteLength(v) <= max
const decl = (cond: unknown, msg: string) => { if (!cond) throw new ExtensionDeclarationError(msg) }

export async function resolveExtensionTarget(spec: string): Promise<string> {
  const raw = spec.startsWith("file://") ? fileURLToPath(spec) : spec, file = path.isAbsolute(raw) ? raw : path.resolve(raw)
  if (!(await statOr(file))?.isDirectory() || (await statOr(path.join(file, "package.json")))) return pathToFileURL(file).href
  for (const name of INDEX_FILES) { const f = path.join(file, name); if ((await statOr(f))?.isFile()) return pathToFileURL(f).href }
  throw new Error(`extension directory ${file} is missing package.json or index file`)
}

export function detectServerModuleShape(mod: Readonly<Record<string, unknown>>) {
  const v = mod.default
  if (!isRecord(v) || !("id" in v || "server" in v || "tui" in v)) return { kind: "error" as const, message: "extension must export a default object with a server factory" }
  const bad = v.server !== undefined && typeof v.server !== "function" ? "invalid server export"
    : v.tui !== undefined && typeof v.tui !== "function" ? "invalid tui export"
    : v.server !== undefined && v.tui !== undefined ? "mixed server and tui exports"
    : v.tui === undefined && v.server === undefined ? "missing server export" : undefined
  if (bad) return { kind: "error" as const, message: bad }
  return v.tui !== undefined ? { kind: "tui_only" as const } : { kind: "v1_server" as const, id: typeof v.id === "string" ? v.id : undefined, server: v.server as (ctx: Readonly<Record<string, never>>) => unknown }
}

function parseSkills(raw: unknown) {
  if (raw === undefined) return []
  decl(Array.isArray(raw), "skills must be an array")
  const seen = new Set<string>()
  return (raw as unknown[]).map((v, i) => {
    decl(isRecord(v), `skills[${i}] must be an object`)
    const r = v as Record<string, unknown>, bad = Object.keys(r).find((k) => k !== "id" && k !== "content" && k !== "digest")
    decl(bad === undefined, `skills[${i}] has unknown field: ${bad}`)
    decl(typeof r.id === "string" && typeof r.content === "string" && typeof r.digest === "string", `skills[${i}] requires string id, content, and digest`)
    const [id, content, digest] = [r.id as string, r.content as string, r.digest as string], exp = new Bun.CryptoHasher("sha256").update(content).digest("hex")
    decl(bounded(id, 256) && bounded(content, 256 * 1024) && bounded(digest, 64), `skills[${i}] exceeds a contribution bound`)
    decl(/^[0-9a-f]{64}$/.test(digest), `skills[${i}] digest must be 64 lowercase SHA-256 hex characters`)
    decl(digest === exp, `skills[${i}] digest does not match UTF-8 content (expected ${exp})`)
    decl(!seen.has(id), `duplicate Skill contribution id: ${id}`); seen.add(id); return { id, content, digest }
  })
}

function parseAdapters(raw: unknown) {
  if (raw === undefined) return []
  decl(Array.isArray(raw), "workspaceAdapters must be an array")
  return (raw as unknown[]).map((v, i) => {
    decl(isRecord(v), `workspaceAdapters[${i}] must be an object`)
    const { type, name, description } = v as Record<string, unknown>
    decl(isNonEmptyString(type) && isNonEmptyString(name) && typeof description === "string", `workspaceAdapters[${i}] requires string type, name, and description`)
    return { type: type as string, name: name as string, description: description as string }
  })
}

export async function loadExtensionContributions(specList: readonly string[], _env: Readonly<Record<string, string | undefined>> = {}) {
  const ctx = Object.freeze({}), hooks: ExtensionHooks[] = [], skills: ReturnType<typeof parseSkills> = [], workspaceAdapters: ReturnType<typeof parseAdapters> = []
  const skillIds = new Set<string>(), adapterKeys = new Set<string>(), errors: { spec: string; message: string; kind: "load" | "declaration" }[] = []
  const pushErr = (spec: string, message: string, kind: "load" | "declaration" = "load") => errors.push({ spec, message, kind })
  for (const orig of specList) {
    let spec: string
    try { spec = await resolveExtensionTarget(orig) } catch (e) { pushErr(orig, errMsg(e)); continue }
    try {
      const mod: unknown = await import(spec), shape = isRecord(mod) ? detectServerModuleShape(mod) : { kind: "error" as const, message: "extension module is not an object" }
      if (shape.kind === "tui_only") continue
      if (shape.kind === "error") { pushErr(spec, shape.message); continue }
      const res = await shape.server(ctx)
      if (!isRecord(res)) { pushErr(spec, "extension server did not return a contribution object"); continue }
      const extSkills = parseSkills(res.skills), extAdapters = parseAdapters(res.workspaceAdapters)
      specs.set(res, spec); hooks.push(res)
      for (const s of extSkills) skillIds.has(s.id) ? pushErr(orig, `duplicate Skill contribution id: ${s.id}`, "declaration") : (skillIds.add(s.id), skills.push(s))
      for (const a of extAdapters) { const k = `${a.type}:${a.name}`; adapterKeys.has(k) ? pushErr(orig, `duplicate workspace adapter declaration: ${k}`, "declaration") : (adapterKeys.add(k), workspaceAdapters.push(a)) }
    } catch (e) { pushErr(spec, errMsg(e), e instanceof ExtensionDeclarationError ? "declaration" : "load") }
  }
  return { hooks, skills, workspaceAdapters, errors }
}

export function buildToolRegistry(hooks: readonly ExtensionHooks[]) {
  const infos: { name: string; description: string; inputSchema: unknown; effects?: unknown }[] = [], tools = new Map<string, ExtensionToolDefinition>(), errors: { kind: "duplicate" | "malformed"; name: string; message: string }[] = []
  for (const h of hooks) {
    if (h.tool === undefined) continue
    if (!isRecord(h.tool)) { errors.push({ kind: "malformed", name: "<unknown>", message: "tool declaration must be an object" }); continue }
    for (const [name, v] of Object.entries(h.tool)) {
      if (tools.has(name)) { errors.push({ kind: "duplicate", name, message: `duplicate tool declaration: ${name}` }); continue }
      if (!isRecord(v) || typeof v.description !== "string" || typeof v.execute !== "function") { errors.push({ kind: "malformed", name, message: `malformed tool declaration: ${name}` }); continue }
      const def = v as unknown as ExtensionToolDefinition; tools.set(name, def)
      infos.push({ name, description: def.description, inputSchema: def.args === undefined ? { type: "object", properties: {}, required: [] } : isRecord(def.args) ? def.args : { type: "object" }, ...(def.effects === undefined ? {} : { effects: def.effects }) })
    }
  }
  return { infos, tools, errors }
}

export async function callRegisteredTool(registry: ReadonlyMap<string, ExtensionToolDefinition>, params: ToolCallParams) {
  const t0 = performance.now(), ms = () => Math.max(0, Math.round(performance.now() - t0)), tool = registry.get(params.tool)
  if (!tool) return { ok: false, output: `unknown tool: ${params.tool}`, time_ms: ms() }
  const st = { title: "", metadata: {} as Record<string, unknown> }
  try {
    const r = await tool.execute(params.input, { sessionID: params.session, metadata: (i) => { if (i.title !== undefined) st.title = i.title; if (i.metadata !== undefined) st.metadata = { ...st.metadata, ...i.metadata } } })
    const output = typeof r === "string" || !isRecord(r) || typeof r.output !== "string"
      ? { title: st.title, output: typeof r === "string" ? r : String(r), metadata: st.metadata }
      : { title: typeof r.title === "string" ? r.title : st.title, output: r.output, metadata: isRecord(r.metadata) ? { ...st.metadata, ...r.metadata } : st.metadata, ...(r.attachments === undefined ? {} : { attachments: r.attachments }) }
    return { ok: true, output, time_ms: ms() }
  } catch (e) { return { ok: false, output: errMsg(e), time_ms: ms() } }
}
