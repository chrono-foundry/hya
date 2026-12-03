// Run from repository root with bun scripts/bench-adapter-stdio.ts.
import { MAX_IN_FLIGHT as bunLimit, runStdio as bunStdio } from "../crates/hya-plugin-bun/adapter/src/stdio"
import { MAX_IN_FLIGHT as claudeLimit, runStdio as claudeStdio } from "../crates/hya-plugin-claude/adapter/src/stdio"

const encoder = new TextEncoder()
const batchSize = 100
const batchIntervalMs = 20
const callsPerSecond = batchSize * 1000 / batchIntervalMs
const durationSeconds = 5
const count = callsPerSecond * durationSeconds
const body = "x".repeat(1024)

for (const [kind, runStdio, limit] of [["bun", bunStdio, bunLimit], ["claude", claudeStdio, claudeLimit]] as const) {
  for (let sample = 1; sample <= 5; sample++) {
    let sent = 0
    let active = 0
    let peak = 0
    const admitted: number[] = []
    let written = 0
    let unsuccessfulReplies = 0
    const rssMiB: number[] = []
    const start = performance.now()
    const input = new ReadableStream<Uint8Array>({
      async pull(controller) {
        if (sent > count) {
          controller.close()
          return
        }
        const id = sent++
        if (id > 0 && (id - 1) % batchSize === 0) {
          const scheduled = (id - 1) / batchSize * batchIntervalMs
          const delay = start + scheduled - performance.now()
          if (delay > 0) await Bun.sleep(delay)
          if (scheduled % 1000 === 0) rssMiB.push(process.memoryUsage.rss() / 1024 ** 2)
        }
        const frame = id === 0
          ? { jsonrpc: "2.0", id, method: "initialize", params: {} }
          : { jsonrpc: "2.0", id, method: "tool/call", params: { body } }
        controller.enqueue(encoder.encode(JSON.stringify(frame) + "\n"))
      },
    })
    await runStdio({
      input,
      stdout: {
        write(line) {
          written++
          const reply = JSON.parse(line)
          if (!Object.hasOwn(reply, "result") || Object.hasOwn(reply, "error")) unsuccessfulReplies++
        },
      },
      stderr: { write(line: string) { throw new Error(line) } },
    }, async (request) => {
      if (request.method === "tool/call") {
        admitted.push(request.id!)
        peak = Math.max(peak, ++active)
        await Bun.sleep(4)
        active--
      }
      const response = JSON.stringify({ jsonrpc: "2.0", id: request.id, result: { ok: true } })
      return { response, ok: true }
    })
    const seconds = (performance.now() - start) / 1000
    rssMiB.push(process.memoryUsage.rss() / 1024 ** 2)
    if (admitted.length !== count || written !== count + 1 || active !== 0 || peak !== limit) {
      throw new Error(`unexpected transport result: entered=${admitted.length} written=${written} active=${active} peak=${peak}`)
    }
    if (unsuccessfulReplies !== 0) throw new Error(`adapter wrote ${unsuccessfulReplies} unsuccessful replies`)
    if (admitted.some((id, index) => id !== index + 1)) throw new Error("adapter changed admission order")
    console.log(`kind=${kind} sample=${sample} calls=${count} peak=${peak} calls_per_second=${(count / seconds).toFixed(0)} rss_mib=${rssMiB.map((mib) => mib.toFixed(1)).join(",")}`)
  }
}
