import { decideInput, thresholds, servePlan, type FoldInput, type FoldDecision } from "./compaction";
import { COMPACTION_DECIDE, COMPACTION_PLAN, CONTEXT_BUILD, CONTINUATION_AFTER_ROUND, CONTINUATION_AFTER_TURN, RETRY_DECIDE, MODEL_SELECT, FALLBACK_SELECT, REASONING_RESOLVE, TOOLS_SELECT } from "./engine.gen";
import { toolInput, selection, serveTools, type ToolInput, type Selection } from "./tools";
import { ContextService, type ContextInput, type ContextPlan, type Unit } from "./context";
import { check, DecisionStream, Fields, proto } from "./engine";
import { BusRpcError, ProcessBus, declareMounts, sendFrame } from "./process";

const context = new ContextService();
const bus = new ProcessBus({ defaultStreamByteCredit: WINDOW });
const mounts = declareMounts([
  { point: "engine.compaction/decide", topology: "exclusive", mode: MODE, contract: COMPACTION_DECIDE },
  ...fault === "missing plan" ? [] : [{
    point: "engine.compaction/plan", topology: "exclusive" as const, mode: MODE, supports_stream: true,
    contract: fault === "wrong plan" ? { ...COMPACTION_PLAN, schema_sha256: "aa".repeat(32) } : COMPACTION_PLAN,
  }],
  { point: "engine.context/build", topology: "exclusive", mode: MODE, supports_stream: true, contract: CONTEXT_BUILD },
  { point: "engine.test/records", topology: "exclusive", mode: MODE, supports_stream: true,
    contract: { namespace: "engine.test", operation: "records", major: 1, revision: 1, schema_sha256: "07".repeat(32) } },
  { point: "engine.model/select", topology: "exclusive", mode: MODE, contract: MODEL_SELECT },
  { point: "engine.fallback/select", topology: "exclusive", mode: MODE, contract: FALLBACK_SELECT },
  { point: "engine.tools/select", topology: "exclusive", mode: MODE, supports_stream: fault !== "unary tools", contract: TOOLS_SELECT },
  { point: "engine.reasoning/resolve", topology: "exclusive", mode: MODE, contract: REASONING_RESOLVE },
  { point: "engine.continuation/after_round", topology: "exclusive", mode: MODE,
    contract: fault === "wrong round" ? { ...CONTINUATION_AFTER_ROUND, schema_sha256: "aa".repeat(32) } : CONTINUATION_AFTER_ROUND },
  ...fault === "missing turn" ? [] : [{
    point: "engine.continuation/after_turn", topology: "exclusive" as const, mode: MODE, contract: CONTINUATION_AFTER_TURN,
  }],
  { point: "engine.retry/decide", topology: "exclusive", mode: MODE, contract: RETRY_DECIDE },
]);

// All RetryRequest fields are varints. Reject any other tag, wire type or duplicate.
function retryFields(input: Uint8Array) {
  const fields = new Map<number, number>();
  let i = 0;
  while (i < input.length) {
    const tag = input[i++];
    const key = tag >>> 3;
    if (tag & 7 || key < 1 || key > 9 || fields.has(key)) throw BusRpcError.fromBusStatus(3, "bad field");
    let value = 0, shift = 0, byte: number;
    do {
      if (i >= input.length || shift > 49) throw BusRpcError.fromBusStatus(3, "bad integer");
      byte = input[i++];
      value += (byte & 127) * 2 ** shift;
      shift += 7;
    } while (byte & 128);
    fields.set(key, value);
  }
  return fields;
}

function first(unit: Unit) {
  const part = unit.messages[0].parts[0];
  return part?.type === "text" ? part.text : "";
}

