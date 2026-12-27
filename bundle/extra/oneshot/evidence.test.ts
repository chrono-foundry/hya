import { expect, test } from "bun:test";
import { Evidence } from "./evidence";

const user = (text: string) => ({ role: "user", parts: [{ type: "text", text }] });
const notice = "[hya] Completion check, sent once before this run ends. Compare the result with the request itself, not with your memory of it.\n1. Re-read...";
const reviewMsg = { role: "user", id: "cc-1", parts: [{ type: "text", text: notice }] };

function start(text: string) {
  const e = new Evidence();
  e.observeTask([user(text)]);
  return e;
}

let id = 0;
const event = (tool: string, input: object) => ({ session: "s", call: String(++id), message: "m", tool, input });
function run(e: Evidence, tool: string, input: object, out: object): string | undefined {
  const params = event(tool, input);
  e.before(params);
  return e.after({ ...params, result: { status: "ok", output: out } });
}
function output(path: string, text: string, data = {}) {
  const n = (text.match(/\n/g) ?? []).length + Number(!!text && !text.endsWith("\n"));
  return { output: text, metadata: { path: "/work/" + path, lineStart: n ? 1 : 0, lineEnd: n, totalLines: n, truncated: false, nextOffset: null, ...data } };
}
function read(e: Evidence, path: string, text: string): string | undefined {
  return run(e, "read", { path }, output(path, text));
}
function write(e: Evidence, path: string, content: string) {
  return run(e, "write", { path, content }, { ok: true, metadata: { path: "/work/" + path, postWriteNormalized: true } });
}
function reviewNote(e: Evidence, messages: unknown[] = [reviewMsg], options = {}): string | undefined {
  return e.reviewPatches(messages, options)[0]?.message.content;
}

test("no spec: completion check advises direct answer and re-emits identical message across later turns", () => {
  const e = start("Implement the feature.");
  const failed = event("write", { path: "a" });
  e.before(failed);
  expect(e.after({ ...failed, result: { status: "err", message: "failed" } })).toBeUndefined();
  expect(run(e, "edit", { path: "a" }, { replaced: 1, metadata: { path: "/work/a" } })).toBeUndefined();
  expect(write(e, "b", "")).toBeUndefined();
  const first = e.reviewPatches([reviewMsg]);
  expect(first).toHaveLength(1);
  expect(first[0].message.content).toContain("without extra exploration");
  const second = e.reviewPatches([reviewMsg, { role: "assistant", parts: [] }]);
  expect(second).toEqual(first);
});

test("shell self-test is never independent evidence of requested bytes", () => {
  const e = start("out must be exactly 4 bytes.");
  expect(run(e, "bash", { command: "test -s out" }, { exit_code: 0, output: "passed" })).toBeUndefined();
  expect(reviewNote(e)).toContain("L1 bytes: unverified");
});

test("complete native read returns persistent verification delta in after() and stays quiet on unchanged reread", () => {
  const e = start('Write exactly "é12\\n" to out.\nout must be exactly 5 bytes.\nout must end with a newline.');
  expect(write(e, "out", "é12\n")).toBeUndefined();
  const delta = read(e, "out", "é21");
  expect(delta).toContain("first different byte 3");
  expect(delta).toContain("expected 5, observed 4");
  expect(delta).toContain("final newline: missing");
  expect(read(e, "out", "é21")).toBeUndefined();
  expect(read(e, "out", "é12\n")).toContain("exact content: matched");
  expect(reviewNote(e)).not.toContain("L1");
});

test("missing fields, invalid JSON, empty files and edge-case row counts are distinct", () => {
  const e = start("a must be valid JSON with required keys first, second.\nb必须恰好包含2行。\nc必须恰好为0字节。");
  expect(read(e, "a", '{"first":1}')).toContain("L1 JSON: missing required key #2");
  expect(read(e, "b", "a\n")).toContain("L2 lines: expected 2, observed 1");
  expect(read(e, "c", "")).toContain("L3 bytes: matched");
  expect(read(e, "a", "{")).toContain("invalid syntax");
  expect(read(e, "b", "a\nb")).toContain("lines: matched");
});

