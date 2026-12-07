import { resolve } from "node:path"

// Source mode only: build.ts (patchRoot) replaces this module in dist bundles.
export const isBundled = false
export const packageRoot = resolve(import.meta.dir, "..")
