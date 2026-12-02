// Run with bun packages/hya-tui/bench/overlay-tool-burst.ts.
import { TranscriptOverlay } from "../src/state/overlay"
import type { StreamEvent } from "../src/client"

for (const count of [16, 256, 2560]) {
  const ids = Array.from({ length: count }, (_, i) => `p${i}`)
  // Update half of the parts in each frame-sized flush, leaving half unchanged.
  const updates = ids.slice(count / 2).map((part): StreamEvent => ({
    toolStateChanged: { message: "m", part, state: "TOOL_EXECUTION_STATE_OK", outputJson: "{}" },
  }))
  for (let sample = 0; sample < 5; sample++) {
    const overlay = new TranscriptOverlay()
    overlay.apply({ messageStarted: { message: "m", role: "ROLE_ASSISTANT" } })
    for (const part of ids) {
      overlay.apply({ partStarted: { message: "m", part, kind: "tool_call", tool: "read", callId: part } })
    }
    let foldMs = 0
    let flushMs = 0
    let seq = 0
    for (let batch = 0; batch < 220; batch++) {
      const beforeFold = performance.now()
      for (const event of updates) overlay.apply({ ...event, seq: String(++seq) })
      const beforeFlush = performance.now()
      const view = overlay.messages([])
      const end = performance.now()
      if (view[0]?.parts?.length !== count || view[0].parts.at(-1)?.toolCall?.outputJson !== "{}") {
        throw new Error("overlay lost a tool update")
      }
      if (batch >= 20) {
        foldMs += beforeFlush - beforeFold
        flushMs += end - beforeFlush
      }
    }
    const mutations = 200 * updates.length
    console.log(`tools sample=${sample} parts=${count} fold_us=${(foldMs * 1000 / mutations).toFixed(3)} flush_us=${(flushMs * 1000 / mutations).toFixed(3)}`)
  }
}
