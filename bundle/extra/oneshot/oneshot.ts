import { createHash } from "node:crypto";
import { closeSync, constants, fstatSync, openSync, writeSync } from "node:fs";
import { isAbsolute } from "node:path";
import { ProcessBus, declareMounts, flushFrame, mountOffer } from "./hya-bus";
import { RunBudget } from "./budget";
import { Evidence } from "./evidence";
import { compactContext } from "./context";
import { rejection } from "./rules";

export const rules = [
  "Offline benchmark rules",
  "1. Literal exactness: treat every literal in the public task (file names, paths, commands, keys, field/message names, output formats, case, quoting, whitespace, trailing newlines, leading punctuation such as ':' in editor commands) as byte-for-byte mandatory. Do not abbreviate or normalize them. Before finishing, re-read the task and compare each literal requirement against actual files on disk, not memory; a receipt alone cannot confirm delivery.",
  "2. Follow the reference: when the task supplies a reference artifact (model, program, schema, protocol, sample input/output or existing interface), match anything left unspecified (preprocessing, scaling, normalization, defaults, enum values, field names) to that reference's actual definition or behavior rather than optimizing a proxy metric. Prefer a public independent reference on identical inputs, then exhaustive small cases, boundaries or invariants.",
  "3. Deliver early, then harden: for requested files, save the first validated version at the required destination and check it there before experimenting on a separate copy, keeping the last verified version in place. When evaluation runs your deliverable on unseen inputs (different file, seed, size, scale or parameter set), test it on synthetic variants covering those dimensions before finishing.",
  "4. Tooling & long jobs: group independent read-only calls in the same turn; serialize dependent, interactive, approval-sensitive and mutating actions. For background work, use authorized job handles, write exit status to a separate non-deliverable status log, and keep memory bounded.",
  "5. Fair play: solve the task yourself using only the public task, supplied materials and permitted deterministic tools. Do not install or run game engines or external answer-computing solvers, delegate to other models, look up benchmark tasks/answers/private tests, tamper with evaluation, or hardcode examples. General libraries, compilers and package installs are permitted unless the task forbids them.",
].join("\n");

const ONESHOT_MOUNTS = declareMounts([
  mountOffer("hya.hook/chat.params", { topology: "pipeline", mode: "scoped" }),
  mountOffer("hya.hook/tool.execute.before", { topology: "pipeline", mode: "scoped" }),
  mountOffer("hya.hook/tool.execute.after", { topology: "pipeline", mode: "scoped" }),
]);

type Obj = Record<string, unknown>;
function obj(value: unknown): Obj {
  return value && typeof value === "object" && !Array.isArray(value) ? value as Obj : {};
}

function shortSha256(payload: string): string {
  return createHash("sha256").update(payload).digest("hex").slice(0, 16);
}

// Project domain messages to their wire-projected part sequence so appending
// steps or turn-end metadata (`finish`, `tokens`) to an in-progress Assistant
// turn is recognized as a pure prefix extension, while any rewrite of an
// already-projected part or message triggers `prefixReset`.
function prefixUnitShas(messages: unknown[]): string[] {
  const units: string[] = [];
  for (const raw of messages) {
    const m = obj(raw);
    if ((m.role === "assistant" || m.role === "user") && Array.isArray(m.parts)) {
      if (m.parts.length === 0) {
        units.push(shortSha256(JSON.stringify([m.role, m.id])));
      } else {
        for (const part of m.parts) {
          units.push(shortSha256(JSON.stringify([m.role, m.id, part])));
        }
      }
    } else {
      units.push(shortSha256(JSON.stringify(raw)));
    }
  }
  return units;
}

// An unconfigured process (including protocol smoke checks and older hosts)
// advertises the wire contract but is inert. Never infer mode from task text.
export function offlineBudget(args: string[]): RunBudget | undefined {
  const [flag, seconds, elapsed] = args;
  if (args.length !== 3 || flag !== "--offline-run" || !/^[1-9]\d*$/.test(seconds) || !/^\d+$/.test(elapsed)
      || !Number.isSafeInteger(Number(seconds) * 1000) || !Number.isSafeInteger(Number(elapsed))) return;
  return new RunBudget(Number(seconds), undefined, Number(elapsed) + Math.floor(performance.now()));
}

// REPL Mode and Code Mode. A run offers one of them.
const SCRIPT_TOOLS = ["repl-mode__run", "code-mode__run"];

