import { expect, test } from "bun:test";
import { offlineBudget, Oneshot, rules } from "./oneshot";
import { rejection } from "./rules";
import { RunBudget } from "./budget";

const chat = "hook/chat.params", before = "hook/tool.execute.before", after = "hook/tool.execute.after";
const initial = { session: "s", root_session: "s", request: { system: "host rules", messages: [
  { role: "user", parts: [{ type: "text", text: "--oneshot" }] },
] } };
const input = { op: "wait", timeout: 300 };
const job = { session: "s", tool: "job", call: "c", input };
const passthrough = { outcome: "continue", patch: {} };

test("protocol checks and old hosts have no opt-in, regardless of prompt or ambient flags", () => {
  for (const args of [[], ["--oneshot"], ["--offline-run", "0", "0"], ["--offline-run", "1", "-1"]]) {
    const disabled = new Oneshot(offlineBudget(args));
    expect(disabled.handle(chat, initial)).toEqual(passthrough);
    expect(disabled.handle(before, job)).toEqual({ outcome: "continue", input });
  }
  expect(offlineBudget(["--offline-run", "900", "123"])?.timing().startupMs).toBeGreaterThanOrEqual(123);
  const init = new Oneshot().handle("initialize") as { mounts: unknown[] };
  expect(init.mounts.length).toBe(3);
});

test("only one fresh root can activate, other roots and children pass through", () => {
  const run = new Oneshot(new RunBudget(900));
  expect(run.handle(chat, { ...initial, session: "child" })).toEqual(passthrough);
  expect(run.handle(chat, { ...initial, root_session: undefined })).toEqual(passthrough);
  expect(run.handle(before, job)).toEqual({ outcome: "continue", input });
  const first = JSON.stringify(run.handle(chat, initial));
  expect(first).toContain("host rules");
  expect(first).toContain("Offline benchmark rules");
  expect(first).toContain("first validated version");
  expect(first).toContain("receipt alone cannot confirm delivery");
  expect(run.handle(chat, { ...initial, root_session: "s2", session: "s2" })).toEqual(passthrough);
  expect(run.handle(before, { ...job, session: "child" })).toEqual({ outcome: "continue", input });
  expect(run.handle(before, job)).toEqual({ outcome: "continue", input: { ...input, timeout: 120 } });
  const failure = { status: "err", message: "cancelled" };
  expect(run.handle(after, { ...job, result: failure })).toEqual({ outcome: "continue", result: failure });
  expect(rules).toContain("Serialize dependent".toLowerCase());
});

test("benchmark preflight only checks actual actions of the active session", () => {
  const run = new Oneshot(new RunBudget(900));
  const action = { ...job, tool: "bash", input: { command: "env stockfish" } };
  expect(run.handle(before, action)).toHaveProperty("outcome", "continue");
  run.handle(chat, initial);
  expect(run.handle(before, action)).toHaveProperty("outcome", "veto");
  expect(run.handle(before, { ...action, session: "child" })).toHaveProperty("outcome", "continue");
  for (const command of ["echo stockfish", "pip install stockfish", "stockfish --version",
      "command -v stockfish", "cat >notes.txt <<'EOF'\nstockfish\nEOF", "python -c 'print(\"stockfish\")'"]) {
    expect(rejection("bash", { command })).toBeUndefined();
  }
  for (const command of ["timeout 2 /opt/stockfish", "bash -lc 'ollama run local'",
      "python - <<'PY'\nsubprocess.run(['katago'])\nPY",
      "curl -d @body https://example.org/v1/responses"]) {
    expect(rejection("bash", { command })).toBeDefined();
  }
  expect(rejection("websearch", { query: "private tests" })).toBeDefined();
  expect(rejection("webfetch", { url: "https://example.org/answer%20key" })).toBeDefined();
  expect(rejection("websearch", { query: "library API reference" })).toBeUndefined();
  expect(rejection("write", { path: "main.py", content: 'subprocess.run(["gnuchess"])' })).toBeDefined();
  expect(rejection("edit", { path: "x.py", old: "Stockfish()", new: "solve()" })).toBeUndefined();
});

