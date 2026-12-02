import { expect, hyaTui, test, textStep, toolsStep } from "./hya"

const echoGroup = toolsStep(Array.from({ length: 6 }, (_, index) => ({
  name: "bash", arguments: { command: `echo grouped ${index + 1}` },
})))

test.use({ model: { steps: [echoGroup, textStep("group approved"), echoGroup, textStep("group denied")] } })

test("grouped approvals page members, grant a session, and prompt again after revocation", async ({ tui, backend, fakeModel }) => {
  const term = await tui(hyaTui(backend), { viewport: { width: 1100, height: 640 } })
  await term.waitForText("Message, !shell, or @file · / commands")
  await term.type("approve a batch of echoes")
  await term.press("Enter")
  await term.waitForText("bash · 6 calls")
  await term.waitForText("[process_exec]")
  await term.waitForText("echo grouped *")
  await term.waitForText("▸ 1  Allow for this step")
  await term.press("Space")
  await term.waitForText("Members 1–5 of 6")
  await term.press("x")
  await term.waitForText("Member 6 of 6")
  await term.press("3")
  await term.waitForText("group approved")
  await term.waitForIdle()

  await term.type("/rules")
  await term.press("Enter")
  await term.waitForText("session · unlimited · Bash(echo grouped *)")
  await term.press("d")
  await term.waitForText("Revoked grant")
  await term.press("Escape")
  await expect.poll(() => term.text()).not.toContain("Saved Rules")

  await term.type("try that batch again")
  await term.press("Enter")
  await term.waitForText("bash · 6 calls")
  await term.press("5")
  await term.waitForText("group denied")
  await term.waitForIdle()
  expect(fakeModel!.requests()).toHaveLength(4)
})
