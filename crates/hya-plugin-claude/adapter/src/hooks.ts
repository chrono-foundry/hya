/**
 * Claude Code hook translation (design §5.2): `hooks/hooks.json` declarations
 * become hya hook registrations, and the adapter executes the underlying
 * shell commands with the Claude Code stdin/stdout JSON contract, translating
 * CC decisions into hya veto/allow replies.
 *
 * Event mapping (CC → hya):
 *
 * | Claude Code       | hya hook                |
 * | ----------------- | ----------------------- |
 * | `PreToolUse`      | `tool.execute.before`   |
 * | `PostToolUse`     | `tool.execute.after`    |
 * | `UserPromptSubmit`| `message.user.before`   |
 * | `PreCompact`      | `compaction.before`     |
 * | `SessionStart`    | `session.start`         |
 * | `SessionEnd`      | `session.end`           |
 *
 * Bundle-declared hook points (`<publisher>/<name>:<point>`) are mapped
 * generically via manifest-declared `hook_aliases` (e.g.
 * `{ "SubagentStart": "acme/runner:spawn" }`), without hardcoding any bundle
 * identity in the adapter.
 */

import { isRecord } from "./validate"

import type { HookName as WireHookName } from "./wire.gen"
export type { HookRegistration } from "./wire.gen"
import type { HookRegistration } from "./wire.gen"

/** Bundle-declared hook point (`<publisher>/<name>:<point>`). */
export type DeclaredHookPoint = `${string}/${string}:${string}`

/** Core hook points translated from Claude Code lifecycle events. */
export type CoreHookName = Extract<WireHookName,
  | "event"
  | "command.execute.before"
  | "message.user.before"
  | "tool.execute.before"
  | "tool.execute.after"
  | "compaction.before"
  | "session.start"
  | "session.end"
>

/** Any hya hook name handled by the adapter (core or manifest-aliased declared point). */
export type HookName = CoreHookName | DeclaredHookPoint

/** Manifest-declared mapping from a Claude Code event name to a bundle hook point. */
export type HookAliases = Readonly<Record<string, DeclaredHookPoint>>

/** One CC hook command: the `hooks: [{type: "command", command}]` entry. */
export type ClaudeHookCommand = {
  /** Shell command text executed via `sh -c`. */
  readonly command: string
  /** Optional per-hook timeout in seconds (CC default 60). */
  readonly timeoutSeconds: number
}

/** One CC matcher group: filter plus the commands it fans out to. */
export type ClaudeHookGroup = {
  /** CC matcher expression (`""`/`*` = all; otherwise `|`-separated names). */
  readonly matcher: string
  readonly commands: readonly ClaudeHookCommand[]
}

/** The parsed `hooks/hooks.json` surface. */
export type ClaudeHooks = {
  readonly groups: Readonly<Record<string, readonly ClaudeHookGroup[]>>
  /** Reverse map from declared hook point → source Claude Code event name. */
  readonly eventNames?: Readonly<Record<string, string>>
}

const CC_EVENT_TO_HYA: Readonly<Record<string, CoreHookName>> = {
  "PreToolUse": "tool.execute.before",
  "PostToolUse": "tool.execute.after",
  "UserPromptSubmit": "message.user.before",
  "PreCompact": "compaction.before",
  "SessionStart": "session.start",
  "SessionEnd": "session.end",
}

/** Check whether `value` has valid `<publisher>/<name>:<point>` declared-point syntax. */
export function isDeclaredHookPoint(value: unknown): value is DeclaredHookPoint {
  if (typeof value !== "string") {
    return false
  }
  const colon = value.indexOf(":")
  if (colon <= 0 || colon === value.length - 1) {
    return false
  }
  const bundle = value.slice(0, colon)
  const point = value.slice(colon + 1)
  return bundle.includes("/") && !bundle.startsWith("/") && !bundle.endsWith("/") && point.length > 0
}

/** Extract validated manifest-declared `hook_aliases` from a `hooks.json` document. */
export function readHookAliases(document: unknown): Record<string, DeclaredHookPoint> {
  const aliases: Record<string, DeclaredHookPoint> = {}
  if (!isRecord(document) || !isRecord(document["hook_aliases"])) {
    return aliases
  }
  for (const [ccEvent, point] of Object.entries(document["hook_aliases"])) {
    if (ccEvent.length > 0 && isDeclaredHookPoint(point)) {
      aliases[ccEvent] = point
    }
  }
  return aliases
}

/**
 * Parse a `hooks.json` document. Unknown CC event names (not in the core map
 * and not declared in `hook_aliases`) are dropped; groups without
 * `type: "command"` entries are dropped (v1 has no prompt/device transport).
 */
