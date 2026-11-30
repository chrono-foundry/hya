import { expect, test } from "bun:test"
import { tuiConfigPath } from "../src/config/tuiConfig"
import { extensionCacheRoot } from "../src/extensions/install"
import { defaultDatabase } from "../src/launch"
import { hyaCacheDir, hyaConfigDir, hyaDataDir, hyaStateDir } from "../src/paths"
import { preferencesPath } from "../src/prefs"

const xdg = {
  XDG_CONFIG_HOME: "/cfg",
  XDG_DATA_HOME: "/data",
  XDG_STATE_HOME: "/state",
  XDG_CACHE_HOME: "/cache",
}

test("all Hya roots resolve HYA_HOME, then their XDG override, then HOME", () => {
  const cases = [
    [{ HYA_HOME: "/isolated", ...xdg, HOME: "/home/u" }, ["/isolated/config", "/isolated/data", "/isolated/state", "/isolated/cache"]],
    [{ HYA_HOME: "", ...xdg }, ["/cfg/hya", "/data/hya", "/state/hya", "/cache/hya"]],
    [{ XDG_CONFIG_HOME: "", XDG_DATA_HOME: "", XDG_STATE_HOME: "", XDG_CACHE_HOME: "", HOME: "/home/u" }, [
      "/home/u/.config/hya", "/home/u/.local/share/hya", "/home/u/.local/state/hya", "/home/u/.cache/hya",
    ]],
    [{ HYA_HOME: "link/../isolated" }, ["link/../isolated/config", "link/../isolated/data", "link/../isolated/state", "link/../isolated/cache"]],
    [{ HYA_HOME: "", HOME: "" }, [undefined, undefined, undefined, undefined]],
  ] as const
  for (const [env, expected] of cases) {
    expect([hyaConfigDir(env), hyaDataDir(env), hyaStateDir(env), hyaCacheDir(env)]).toEqual([...expected])
  }
})

test("TUI defaults share HYA_HOME, with explicit TUI overrides taking precedence", () => {
  const env = { HYA_HOME: "/isolated", ...xdg }
  expect(preferencesPath(env)).toBe("/isolated/state/tui-state.json")
  expect(tuiConfigPath(env)).toBe("/isolated/config/tui.toml")
  expect(defaultDatabase(env)).toBe("/isolated/state/sessions.db")
  expect(extensionCacheRoot(env)).toBe("/isolated/cache/tui-extensions")

  const explicitPrefs = { ...env, HYA_TUI_CONFIG: "/other/prefs.json" }
  expect(preferencesPath(explicitPrefs)).toBe("/other/prefs.json")
  expect(tuiConfigPath(explicitPrefs)).toBe("/other/tui.toml")
  expect(tuiConfigPath({ ...explicitPrefs, HYA_TUI_TOML: "/custom/layout.toml" })).toBe("/custom/layout.toml")
})
