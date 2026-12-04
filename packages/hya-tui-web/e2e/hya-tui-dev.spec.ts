// `bun run dev --terminal` (docs/contributing/tui-dev.md): the TUI from source
// against the mock dev server in a real PTY. Saving a bundle's TUI file
// reloads that extension in place; saving TUI source restarts the TUI into the
// session it had open.

import { mkdir, mkdtemp, rm, utimes, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { fileURLToPath } from "node:url"
import { expect, test } from "./harness"

const tuiPackage = fileURLToPath(new URL("../../hya-tui", import.meta.url))
const basicTuiComponents = join(tuiPackage, "test/fixtures/registry-bundles/basic-tui-components")

async function writeProbe(dir: string, label: string): Promise<void> {
  await mkdir(join(dir, "tui"), { recursive: true })
  await writeFile(join(dir, "bundle.yaml"), `identity:
  id: e2e/dev-probe
assets:
  - { id: tui-main, path: tui/main.ts }
tui:
  api_version: 2
  entry: tui/main.ts
  sdk: "2.1.0"
  permissions: [tui.status_item]
`)
  await writeFile(join(dir, "tui/main.ts"), `import { defineTuiExtension } from "@hya/tui-sdk"
export default defineTuiExtension({
  activate(api) {
    api.registerStatusItem({ id: "probe", label: "Probe", priority: 1, render: () => ${JSON.stringify(label)} })
  },
})
`)
}

test("bun run dev --terminal reloads a saved bundle in place and restarts on TUI source changes", async ({ tui }) => {
  test.setTimeout(90_000)
  const root = await mkdtemp(join(tmpdir(), "hya-tui-dev-e2e-"))
  try {
    const probe = join(root, "probe")
    const work = join(root, "work")
    await mkdir(work)
    await writeProbe(probe, "probe one")
    // The Context pane, where status items render, is part of the workspace preset.
    await writeFile(join(root, "tui.toml"), 'preset = "workspace"\n')

    const term = await tui(
      ["bun", join(tuiPackage, "dev/main.ts"), "--terminal", "--port", "0", "--bundle", basicTuiComponents, "--bundle", probe, "--dir", work],
      { env: { HYA_TUI_TOML: join(root, "tui.toml") }, viewport: { width: 1400, height: 700 } },
    )
    // The first message opens the session, and with it the Context pane.
    await term.waitForText("Type a prompt", 30_000)
    await term.type("hello dev")
    await term.press("Enter")
    await term.waitForText("(mock reply) hello dev")
    await term.waitForText("probe one")

    await writeProbe(probe, "probe two")
    await term.waitForText("probe two")
    expect(await term.text()).not.toContain("probe one")

    // An unsent draft is lost only by a restart; the reopened session still shows the reply.
    await term.type("unsent draft")
    await term.waitForText("unsent draft")
    const now = new Date()
    await utimes(join(tuiPackage, "src/version.ts"), now, now)
    await expect.poll(async () => {
      const text = await term.text()
      return !text.includes("unsent draft") && text.includes("(mock reply) hello dev") && text.includes("probe two")
    }, { timeout: 30_000, message: "the TUI never came back into its session after the source change" }).toBe(true)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})
