import { CONTEXT_BUILD_REQUEST_TAG as request, CONTEXT_BUILD_RESPONSE_TAG as reply } from "./engine.gen";
import { check, DecisionStream, Fields, proto, text } from "./engine";
import type { BusStream } from "./process";

export type Part =
  | { type: "text" | "reasoning"; text: string }
  | { type: "media"; media_type: string; filename?: string; data: string }
  | { type: "tool"; name: string; state: "pending" | "running" | "completed" | "error";
      input_json: string; error_value_json?: string; time_ms?: bigint;
      output_text?: string; output_json?: string; error?: string };

type Layout = {
  origin: "summary" | "user" | "steering" | "assistant" | "notice";
  role: "user" | "assistant" | "system";
  batch: number;
  result_refs: bigint[];
};
export interface Unit {
  unit_ref: bigint;
  kind: "summary" | "history_turn" | "active_turn" | "notice";
  required: boolean;
  estimated_tokens: number;
  messages: (Layout & { parts: readonly Part[] })[];
}

interface Prompt {
  system: string;
  tools: { name: string; description: string; input_schema_json: string; output_schema_json?: string }[];
}
export interface ContextInput extends Prompt {
  model: string;
  max_context?: number;
  overhead_tokens: number;
  reserved_output_tokens?: number;
  units: Unit[];
}

export type ContextItem =
  | { use: bigint; limits?: { result_ref: bigint; max_tokens: number }[] }
  | { inject: string; sources?: bigint[] };
export type ContextPlan = "preserve" | { compose: ContextItem[] };

function variant<T extends string>(index: number, names: readonly T[]) {
  const name = names[index - 1];
  check(name);
  return name;
}

async function string(io: DecisionStream, tag: number) {
  return text((await io.read(tag))[1]);
}

async function prompt(io: DecisionStream, count: number): Promise<Prompt> {
  const system = await string(io, request.system);
  const tools = [];
  for (let i = 0; i < count; i++) {
    const t = await io.fields(request.tool);
    tools.push({ name: t.text(1), description: t.text(2), input_schema_json: t.text(3),
      output_schema_json: t.has(4) ? t.text(4) : undefined });
  }
  return { system, tools };
}

async function bodies(io: DecisionStream, count: number, end: number) {
  const bodies: Part[][] = [];
  let parts: Part[] | undefined;
  for (;;) {
    const [field, data] = await io.read();
    if (field === end) {
      check(!data.length && bodies.length === count);
      return bodies;
    }
    if (field === request.message) {
      check(!data.length && bodies.length < count);
      bodies.push(parts = []);
      continue;
    }
    check(parts);
    switch (field) {
      case request.text:
      case request.reasoning:
        parts.push({ type: field === request.text ? "text" : "reasoning", text: text(data) });
        break;
      case request.media: {
        const m = new Fields(data);
        parts.push({ type: "media", media_type: m.text(1), filename: m.has(2) ? m.text(2) : undefined,
          data: await string(io, request.data) });
        break;
      }
      case request.call: {
        const c = new Fields(data);
        const state = variant(c.number(2), ["pending", "running", "completed", "error"]);
        const part: Extract<Part, { type: "tool" }> = {
          type: "tool", name: c.text(1), state, input_json: c.text(3),
          error_value_json: c.has(4) ? c.text(4) : undefined, time_ms: c.has(5) ? c.long(5) : undefined,
        };
        if (state === "completed") {
          const [tag, output] = await io.read();
          check(tag === request.output_text || tag === request.output_json);
          if (tag === request.output_text) part.output_text = text(output);
          else part.output_json = text(output);
        } else if (state === "error") part.error = await string(io, request.error);
        parts.push(part);
        break;
      }
      default: throw new Error("invalid context part");
    }
  }
}

async function receive(io: DecisionStream): Promise<ContextInput> {
  const begin = await io.fields(request.begin);
  const group = await prompt(io, begin.number(5));
  const units: Unit[] = [];
  let count = 0;
  for (let i = 0; i < begin.number(6); i++) {
    const info = await io.fields(request.unit);
    const n = info.number(5);
    check(n && info.long(1));
    const unit: Unit = {
      unit_ref: info.long(1), required: !!info.number(3), estimated_tokens: info.number(4),
      kind: variant(info.number(2), ["summary", "history_turn", "active_turn", "notice"]), messages: [],
    };
    for (let j = 0; j < n; j++) {
      const m = await io.fields(request.layout);
      unit.messages.push({
        origin: variant(m.number(1), ["summary", "user", "steering", "assistant", "notice"]),
        role: variant(m.number(2), ["user", "assistant", "system"]),
        batch: m.number(3), result_refs: m.longs(4), parts: [],
      });
    }
    count += n;
    units.push(unit);
  }
  check(count === begin.number(7));
  const messages = await bodies(io, count, request.input_end);
  let i = 0;
  for (const unit of units) for (const message of unit.messages) {
    message.parts = messages[i++];
    let results = 0;
    for (const part of message.parts) if (part.type === "tool" && part.output_text !== undefined) results++;
    check(results === message.result_refs.length);
  }
  return { model: begin.text(1), max_context: begin.has(2) ? begin.number(2) : undefined,
    overhead_tokens: begin.number(3), reserved_output_tokens: begin.has(4) ? begin.number(4) : undefined,
    ...group, units };
}

type Builder = (input: ContextInput) => ContextPlan | Promise<ContextPlan>;

/** Call from streamOpen after checking the exact pure engine.context/build spec. */
export async function serveContext(stream: BusStream, build: Builder) {
  stream.accept();
  const io = new DecisionStream(stream);
  const input = await receive(io);
  const plan = await build(input);
  if (plan !== "preserve") {
    for (const item of plan.compose) {
      if ("use" in item) {
        const limits = (item.limits ?? []).map(l => [2, proto([1, l.result_ref], [2, l.max_tokens])] as [number, Buffer]);
        await io.write(reply.use, proto([1, item.use], ...limits));
      } else {
        const sources = (item.sources ?? []).map(s => [2, s] as [number, bigint]);
        await io.write(reply.inject, proto([1, item.inject], ...sources));
      }
    }
  }
  await io.write(reply.result, proto([1, plan === "preserve" ? 1 : 2]));
  await io.finish();
}
