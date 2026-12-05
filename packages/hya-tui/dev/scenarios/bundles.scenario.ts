/**
 * Built-in scenarios for the official bundle TUIs. The state shapes follow
 * what each bundle's reducer projects into `SessionInfo.extensions`; the
 * default API mocks (dev/mock/officialBundles.ts) read it from there.
 */
import type { MessageInfo, SessionInfo } from "../../src/client"
import { defineScenario } from "../scenario"
import type { ScenarioContext } from "../scenarioContext"

function session(id: string, title: string, extra: Partial<SessionInfo> = {}): SessionInfo {
  return { id, title, agent: "hya-main", workdir: "/workspace", projectId: "prj_work", kind: "SESSION_KIND_PROJECT", model: { providerId: "fake", modelId: "model" }, ...extra }
}

function said(id: string, role: "ROLE_USER" | "ROLE_ASSISTANT", text: string, agent = "hya-main"): MessageInfo {
  return { id, role, ...(role === "ROLE_ASSISTANT" ? { agent, model: "fake/model" } : {}), parts: [{ id: `${id}_t`, text: { text } }], finish: "FINISH_REASON_STOP" }
}

interface Member { member: string; child: string; subagent_type: string; description: string; depth: number; status: string; summary: string; handle: string }

const members: Member[] = [
  { member: "mem_1", child: "hysec_scout", subagent_type: "hya-scout", description: "Map the bundle loader", depth: 0, status: "running", summary: "Reading crates/hya-bundle", handle: "scout-1" },
  { member: "mem_2", child: "hysec_review", subagent_type: "hya-review", description: "Review the loader change", depth: 0, status: "idle", summary: "Waiting for the diff", handle: "review-1" },
]

function multiAgentState(rows: Member[]) {
  return {
    members: rows,
    roster: Object.fromEntries(rows.map((m) => [m.handle, { handle: m.handle, session: m.child, agent_type: m.subagent_type, status: m.status === "running" ? "busy" : "idle" }])),
    archived: {},
  }
}

function currentMembers(ctx: ScenarioContext): Member[] {
  return (ctx.backend.sessions.find((s) => s.id === "hysec_lead")!.extensions!["hya/multi-agent"] as { members: Member[] }).members
}

function setMembers(ctx: ScenarioContext, rows: Member[]): void {
  ctx.backend.setExtensionState("hysec_lead", "hya/multi-agent", multiAgentState(rows))
}

interface Mail { from: string; body: string }

function channelsState(mail: Mail[], read: number) {
  return { inboxes: { lead: mail.map((_, i) => i) }, cursors: { lead: read }, mail }
}

const inbox: Mail[] = [
  { from: "scout-1", body: "Loader reads bundle.yaml before the lockfile" },
  { from: "review-1", body: "Two nits on the diff; otherwise fine" },
]

const stages = ["Plan", "Implement", "Review", "Ship"]

function workflowState(running: number) {
  return {
    selection: { name: "plan-impl-review" },
    run: {
      id: "wfr_1",
      status: running >= stages.length ? "completed" : "running",
      stages: stages.map((title, i) => ({ plan: { id: title.toLowerCase(), title: `${title} stage` }, status: i < running ? "completed" : i === running ? "running" : "pending" })),
    },
  }
}

function setWorkflowStage(ctx: ScenarioContext, running: number): void {
  ctx.backend.workflowState.set("hysec_1", workflowState(running))
  ctx.backend.setExtensionState("hysec_1", "hya/workflow", workflowState(running))
}