export function parseClaudeHooks(document: unknown, aliases?: HookAliases): ClaudeHooks {
  const groups: Record<string, ClaudeHookGroup[]> = {
    event: [],
    "command.execute.before": [],
    "message.user.before": [],
    "tool.execute.before": [],
    "tool.execute.after": [],
    "compaction.before": [],
    "session.start": [],
    "session.end": [],
  }
  const eventNames: Record<string, string> = {}
  if (!isRecord(document)) {
    return { groups, eventNames }
  }
  const resolvedAliases: Record<string, DeclaredHookPoint> = {
    ...readHookAliases(document),
    ...(aliases ?? {}),
  }
  const eventDocument = isRecord(document["hooks"]) ? document["hooks"] : document
  for (const [ccEvent, rawValue] of Object.entries(eventDocument)) {
    if (ccEvent === "hook_aliases") {
      continue
    }
    const hyaName: HookName | undefined = CC_EVENT_TO_HYA[ccEvent] ?? resolvedAliases[ccEvent]
    if (hyaName === undefined || !Array.isArray(rawValue)) {
      continue
    }
    if (CC_EVENT_TO_HYA[ccEvent] === undefined) {
      eventNames[hyaName] = ccEvent
    }
    const bucket = groups[hyaName] ?? (groups[hyaName] = [])
    for (const rawGroup of rawValue) {
      if (!isRecord(rawGroup)) {
        continue
      }
      const matcher = typeof rawGroup["matcher"] === "string" ? rawGroup["matcher"] : ""
      const commands: ClaudeHookCommand[] = []
      const rawCommands = Array.isArray(rawGroup["hooks"]) ? rawGroup["hooks"] : []
      for (const rawCommand of rawCommands) {
        if (
          !isRecord(rawCommand) ||
          rawCommand["type"] !== "command" ||
          typeof rawCommand["command"] !== "string" ||
          rawCommand["command"].length === 0
        ) {
          continue
        }
        const timeout =
          typeof rawCommand["timeout"] === "number" && rawCommand["timeout"] > 0
            ? rawCommand["timeout"]
            : 60
        commands.push({ command: rawCommand["command"], timeoutSeconds: timeout })
      }
      if (commands.length > 0) {
        bucket.push({ matcher, commands })
      }
    }
  }
  return { groups, eventNames }
}

/** Distinct hook registrations declared by the parsed hooks document. */
export function hookRegistrationsFrom(hooks: ClaudeHooks): readonly HookRegistration[] {
  return Object.keys(hooks.groups)
    .filter((name) => (hooks.groups[name]?.length ?? 0) > 0)
    .sort()
    .map((name) => {
      const registration = { name: name as WireHookName }
      if (name !== "tool.execute.before" && name !== "tool.execute.after") return registration
      const groups = hooks.groups[name] ?? []
      if (groups.some(({ matcher }) => matcher.trim() === "" || matcher.trim() === "*")) {
        return registration
      }
      const names = new Set(groups.flatMap(({ matcher }) =>
        matcher.split("|").map((part) => part.trim()).filter(Boolean),
      ))
      // The Claude adapter still checks each command group in its original order.
      if (names.size === 0 || [...names].some((name) => !/^[-a-zA-Z0-9_.:/]+$/.test(name))) {
        return registration
      }
      for (const [native, claude] of Object.entries(CLAUDE_TOOL_NAMES)) {
        if (names.has(claude)) names.add(native)
      }
      return { ...registration, matcher: [...names].join("|") }
    })
}

/** CC matcher matching: `""`/`*` match everything, else `|`-separated names. */
export function matcherMatches(matcher: string, toolName: string): boolean {
  const trimmed = matcher.trim()
  if (trimmed.length === 0 || trimmed === "*") {
    return true
  }
  return trimmed
    .split("|")
    .map((part) => part.trim())
    .includes(toolName)
}

const CLAUDE_TOOL_NAMES: Readonly<Record<string, string>> = {
  read: "Read",
  bash: "Bash",
  write: "Write",
  edit: "Edit",
  glob: "Glob",
  grep: "Grep",
}

/** Translate canonical hya builtin names into Claude Code's tool vocabulary. */
export function claudeToolName(nativeName: string): string {
  return CLAUDE_TOOL_NAMES[nativeName] ?? nativeName
}

