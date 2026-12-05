/** Built-in scenarios for the core TUI: chat, tool cards, asks, long transcripts, and a flaky server. */
import type { MessageInfo, SessionInfo } from "../../src/client"
import { defineScenario } from "../scenario"

function session(id: string, title: string, extra: Partial<SessionInfo> = {}): SessionInfo {
  return { id, title, agent: "hya-main", workdir: "/workspace", projectId: "prj_work", kind: "SESSION_KIND_PROJECT", model: { providerId: "fake", modelId: "model" }, ...extra }
}

function user(id: string, text: string): MessageInfo {
  return { id, role: "ROLE_USER", parts: [{ id: `${id}_t`, text: { text } }], finish: "FINISH_REASON_STOP" }
}

function assistant(id: string, text: string, extra: Partial<MessageInfo> = {}): MessageInfo {
  return { id, role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model", parts: [{ id: `${id}_t`, text: { text } }], finish: "FINISH_REASON_STOP", ...extra }
}

function tool(id: string, name: string, input: unknown, outcome: { output?: unknown; error?: string } = {}): MessageInfo {
  const call = outcome.error === undefined
    ? { state: "TOOL_EXECUTION_STATE_OK", outputJson: JSON.stringify(outcome.output ?? {}), durationMs: "120" }
    : { state: "TOOL_EXECUTION_STATE_ERROR", errorCode: "tool_error", errorMessage: outcome.error }
  return { id, role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model", parts: [{ id: `${id}_c`, toolCall: { tool: name, callId: `call_${id}`, inputJson: JSON.stringify(input), ...call } }], finish: "FINISH_REASON_TOOL_CALLS" }
}

const longReply = `Here is the plan:

1. Read \`src/app/turns.ts\` to see how a turn ends.
2. Add the queue state to the store.
3. Cover the 409 retry with a test.

\`\`\`ts
export function turnEnd(finish: string): boolean {
  return finish !== "FINISH_REASON_TOOL_CALLS"
}
\`\`\`

The rest of the change is mechanical.`

export default [
  defineScenario({
    name: "empty",
    description: "A fresh start: no sessions or messages. The first prompt creates a session and gets an echo reply.",
  }),

  defineScenario({
    name: "chat-streaming",
    description: "A short conversation; each prompt streams a reply with reasoning, a few characters at a time.",
    seed: {
      sessions: [session("hysec_1", "Streaming chat")],
      messages: { hysec_1: [user("m1", "What does the turn runner do?"), assistant("m2", "It queues prompts and sends them one at a time.")] },
    },
    async onPrompt(ctx, prompt) {
      await ctx.streamReply(`You said: ${prompt.text}\n\n${longReply}`, { reasoning: "The user wants a plan. List the steps, then show the key function.", chunk: 4, delayMs: 25 })
    },
    actions: {
      "Stream a long reply": (ctx) => ctx.streamReply(longReply.repeat(3), { chunk: 8, delayMs: 15 }),
      "Reply cut at the length limit": (ctx) => ctx.streamReply("This reply stops in the mid", { finish: "FINISH_REASON_LENGTH" }),
    },
  }),

  defineScenario({
    name: "tool-cards",
    description: "Finished, failed, and running tool calls; each prompt runs two tools before replying.",
    seed: {
      sessions: [session("hysec_1", "Tool cards")],
      messages: {
        hysec_1: [
          user("m1", "Run the tests and fix what fails"),
          tool("m2", "bash", { command: "bun test" }, { output: { stdout: "41 pass\n1 fail", exitCode: 1 } }),
          tool("m3", "read", { path: "src/app/turns.ts" }, { output: { content: "export function turnEnd() {}" } }),
          tool("m4", "edit", { path: "src/app/turns.ts", oldString: "turnEnd()", newString: "turnEnd(finish: string)" }, { output: { applied: true } }),
          tool("m5", "bash", { command: "bun run typecheck" }, { error: "error TS2554: Expected 1 arguments, but got 0." }),
          assistant("m6", "The typecheck still fails at one call site."),
        ],
      },
    },
    async onPrompt(ctx) {
      await ctx.toolCall("grep", { pattern: "turnEnd(", path: "src" }, { runMs: 600, output: { matches: ["src/app/turns.ts:42"] } })
      await ctx.toolCall("bash", { command: "bun test test/turns.test.ts" }, { runMs: 1_200, output: { stdout: "12 pass" } })
      await ctx.streamReply("Both checks pass now.")
    },
    actions: {
      "Run a tool call": (ctx) => ctx.toolCall("bash", { command: "make build" }, { runMs: 1_500, output: { stdout: "built" } }),
      "Fail a tool call": (ctx) => ctx.toolCall("bash", { command: "make deploy" }, { runMs: 800, error: "permission denied: /srv/app" }),
    },
  }),

  defineScenario({
    name: "permission-ask",
    description: "Each prompt asks permission before running a command; actions raise a permission ask or a question at any time.",
    seed: { sessions: [session("hysec_1", "Asks")] },
    async onPrompt(ctx) {
      const answer = await ctx.askPermission({ resource: "rm -rf build && make", tool: "bash" })
      const allowed = (answer.permission as { allowed?: boolean } | undefined)?.allowed === true
      if (allowed) await ctx.toolCall("bash", { command: "rm -rf build && make" }, { runMs: 800, output: { stdout: "built" } })
      await ctx.streamReply(allowed ? "Rebuilt from scratch." : "Skipped the rebuild, as you asked.")
    },
    actions: {
      "Ask permission": async (ctx) => { await ctx.askPermission({ resource: "git push --force", tool: "bash" }) },
      "Ask a question": async (ctx) => { await ctx.askQuestion("Target: Which branch should I base the fix on?", ["main", "release/0.57"]) },
    },
  }),

  defineScenario({
    name: "long-transcript",
    description: "A session with 400 messages of text, code, and tool calls, to check scrolling and paging.",
    seed: {
      sessions: [session("hysec_1", "Long transcript")],
      messages: {
        hysec_1: Array.from({ length: 100 }, (_, i) => [
          user(`m${i}_u`, `Step ${i + 1}: check module ${i + 1}`),
          tool(`m${i}_r`, "read", { path: `src/module${i + 1}.ts` }, { output: { content: `export const value${i + 1} = ${i + 1}` } }),
          tool(`m${i}_b`, "bash", { command: `bun test test/module${i + 1}.test.ts` }, i % 7 === 3 ? { error: "1 fail" } : { output: { stdout: "pass" } }),
          assistant(`m${i}_a`, i % 5 === 0 ? `Module ${i + 1} is fine.\n\n\`\`\`ts\nexport const value${i + 1} = ${i + 1}\n\`\`\`` : `Module ${i + 1} checked.`),
        ]).flat(),
      },
    },
  }),

  defineScenario({
    name: "reconnect",
    description: "A server that drops, slows, stops, and fails requests on demand. The timeline drops the connection, then stops the server.",
    seed: {
      sessions: [session("hysec_1", "Flaky server")],
      messages: { hysec_1: [user("m1", "Are you there?"), assistant("m2", "Yes.")] },
    },
    actions: {
      "Disconnect for 3 s": (ctx) => ctx.disconnect(3_000),
      "Stop the server": (ctx) => ctx.serverShutdown("stop"),
      "Add 800 ms latency": (ctx) => ctx.setLatency(800),
      "Fail the next prompt (500)": (ctx) => ctx.failRoute(/^POST \/v2\/sessions\/[^/]+\/turns/, 500, 1),
      "Restore": (ctx) => ctx.restore(),
    },
    timeline: [
      { label: "Drop the connection for 2 s", delayMs: 1_000, run: (ctx) => ctx.disconnect(2_000) },
      { label: "A reply arrives after the reconnect", delayMs: 3_000, run: (ctx) => ctx.streamReply("Back online.") },
      { label: "Stop the server", delayMs: 2_000, run: (ctx) => ctx.serverShutdown("stop") },
      { label: "Bring it back", delayMs: 3_000, run: (ctx) => ctx.restore() },
    ],
  }),
]
