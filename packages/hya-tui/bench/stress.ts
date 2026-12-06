/**
 * Tier 3 stress benchmark: TUI client event-loop lag, SSE->store latency,
 * frame render time (`renderOnce`), input-to-render latency, projection HTTP
 * fetch rate, and heap growth under:
 *   - 5,000 tok/s streaming deltas
 *   - 100 tool state updates/s
 *   - 200+ concurrent subagents (`hya/multi-agent` extension updates + child sessions)
 *
 * Run from `packages/hya-tui`:
 *   bun run bench/stress.ts --json
 */
import type { MessageInfo, SessionInfo } from "../src/client"
import { renderApp } from "../test/support/appHarness"

interface BenchConfig {
  durationMs: number
  warmupMs: number
  tps: number
  toolsPerSec: number
  subagents: number
  subagentUpdatesPerSec: number
  json: boolean
}

function parseArgs(): BenchConfig {
  const cfg: BenchConfig = {
    durationMs: 5_000,
    warmupMs: 1_000,
    tps: 5_000,
    toolsPerSec: 100,
    subagents: 200,
    subagentUpdatesPerSec: 200,
    json: false,
  }
  const args = process.argv.slice(2)
  for (let i = 0; i < args.length; i++) {
    const f = args[i]
    const nextNum = () => Number(args[++i])
    if (f === "--duration-ms") cfg.durationMs = nextNum()
    else if (f === "--warmup-ms") cfg.warmupMs = nextNum()
    else if (f === "--tps") cfg.tps = nextNum()
    else if (f === "--tools-per-sec") cfg.toolsPerSec = nextNum()
    else if (f === "--subagents") cfg.subagents = nextNum()
    else if (f === "--subagent-updates-per-sec") cfg.subagentUpdatesPerSec = nextNum()
    else if (f === "--json") cfg.json = true
  }
  return cfg
}

interface LatencyStats {
  samples: number
  p50_ms: number
  p95_ms: number
  p99_ms: number
  max_ms: number
  over_10ms: number
}

const r3 = (v: number) => Math.round(v * 1_000) / 1_000

function summarize(samplesMs: number[]): LatencyStats {
  if (samplesMs.length === 0) {
    return { samples: 0, p50_ms: 0, p95_ms: 0, p99_ms: 0, max_ms: 0, over_10ms: 0 }
  }
  const sorted = [...samplesMs].sort((a, b) => a - b)
  const n = sorted.length
  const at = (p: number) => sorted[Math.min(n - 1, Math.ceil((n - 1) * p))]!
  let over10 = 0
  for (const v of sorted) if (v >= 10) over10++
  return {
    samples: n,
    p50_ms: r3(at(0.5)),
    p95_ms: r3(at(0.95)),
    p99_ms: r3(at(0.99)),
    max_ms: r3(sorted[n - 1]!),
    over_10ms: over10,
  }
}

const nowMs = () => Bun.nanoseconds() / 1_000_000

