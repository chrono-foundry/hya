/**
 * State and keys for /rules. Saved rules require confirmation before
 * deletion. Active grants are revoked immediately.
 */
import type { ProjectInfo, SavedRule, SessionGrant } from "../client"
import { relativeTime } from "./catalog"
import type { KeyLike } from "../keys/bindings"
import { truncate } from "./format"

export interface RulesBusy {
  kind: "refresh" | "delete" | "revoke"
  label: string
  startedAt: number
}

export interface RulesNotice {
  text: string
  tone: "info" | "ok" | "error"
}

export interface RulesViewState {
  /** Highlighted row key. */
  rule: string | undefined
  filter: string
  filtering: boolean
  grantSession?: string
  grants?: readonly SessionGrant[]
  /** Set while `d` asks to confirm a delete. */
  confirm?: string
  busy?: RulesBusy
  notice?: RulesNotice
}

export type RulesViewOutcome =
  | { type: "none" }
  | { type: "update"; view: RulesViewState }
  | { type: "close" }
  | { type: "cancelBusy" }
  | { type: "refresh" }
  | { type: "delete"; rule: string }
  | { type: "revoke"; grant: SessionGrant }

export interface RulesKeyRow {
  keys: string
  description: string
  hint?: string
}

export const rulesKeyRows: readonly RulesKeyRow[] = [
  { keys: "Up / Down", description: "Move the highlight over rules", hint: "↑↓ move" },
  { keys: "d", description: "Revoke the highlighted grant immediately, or confirm deletion of a saved rule", hint: "d delete/revoke" },
  { keys: "Enter", description: "Confirm a pending delete" },
  { keys: "r", description: "Refresh the rule list", hint: "r refresh" },
  { keys: "/", description: "Filter by rule text, bucket, or scope; Enter keeps the filter, Esc clears it", hint: "/ filter" },
  { keys: "Esc", description: "Cancel a running call, clear the filter, cancel a pending delete, or close the view" },
]

/** `RulePermission` in words. */
export function permissionText(permission: string | undefined): string {
  const name = (permission ?? "").replace(/^RULE_PERMISSION_/, "")
  switch (name) {
    case "ALLOW": return "allow"
    case "ASK": return "ask"
    case "DENY": return "deny"
    default: return "—"
  }
}

/**
 * A saved timestamp as `Nm ago` / `Nh ago` / `Nd ago` (state/catalog.ts
 * `relativeTime`); `—` when the server left it unset (a rule saved before
 * creation times were recorded) or the timestamp does not parse.
 */
export function ruleTimeText(time: string | undefined, now: number = Date.now()): string {
  const rel = relativeTime(time, now)
  return rel ? `${rel} ago` : "—"
}

function cell(text: string, width: number): string {
  const cut = truncate(text, width)
  return cut + " ".repeat(Math.max(0, width - Bun.stringWidth(cut)))
}

function ruleText(rule: SavedRule): string {
  const tool = rule.tool || "*"
  return rule.rule || (rule.pattern ? `${tool}(${rule.pattern})` : tool)
}

function ruleBucket(rule: SavedRule): string {
  return rule.bucket || permissionText(rule.permission)
}

/**
 * A rule's project column: the Project's name when `projects` (`state.projects`)
 * has it, else the raw `projectId`; `"global"` for a rule scoped to every
 * Project (ADR-0026's `GLOBAL_PROJECT`, or an older/pre-ADR-0026 row with no
 * `projectId` at all).
 */
export function ruleProjectLabel(rule: SavedRule, projects: readonly ProjectInfo[] = []): string {
  if (rule.projectPath) return rule.projectPath.split(/[\\/]/).filter(Boolean).at(-1) ?? rule.projectPath
  const id = rule.projectId
  if (!id || id === "global") return "global"
  return projects.find((project) => project.id === id)?.name ?? id
}

const ruleWidth = (width: number): number => Math.max(8, width - 33)

/** A rule row with its bucket, scope, and saved time. */
export function ruleLine(rule: SavedRule, width: number, projects: readonly ProjectInfo[] = []): string {
  return truncate(`${cell(ruleBucket(rule), 6)} ${cell(ruleProjectLabel(rule, projects), 12)} ${cell(ruleText(rule), ruleWidth(width))} · ${ruleTimeText(rule.timeCreated)}`, width)
}

export function ruleHeaderLine(width: number): string {
  return truncate(`${cell("BUCKET", 6)} ${cell("SCOPE", 12)} ${cell("RULE", ruleWidth(width))} · SAVED`, width)
}

function matches(haystack: string, filter: string): boolean {
  const words = filter.toLowerCase().split(/\s+/).filter(Boolean)
  const text = haystack.toLowerCase()
  return words.every((word) => text.includes(word))
}