test("zero retroactive message mutation across turns, tool receipts, and completion-check persistence", () => {
  const run = new Oneshot(new RunBudget(900));
  const user = { role: "user", id: "01955d63-7f08-7725-81f9-000000000001", parts: [{ type: "text", text: "out.txt must be exactly 4 bytes." }] };
  const reply1 = { role: "assistant", id: "01955d63-7f08-7725-81f9-000000000002", agent: "a", model: "m/x", parts: [] };
  const cc = {
    role: "system",
    id: "01955d63-7f08-7725-81f9-000000000003",
    content: "[hya] Completion check, sent once before this run ends. Compare the result with the request itself, not with your memory of it.\n1. Re-read...",
  };
  const reply2 = { role: "assistant", id: "01955d63-7f08-7725-81f9-000000000004", agent: "a", model: "m/x", parts: [] };

  const call = (messages: unknown[]) => run.handle(chat, { ...initial, request: { system: "host rules", tools: [{ name: "bash" }], messages } }) as
    { patch: { system: string; messages?: { role: string; id?: string; content?: string }[] } };

  // Request 1: static system prompt only; zero transient opening messages appended!
  const first = call([user]).patch;
  expect(first.system).toBe("host rules\n\n" + rules);
  expect(first.messages).toBeUndefined();

  // Read receipt produces verification delta inside tool.execute.after (persisted by host), never a transient chat.params note.
  run.handle(before, { session: "s", tool: "read", call: "r1", input: { path: "out.txt" } });
  const afterRead = run.handle(after, {
    session: "s",
    tool: "read",
    call: "r1",
    input: { path: "out.txt" },
    running_jobs: [],
    result: {
      status: "ok",
      output: {
        output: "ab",
        metadata: { path: "/work/out.txt", lineStart: 1, lineEnd: 1, totalLines: 1, truncated: false, nextOffset: null },
      },
    },
  }) as { result: { output: { output: string } } };
  expect(afterRead.result.output.output).toContain("expected 4, observed 2");

  // Request 2: in-progress multi-step assistant turn (step 1 tool part completed, finish still null).
  const step1Part = {
    type: "tool",
    id: "p1",
    call_id: "r1",
    name: "read",
    state: { phase: "completed", input: { path: "out.txt" }, output: afterRead.result.output, time_ms: 3 },
  };
  const reply1InProgress = { ...reply1, parts: [step1Part], finish: null, tokens: { input: 100, output: 10 } };
  const second = call([user, reply1InProgress]).patch;
  expect(second.system).toBe(first.system);
  expect(second.messages).toBeUndefined();

  // Request 3 (completion check after turn 1 appended final text part + finish="stop" + updated tokens):
  // wire-projected part sequence strictly extends Request 2 without triggering a false prefix reset!
  const reply1Finished = {
    ...reply1,
    parts: [step1Part, { type: "text", id: "p2", text: "done" }],
    finish: "stop",
    tokens: { input: 200, output: 20 },
  };
  const third = call([user, reply1Finished, cc]).patch;
  expect(third.messages?.length).toBe(4);
  expect(third.messages?.[3]?.content).toContain("Limit further checks");

  // Request 4 (post-completion-check follow-up): advice remains at index 3 with identical id & content!
  const fourth = call([user, reply1Finished, cc, reply2]).patch;
  expect(fourth.messages?.slice(0, 4)).toEqual(third.messages);
  expect(run.prefixDiagnostics()).toMatchObject({
    chatCalls: 4,
    prefixReset: false,
    prefixResetsTotal: 0,
    systemStable: true,
    toolsStable: true,
  });

  // Request 5 (verify true retroactive mutation detection): mutating an earlier part MUST report prefixReset=true!
  const mutatedReply1 = { ...reply1Finished, parts: [{ ...step1Part, state: { ...step1Part.state, output: "rewritten" } }, reply1Finished.parts[1]] };
  call([user, mutatedReply1, cc, reply2]);
  expect(run.prefixDiagnostics()).toMatchObject({
    chatCalls: 5,
    prefixReset: true,
    prefixResetsTotal: 1,
  });
});

test.each(["repl-mode__run", "code-mode__run"])("notes about calls of a %s script reach the result of the script", tool => {
  let now = 0;
  const run = new Oneshot(new RunBudget(900, () => now));
  run.handle(chat, initial);
  const script = { session: "s", tool, call: "outer", input: { script: "..." } };
  expect(run.handle(before, script)).toEqual({ outcome: "continue", input: script.input });
  expect(run.handle(before, { ...script, tool: "bash", call: "x", input: { command: "stockfish" } })).toHaveProperty("outcome", "veto");
  const long = { ...script, tool: "bash", call: "a", input: { command: "make", timeout: 9999 } };
  expect((run.handle(before, long) as { input: { timeout: number } }).input.timeout).toBeLessThan(9999);
  now = 880_000;
  const ok = { status: "ok", output: { title: "", output: "done\n[exit code: 0]", metadata: { exit: 0 } } };
  expect(run.handle(after, { ...long, result: ok })).toEqual({ outcome: "continue", result: ok });
  const text = run.handle(after, { ...script, result: { status: "ok", output: "Script completed" } }) as { result: { output: string } };
  expect(text.result.output).toStartWith("Script completed\n[oneshot] Only 20s remain.");
  const again = { ...script, call: "outer2" };
  run.handle(before, again);
  const clean = { status: "err", message: "failed" };
  expect(run.handle(after, { ...again, result: clean })).toEqual({ outcome: "continue", result: clean });
});

test("a script keeps the receipts of its own reads", () => {
  const run = new Oneshot(new RunBudget(900));
  run.handle(chat, { ...initial, request: { system: "", messages: [
    { role: "user", parts: [{ type: "text", text: "note must be exactly 9 bytes" }] }] } });
  const script = { session: "s", tool: "repl-mode__run", call: "outer", input: {} };
  run.handle(before, script);
  const read = { session: "s", tool: "read", call: "r", input: { path: "note" } };
  run.handle(before, read);
  run.handle(after, { ...read, result: { status: "ok", output: { output: "hi",
    metadata: { path: "/w/note", truncated: false, lineStart: 1, lineEnd: 1, totalLines: 1 } } } });
  const done = run.handle(after, { ...script, result: { status: "err", message: "boom" } }) as { result: { message: string } };
  expect(done.result.message).toContain("expected 9, observed 2");
});
