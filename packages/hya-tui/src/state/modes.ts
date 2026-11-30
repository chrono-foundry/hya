import type { KeyLike } from "../keys/bindings"
import type { PickerRow } from "./picker"

/** One row of `ListPermissionModesResponse.modes`. */
export interface PermissionModeInfo {
  id: string
  title?: string
  description?: string
  /** `builtin` or the declaring bundle id. */
  source?: string
}

export const defaultMode = "default"
const bypassMode = "bypass"

export const builtinModes: readonly PermissionModeInfo[] = [
  { id: defaultMode, title: "Default", description: "Allow workspace reads and ask for other actions.", source: "builtin" },
  { id: "accept_edits", title: "Accept edits", description: "Allow workspace reads, edits, and writes.", source: "builtin" },
  { id: "plan", title: "Plan", description: "Allow read-only analysis and require approval for mutations.", source: "builtin" },
  { id: "dont_ask", title: "Don't ask", description: "Reject actions that require prompting.", source: "builtin" },
  { id: bypassMode, title: "Bypass", description: "Skip permission prompts. Policy controls explicit denials.", source: "builtin" },
]

export const bypassConfirmText = "Enable bypass? Tools can run without permission prompts · Enter confirms · Esc cancels"

export function canonicalMode(mode: string): string {
  if (!mode || mode === "manual") return defaultMode
  return mode === "yolo" ? bypassMode : mode
}

export function effectiveMode(state: { selected?: { permissionMode?: string } | undefined; pendingMode?: string | undefined }): string {
  return (state.selected ? state.selected.permissionMode : state.pendingMode) || defaultMode
}

function listed(listing: readonly PermissionModeInfo[]): readonly PermissionModeInfo[] {
  if (!listing.length) return builtinModes
  const ids = new Set(builtinModes.map((mode) => mode.id))
  return [
    ...builtinModes.flatMap((mode) => listing.find((row) => row.id === mode.id)
      ?? listing.find((row) => canonicalMode(row.id) === mode.id) ?? []),
    ...listing.filter((row) => row.id && !ids.has(canonicalMode(row.id))),
  ]
}

export function modeCycle(listing: readonly PermissionModeInfo[]): string[] {
  return [...new Set(listed(listing).map((mode) => mode.id))]
}

/** The mode after `current` (wrapping); an unknown current mode restarts at the first. */
export function nextMode(current: string, cycle: readonly string[]): string {
  const at = cycle.findIndex((mode) => canonicalMode(mode) === canonicalMode(current))
  return cycle[at < 0 ? 0 : (at + 1) % cycle.length] ?? defaultMode
}

/** A pending bypass confirmation: the mode asked for and the mode in effect. */
export interface ModeConfirm {
  target: string
  from: string
}

export type ModeRequest =
  | { type: "same" }
  | { type: "confirm"; confirm: ModeConfirm }
  | { type: "apply"; mode: string }

/** What switching from `current` to `target` needs: bypass asks until it was confirmed once in this process. */
export function requestMode(target: string, current: string, bypassConfirmed: boolean): ModeRequest {
  if (canonicalMode(target) === canonicalMode(current)) return { type: "same" }
  if (canonicalMode(target) === bypassMode && !bypassConfirmed) return { type: "confirm", confirm: { target, from: current || defaultMode } }
  return { type: "apply", mode: target }
}

export type ConfirmOutcome =
  | { type: "confirm" }
  | { type: "cancel" }
  | { type: "advance"; mode: string }
  | { type: "pass" }

export function isShiftTab(key: KeyLike): boolean {
  return (key.name === "tab" && key.shift && !key.ctrl && !key.meta) || key.sequence === "\x1b[Z"
}

/**
 * A key while the bypass confirmation shows: Enter confirms, Esc cancels,
 * Shift+Tab skips past the target to the next mode of the cycle (cancel when
 * that is the mode in effect), any other key cancels and reaches the input.
 */
export function confirmKey(key: KeyLike, confirm: ModeConfirm, cycle: readonly string[]): ConfirmOutcome {
  if (!key.ctrl && !key.meta && !key.shift && (key.name === "return" || key.name === "kpenter")) return { type: "confirm" }
  if (key.name === "escape") return { type: "cancel" }
  if (isShiftTab(key)) {
    const next = nextMode(confirm.target, cycle)
    return canonicalMode(next) === canonicalMode(confirm.from) ? { type: "cancel" } : { type: "advance", mode: next }
  }
  return { type: "pass" }
}

export type ModeTone = "normal" | "error" | "accent"

/** Status bar text and tone: default plain, bypass `⚠ bypass` in the error color, a bundle mode its title in the accent color. */
export function modeDisplay(mode: string, listing: readonly PermissionModeInfo[]): { text: string; tone: ModeTone } {
  const id = canonicalMode(mode)
  if (id === defaultMode) return { text: defaultMode, tone: "normal" }
  if (id === bypassMode) return { text: `⚠ ${bypassMode}`, tone: "error" }
  return { text: listing.find((row) => row.id === id)?.title || builtinModes.find((row) => row.id === id)?.title || id, tone: "accent" }
}

/** The muted transcript line a switch adds. */
export function modeNotice(mode: string, listing: readonly PermissionModeInfo[]): string {
  const id = canonicalMode(mode)
  if (id === defaultMode || id === bypassMode) return `Permission mode → ${id}`
  const title = listing.find((row) => row.id === id)?.title
  return `Permission mode → ${title && title !== id ? `${title} (${id})` : id}`
}

/** `/permissions` picker rows: title, source, description; the mode in effect is `current`. */
export function modeRows(listing: readonly PermissionModeInfo[], current: string): PickerRow[] {
  const effective = canonicalMode(current)
  return listed(listing).map((mode) => ({
    id: mode.id,
    label: mode.title || mode.id,
    tag: mode.source || "",
    detail: mode.description ?? "",
    current: canonicalMode(mode.id) === effective,
  }))
}
