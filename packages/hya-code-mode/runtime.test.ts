import { describe, expect, test } from "bun:test";
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  buildJevRequest,
  CapabilityClient,
  checkScript,
  classify,
  DEFAULT_OPTIONS,
  executeInput,
  executeScript,
  initializeResult,
  parseAgentRunEnv,
  parseJevAnswers,
  parseJudgeConfig,
  parseOptions,
  renderDiagnostics,
  runAgent,
  truncate,
  type Host,
  type JudgeConfig,
  type ToolSchema,
} from "./runtime";

function tempDir(): string {
  return mkdtempSync(join(tmpdir(), "hya-code-mode-test-"));
}

function records(traceFile: string): any[] {
  return readFileSync(traceFile, "utf8")
    .trim()
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

const ECHO_SCHEMAS: ToolSchema[] = [
  {
    name: "echo",
    description: "Echo input back",
    input_schema: {
      type: "object",
      properties: { value: { type: "string" } },
      required: ["value"],
      additionalProperties: false,
    },
  },
  {
    name: "mcp__srv__read-file",
    description: "Read a file",
    input_schema: {
      type: "object",
      properties: { path: { type: "string" } },
      required: ["path"],
    },
  },
];

const JUDGE: JudgeConfig = parseJudgeConfig({ judge: { api_key: "test-key" } })!;
const QUESTIONS = {
  ready: { type: "bool" as const, instructions: "Is the change ready?" },
  kind: {
    type: "choice" as const,
    instructions: "Next action?",
    criteria: { repair: "Needs fix", accept: "Ship it" },
  },
  quality: {
    type: "score" as const,
    instructions: "Quality score?",
    criteria: ["poor", "good"],
  },
};
const JEV_ANSWERS = {
  ready: { type: "noul", noul: 0.9 },
  kind: { type: "choice", choice: "repair", probabilities: { repair: 0.97, accept: 0.03 }, confidence: 0.97 },
  quality: { type: "score", score: 1, confidence: 0.88 },
};
const FAKE_JUDGE_FETCH = (async () => Response.json({ answers: JEV_ANSWERS })) as unknown as typeof fetch;

function defaultHost(overrides?: Partial<{ agentRunResult: (params: Record<string, unknown>) => unknown }>): Host {
  return async (method, params) => {
    if (method === "tools.list") return { tools: ECHO_SCHEMAS };
    if (method === "workspace.state") return { state: "rev-1" };
    if (method === "tool.call") return { output: { echoed: params.input } };
    if (method === "agent.run") {
      if (overrides?.agentRunResult) return overrides.agentRunResult(params);
      return {
        handle: `h_${String(params.agent ?? "a")}`,
        session: `ses_${String(params.agent ?? "a")}`,
        status: "done",
        report: `ran ${String(params.agent ?? "")}: ${String(params.prompt ?? "")}`,
      };
    }
    throw new Error(`unexpected host method ${method}`);
  };
}

describe("options and truncation", () => {
  test("accepts a first-line JSON @options comment and enforces exact limits", () => {
    expect(DEFAULT_OPTIONS.timeout_ms).toBe(1_800_000);
    expect(parseOptions("return 1;")).toEqual(DEFAULT_OPTIONS);
    expect(parseOptions('// @options: {"timeout_ms":3000000,"max_output_chars":3600}\nreturn 1')).toEqual({
      timeout_ms: 3_000_000,
      max_output_chars: 3600,
    });
    expect(parseOptions('// @options: {"timeout_ms":1,"max_output_chars":1}')).toEqual({
      timeout_ms: 1,
      max_output_chars: 1,
    });
    for (const bad of [
      "\n// @options: {}",
      "text(1);\n// @options: {}",
      "// @options: {}\n// @options: {}",
      '// @options: {"timeout_ms":3000001}',
      '// @options: {"max_output_chars":3601}',
      '// @options: {"timeout_ms":0}',
      '// @options: {"max_output_chars":-1}',
      '// @options: {"timeout_ms":1.5}',
      '// @options: {"timeout_ms":null}',
      '// @options: {"max_output_chars":null}',
      '// @options: {"other":1}',
      "// @options: []",
      "// @options: nope",
    ]) {
      expect(() => parseOptions(bad)).toThrow();
    }
  });

  test("small output budgets remain bounded, including zero-length tails", async () => {
    for (let size = 1; size <= 80; size++) {
      expect(truncate("x".repeat(500), size).length).toBeLessThanOrEqual(size);
    }
    const cut = truncate("a".repeat(50) + "b".repeat(50), 40);
    expect(cut.length).toBeLessThanOrEqual(40);
    expect(cut).toContain("… [truncated] …");
    expect(cut.startsWith("a")).toBe(true);
    expect(cut.endsWith("b")).toBe(true);

    const dir = tempDir();
    try {
      const result = await executeScript('// @options: {"max_output_chars":18}\nreturn "x".repeat(9000);', {
        host: defaultHost(),
        session: "s-budget",
        call: "c-budget",
        configDir: dir,
        agentRun: false,
      });
      expect(result.ok).toBe(true);
      expect(result.output.length).toBeLessThan(4800);
      expect(records(result.traceFile).at(-1).output).toContain("x".repeat(9000));
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("script VM sandbox, execution, and trace", () => {
  test("only specified effects and standard JavaScript globals are available", async () => {
    const dir = tempDir();
    try {
      const result = await executeScript(
        `return {
          require: typeof require, process: typeof process, fetch: typeof fetch,
          Bun: typeof Bun, setTimeout: typeof setTimeout, setInterval: typeof setInterval,
          consoleWarn: typeof console.warn, Promise: typeof Promise, JSON: typeof JSON,
          ALL_TOOLS: typeof ALL_TOOLS, describeTool: typeof describeTool,
          agent: typeof agent, agents: typeof agents, args
        };`,
        { host: defaultHost(), session: "s-vm", call: "c-vm", configDir: dir, agentRun: false },
      );
      expect(result.ok).toBe(true);
      for (const key of [
        "require",
        "process",
        "fetch",
        "Bun",
        "setTimeout",
        "setInterval",
        "consoleWarn",
        "agent",
        "agents",
      ]) {
        expect(result.output).toContain(`"${key}":"undefined"`);
      }
      expect(result.output).toContain('"Promise":"function"');
      expect(result.output).toContain('"JSON":"object"');
      expect(result.output).toContain('"ALL_TOOLS":"object"');
      expect(result.output).toContain('"describeTool":"function"');
      expect(result.output).toContain('"args":{}');
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("static and dynamic imports are rejected", async () => {
    const dir = tempDir();
    try {
      const staticRes = await executeScript('import fs from "node:fs";', {
        host: defaultHost(),
        session: "s-imp",
        call: "c-imp-1",
        configDir: dir,
        agentRun: false,
      });
      expect(staticRes.ok).toBe(false);

      const dynRes = await executeScript('return await import("node:fs");', {
        host: defaultHost(),
        session: "s-imp",
        call: "c-imp-2",
        configDir: dir,
        agentRun: false,
      });
      expect(dynRes.ok).toBe(false);
      expect(dynRes.output).toContain("`import` is not available");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("concurrent calls preserve start order, script lines, full sizes, and filtered output", async () => {
    const dir = tempDir();
    try {
      const first = Promise.withResolvers<any>();
      const second = Promise.withResolvers<any>();
      const bothStarted = Promise.withResolvers<void>();
      const calls: string[] = [];
      const host: Host = async (method, params) => {
        if (method === "tools.list") return { tools: ECHO_SCHEMAS };
        if (method === "workspace.state") return { state: "rev-1" };
        if (method === "agent.run") {
          calls.push(String(params.prompt));
          if (calls.length === 2) bothStarted.resolve();
          return await (calls.length === 1 ? first.promise : second.promise);
        }
        throw new Error(`unexpected ${method}`);
      };
      const pending = executeScript(
        [
          'text("started");',
          "const count = 2;",
          'const a = agents.run({ agent: "hya-bare", prompt: "first" });',
          'const b = agents.run({ agent: "hya-bare", prompt: "second" });',
          "const values = await Promise.all([a, b]);",
          'console.log("kept", values.length);',
          'return values.filter(v => v.report.startsWith("kept")).map(v => v.report);',
        ].join("\n"),
        { host, session: "s-conc", call: "c-conc", configDir: dir, agentRun: true },
      );
      await bothStarted.promise;
      second.resolve({ handle: "h2", session: "ses2", status: "done", report: "discard" });
      first.resolve({ handle: "h1", session: "ses1", status: "done", report: "kept".repeat(1500) });
      const result = await pending;
      expect(result.ok).toBe(true);
      expect(calls).toEqual(["first", "second"]);
      expect(result.trace.map(({ seq, line, name }) => ({ seq, line, name }))).toEqual([
        { seq: 1, line: 3, name: "agents.run" },
        { seq: 2, line: 4, name: "agents.run" },
      ]);
      expect(result.output).toContain("<console_output>\nkept 2\n</console_output>");
      expect(result.output.indexOf("#1")).toBeLessThan(result.output.indexOf("#2"));
      expect(result.trace[0].output!.length).toBe(4000);
      const log = records(result.traceFile);
      expect(log[0]).toMatchObject({
        script: expect.stringContaining("const a = agents.run"),
        args: {},
        stored: null,
        options: DEFAULT_OPTIONS,
      });
      expect(log.at(-1).status).toBe("completed");
      expect(log.at(-1).output).toContain("kept".repeat(1500));
      expect(log.at(-1).output.split("<trace>")[0]).not.toContain("discard");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("host errors keep their messages, are traced, and can be caught", async () => {
    const dir = tempDir();
    try {
      const host: Host = async (method) => {
        if (method === "tools.list") return { tools: ECHO_SCHEMAS };
        if (method === "workspace.state") return { state: "rev-1" };
        throw new Error("Permission denied: /secret");
      };
      const result = await executeScript(
        'try { await agent({ agent: "hya-bare", prompt: "work" }); } catch (e) { text(e.message); }\nreturn "recovered";',
        { host, session: "s-err", call: "c-err", configDir: dir, agentRun: true },
      );
      expect(result.ok).toBe(true);
      expect(result.output).toContain("Permission denied: /secret\nrecovered");
      expect(result.trace[0]).toMatchObject({
        line: 1,
        ok: false,
        error: "Permission denied: /secret",
        result: null,
      });
      expect(result.output).toContain("-> error: Permission denied: /secret");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("uncaught failures retain partial output and write the complete trace", async () => {
    const dir = tempDir();
    try {
      const result = await executeScript(
        'text("before");\nawait agent({ agent: "hya-bare", prompt: "work" });\nconsole.log("log before");\nthrow new Error("broken");',
        { host: defaultHost(), session: "s-uncaught", call: "c-uncaught", configDir: dir, agentRun: true },
      );
      expect(result.ok).toBe(false);
      expect(result.output).toStartWith("Script failed in ");
      expect(result.output).toContain("before\n<console_output>\nlog before\n</console_output>");
      expect(result.output).toContain("Script error: broken");
      const log = records(result.traceFile);
      expect(log.at(-1)).toMatchObject({ status: "failed" });
      expect(log[1]).toMatchObject({ line: 2, ok: true, result: null });
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("unawaited calls are recorded as abandoned and cannot append after return", async () => {
    const dir = tempDir();
    try {
      const outstanding = Promise.withResolvers<Response>();
      const result = await executeScript(
        'models.classify({ state: {}, questions: { ready: { type: "bool", instructions: "Ready?" } } });\nreturn "finished";',
        {
          host: defaultHost(),
          session: "s-aband",
          call: "c-aband",
          configDir: dir,
          agentRun: false,
          judge: JUDGE,
          fetchImpl: (async () => outstanding.promise) as unknown as typeof fetch,
        },
      );
      expect(result.ok).toBe(true);
      expect(result.trace[0]).toMatchObject({ ok: false, error: "Abandoned when the script ended" });
      const saved = readFileSync(result.traceFile, "utf8");
      outstanding.resolve(Response.json({ answers: JEV_ANSWERS }));
      await Promise.resolve();
      expect(readFileSync(result.traceFile, "utf8")).toBe(saved);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("invalid helper input rejects inside the script and is recorded", async () => {
    const dir = tempDir();
    try {
      const result = await executeScript(
        "try { await agents.run(null as any); } catch (error) { return error.message; }",
        { host: defaultHost(), session: "s-badarg", call: "c-badarg", configDir: dir, agentRun: true },
      );
      expect(result.ok).toBe(false); // TS cast is invalid JS syntax, test plain JS below
      const jsResult = await executeScript(
        "try { await agents.run(null); } catch (error) { return error.message; }",
        { host: defaultHost(), session: "s-badarg", call: "c-badarg-2", configDir: dir, agentRun: true },
      );
      expect(jsResult.ok).toBe(true);
      expect(jsResult.output).toContain("agents.run requires an argument object");
      expect(jsResult.trace[0]).toMatchObject({ kind: "agent", ok: false, result: null });
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("truncation keeps output start/end, first/last trace lines, and full trace file", async () => {
    const dir = tempDir();
    try {
      const result = await executeScript(
        [
          '// @options: {"max_output_chars":3600}',
          'text("START" + "x".repeat(9000) + "END");',
          'for (let i = 0; i < 80; i++) await agent({ agent: "hya-bare", prompt: "y".repeat(5000) });',
        ].join("\n"),
        { host: defaultHost(), session: "s-trunc", call: "c-trunc", configDir: dir, agentRun: true },
      );
      expect(result.ok).toBe(true);
      expect(result.output.length).toBeLessThan(4800);
      expect(result.output).toContain("START");
      expect(result.output).toContain("END");
      expect(result.output).toContain("#1 L3");
      expect(result.output).toContain("#80 L3");
      expect(result.output).toContain("78 trace lines omitted");
      const log = records(result.traceFile);
      expect(log.length).toBe(82);
      expect(log.at(-1).output).toContain("x".repeat(9000));
      expect(log.slice(1, -1).every((entry) => entry.input.length <= 4000 && entry.output.length <= 4000)).toBe(true);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("executes tools.* and hides agent() when agentRun is false", async () => {
    const dir = tempDir();
    try {
      const res = await executeScript(
        'const a = await tools.echo({ value: args.msg }); const b = await tools.mcp__srv__read_file({ path: "a.txt" }); return { a, b, agentType: typeof agent, count: ALL_TOOLS.length, desc: describeTool("echo")?.name };',
        { host: defaultHost(), session: "s1", call: "c1", configDir: dir, args: { msg: "ok" }, agentRun: false },
      );
      expect(res.ok).toBe(true);
      expect(res.output).toContain('"value":"ok"');
      expect(res.output).toContain('"agentType":"undefined"');
      expect(res.output).toContain('"count":2');
      expect(res.output).toContain('"desc":"echo"');
      expect(readFileSync(res.traceFile, "utf8")).toContain("tools.echo");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("executes agent() and agents.run over generic agent.run when enabled", async () => {
    const dir = tempDir();
    try {
      const methods: string[] = [];
      const host: Host = async (method, params) => {
        methods.push(method);
        if (method === "tools.list") return { tools: ECHO_SCHEMAS };
        if (method === "workspace.state") return { state: "rev-1" };
        if (method === "agent.run") {
          return { handle: "h1", session: "ses_child", status: "done", report: `ran ${params.agent}` };
        }
        throw new Error(`unexpected ${method}`);
      };
      const res = await executeScript('const r = await agent({ agent: "hya-bare", prompt: "hello" }); return r;', {
        host,
        session: "s2",
        call: "c2",
        configDir: dir,
        agentRun: true,
      });
      expect(res.ok).toBe(true);
      expect(res.output).toContain("ran hya-bare");
      expect(methods).toEqual(["tools.list", "workspace.state", "agent.run", "workspace.state"]);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("deadlines and rejected options", () => {
  test("rejected @options still produce a failed result and a trace file", async () => {
    const dir = tempDir();
    try {
      const result = await executeScript('text("never");\n// @options: {}', {
        host: defaultHost(),
        session: "s-opt",
        call: "c-opt",
        configDir: dir,
        agentRun: false,
      });
      expect(result.ok).toBe(false);
      expect(result.output).toContain("@options must appear only on the first line");
      expect(records(result.traceFile).at(-1).status).toBe("failed");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("deadline ends a hanging async script and keeps partial output", async () => {
    const dir = tempDir();
    try {
      const result = await executeScript(
        '// @options: {"timeout_ms":250}\ntext("before hang");\nawait new Promise(() => {});',
        { host: defaultHost(), session: "s-hang", call: "c-hang", configDir: dir, agentRun: false },
      );
      expect(result.ok).toBe(false);
      expect(result.output).toContain("before hang");
      expect(result.output).toContain("Script timed out after 250 ms");
      expect(records(result.traceFile).at(-1).status).toBe("failed");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("deadline stops CPU loops after an awaited host call", async () => {
    const dir = tempDir();
    try {
      const result = await executeScript(
        '// @options: {"timeout_ms":300}\nawait agent({ agent: "hya-bare", prompt: "work" });\ntext("resumed");\nwhile (true) {}',
        { host: defaultHost(), session: "s-cpu", call: "c-cpu", configDir: dir, agentRun: true },
      );
      expect(result.ok).toBe(false);
      expect(result.output).toContain("resumed");
      expect(result.output).toContain("Script timed out after 300 ms");
      expect(result.trace[0].ok).toBe(true);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("deadline aborts in-flight host calls", async () => {
    const dir = tempDir();
    try {
      let aborted = false;
      const host: Host = async (method, _params, signal) => {
        if (method === "tools.list") return { tools: ECHO_SCHEMAS };
        if (method === "workspace.state") return { state: "rev-1" };
        return new Promise((_resolve, reject) => {
          signal.addEventListener("abort", () => {
            aborted = true;
            reject(signal.reason);
          });
        });
      };
      const res = await executeScript(
        '// @options: {"timeout_ms": 150}\nreturn await agent({ agent: "hya-bare", prompt: "slow" });',
        { host, session: "s4", call: "c4", configDir: dir, agentRun: true },
      );
      expect(res.ok).toBe(false);
      expect(res.output).toContain("Script timed out");
      expect(aborted).toBe(true);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("deadline aborts outstanding judge work", async () => {
    const dir = tempDir();
    try {
      let signal: AbortSignal | undefined;
      const result = await executeScript(
        '// @options: {"timeout_ms":250}\nawait models.classify({ state: {}, questions: { ready: { type: "bool", instructions: "Ready?" } } });',
        {
          host: defaultHost(),
          session: "s-jdl",
          call: "c-jdl",
          configDir: dir,
          agentRun: false,
          judge: JUDGE,
          fetchImpl: (async (_url: string | URL | Request, init?: RequestInit) => {
            signal = init?.signal as AbortSignal;
            return new Promise(() => {});
          }) as unknown as typeof fetch,
        },
      );
      expect(result.ok).toBe(false);
      expect(signal?.aborted).toBe(true);
      expect(result.output).toContain("Script timed out");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("saved scripts and input validation", () => {
  test("saves completed and failed scripts, lists, shows, and reruns with fresh args", async () => {
    const dir = tempDir();
    try {
      const ctx = { host: defaultHost(), session: "s-store", call: "c-store", configDir: dir, agentRun: false };
      expect((await executeInput({ list: true }, ctx)).output).toBe("Stored scripts:\n[]");

      const errorText = "START" + "x".repeat(300) + "END";
      const source = `// Repair this script\nif (args.fail) throw new Error(${JSON.stringify(errorText)});\nreturn args.who;\n`;
      const failed = await executeInput({ script: source, args: { fail: true }, save_as: "greet" }, ctx);
      expect(failed.ok).toBe(false);
      expect(failed.output).toContain("saved as greet");

      const traceFilesBefore = readdirSync(join(dir, "traces", "s-store"));
      const shown = await executeInput({ show: "greet" }, ctx);
      expect(shown.ok).toBe(true);
      expect(JSON.parse(shown.output)).toMatchObject({
        script: source,
        metadata: { name: "greet", description: "Repair this script", last_status: "failed", runs: 1 },
      });

      const listedFailed = await executeInput({ list: true }, ctx);
      const failedItem = JSON.parse(listedFailed.output.slice("Stored scripts:\n".length))[0];
      expect(failedItem.last_status).toBe("failed");
      expect(failedItem.last_error).toHaveLength(200);
      expect(failedItem.last_error).toStartWith("START");
      expect(failedItem.last_error).toEndWith("END (line 2)");
      // `show` and `list` must not execute scripts or add trace files.
      expect(readdirSync(join(dir, "traces", "s-store"))).toEqual(traceFilesBefore);

      const rerun = await executeInput({ run: "greet", args: { who: "world" } }, { ...ctx, call: "c-store-2" });
      expect(rerun.ok).toBe(true);
      expect(rerun.output).toContain("world");
      const listedOk = await executeInput({ list: true }, ctx);
      expect(JSON.parse(listedOk.output.slice("Stored scripts:\n".length))[0]).not.toHaveProperty("last_error");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("show and run of unknown script names return identical errors", async () => {
    const dir = tempDir();
    try {
      const ctx = { host: defaultHost(), session: "s-unk", call: "c-unk", configDir: dir, agentRun: false };
      for (const configDir of [dir, join(dir, "empty")]) {
        const runErr = await executeInput({ run: "unknown" }, { ...ctx, configDir }).catch((e) => e.message);
        const showErr = await executeInput({ show: "unknown" }, { ...ctx, configDir }).catch((e) => e.message);
        expect(runErr).toStartWith("Unknown script: unknown. Stored scripts:");
        expect(showErr).toBe(runErr);
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("rejects invalid script names before execution", async () => {
    const dir = tempDir();
    try {
      const ctx = { host: defaultHost(), session: "s-name", call: "c-name", configDir: dir, agentRun: false };
      for (const name of ["", "../escape", "Upper", "two words", "-start", "a".repeat(65), 12]) {
        for (const input of [{ script: 'throw new Error("must not run");', save_as: name }, { run: name }, { show: name }]) {
          await expect(executeInput(input, ctx)).rejects.toThrow(
            typeof name === "number" && !("script" in input) ? "input must be exactly one of" : "must match",
          );
        }
      }
      expect((await executeInput({ script: "return 1;", save_as: "a".repeat(64) }, ctx)).ok).toBe(true);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("wrong input-form combinations identify all four forms", async () => {
    const dir = tempDir();
    try {
      const ctx = { host: defaultHost(), session: "s-forms", call: "c-forms", configDir: dir, agentRun: false };
      for (const input of [
        null,
        [],
        {},
        { script: 1 },
        { run: 2 },
        { show: 2 },
        { list: false },
        { script: "return 1", run: "x" },
        { script: "return 1", list: true },
        { run: "x", save_as: "y" },
        { list: true, args: {} },
        { args: {} },
        { script: "return 1", extra: true },
        { script: "return 1", args: [] },
        { script: "return 1", args: null },
        { run: "x", args: "wrong" },
        { show: "x", args: {} },
        { show: "x", run: "x" },
        { show: "x", list: true },
        { show: "x", script: "return 1" },
        { show: "x", save_as: "x" },
      ]) {
        await expect(executeInput(input, ctx)).rejects.toThrow(
          "{script: string, args?: object, save_as?: string}, {run: string, args?: object}, {list: true}, or {show: string}",
        );
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("judge config and Jev classification", () => {
  test("validates judge configuration", () => {
    expect(parseJudgeConfig({})).toBeNull();
    expect(JUDGE).toEqual({
      endpoint: "https://api.typesafe.ai/v1/systemone",
      model: "jev-1.14.0",
      apiKey: "test-key",
      timeoutMs: 20_000,
    });
    expect(
      parseJudgeConfig({ judge: { api_key_file: "/etc/key", model: "fake/judge", timeout_ms: 123 } }, () => "from-file\n"),
    ).toMatchObject({ apiKey: "from-file", model: "fake/judge", timeoutMs: 123 });
    for (const raw of [
      null,
      { judge: {} },
      { judge: { api_key: "a", api_key_file: "/b" } },
      { judge: { api_key_file: "relative" } },
      { judge: { api_key: " " } },
      { judge: { api_key: "x", typo: 1 } },
      { judge: { api_key: "x", timeout_ms: 0 } },
    ]) {
      expect(() => parseJudgeConfig(raw)).toThrow();
    }
  });

  test("builds Jev request and parses bool/choice/score answers", async () => {
    const fetchImpl = (async (url: string | URL | Request, init?: RequestInit) => {
      expect(url).toBe(JUDGE.endpoint);
      expect(init?.method).toBe("POST");
      expect(init?.headers).toMatchObject({ authorization: "Bearer test-key" });
      const body = JSON.parse(init!.body as string);
      expect(body.model).toBe("jev-1.14.0");
      expect(body.questions.ready.type).toBe("noul");
      return Response.json({ answers: JEV_ANSWERS });
    }) as unknown as typeof fetch;

    const out = await classify(JUDGE, { state: ["source", { n: 3 }], questions: QUESTIONS }, new AbortController().signal, fetchImpl);
    expect(out.answers).toEqual({
      ready: { type: "bool", probability: 0.9 },
      kind: JEV_ANSWERS.kind,
      quality: JEV_ANSWERS.quality,
    });
    expect(buildJevRequest(JUDGE, { state: null, questions: { ready: QUESTIONS.ready } })).toMatchObject({ state: null });
    expect(parseJevAnswers({ answers: JEV_ANSWERS }, QUESTIONS).answers.ready).toEqual({
      type: "bool",
      probability: 0.9,
    });
  });

  test("no judge, HTTP errors, malformed answers, and fetch errors reject clearly", async () => {
    const signal = new AbortController().signal;
    await expect(classify(null, { state: {}, questions: QUESTIONS }, signal, FAKE_JUDGE_FETCH)).rejects.toThrow(
      "No judge configured",
    );
    await expect(
      classify(JUDGE, { state: {}, questions: QUESTIONS }, signal, (async () => new Response("denied", { status: 401 })) as unknown as typeof fetch),
    ).rejects.toThrow("HTTP 401");
    await expect(
      classify(JUDGE, { state: {}, questions: QUESTIONS }, signal, (async () => Response.json({ answers: {} })) as unknown as typeof fetch),
    ).rejects.toThrow("no answer for ready");
    await expect(
      classify(JUDGE, { state: {}, questions: QUESTIONS }, signal, (async () => {
        throw new Error("network offline");
      }) as unknown as typeof fetch),
    ).rejects.toThrow("network offline");
    expect(() => buildJevRequest(JUDGE, { state: {}, questions: { bad: { type: "wrong" } as any } })).toThrow();
  });

  test("classify trace formats compact decision summary and reports missing judge", async () => {
    const dir = tempDir();
    try {
      const compact = await executeScript(
        `return await models.classify({ state: "sample", questions: ${JSON.stringify({ kind: QUESTIONS.kind })} });`,
        {
          host: defaultHost(),
          session: "s-cls",
          call: "c-cls-1",
          configDir: dir,
          agentRun: false,
          judge: JUDGE,
          fetchImpl: FAKE_JUDGE_FETCH,
        },
      );
      expect(compact.ok).toBe(true);
      expect(compact.output).toContain("#1 L1 models.classify kind -> repair (p=0.97)");

      const full = await executeScript(
        `const state = { diff: "fix" };\nreturn await models.classify({ state, questions: ${JSON.stringify(QUESTIONS)} });`,
        {
          host: defaultHost(),
          session: "s-cls",
          call: "c-cls-2",
          configDir: dir,
          agentRun: false,
          judge: JUDGE,
          fetchImpl: FAKE_JUDGE_FETCH,
        },
      );
      expect(full.ok).toBe(true);
      expect(full.trace[0]).toMatchObject({ kind: "classify", line: 2, name: "models.classify", ok: true });
      expect(full.output).toContain("kind -> repair (p=0.97)");
      expect(full.output).toContain('"type":"bool","probability":0.9');

      const absent = await executeScript("return await models.classify({ state: {}, questions: {} });", {
        host: defaultHost(),
        session: "s-cls",
        call: "c-cls-3",
        configDir: dir,
        agentRun: false,
      });
      expect(absent.ok).toBe(false);
      expect(absent.output).toContain("No judge configured");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("generic agent.run contract", () => {
  test("runAgent invokes host agent.run directly and parses RESULT line", async () => {
    const seen: Array<{ method: string; params: Record<string, unknown> }> = [];
    const host: Host = async (method, params) => {
      seen.push({ method, params });
      return {
        handle: "hysec_1",
        session: "hysec_1",
        status: "done",
        report: 'Checked files.\nRESULT: {"count": 2}',
      };
    };
    const res = await runAgent(
      {
        agent: "hya-bare",
        prompt: "Count files",
        result: { count: "number of files" },
        model: "hya/offline",
        effort: "low",
        timeout_secs: 45,
      },
      host,
      new AbortController().signal,
    );
    expect(seen).toHaveLength(1);
    expect(seen[0].method).toBe("agent.run");
    expect(seen[0].params).toMatchObject({
      agent: "hya-bare",
      model: "hya/offline",
      effort: "low",
      timeout_secs: 45,
    });
    expect(String(seen[0].params.prompt)).toContain("RESULT: {...}");
    expect(res).toEqual({
      handle: "hysec_1",
      session: "hysec_1",
      status: "done",
      report: 'Checked files.\nRESULT: {"count": 2}',
      result: { count: 2 },
    });
  });

  test("parseAgentRunEnv handles boolean env strings", () => {
    expect(parseAgentRunEnv("1")).toBe(true);
    expect(parseAgentRunEnv("true")).toBe(true);
    expect(parseAgentRunEnv("0")).toBe(false);
    expect(parseAgentRunEnv("false")).toBe(false);
    expect(parseAgentRunEnv(undefined)).toBeUndefined();
    expect(parseAgentRunEnv("maybe")).toBeUndefined();
  });
});

describe("pre-run script diagnostics", () => {
  const makeTool = (name: string, properties: string[], required: string[], closed = false): ToolSchema => ({
    name,
    description: name,
    input_schema: {
      type: "object",
      properties: Object.fromEntries(properties.map((key) => [key, { type: "string" }])),
      required,
      ...(closed ? { additionalProperties: false } : {}),
    },
  });
  const CHECK_TOOLS = [
    makeTool("read", ["path", "offset", "limit"], ["path"]),
    makeTool("bash", ["command", "timeout"], ["command"], true),
    makeTool("ext__check-file", ["path"], ["path"]),
  ];
  const messages = (script: string, agentRun = true) =>
    checkScript(script, CHECK_TOOLS, { agentRun }).map(({ line, column, message }) => `${line}:${column} ${message}`);

  test("a rejected script makes no call and reports line and column", async () => {
    const dir = tempDir();
    try {
      const calls: string[] = [];
      const result = await executeScript('await tools.read({ path: "a" });\nconst b = await tools.read({ path: "x" };', {
        session: "check",
        call: "syntax",
        configDir: dir,
        agentRun: true,
        host: async (method, params) => {
          calls.push(method === "tools.list" ? method : String(params.name));
          return method === "tools.list" ? { tools: CHECK_TOOLS } : { output: "" };
        },
      });
      expect(result.ok).toBe(false);
      expect(calls).toEqual(["tools.list"]);
      expect(result.trace).toEqual([]);
      expect(result.output).toContain("made no call");
      expect(result.output).toContain(
        'L2:41: Expected ")" but found ";"\n  const b = await tools.read({ path: "x" };\n' + " ".repeat(42) + "^",
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("syntax errors on the first line report script columns, not wrapper offsets", () => {
    expect(messages("const a = [1,;")).toEqual(["1:13 Unexpected ;"]);
    expect(messages("x;\nconst a = [1,;")).toEqual(["2:13 Unexpected ;"]);
    expect(messages('["a"].map((p) => await tools.read({ path: p }));')).toEqual([
      '1:23 "await" can only be used inside an "async" function',
    ]);
  });

  test("checks unknown tools, missing required args, unknown args, and agent gating", () => {
    expect(messages('await tools.read_file({ path: "x" });')).toEqual([
      "1:12 tools.read_file does not exist; nearest callable tools: tools.read, tools.bash, tools.ext__check_file",
    ]);
    expect(messages('await tools.read({ file_path: "x" });')).toEqual([
      "1:12 tools.read: missing required argument `path` (given: file_path)",
    ]);
    expect(messages('await tools.bash({ cmd: "ls" });')).toEqual([
      "1:12 tools.bash: unknown argument `cmd`; it takes command, timeout",
      "1:12 tools.bash: missing required argument `command`",
    ]);
    expect(messages('await agents.run({ agent: "a", prompt: "p", timeout: 5 });')[0]).toContain(
      "agents.run: unknown argument `timeout`",
    );
    expect(messages("await models.classify({ state: 1 });")).toEqual([
      "1:13 models.classify: missing required argument `questions`",
    ]);

    const disabledDiag = checkScript('await agent({ agent: "hya-bare", prompt: "hi" });', CHECK_TOOLS, {
      agentRun: false,
    });
    expect(disabledDiag[0]?.message).toContain("child agent execution is not enabled");
    expect(disabledDiag[0]?.message).not.toContain("hya/multi-agent");

    const rendered = renderDiagnostics("require('fs');", checkScript("require('fs');", CHECK_TOOLS));
    expect(rendered).toContain("made no call");
  });

  test("unavailable globals are reported unless bound locally or probed with typeof", () => {
    expect(
      messages('const fs = require("fs");\nsetTimeout(() => {}, 1);\nimport("x");').map((text) => text.split(" ")[0]),
    ).toEqual(["1:11", "2:0", "3:0"]);
    expect(checkScript("const process = 1; return [process, typeof fetch];", CHECK_TOOLS)).toEqual([]);
    expect(
      checkScript(
        "const f = (setTimeout, { fetch }) => setTimeout + fetch; function g(Bun) { return Bun; } try {} catch (require) { require; }",
        CHECK_TOOLS,
      ),
    ).toEqual([]);
  });

  test("valid JS constructs pass: templates, regexes, comments, shorthand, spread, computed keys", () => {
    expect(
      checkScript(
        [
          "// tools.nope({}) in a comment",
          'const text = "tools.nope({})", tpl = `a ${ `b ${ { x: tools.read } && 1 }` } tools.nope()`;',
          "const re = /tools\\.nope\\(/g, half = 4 / 2 / 1;",
          'const path = args.path ?? "README.md";',
          "const a = await tools.read({ path });",
          'const b = await tools.read({ ...args, limit: "1" });',
          'const c = await tools.read({ ["path"]: path });',
          'const d = await tools.bash({ command: "ls", timeout: "1" });',
          'const e = await tools.ext__check_file({ "path": path });',
          "const f = await tools.read(args);",
          'const g = await agents.run({ agent: "hya-bare", prompt: `where ${path}`, result: { file: "f" } });',
          "return [a, b, c, d, e, f, g, re, text, tpl, half];",
        ].join("\n"),
        CHECK_TOOLS,
        { agentRun: true },
      ),
    ).toEqual([]);
  });

  test("a runtime failure names its script line", async () => {
    const dir = tempDir();
    try {
      const result = await executeScript("const a = 1;\nconst b = null;\nreturn b.field;", {
        session: "check",
        call: "runtime",
        configDir: dir,
        agentRun: false,
        host: async () => ({ tools: CHECK_TOOLS }),
      });
      expect(result.ok).toBe(false);
      expect(result.output).toMatch(/Script error: .*\(line 3\)/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("initializeResult, CapabilityClient, and stdio child process", () => {
  test("initializeResult advertises agents.run only when agentRun is true", () => {
    const off = initializeResult({ agentRun: false });
    const on = initializeResult({ agentRun: true });
    expect(off.plugin.id).toBe("code-mode");
    expect(off.tools[0].name).toBe("run");
    expect(off.tools[0].description).not.toContain("agents.run");
    expect(on.tools[0].description).toContain("agents.run");
  });

  test("CapabilityClient correlates responses and errors", async () => {
    const frames: Record<string, unknown>[] = [];
    const client = new CapabilityClient((frame) => frames.push(frame));
    const signal = new AbortController().signal;
    const p1 = client.call("tok", "s", "c", "tools.list", {}, signal);
    const p2 = client.call("tok", "s", "c", "agent.run", { agent: "hya-bare" }, signal);
    expect(frames).toHaveLength(2);
    expect(client.accept({ id: 2, result: { status: "done" } })).toBe(true);
    expect(client.accept({ id: 1, error: { code: -1, message: "boom" } })).toBe(true);
    expect(await p2).toEqual({ status: "done" });
    await expect(p1).rejects.toThrow("boom");
  });

  test("child process respects HYA_CODE_MODE_AGENT_RUN=0 and =1 over stdio", async () => {
    for (const envVal of ["0", "1"] as const) {
      const dir = tempDir();
      try {
        const proc = Bun.spawn(["bun", "run", join(import.meta.dir, "runtime.ts")], {
          stdin: "pipe",
          stdout: "pipe",
          stderr: "pipe",
          env: { ...process.env, HYA_BUNDLE_CONFIG_DIR: dir, HYA_CODE_MODE_AGENT_RUN: envVal },
        });
        const reader = proc.stdout.getReader();
        const decoder = new TextDecoder();
        let buf = "";
        const nextFrame = async (): Promise<any> => {
          for (;;) {
            const nl = buf.indexOf("\n");
            if (nl >= 0) {
              const line = buf.slice(0, nl);
              buf = buf.slice(nl + 1);
              if (line.trim()) return JSON.parse(line);
            }
            const chunk = await reader.read();
            if (chunk.done) throw new Error("unexpected EOF");
            buf += decoder.decode(chunk.value, { stream: true });
          }
        };
        const send = (frame: unknown) => {
          proc.stdin.write(JSON.stringify(frame) + "\n");
          proc.stdin.flush();
        };

        send({ jsonrpc: "2.0", id: 1, method: "initialize", params: {} });
        const init = await nextFrame();
        expect(init.result.plugin.id).toBe("code-mode");
        expect(init.result.tools[0].description.includes("agents.run")).toBe(envVal === "1");

        send({
          jsonrpc: "2.0",
          id: 2,
          method: "tool/call",
          params: {
            tool: "run",
            session: "stdio-s",
            call: "stdio-c",
            host_capability: "cap-tok",
            input: { script: 'return await agent({ agent: "hya-bare", prompt: "hi" });' },
          },
        });
        const listReq = await nextFrame();
        expect(listReq.params.method).toBe("tools.list");
        send({ jsonrpc: "2.0", id: listReq.id, result: { tools: ECHO_SCHEMAS } });

        if (envVal === "0") {
          const reply = await nextFrame();
          expect(reply.result.ok).toBe(false);
          expect(reply.result.output).toContain("child agent execution is not enabled");
        } else {
          const stateBefore = await nextFrame();
          expect(stateBefore.params.method).toBe("workspace.state");
          send({ jsonrpc: "2.0", id: stateBefore.id, result: { state: "rev-0" } });

          const agentReq = await nextFrame();
          expect(agentReq.params.method).toBe("agent.run");
          expect(agentReq.params.params).toMatchObject({ agent: "hya-bare", prompt: "hi" });
          send({
            jsonrpc: "2.0",
            id: agentReq.id,
            result: { handle: "hysec_9", session: "hysec_9", status: "done", report: "stdio ok" },
          });

          const stateAfter = await nextFrame();
          expect(stateAfter.params.method).toBe("workspace.state");
          send({ jsonrpc: "2.0", id: stateAfter.id, result: { state: "rev-0" } });

          const reply = await nextFrame();
          expect(reply.result.ok).toBe(true);
          expect(reply.result.output).toContain("stdio ok");
        }

        send({ jsonrpc: "2.0", id: 3, method: "shutdown", params: {} });
        const shut = await nextFrame();
        expect(shut.id).toBe(3);
        proc.stdin.end();
        await proc.exited;
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    }
  });
});
