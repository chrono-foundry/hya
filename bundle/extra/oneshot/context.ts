// Only project the provider request. The host restores the original transcript
// after chat.params, including the exact output used for replay and re-reads.
type Row = Record<string, unknown>;

function row(value: unknown): value is Row {
  return !!value && typeof value === "object" && !Array.isArray(value);
}

// The hook replaces a whole JSON message array. Avoid round-tripping opaque
// provider data containing integers that JSON.parse cannot represent exactly.
// Bound work even when the history includes large attachments or deep tool JSON.
function safeHistory(messages: unknown[]): boolean {
  let nodes = 32_768, chars = 2 * 1024 * 1024;
  function visit(value: unknown, depth: number): boolean {
    if (--nodes < 0 || depth > 64) return false;
    if (typeof value === "string") return (chars -= value.length) >= 0;
    if (typeof value === "number") {
      return Number.isFinite(value) && (!Number.isInteger(value) || Number.isSafeInteger(value));
    }
    if (Array.isArray(value)) return value.every(v => visit(v, depth + 1));
    if (row(value)) {
      for (const k in value) {
        if ((chars -= k.length) < 0 || !visit(value[k], depth + 1)) return false;
      }
    }
    return true;
  }
  return visit(messages, 0);
}

type Anchor = { id: string; index: number; text: string };
const MARKER = "[oneshot history: ";
const DEDUP_MIN_BYTES = 512;

// Strip harness clock / oneshot footers appended after tool completion so two
// identical command runs at different timestamps still match cleanly while
// keeping the latest step's trailing notice intact.
const TRAILING_NOTICE_RE = /(?:\n\[oneshot\][^\n]*|\n\nHEADLESS RUN — (?:clock:|TIME:|FINAL )[\s\S]*)+$/;

function splitTrailingNotices(text: string): { core: string; suffix: string } {
  const m = TRAILING_NOTICE_RE.exec(text);
  if (!m) return { core: text, suffix: "" };
  return { core: text.slice(0, m.index), suffix: m[0] };
}

function compactPart(part: Row, index: number, anchors: Map<string, Anchor>): Row | undefined {
  const { name, state, call_id: id } = part;
  if ((name !== "read" && name !== "bash") || typeof id !== "string" ||
      !/^[\w-]{1,96}$/.test(id) || !row(state) || state.phase !== "completed") return;
  const { input, output } = state;
  if (!row(input) || !row(output) || !row(output.metadata)) return;
  const { metadata: meta, output: text } = output;
  if (meta.truncated !== false || typeof text !== "string" || text.startsWith(MARKER) ||
      text.length > 128 * 1024 || "attachments" in output || "artifact" in meta ||
      "outputPath" in meta || "status" in output || "timed_out" in output) return;

  const { core, suffix } = splitTrailingNotices(text);
  // Keep reads carrying a verification delta verbatim so requirement checks stay visible.
  if (name === "read" && suffix.includes("[oneshot] Public request vs full read receipts")) return;

  // Compare actual completed receipts, never infer that a command or read can
  // be skipped. Include arguments and resolved location, not just the title.
  let location: string;
  if (name === "read") {
    if (typeof input.path !== "string" || typeof meta.path !== "string" ||
        meta.lineStart !== 1 || meta.lineEnd !== meta.totalLines ||
        !Number.isSafeInteger(meta.totalLines) || meta.nextOffset != null) return;
    location = meta.path;
  } else {
    if (typeof input.command !== "string" || input.background || typeof meta.cwd !== "string" ||
        meta.timedOut || meta.background || output.exit_code !== 0 ||
        !core.endsWith("[exit code: 0]")) return;
    location = meta.cwd;
  }
  const key = JSON.stringify([name, location, input]);
  const anchor = anchors.get(key);
  // Only the later of two identical outputs is replaced, by a reference to the
  // earlier one. Output already sent to the provider is never rewritten, so the
  // provider's prompt-prefix cache stays valid.
  if (anchor && core.length >= DEDUP_MIN_BYTES && anchor.id !== id && core === anchor.text) {
    const source = `${name} result ${index - anchor.index} tool call(s) earlier (${anchor.id})`;
    const ref = `${MARKER}identical output to ${source}.]` + (name === "bash" ? "\n[exit code: 0]" : "") + suffix;
    // Compare encoded sizes because the output can contain escapes.
    if (Buffer.byteLength(JSON.stringify(ref)) + 192 < Buffer.byteLength(JSON.stringify(text))) {
      return { ...part, state: { ...state, output: { ...output, output: ref } } };
    }
  }
  // Anchor only verbatim outputs, never another reference. No cross-request cache.
  if (!anchor) anchors.set(key, { id, index, text: core });
}

/** chat.params/full_history. Omit patch.messages altogether if nothing shrinks. */
export function compactContext(messages: unknown[]): unknown[] | undefined {
  if (!Array.isArray(messages) || !safeHistory(messages)) return;
  const anchors = new Map<string, Anchor>();
  let result: unknown[] | undefined;
  let index = 0;
  for (let i = 0; i < messages.length; i++) {
    const message = messages[i];
    if (!row(message) || message.role !== "assistant" ||
        typeof message.id !== "string" || !Array.isArray(message.parts)) {
      continue;
    }
    let parts: unknown[] | undefined;
    for (let j = 0; j < message.parts.length; j++) {
      const part = message.parts[j];
      if (!row(part) || part.type !== "tool") continue;
      const update = compactPart(part, ++index, anchors);
      if (update) (parts ??= message.parts.slice())[j] = update;
    }
    if (parts) (result ??= messages.slice())[i] = { ...message, parts };
  }
  return result;
}
