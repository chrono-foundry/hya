import { mkdir, rm } from "node:fs/promises"
import { join } from "node:path"

const root = import.meta.dir
const outdir = join(root, "dist/web")

await rm(outdir, { recursive: true, force: true })
await mkdir(outdir, { recursive: true })

const res = await Bun.build({
  entrypoints: [join(root, "web/index.html")],
  outdir,
  minify: true,
  target: "browser",
})

if (!res.success) {
  throw new AggregateError(res.logs, "hya-tui-web client build failed")
}
