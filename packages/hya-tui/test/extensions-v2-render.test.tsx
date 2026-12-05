import { afterEach, expect, test } from "bun:test"
import { testRender } from "@opentui/solid"
import { RenderTree } from "../src/extensions/renderTree"
import { nodeText, validateRenderNode } from "../src/extensions/wire"

let setup: Awaited<ReturnType<typeof testRender>> | undefined
afterEach(() => { setup?.renderer.destroy(); setup = undefined })

test("RenderTree delegates host-virtualized transcript nodes and falls back to a safe placeholder without delegate", async () => {
  const seen: unknown[] = []
  const withHost = validateRenderNode({ kind: "column", children: [{ kind: "text", text: "Subagent Header" }, { type: "transcript", sessionId: "hysec_child_42", follow: true, compact: true }] }, { slot: "forbid", actions: false, transcriptEmbed: true })
  if (typeof withHost === "string") throw new Error(withHost)
  expect(nodeText(withHost)).toBe("Subagent Header\n[transcript:hysec_child_42]")

  setup = await testRender(() => <RenderTree node={withHost} host={{ transcript: (n) => { seen.push(n); return <text>{`VIRTUALIZED:${n.sessionId}:follow=${String(n.follow)}`}</text> } }} />, { width: 60, height: 8 })
  await setup.renderOnce()
  expect(setup.captureCharFrame()).toContain("Subagent Header")
  expect(setup.captureCharFrame()).toContain("VIRTUALIZED:hysec_child_42:follow=true")
  expect(seen).toEqual([{ type: "transcript", sessionId: "hysec_child_42", follow: true, compact: true }])
  setup.renderer.destroy(); setup = undefined

  const fallback = validateRenderNode({ type: "transcript", sessionId: "hysec_child_7", follow: false, scrollOffset: 12 }, { slot: "forbid", actions: false, transcriptEmbed: true })
  if (typeof fallback === "string") throw new Error(fallback)
  setup = await testRender(() => <RenderTree node={fallback} />, { width: 60, height: 4 })
  await setup.renderOnce()
  expect(setup.captureCharFrame()).toContain("[transcript: hysec_child_7 · scroll:12]")
})
