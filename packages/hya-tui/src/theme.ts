import { RGBA, type ColorInput } from "@opentui/core"
import { batch, createSignal } from "solid-js"
import { createStore } from "solid-js/store"

export interface ThemeColors { bg: ColorInput; panel: ColorInput; fg: string; muted: string; focus: string; heading: string; link: string; activity: string; success: string; border: string; error: string; warning: string; selection: string }
export interface ThemeDefinition { name: string; label: string; kind: "dark" | "light"; description: string; colors: ThemeColors; toolColors: { done: string }; diffColors: { add: string; remove: string; hunk: string; context: string }; syntaxColors: { keyword: string; string: string; number: string; comment: string; function: string; type: string; operator: string; inlineCode: string }; attachColors: { paste: string; file: string; image: string } }
export interface TextStyle { fg?: string; bg?: string; bold?: boolean; italic?: boolean; underline?: boolean; dim?: boolean }
export type TerminalThemeMode = "dark" | "light"
export const terminalBackground = RGBA.defaultBackground(), autoThemeSetting = "auto"

const makeTheme = (name: string, label: string, kind: "dark" | "light", description: string, [fg, muted, focus, success, border, error, warning, selection, kw, str, comment, paste, file, image]: readonly string[]): ThemeDefinition => ({
  name, label, kind, description,
  colors: { bg: terminalBackground, panel: terminalBackground, fg, muted, focus, heading: fg, link: fg, activity: muted, success, border, error, warning, selection },
  toolColors: { done: success }, diffColors: { add: success, remove: error, hunk: fg, context: muted },
  syntaxColors: { keyword: kw, string: str, number: str, comment, function: fg, type: fg, operator: fg, inlineCode: str }, attachColors: { paste, file, image },
})
export const themes = {
  hya: makeTheme("hya", "hya", "dark", "Terminal background with light text and blue focus highlights", ["#e8edf3", "#9caab9", "#73c8e8", "#a5d6a7", "#405366", "#f07878", "#e5c07b", "#2f4d6b", "#c792ea", "#d6bb8d", "#7a8a9c", "#c3a6f0", "#7fd1c4", "#f0a6c8"]),
  light: makeTheme("light", "Light", "light", "Terminal background with dark text, for bright terminals", ["#1f2933", "#4f5f6f", "#0b6f94", "#276b2b", "#7f8e9d", "#c23b3b", "#8a5a00", "#b7d5ea", "#8839c9", "#805f20", "#5f6f80", "#6a4bb5", "#17706a", "#b0407a"]),
  contrast: makeTheme("contrast", "High contrast", "dark", "Terminal background with white text and high-contrast focus highlights", ["#ffffff", "#cccccc", "#00e5ff", "#5cff7a", "#8a8a8a", "#ff5c5c", "#ffd400", "#1f4f8a", "#ff79ff", "#ffe6a7", "#a8a8a8", "#d7b8ff", "#5cffe0", "#ff9ed8"]),
  ember: makeTheme("ember", "Ember", "dark", "Terminal background with warm text and blue focus highlights", ["#f1e6d8", "#b3a393", "#8fc9d9", "#a9c77a", "#5c4a3d", "#f07468", "#e6b450", "#2c4c55", "#c8a6dd", "#d7c28a", "#85766a", "#c8a6dd", "#8fc9b0", "#e8a0a0"]),
} satisfies Record<string, ThemeDefinition>

