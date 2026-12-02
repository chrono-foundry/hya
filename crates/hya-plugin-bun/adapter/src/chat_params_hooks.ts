import { isDeepStrictEqual } from "node:util"
import { extensionSpec, type ExtensionHooks } from "./loader/init"
import { chatParamsScope } from "./registration"
import { isRecord } from "./validate"
import {
  isChatParamsPatch,
  type ChatParamsParams,
  type ChatParamsOutcomeWire,
  type ChatParamsPatch,
  type ChatParamsScope,
  type WireCompletionRequest,
} from "./wire.gen"

const patchFields = new Set([
  "model", "system", "messages", "tools", "temperature", "top_p",
  "max_output_tokens", "reasoning_effort", "extra",
])

function canonicalFields({ headers, reasoning, ...fields }: Readonly<Record<string, unknown>>) {
  return {
    ...fields,
    ...(headers !== undefined && { extra: headers }),
    ...(reasoning != null && { reasoning_effort: reasoning }),
  }
}

function normalizePatch(value: unknown, scope: ChatParamsScope): ChatParamsPatch | undefined {
  if (!isRecord(value)) return
  const { request, outcome, ...outer } = value
  if (request !== undefined && !isRecord(request)) return
  if (outcome !== undefined && (request === undefined || outcome !== "continue")) return

  const legacy = request === undefined ? {} : Object.fromEntries(
    Object.entries(canonicalFields(request)).filter(([key]) => patchFields.has(key)),
  )
  if (scope === "params_only") delete legacy.messages
  if (scope !== "full_history") delete legacy.tools
  const patch = { ...legacy, ...canonicalFields(outer) }
  if (Object.keys(patch).every((key) => patchFields.has(key)) && isChatParamsPatch(patch)) {
    return patch
  }
}

// History nodes are shared across scoped views. Freeze each one before its
// first handoff so even an edit followed by a throw cannot affect the chain.
function freezeHistory(value: unknown, frozen: WeakSet<object>): void {
  if (typeof value !== "object" || value === null || frozen.has(value)) return
  frozen.add(value)
  for (const child of Object.values(value)) freezeHistory(child, frozen)
  Object.freeze(value)
}

export async function runChatParamsHooks(
  hooks: readonly ExtensionHooks[],
  params: ChatParamsParams,
): Promise<ChatParamsOutcomeWire> {
  let current = params.request
  let patch: ChatParamsPatch = {}
  const frozen = new WeakSet<object>()
  for (const hook of hooks) {
    const handler = hook["chat.params"]
    if (typeof handler !== "function") continue

    const scope = chatParamsScope(hook)
    const { messages, tools, ...scalars } = current
    const request: WireCompletionRequest = scope === "full_history"
      ? current
      : scope === "last_message"
        ? { ...scalars, messages: messages?.slice(-1) ?? [] }
        : scalars
    try {
      freezeHistory(request.messages, frozen)
      freezeHistory(request.tools, frozen)
      const value: unknown = await handler({
        ...params, scope,
        request: { ...request, ...(request.extra !== undefined && { extra: { ...request.extra } }) },
      })
      if (value === undefined) continue
      const returned = normalizePatch(value, scope)
      if (returned === undefined
        || (returned.messages != null && (
          scope === "params_only" || (scope === "last_message" && returned.messages.length > 1)
        ))
        || (returned.tools != null && scope !== "full_history")) {
        console.error(`chat.params: invalid return from extension ${extensionSpec(hook)}`)
        continue
      }
      const edits = Object.fromEntries(Object.entries(returned).filter(
        ([key, value]) => value !== undefined && !isDeepStrictEqual(value, request[key as keyof WireCompletionRequest]),
      )) as ChatParamsPatch
      const { messages: nextMessages, tools: nextTools, model, extra, ...nextScalars } = edits
      const mergedMessages = nextMessages != null && scope === "last_message"
        ? [...(messages?.slice(0, -1) ?? []), ...nextMessages]
        : nextMessages
      const next = {
        ...nextScalars,
        ...(model != null && { model }),
        ...(extra != null && { extra }),
        ...(mergedMessages != null && { messages: mergedMessages }),
        ...(nextTools != null && { tools: nextTools }),
      }
      current = { ...current, ...next, model: model ?? current.model }
      patch = { ...patch, ...next }
    } catch {
      // Enrichment is fail-open.
    }
  }
  return { outcome: "continue", patch }
}
