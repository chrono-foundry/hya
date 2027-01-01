import { BusRpcError, ProcessBus, declareMounts, sendFrame } from "./process";

const bus = new ProcessBus();
const mounts = declareMounts([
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

await bus.serve({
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
