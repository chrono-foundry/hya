import { afterEach, describe, expect, test } from "bun:test"
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { notificationBody, notificationSequence, sanitizeNotificationText, shouldNotify, terminalTitle, titleActivity, titleFromState, titleSequence, TitleWriter } from "../src/app/controller"
import { parseArguments, usage } from "../src/cli"
import { builtinPreset, builtinPresetNames, initTuiConfig, loadPaneLayout, loadPreferences, loadTuiConfig, parseTuiConfig, preferencesPath, presetNames, resolveTuiConfig, savePreferences, structureEntries, tuiConfigPath, tuiConfigTemplate } from "../src/config/tuiConfig"
import { hyaCacheDir, hyaConfigDir, hyaDataDir, hyaProfileStateDir, hyaStateDir } from "../src/paths"
import { defaultDatabase } from "../src/cli"
import { defaultPaneLayout, splitPane } from "../src/state/panes"
import { createAppStore } from "../src/state/store"
import { autoThemeFor, colors, defaultThemeName, setTerminalThemeMode, setTheme, setThemeSetting, syntaxStylesFor, terminalBackground, terminalModeFromEnv, themeName, themes } from "../src/theme"

const dirs: string[] = []
afterEach(() => {
  for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true })
  setTheme(defaultThemeName)
  setTerminalThemeMode("dark")
})
const tempDir = () => { const d = mkdtempSync(join(tmpdir(), "hya-tui-cfg-")); dirs.push(d); return d }

describe("CLI argument parsing", () => {
  test("parses default options, help, and standard flags", () => {
    expect(parseArguments(["--help"])).toBeNull()
    expect(parseArguments(["-h"])).toBeNull()
    expect(usage).toContain("--server")
    expect(usage).toContain("--grpc")
    expect(parseArguments([], "/repo")).toEqual({ directory: "/repo", continue: false })
    expect(parseArguments(["--dir", "sub", "-c", "--remote", "--web-tab", "--server-label", " lab ", "--web-url", "http://127.0.0.1:7680"], "/repo")).toEqual({
      directory: "/repo/sub",
      continue: true,
      remote: true,
      webTab: true,
      serverLabel: "lab",
      web: { url: "http://127.0.0.1:7680/" },
    })
  })

  test("parses --resume with and without id, --grpc, and --server", () => {
    expect(parseArguments(["--resume"], "/r")?.resume).toEqual({})
    expect(parseArguments(["--resume", "s1"], "/r")?.resume).toEqual({ id: "s1" })
    expect(parseArguments(["--resume", "--remote"], "/r")?.resume).toEqual({})
    expect(parseArguments(["--grpc", "grpc://127.0.0.1:50051"], "/r")?.grpc).toBe("127.0.0.1:50051")
    expect(parseArguments(["--server", "http://localhost:4096"], "/r")?.server).toBe("http://localhost:4096/")
  })

  test("rejects conflicting or malformed CLI flags", () => {
    for (const argv of [
      ["--continue", "--session", "s1"],
      ["--resume", "--continue"],
      ["--resume", "-s", "s1"],
      ["--grpc", "127.0.0.1:50051", "--server", "http://127.0.0.1:4096"],
      ["--grpc", "127.0.0.1:50051", "--db", "a.db"],
      ["--grpc", "127.0.0.1:50051/bad"],
      ["--server", "ftp://bad"],
      ["--web-url", "http://127.0.0.1:1", "--web-error", "boom"],
      ["--unknown"],
      ["--server"],
    ]) {
      expect(() => parseArguments(argv, "/r")).toThrow()
    }
  })
})

describe("XDG paths and persisted preferences", () => {
  test("hya*Dir resolves HYA_HOME, XDG_*_HOME, and HOME fallbacks", () => {
    expect(hyaConfigDir({ HYA_HOME: "/custom" })).toBe("/custom/config")
    expect(hyaStateDir({ HYA_HOME: "/custom" })).toBe("/custom/state")
    expect(hyaDataDir({ HYA_HOME: "/custom" })).toBe("/custom/data")
    expect(hyaCacheDir({ HYA_HOME: "/custom" })).toBe("/custom/cache")
    expect(hyaConfigDir({ XDG_CONFIG_HOME: "/xc" })).toBe("/xc/hya")
    expect(hyaStateDir({ HOME: "/u" })).toBe("/u/.local/state/hya")
    expect(preferencesPath({ HYA_TUI_STATE: "/tmp/custom.json" })).toBe("/tmp/custom.json")
    expect(tuiConfigPath({ HYA_TUI_TOML: "/tmp/custom.toml" })).toBe("/tmp/custom.toml")
  })

  test("a non-default HYA_PROFILE moves the default database and TUI state under profiles/<name>", () => {
    expect(hyaProfileStateDir({ HOME: "/u", HYA_PROFILE: "default" })).toBe("/u/.local/state/hya")
    expect(defaultDatabase({ HOME: "/u" })).toBe("/u/.local/state/hya/sessions.db")
    expect(defaultDatabase({ HYA_HOME: "/h", HYA_PROFILE: "auto" })).toBe("/h/state/profiles/auto/sessions.db")
    expect(preferencesPath({ XDG_STATE_HOME: "/xs", HYA_PROFILE: "auto" })).toBe("/xs/hya/profiles/auto/tui-state.json")
    expect(preferencesPath({ XDG_STATE_HOME: "/xs", HYA_PROFILE: "auto", HYA_TUI_STATE: "/t.json" })).toBe("/t.json")
    // The launcher hands over the state profile separately from HYA_PROFILE.
    expect(defaultDatabase({ HYA_HOME: "/h", HYA_STATE_PROFILE: "auto" })).toBe("/h/state/profiles/auto/sessions.db")
    expect(defaultDatabase({ HYA_HOME: "/h", HYA_STATE_PROFILE: "default", HYA_PROFILE: "auto" })).toBe("/h/state/sessions.db")
  })

  test("loadPreferences and savePreferences round-trip fields and validate paneLayout", () => {
    const file = join(tempDir(), "tui-state.json")
    expect(loadPreferences(file).preferences).toEqual({})
    const layout = splitPane(defaultPaneLayout(), "horizontal", "todos")
    savePreferences(file, {
      theme: "ember",
      vim: true,
      paneLayout: layout,
      keybindings: { "Ctrl+K": { command: "/help", scope: "workspace" } },
      extensionEnabled: { "hya/x": false },
      extensionTrusted: { "hya/x": true },
      extensionSandbox: "required",
    })
    const loaded = loadPreferences(file)
    expect(loaded.preferences.theme).toBe("ember")
    expect(loaded.preferences.vim).toBe(true)
    expect(loaded.preferences.extensionSandbox).toBe("required")
    expect(loadPaneLayout(file).active).toBeDefined()
    writeFileSync(file, "{bad json")
    expect(loadPreferences(file).warning).toBeDefined()
  })
})

