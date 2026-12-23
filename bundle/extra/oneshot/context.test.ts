import { expect, test } from "bun:test";
import { compactContext } from "./context";

// Mirror hya-domain Message/Part/ToolPartState and built-in read/bash receipts.
const uuid = (n: number) => `01955d63-7f08-7725-81f9-${String(n).padStart(12, "0")}`;
const content = "hello, 世界 👋\r\n".repeat(200);

function receipt(n: number, text = content, name = "read", suffix = "") {
  const lines = text.split("\n").length - Number(text.endsWith("\n"));
  const input = name === "read" ? { path: "notes" } : { command: "show" };
  const metadata = name === "read"
    ? { path: "/work/notes", lineStart: 1, lineEnd: lines, totalLines: lines, truncated: false, nextOffset: null }
    : { cwd: "/work", truncated: false };
  const output = name === "read" ? { title: "notes", output: text + suffix, metadata }
    : { title: "show", output: text + "[exit code: 0]" + suffix, metadata, exit_code: 0 };
  return {
    type: "tool", name, id: uuid(n), call_id: uuid(n + 100),
    provider_data: { call_id: `upstream_${n}` },
    state: { phase: "completed", input, output, time_ms: n },
  };
}

function assistant(...parts: unknown[]) {
  return { role: "assistant", id: uuid(500), agent: "agent", model: "test/model", parts, finish: "tool_calls" };
}

function output(messages: unknown[], message = 0, part = 0) {
  const { parts } = messages[message] as ReturnType<typeof assistant>;
  return (parts[part] as ReturnType<typeof receipt>).state.output.output;
}

test("compacts later identical receipts across wire batches and keeps the earliest output verbatim", () => {
  const user = { role: "user", id: uuid(501), parts: [{ type: "text", id: uuid(502), text: content }] };
  const old = receipt(1), current = receipt(4);
  const signed = { type: "reasoning", id: uuid(3), text: "reasoning", provider_data: { signature: "opaque" } };
  const request = { model: "test/model", messages: [user, assistant(old, signed), assistant(receipt(2), current)] };
  const original = JSON.stringify(request);
  const patched = compactContext(request.messages)!;
  expect(JSON.stringify(request)).toEqual(original);
  expect(patched[0]).toBe(user);
  expect(patched[1]).toBe(request.messages[1]);
  expect(output(patched, 1)).toBe(content);
  const marker = output(patched, 2, 1);
  expect(marker).toContain("identical output");
  expect(marker).toContain("2 tool call(s) earlier");
  expect(marker).toContain(old.call_id);
  expect(output(patched, 2)).toContain("1 tool call(s) earlier");
  expect(compactContext(patched)).toBeUndefined();
  const after = JSON.stringify({ ...request, messages: patched });
  const saved = Buffer.byteLength(original) - Buffer.byteLength(after);
  expect(saved).toBe(2 * Buffer.byteLength(JSON.stringify(content))
    - Buffer.byteLength(JSON.stringify(marker)) - Buffer.byteLength(JSON.stringify(output(patched, 2))));
  expect(saved).toBeGreaterThan(8_000);
});

test("strips trailing HEADLESS RUN clock footers, compacts across assistant turn IDs, and lowers threshold to 512B", () => {
  const medium = "line of output\n".repeat(45); // 675 bytes (>= 512, < 1024)
  const first = receipt(1, medium, "bash", "\n\nHEADLESS RUN — clock: 120s of 900s used, 780s left.");
  const second = receipt(2, medium, "bash", "\n\nHEADLESS RUN — clock: 240s of 900s used, 660s left.");
  const turn1 = { ...assistant(first), id: uuid(601) };
  const clockNotice = { role: "user", id: uuid(602), parts: [{ type: "text", text: "HEADLESS RUN — clock: 180s" }] };
  const turn2 = { ...assistant(second), id: uuid(603) };
  const patched = compactContext([turn1, clockNotice, turn2])!;
  expect(patched[0]).toBe(turn1);
  const replaced = output(patched, 2, 0);
  expect(replaced).toContain("identical output to bash result 1 tool call(s) earlier");
  expect(replaced).toContain("[exit code: 0]\n\nHEADLESS RUN — clock: 240s of 900s used, 660s left.");
});

