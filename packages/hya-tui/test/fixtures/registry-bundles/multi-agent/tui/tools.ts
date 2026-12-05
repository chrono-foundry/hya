import {
  asRecord, unwrapToolOutput,
  type ExtensionContext, type RenderNode, type ToolCallInput, type ToolCardPresentation, type TuiExtensionApi,
} from "@hya/tui-sdk";
import { buildSubagentRows, type MultiAgentUiState, type SubagentRow } from "./state";

function text(value: unknown): string | undefined {
  return typeof value === "string" ? value : undefined;
}

function preview(raw: string, max: number): string {
  const single = raw.replace(/\s+/g, " ").trim();
  return single.length <= max ? single : `${single.slice(0, max - 1)}…`;
}

const statusColors: Record<string, string> = { running: "activity", starting: "activity", waiting: "warning", done: "success", failed: "error", cancelled: "warning" };
const statusGlyphs: Record<string, string> = { running: "●", starting: "●", waiting: "◌", done: "✓", failed: "✗", cancelled: "!" };

/**
 * A `task` card: per subagent, its session's title (a click opens the
 * session) and, below, its status and what it reports doing (selectable text). Both follow the
 * subagent live: the renderer watches the session list and the bundle state.
 */
function taskCard(call: ToolCallInput, context: ExtensionContext, rows: readonly SubagentRow[]): ToolCardPresentation {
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
    const who = handle || (count ? text(outcome.subagent_type) || text(spec.subagent_type) || "hya-task" : agent);
    const detail = count ? text(outcome.description) ?? text(spec.description) : description;
    const session = child ? context.sessions?.items.find((item) => item.id === child) : undefined;
    const row = child ? rows.find((item) => item.sessionId === child) : undefined;
    const title = session?.title || detail || who;
    // A member's live state wins; an idle row (also what a bare session yields) yields to a final report
    // (completed, error); a launch report ("running") stands in only until the session says more.
    const reported = text(outcome.status);
    const launched = reported === "running" || reported === "starting";
    const active = row?.status && row.status !== "idle" ? row.status : undefined;
    const raw = session?.waiting ? "waiting"
      : active ?? (reported && !launched ? reported
        : session ? session.busy ? "running" : "idle"
        : row?.status ?? reported ?? (call.status === "pending" ? "starting" : call.status));
    const status = raw === "completed" ? "done" : raw === "error" ? "failed" : raw;
    const color = statusColors[status] ?? "muted";
    const badge = status === "waiting" ? "waiting for approval or an answer" : status;
    // The member's summary falls back to its task, which the title already says.
    const live = row?.summary && row.summary !== title && row.summary !== detail ? row.summary : undefined;
    const summary = live ?? (count ? text(outcome.summary) : undefined);
    const action = child ? { action: { name: "open-child", data: child } } : {};
    children.push(
      { kind: "row", children: [
        { kind: "text", text: `${statusGlyphs[status] ?? "○"} `, style: { color }, ...action },
        { kind: "text", text: title, style: { bold: true }, ...action },
        ...(who !== title ? [{ kind: "text", text: ` · ${who}`, style: { color: "muted" }, ...action } as const] : []),
        ...(child ? [{ kind: "text", text: "  open ↗", style: { color: "focus" }, ...action } as const] : []),
      ] },
      { kind: "row", children: [
        { kind: "text", text: `  ${badge}`, style: { color } },
        ...(summary ? [{ kind: "text", text: ` · ${summary}`, style: { color: "muted" } } as const] : []),
      ] },
    );
  }
  return {
    // A batch lists each task below; the header counts them.
    summary: [agent, count > 1 ? `${count} subagents` : description].filter(Boolean).join(" · "),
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

export function registerToolCards(api: TuiExtensionApi, ui: MultiAgentUiState): void {
  api.registerToolRenderer({
    id: "task-card",
    tools: ["task", "multi-agent__task"],
    watch: ["sessions", "extension_state"],
    // The bundle state, which follows each member live, not the /subagents pane's last `/members` snapshot.
    render: (call, { context }) => taskCard(call, context, buildSubagentRows(context, api.extensionState.get(), { ...ui, apiSnapshot: undefined, showArchived: true })),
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
