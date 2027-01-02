import { COMPACTION_PLAN_REQUEST_TAG as req, COMPACTION_PLAN_RESPONSE_TAG as reply } from "./engine.gen";
import { check, DecisionStream, Fields, packed, proto, string, text, variant } from "./engine";
import type { BusStream } from "./process";

function window(data: Uint8Array) {
  const w = new Fields(data);
  return {
    effective_tokens: w.number(1), physical_tokens: w.has(2) ? w.number(2) : undefined,
    accounting: variant(w.number(3) + 1, ["auto", "provider", "estimate"]),
    usage_reporting: !!w.number(4),
    reasoning_replay: variant(w.number(5) + 1, ["none", "provider_data", "signed_current_turn", "reasoning_content", "google_thought"]),
    sends_tool_images: !!w.number(6),
  };
}

export function decideInput(payload: Uint8Array) {
  const d = new Fields(payload);
  return { model: d.text(1), window: window(d.bytes(2)), used: d.long(3),
    overhead_tokens: d.long(4), options_json: d.text(5) };
}

export function thresholds(compact_above: bigint, checkpoint_at?: bigint) {
  return proto([1, compact_above], [2, checkpoint_at]);
}

type Part = { part_ref: bigint; step: number } & (
  | { type: "text"; text: string }
  | { type: "tool"; name: string; input_json: string; output?: string;
      result: "pending" | "running" | "output_text" | "output_json" | "evicted" | "error" }
);

export interface FoldInput {
  trigger: "automatic" | "manual" | "model";
  model: string;
  window?: ReturnType<typeof window>;
  pressure?: { used: bigint; threshold: bigint };
  overhead_tokens: bigint;
  todo_offered: boolean;
  current_ref?: bigint;
  options_json: string;
  history: { message_ref: bigint; role: "user" | "assistant" | "system"; parts: Part[] }[];
  cuts: { cut_ref: bigint; kept_head: bigint; through_part?: bigint; retained_tokens: bigint }[];
  previous_summary?: string;
  todos: { id: string; content: string; status: string }[];
  file_facts: { file_ref: bigint; message_ref: bigint; part_ref?: bigint; access: "read" | "modified"; path: string }[];
  attempts: { cut_ref: bigint; text?: string }[];
}

export type FoldDecision =
  | "no_change"
  | { need_summary: bigint; system: string; user: string }
  | { fold: bigint; summary: "none" | "previous" | "generated" | { extract: string };
      user_refs?: bigint[]; file_refs?: bigint[] };

async function receive(io: DecisionStream): Promise<FoldInput> {
  const begin = await io.fields(req.begin);
  const pressure = begin.has(4) ? new Fields(begin.bytes(4)) : undefined;
  const input: FoldInput = {
    trigger: variant(begin.number(1), ["automatic", "manual", "model"]),
    model: begin.text(2), window: begin.has(3) ? window(begin.bytes(3)) : undefined,
    pressure: pressure && { used: pressure.long(1), threshold: pressure.long(2) },
    overhead_tokens: begin.long(5), todo_offered: !!begin.number(6),
    current_ref: begin.has(7) ? begin.long(7) : undefined, options_json: begin.text(8),
    history: [], cuts: [], todos: [], file_facts: [], attempts: [],
  };
  for (;;) {
    const [field, body] = await io.read();
    if (field === req.input_end) {
      check(body.length === 0 && input.cuts.length);
      return input;
    }
    if (field === req.previous_summary) {
      check(input.previous_summary === undefined);
      input.previous_summary = text(body);
      continue;
    }
    const m = new Fields(body);
    switch (field) {
      case req.row:
        check(!input.cuts.length);
        input.history.push({ message_ref: m.long(1), role: variant(m.number(2), ["user", "assistant", "system"]), parts: [] });
        break;
      case req.part: {
        const row = input.history.at(-1);
        check(row && !input.cuts.length);
        const info = { part_ref: m.long(1), step: m.number(2) };
        const [kind, data] = await io.read();
        if (kind === req.text) row.parts.push({ ...info, type: "text", text: text(data) });
        else {
          check(kind === req.tool);
          const tool = new Fields(data);
          const result = variant(tool.number(2), ["pending", "running", "output_text", "output_json", "evicted", "error"]);
          const input_json = await string(io, req.input_json);
          const output = result === "pending" || result === "running" ? undefined : await string(io, req.output);
          row.parts.push({ ...info, type: "tool", name: tool.text(1), result, input_json, output });
        }
        break;
      }
      case req.cut:
        input.cuts.push({ cut_ref: m.long(1), kept_head: m.long(2), through_part: m.has(3) ? m.long(3) : undefined, retained_tokens: m.long(4) });
        break;
      case req.todo:
        input.todos.push({ id: m.text(1), content: m.text(2), status: m.text(3) });
        break;
      case req.file:
        input.file_facts.push({ file_ref: m.long(1), message_ref: m.long(2), part_ref: m.has(3) ? m.long(3) : undefined,
          access: variant(m.number(4), ["read", "modified"]), path: m.text(5) });
        break;
      default: throw new Error("unexpected compaction item");
    }
  }
}

/** Accept the exact plan stream, read once, then append only the new attempt. */
export async function servePlan(stream: BusStream, plan: (i: FoldInput) => FoldDecision | Promise<FoldDecision>) {
  stream.accept();
  const io = new DecisionStream(stream);
  const input = await receive(io);
  for (;;) {
    let d: FoldDecision;
    try {
      d = await plan(input);
    } catch {
      await io.write(reply.failed, Buffer.alloc(0));
      return io.finish();
    }
    if (d === "no_change") await io.write(reply.no_change, Buffer.alloc(0));
    else if ("need_summary" in d) {
      await io.write(reply.need_summary, proto([1, d.need_summary], [2, d.system], [3, d.user]));
      await io.flush();
      const attempt = await io.fields(req.attempt);
      check(attempt.long(1) === d.need_summary && input.attempts.length < 2);
      input.attempts.push({ cut_ref: d.need_summary, text: attempt.number(2) ? await string(io, req.summary_text) : undefined });
      continue;
    } else {
      const summary = typeof d.summary === "string" ? ["none", "previous", "generated"].indexOf(d.summary) + 1 : 4;
      await io.write(reply.fold, proto([1, d.fold], [2, summary], [3, typeof d.summary === "object" ? d.summary.extract : undefined],
        [4, packed(d.user_refs)], [5, packed(d.file_refs)]));
    }
    return io.finish();
  }
}
