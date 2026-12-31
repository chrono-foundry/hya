import fs from "node:fs"
import { mkdtemp, rm } from "node:fs/promises"
import os from "node:os"
import path from "node:path"
import { parseClaudeHooks, readHookAliases } from "./hooks"
import { isRecord } from "./protocol"

export const MAX_SKILL_CONTENT_BYTES = 256 * 1024
export class TranslateError extends Error {}
export class MarketplaceError extends Error {}
export type TranslatedSkill = { readonly id: string; readonly path: string; readonly content: string; readonly digest: string }
export type MarketplaceEntry = { readonly name: string; readonly localPath?: string; readonly gitUrl?: string; readonly unsupportedReason?: string }
export type Marketplace = { readonly root: string; readonly name: string; readonly plugins: readonly MarketplaceEntry[] }

export const sanitizeToken = (n: string): string => n.replace(/__/g, "-").toLowerCase().replace(/[^a-z0-9_-]/g, "-").replace(/-+/g, "-").replace(/^-|-$/g, "")
export const sha256Hex = (c: string): string => new Bun.CryptoHasher("sha256").update(c).digest("hex")
const stripQ = (v: string) => (v.length >= 2 && ((v[0] === '"' && v.at(-1) === '"') || (v[0] === "'" && v.at(-1) === "'")) ? v.slice(1, -1) : v)
const splitList = (v: string) => v.split(",").map((e) => stripQ(e.trim())).filter(Boolean), sorted = (d: string) => fs.readdirSync(d).sort(), listMd = (d: string) => (fs.existsSync(d) ? sorted(d).filter((e) => e.endsWith(".md")).map((e) => path.join(d, e)) : [])
const readBounded = (f: string) => { if (fs.statSync(f).size > MAX_SKILL_CONTENT_BYTES) throw new TranslateError(`${f} exceeds the ${MAX_SKILL_CONTENT_BYTES}-byte skill limit`); return fs.readFileSync(f, "utf8") }
const uniqueId = (cand: string, used: Set<string>) => { let id = cand || "resource", n = 2; while (used.has(id)) id = `${cand}-${n++}`; used.add(id); return id }

export function readPluginJson(dir: string) {
  const rel = ["plugin.json", path.join(".claude-plugin", "plugin.json")].find((r) => fs.existsSync(path.join(dir, r)))
  if (!rel) return undefined
  const p: unknown = JSON.parse(fs.readFileSync(path.join(dir, rel), "utf8"))
  if (!isRecord(p) || typeof p.name !== "string" || !p.name) throw new Error(`${rel} must carry a non-empty "name"`)
  return { dir, manifestPath: rel, manifest: { name: p.name, version: typeof p.version === "string" && p.version ? p.version : "0.0.0", description: typeof p.description === "string" ? p.description : "" } }
}

export function parseFrontmatter(text: string) {
  const norm = text.replace(/\r\n/g, "\n"), nl = norm.indexOf("\n"), empty = { scalars: {} as Record<string, string>, lists: {} as Record<string, readonly string[]> }
  if (!norm.startsWith("---") || nl < 0) return { ...empty, body: norm.startsWith("---") ? "" : norm }
  const lines = norm.slice(nl + 1).split("\n"), end = lines.findIndex((l) => l.trim() === "---")
  if (end < 0) return { ...empty, body: norm }
  const scalars: Record<string, string> = {}, rawLists: Record<string, string[]> = {}; let cur: string | undefined
  for (const raw of lines.slice(0, end)) {
    const t = raw.trim(); if (!t || t.startsWith("#")) continue
    const item = /^-\s+(.*)$/.exec(t); if (item && cur) { (rawLists[cur] ??= []).push(item[1]!.trim()); continue }
    const col = raw.indexOf(":"); if (col <= 0) continue
    const k = (cur = raw.slice(0, col).trim().toLowerCase()), v = raw.slice(col + 1).trim()
    if (!v) rawLists[k] = []; else if (v.startsWith("[") && v.endsWith("]")) rawLists[k] = v.length === 2 ? [] : splitList(v.slice(1, -1)); else if (v.includes(",")) rawLists[k] = splitList(v); else scalars[k] = stripQ(v)
  }
  return { scalars, lists: Object.fromEntries(Object.entries(rawLists).filter(([, v]) => v.length > 0)) as Record<string, readonly string[]>, body: lines.slice(end + 1).join("\n") }
}

