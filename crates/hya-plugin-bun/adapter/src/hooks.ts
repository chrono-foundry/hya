import { isDeepStrictEqual } from "node:util"
import { extensionSpec, type ExtensionHooks } from "./loader"
import { errMsg, isNonEmptyString, isRecord } from "./protocol"
import * as W from "./wire.gen"

export const HOOK_NAMES = ["event", "command.execute.before", "experimental.text.complete", "message.user.before", "chat.params", "tool.execute.before", "tool.execute.after", "permission.ask", "permission.approve", "model.fallback"] as const satisfies readonly W.HookName[]
const CHAT_SCOPES = ["params_only", "last_message", "full_history"] as const
const PATCH_FIELDS = new Set(["model", "system", "messages", "tools", "temperature", "max_output_tokens", "reasoning_effort", "extra"])
type HookFn = (params: unknown) => unknown | Promise<unknown>

const chatScope = (h: ExtensionHooks): W.ChatParamsScope => { const s = h["chat.params.scope"]; if (s === undefined) return "params_only"; if (!W.isChatParamsScope(s)) throw new Error("invalid chat.params.scope"); return s }
const toolReg = (h: ExtensionHooks, name: "tool.execute.before" | "tool.execute.after"): W.HookRegistration => {
  const m = h[`${name}.registration`]; if (m === undefined) return { name }
  const reg: Record<string, unknown> = { ...(m as object), name }; if (!W.isHookRegistration(reg)) throw new Error(`invalid ${name}.registration`)
  const { matcher, ...fields } = reg; return matcher == null ? fields : { ...fields, matcher }
}
const matchesReg = (i: number, m: string | null | undefined, p: W.ToolExecuteBeforeParams | W.ToolExecuteAfterParams) => p.registration_id != null ? p.registration_id === String(i) : (m ?? "*") === (p.matcher ?? "*")

export function hookRegistrationsFrom(hooks: readonly ExtensionHooks[]): readonly W.HookRegistration[] {
  const seen = new Set<W.HookName>(), regs: W.HookRegistration[] = []
  let scope: W.ChatParamsScope = "params_only"
  for (const [i, h] of hooks.entries()) {
    if (typeof h["chat.params"] === "function") { const req = chatScope(h); if (CHAT_SCOPES.indexOf(req) > CHAT_SCOPES.indexOf(scope)) scope = req }
    for (const name of HOOK_NAMES) {
      if (h[name] === undefined) continue
      if (name === "tool.execute.before" || name === "tool.execute.after") regs.push({ ...toolReg(h, name), registration_id: String(i) })
      else if (!seen.has(name)) { seen.add(name); regs.push({ name }) }
    }
  }
  return scope === "params_only" ? regs : regs.map((h) => (h.name === "chat.params" ? { ...h, scope } : h))
}

async function eachHook<R>(hooks: readonly ExtensionHooks[], name: string, fn: (f: HookFn, h: ExtensionHooks, i: number) => Promise<R | undefined>): Promise<R | undefined> {
  for (const [i, h] of hooks.entries()) if (typeof h[name] === "function") { try { const r = await fn(h[name] as HookFn, h, i); if (r !== undefined) return r } catch {} }
}

export const runEventHooks = async (hooks: readonly ExtensionHooks[], env: W.Envelope): Promise<void> => { await eachHook(hooks, "event", async (f) => { await f(env); return undefined }) }

const textRunner = (name: "message.user.before" | "command.execute.before" | "experimental.text.complete") => async (hooks: readonly ExtensionHooks[], params: W.HookParams[typeof name]): Promise<W.MessageUserBeforeOutcomeWire> => {
  let text = params.text; await eachHook(hooks, name, async (f) => { const r = await f({ ...params, text }); if (typeof r === "string") text = r; return undefined }); return { outcome: "continue", text }
}

const permRunner = (name: "permission.ask" | "permission.approve") => async (hooks: readonly ExtensionHooks[], params: W.HookParams[typeof name]): Promise<W.PermissionOutcomeWire> => (await eachHook(hooks, name, async (f) => {
  const raw = await f(params), c = typeof raw === "string" ? { outcome: raw } : raw
  if (!isRecord(c)) return undefined
  const w = c.outcome === "reject" && typeof c.feedback === "string" ? { outcome: c.outcome, feedback: c.feedback } : { outcome: c.outcome }
  return W.isPermissionOutcomeWire(w) && w.outcome !== "defer" ? w : undefined
})) ?? { outcome: "defer" }

export async function runToolExecuteBeforeHooks(hooks: readonly ExtensionHooks[], params: W.ToolExecuteBeforeParams): Promise<W.ToolBeforeOutcomeWire> {
  let input = params.input
  for (const [i, h] of hooks.entries()) {
    const fn = h["tool.execute.before"]; if (typeof fn !== "function") continue
    const reg = toolReg(h, "tool.execute.before"); if (!matchesReg(i, reg.matcher, params)) continue
    try {
      const r = await (fn as HookFn)({ ...params, input }); if (!isRecord(r)) continue
      if (r.outcome === "veto") return { outcome: "veto", reason: typeof r.reason === "string" ? r.reason : "vetoed" }
      if (r.outcome === "grant" && reg.cache_grants === true && (r.directory === undefined || typeof r.directory === "string")) return { outcome: "grant", directory: r.directory }
      if ("input" in r) input = r.input
    } catch (e) { return { outcome: "veto", reason: errMsg(e) } }
  }
  return { outcome: "continue", input }
}