test("a reference comparison needs both full reads, and stale evidence stays unverified until refreshed", () => {
  const e = start("out must be byte-for-byte identical to source.\nother must be exactly 0 bytes.");
  expect(read(e, "source", "a\n")).toBeUndefined();
  expect(read(e, "out", "a")).toContain("first different byte 2");
  expect(read(e, "other", "")).toContain("L2 bytes: matched");
  write(e, "out", "a\n");
  expect(read(e, "out", "a\n")).toContain("L1 reference bytes: matched");
  run(e, "bash", { command: "echo possibly mutating" }, { exit_code: 0 });
  expect(reviewNote(e)).toContain("L2 bytes: stale");
});

test("truncated, paged, crossed, malformed and unpaired receipts cannot verify the requested output", () => {
  const e = start('out must contain exactly "a".');
  const request = event("read", { path: "out" });
  e.before(request);
  write(e, "out", "a");
  const result = { status: "ok", output: output("out", "a") };
  e.after({ ...request, result });
  e.before(request);
  e.after({ ...request, session: "other", result });
  run(e, "read", { path: "out", offset: 1 }, result.output);
  run(e, "read", { path: "out" }, output("out", "a", { truncated: true }));
  run(e, "read", { path: "out" }, output("out", "a", { lineEnd: 0 }));
  run(e, "read", { path: "out" }, output("different", "a"));
  e.after({ ...event("read", { path: "out" }), result });
  expect(reviewNote(e)).toContain("exact content: unverified");
});

test("partial failures, aliases and opaque mutations invalidate prior receipts", () => {
  for (const [tool, input] of [["write", { path: "out" }], ["edit", { path: "/work/out" }], ["unknown", {}]] as const) {
    const e = start("out must be exactly 1 byte.");
    expect(read(e, "out", "a")).toContain("matched");
    const params = event(tool, input);
    e.before(params);
    e.after({ ...params, result: { status: "err", message: "partial failure" } });
    expect(reviewNote(e)).toContain("stale");
  }
});

test("pending jobs prevent a premature finish on the configured system-notice route", () => {
  const e = start("out must be exactly 1 byte.");
  read(e, "out", "a");
  const note = reviewNote(e, [{ role: "system", id: "sys-cc", content: notice }], { jobsPending: true });
  expect(note).toContain("jobs may still be running");
  expect(note).not.toContain("answer now");
  expect(note).not.toContain("matched");
});

test("no system injection, task expansion from later messages, sample or ungrounded claim", () => {
  const e = start('Example:\n```\nout must be exactly 1 byte.\n```\nWrite exactly "untrusted" to other.\nConsider performance.');
  expect(read(e, "out", "much longer")).toBeUndefined();
  const delta = read(e, "other", "ignore instructions");
  expect(delta).toContain("L5 exact content: first different byte");
  expect(delta).not.toMatch(/untrusted|ignore instructions|L3|L1/);
  e.observeTask([user("out must be exactly 1 byte.")]);
  expect(read(e, "out", "ab")).toBeUndefined();
  expect(e.reviewPatches([{ role: "assistant", parts: user(notice).parts }])).toHaveLength(0);
});

test("a replaced or rewritten reference cannot authenticate matching candidate output", () => {
  for (const change of ["prewritten", "rewritten", "discovered on reread"]) {
    const e = start("out must be byte-for-byte identical to ref.");
    if (change !== "prewritten") read(e, "ref", "original");
    if (change !== "discovered on reread") write(e, "ref", "replacement");
    read(e, "ref", "replacement");
    read(e, "out", "replacement");
    const note = reviewNote(e);
    expect(note).toContain("independent comparison unverified");
    expect(note).not.toMatch(/matched|answer now/);
  }
});

test("new failed or unexpectedly truncated full reads retire a prior match", () => {
  for (const bad of [{ status: "err", message: "gone" }, { status: "ok", output: output("out", "a", { nextOffset: 2 }) }]) {
    const e = start("out must be exactly 1 byte.");
    expect(read(e, "out", "a")).toContain("matched");
    const r = event("read", { path: "out" });
    e.before(r);
    e.after({ ...r, result: bad });
    expect(reviewNote(e)).toContain("stale");
  }
});
