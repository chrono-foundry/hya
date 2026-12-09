import { writeFile } from "node:fs/promises"
import { join } from "node:path"
import { answerPrompt, expect, hyaTui, pollIntervals, test, textStep, toolStep, toolsStep, wideViewport } from "./hya"

test.use({ preset: "workspace" })

const echoGroup = toolsStep(Array.from({ length: 6 }, (_, i) => ({ name: "bash", arguments: { command: `echo grouped ${i + 1}` } })))

test.describe("hya TUI golden path and grouped approvals", () => {
  test.use({
    model: {
      steps: [
        toolStep("read", { path: "note.txt" }),
        toolStep("bash", { command: "echo golden-ok" }),
        textStep("## Summary\n\nRead **note.txt** and ran `echo golden-ok`.\n", { chunkSize: 12 }),
        echoGroup,
        textStep("group approved"),
        echoGroup,
        textStep("group denied"),
      ],
    },
  })

  test("streams Markdown, renders tool cards, and handles single and grouped approvals with /rules revocation", async ({ tui, backend, fakeModel }) => {
    test.setTimeout(60_000)
    await writeFile(join(backend.dir, "note.txt"), "golden-content\n")
    const term = await tui(hyaTui(backend), { viewport: wideViewport })
    await term.waitForText("Message, !shell, or @file · / commands")

    await term.type("inspect note.txt and echo")
    await term.press("Enter")
    await term.waitForText("Permission", 20_000)
    await term.waitForText("echo golden-ok")
    await answerPrompt(term, "1")
    await term.waitForText("Summary", 20_000)
    await term.waitForText("echo golden-ok")
    await term.waitForIdle()

    await term.type("approve a batch of echoes")
    await term.press("Enter")
    await term.waitForText("bash · 6 calls", 20_000)
    await term.waitForText("[process_exec]")
    await term.waitForText("echo grouped *")
    await term.waitForText("▸ 1  Allow for this step")
    await term.press("Space")
    await term.waitForText("Members 1–5 of 6")
    await term.press("x")
    await term.waitForText("Member 6 of 6")
    await answerPrompt(term, "3")
    await term.waitForText("group approved", 20_000)
    await term.waitForIdle()

    await term.type("/rules")
    await term.press("Enter")
    await term.waitForText("session · unlimited · Bash(echo grouped *)")
    await term.press("d")
    await term.waitForText("Revoked grant")
    await term.press("Escape")
    await expect.poll(() => term.text(), { intervals: pollIntervals }).not.toContain("Saved Rules")

    await term.type("try that batch again")
    await term.press("Enter")
    await term.waitForText("bash · 6 calls", 20_000)
    await answerPrompt(term, "5")
    await term.waitForText("group denied", 20_000)
    await term.waitForIdle()
    expect(fakeModel!.requests()).toHaveLength(7)
  })
})

test.describe("hya TUI in --bare mode (zero built-in bundles)", () => {
  test.use({ bare: true, preset: "workspace" })

  test("boots cleanly with zero TUI extensions, collapses bundled sidebars, and completes a prompt", async ({ tui, backend }) => {
    await writeFile(join(backend.dir, "workspace-file.txt"), "bare lookup probe\n")
    const api = await fetch(`${backend.url}/v2/bundles/hya%2Fworkspace-files/api/fs/find?directory=${encodeURIComponent(backend.dir)}&pattern=*`)
    expect(api.status).toBe(404)
    expect((await api.json()).error.code).toBe("bundle_api_not_found")
    const term = await tui(hyaTui(backend), { viewport: wideViewport })
    await term.waitForText("Message, !shell, or @file · / commands")
    await term.waitForText("No messages yet. Type a prompt below.")
    await expect.poll(async () => {
      const text = await term.text()
      return ["Loading…", "Sessions", "Todos", "Projects"].filter((gone) => text.includes(gone))
    }, { timeout: 5_000, intervals: pollIntervals }).toEqual([])
    await term.type("hello in bare mode @workspace")
    await term.waitForText("hello in bare mode @workspace")
    await term.press("Enter")
    await term.waitForText("● hya-bare · hya/offline", 20_000)
    await term.waitForText("No live provider is available")
    expect(await term.find("workspace-file.txt")).toBeNull()
    expect(await term.find("File lookup failed")).toBeNull()
    await term.type("/exit")
    await term.waitForText("▸ /exit")
    await term.press("Enter")
    expect(await term.waitForExit(15_000)).toBe(0)
  })
})