export default [
  defineScenario({
    name: "subagents",
    description: "A lead session with two subagents and an inbox. /subagents opens the panes; actions add a member, finish one, and deliver mail.",
    bundles: ["hya/basic-tui-components", "hya/multi-agent", "hya/agent-channels"],
    seed: {
      sessions: [
        session("hysec_lead", "Lead"),
        session("hysec_scout", "Scout", { agent: "hya-scout", parent: "hysec_lead" }),
        session("hysec_review", "Reviewer", { agent: "hya-review", parent: "hysec_lead" }),
      ],
      messages: {
        hysec_lead: [said("m1", "ROLE_USER", "Split the loader work between a scout and a reviewer"), said("m2", "ROLE_ASSISTANT", "Started scout-1 and review-1.")],
        hysec_scout: [said("s1", "ROLE_ASSISTANT", "Reading crates/hya-bundle/src/loader.rs", "hya-scout")],
        hysec_review: [said("r1", "ROLE_ASSISTANT", "Waiting for the diff.", "hya-review")],
      },
    },
    mocks: {
      "hya/multi-agent": { state: { hysec_lead: multiAgentState(members) } },
      "hya/agent-channels": { state: { hysec_lead: channelsState(inbox, 0) } },
    },
    actions: {
      "Add a member": (ctx) => {
        ctx.backend.sessions.push(session("hysec_docs", "Docs", { agent: "hya-docs", parent: "hysec_lead" }))
        ctx.backend.messages.set("hysec_docs", [said("d1", "ROLE_ASSISTANT", "Updating docs/extend/bundles.md", "hya-docs")])
        setMembers(ctx, [...currentMembers(ctx), { member: "mem_3", child: "hysec_docs", subagent_type: "hya-docs", description: "Document the loader", depth: 0, status: "running", summary: "Editing docs", handle: "docs-1" }])
      },
      "Finish the scout": (ctx) => setMembers(ctx, currentMembers(ctx).map((m) => m.handle === "scout-1" ? { ...m, status: "completed", summary: "Mapped the loader: 3 entry points" } : m)),
      "Deliver mail": (ctx) => ctx.backend.setExtensionState("hysec_lead", "hya/agent-channels", channelsState([...inbox, { from: "scout-1", body: "Found the cache bug" }], 0)),
    },
  }),

  defineScenario({
    name: "workflow-running",
    description: "A plan-impl-review workflow mid-run. /workflow opens its pane; the timeline moves through the stages.",
    bundles: ["hya/basic-tui-components", "hya/workflow"],
    seed: {
      sessions: [session("hysec_1", "Workflow run")],
      workflows: [{ name: "plan-impl-review", description: "Plan, implement, and review a change" }, { name: "hotfix", description: "Patch, test, and ship" }],
      workflowState: { hysec_1: workflowState(1) },
    },
    mocks: { "hya/workflow": { state: { hysec_1: workflowState(1) } } },
    actions: {
      "Fail the workflow list (500)": (ctx) => ctx.failRoute("/bundles/hya%2Fworkflow/api/workflows", 500, 1),
    },
    timeline: stages.slice(1).map((title, i) => ({ label: `${title} stage done`, delayMs: 2_000, run: (ctx: ScenarioContext) => setWorkflowStage(ctx, i + 2) })),
  }),

  defineScenario({
    name: "plan",
    description: "A planning session: the PLAN status badge, plan tool cards, and a prompt that ends plan mode.",
    bundles: ["hya/basic-tui-components", "hya/plan"],
    seed: {
      sessions: [session("hysec_1", "Plan the loader change", { agent: "hya-plan" })],
      messages: { hysec_1: [said("m1", "ROLE_USER", "Plan the bundle loader change"), said("m2", "ROLE_ASSISTANT", "1. Read the loader\n2. Move the cache\n3. Test", "hya-plan")] },
    },
    async onPrompt(ctx) {
      await ctx.toolCall("plan_exit", {}, { runMs: 300, output: { output: "User approved switching to build agent." } })
      await ctx.streamReply("Leaving plan mode.")
    },
  }),

  defineScenario({
    name: "agent-channels",
    description: "Channel mail between agents: the unread badge and send/report cards. Actions deliver mail and mark it read.",
    bundles: ["hya/basic-tui-components", "hya/agent-channels", "hya/multi-agent"],
    seed: {
      sessions: [session("hysec_1", "Channel lead")],
      messages: {
        hysec_1: [{
          id: "m1", role: "ROLE_ASSISTANT", agent: "hya-main", model: "fake/model", finish: "FINISH_REASON_STOP",
          parts: [
            { id: "m1_send", toolCall: { tool: "send", state: "TOOL_EXECUTION_STATE_OK", inputJson: JSON.stringify({ channel: "#loader", body: "Scout: map the loader" }), outputJson: JSON.stringify({ output: "sent" }) } },
            { id: "m1_report", toolCall: { tool: "report", state: "TOOL_EXECUTION_STATE_OK", inputJson: JSON.stringify({ outcome: "done", result: "Loader mapped" }), outputJson: JSON.stringify({ output: "recorded" }) } },
          ],
        }],
      },
    },
    mocks: { "hya/agent-channels": { state: { hysec_1: channelsState(inbox, 0) } } },
    actions: {
      "Deliver mail": (ctx) => ctx.backend.setExtensionState("hysec_1", "hya/agent-channels", channelsState([...inbox, { from: "review-1", body: "Approved" }], 0)),
      "Mark all read": (ctx) => ctx.backend.setExtensionState("hysec_1", "hya/agent-channels", channelsState(inbox, inbox.length)),
    },
  }),
]