function echo(input: ContextInput) {
  const tools = input.tools.map(t => [t.name, t.description, t.input_schema_json, t.output_schema_json]);
  const units = input.units.map(u => [u.unit_ref,
    ["", "summary", "history_turn", "active_turn", "notice"].indexOf(u.kind), u.required, u.estimated_tokens,
    u.messages.map(m => {
      check(Object.isFrozen(m.parts) && m.parts.every(Object.isFrozen));
      return [["", "summary", "user", "steering", "assistant", "notice"].indexOf(m.origin),
        ["", "user", "assistant", "system"].indexOf(m.role), m.batch, m.result_refs,
        m.parts.map(p => {
          if (p.type === "media") return ["media", p.media_type, p.filename, p.data];
          if (p.type !== "tool") return [p.type, p.text];
          const output = p.error !== undefined ? ["error", p.error] : p.output_json !== undefined ?
            ["json", p.output_json] : p.output_text !== undefined ? ["text", p.output_text] : null;
          return ["tool", p.name, ["", "pending", "running", "completed", "error"].indexOf(p.state),
            p.input_json, p.error_value_json, p.time_ms, output];
        })];
    })]);
  check(Object.isFrozen(input.tools) && input.tools.every(Object.isFrozen));
  return JSON.stringify([input.model, input.max_context, input.overhead_tokens, input.reserved_output_tokens,
    input.system, tools, units], (_, value) => typeof value === "bigint" ? Number(value) : value);
}

async function build(input: ContextInput): Promise<ContextPlan> {
  const active = input.units.at(-1)!;
  check(active.kind === "active_turn" && active.required && input.model && input.units.every(u => u.estimated_tokens));
  const keep = (unit: Unit) => ({ use: unit.unit_ref });
  const own = keep(active);
  const [a, b] = input.units;
  switch (first(active)) {
    case "echo context": return { compose: [{ inject: echo(input) }, own] };
    case "find lime": {
      const [x, y] = first(a) === "lime" ? [a, b] : [b, a];
      return { compose: [keep(x), keep(y), {inject: "combined", sources: [a.unit_ref,b.unit_ref]}, {inject:"local"}, own] };
    }
    case "check media":
      check(active.messages[0].parts.some(p => p.type === "media" && p.media_type === "image/png" &&
        p.filename === "sample.png" && p.data.endsWith("iVBORw0KGgpwMjc=")));
      return { compose: [{inject:"media received"}, own] };
    case "verify large": {
      const large = first(a);
      check(large.length === 17000001 && large.endsWith("終") && !/[^x]/.test(large.slice(0, -1)));
      return { compose: [{inject:"large received",sources: [a.unit_ref]}, own] };
    }
    case "check tools":
      check(input.system && input.tools.length && input.tools.every(t => t.name && JSON.parse(t.input_schema_json)));
      if (active.messages.length === 1) return "preserve";
      check(active.messages.some(m => m.parts.some(p => p.type === "tool" && p.name === "missing" &&
        p.input_json === '{"n":1}' && p.error)));
      return { compose: [{inject:"tool received"}, own] };
    case "bad ref": return { compose: [{use:0n}] };
    case "duplicate": return { compose: [own,own] };
    case "omit": return { compose: [] };
    case "fail build": throw new Error("private diagnostic");
    case "note": return { compose: [{inject:"extra"}, own] };
    case "block":
      await Bun.write(MARKER,"started");
      await Bun.sleep(500);
      return "preserve";
    default: return "preserve";
  }
}

// Bypass the SDK only to exercise malformed peer replies.
async function malformed(stream: import("./process").BusStream) {
  stream.accept();
  const io = new DecisionStream(stream);
  const begin = await io.fields(1);
  const sync = new Fields(begin.bytes(8));
  const target = sync.bytes(1);
  while ((await io.read())[0] !== 15) {}
  const result = proto([1, 1], [2, target], [3, true]);
  if (fault === "wrong target") {
    await io.write(3, proto([1, 1], [2, new Uint8Array(16)]));
  } else if (fault === "double terminal") {
    await io.write(3, result);
    await io.write(3, result);
  } else if (fault === "no base") {
    await io.write(5, proto([1, target]));
    await io.write(3, result);
  } else if (!sync.has(2)) {
    await io.write(3, result);
  } else {
    check(sync.number(3) === 1 && !sync.number(4));
    await io.write(5, proto([1, fault === "wrong repair" ? new Uint8Array(16) : target]));
    if (fault === "early result") await io.write(3, result);
    await io.flush();
    await io.read(2);
    for (let i = 0; i < begin.number(5); i++) await io.read(3);
    await io.read(6);
    check((await io.read(7))[1].toString() === fault);
    await io.read(16);
    if (fault === "double repair") await io.write(5, proto([1, target]));
    if (fault !== "early result") await io.write(3, result);
  }
  await io.finish();
}

