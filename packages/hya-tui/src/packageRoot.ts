import { basename, resolve } from "node:path"

export const isBundled = basename(import.meta.dir) === "dist"
export const packageRoot = resolve(import.meta.dir, "..")