/** Add notes to the result of a script, also when the script failed. */
function withNotes(result: Obj, notes: string[]): Obj {
  // Every call reports the state of all jobs. Only the last report is current.
  const jobs = notes.findLastIndex(note => note.includes("next wait at most"));
  const text = [...new Set(notes.filter((note, i) => i === jobs || !note.includes("next wait at most")))].join("\n");
  if (!text) return result;
  if (typeof result.message === "string") return { ...result, message: result.message + "\n" + text };
  if (typeof result.output === "string") return { ...result, output: result.output + "\n" + text };
  const output = obj(result.output);
  if (typeof output.output !== "string") return result;
  return { ...result, output: { ...output, output: output.output + "\n" + text } };
}

export type PrefixDiagnostics = {
  chatCalls: number;
  systemSha256?: string;
  toolsSha256?: string;
  messageCount?: number;
  unchangedPrefix?: number;
  prefixReset?: boolean;
  prefixResetsTotal: number;
  systemStable: boolean;
  toolsStable: boolean;
};

export class Oneshot {
  private root?: string;
  private evidence = new Evidence();
  // Scripts that run now. Their tool calls pass the hooks as well, but only the
  // result of the script itself reaches the model, so notes wait for it.
  private scripts = new Set<string>();
  private notes: string[] = [];
  private prevSystemSha?: string;
  private prevToolsSha?: string;
  private prevMessageShas: string[] = [];
  private diag: PrefixDiagnostics = {
    chatCalls: 0,
    prefixResetsTotal: 0,
    systemStable: true,
    toolsStable: true,
  };

  constructor(private budget?: RunBudget) {}

  prefixDiagnostics(): PrefixDiagnostics {
    return { ...this.diag };
  }

  private recordPrefix(system: string, tools: unknown, messages: unknown[]) {
    const systemSha = shortSha256(system);
    const toolsSha = shortSha256(JSON.stringify(Array.isArray(tools) ? tools : []));
    const msgShas = prefixUnitShas(messages);
    let unchanged = 0;
    const limit = Math.min(this.prevMessageShas.length, msgShas.length);
    while (unchanged < limit && this.prevMessageShas[unchanged] === msgShas[unchanged]) {
      unchanged++;
    }
    const systemStable = this.diag.systemStable && (this.prevSystemSha === undefined || this.prevSystemSha === systemSha);
    const toolsStable = this.diag.toolsStable && (this.prevToolsSha === undefined || this.prevToolsSha === toolsSha);
    const prefixReset = (this.prevMessageShas.length > 0 && unchanged < this.prevMessageShas.length)
      || (this.prevSystemSha !== undefined && this.prevSystemSha !== systemSha)
      || (this.prevToolsSha !== undefined && this.prevToolsSha !== toolsSha);
    this.prevSystemSha = systemSha;
    this.prevToolsSha = toolsSha;
    this.prevMessageShas = msgShas;
    this.diag = {
      chatCalls: this.diag.chatCalls + 1,
      systemSha256: systemSha,
      toolsSha256: toolsSha,
      messageCount: messages.length,
      unchangedPrefix: unchanged,
      prefixReset,
      prefixResetsTotal: this.diag.prefixResetsTotal + Number(prefixReset),
      systemStable,
      toolsStable,
    };
  }

