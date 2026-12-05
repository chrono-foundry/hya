import type { Launch } from "./app/run"
import { parseArguments, usage } from "./cli"

export async function app(launch: Launch): Promise<void> {
  const options = parseArguments(launch.argv)
  if (!options) { process.stdout.write(usage); return }
  const { run } = await import("./app/run")
  await run(options, launch)
}
