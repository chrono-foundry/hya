// One instance per offline root run. No shell execution, log reads or job
// ownership here. The host retains process lifetimes, permissions and cleanup.
type Row = Record<string, unknown>;
const row = (x: unknown): x is Row => !!x && typeof x === "object" && !Array.isArray(x);
const integer = (x: unknown): x is number => typeof x === "number" && Number.isSafeInteger(x);
const keys = (x: Row, allowed: string[]) => Object.keys(x).every(k => allowed.includes(k));

function wait(input: unknown): input is { op: "wait"; timeout?: number; ids?: string[] } {
  return row(input) && input.op === "wait" && keys(input, ["op", "timeout", "ids"])
    && (input.timeout === undefined || integer(input.timeout) && input.timeout >= 1 && input.timeout <= 3600)
    && (input.ids === undefined || Array.isArray(input.ids) && input.ids.every(id => typeof id === "string"));
}

function foregroundBash(input: unknown): input is Row & { command: string; timeout?: number } {
  return row(input) && input.background !== true && !input.service && !input.tty
    && typeof input.command === "string"
    && keys(input, ["command", "background", "tty", "service", "timeout", "cwd", "notify"])
    && (input.cwd === undefined || typeof input.cwd === "string")
    && (input.notify === undefined || input.notify === "")
    && (input.timeout === undefined || (integer(input.timeout) && input.timeout >= 1 && input.timeout <= 86400));
}

// Compare exact invocations. Never rewrite shell text or conflate cwd, terminal,
// service, notification or lifetime settings. The key lives only in this process.
function launchKey(input: unknown): string | undefined {
  if (!row(input) || input.background !== true || typeof input.command !== "string"
    || !keys(input, ["command", "background", "tty", "service", "timeout", "cwd", "notify"])
    || (input.tty !== undefined && input.tty !== false)
    || (input.service !== undefined && input.service !== false)
    || (input.cwd !== undefined && typeof input.cwd !== "string")
    || (input.notify !== undefined && typeof input.notify !== "string")
    || (input.timeout !== undefined && (!integer(input.timeout) || input.timeout < 1 || input.timeout > 86400))) return;
  return JSON.stringify([input.command, input.cwd, input.timeout, input.notify || null]);
}

type Sample = { percent: number; at: number };
type Job = { key: string; path: string; offset: number; samples: Sample[] };
type Call = { waiting: boolean; launch?: string };

function observeLog(job: Job, data: Row, text: string, at: number) {
  const { lineStart, lineEnd, nextOffset, totalLines } = data;
  if (!integer(lineStart) || !integer(lineEnd) || !integer(totalLines)
    || lineStart < 0 || lineStart > lineEnd || lineEnd > totalLines) return;
  if (totalLines < job.offset - 1) {
    job.offset = 1;
    job.samples = [];
  }
  // An out-of-order page never jumps past a gap. At EOF the host omits
  // nextOffset. Reread the last line since it can still be incomplete.
  if (lineStart > job.offset || lineEnd < job.offset) return;
  job.offset = nextOffset === lineEnd + 1 && lineEnd < totalLines ? nextOffset : Math.max(1, lineEnd);
  if (data.truncated !== false || lineEnd !== totalLines) return;
  // Only a standalone, explicit progress marker at the live end of this log
  // is a sample. Do not infer progress from arbitrary percentages or notices.
  const last = text.trimEnd().split("\n").at(-1) ?? "";
  const match = /^progress\s*[:=]\s*(\d{1,3}(?:\.\d+)?)%$/i.exec(last);
  if (!match || Number(match[1]) > 100) return;
  const percent = Number(match[1]);
  const prev = job.samples.at(-1);
  if (prev && prev.percent === percent) return;
  if (prev && (prev.percent > percent || prev.at >= at)) job.samples = [];
  job.samples.push({ percent, at });
  if (job.samples.length > 3) job.samples.shift();
}

function estimate(samples: Sample[], now: number): number | null {
  const [a, b, c] = samples;
  if (!a || !b || !c || c.percent >= 100) return null;
  const first = b.at - a.at, last = c.at - b.at;
  if (Math.min(first, last) < 1000 || now - c.at > 2 * last) return null;
  const slow = (b.percent - a.percent) / first, recent = (c.percent - b.percent) / last;
  if (Math.max(slow, recent) > 1.25 * Math.min(slow, recent)) return null;
  const seconds = Math.ceil((100 - c.percent) / Math.min(slow, recent) / 1000);
  return Number.isSafeInteger(seconds) ? seconds : null;
}

function appendNote(output: Row, note: string): Row {
  if (typeof output.output !== "string") return output;
  const sep = output.output.length > 0 && !output.output.endsWith("\n") ? "\n" : "";
  return { ...output, output: output.output + sep + note };
}

