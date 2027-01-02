import { TOOLS_SELECT_REQUEST_TAG as request, TOOLS_SELECT_RESPONSE_TAG as reply } from "./engine.gen";
import { DecisionStream, Fields, packed, proto, variant } from "./engine";
import type { BusStream } from "./process";

export function toolInput(bytes: Uint8Array) {
  const input = new Fields(bytes);
  return {
    provider: input.text(1), model: input.text(2), agent: input.text(3), depth: input.number(4),
    interactive: !!input.number(5), actions: !!input.number(6),
    code_mode: variant(input.number(7) + 1, ["disabled", "shared", "exclusive"] as const),
    window_tokens: input.has(8) ? input.long(8) : undefined,
    candidates: input.list(9).map(raw => {
      const item = new Fields(raw);
      return { tool_ref: item.number(1), name: item.text(2), description: item.text(3), estimated_tokens: item.long(4) };
    }),
  };
}

export type ToolInput = ReturnType<typeof toolInput>;
export type Selection = "preserve" | readonly number[];

export function selection(value: Selection) {
  return value === "preserve" ? proto([1, Buffer.alloc(0)]) : proto([2, proto([1, packed(value.map(BigInt))])]);
}

export async function serveTools(stream: BusStream, select: (i: ToolInput) => Selection | Promise<Selection>) {
  stream.accept();
  const io = new DecisionStream(stream);
  const [, data] = await io.read(request.input);
  await io.write(reply.decision, selection(await select(toolInput(data))));
  await io.finish();
}