/** Build the CC stdin payload for one dispatched hya hook call. */
export function claudeHookPayload(
  hookName: HookName | string,
  params: {
    readonly session?: string
    readonly cwd?: string
    readonly tool?: string
    readonly input?: unknown
    readonly result?: unknown
    readonly eventName?: string
  },
): Record<string, unknown> {
  const payload: Record<string, unknown> = {
    session_id: params.session ?? "",
    transcript_path: "",
    cwd: params.cwd ?? process.cwd(),
    hook_event_name: params.eventName ?? reverseEventName(hookName),
  }
  if (hookName === "tool.execute.before" || hookName === "tool.execute.after") {
    payload["tool_name"] = params.tool ?? ""
    payload["tool_input"] = params.input ?? {}
  }
  if (hookName === "tool.execute.after") {
    payload["tool_response"] = params.result ?? null
  }
  return payload
}

/** Execute one CC hook command; process failures reject with diagnostics. */
export async function runClaudeHookCommand(
  hook: ClaudeHookCommand,
  payload: unknown,
  pluginRoot?: string,
): Promise<{ readonly stdout: string }> {
  const command = pluginRoot === undefined
    ? hook.command
    : hook.command.replaceAll("${CLAUDE_PLUGIN_ROOT}", pluginRoot)
  const process_ = Bun.spawn(["sh", "-c", command], {
    ...(pluginRoot === undefined ? {} : { cwd: pluginRoot }),
    env: pluginRoot === undefined
      ? process.env
      : { ...process.env, CLAUDE_PLUGIN_ROOT: pluginRoot },
    stdin: new Blob([JSON.stringify(payload)]),
    stdout: "pipe",
    stderr: "pipe",
  })
  const timeout = setTimeout(() => {
    process_.kill()
  }, hook.timeoutSeconds * 1000)
  try {
    const [stdout, stderr, exitCode] = await Promise.all([
      new Response(process_.stdout).text(),
      new Response(process_.stderr).text(),
      process_.exited,
    ])
    if (exitCode !== 0) {
      throw new Error(`Claude hook exited ${exitCode}: ${stderr}`)
    }
    return { stdout }
  } finally {
    clearTimeout(timeout)
  }
}

/**
 * Translate the first JSON object on a CC hook's stdout into a hya
 * `tool.execute.before` outcome. CC conventions understood:
 * `decision: "block"`, `permissionDecision: "deny"`, and
 * `hookSpecificOutput.permissionDecision: "deny"` veto the tool call with the
 * declared reason; anything else continues.
 */
export function toolDecisionFromClaudeStdout(
  stdout: string,
): { readonly outcome: "continue" } | { readonly outcome: "veto"; readonly reason: string } | undefined {
  const parsed = firstJsonObject(stdout)
  if (parsed === undefined) {
    return undefined
  }
  const direct = decisionFromObject(parsed)
  if (direct !== undefined) {
    return direct
  }
  const specific = parsed["hookSpecificOutput"]
  if (isRecord(specific)) {
    return decisionFromObject(specific)
  }
  return undefined
}

function decisionFromObject(
  object: Record<string, unknown>,
):
  | { readonly outcome: "continue" }
  | { readonly outcome: "veto"; readonly reason: string }
  | undefined {
  const fallbackReason = "blocked by Claude Code hook"
  const reason =
    typeof object["reason"] === "string"
      ? object["reason"]
      : typeof object["permissionDecisionReason"] === "string"
        ? (object["permissionDecisionReason"] as string)
        : fallbackReason
  const permission = object["permissionDecision"]
  if (object["decision"] === "block" || permission === "deny" || permission === "ask") {
    return { outcome: "veto", reason }
  }
  if (object["decision"] === "approve" || permission === "allow") {
    return { outcome: "continue" }
  }
  return undefined
}

/** Extract the first JSON object embedded in a CC hook stdout blob. */
export function firstJsonObject(stdout: string): Record<string, unknown> | undefined {
  const start = stdout.indexOf("{")
  if (start < 0) {
    return undefined
  }
  for (let end = stdout.lastIndexOf("}"); end > start; end = stdout.lastIndexOf("}", end - 1)) {
    try {
      const parsed: unknown = JSON.parse(stdout.slice(start, end + 1))
      if (isRecord(parsed)) {
        return parsed
      }
      return undefined
    } catch {
      continue
    }
  }
  return undefined
}

function reverseEventName(hookName: string): string {
  switch (hookName) {
    case "tool.execute.before":
      return "PreToolUse"
    case "tool.execute.after":
      return "PostToolUse"
    case "message.user.before":
      return "UserPromptSubmit"
    case "compaction.before":
      return "PreCompact"
    case "session.start":
      return "SessionStart"
    case "session.end":
      return "SessionEnd"
    default:
      return hookName
  }
}
