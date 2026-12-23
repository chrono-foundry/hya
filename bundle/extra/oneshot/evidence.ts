// Per-run, observational only. Never open a file or run a checker on the user's behalf.
type RecordValue = Record<string, unknown>;
function object(value: unknown): RecordValue {
  return value && typeof value === "object" && !Array.isArray(value) ? value as RecordValue : {};
}
function userText(value: unknown): string {
  const { role, parts } = object(value);
  if (role !== "user" || !Array.isArray(parts)) return "";
  return parts.map(object).filter(p => p.type === "text" && typeof p.text === "string")
    .map(p => p.text).join("\n");
}

const reviewPrefix = "[hya] Completion check, sent once before this run ends. Compare the result with the request itself, not with your memory of it.";
// The headless kernel projects a transient notice as a user message on the
// bare route and as a system message on configured agents.
export function reviewNotice(message: unknown): boolean {
  const { role, content } = object(message);
  const text = role === "system" && typeof content === "string" ? content : userText(message);
  return text.split("\n", 1)[0] === reviewPrefix;
}

const utf8 = new TextEncoder();
function lineCount(text: string): number {
  return text.split("\n").length - Number(!text || text.endsWith("\n"));
}
function mismatch(expected: string, actual: string): string | undefined {
  if (expected === actual) return;
  const a = utf8.encode(expected), b = utf8.encode(actual);
  let i = 0;
  while (i < a.length && a[i] === b[i]) i++;
  return "first different byte " + (i + 1) + " (expected " + a.length + ", observed " + b.length + " bytes)";
}

type Check = {
  line: number;
  path: string;
  method: string;
  reference?: string;
  difference: (text: string, reference: string) => string | undefined;
};
function path(value: unknown): string {
  if (typeof value !== "string") return "";
  return value.replace(/^\.\//, "");
}

// Only unambiguous, whole-line obligations become checks. Treat everything else
// as unverified. Keep line numbers, never interpolate user/tool text into system.
function parseCheck(text: string, line: number): Check | undefined {
  const write = /^write exactly ("(?:[^"\\]|\\.)*") to (\S+)$/i.exec(text);
  const rule = /^(?:file )?(\S+) must (.+)$/i.exec(text) ?? /^(\S+?)必须(.+)$/.exec(text);
  if (!write && !rule) return;
  const target = path((write?.[2] ?? rule![1]).replace(/^`([^`]+)`$/, "$1"));
  if (!target || /[\\:*?"<>|`]/.test(target) || target.split("/").includes("..")) return;
  const source = { path: target, line };
  const condition = write ? "contain exactly " + write[1] : rule![2].trim();
  const exact = /^(?:contain exactly |恰好包含)("(?:[^"\\]|\\.)*")$/i.exec(condition);
  if (exact) {
    let expected: string;
    try { expected = JSON.parse(exact[1]); } catch { return; }
    return { ...source, method: "exact content", difference: text => mismatch(expected, text) };
  }
  const count = /^(?:be exactly |contain exactly |恰好包含|恰好为)(\d{1,9})\s*(bytes?|lines?|字节|行)$/i.exec(condition);
  if (count) {
    const bytes = /^(byte|字节)/i.test(count[2]);
    const method = bytes ? "bytes" : "lines";
    return { ...source, method, difference: text => {
      const actual = bytes ? utf8.encode(text).length : lineCount(text);
      return actual === Number(count[1]) ? undefined : "expected " + count[1] + ", observed " + actual;
    }};
  }
  if (/^(?:end with a newline|以换行符结尾)$/i.test(condition)) {
    return { ...source, method: "final newline", difference: text => text.endsWith("\n") ? undefined : "missing" };
  }
  const json = /^be valid JSON(?: with required keys (.+))?$/i.exec(condition);
  if (json) {
    const keys = json[1]?.split(/,\s*/) ?? [];
    if (keys.some(k => !/^[\w.-]+$/.test(k))) return;
    return { ...source, method: "JSON", difference: text => {
      let value: unknown;
      try { value = JSON.parse(text); } catch { return "invalid syntax"; }
      const i = keys.findIndex(k => !Object.hasOwn(object(value), k));
      if (i !== -1) return "missing required key #" + (i + 1);
    }};
  }
  const same = /^be byte-for-byte identical to (\S+)$/i.exec(condition);
  if (same && path(same[1]) !== target) {
    return { ...source, method: "reference bytes", reference: path(same[1]), difference: (a, b) => mismatch(b, a) };
  }
}