function foldOptions(json: string) {
  const options = JSON.parse(json);
  check(Object.keys(options).every(k => ["mode", "prefix"].includes(k)));
  return options;
}

async function plan(i: FoldInput): Promise<FoldDecision> {
  const { mode, prefix = "excerpt" } = foldOptions(i.options_json);
  const row = i.history.find(row => row.role === "user")!;
  const part = row.parts[0];
  check(part.type === "text" && i.history.every(row => row.parts.every(p => p.type !== "text" || p.text !== "private")));
  const text = part.text;
  const initial = i.cuts[0], last = i.cuts.at(-1)!;
  let cut = initial;
  const users = [row.message_ref];
  let summary: Extract<FoldDecision, { fold: bigint }>["summary"] = "none";
  const ask = (need_summary: bigint) => ({ need_summary, system: "handoff",
    user: mode === "large-prompt" ? "x".repeat(900000) : "authorized" });
  if (!i.attempts.length && ["once", "twice", "paid-fail", "paid-none", "repeat", "large-prompt", "model-request"].includes(mode))
    return ask(initial.cut_ref);
  switch (mode) {
    case "fail": case "paid-fail": throw new Error("private diagnostic");
    case "invalid": return { fold: 0n, summary };
    case "dup": users.push(row.message_ref); break;
    case "paid-none": case "none": return "no_change";
    case "repeat": return ask(initial.cut_ref);
    case "benchmark":
      if (!i.attempts.length) return { need_summary: cut.cut_ref, system: prefix[0], user: prefix[1] };
      check(i.attempts[0].text === "paid");
      summary = "generated";
      break;
    case "once": case "twice": case "large-prompt":
      if (mode === "twice" && i.attempts.length === 1 && !i.attempts[0].text) return ask(last.cut_ref);
      check(i.attempts.at(-1)?.text === "paid");
      if (mode === "twice") cut = last;
      summary = "generated";
      break;
    case "previous":
      if (!i.previous_summary) { summary = { extract: "before" }; break; }
      check(i.previous_summary === "before");
      summary = "previous";
      break;
    case "block":
      await Bun.write(MARKER, "started");
      await Bun.sleep(1000);
      break;
    case "multi": {
      const rows = i.history.filter(r => r.role === "user");
      check(rows.length === 2 && rows.every((r,k) => r.parts.length === 1 && r.parts[0].type === "text" &&
        r.parts[0].text === (k ? "y" : "x").repeat(8500000) + "終"));
      summary = { extract: "multi" };
      break;
    }
    case "large":
      check(text.length === 17000001 && text.endsWith("終") && !/[^x]/.test(text.slice(0, -1)));
      summary = { extract: "large" };
      break;
    case "long-output": summary = { extract: "壹".repeat(400000) }; break;
    default:
      if (i.trigger !== "model") summary = { extract: `${prefix} ${text} </summary>` };
  }
  return { fold: cut.cut_ref, summary, user_refs: users,
    file_refs: i.file_facts.filter(f => f.message_ref < cut.kept_head).map(f => f.file_ref) };
}

async function badFold(stream: import("./process").BusStream) {
  stream.accept();
  const io = new DecisionStream(stream);
  let cut = 0n;
  for (;;) {
    const [field, data] = await io.read();
    if (field === 8 && !cut) cut = new Fields(data).long(1);
    if (field === 12) break;
  }
  const fold = proto([1, cut], [2, 1]);
  if (fault === "missing terminal") {
    await io.write(2, proto([1, cut], [2, "handoff"], [3, "authorized"]));
    await io.flush();
    await io.read(13);
    await io.read(14);
  } else {
    await io.write(3, fold);
    await io.write(fault === "double fold" ? 3 : 2, fold);
  }
  await io.finish();
}

