// Run from repository root with bun scripts/bench-adapter-stdio.ts.
import { runStdio as bunStdio } from "../crates/hya-plugin-bun/adapter/src/stdio"
import { runStdio as claudeStdio } from "../crates/hya-plugin-claude/adapter/src/stdio"

const encoder = new TextEncoder()
for (const [kind, runStdio] of [["bun", bunStdio], ["claude", claudeStdio]] as const) {
  for (const count of [128, 1024, 4096]) {
    for (let sample = 0; sample < 5; sample++) {
      const frames = [
        { jsonrpc: "2.0", id: 0, method: "initialize", params: {} },
        ...Array.from({ length: count }, (_, index) => ({
          jsonrpc: "2.0", id: index + 1, method: "tool/call", params: { body: "x".repeat(1024) },
        })),
      ]
      const input = new ReadableStream<Uint8Array>({
        start(controller) {
          for (const frame of frames) controller.enqueue(encoder.encode(JSON.stringify(frame) + "\n"))
          controller.close()
        },
      })
      let active = 0
      let peak = 0
      let entered = 0
      let written = 0
      let admissionMs = 0
      const allAdmitted = Promise.withResolvers<void>()
      const start = performance.now()
      await runStdio({
        input,
        stdout: { write() { written++ } },
        stderr: { write(line: string) { throw new Error(line) } },
      }, async (request) => {
        if (request.method === "tool/call") {
          peak = Math.max(peak, ++active)
          if (++entered === count) {
            admissionMs = performance.now() - start
            allAdmitted.resolve()
          }
          await allAdmitted.promise
          active--
        }
        const response = JSON.stringify({ jsonrpc: "2.0", id: request.id, result: { ok: true } })
        return { response, shouldExit: false }
      })
      const end = performance.now()
      if (entered !== count || written !== count + 1 || active !== 0) {
        throw new Error("transport lost a request or reply")
      }
      console.log(`adapter sample=${sample} kind=${kind} offered=${count} peak=${peak} admission_us_per_call=${(admissionMs * 1e3 / count).toFixed(3)} total_us_per_call=${((end - start) * 1e3 / count).toFixed(3)}`)
    }
  }
}