export type ThemeName = keyof typeof themes
export const defaultThemeName: ThemeName = "hya", findTheme = (n: string): ThemeDefinition | undefined => Object.hasOwn(themes, n) ? (themes as Record<string, ThemeDefinition>)[n] : undefined
const [name, setName] = createSignal<string>(defaultThemeName), [setting, setSetting] = createSignal<string>(autoThemeSetting), [terminalMode, setTerminalMode] = createSignal<TerminalThemeMode | null>(null)
const [palette, setPalette] = createStore<Pick<ThemeDefinition, "colors" | "toolColors" | "diffColors" | "syntaxColors" | "attachColors">>({ colors: { ...themes.hya.colors }, toolColors: { ...themes.hya.toolColors }, diffColors: { ...themes.hya.diffColors }, syntaxColors: { ...themes.hya.syntaxColors }, attachColors: { ...themes.hya.attachColors } })
export const colors: Readonly<ThemeColors> = palette.colors, toolColors = palette.toolColors, diffColors = palette.diffColors, syntaxColors = palette.syntaxColors, attachColors = palette.attachColors
export const themeName = () => name(), currentTheme = () => findTheme(name()) ?? themes.hya, themeSetting = () => setting(), terminalThemeMode = () => terminalMode()
export const autoThemeFor = (m: TerminalThemeMode | null): ThemeName => m === "light" ? "light" : defaultThemeName, resolveThemeSetting = (v: string) => v === autoThemeSetting ? autoThemeFor(terminalMode()) : v
export function setTheme(next: string): boolean { const t = findTheme(next); if (!t) return false; batch(() => { setPalette("colors", { ...t.colors }); setPalette("toolColors", { ...t.toolColors }); setPalette("diffColors", { ...t.diffColors }); setPalette("syntaxColors", { ...t.syntaxColors }); setPalette("attachColors", { ...t.attachColors }); setName(t.name) }); return true }
export const setThemeSetting = (v: string) => v !== autoThemeSetting && !findTheme(v) ? false : (setSetting(v), setTheme(resolveThemeSetting(v)))
export function setTerminalThemeMode(m: TerminalThemeMode | null) { if (m !== terminalMode()) { setTerminalMode(m); if (setting() === autoThemeSetting) setTheme(autoThemeFor(m)) } }
export const terminalModeFromEnv = (env: Record<string, string | undefined>): TerminalThemeMode | null => { const raw = env.COLORFGBG ?? "", bg = Number(raw.split(";").at(-1)); return raw.includes(";") && Number.isInteger(bg) ? (bg === 7 || (bg >= 9 && bg <= 15) ? "light" : bg >= 0 && bg <= 8 ? "dark" : null) : null }
const mapKeys = (keys: string[], style: TextStyle) => Object.fromEntries(keys.map((k) => [k, style]))
export const syntaxStylesFor = ({ colors: u, syntaxColors: s }: ThemeDefinition): Record<string, TextStyle> => ({
  ...mapKeys(["default", "markup.raw.block", "markup.list", "variable", "variable.member", "variable.parameter", "property"], { fg: u.fg }),
  ...mapKeys(["markup.strikethrough", "markup.link", "label", "punctuation.special", "markup.list.unchecked", "punctuation", "punctuation.bracket", "punctuation.delimiter"], { fg: u.muted }),
  ...mapKeys(["markup.heading", "markup.heading.1", "markup.heading.2", "markup.heading.3", "markup.heading.4", "markup.heading.5", "markup.heading.6"], { fg: u.heading, bold: true }),
  ...mapKeys(["keyword", "variable.builtin"], { fg: s.keyword }), ...mapKeys(["string", "string.special", "markup.raw"], { fg: s.string }),
  ...mapKeys(["number", "boolean", "constant", "constant.builtin"], { fg: s.number }), ...mapKeys(["function", "function.call", "function.method", "function.method.call", "function.builtin"], { fg: s.function }),
  ...mapKeys(["constructor", "type", "type.builtin", "module", "attribute"], { fg: s.type }), ...mapKeys(["operator", "keyword.operator", "string.escape"], { fg: s.operator }),
  conceal: { fg: u.border }, "markup.strong": { fg: u.fg, bold: true }, "markup.italic": { fg: u.fg, italic: true }, "markup.link.label": { fg: u.link, underline: true },
  "markup.link.url": { fg: u.muted, underline: true }, "markup.list.checked": { fg: u.success }, "markup.quote": { fg: u.muted, italic: true }, comment: { fg: s.comment, italic: true },
})
