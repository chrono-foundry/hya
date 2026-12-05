/**
 * Every built-in scenario renders in the real App, and its actions and
 * timeline steps run without errors, so the scenarios cannot rot.
 */
import { afterEach, describe, expect, test } from "bun:test"
import { builtinScenarios, loadScenarios, scenarioFiles } from "../dev/scenarioRunner"
import { renderApp, type RenderedApp } from "./support/appHarness"

// Recordings (dev/scenarios/recorded, git-ignored) are local to whoever made them.
const entries = (await loadScenarios(scenarioFiles(builtinScenarios, []))).filter((e) => !e.file.includes("/recorded/"))

/** What each scenario shows once open; bundle scenarios also run a bundle command. */
const checks: Record<string, { shows: string; command?: [string, string] }> = {
  "empty": { shows: "No messages yet" },
  "chat-streaming": { shows: "It queues prompts" },
  "tool-cards": { shows: "bun run typecheck" },
  "permission-ask": { shows: "No messages yet" },
  "long-transcript": { shows: "Module 100 checked." },
  "reconnect": { shows: "Yes." },
  "subagents": { shows: "Started scout-1", command: ["/subagents", "review-1"] },
  "workflow-running": { shows: "No messages yet", command: ["/workflow", "Implement stage"] },
  "plan": { shows: "PLAN" },
  "agent-channels": { shows: "2 unread" },
}

let app: RenderedApp | undefined
afterEach(async () => {
  await app?.dispose()
  app = undefined
})

test("every built-in scenario loads and has a smoke check", () => {
  expect(entries.filter((e) => e.error)).toEqual([])
  expect(entries.map((e) => e.id).sort()).toEqual(Object.keys(checks).sort())
})

describe("built-in scenarios", () => {
  for (const entry of entries) {
    test(entry.id, async () => {
      const scenario = entry.scenario!
      const check = checks[entry.id]!
      app = await renderApp({ scenario, preset: "workspace", width: 170, height: 44, startup: { continue: true } })
      await app.waitForText(check.shows, 8_000)
      if (check.command) {
        const [command, shows] = check.command
        await app.waitFor(async () => {
          await app!.controller.submit(command, "command")
          return app!.frame().includes(shows)
        }, `${command} shows ${shows}`, 8_000)
      }
      const ctx = app.scenario!
      // An action may wait on an ask nobody answers here; a failing one rejects within the window.
      for (const [label, run] of Object.entries(scenario.actions ?? {})) {
        await Promise.race([ctx.run(label, () => run(ctx)), Bun.sleep(300)])
      }
      for (const step of scenario.timeline ?? []) await ctx.run(step.label, () => step.run(ctx))
      await app.render()
    }, 20_000)
  }
})
