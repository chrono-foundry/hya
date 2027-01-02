import { afterEach, describe, expect, test } from "bun:test"
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve, sep } from "node:path"
import { notificationBody, notificationSequence, sanitizeNotificationText, shouldNotify, terminalTitle, titleActivity, titleFromState, titleSequence, TitleWriter } from "../src/app/controller"
import { parseArguments, usage } from "../src/cli"
import { builtinPreset, builtinPresetNames, initTuiConfig, loadPaneLayout, loadPreferences, loadTuiConfig, parseTuiConfig, preferencesPath, presetNames, resolveTuiConfig, savePreferences, structureEntries, tuiConfigPath, tuiConfigTemplate } from "../src/config/tuiConfig"
import { hyaActiveConfigPath, hyaCacheDir, hyaConfigDir, hyaDataDir, hyaProfileStateDir, hyaStateDir, hyaStateProfile, validateProfileName } from "../src/paths"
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
    expect(parseArguments([], "/repo")).toEqual({ directory: resolve("/repo"), continue: false })
    expect(parseArguments(["--dir", "sub", "-c", "--remote", "--web-tab", "--server-label", " lab ", "--web-url", "http://127.0.0.1:7680"], "/repo")).toEqual({
      directory: resolve("/repo", "sub"),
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
    const j = (...p: string[]) => p.join(sep)
    expect(hyaConfigDir({ HYA_HOME: "/custom" })).toBe(j("/custom", "config"))
    expect(hyaStateDir({ HYA_HOME: "/custom" })).toBe(j("/custom", "state"))
    expect(hyaDataDir({ HYA_HOME: "/custom" })).toBe(j("/custom", "data"))
    expect(hyaCacheDir({ HYA_HOME: "/custom" })).toBe(j("/custom", "cache"))
    expect(hyaConfigDir({ XDG_CONFIG_HOME: "/xc" })).toBe(j("/xc", "hya"))
    expect(hyaStateDir({ HOME: "/u" })).toBe(j("/u", ".local", "state", "hya"))
    // Windows roots (APPDATA/LOCALAPPDATA, else USERPROFILE\AppData\...) sit after HYA_HOME/XDG and before HOME, mirroring crates/hya-version.
    if (process.platform === "win32") {
      expect(hyaConfigDir({ APPDATA: "C:\\Roaming", HOME: "/u" })).toBe(j("C:\\Roaming", "hya", "config"))
      expect(hyaConfigDir({ XDG_CONFIG_HOME: "/xc", APPDATA: "C:\\Roaming" })).toBe(j("/xc", "hya"))
      expect(hyaConfigDir({ HYA_HOME: "/custom", APPDATA: "C:\\Roaming" })).toBe(j("/custom", "config"))
      expect(hyaStateDir({ USERPROFILE: "C:\\Users\\u" })).toBe(j("C:\\Users\\u", "AppData", "Local", "hya", "state"))
      expect(hyaCacheDir({ LOCALAPPDATA: "C:\\Local", USERPROFILE: "C:\\Users\\u" })).toBe(j("C:\\Local", "hya", "cache"))
      expect(hyaConfigDir({ USERPROFILE: "C:\\Users\\u" })).toBe(j("C:\\Users\\u", "AppData", "Roaming", "hya", "config"))
    }
    expect(preferencesPath({ HYA_TUI_STATE: "/tmp/custom.json" })).toBe("/tmp/custom.json")
    expect(tuiConfigPath({ HYA_TUI_TOML: "/tmp/custom.toml" })).toBe("/tmp/custom.toml")
  })

  test("a non-default HYA_PROFILE moves the default database and TUI state under profiles/<name>", () => {
    // Mock roots are unix-spelled; compare separator-insensitively.
    const eq = (actual: string, expected: string) =>
      expect(actual.replaceAll("\\", "/").replace(/^\//, "")).toBe(expected.replace(/^\//, ""))
    eq(hyaProfileStateDir({ HOME: "/u", HYA_PROFILE: "default" }), "/u/.local/state/hya")
    eq(defaultDatabase({ HOME: "/u" }), "/u/.local/state/hya/sessions.db")
    eq(defaultDatabase({ HYA_HOME: "/h", HYA_PROFILE: "auto" }), "/h/state/profiles/auto/sessions.db")
    eq(preferencesPath({ XDG_STATE_HOME: "/xs", HYA_PROFILE: "auto" }), "/xs/hya/profiles/auto/tui-state.json")
    expect(preferencesPath({ XDG_STATE_HOME: "/xs", HYA_PROFILE: "auto", HYA_TUI_STATE: "/t.json" })).toBe("/t.json")
    // The launcher hands over the state profile separately from HYA_PROFILE.
    eq(defaultDatabase({ HYA_HOME: "/h", HYA_STATE_PROFILE: "auto" }), "/h/state/profiles/auto/sessions.db")
    eq(defaultDatabase({ HYA_HOME: "/h", HYA_STATE_PROFILE: "default", HYA_PROFILE: "auto" }), "/h/state/sessions.db")
  })

  test("validateProfileName mirrors Rust profile_path rules and rejects traversal before read/write", () => {
    for (const valid of ["default", "auto", "work.v1", "team_a-2.0", "A9.b_c-1", "a."]) {
      expect(validateProfileName(valid)).toBe(valid)
      expect(hyaProfileStateDir({ HYA_HOME: "/h", HYA_PROFILE: valid })).toBe(valid === "default" ? ["/h", "state"].join(sep) : ["/h", "state", "profiles", valid].join(sep))
    }
    const invalid = ["", " ", "\t", " auto", "auto ", ".", "..", ".hidden", "a..b", "../other", "../../other", "a/b", "/abs", "a\\b", "..\\other", "auto:1", "café", "auto\0x"]
    for (const bad of invalid) {
      expect(() => validateProfileName(bad)).toThrow(/invalid profile name/)
    }
    const d = tempDir()
    for (const bad of [" ", "..", ".hidden", "a..b", "../other", "../../other", "a/b", "a\\b"]) {
      expect(() => hyaProfileStateDir({ HYA_HOME: d, HYA_STATE_PROFILE: bad })).toThrow(/invalid profile name/)
      expect(() => hyaProfileStateDir({ HYA_HOME: d, HYA_PROFILE: bad })).toThrow(/invalid profile name/)
      expect(() => defaultDatabase({ HYA_HOME: d, HYA_STATE_PROFILE: bad })).toThrow(/invalid profile name/)
      expect(() => preferencesPath({ HYA_HOME: d, HYA_STATE_PROFILE: bad })).toThrow(/invalid profile name/)
      expect(() => preferencesPath({ HYA_HOME: d, HYA_PROFILE: bad })).toThrow(/invalid profile name/)
    }
    // Invalid profile in config.toml (empty, whitespace, traversal, or non-string) is rejected before path resolution.
    mkdirSync(join(d, "config"), { recursive: true })
    for (const badToml of ['profile = ""', 'profile = "  "', 'profile = "../../other"', 'profile = "a/b"', 'profile = "a\\\\b"']) {
      writeFileSync(join(d, "config", "config.toml"), `schema_version = 3\n${badToml}\n`)
      expect(() => hyaProfileStateDir({ HYA_HOME: d })).toThrow(/invalid profile name/)
    }
    writeFileSync(join(d, "config", "config.toml"), "schema_version = 3\nprofile = 123\n")
    expect(() => hyaProfileStateDir({ HYA_HOME: d })).toThrow(/profile must be a string/)
  })

  test("standalone profile resolution reads config.toml profile when HYA_STATE_PROFILE and HYA_PROFILE are unset", () => {
    const d = tempDir()
    // HYA_HOME/config/config.toml sets profile = "auto" with no profile env vars.
    mkdirSync(join(d, "config"), { recursive: true })
    writeFileSync(join(d, "config", "config.toml"), 'schema_version = 3\nprofile = "auto"\n')
    expect(hyaActiveConfigPath({ HYA_HOME: d })).toBe(join(d, "config", "config.toml"))
    expect(hyaStateProfile({ HYA_HOME: d })).toBe("auto")
    expect(hyaProfileStateDir({ HYA_HOME: d })).toBe(join(d, "state", "profiles", "auto"))
    expect(defaultDatabase({ HYA_HOME: d })).toBe(join(d, "state", "profiles", "auto", "sessions.db"))
    expect(preferencesPath({ HYA_HOME: d })).toBe(join(d, "state", "profiles", "auto", "tui-state.json"))
    // Empty HYA_PROFILE falls through to config.toml just like Rust.
    expect(hyaStateProfile({ HYA_HOME: d, HYA_PROFILE: "" })).toBe("auto")
    // Explicit env overrides config.toml: HYA_STATE_PROFILE > HYA_PROFILE > config.toml.
    expect(hyaStateProfile({ HYA_HOME: d, HYA_PROFILE: "work.v1" })).toBe("work.v1")
    expect(hyaStateProfile({ HYA_HOME: d, HYA_STATE_PROFILE: "default", HYA_PROFILE: "work.v1" })).toBe("default")

    // XDG_CONFIG_HOME + XDG_STATE_HOME resolution.
    const xdgCfg = join(d, "xdg-cfg"), xdgState = join(d, "xdg-state")
    mkdirSync(join(xdgCfg, "hya"), { recursive: true })
    writeFileSync(join(xdgCfg, "hya", "config.toml"), 'schema_version = 3\nprofile = "auto"\n')
    expect(hyaProfileStateDir({ XDG_CONFIG_HOME: xdgCfg, XDG_STATE_HOME: xdgState })).toBe(join(xdgState, "hya", "profiles", "auto"))
    expect(defaultDatabase({ XDG_CONFIG_HOME: xdgCfg, XDG_STATE_HOME: xdgState })).toBe(join(xdgState, "hya", "profiles", "auto", "sessions.db"))

    // HOME fallback resolution.
    const fakeHome = join(d, "home")
    mkdirSync(join(fakeHome, ".config", "hya"), { recursive: true })
    writeFileSync(join(fakeHome, ".config", "hya", "config.toml"), 'schema_version = 3\nprofile = "team.v2"\n')
    expect(hyaProfileStateDir({ HOME: fakeHome })).toBe(join(fakeHome, ".local", "state", "hya", "profiles", "team.v2"))

    // HYA_CONFIG overrides HYA_HOME/XDG_CONFIG_HOME.
    const customCfg = join(d, "custom.toml")
    writeFileSync(customCfg, 'schema_version = 3\nprofile = "custom-1"\n')
    expect(hyaActiveConfigPath({ HYA_HOME: d, HYA_CONFIG: customCfg })).toBe(customCfg)
    expect(hyaProfileStateDir({ HYA_HOME: d, HYA_CONFIG: customCfg })).toBe(join(d, "state", "profiles", "custom-1"))

    // Nested [bundles.builtin].profile does not act as top-level profile.
    writeFileSync(join(d, "config", "config.toml"), 'schema_version = 3\n\n[bundles.builtin]\nprofile = "full"\n')
    expect(hyaStateProfile({ HYA_HOME: d })).toBe("default")
    expect(hyaProfileStateDir({ HYA_HOME: d })).toBe(join(d, "state"))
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
