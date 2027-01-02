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
  tools: readonly Readonly<{ name: string; description: string; input_schema_json: string; output_schema_json?: string }>[];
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
  for (const tool of tools) Object.freeze(tool);
  return { system, tools: Object.freeze(tools) };
}

async function bodies(io: DecisionStream, count: number, end: number) {
  const bodies: Part[][] = [];
  let parts: Part[] | undefined;
  for (;;) {
    const [field, data] = await io.read();
    if (field === end) {
      check(!data.length && bodies.length === count);
      for (const body of bodies) {
        for (const part of body) Object.freeze(part);
        Object.freeze(body);
      }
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

interface Snapshot {
  group: Prompt;
  messages: Part[][];
}

async function receive(io: DecisionStream, take: (id: string) => Snapshot | undefined) {
  const begin = await io.fields(request.begin);
  const sync = new Fields(begin.bytes(8));
  const target = Buffer.from(sync.bytes(1));
  const base = Buffer.from(sync.bytes(2));
  const keep = sync.number(3);
  const replace = sync.long(4) !== 0n;
  check(target.length === 16 && keep <= begin.number(7) &&
    (keep ? base.length === 16 && !base.equals(target) : !sync.has(2) && replace));
  const previous = keep ? take(base.toString("hex")) : undefined;
  let group = replace ? await prompt(io, begin.number(5)) : previous?.group;
  const refs = new Set<bigint>();
  function reference(id: bigint) {
    check(id && !refs.has(id));
    refs.add(id);
    return id;
  }
  const units: Unit[] = [];
  let count = 0;
  for (let i = 0; i < begin.number(6); i++) {
    const info = await io.fields(request.unit);
    const n = info.number(5);
    check(n);
    const unit: Unit = {
      unit_ref: reference(info.long(1)), required: !!info.number(3), estimated_tokens: info.number(4),
      kind: variant(info.number(2), ["summary", "history_turn", "active_turn", "notice"]), messages: [],
    };
    for (let j = 0; j < n; j++) {
      const m = await io.fields(request.layout);
      unit.messages.push({
        origin: variant(m.number(1), ["summary", "user", "steering", "assistant", "notice"]),
        role: variant(m.number(2), ["user", "assistant", "system"]),
        batch: m.number(3), result_refs: m.longs(4).map(reference), parts: [],
      });
    }
    count += n;
    units.push(unit);
  }
  check(count === begin.number(7));
  const suffix = await bodies(io, count - keep, request.input_end);
  let messages = suffix;
  if (previous) {
    check(previous.messages.length >= keep);
    messages = previous.messages;
    messages.length = keep;
  } else if (keep) {
    await io.write(reply.need_base, proto([1, target]));
    await io.flush();
    group ??= await prompt(io, begin.number(5));
    messages = await bodies(io, keep, request.repair_end);
  }
  if (keep) for (const body of suffix) messages.push(body);
  check(group && group.tools.length === begin.number(5));
  let i = 0;
  for (const unit of units) for (const message of unit.messages) {
    message.parts = messages[i++];
    let results = 0;
    for (const part of message.parts) if (part.type === "tool" && part.output_text !== undefined) results++;
    check(results === message.result_refs.length);
  }
  const input = { model: begin.text(1), max_context: begin.has(2) ? begin.number(2) : undefined,
    overhead_tokens: begin.number(3), reserved_output_tokens: begin.has(4) ? begin.number(4) : undefined,
    ...group, units };
  return { input, snapshot: { group, messages }, target, limit: sync.long(5) };
}

type Builder = (input: ContextInput) => ContextPlan | Promise<ContextPlan>;

// Charge the UTF-16 representation and per-object storage. This is an
// input budget, independent of the process heap and garbage collector.
function charge({group, messages}: Snapshot) {
  let bytes = 256 + group.system.length * 2;
  const add = (entry: object) => {
    bytes += 256;
    for (const value of Object.values(entry)) {
      if (typeof value === "string") bytes += value.length * 2;
    }
  };
  for (const tool of group.tools) add(tool);
  for (const parts of messages) {
    bytes += 64;
    for (const part of parts) add(part);
  }
  return bytes;
}

/** Share one instance among the stream handlers of this service only. */
export class ContextService {
  readonly #entries = new Map<string, { snapshot: Snapshot; bytes: number; until: number }>();
  #total = 0;
  #timer?: ReturnType<typeof setTimeout>;

  #take(key: string) {
    const entry = this.#entries.get(key);
    if (!entry) return;
    this.#entries.delete(key);
    this.#total -= entry.bytes;
    if (!this.#entries.size) {
      clearTimeout(this.#timer);
      this.#timer = undefined;
    }
    if (entry.until > performance.now()) return entry.snapshot;
  }

  #expire() {
    this.#timer = undefined;
    for (const [key, entry] of this.#entries) {
      const delay = entry.until - performance.now();
      if (delay > 0) {
        this.#timer = setTimeout(() => this.#expire(), Math.ceil(delay));
        this.#timer.unref();
        return;
      }
      this.#take(key);
    }
  }

  #retain(target: Buffer, snapshot: Snapshot, limit: bigint) {
    if (!limit) return false;
    const bytes = charge(snapshot);
    if (bytes > limit) return false;
    for (const key of this.#entries.keys()) {
      if (this.#total + bytes <= limit) break;
      this.#take(key);
    }
    this.#entries.set(target.toString("hex"), { snapshot, bytes, until: performance.now() + 60_000 });
    this.#total += bytes;
    if (!this.#timer) this.#expire();
    return true;
  }

  /** Call from streamOpen after checking the exact pure engine.context/build spec. */
  async serve(stream: BusStream, build: Builder) {
    stream.accept();
    const io = new DecisionStream(stream);
    const { input, snapshot, target, limit } = await receive(io, id => this.#take(id));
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
    const retained = this.#retain(target, snapshot, limit);
    await io.write(reply.result, proto([1, plan === "preserve" ? 1 : 2], [2, target], [3, retained]));
    await io.finish();
  }
}
