// Run from the repository root with bun packages/hya-tui/bench/read-in-code.ts.
import { TranscriptOverlay, mergeTranscript } from "../src/state/overlay"
import type { MessageInfo, StreamEvent } from "../src/client"

for (const parts of [16, 64, 256, 1024, 2560]) {
  for (let sample = 0; sample < 5; sample++) {
    const overlay = new TranscriptOverlay()
    overlay.apply({ messageStarted: { message: "m", role: "ROLE_ASSISTANT" } })
    const projected: MessageInfo[] = [{
      id: "m", role: "ROLE_ASSISTANT",
      parts: Array.from({ length: parts }, (_, i) => ({ id: `p${i}`, text: { text: "" } })),
    }]
    for (const part of projected[0]!.parts!) {
      overlay.apply({ partStarted: { message: "m", part: part.id, kind: "text" } })
    }
    const update: StreamEvent = {
      partAppended: { message: "m", part: `p${parts - 1}`, textDelta: "abcdefgh" },
    }
    let foldMs = 0
    let flushMs = 0
    for (let batch = 0; batch < 1020; batch++) {
      const beforeFold = performance.now()
      for (let i = 0; i < 16; i++) overlay.apply(update)
      const beforeFlush = performance.now()
      const view = mergeTranscript(projected, overlay.messages())
      const end = performance.now()
      if (view[0]?.parts?.at(-1)?.text?.text?.length !== (batch + 1) * 16 * 8) {
        throw new Error("overlay lost an update")
      }
      if (batch >= 20) {
        foldMs += beforeFlush - beforeFold
        flushMs += end - beforeFlush
      }
    }
    console.log(`overlay sample=${sample} parts=${parts} fold_ns=${(foldMs * 1e6 / 16_000).toFixed(3)} flush_us=${flushMs.toFixed(3)}`)
  }
}