test("appending history never rewrites an output that was already sent", () => {
  const parts = [receipt(1), receipt(2, "other\n" + content), receipt(3), receipt(4, content, "bash"),
    receipt(5, content, "bash"), receipt(6)];
  let previous: unknown[] | undefined;
  for (let n = 1; n <= parts.length; n++) {
    const messages = [assistant(...parts.slice(0, n))];
    const projected = (compactContext(messages) ?? messages) as ReturnType<typeof assistant>[];
    if (previous) {
      const before = (previous[0] as ReturnType<typeof assistant>).parts;
      expect(projected[0].parts.slice(0, before.length)).toEqual(before);
    }
    previous = projected;
  }
});

test("changed reads are never rewritten", () => {
  for (const [earlier, newest] of [[content, "added\n" + content], [content + "尾行", content + "新行"]]) {
    const write = { ...receipt(2), name: "edit" };
    expect(compactContext([assistant(receipt(1, earlier), write), assistant(receipt(3, newest))])).toBeUndefined();
  }
});

test("only successful identical foreground command captures shrink and retain visible exit code", () => {
  const earlier = receipt(1, content, "bash"), newest = receipt(2, content, "bash");
  const batch = assistant(earlier, newest);
  const patch = compactContext([batch])!;
  expect(output(patch, 0, 1)).toContain(earlier.call_id);
  expect(output(patch, 0, 1)).toEndWith("[exit code: 0]");
  expect(output(patch)).toBe(earlier.state.output.output);
  for (const change of [
    { exit_code: 1 }, { timed_out: "deadline" }, { status: "partial" },
    { output: content }, { output: "different\n" + content + "[exit code: 0]" },
    ...[{ truncated: true }, { background: true }, { timedOut: true }, { cwd: "/other" },
      { artifact: "artifact://receipt" }, { outputPath: "log" }]
      .map(m => ({ metadata: { ...earlier.state.output.metadata, ...m } })),
  ]) {
    const altered = { ...earlier, state: { ...earlier.state, output: { ...earlier.state.output, ...change } } };
    expect(compactContext([assistant(altered, newest)])).toBeUndefined();
  }
  earlier.state.input.command = "other";
  expect(compactContext([batch])).toBeUndefined();
});

test("errors, evictions, truncated pages, attachments, other tools and different reads pass through", () => {
  const a = receipt(1), b = receipt(2), { state } = a;
  for (const change of [
    { phase: "error", message: content }, { phase: "running" }, { phase: "pending" },
    { input: { path: "other" } }, { input: { path: "notes", limit: 10 } },
    { output: "[evicted]" }, { output: { ...state.output, attachments: [{ data: content }] } },
    ...[{ path: "/other" }, { truncated: true }, { nextOffset: 19 }, { lineStart: 2 }, { lineEnd: 2 }]
      .map(m => ({ output: { ...state.output, metadata: { ...state.output.metadata, ...m } } })),
  ]) {
    const altered = { ...a, state: { ...state, ...change } };
    expect(compactContext([assistant(altered, b)])).toBeUndefined();
    expect(compactContext([assistant(b, altered)])).toBeUndefined();
  }
  expect(compactContext([assistant({ ...a, name: "unrelated" }, { ...b, name: "unrelated" })])).toBeUndefined();
  expect(compactContext([assistant(receipt(3, "short"), receipt(4, "short"))])).toBeUndefined();
  expect(compactContext([assistant(a, receipt(3, "z".repeat(4000)))])).toBeUndefined();
});

test("no cross-request state and no unsafe JSON round-trips", () => {
  const a = assistant(receipt(1)), b = assistant(receipt(2));
  expect(compactContext([a])).toBeUndefined();
  expect(compactContext([b])).toBeUndefined();
  for (const provider_data of [2 ** 60, Number.POSITIVE_INFINITY, "x".repeat(2 ** 21),
    Array(33_000).fill(null), Array(65).fill(null).reduce((d) => [d], null)]) {
    expect(compactContext([{ ...a, provider_data }, b])).toBeUndefined();
  }
  expect(compactContext([null, undefined, 1, [], {}, { role: "assistant", parts: [null] }])).toBeUndefined();
});