function requirements(task: string): Check[] {
  const checks: Check[] = [];
  if (task.length > 64_000) return checks;
  const lines = task.split(/\r?\n/);
  let fence = false;
  for (let i = 0; i < lines.length && checks.length < 16; i++) {
    const line = lines[i].trim();
    if (/^(?:```|~~~)/.test(line)) fence = !fence;
    if (fence || line.length > 2048) continue;
    const check = parseCheck(line.replace(/^(?:[-*] |\d+\. )/, "").replace(/[.。]$/, ""), i + 1);
    if (check) checks.push(check);
  }
  return checks;
}

type Observation = {
  text?: string;
  stale?: boolean;
  absolute?: string;
  // A public reference must not silently evolve with the candidate.
  reference?: { baseline?: string; written: boolean };
};
type Options = { jobsPending?: boolean };
export type ReviewInsertion = {
  afterIndex: number;
  message: { role: "system"; id: string; content: string };
};

function readOnly(tool: unknown): boolean {
  return tool === "read" || tool === "grep" || tool === "ls" || tool === "glob" || tool === "find" || tool === "todo" || tool === "skill";
}

/** The owner limits this state to one offline run. Only read receipts supply evidence. */
export class Evidence {
  private checks: Check[] = [];
  private files = new Map<string, Observation>();
  private reads = new Map<string, string>();
  private shown = new Map<Check, string>();
  private reviews = new Map<string, { id: string; content: string }>();
  private opened = false;

  constructor(publicTask?: string) {
    if (publicTask) this.initialize(publicTask);
  }

  private initialize(task: string) {
    this.checks = requirements(task);
    for (const { path, reference } of this.checks) {
      if (!this.files.has(path)) this.files.set(path, {});
      if (reference) this.files.set(reference, { reference: { written: false } });
    }
  }

  private invalidate(tool: unknown, input: string, resolved?: string) {
    // Any read crossing a mutation boundary is unsuitable as a fresh receipt.
    this.reads.clear();
    for (const [name, file] of this.files) {
      // Resolve aliases from the after hook. An error can still mean a partial
      // write. Without a confirmed write set, invalidate conservatively.
      if (tool === "write" || tool === "edit") {
        const targeted = name === input || file.absolute === input || (!!resolved && file.absolute === resolved);
        if (!targeted && (resolved === undefined || (resolved && file.absolute))) continue;
        if (targeted && file.reference && resolved !== undefined) file.reference.written = true;
      }
      if (file.text !== undefined) file.stale = true;
      delete file.text;
    }
  }

  private collectDifferences(review: boolean): string[] {
    const differences: string[] = [];
    for (const check of this.checks) {
      const file = this.files.get(check.path)!;
      const ref = check.reference ? this.files.get(check.reference)! : undefined;
      const unavailable = file.text === undefined || (ref && (ref.text === undefined || ref.absolute === file.absolute));
      const changed = ref?.reference && (ref.reference.written || ref.reference.baseline !== ref.text);
      const reason = unavailable ? (file.stale || ref?.stale ? "stale" : "unverified")
        : changed ? "reference changed; independent comparison unverified"
        : check.difference(file.text!, ref?.text ?? "");
      const status = reason ?? "matched";
      const prior = this.shown.get(check);
      this.shown.set(check, status);
      if ((review && reason) || (prior !== status && (!unavailable || (prior && prior !== "unverified")))) {
        differences.push("L" + check.line + " " + check.method + ": " + status);
      }
    }
    return differences;
  }

  private formatDiffNote(differences: string[], tagged: boolean): string | undefined {
    if (!differences.length) return;
    const body = "Public request vs full read receipts only. " + differences.join("; ") +
      ". Keep matches. Fix confirmed gaps only and recheck affected requirements if authorized.";
    return tagged ? `[oneshot] ${body}` : body;
  }

  observeTask(messages: unknown[]): void {
    if (this.opened) return;
    this.opened = true;
    const task = userText(messages.find(m => object(m).role === "user"));
    if (!this.checks.length && task && !task.startsWith(reviewPrefix)) this.initialize(task);
  }

  before(params: unknown): void {
    const { tool, input, session, call } = object(params);
    const name = path(object(input).path);
    if (tool === "read" && typeof session === "string" && typeof call === "string" && this.reads.size < 64 && this.files.has(name)) {
      this.reads.set(JSON.stringify([session, call]), name);
    } else if (tool && !readOnly(tool)) {
      this.invalidate(tool, name);
    }
  }

  /**
   * Observe a completed tool call. Any literal verification delta is returned
   * so the caller can append it permanently to the tool result (never as an
   * ephemeral chat.params message that disappears on the next turn).
   */
  after(params: unknown): string | undefined {
    const { tool, input, session, call, result } = object(params);
    const args = object(input), receipt = object(result);
    const data = receipt.status === "ok" ? object(receipt.output) : {};
    const meta = object(data.metadata), name = path(args.path), absolute = path(meta.path);
    if (tool && !readOnly(tool)) {
      this.invalidate(tool, name, absolute);
      return;
    }
    if (tool !== "read") return;
    const key = JSON.stringify([session, call]);
    const pending = this.reads.get(key);
    this.reads.delete(key);
    const file = this.files.get(name);
    if (!file || pending !== name) return;
    // The native read tool returns original UTF-8 (including final LF) only
    // for unpaged, complete text. Directories and media lack these fields.
    if (args.offset != null || args.limit != null) return;
    if (meta.truncated !== false || meta.nextOffset != null || meta.artifact != null ||
        typeof data.output !== "string" || data.output.length > 64_000 ||
        meta.totalLines !== lineCount(data.output) || meta.lineEnd !== meta.totalLines ||
        meta.lineStart !== (meta.totalLines === 0 ? 0 : 1) ||
        !(absolute === name || (!name.startsWith("/") && absolute.endsWith("/" + name)))) {
      if (file.text !== undefined) file.stale = true;
      delete file.text;
      return this.formatDiffNote(this.collectDifferences(false), true);
    }
    if (file.reference) file.reference.baseline ??= data.output;
    this.files.set(name, { text: data.output, absolute, reference: file.reference });
    return this.formatDiffNote(this.collectDifferences(false), true);
  }

  /**
   * Build deterministic, non-retracting completion-check insertions anchored to
   * the kernel's completion-check message ID. Once emitted for a given
   * completion-check message, the exact same `{ id, content }` is re-inserted
   * at the same position on every subsequent request, preserving 100% prefix
   * cache stability.
   */
  reviewPatches(messages: unknown[], options: Options = {}): ReviewInsertion[] {
    this.observeTask(messages);
    const out: ReviewInsertion[] = [];
    for (let i = 0; i < messages.length; i++) {
      const msg = messages[i];
      if (!reviewNotice(msg)) continue;
      const rawId = object(msg).id;
      const key = typeof rawId === "string" && rawId ? rawId : `idx:${i}`;
      let entry = this.reviews.get(key);
      if (!entry) {
        if (options.jobsPending) this.invalidate("job", "");
        const differences = this.collectDifferences(true);
        const notes: string[] = [];
        const diffNote = this.formatDiffNote(differences, false);
        if (diffNote) notes.push(diffNote);
        if (options.jobsPending) {
          notes.push("Required jobs may still be running. Account for them before finalizing.");
        } else if (differences.length) {
          notes.push("Reuse unchanged evidence. Limit further checks to unresolved requirements and mandatory checks.");
        } else {
          notes.push("Reuse unchanged evidence. After mandatory checks, if no concrete gaps or pending work remain, answer now without extra exploration. Disclose unverified claims where allowed.");
        }
        entry = { id: crypto.randomUUID(), content: notes.join(" ") };
        this.reviews.set(key, entry);
      }
      out.push({
        afterIndex: i,
        message: { role: "system", id: entry.id, content: entry.content },
      });
    }
    return out;
  }
}
