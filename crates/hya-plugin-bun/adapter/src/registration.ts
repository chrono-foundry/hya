import type { HookRegistration } from "./contributions"
import type { ExtensionHooks } from "./loader/init"

export type { HookRegistration } from "./contributions"

/**
 * The hya wire hook names the adapter dispatches. Extensions register
 * handlers under these exact names on their server result object.
 */
import { isHookRegistration, isChatParamsScope, type ChatParamsScope, type HookName } from "./wire.gen"
export type { HookName } from "./wire.gen"

export const HOOK_NAMES = [
  "event",
  "command.execute.before",
  "experimental.text.complete",
  "message.user.before",
  "chat.params",
  "tool.execute.before",
  "tool.execute.after",
  "permission.ask",
  "permission.approve",
  "model.fallback",
] as const satisfies readonly HookName[]


const CHAT_SCOPES = ["params_only", "last_message", "full_history"] as const

export function chatParamsScope(hook: ExtensionHooks): ChatParamsScope {
  const scope = hook["chat.params.scope"]
  if (scope === undefined) return "params_only"
  if (!isChatParamsScope(scope)) throw new Error("invalid chat.params.scope")
  return scope
}

export function toolHookRegistration(
  hook: ExtensionHooks,
  name: "tool.execute.before" | "tool.execute.after",
): HookRegistration {
  const metadata = hook[`${name}.registration`]
  if (metadata === undefined) return { name }
  const registration: Record<string, unknown> = { ...metadata as object, name }
  if (!isHookRegistration(registration)) throw new Error(`invalid ${name}.registration`)
  const { matcher, ...fields } = registration
  return matcher == null ? fields : { ...fields, matcher }
}

export function hookRegistrationsFrom(
  hooks: readonly ExtensionHooks[],
): readonly HookRegistration[] {
  const seen = new Set<HookName>()
  const registrations: HookRegistration[] = []
  let scope: ChatParamsScope = "params_only"
  for (const [index, hook] of hooks.entries()) {
    if (typeof hook["chat.params"] === "function") {
      const requested = chatParamsScope(hook)
      if (CHAT_SCOPES.indexOf(requested) > CHAT_SCOPES.indexOf(scope)) scope = requested
    }
    for (const name of HOOK_NAMES) {
      if (hook[name] === undefined) continue
      if (name === "tool.execute.before" || name === "tool.execute.after") {
        registrations.push({ ...toolHookRegistration(hook, name), registration_id: String(index) })
      } else if (!seen.has(name)) {
        seen.add(name)
        registrations.push({ name })
      }
    }
  }
  return scope === "params_only" ? registrations : registrations.map(
    (hook) => hook.name === "chat.params" ? { ...hook, scope } : hook,
  )
}
