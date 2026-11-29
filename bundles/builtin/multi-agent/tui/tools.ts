import {
  asRecord, unwrapToolOutput,
  type ExtensionContext, type RenderNode, type ToolCallInput, type ToolCardPresentation, type TuiExtensionApi,
} from "@hya/tui-sdk";

function text(value: unknown): string | undefined {
  return typeof value === "string" ? value : undefined;
}

function preview(raw: string, max: number): string {
  const single = raw.replace(/\s+/g, " ").trim();
  return single.length <= max ? single : `${single.slice(0, max - 1)}…`;
}

function taskCard(call: ToolCallInput, context: ExtensionContext): ToolCardPresentation {
  const input = asRecord(call.input);
  const output = asRecord(call.output);
  const metadata = asRecord(output.metadata);
  const batch = Array.isArray(input.tasks) ? input.tasks : input.members;
  const specs = Array.isArray(batch) ? batch.map(asRecord) : [];
  const outcomes = Array.isArray(metadata.members) ? metadata.members.map(asRecord) : [];
  const agent = text((specs[0] ?? input).subagent_type) || text(metadata.subagent_type) || "hya-task";
  const description = text((specs[0] ?? input).description) ?? text(output.title) ?? "";
  const count = Math.max(specs.length, outcomes.length);
  const children: RenderNode[] = [];
  for (let index = 0; call.status !== "error" && index < (count || 1); index++) {
    const spec = count ? specs[index] ?? {} : input;
    const outcome = count ? outcomes[index] ?? {} : metadata;
    const child = text(outcome.sessionId) || text(outcome.session) || (!count ? text(output.child_session_id) : undefined);
    const handle = text(outcome.handle) || text(outcome.member);
    const label = handle || (count ? text(outcome.subagent_type) || text(spec.subagent_type) || "hya-task" : agent);
    const detail = count ? text(outcome.description) ?? text(spec.description) : description;
    const session = child ? context.sessions?.items.find((row) => row.id === child) : undefined;
    const reported = count ? text(outcome.status) : undefined;
    const status = reported === "completed" ? "done" : reported === "error" ? "failed"
      : reported ?? (session ? session.busy ? "running" : "idle" : call.status === "completed" ? "done" : call.status === "pending" ? "starting" : call.status);
    const badge = session?.waiting ? "waiting for approval or an answer" : status;
    const color = session?.waiting || status === "cancelled" ? "warning" : status === "running" ? "activity"
      : status === "done" ? "success" : status === "failed" ? "error" : "muted";
    const summary = count ? text(outcome.summary) : undefined;
    const action = child ? { name: "open-child", data: child } : undefined;
    children.push(
      { kind: "text", text: [label, detail].filter(Boolean).join(" · "), ...(action ? { action } : {}) },
      { kind: "text", text: summary ? `${badge}  ↳ ${summary}` : badge, style: { color } },
    );
    if (action) children.push({ kind: "text", text: `click to view · /open ${child}`, action });
  }
  return {
    summary: [agent, description, specs.length > 1 ? `${specs.length} members` : ""].filter(Boolean).join(" · "),
    expandedByDefault: true,
    body: { kind: "column", children },
  };
}

function reportCard(call: ToolCallInput): ToolCardPresentation {
  const args = asRecord(call.input);
  const outcome = typeof args.outcome === "string" ? args.outcome.toLowerCase() : "done";
  const lines: RenderNode[] = [];
  if (typeof args.result === "string" && args.result) {
    lines.push({ kind: "text", text: preview(args.result, 200) });
  }
  return {
    summary: `report · ${outcome}`,
    statusChip: outcome,
    expandedByDefault: true,
    body: { kind: "column", children: lines },
  };
}

export function registerToolCards(api: TuiExtensionApi): void {
  api.registerToolRenderer({
    id: "task-card",
    tools: ["task", "multi-agent__task"],
    render: (call, { context }) => taskCard(call, context),
    onAction: ({ name, data }) => {
      if (name === "open-child" && typeof data === "string") {
        return { commands: [{ command: "session.open", id: data, exact: true }] };
      }
    },
  });
  api.registerToolRenderer({
    id: "report-card",
    tools: ["report", "multi-agent__report"],
    priority: 10,
    render: reportCard,
  });
  api.registerToolRenderer({
    id: "member-tools",
    tools: ["list_agents", "search_agent", "archive", "wait", "multi-agent__list_agents", "multi-agent__search_agent", "multi-agent__archive", "multi-agent__wait"],
    render: (call) => {
      const detail = unwrapToolOutput(call.output);
      const output = text(detail) ?? (detail === undefined ? undefined : JSON.stringify(detail, null, 2));
      return {
        summary: call.summary,
        ...(output ? { body: { kind: "text", text: output.slice(0, 2048) } } : {}),
      };
    },
  });
}
