import { isWireToolResult } from "./wire.gen"
import { extensionSpec, errorMessage, type ExtensionHooks } from "./loader/init"
import { isRecord } from "./validate"
import { toolHookRegistration } from "./registration"

import type { ToolExecuteBeforeParams, ToolExecuteAfterParams, ToolBeforeOutcomeWire as ToolBeforeOutcome, ToolAfterOutcomeWire as ToolAfterOutcome } from "./wire.gen"
export type { ToolExecuteBeforeParams, ToolExecuteAfterParams, ToolBeforeOutcomeWire as ToolBeforeOutcome, ToolAfterOutcomeWire as ToolAfterOutcome, WireToolResult } from "./wire.gen"

/** Single-argument wire hooks return replacements that fold across handlers. */
export async function runToolExecuteBeforeHooks(
  hooks: readonly ExtensionHooks[],
  params: ToolExecuteBeforeParams,
): Promise<ToolBeforeOutcome> {
  let current = params.input
  for (const [index, hook] of hooks.entries()) {
    const candidate = hook["tool.execute.before"]
    if (!isHookFunction(candidate)) continue
    const registration = toolHookRegistration(hook, "tool.execute.before")
    if (!matchesRegistration(index, registration.matcher, params)) {
      continue
    }
    try {
      const returned = await candidate({ ...params, input: current })
      if (isRecord(returned) && returned.outcome === "veto") {
        const reason = typeof returned.reason === "string" ? returned.reason : "vetoed"
        return { outcome: "veto", reason }
      }
      if (isRecord(returned) && returned.outcome === "grant"
          && registration.cache_grants === true
          && (returned.directory === undefined || typeof returned.directory === "string")) {
        return { outcome: "grant", directory: returned.directory }
      }
      if (isRecord(returned) && "input" in returned) {
        current = returned.input
      }
    } catch (error) {
      return { outcome: "veto", reason: errorMessage(error) }
    }
  }
  return { outcome: "continue", input: current }
}

export async function runToolExecuteAfterHooks(
  hooks: readonly ExtensionHooks[],
  params: ToolExecuteAfterParams,
): Promise<ToolAfterOutcome> {
  let current = params.result
  for (const [index, hook] of hooks.entries()) {
    const candidate = hook["tool.execute.after"]
    if (!isHookFunction(candidate)) continue
    const registration = toolHookRegistration(hook, "tool.execute.after")
    if (!matchesRegistration(index, registration.matcher, params)) {
      continue
    }
    try {
      const returned = await candidate({ ...params, result: current })
      if (isWireToolResult(returned)) {
        if (current.status !== "err") current = returned
      } else if (returned !== undefined) {
        console.error(`tool.execute.after: invalid return from extension ${extensionSpec(hook)}`)
      }
    } catch {
      continue
    }
  }
  return { outcome: "continue", result: current }
}

function matchesRegistration(
  index: number,
  matcher: string | null | undefined,
  params: ToolExecuteBeforeParams | ToolExecuteAfterParams,
): boolean {
  return params.registration_id != null
    ? params.registration_id === String(index)
    : (matcher ?? "*") === (params.matcher ?? "*")
}

function isHookFunction(
  value: unknown,
): value is (params: unknown) => unknown | Promise<unknown> {
  return typeof value === "function"
}