/** Give a skill or command the frontmatter that hya requires: Claude Code takes a missing name from the file and shows a line of the body as the description. */
export function skillWithIdentity(text: string, id: string, plugin: string): string {
  const src = text.replace(/^\uFEFF/, "").replace(/^[\r\n]+/, ""), m = /^---[ \t]*\r?\n((?:[^\n]*\n)*?)(---[ \t]*(?:\r?\n|$))/.exec(src)
  const front = m?.[1] ?? "", body = m ? src.slice(m[0].length) : src
  // A key owns the lines up to the next key, as in hya's own parser.
  const block = (key: string) => new RegExp(`^(["']?)${key}\\1[ \\t]*:(?=\\s)[^\\n]*\\n(?:(?!["']?[\\w-]+["']?[ \\t]*:\\s)[^\\n]*\\n)*`, "gm")
  const drop = (key: string, from: string) => from.replace(block(key), "")
  // hya reads each key by itself when the whole frontmatter is not valid YAML, and invalid text as it stands.
  const value = (key: string): unknown => {
    const own = front.match(block(key))?.[0] ?? ""
    for (const yaml of [front, own]) try { const v: unknown = Bun.YAML.parse(yaml); return isRecord(v) ? v[key] : undefined } catch { /* try the key alone */ }
    return own
  }
  const keepsDescription = value("description") != null
  if (value("name") === id && keepsDescription) return text
  const first = body.split(/\r?\n/).map((l) => l.replace(/^#+\s*/, "").trim()).find((l) => l && l !== "---")
  const rest = drop("name", keepsDescription ? front : drop("description", front))
  return `---\nname: ${JSON.stringify(id)}\n${keepsDescription ? "" : `description: ${JSON.stringify([...(first ?? `${id} from the ${plugin} plugin`)].slice(0, 200).join(""))}\n`}${rest}${m?.[2] ?? "---\n"}${body}`
}

export const agentMetaFrom = (text: string, fallback: string) => { const fm = parseFrontmatter(text); return { name: fm.scalars.name || fallback, description: fm.scalars.description ?? "", tools: fm.lists.tools ?? [], model: fm.scalars.model ?? "inherit" } }

function readValidatedHooks(dir: string): unknown {
  const file = path.join(dir, "hooks", "hooks.json"), fail = (m: string): never => { throw new TranslateError(`hooks/hooks.json ${m}`) }
  if (!fs.existsSync(file)) return undefined
  let doc: unknown; try { doc = JSON.parse(fs.readFileSync(file, "utf8")) } catch (e) { fail(`is not valid JSON: ${String(e)}`) }
  if (!isRecord(doc)) return fail("must contain an object")
  const ok = new Set(["PreToolUse", "PostToolUse", "PreCompact", "SessionStart", "SessionEnd", ...Object.keys(readHookAliases(doc))])
  for (const [ev, gs] of Object.entries(isRecord(doc.hooks) ? doc.hooks : doc)) {
    if (ev === "hook_aliases") continue
    if (!ok.has(ev)) fail(`event ${JSON.stringify(ev)} is not supported by the hya Claude adapter`)
    if (!Array.isArray(gs)) return fail(`event ${JSON.stringify(ev)} must contain matcher groups`)
    for (const g of gs) {
      if (!isRecord(g) || !Array.isArray(g.hooks)) return fail(`event ${JSON.stringify(ev)} contains an invalid matcher group`)
      if (g.hooks.some((h: unknown) => !isRecord(h) || h.type !== "command")) fail(`event ${JSON.stringify(ev)} uses an unsupported non-command hook`)
    }
  }
  return doc
}

export function translatePlugin(dir: string) {
  const source = readPluginJson(dir); if (!source) throw new TranslateError(`${dir} is not a Claude Code plugin: missing plugin.json`)
  const namespace = sanitizeToken(source.manifest.name); if (!namespace) throw new TranslateError(`plugin name ${JSON.stringify(source.manifest.name)} sanitizes to an empty namespace`)
  const usedIds = new Set(["mcp", "harness", "builtin", "plugin"]), skills: TranslatedSkill[] = []
  const addSkill = (seed: string, f: string) => {
    const raw = readBounded(f); if (parseFrontmatter(raw).scalars.disable?.toLowerCase() === "true") return
    const id = uniqueId(sanitizeToken(seed), usedIds), content = skillWithIdentity(raw, id, source.manifest.name)
    if (Buffer.byteLength(content) > MAX_SKILL_CONTENT_BYTES) throw new TranslateError(`${f} exceeds the ${MAX_SKILL_CONTENT_BYTES}-byte skill limit`)
    skills.push({ id, path: `skills/${id}.md`, content, digest: sha256Hex(content) })
  }
  if (fs.existsSync(path.join(dir, "skills"))) for (const e of sorted(path.join(dir, "skills"))) { const f = path.join(dir, "skills", e, "SKILL.md"); if (fs.statSync(path.join(dir, "skills", e)).isDirectory() && fs.existsSync(f)) addSkill(e, f) }
  for (const f of listMd(path.join(dir, "commands"))) addSkill(path.basename(f, ".md"), f)
  const mcp: { id: string; path: string; content: string }[] = []
  for (const mf of [path.join(dir, ".mcp.json"), path.join(dir, ".claude-plugin", ".mcp.json")]) {
    if (!fs.existsSync(mf)) continue
    let p: unknown; try { p = JSON.parse(fs.readFileSync(mf, "utf8")) } catch (e) { throw new TranslateError(`${path.relative(dir, mf)} is not valid JSON: ${String(e)}`) }
    if (!isRecord(p) || !isRecord(p.mcpServers)) continue
    const used = new Set<string>()
    for (const k of Object.keys(p.mcpServers).sort()) {
      const v = p.mcpServers[k]; if (!isRecord(v)) throw new TranslateError(".mcp.json server entries must be objects")
      const id = uniqueId(sanitizeToken(k), used), cfg = Object.fromEntries(["command", "env", "url", "transport", "enabled", "timeout_ms"].filter((f) => v[f] !== undefined).map((f) => [f, v[f]]))
      mcp.push({ id, path: `mcp/${id}.json`, content: `${JSON.stringify(cfg, null, 2)}\n` })
    }
    break
  }
  const usedAgents = new Set<string>(), agents = listMd(path.join(dir, "agents")).map((f) => {
    const raw = readBounded(f), stem = path.basename(f, ".md"), meta = agentMetaFrom(raw, stem), body = parseFrontmatter(raw).body.trim(), id = uniqueId(sanitizeToken(meta.name) || sanitizeToken(stem) || namespace, usedAgents)
    return { id, description: meta.description || source.manifest.description, promptPath: `prompts/${id}.md`, prompt: body ? `${body}\n` : `You operate the ${source.manifest.name} plugin.\n`, tools: meta.tools.map((t) => `harness:tool/${sanitizeToken(t)}`), ...(meta.model === "inherit" ? {} : { model: meta.model }) }
  })
  const { groups: hookGroups, eventNames: hookEventNames } = parseClaudeHooks(readValidatedHooks(dir)), hookNames = Object.keys(hookGroups).filter((n) => (hookGroups[n]?.length ?? 0) > 0).sort()
  const identity = { id: `claude/${namespace}`, version: source.manifest.version, publisher: "claude" }, runtimePath = "runtime/claude-plugin.json", hooksPath = "hooks/hooks.json", supportFiles: { path: string; content: string }[] = [], executables: string[] = []
  const walk = (d: string) => {
    for (const e of sorted(d)) if (e !== ".git" && e !== "node_modules") {
      const abs = path.join(d, e), st = fs.lstatSync(abs)
      if (st.isSymbolicLink()) throw new TranslateError(`${abs} is a symlink; Claude bundle imports require closed regular-file sources`)
      if (st.isDirectory()) walk(abs); else if (st.isFile()) {
        const rel = path.relative(dir, abs).split(path.sep).join("/")
        supportFiles.push({ path: `claude-plugin/${rel}`, content: fs.readFileSync(abs, "utf8") })
        if (st.mode & 0o111) executables.push(rel)
      }
    }
  }; walk(dir)
  const runtime = `${JSON.stringify({ format_version: 1, identity, namespace, skills, hookGroups, hookEventNames, executables }, null, 2)}\n`
  const hookFiles = !hookNames.length ? [] : [{ path: hooksPath, content: `${JSON.stringify({ schema_version: 1, hooks: hookNames.flatMap((event) => (hookGroups[event] ?? []).flatMap((g) => g.commands.map((c) => ({ event, ...(g.matcher.trim() ? { matcher: g.matcher.trim() } : {}), handler: { kind: "rpc" as const, method: `hook/${event}` }, ...(event === "tool.execute.before" ? { failure_mode: "fail_closed" as const } : {}), timeout_ms: Math.min(Math.max(Math.round(c.timeoutSeconds * 1000), 1), 3_600_000) })))) }, null, 2)}\n` }]
  const files = [...skills.map(({ path: p, content }) => ({ path: p, content })), ...mcp.map(({ path: p, content }) => ({ path: p, content })), ...agents.map((a) => ({ path: a.promptPath, content: a.prompt })), ...hookFiles, ...supportFiles, { path: runtimePath, content: runtime }]
  const y = JSON.stringify, usedAssets = new Set(["claude-runtime"]), sec = (l: string, items: { id: string; path: string }[]) => items.length ? [`  ${l}:`, ...items.flatMap((i) => [`    - id: ${y(i.id)}\n      path: ${y(i.path)}`])] : [`  ${l}:\n    []`]
  const manifestYaml = [
    `schema_version: 2\nkind: Bundle\nidentity:\n  id: ${y(identity.id)}\n  version: ${y(identity.version)}\n  publisher: "claude"\nnamespace: ${y(namespace)}\nresources:`,
    ...sec("skills", [...skills].sort((a, b) => a.id.localeCompare(b.id))), ...sec("mcp", mcp), ...sec("hooks", hookNames.map((id) => ({ id, path: hooksPath }))),
    `runtime:\n  kind: js\n  mode: claude\n  command: ["--bundle-runtime", ${y(runtimePath)}]\nassets:\n  - id: "claude-runtime"\n    path: ${y(runtimePath)}`,
    ...supportFiles.map((f) => `  - id: ${y(uniqueId(sanitizeToken(f.path.replace(/^claude-plugin\//, "")) || "source", usedAssets))}\n    path: ${y(f.path)}`),
    ...(agents.length ? ["agents:", ...agents.flatMap((a) => [`  - id: ${y(a.id)}`, ...(a.description ? [`    description: ${y(a.description)}`] : []), `    role: subagent\n    prompt: ${y(a.promptPath)}`, ...(a.model ? [`    model_policy:\n      model: ${y(a.model)}`] : []), ...(a.tools.length ? ["    resource_view:\n      allow:", ...[...a.tools].sort().map((t) => `        - ${y(t)}`)] : []), ...(hookNames.length ? ["    hook_refs:", ...hookNames.map((n) => `      - ${y(n)}`)] : [])])] : []),
  ].join("\n") + "\n"
  return { source, namespace, identity, skills, mcp, agents, files, manifestYaml, hookGroups, hookEventNames }
}

export function readMarketplace(root: string): Marketplace {
  const file = [path.join(root, "marketplace.json"), path.join(root, ".claude-plugin", "marketplace.json")].find((f) => fs.existsSync(f))
  if (!file) throw new MarketplaceError(`${root} has no marketplace.json`)
  let p: unknown; try { p = JSON.parse(fs.readFileSync(file, "utf8")) } catch (e) { throw new MarketplaceError(`marketplace.json is not valid JSON: ${String(e)}`) }
  if (!isRecord(p)) throw new MarketplaceError("marketplace.json must contain an object")
  const unsup = (m: string) => `${m} (v1 installs local plugin directories only)`
  const plugins = (Array.isArray(p.plugins) ? p.plugins : []).filter((r): r is Record<string, unknown> => isRecord(r) && typeof r.name === "string" && r.name.length > 0).map((r): MarketplaceEntry => {
    const name = r.name as string, src = r.source
    if (src == null || src === name) return { name, localPath: `./${name}` }
    if (typeof src === "string") return src.startsWith("./") || src.startsWith("../") ? { name, localPath: src } : { name, unsupportedReason: unsup(`source ${JSON.stringify(src)} is not a local path`) }
    if (isRecord(src) && typeof src.source === "string") {
      if ((src.source === "local" || src.source === "./") && typeof src.path === "string" && src.path) return { name, localPath: src.path }
      if (src.source === "git") { const repo = src.repo ?? src.url; if (typeof repo === "string" && repo) return { name, gitUrl: repo } }
      return { name, unsupportedReason: unsup(`source kind ${JSON.stringify(src.source)} is not supported`) }
    }
    return { name, unsupportedReason: unsup("source declaration is not a local path") }
  })
  return { root, name: typeof p.name === "string" ? p.name : path.basename(root), plugins }
}

export function resolveMarketplaceEntry(m: Marketplace, e: MarketplaceEntry): string {
  if (e.gitUrl !== undefined) throw new MarketplaceError(`marketplace entry ${e.name} requires shallow-clone resolution`)
  if (e.unsupportedReason !== undefined) throw new MarketplaceError(`marketplace entry ${e.name} is not installable: ${e.unsupportedReason}`)
  const root = path.resolve(m.root), target = path.resolve(m.root, e.localPath ?? e.name)
  if (target !== root && !target.startsWith(root + path.sep)) throw new MarketplaceError(`marketplace entry ${e.name} escapes the marketplace root`)
  return target
}

export async function withResolvedMarketplaceEntry<T>(m: Marketplace, e: MarketplaceEntry, action: (dir: string) => Promise<T>): Promise<T> {
  if (e.gitUrl === undefined) return action(resolveMarketplaceEntry(m, e))
  if (e.gitUrl.startsWith("-")) throw new MarketplaceError(`marketplace entry ${e.name} has an invalid git URL`)
  const tmp = await mkdtemp(path.join(os.tmpdir(), "hya-claude-marketplace-")), checkout = path.join(tmp, "plugin")
  try {
    // GIT_ALLOW_PROTOCOL overrides git config: only https and ssh (scp-style included), never ext, file or local paths.
    const clone = Bun.spawn(["git", "clone", "--depth", "1", "--", e.gitUrl, checkout], { env: { ...process.env, GIT_ALLOW_PROTOCOL: "https:ssh", GIT_TERMINAL_PROMPT: "0" }, stdout: "pipe", stderr: "pipe" })
    const [stderr, status] = await Promise.all([new Response(clone.stderr).text(), clone.exited])
    if (status !== 0) throw new MarketplaceError(`cannot clone marketplace entry ${e.name}: ${stderr.trim()}`)
    return await action(checkout)
  } finally { await rm(tmp, { recursive: true, force: true }) }
}