export async function runToolExecuteAfterHooks(hooks: readonly ExtensionHooks[], params: W.ToolExecuteAfterParams): Promise<W.ToolAfterOutcomeWire> {
  let result = params.result
  await eachHook(hooks, "tool.execute.after", async (f, h, i) => {
    if (!matchesReg(i, toolReg(h, "tool.execute.after").matcher, params)) return undefined
    const r = await f({ ...params, result })
    if (W.isWireToolResult(r)) { if (result.status !== "err") result = r }
    else if (r !== undefined) console.error(`tool.execute.after: invalid return from extension ${extensionSpec(h)}`)
  })
  return { outcome: "continue", result }
}

const canon = ({ headers, reasoning, ...fields }: Readonly<Record<string, unknown>>) => ({ ...fields, ...(headers !== undefined && { extra: headers }), ...(reasoning != null && { reasoning_effort: reasoning }) })
const freezeDeep = (v: unknown, seen: WeakSet<object>) => { if (typeof v === "object" && v !== null && !seen.has(v)) { seen.add(v); for (const c of Object.values(v)) freezeDeep(c, seen); Object.freeze(v) } }

export async function runChatParamsHooks(hooks: readonly ExtensionHooks[], params: W.ChatParamsParams): Promise<W.ChatParamsOutcomeWire> {
  let current = params.request, patch: W.ChatParamsPatch = {}; const frozen = new WeakSet<object>()
  await eachHook(hooks, "chat.params", async (f, h) => {
    const scope = chatScope(h), { messages, tools, ...scalars } = current
    const req: W.WireCompletionRequest = scope === "full_history" ? current : scope === "last_message" ? { ...scalars, messages: messages?.slice(-1) ?? [] } : scalars
    freezeDeep(req.messages, frozen); freezeDeep(req.tools, frozen)
    const raw = await f({ ...params, scope, request: { ...req, ...(req.extra !== undefined && { extra: { ...req.extra } }) } })
    if (raw === undefined) return undefined
    let ret: W.ChatParamsPatch | undefined
    if (isRecord(raw)) {
      const { request, outcome, ...outer } = raw
      if (
        (request === undefined || isRecord(request)) &&
        (outcome === undefined || (request !== undefined && outcome === "continue")) &&
        (request === undefined || !Object.hasOwn(request, "top_p") || request.top_p === null)
      ) {
        const leg = !isRecord(request) ? {} : Object.fromEntries(Object.entries(canon(request)).filter(([k]) => PATCH_FIELDS.has(k)))
        if (scope === "params_only") delete leg.messages; if (scope !== "full_history") delete leg.tools
        const p = { ...leg, ...canon(outer) }
        if (Object.keys(p).every((k) => PATCH_FIELDS.has(k)) && W.isChatParamsPatch(p)) ret = p
      }
    }
    if (!ret || (ret.messages != null && (scope === "params_only" || (scope === "last_message" && ret.messages.length > 1))) || (ret.tools != null && scope !== "full_history")) { console.error(`chat.params: invalid return from extension ${extensionSpec(h)}`); return undefined }
    const edits = Object.fromEntries(Object.entries(ret).filter(([k, v]) => v !== undefined && !isDeepStrictEqual(v, req[k as keyof W.WireCompletionRequest]))) as W.ChatParamsPatch
    const { messages: m, tools: t, model, extra, ...nextScalars } = edits, merged = m != null && scope === "last_message" ? [...(messages?.slice(0, -1) ?? []), ...m] : m
    const next = { ...nextScalars, ...(model != null && { model }), ...(extra != null && { extra }), ...(merged != null && { messages: merged }), ...(t != null && { tools: t }) }
    current = { ...current, ...next, model: model ?? current.model }; patch = { ...patch, ...next }
  })
  return { outcome: "continue", patch }
}

export const HOOK_RUNNERS: Readonly<Partial<Record<W.HookName, (hooks: readonly ExtensionHooks[], params: never) => Promise<unknown>>>> = {
  "message.user.before": textRunner("message.user.before"), "command.execute.before": textRunner("command.execute.before"), "experimental.text.complete": textRunner("experimental.text.complete"),
  "chat.params": runChatParamsHooks, "permission.ask": permRunner("permission.ask"), "permission.approve": permRunner("permission.approve"),
  "model.fallback": async (h, p: W.ModelFallbackParams): Promise<W.ModelFallbackOutcomeWire> => {
    const model = await eachHook(h, "model.fallback", async (f) => { const r = await f(p); return isNonEmptyString(r) && r.trim() ? r : isRecord(r) && r.outcome === "retry" && isNonEmptyString(r.model) && r.model.trim() ? r.model : undefined })
    return model !== undefined ? { outcome: "retry", model } : { outcome: "give_up" }
  },
  "tool.execute.before": runToolExecuteBeforeHooks, "tool.execute.after": runToolExecuteAfterHooks,
}