export class RunBudget {
  private readonly origin: number;
  private readonly reserve: number;
  private readonly jobs = new Map<string, Job>();
  private readonly calls = new Map<string, Call>();
  private firstChat?: number;
  private firstTool?: number;
  private firstResult?: number;
  private lastResult?: number;
  private uncertainJobs = false;
  private last: number;
  private waitMs = 0;
  private toolMs = 0;
  private overlapMs = 0;
  private shortened = 0;
  private shortenedFg = 0;
  private duplicates = 0;
  private completed = 0;
  private warned = false;

  constructor(
    private readonly totalSeconds: number,
    private readonly now: () => number = () => performance.now(),
    private readonly elapsedMs = 0,
  ) {
    this.origin = now() - elapsedMs;
    this.last = elapsedMs;
    // Match RunDeadline::final_window, capped for very short runs. This is
    // a single window at the end, never an expense charged to each wait.
    this.reserve = Math.ceil(Math.min(totalSeconds / 4, 600, Math.max(90, totalSeconds * 0.12)));
  }

  private tick() {
    const at = Math.max(this.last, Math.floor(this.now() - this.origin));
    const delta = at - this.last;
    if (this.calls.size > 1) this.overlapMs += delta;
    if (this.calls.size) {
      // Concurrent work counts once. Only charge time exclusively blocked in
      // job.wait to the waiting bucket.
      if ([...this.calls.values()].every(c => c.waiting)) this.waitMs += delta;
      else this.toolMs += delta;
    }
    this.last = at;
    return at;
  }

  private limits(at: number, explicit = true) {
    const remaining = Math.max(0, Math.floor(this.totalSeconds - at / 1000));
    // See builtins/job.rs. Supplying a timeout changes the host cap from
    // one fifth to two fifths, so preserve the *original* implicit cap.
    const host = Math.floor(this.totalSeconds / 5 * (explicit ? 2 : 1));
    const limit = Math.max(0, Math.min(120, host, remaining - this.reserve));
    return { remaining, host, limit };
  }

  private syncRunningJobs(runningJobs: unknown, active: Set<string>) {
    if (!Array.isArray(runningJobs)) return;
    const liveIds = new Set(runningJobs.filter((id): id is string => typeof id === "string"));
    this.uncertainJobs = [...liveIds].some(id => !this.jobs.has(id));
    for (const id of [...this.jobs.keys()]) {
      if (!liveIds.has(id) && this.jobs.delete(id)) {
        this.completed++;
        active.delete(id);
      }
    }
  }

  private takeReserveWarning(at: number): string | undefined {
    const { remaining } = this.limits(at);
    if (this.warned || remaining > this.reserve) return;
    this.warned = true;
    return `[oneshot] Only ${remaining}s remain. Check existing outputs, finish corrections and verify delivery now. Avoid new long jobs.`;
  }

  before(tool: string, input: unknown, call?: string): { input: unknown; veto?: string } {
    const at = this.tick();
    this.firstTool ??= at;
    const launch = tool === "bash" ? launchKey(input) : undefined;
    if (launch) {
      const live = [...this.jobs].find(([, j]) => j.key === launch);
      const pending = [...this.calls].some(([id, c]) => c.launch === launch && id !== call);
      if (live || pending) {
        this.duplicates++;
        const state = live ? `already started as ${live[0]}` : "is being started";
        return { input, veto: `Identical background command ${state}. Use job list to confirm its status, then reuse the original job and inspect its output before retrying.` };
      }
    }
    let adjusted = input;
    const waiting = tool === "job" && wait(input);
    if (waiting) {
      const { remaining, limit } = this.limits(at, input.timeout !== undefined);
      if (limit === 0) {
        return { input, veto: `No whole second available for waiting (${remaining}s left). Use job list, inspect saved outputs and finish verification now.` };
      }
      if ((input.timeout ?? 300) > limit) {
        adjusted = { ...input, timeout: limit };
        this.shortened++;
      }
    } else if (tool === "bash" && foregroundBash(input)) {
      const { remaining, host } = this.limits(at, input.timeout !== undefined);
      if (remaining > 0) {
        const hostCap = Math.max(1, host);
        const fgCap = remaining > this.reserve
          ? Math.max(1, Math.min(hostCap, Math.max(Math.min(15, remaining), remaining - this.reserve)))
          : Math.max(1, Math.min(30, hostCap, Math.max(1, Math.floor(remaining / 2))));
        if ((input.timeout ?? 120) > fgCap) {
          adjusted = { ...input, timeout: fgCap };
          this.shortenedFg++;
        }
      }
    }
    if (call) this.calls.set(call, { waiting, launch });
    return { input: adjusted };
  }