describe("tui.toml v2 config and presets", () => {
  test("builtin presets cover all preset names and produce valid TuiStructure", () => {
    expect(builtinPresetNames).toEqual(["minimal", "statusline", "dock", "workspace"])
    for (const name of builtinPresetNames) {
      const p = builtinPreset(name)
      expect(p.composer.style).toBeTruthy()
      expect(structureEntries(p).length).toBeGreaterThan(5)
    }
    expect(presetNames()).toContain("workspace")
  })

  test("parseTuiConfig resolves presets, component toggles, segments, and warns on unknown keys", () => {
    const parsed = parseTuiConfig(`
preset = "workspace"
theme = "ember"
vim = true
[composer]
style = "band"
[statusline]
enabled = true
segments = ["model", "mode", "bogus"]
[sidebar]
enabled = false
[unknown_section]
x = 1
`, "tui.toml")
    const res = resolveTuiConfig(parsed.raw)
    expect(res.preset).toBe("workspace")
    expect(res.structure.composer.style).toBe("band")
    expect(res.structure.sidebar.enabled).toBe(false)
    expect(res.preferences.theme).toBe("ember")
    expect(res.preferences.vim).toBe(true)
    expect(res.warnings.length).toBeGreaterThan(0)
  })

  test("initTuiConfig writes template and refuses to overwrite existing file", () => {
    const p = join(tempDir(), "tui.toml")
    expect(tuiConfigTemplate()).toContain("preset =")
    initTuiConfig(p)
    expect(existsSync(p)).toBe(true)
    expect(readFileSync(p, "utf8")).toContain("preset =")
    expect(() => initTuiConfig(p)).toThrow()
    const loaded = loadTuiConfig(p)
    expect(loaded.exists).toBe(true)
    expect(loaded.warnings).toEqual([])
  })
})

describe("Themes, notifications, and terminal title", () => {
  test("themes switch reactively, support auto mode via COLORFGBG, and produce syntax styles", () => {
    expect(Object.keys(themes).length).toBeGreaterThanOrEqual(4)
    expect(terminalModeFromEnv({ COLORFGBG: "0;15" })).toBe("light")
    expect(terminalModeFromEnv({ COLORFGBG: "15;0" })).toBe("dark")
    expect(autoThemeFor("light")).toBe("light")
    expect(autoThemeFor("dark")).toBe("hya")
    setTerminalThemeMode("light")
    setThemeSetting("auto")
    expect(themeName()).toBe("light")
    setTheme("ember")
    expect(themeName()).toBe("ember")
    expect(colors.focus).toBe(themes.ember.colors.focus)
    expect(terminalBackground).toBeDefined()
    expect(syntaxStylesFor(themes.hya)).toBeDefined()
  })

  test("notifications sanitize control sequences, gate on focus, and format OSC 9/777", () => {
    expect(sanitizeNotificationText("hi\x07there")).toBe("hi there")
    expect(notificationBody("permission", "bash rm -rf")).toContain("bash")
    expect(shouldNotify({ notifications: true, focused: false })).toBe(true)
    expect(shouldNotify({ notifications: true, focused: true })).toBe(false)
    expect(notificationSequence("done", "hya")).toContain("\x1b]9;done\x07")
    expect(notificationSequence("done", "hya")).toContain("\x1b]777;notify;hya;done\x07")
  })

  test("terminal title derives activity state and deduplicates writes", () => {
    const store = createAppStore()
    expect(titleActivity({ waiting: false, working: false })).toBe("idle")
    expect(titleActivity({ waiting: false, working: true })).toBe("working")
    expect(titleActivity({ waiting: true, working: true })).toBe("waiting")
    expect(terminalTitle({ activity: "working", project: "hya", session: "Fix bug" })).toContain("Fix bug")
    expect(titleFromState(store.state, "/work")).toContain("work")
    expect(titleSequence("hya")).toBe("\x1b]0;hya\x07")
    const writes: string[] = []
    const w = new TitleWriter((s) => writes.push(s))
    w.start(); w.update("A"); w.update("A"); w.update("B"); w.stop()
    expect(writes.some((s) => s.includes("A"))).toBe(true)
    expect(writes.some((s) => s.includes("B"))).toBe(true)
  })
})
