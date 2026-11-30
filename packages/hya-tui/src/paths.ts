/** The TUI mirror of the four per-user directory roots in `hya-paths`. */
import { sep } from "node:path"

type Env = Record<string, string | undefined>

// Preserve the supplied root's path components, as PathBuf::join does.
function append(root: string, relative: string): string {
  const hasSeparator = root.endsWith(sep) || (sep === "\\" && root.endsWith("/"))
  return root + (hasSeparator ? "" : sep) + relative.replaceAll("/", sep)
}

function directory(hyaHome: string | undefined, xdgHome: string | undefined, home: string | undefined, bucket: string, fallback: string): string | undefined {
  if (hyaHome) return append(hyaHome, bucket)
  if (xdgHome) return append(xdgHome, "hya")
  if (home) return append(home, fallback + "/hya")
  return undefined
}

export function hyaConfigDir(env: Env = process.env): string | undefined {
  return directory(env.HYA_HOME, env.XDG_CONFIG_HOME, env.HOME, "config", ".config")
}

export function hyaDataDir(env: Env = process.env): string | undefined {
  return directory(env.HYA_HOME, env.XDG_DATA_HOME, env.HOME, "data", ".local/share")
}

export function hyaStateDir(env: Env = process.env): string | undefined {
  return directory(env.HYA_HOME, env.XDG_STATE_HOME, env.HOME, "state", ".local/state")
}

export function hyaCacheDir(env: Env = process.env): string | undefined {
  return directory(env.HYA_HOME, env.XDG_CACHE_HOME, env.HOME, "cache", ".cache")
}