export type RuleRow = SavedRule | SessionGrant

export function rulesRowId(row: RuleRow): string {
  return "session" in row ? `grant:${row.id}` : row.id
}

export function grantLine(grant: SessionGrant): string {
  const scope = grant.scope?.slice("APPROVAL_SCOPE_".length).toLowerCase() ?? "session"
  const budget = grant.remainingBudget === undefined ? "unlimited" : `${grant.remainingBudget} left`
  return `${scope} · ${budget} · ${grant.toolOrEffect}${grant.pattern ? `(${grant.pattern})` : ""}`
}

export function shownRules(view: Pick<RulesViewState, "filter" | "grants">, rules: readonly SavedRule[]): RuleRow[] {
  const rows = [...(view.grants ?? []), ...rules]
  if (!view.filter) return rows
  return rows.filter((row) => matches("session" in row
    ? grantLine(row)
    : `${ruleText(row)}\n${ruleBucket(row)}\n${ruleProjectLabel(row)}\n${row.projectPath ?? ""}`, view.filter))
}

export function initialRulesView(rules: readonly SavedRule[]): RulesViewState {
  return { rule: rules[0]?.id, filter: "", filtering: false }
}

/** Keep the highlight on its row after a reload (the first shown row when it is gone). */
export function settleRulesView(view: RulesViewState, rules: readonly SavedRule[]): RulesViewState {
  const rows = shownRules(view, rules)
  return rows.some((row) => rulesRowId(row) === view.rule) || !rows.length ? view : { ...view, rule: rulesRowId(rows[0]!) }
}

const printable = (key: KeyLike): boolean => !key.ctrl && !key.meta && key.sequence.length === 1 && key.sequence >= " " && key.sequence !== "\x7f"
const isEnter = (key: KeyLike): boolean => !key.meta && (key.name === "return" || key.name === "enter" || key.name === "kpenter")

function move(view: RulesViewState, rules: readonly SavedRule[], step: number): RulesViewState {
  const rows = shownRules(view, rules)
  if (!rows.length) return view
  const at = rows.findIndex((row) => rulesRowId(row) === view.rule)
  return { ...view, rule: rulesRowId(rows[(at + step + rows.length) % rows.length]!) }
}

/** One key while the Saved Rules view is open. */
export function rulesViewKey(view: RulesViewState, key: KeyLike, rules: readonly SavedRule[]): RulesViewOutcome {
  if (view.busy) return key.name === "escape" ? { type: "cancelBusy" } : { type: "none" }
  if (view.confirm) {
    if (key.name === "escape") return { type: "update", view: { ...view, confirm: undefined } }
    return isEnter(key) ? { type: "delete", rule: view.confirm } : { type: "none" }
  }
  if (key.name === "up") return { type: "update", view: move(view, rules, -1) }
  if (key.name === "down") return { type: "update", view: move(view, rules, 1) }
  if (view.filtering) {
    if (key.name === "escape") return { type: "update", view: settleRulesView({ ...view, filtering: false, filter: "" }, rules) }
    if (isEnter(key)) return { type: "update", view: { ...view, filtering: false } }
    if (key.name === "backspace") return { type: "update", view: settleRulesView({ ...view, filter: view.filter.slice(0, -1) }, rules) }
    if (printable(key)) return { type: "update", view: settleRulesView({ ...view, filter: view.filter + key.sequence }, rules) }
    return { type: "none" }
  }
  if (key.name === "escape") {
    if (view.filter) return { type: "update", view: settleRulesView({ ...view, filter: "" }, rules) }
    return { type: "close" }
  }
  if (key.ctrl || key.meta) return { type: "none" }
  if (key.sequence === "/") return { type: "update", view: { ...view, filtering: true } }
  if (key.sequence === "r") return { type: "refresh" }
  if (key.sequence === "d") {
    if (!view.rule) return { type: "update", view: { ...view, notice: { tone: "info", text: "No rule selected" } } }
    const row = shownRules(view, rules).find((candidate) => rulesRowId(candidate) === view.rule)
    if (!row) return { type: "none" }
    if ("session" in row) return { type: "revoke", grant: row }
    return { type: "update", view: { ...view, notice: undefined, confirm: row.id } }
  }
  return { type: "none" }
}

/** The footer hint for the current screen, filter, or confirm. */
export function rulesViewHint(view: RulesViewState): string {
  if (view.busy) return `${view.busy.label}… · Esc cancels`
  if (view.confirm) return "Enter deletes · Esc cancels"
  if (view.filtering) return "Type to filter · Enter keeps the filter · Esc clears it"
  return [...rulesKeyRows.filter((row) => row.hint).map((row) => row.hint!), "Esc close"].join(" · ")
}