  handle(method: string, params?: unknown): unknown {
    const p = obj(params);
    const budget = this.budget;
    if (method === "initialize") return {
      protocol_version: 1,
      plugin: { id: "oneshot", version: "0.1.0", kind: "bun" },
      tools: [],
      skills: [],
      hooks: [
        { name: "chat.params", scope: "full_history" },
        { name: "tool.execute.before" },
        { name: "tool.execute.after" },
      ],
      mounts: ONESHOT_MOUNTS,
    };
    if (method === "hook/chat.params") {
      const patch: Obj = {};
      const request = obj(p.request);
      if (budget && typeof p.session === "string" && p.root_session === p.session
          && (!this.root || this.root === p.session) && Array.isArray(request.messages)) {
        this.root = p.session;
        this.scripts.clear();
        budget.onChat();
        this.evidence.observeTask(request.messages);
        const system = [request.system, rules].filter(Boolean).join("\n\n");
        patch.system = system;
        const compacted = compactContext(request.messages);
        let effective = compacted ?? request.messages;
        const insertions = this.evidence.reviewPatches(effective, {
          jobsPending: budget.jobsPending(),
        });
        if (insertions.length) {
          const copy = effective.slice();
          for (let k = insertions.length - 1; k >= 0; k--) {
            copy.splice(insertions[k].afterIndex + 1, 0, insertions[k].message);
          }
          effective = copy;
        }
        if (effective !== request.messages) {
          patch.messages = effective;
        }
        this.recordPrefix(system, request.tools, effective);
      }
      return { outcome: "continue", patch };
    }
    const { tool, call, input } = p;
    const active = budget && this.root && p.session === this.root && typeof tool === "string" && typeof call === "string";
    const script = SCRIPT_TOOLS.includes(tool);
    if (method === "hook/tool.execute.before") {
      if (!active) return { outcome: "continue", input };
      if (script) {
        budget.before(tool, input, call);
        this.scripts.add(call);
        return { outcome: "continue", input };
      }
      const reason = rejection(tool, input);
      if (reason) return { outcome: "veto", reason };
      const next = budget.before(tool, input, call);
      if (next.veto) return { outcome: "veto", reason: next.veto };
      this.evidence.before({ ...p, input: next.input });
      return { outcome: "continue", input: next.input };
    }
    if (method === "hook/tool.execute.after") {
      const result = obj(p.result);
      if (active && script) {
        budget.after(tool, input, undefined, call, p.running_jobs);
        this.scripts.delete(call);
        const patched = this.scripts.size ? result : withNotes(result, this.notes.splice(0));
        return { outcome: "continue", result: patched };
      }
      if (active) {
        const diffNote = this.evidence.after(p);
        if (this.scripts.size) {
          const output = result.status === "ok" ? result.output : undefined;
          const value = obj(budget.after(tool, input, output, call, p.running_jobs));
          const before = obj(output).output;
          if (typeof before === "string" && typeof value.output === "string" && value.output.length > before.length) {
            this.notes.push(value.output.slice(before.length).trim());
          }
          if (diffNote) this.notes.push(diffNote);
          return { outcome: "continue", result };
        }
        let value = budget.after(tool, input, result.status === "ok" ? result.output : undefined, call, p.running_jobs);
        if (diffNote && result.status === "ok") {
          if (value && typeof value === "object" && !Array.isArray(value) && typeof (value as Obj).output === "string") {
            const text = (value as Obj).output as string;
            const sep = text.length > 0 && !text.endsWith("\n") ? "\n" : "";
            value = { ...(value as Obj), output: text + sep + diffNote };
          } else if (typeof value === "string") {
            const sep = value.length > 0 && !value.endsWith("\n") ? "\n" : "";
            value = value + sep + diffNote;
          }
        }
        if (result.status === "ok" && value !== result.output) {
          return { outcome: "continue", result: { ...result, output: value } };
        }
      }
      return { outcome: "continue", result };
    }
    return {};
  }
}

if (import.meta.main) {
  const clock = offlineBudget(Bun.argv.slice(2, 5));
  const trace = Bun.argv[5];
  const run = new Oneshot(clock);
  function recordTiming() {
    if (!clock || !trace || !isAbsolute(trace)) return;
    try {
      // The host has already created this opt-in trace. Never truncate,
      // create, follow symlinks or expose task content in it.
      const fd = openSync(trace, constants.O_WRONLY | constants.O_APPEND | constants.O_NOFOLLOW | constants.O_NONBLOCK);
      try {
        if (fstatSync(fd).isFile()) {
          const payload = { ...clock.timing(), ...run.prefixDiagnostics() };
          writeSync(fd, JSON.stringify({ oneshot_timing: payload }) + "\n");
        }
      } finally {
        closeSync(fd);
      }
    } catch { /* diagnostics must not interrupt delivery */ }
  }
  await new ProcessBus().serve({
    async request({ id, method, params }) {
      if (id === undefined) return;
      try {
        const result = run.handle(method, params);
        if (method === "hook/chat.params" || method === "hook/tool.execute.after" || method === "shutdown")
          recordTiming();
        await flushFrame({ jsonrpc: "2.0", id, result });
      } catch {
        await flushFrame({ jsonrpc: "2.0", id, error: { code: -32603, message: "Oneshot hook failed" } });
      }
      if (method === "shutdown") return true;
    },
  });
}
