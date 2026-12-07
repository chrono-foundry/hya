import { sep } from "node:path"

type Env = Record<string, string | undefined>
const append = (root: string, rel: string) => root + (root.endsWith(sep) || (sep === "\\" && root.endsWith("/")) ? "" : sep) + rel.replaceAll("/", sep)
const dir = (h: string | undefined, x: string | undefined, home: string | undefined, b: string, fb: string) =>
  h ? append(h, b) : x ? append(x, "hya") : home ? append(home, `${fb}/hya`) : undefined

export const hyaConfigDir = (e: Env = process.env) => dir(e.HYA_HOME, e.XDG_CONFIG_HOME, e.HOME, "config", ".config")
export const hyaDataDir = (e: Env = process.env) => dir(e.HYA_HOME, e.XDG_DATA_HOME, e.HOME, "data", ".local/share")
export const hyaStateDir = (e: Env = process.env) => dir(e.HYA_HOME, e.XDG_STATE_HOME, e.HOME, "state", ".local/state")
export const hyaCacheDir = (e: Env = process.env) => dir(e.HYA_HOME, e.XDG_CACHE_HOME, e.HOME, "cache", ".cache")
// Mirrors `profile_state_dir` in crates/hya-backend/src/lib.rs: `default` keeps its state in the state dir itself.
export const hyaProfileStateDir = (e: Env = process.env) => { const base = hyaStateDir(e) ?? ".local/state/hya", p = e.HYA_STATE_PROFILE ?? e.HYA_PROFILE; return p && p !== "default" ? append(base, `profiles/${p}`) : base }
