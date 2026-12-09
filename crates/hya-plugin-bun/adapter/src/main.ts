import { dlopen } from "bun:ffi"
import { createWriteStream } from "node:fs"
import path from "node:path"
import { finished } from "node:stream/promises"
import { HOOK_RUNNERS, hookRegistrationsFrom, runEventHooks } from "./hooks"
import { buildToolRegistry, callRegisteredTool, loadExtensionContributions, type ExtensionHooks, type ExtensionToolDefinition } from "./loader"
import { ERROR_CODES, errMsg, errorResponse, isNonEmptyString, isRecord, okResponse, type JsonRpcMessage } from "./protocol"
import { runStdio, writeWithDrain, type HandledRequest, type TextSink } from "./stdio"
import { HOOK_METHODS, isEventNotificationParams, isHookName, isHookParams, isToolCallParams } from "./wire.gen"

export const VERSION = "1.0.0", PROTOCOL_VERSION = 1
export type RuntimeOptions = { readonly input: ReadableStream<Uint8Array>; readonly stdout: TextSink; readonly stderr: TextSink; readonly version: string; readonly pluginId?: string; readonly extensions: readonly string[]; readonly env?: Readonly<Record<string, string | undefined>> }

const validateInit = (v: unknown): string | undefined =>
  !isRecord(v) ? "params must be an object"
  : v.protocol_version !== PROTOCOL_VERSION ? `params.protocol_version must be ${PROTOCOL_VERSION}`
  : !isRecord(v.host) || !isNonEmptyString(v.host.name) || !isNonEmptyString(v.host.version) ? "params.host must carry name and version strings"
  : (v.activation_id === undefined) !== (v.lifecycle === undefined) ? "activation_id and lifecycle must be supplied together"
  : v.activation_id !== undefined && !isNonEmptyString(v.activation_id) ? "params.activation_id must be a non-empty string"
  : v.lifecycle !== undefined && v.lifecycle !== "transient" && v.lifecycle !== "resident" ? 'params.lifecycle must be "transient" or "resident"' : undefined

export async function runAdapter(options: RuntimeOptions): Promise<void> {
  const hooks: ExtensionHooks[] = [], tools = new Map<string, ExtensionToolDefinition>(), pluginId = options.pluginId ?? "bun", env = options.env ?? process.env
  const err = (id: number, code: number, msg: string): HandledRequest => ({ response: errorResponse(id, code, msg), ok: false })
  await runStdio(options, async ({ id, method, params }: JsonRpcMessage): Promise<HandledRequest> => {
    if (id === undefined) { if (method === HOOK_METHODS.Event && isEventNotificationParams(params)) await runEventHooks(hooks, params.envelope); return { response: "", ok: false } }
    if (method === "initialize") {
      const bad = validateInit(params); if (bad) return err(id, ERROR_CODES.INVALID_PARAMS, bad)
      const loaded = options.extensions.length === 0 ? { hooks: [], skills: [], workspaceAdapters: [], errors: [] } : await loadExtensionContributions(options.extensions, env)
      if (loaded.errors.length > 0) return err(id, ERROR_CODES.INTERNAL_ERROR, loaded.errors.map((e) => `${e.spec}: ${e.message}`).join("; "))
      const reg = buildToolRegistry(loaded.hooks)
      if (reg.errors.length > 0) return err(id, ERROR_CODES.INTERNAL_ERROR, reg.errors.map((e) => e.message).join("; "))
      hooks.splice(0, hooks.length, ...loaded.hooks); tools.clear(); for (const [k, v] of reg.tools) tools.set(k, v)
      return { response: okResponse(id, { protocol_version: PROTOCOL_VERSION, plugin: { id: pluginId, version: options.version, kind: "bun" }, hooks: hookRegistrationsFrom(loaded.hooks), tools: reg.infos, skills: loaded.skills, workspaceAdapters: loaded.workspaceAdapters }), ok: true }
    }
    if (method === "shutdown") {
      for (const h of hooks.toReversed()) if (typeof h.dispose === "function") { try { await (h.dispose as () => unknown)() } catch (e) { await options.stderr.write(`bun extension dispose: ${errMsg(e)}\n`) } }
      return { response: okResponse(id, {}), ok: true }
    }
    if (method === "tool/call") return isToolCallParams(params) ? { response: okResponse(id, await callRegisteredTool(tools, params)), ok: true } : err(id, ERROR_CODES.INVALID_PARAMS, "invalid tool/call params")
    if (method.startsWith("hook/")) {
      const name = method.slice(5)
      if (isHookName(name) && HOOK_RUNNERS[name]) return isHookParams(name, params) ? { response: okResponse(id, await HOOK_RUNNERS[name]!(hooks, params as never)), ok: true } : err(id, ERROR_CODES.INVALID_PARAMS, `invalid ${name} params`)
    }
    return err(id, ERROR_CODES.METHOD_NOT_FOUND, `method not found: ${method}`)
  })
}

if (import.meta.main) {
  const raw = Bun.argv.slice(2), args = raw[0] === "--" ? raw.slice(1) : raw, fail = (m: string): never => { console.error(m); process.exit(1) }
  if (args.length === 1 && args[0] === "--version") { console.log(VERSION); process.exit(0) }
  if (args.length === 1 && (args[0] === "--help" || args[0] === "-h")) { console.log(`hya-bun-adapter ${VERSION}\nUsage: bun run src/main.ts [--help|--version|--plugin-id <id>|--bundle-extension <absolute-path> ...|--extension <absolute-path> ...]`); process.exit(0) }
  const extensions: string[] = []; let pluginId: string | undefined
  for (let i = 0; i < args.length; i += 2) {
    const f = args[i], v = args[i + 1]
    if (f === "--plugin-id") { if (!v?.trim()) fail("--plugin-id requires a non-empty value"); if (pluginId !== undefined) fail("--plugin-id may be supplied only once"); pluginId = v }
    else if (f === "--bundle-extension" || f === "--extension") { if (!v || (!path.isAbsolute(v) && !v.startsWith("file://"))) fail(`${f} requires an absolute path`); extensions.push(v) }
    else fail(`unknown startup argument: ${f ?? ""}`)
  }
  // Keep the protocol pipe private across exec, and redirect fd 1 before importing extensions.
  const darwin = process.platform === "darwin"
  const libc = dlopen(darwin ? "/usr/lib/libSystem.B.dylib" : "libc.so.6", {
    dup: { args: ["i32"], returns: "i32" },
    ioctl: { args: ["i32", "u64"], returns: "i32" },
    dup2: { args: ["i32", "i32"], returns: "i32" },
  })
  const protocolFd = libc.symbols.dup(1)
  if (protocolFd < 0) fail("cannot duplicate adapter stdout for JSON-RPC")
  const FIOCLEX = darwin ? 0x20006601n : 0x5451n
  if (libc.symbols.ioctl(protocolFd, FIOCLEX) < 0) fail("cannot make adapter protocol fd close on exec")
  if (libc.symbols.dup2(2, 1) < 0) fail("cannot redirect extension stdout to stderr")
  libc.close()
  const protocolOut = createWriteStream("", { fd: protocolFd })
  await runAdapter({ input: Bun.stdin.stream(), stdout: { write: (d) => writeWithDrain(protocolOut, d) }, stderr: { write: (d) => process.stderr.write(d) }, version: VERSION, extensions, pluginId, env: process.env })
  protocolOut.end()
  await finished(protocolOut)
}
