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
});

test("only one fresh root can activate, other roots and children pass through", () => {
  const run = new Oneshot(new RunBudget(900));
  expect(run.handle(chat, { ...initial, session: "child" })).toEqual(passthrough);
  expect(run.handle(chat, { ...initial, root_session: undefined })).toEqual(passthrough);
  expect(run.handle(before, job)).toEqual({ outcome: "continue", input });
  const first = JSON.stringify(run.handle(chat, initial));
  expect(first).toContain("host rules");
  expect(first).toContain("Offline benchmark rules");
  expect(first).toContain("first validated");
  expect(run.handle(chat, { ...initial, root_session: "s2", session: "s2" })).toEqual(passthrough);
  expect(run.handle(before, { ...job, session: "child" })).toEqual({ outcome: "continue", input });
  expect(run.handle(before, job)).toEqual({ outcome: "continue", input: { ...input, timeout: 120 } });
  const failure = { status: "err", message: "cancelled" };
  expect(run.handle(after, { ...job, result: failure })).toEqual({ outcome: "continue", result: failure });
  expect(rules).toContain("Serialize dependent");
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

test("the system prompt stays byte-stable and one-off notes trail the history", () => {
  const run = new Oneshot(new RunBudget(900));
  const user = { role: "user", id: "01955d63-7f08-7725-81f9-000000000001", parts: [{ type: "text", text: "Write out.txt" }] };
  const reply = { role: "assistant", id: "01955d63-7f08-7725-81f9-000000000002", agent: "a", model: "m/x", parts: [] };
  const call = (messages: unknown[]) => run.handle(chat, { ...initial, request: { system: "host rules", messages } }) as
    { patch: { system: string; messages?: { role: string; content?: string }[] } };
  const first = call([user]).patch;
  expect(first.system).toBe("host rules\n\n" + rules);
  expect(first.messages?.at(-1)).toMatchObject({ role: "system" });
  expect(first.messages?.at(-1)?.content).toContain("first validated");
  expect(first.messages?.slice(0, -1)).toEqual([user]);
  run.handle(before, { session: "s", tool: "write", call: "w", input: { path: "out.txt", content: "x" } });
  run.handle(after, { session: "s", tool: "write", call: "w", input: { path: "out.txt", content: "x" }, result: { status: "ok", output: { ok: true } } });
  const second = call([user, reply]).patch;
  expect(second.system).toBe(first.system);
  expect(second.messages?.at(-1)?.content).toContain("receipt alone");
  const third = call([user, reply]).patch;
  expect(third.system).toBe(first.system);
  expect(third.messages).toBeUndefined();
});