  after(tool: string, input: unknown, output: unknown, call?: string, runningJobs?: unknown): unknown {
    const at = this.tick();
    this.firstResult ??= at;
    this.lastResult = at;
    if (call) this.calls.delete(call);
    const background = tool === "bash" && row(input) && input.background === true && !input.service;
    if (!row(output) || !row(output.metadata) || typeof output.output !== "string") {
      if (background && output !== undefined) this.uncertainJobs = true;
      this.syncRunningJobs(runningJobs, new Set());
      return output;
    }
    let result: Row = output;
    const data = output.metadata;
    const active = new Set<string>();
    if (tool === "read") {
      for (const job of this.jobs.values()) {
        if (job.path === data.path) observeLog(job, data, output.output, at);
      }
      this.syncRunningJobs(runningJobs, active);
      const warn = this.takeReserveWarning(at);
      return warn ? appendNote(result, warn) : result;
    }
    if (tool === "bash") {
      const key = launchKey(input), id = data.jobId;
      if (key && data.background === true && data.tty === false && data.service === false
          && typeof data.logPath === "string" && typeof id === "string" && id && output.job_id === id) {
        this.jobs.set(id, { key, path: data.logPath, offset: 1, samples: [] });
        active.add(id);
      } else if (background) {
        this.uncertainJobs = true;
      }
    } else if (tool === "job" && row(input) && (input.op === "list" || input.op === "stop" || input.op === "wait")
        && Array.isArray(data.jobs)) {
      if (input.op === "list") this.uncertainJobs = false;
      for (const entry of [...data.jobs, ...(Array.isArray(data.running) ? data.running : [])]) {
        if (!row(entry) || typeof entry.id !== "string") continue;
        if (!this.jobs.has(entry.id)) {
          if (entry.running === true && entry.service !== true) this.uncertainJobs = true;
          continue;
        }
        if (entry.running === false && this.jobs.delete(entry.id)) {
          this.completed++;
          active.delete(entry.id);
        } else if (entry.running === true) active.add(entry.id);
      }
    }
    this.syncRunningJobs(runningJobs, active);
    if (active.size) {
      const { remaining, limit } = this.limits(at);
      const summaries = [...active].map(id => {
        const job = this.jobs.get(id)!;
        const progress = job.samples.at(-1)?.percent;
        const eta = estimate(job.samples, at);
        const forecast = eta === null ? "unknown" : `~${eta}s${eta > remaining - this.reserve ? " (past reserve)" : ""}`;
        return `${id} read offset=${job.offset}, progress=${progress === undefined ? "unknown" : progress + "%"}, ETA=${forecast}`;
      });
      const receipt = `[oneshot] ${remaining}s left, reserve ${this.reserve}s for delivery, next wait at most ${limit}s. ${summaries.join("; ")}. Check saved outputs before waiting. Progress does not verify delivery.`;
      result = appendNote(result, receipt);
    }
    const warn = this.takeReserveWarning(at);
    if (warn) result = appendNote(result, warn);
    return result;
  }

  jobsPending(): boolean | undefined {
    if (this.jobs.size || [...this.calls.values()].some(c => c.launch)) return true;
    return this.uncertainJobs ? undefined : false;
  }

  elapsedFraction(): number {
    return Math.min(1, this.tick() / (1000 * this.totalSeconds));
  }

  onChat(): void {
    const at = this.tick();
    this.firstChat ??= at;
    // A later hook may have vetoed a call without an after hook. The next
    // model round ends the pending-launch scope. Confirmed jobs persist.
    this.calls.clear();
  }

  checkpoint(): string {
    const at = this.tick();
    this.firstChat ??= at;
    this.calls.clear();
    return this.takeReserveWarning(at) ?? "";
  }

  // Monotonic milestones from run start, disjoint wall time and overlap.
  // Missing milestones stay absent. No command, paths, logs or identifiers.
  timing(): Record<string, number> {
    const at = this.tick();
    return {
      budgetMs: this.totalSeconds * 1000, startupMs: this.elapsedMs, elapsedMs: at,
      remainingMs: Math.max(0, this.totalSeconds * 1000 - at), reserveMs: this.reserve * 1000,
      ...(this.firstChat === undefined ? {} : { firstChatParamsMs: this.firstChat }),
      ...(this.firstTool === undefined ? {} : { firstToolMs: this.firstTool }),
      ...(this.firstResult === undefined ? {} : { firstToolResultMs: this.firstResult }),
      ...(this.firstChat === undefined || this.firstTool === undefined || this.firstTool < this.firstChat
        ? {} : { chatToFirstToolMs: this.firstTool - this.firstChat }),
      ...(this.lastResult === undefined || this.calls.size ? {} : { sinceLastResultMs: at - this.lastResult }),
      toolMs: this.toolMs, waitMs: this.waitMs, overlapMs: this.overlapMs,
      outsideToolsMs: at - this.elapsedMs - this.toolMs - this.waitMs,
      shortenedWaits: this.shortened, shortenedForegroundTimeouts: this.shortenedFg,
      duplicateLaunchesAvoided: this.duplicates,
      observedCompletions: this.completed, unconfirmedJobs: this.jobs.size,
    };
  }
}