function select(i: ToolInput, stream: boolean): Selection {
  const c = i.candidates;
  check(c.length);
  switch (i.model) {
    case "edge": {
      const [item] = c;
      check(c.length === 1 && BigInt(Buffer.byteLength(item.description)) === item.estimated_tokens);
      check(item.description.startsWith("edge") && item.description.endsWith("尾"));
      return stream ? [item.tool_ref] : [];
    }
    case "small":
    case "bulk": {
      const size = i.model === "small" ? 0 : 1600;
      check(stream === !!size && i.provider === "p" && i.agent === "a" && i.depth === 2 &&
        i.interactive && i.actions && i.code_mode === "shared" && i.window_tokens === (1n << 64n) - 1n);
      check(c.length === 512 && c.every((v,j) => v.tool_ref === 123 + j && v.name === "tool_" + j &&
        v.estimated_tokens === BigInt(j + 10) && Buffer.byteLength(v.description) === size &&
        (!size || v.description.endsWith("尾"))));
      return c.map(v => v.tool_ref).reverse();
    }
    case "b": return c.filter(v => v.name === "read" || v.name === "grep").map(v => v.tool_ref);
    case "bad": return [c[0].tool_ref, c[0].tool_ref];
    case "empty": return [];
    case "zero": return [0];
    case "unknown": return [4294967295];
    case "fail": throw BusRpcError.fromBusStatus(13, "private diagnostic");
    case "preserve": return "preserve";
    default: return c.filter(v => v.name === "read").map(v => v.tool_ref);
  }
}