async function main() {
  const cfg = parseArgs()

  const rootId = "hysec_root"
  const childSessions: SessionInfo[] = []
  const members: Array<Record<string, unknown>> = []
  for (let i = 0; i < cfg.subagents; i++) {
    const cid = `hysec_child_${i}`
    childSessions.push({
      id: cid,
      parent: rootId,
      agent: "hya-task",
      workdir: "/workspace",
      projectId: "prj_work",
      model: { providerId: "fake", modelId: "model" },
      title: `worker-${i}`,
      lastSeq: "1",
      timeCreated: new Date().toISOString(),
      timeUpdated: new Date().toISOString(),
    })
    members.push({
      member: `worker-${i}`,
      handle: `worker-${i}`,
      child: cid,
      subagent_type: "hya-task",
      description: `Subagent task ${i}`,
      depth: 1,
      status: "running",
      summary: "streaming...",
    })
  }

  const rootSession: SessionInfo = {
    id: rootId,
    agent: "hya-main",
    workdir: "/workspace",
    projectId: "prj_work",
    model: { providerId: "fake", modelId: "model" },
    title: "Stress Root",
    lastSeq: "10",
    extensions: { "hya/multi-agent": { members } },
    timeCreated: new Date().toISOString(),
    timeUpdated: new Date().toISOString(),
  }

  const initialMessages: MessageInfo[] = [
    { id: "m_u1", role: "ROLE_USER", parts: [{ id: "p_u1", text: { text: "Run full stress workload" } }], finish: "FINISH_REASON_STOP" },
    {
      id: "m_a1",
      role: "ROLE_ASSISTANT",
      agent: "hya-main",
      model: "fake/model",
      parts: [
        { id: "p_r1", reasoning: { text: "Planning parallel tool calls and 200 subagents..." } },
        { id: "p_t1", text: { text: "## Stress Run\n\n```ts\nexport const target = 5000\n```\n" } },
      ],
      finish: "FINISH_REASON_STOP",
    },
  ]

  let getMessagesCalls = 0
  let getSessionsCalls = 0
  let inFlightMessages = 0
  let maxInFlightMessages = 0

  const app = await renderApp({
    width: 160,
    height: 48,
    seed: {
      sessions: [rootSession, ...childSessions],
      messages: { [rootId]: initialMessages },
      onRequest: async (method, path, _body, backend) => {
        if (method === "GET" && path.startsWith(`/v2/sessions/${rootId}/messages`)) {
          getMessagesCalls++
          inFlightMessages++
          if (inFlightMessages > maxInFlightMessages) maxInFlightMessages = inFlightMessages
          // Let FakeBackend handle the response by returning undefined; decrement on microtask.
          queueMicrotask(() => { inFlightMessages-- })
        } else if (method === "GET" && path.startsWith("/v2/sessions")) {
          getSessionsCalls++
        }
        void backend
        return undefined
      },
    },
  })

  try {
    await app.waitForText("Stress Run", 3_000)

    // Start an active streaming assistant message on root.
    const liveMsgId = "m_live_1"
    const liveTextPart = "p_live_text"
    const liveList = app.backend.messages.get(rootId) ?? []
    liveList.push({
      id: liveMsgId,
      role: "ROLE_ASSISTANT",
      agent: "hya-main",
      model: "fake/model",
      parts: [{ id: liveTextPart, text: { text: "" } }],
    })
    app.backend.messages.set(rootId, liveList)
    app.backend.emitSession(rootId, { messageStarted: { message: liveMsgId, role: "ROLE_ASSISTANT" } })
    app.backend.emitSession(rootId, { partStarted: { message: liveMsgId, part: liveTextPart, kind: "text" } })

    let measuring = false
    const loopLagMs: number[] = []
    const frameTimeMs: number[] = []
    const inputLatencyMs: number[] = []
    const sseIngestMs: number[] = []

    let emittedTokens = 0
    let emittedTools = 0
    let emittedSubagentUpdates = 0
    let toolIdx = 0
    let subIdx = 0

    // 1. Event-loop lag probe: 5ms timer drift.
    let expectedLoopAt = nowMs() + 5
    const loopTimer = setInterval(() => {
      const now = nowMs()
      const drift = Math.max(0, now - expectedLoopAt)
      if (measuring) loopLagMs.push(drift)
      expectedLoopAt = now + 5
    }, 5)

    // 2. High-rate SSE emitter (5,000 tok/s + 100 tools/s + 200 subagent extension updates/s).
    // Drives every 4ms (250 Hz): 20 tokens/tick = 5,000 tok/s, plus tool & subagent updates.
    let toolAcc = 0
    let subAcc = 0
    const tokensPerTick = Math.max(1, Math.round(cfg.tps / 250))
    const textChunk = " tok".repeat(tokensPerTick)
    const sseTimer = setInterval(() => {
      const tEmit = nowMs()
      const liveText = liveList[liveList.length - 1]!.parts![0]!.text!
      liveText.text += textChunk
      // Keep mock message bounded so test isn't measuring FakeBackend string growth, while still sizable (~64 KiB).
      if (liveText.text.length > 65_536) liveText.text = liveText.text.slice(-32_768)

      app.backend.emitSession(rootId, {
        seq: "0",
        partAppended: { message: liveMsgId, part: liveTextPart, textDelta: textChunk },
      })
      if (measuring) emittedTokens += tokensPerTick

      toolAcc += cfg.toolsPerSec
      while (toolAcc >= 250) {
        toolAcc -= 250
        const id = `tc_${++toolIdx}`
        app.backend.emitSession(rootId, {
          partStarted: { message: liveMsgId, part: id, kind: "tool_call", tool: "read" },
        })
        app.backend.emitSession(rootId, {
          toolStateChanged: {
            message: liveMsgId,
            part: id,
            tool: "read",
            state: "TOOL_EXECUTION_STATE_OK",
            inputJson: JSON.stringify({ path: "fixture.txt" }),
            outputJson: JSON.stringify({ ok: true }),
            durationMs: "1",
          },
        })
        if (measuring) emittedTools++
      }

      subAcc += cfg.subagentUpdatesPerSec
      while (subAcc >= 250) {
        subAcc -= 250
        const s = subIdx++ % cfg.subagents
        const member = members[s]!
        member.summary = `step ${subIdx}`
        app.backend.emitExtensionEvent(rootId, "hya/multi-agent", "member_progress", {
          child: `hysec_child_${s}`,
          status: "running",
          step: subIdx,
        })
        if (measuring) emittedSubagentUpdates++
      }

      const emitDone = nowMs() - tEmit
      if (measuring) sseIngestMs.push(emitDone)
    }, 4)

    // 3. Render loop (~60 Hz, 16ms) measuring `setup.renderOnce()` duration.
    let rendering = false
    const renderTimer = setInterval(() => {
      if (rendering) return
      rendering = true
      const t0 = nowMs()
      void app.setup.renderOnce().then(() => {
        const dt = nowMs() - t0
        if (measuring) frameTimeMs.push(dt)
        rendering = false
      })
    }, 16)

    // 4. Synthetic user input probe every 100ms (typing & scrolling while saturated).
    let keyTick = 0
    const inputTimer = setInterval(() => {
      const t0 = nowMs()
      const k = keyTick++ % 2 === 0 ? "a" : "BACKSPACE"
      app.setup.mockInput.pressKey(k)
      void app.setup.renderOnce().then(() => {
        const dt = nowMs() - t0
        if (measuring) inputLatencyMs.push(dt)
      })
    }, 100)

    // Warmup
    await Bun.sleep(cfg.warmupMs)
    const callsBeforeMessages = getMessagesCalls
    const callsBeforeSessions = getSessionsCalls
    const heapStartMb = process.memoryUsage().heapUsed / (1024 * 1024)
    let heapPeakMb = heapStartMb
    const memTimer = setInterval(() => {
      const h = process.memoryUsage().heapUsed / (1024 * 1024)
      if (h > heapPeakMb) heapPeakMb = h
    }, 100)

    measuring = true
    const measureStart = nowMs()
    await Bun.sleep(cfg.durationMs)
    const measuredSecs = (nowMs() - measureStart) / 1_000
    measuring = false

    clearInterval(loopTimer)
    clearInterval(sseTimer)
    clearInterval(renderTimer)
    clearInterval(inputTimer)
    clearInterval(memTimer)

    // Allow in-flight renderOnce promises to settle.
    await Bun.sleep(50)
    const heapEndMb = process.memoryUsage().heapUsed / (1024 * 1024)
    const rssMb = process.memoryUsage().rss / (1024 * 1024)
    const msgFetches = getMessagesCalls - callsBeforeMessages
    const sessFetches = getSessionsCalls - callsBeforeSessions
    const heapGrowthPct = heapStartMb > 0 ? ((heapEndMb - heapStartMb) / heapStartMb) * 100 : 0

    const report = {
      tier: "tier3_tui_stress",
      status: "completed",
      config: cfg,
      measured_secs: r3(measuredSecs),
      workload: {
        emitted_tokens: emittedTokens,
        achieved_tps: r3(emittedTokens / Math.max(0.001, measuredSecs)),
        emitted_tool_updates: emittedTools,
        achieved_tools_per_sec: r3(emittedTools / Math.max(0.001, measuredSecs)),
        emitted_subagent_updates: emittedSubagentUpdates,
        achieved_subagent_updates_per_sec: r3(emittedSubagentUpdates / Math.max(0.001, measuredSecs)),
      },
      latencies: {
        event_loop_lag: summarize(loopLagMs),
        sse_emit_and_dispatch: summarize(sseIngestMs),
        frame_render: summarize(frameTimeMs),
        input_to_render: summarize(inputLatencyMs),
      },
      http_fetches: {
        get_messages_total: msgFetches,
        get_messages_per_sec: r3(msgFetches / Math.max(0.001, measuredSecs)),
        get_sessions_total: sessFetches,
        get_sessions_per_sec: r3(sessFetches / Math.max(0.001, measuredSecs)),
        max_inflight_messages: maxInFlightMessages,
      },
      memory: {
        heap_start_mib: r3(heapStartMb),
        heap_peak_mib: r3(heapPeakMb),
        heap_end_mib: r3(heapEndMb),
        heap_growth_pct: r3(heapGrowthPct),
        rss_mib: r3(rssMb),
      },
    }

    console.log(JSON.stringify(report, null, 2))
  } finally {
    await app.dispose()
  }
}

void main().catch((err) => {
  console.error(err)
  process.exit(1)
})
