import { expect, fixture, test } from "./harness"

test("OpenTUI renders borders, truecolor, wide glyphs, delivers input, propagates resize, and exits on Ctrl+C", async ({ tui }) => {
  const term = await tui(fixture("opentui-probe.ts"), { viewport: { width: 900, height: 500 } })
  const initial = await term.size()
  await term.waitForText("probe")
  await term.waitForText("accent")
  await term.waitForText(`size ${initial.cols}x${initial.rows}`)
  expect((await term.cell(0, 0))?.char).toMatch(/[┌╭+]/)
  const accent = (await term.find("accent"))!
  expect((await term.cell(accent.row, accent.col))?.fg).toBe("#73c8e8")

  const start = (await term.find("wide:"))!
  expect(await term.cell(start.row, start.col + 5)).toMatchObject({ char: "你", width: 2 })
  expect(await term.cell(start.row, start.col + 7)).toMatchObject({ char: "好", width: 2 })
  expect(await term.cell(start.row, start.col + 9)).toMatchObject({ char: "|" })

  await term.type("hello web")
  await term.press("Enter")
  await term.waitForText("echo:hello web")

  const resized = await term.resize(1300, 760)
  expect(resized.cols).toBeGreaterThan(initial.cols)
  await term.waitForText(`size ${resized.cols}x${resized.rows}`)

  await term.press("Control+C")
  expect(await term.waitForExit()).toBe(0)
})