await bus.serve({
  async streamOpen(stream, p) {
    if (p.session || p.stack_cursor != null || p.host_capability || p.mount_point || p.metadata != null)
      throw BusRpcError.fromBusStatus(7, "unexpected scope");
    if (p.exact?.schema_sha256 === TOOLS_SELECT.schema_sha256)
      return serveTools(stream, i => select(i, true));
    if (p.exact?.schema_sha256 === COMPACTION_PLAN.schema_sha256)
      return fault ? badFold(stream) : servePlan(stream, plan);
    if (fault && p.exact?.schema_sha256 === CONTEXT_BUILD.schema_sha256) return malformed(stream);
    if (p.exact?.schema_sha256 === CONTEXT_BUILD.schema_sha256) return context.serve(stream, async (input) => {
      const command = first(input.units.at(-1)!);
      if (command === "early end") {
        await stream.end();
        return "preserve";
      }
      return build(input);
    });
    if (p.exact?.schema_sha256 !== "07".repeat(32)) throw BusRpcError.fromBusStatus(7, "wrong contract");
    stream.accept();
    let seq = 0;
    const held: string[] = [];
    for await (const frame of stream) {
      if (frame.seq !== ++seq || frame.payload_base64 == null) throw Error("bad frame");
      const data = frame.payload_base64;
      if (held.length || data.startsWith("/gUAAABmcmFt")) {
        if (!held.length) {
          const first = Buffer.from(data, "base64");
          if (first.length !== 65536 || first[10] !== 1 || first[15] !== 2 || first[65534] !== 3)
            throw Error("expected packed items and a split header");
        }
        held.push(data);
        const tail = Buffer.from(data, "base64").subarray(-5);
        if (tail.equals(Buffer.from([255, 0, 0, 0, 0]))) {
          for (const payload_base64 of held) await stream.sendFrame(undefined, { payload_base64 });
          return await stream.end();
        }
        continue;
      }
      if (data === btoa("early")) return await stream.end();
      if (data === btoa("delay")) await Bun.sleep(200);
      if (data === btoa("wrong-seq")) {
        sendFrame({ jsonrpc: "2.0", method: "bus/stream_frame", params: { stream_id: stream.streamId, seq: 2, payload_base64: data } });
        return await stream.end();
      }
      await stream.sendFrame(undefined, { payload_base64: data });
    }
    await stream.end();
  },
  invoke: async (p) => {
    if (p.session || p.stack_cursor != null || p.host_capability || p.mount_point)
      throw BusRpcError.fromBusStatus(7, "unexpected scope");
    if (p.exact?.schema_sha256 === TOOLS_SELECT.schema_sha256) {
      const input = toolInput(Buffer.from(p.payload_base64!, "base64"));
      if (fault === "unary tools") await Bun.write(MARKER, input.model);
      const reply = input.model === "missing" ? Buffer.alloc(0) : selection(select(input, false));
      return { payload_base64: reply.toString("base64") };
    }
    const round = p.exact?.schema_sha256 === CONTINUATION_AFTER_ROUND.schema_sha256;
    if (round || p.exact?.schema_sha256 === CONTINUATION_AFTER_TURN.schema_sha256) {
      const r = new Fields(Buffer.from(p.payload_base64!, "base64")), c = new Fields(r.bytes(1));
      const model = c.text(5), signal = c.number(2);
      check(c.text(4) && model && c.text(6) && c.number(1) && c.number(3));
      if ((model === "tail" && signal === 5) || model === "late-round" || model === "late-turn")
        check(c.text(8) === "Now let me check the tests.");
      else check(!c.has(8));
      const stage = round ? "round" : "turn";
      if (model === "late-" + stage) {
        await Bun.write(MARKER, stage);
        await Bun.sleep(750);
      }
      if (model === "fail-" + stage) throw BusRpcError.fromBusStatus(13, "private diagnostic");
      let action: number;
      if (round) {
        check(r.number(4) + r.number(5) === 2 && r.number(5) && c.number(3) !== 4);
        check(signal > 0 && signal < 6 && (signal === 2) === (c.number(1) === 2));
        action = r.number(4) ? 1 : 2;
      } else {
        const allowed = r.longs(8).map(Number);
        check(allowed.length === 2 && allowed[1] === 1 && allowed[0] >= 2 && allowed[0] <= 4);
        action = model === "wrong-turn" ? 4 : allowed[0];
        if (model === "tail" && r.number(2) && r.number(5)) action = 1;
      }
      if (model === "exit" || model === "private" || model === "late-turn" && round) action = 1;
      if (model === "zero-" + stage) action = 0;
      if (model === "unknown-" + stage) action = 42;
      return { payload_base64: proto([1, action]).toString("base64") };
    }
    if (p.exact?.schema_sha256 === REASONING_RESOLVE.schema_sha256) {
      const req = new Fields(Buffer.from(p.payload_base64!, "base64")), model = req.text(2);
      check(req.text(1) && req.text(3) && req.number(4) && req.number(5) && req.number(11) && req.list(10).length);
      if (model === "levels") {
        const names = (key: number) => req.list(key).map(v => Buffer.from(v).toString()).join(",");
        check(names(7) === "none,low,medium" && names(8) === "minimal" && !names(9) && names(10) === "none,minimal,low,medium");
        check(req.number(4) === 1 && req.number(5) === 3 && req.text(6) === "medium");
      }
      if (model === "fail") throw BusRpcError.fromBusStatus(13, "private diagnostic");
      const levels = new Map([["off","none"],["alias","med"],["bad","high"],["default","default"]]);
      const result = model === "omit" ? proto([2,Buffer.alloc(0)]) : model === "empty" ? Buffer.alloc(0) : proto([1,levels.get(model) ?? "low"]);
      return { payload_base64: result.toString("base64") };
    }
    if (p.exact?.schema_sha256 === MODEL_SELECT.schema_sha256) {
      const req = new Fields(Buffer.from(p.payload_base64!, "base64"));
      const role = req.text(2), [a,b] = req.list(4).map(m => new Fields(m));
      check(a && b && Buffer.from(a.bytes(1)).equals(req.bytes(5)) && b.bytes(1).length === 16);
      if (role === "review") {
        check(b.text(2) === "fake" && b.text(3) === "b" && b.number(5) === 1 && b.number(6) === 200000);
        check(!b.has(7) && !b.has(8) && new Fields(b.bytes(13)).double(3) === 0.125);
      }
      if (role === "errmodel") throw BusRpcError.fromBusStatus(13, "private diagnostic");
      return { payload_base64: role === "invalidmodel" ? "" : proto([1,b.bytes(1)]).toString("base64") };
    }
    if (p.exact?.schema_sha256 === FALLBACK_SELECT.schema_sha256) {
      const req = new Fields(Buffer.from(p.payload_base64!, "base64"));
      const role = req.text(2), tried = req.list(4), available = req.list(5);
      check(tried.length && available.length && available.length === req.number(8));
      if (role === "review") check(req.number(6) === 3 && req.number(7) === 503);
      if (role === "errfallback") throw BusRpcError.fromBusStatus(13, "private diagnostic");
      const target = new Fields(role === "invalidfallback" ? tried[0] : available.at(-1)!);
      const result = role === "stop" ? proto([1, Buffer.alloc(0)]) : proto([2,target.bytes(1)]);
      return { payload_base64: result.toString("base64") };
    }
    if (p.exact?.schema_sha256 === COMPACTION_DECIDE.schema_sha256) {
      const input = decideInput(Buffer.from(p.payload_base64!, "base64"));
      check(input.model && input.used >= input.overhead_tokens);
      const { mode } = foldOptions(input.options_json);
      if (mode === "fail-decide") throw BusRpcError.fromBusStatus(13, "private diagnostic");
      const window = BigInt(input.window.effective_tokens);
      if (mode === "benchmark") return { payload_base64: thresholds(window * 4n / 5n, (window * 3n + 4n) / 5n).toString("base64") };
      const limit = mode === "zero" ? 0n : window * 7n / 10n;
      return { payload_base64: mode === "bad-decide" ? "" : thresholds(limit).toString("base64") };
    }
    if (p.exact?.schema_sha256 !== RETRY_DECIDE.schema_sha256) throw BusRpcError.fromBusStatus(7, "wrong contract");
    const r = retryFields(Buffer.from(p.payload_base64!, "base64"));
    const reply = (...bytes: number[]) => ({ payload_base64: Buffer.from(bytes).toString("base64") });
    if (r.get(1) === 2 && r.get(2) === 2 && !r.has(3) && !r.has(5)) return reply(18, 2, 8, 0);
    if (r.get(1) !== 1 || r.get(2) !== 1 || r.get(8) !== 60000 || !r.has(6)) throw BusRpcError.fromBusStatus(3, "bad input");
    switch (r.get(3)) {
      case 429: if (r.get(4) === 15000 && !r.has(9)) return reply(18, 2, 8, 0); break;
      case 500: return reply();
      case 501: return reply(18, 0);
      case 502: throw BusRpcError.fromBusStatus(7, "denied");
      case 503: throw BusRpcError.fromBusStatus(13, "private diagnostic");
      case 504: return reply(18, 4, 8, 225, 212, 3);
      case 506: await Bun.sleep(500); return reply(18, 2, 8, 0);
      case 505:
        await Bun.write(MARKER, "started");
        await Bun.sleep(500);
        return reply(18, 2, 8, 0);
      case undefined: if (r.get(4) === 0 && r.get(9) === 2000) return reply(18, 2, 8, 1);
    }
    return reply(10, 0);
  },
  request(frame) {
    if (frame.method === "initialize") {
      sendFrame({ jsonrpc: "2.0", id: frame.id, result: {
        protocol_version: 1, plugin: { id: "js-engine", version: "1.0.0", kind: "bun" },
        tools: [], hooks: [], apis: [], mounts,
      } });
    }
    if (frame.method === "shutdown") {
      sendFrame({ jsonrpc: "2.0", id: frame.id, result: {} });
      return true;
    }
  }
});
