/**
 * Bundle an extension entry with the SDK runner into one IIFE script for
 * either the QuickJS VM (`src/host.ts`) or a trusted JIT thread
 * (`src/jitThread.ts`). Kept free of QuickJS imports so the shared host's
 * main thread (`src/main.ts`) never loads QuickJS when every extension runs
 * on the JIT tier.
 */
import { dirname, resolve } from "node:path"

const sdkSource = resolve(import.meta.dir)
const entryModule = "hya:extension-entry"

export class ExtensionBuildError extends Error {
  override name = "ExtensionBuildError"
}

/**
 * Bundle `entry` and the SDK runner into one script that installs
 * `globalThis.__hyaHandle(frameJson) → Promise<responseJson>`.
 */
export async function bundleExtension(entry: string): Promise<string> {
  const absolute = resolve(entry)
  const result = await Bun.build({
    entrypoints: [entryModule],
    target: "browser",
    format: "iife",
    plugins: [{
      name: "hya-tui-extension",
      setup(build) {
        build.onResolve({ filter: /^hya:extension-entry$/ }, () => ({ path: "entry", namespace: "hya" }))
        build.onLoad({ filter: /.*/, namespace: "hya" }, () => ({
          loader: "ts",
          contents: [
            `import extension from ${JSON.stringify(absolute)}`,
            `import { TuiExtensionRunner } from ${JSON.stringify(resolve(sdkSource, "runtime.ts"))}`,
            "const host = (method, params) => globalThis.__hyaHost(method, JSON.stringify(params)).then(JSON.parse)",
            "const runner = new TuiExtensionRunner(extension, host)",
            "globalThis.__hyaHandle = async (json) => JSON.stringify(await runner.handle(JSON.parse(json)))",
          ].join("\n"),
        }))
        build.onResolve({ filter: /^@hya\/tui-sdk$/ }, () => ({ path: resolve(sdkSource, "index.ts") }))
        // Anything else that is not a relative or absolute path: a package or a runtime module, unavailable in the VM.
        build.onResolve({ filter: /^[^./]/ }, (args) => {
          if (args.namespace === "hya" || args.path.startsWith("@hya/tui-sdk")) return undefined
          throw new ExtensionBuildError(`cannot import ${JSON.stringify(args.path)}: extensions run in an isolated VM; only relative imports and @hya/tui-sdk are available`)
        })
      },
    }],
    root: dirname(absolute),
  }).catch((error: unknown) => {
    throw new ExtensionBuildError(error instanceof AggregateError ? error.errors.map(String).join("; ") : String(error))
  })
  if (!result.success || !result.outputs[0]) throw new ExtensionBuildError(result.logs.map(String).join("; ") || "bundle failed")
  return await result.outputs[0].text()
}
