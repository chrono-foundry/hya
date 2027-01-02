import { CONTEXT_BUILD, RETRY_DECIDE } from "./engine.gen";
import { ContextService, type ContextInput, type ContextPlan, type Unit } from "./context";
import { check, DecisionStream, Fields, proto } from "./engine";
import { BusRpcError, ProcessBus, declareMounts, sendFrame } from "./process";

const context = new ContextService();
const bus = new ProcessBus({ defaultStreamByteCredit: WINDOW });
const mounts = declareMounts([
  { point: "engine.context/build", topology: "exclusive", mode: MODE, supports_stream: true, contract: CONTEXT_BUILD },
  { point: "engine.test/records", topology: "exclusive", mode: MODE, supports_stream: true,
    contract: { namespace: "engine.test", operation: "records", major: 1, revision: 1, schema_sha256: "07".repeat(32) } },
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

await bus.serve({
  async streamOpen(stream, p) {
    if (p.session || p.stack_cursor != null || p.host_capability || p.mount_point || p.metadata != null)
      throw BusRpcError.fromBusStatus(7, "unexpected scope");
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
    if (p.session || p.stack_cursor != null || p.host_capability || p.mount_point || p.exact?.schema_sha256 !== RETRY_DECIDE.schema_sha256)
      throw BusRpcError.fromBusStatus(7, "unexpected scope");
    const r = retryFields(Buffer.from(p.payload_base64!, "base64"));
    if (r.get(1) !== 1 || r.get(2) !== 1 || r.get(8) !== 60000 || !r.has(6)) throw BusRpcError.fromBusStatus(3, "bad input");
    const reply = (...bytes: number[]) => ({ payload_base64: Buffer.from(bytes).toString("base64") });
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
