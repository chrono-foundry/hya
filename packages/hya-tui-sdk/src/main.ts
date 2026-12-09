import { bundleExtension } from "./host";
import { encodeFrame, JSONRPC_VERSION, MAX_FRAME_BYTES, parseFrame, validateEnvelopeObject, VM_DEADLINE_MS, VM_STOPPED_ERROR_CODE, type JsonValue, type RpcEnvelope, type RpcId } from "./wire";
import type { FromWorker, ToWorker } from "./worker";

class JitThread {
  private readonly w = new Worker(new URL("./worker.ts", import.meta.url)); private readonly waiting = new Map<number, PromiseWithResolvers<string | undefined>>(); private readonly hostCalls = new Set<number>(); private nextSeq = 1; private chain: Promise<unknown> = Promise.resolve(); private stopped: string | undefined; private active: { seq: number; rem: number; since: number; timer: Timer | undefined } | undefined;
  constructor(private readonly ext: string, onHost: (call: number, m: string, p: Record<string, unknown>) => void, onLog: (line: string) => void, private readonly deadlineMs = VM_DEADLINE_MS) {
    this.w.onmessage = ({ data: m }: MessageEvent<FromWorker>) => { if (this.stopped) return; if (m.type === "log") return onLog(m.line); if (m.type === "host") { if (this.active && !this.hostCalls.size) { clearTimeout(this.active.timer); this.active.timer = undefined; this.active.rem -= performance.now() - this.active.since; } if (this.active) this.hostCalls.add(m.call); return onHost(m.call, m.method, m.params); } if (this.active?.seq === m.seq) { clearTimeout(this.active.timer); this.active = undefined; } const wt = this.waiting.get(m.seq); this.waiting.delete(m.seq); if (m.error !== undefined) wt?.reject(new Error(m.error)); else wt?.resolve(m.response); };
    this.w.onerror = (e) => this.stop(`extension thread crashed: ${e.message}`);
  }
  load = (script: string) => this.post((seq) => ({ type: "load", seq, ext: this.ext, script, jit: true, deadlineMs: this.deadlineMs }), Math.max(this.deadlineMs, VM_DEADLINE_MS));
  call(id: RpcId, request: string): Promise<string> { const run = async () => this.stopped ? this.stoppedRes(id) : (await this.post((seq) => ({ type: "call", seq, ext: this.ext, id, request })).catch(() => undefined)) ?? this.stoppedRes(id); return (this.chain = this.chain.then(run, run)) as Promise<string>; }
  hostResult(call: number, res: { value: unknown } | { error: string }) { if (!this.stopped) { if (this.hostCalls.delete(call) && !this.hostCalls.size) this.resume(); this.w.postMessage({ type: "hostResult", call, ...res } satisfies ToWorker); } }
  stop(reason = "extension unloaded") { if (this.stopped) return; this.stopped = reason; clearTimeout(this.active?.timer); this.active = undefined; this.w.terminate(); for (const wt of this.waiting.values()) wt.reject(new Error(reason)); this.waiting.clear(); }
  private post(mk: (seq: number) => ToWorker, timeoutMs = this.deadlineMs) { const seq = this.nextSeq++, wt = Promise.withResolvers<string | undefined>(); this.waiting.set(seq, wt); this.active = { seq, rem: timeoutMs, since: 0, timer: undefined }; this.hostCalls.clear(); this.resume(); this.w.postMessage(mk(seq)); return wt.promise; }
  private resume() { if (this.active) { this.active.since = performance.now(); this.active.timer = setTimeout(() => this.stop(`extension exceeded its ${this.deadlineMs} ms limit`), this.active.rem); } }
  private stoppedRes = (id: RpcId) => JSON.stringify({ jsonrpc: "2.0", id, error: { code: VM_STOPPED_ERROR_CODE, message: this.stopped ?? "extension stopped" } });
}
let worker: Worker | undefined, nextSeq = 1, nextId = 1;
const loaded = new Set<string>(), jits = new Map<string, JitThread>(), waiting = new Map<number, PromiseWithResolvers<{ response?: string }>>(), asked = new Map<RpcId, { call: number; jit?: JitThread }>(), loading = new Map<string, Promise<void>>(), inflight = new Set<Promise<void>>();
const send = (f: RpcEnvelope): void => { process.stdout.write(encodeFrame(f)); }, log = (ext: string | undefined, line: string) => process.stderr.write(`${JSON.stringify(ext ? { ext, line } : { line })}\n`), askTui = (ext: string, method: string, params: Record<string, unknown>, target: { call: number; jit?: JitThread }) => { const id = `h${nextId++}`; asked.set(id, target); send({ jsonrpc: JSONRPC_VERSION, id, method, params: { ...params, ext } as JsonValue }); };
const ask = (mk: (seq: number) => ToWorker) => {
  if (!worker) { worker = new Worker(new URL("./worker.ts", import.meta.url)); worker.onmessage = ({ data: m }: MessageEvent<FromWorker>) => { if (m.type === "log") return log(m.ext, m.line); if (m.type === "host") return askTui(m.ext, m.method, m.params, { call: m.call }); const w = waiting.get(m.seq); waiting.delete(m.seq); if (m.error !== undefined) w?.reject(new Error(m.error)); else w?.resolve(m.response === undefined ? {} : { response: m.response }); }; worker.postMessage({ type: "prewarm" } satisfies ToWorker); }
  const seq = nextSeq++, w = Promise.withResolvers<{ response?: string }>(); waiting.set(seq, w); worker.postMessage(mk(seq)); return w.promise;
};
type Params = Readonly<Record<string, JsonValue | undefined>>;
const field = (p: Params, k: string) => { const v = p[k]; if (typeof v !== "string" || !v) throw new Error(`${k} required`); return v; }, unload = async (ext: string) => { jits.get(ext)?.stop(); jits.delete(ext); if (loaded.delete(ext)) await ask((seq) => ({ type: "unload", seq, ext })); };
async function serve(method: string, p: Params): Promise<JsonValue> {
  if (method === "host/load") {
    const ext = field(p, "ext"), jit = p.jit === true, deadlineMs = typeof p.deadlineMs === "number" && Number.isFinite(p.deadlineMs) && p.deadlineMs > 0 ? Math.floor(p.deadlineMs) : undefined, cached = typeof p.bundledPath === "string" && p.bundledPath ? p.bundledPath : undefined, prev = loading.get(ext);
    let built: string | undefined;
    const load = (async () => {
      await prev?.catch(() => undefined); await unload(ext);
      try {
        if (!jit) loaded.add(ext);
        let script = cached ? await Bun.file(cached).text().catch(() => "") : ""; if (!script) { script = await bundleExtension(field(p, "entry"), field(p, "extensionDir")); if (p.returnBundled === true) built = script; }
        if (!jit) { await ask((seq) => ({ type: "load", seq, ext, script, ...(deadlineMs !== undefined ? { deadlineMs } : {}) })); return; }
        const t: JitThread = new JitThread(ext, (call, m, ps) => askTui(ext, m, ps, { call, jit: t }), (l) => log(ext, l), deadlineMs); jits.set(ext, t); await t.load(script);
      } catch (e) { loaded.delete(ext); jits.get(ext)?.stop(); jits.delete(ext); throw e; }
    })();
    loading.set(ext, load); try { await load; } finally { if (loading.get(ext) === load) loading.delete(ext); }
    return built !== undefined ? { bundled: built } : null;
  }
  if (method === "host/unload") {
    const ext = field(p, "ext"), prev = loading.get(ext);
    const done = (async () => { await prev?.catch(() => undefined); await unload(ext); })();
    loading.set(ext, done); try { await done; } finally { if (loading.get(ext) === done) loading.delete(ext); }
    return null;
  }
  if (method === "ext/call") {
    const ext = field(p, "ext"); await loading.get(ext); const jit = jits.get(ext); if (!jit && !loaded.has(ext)) throw new Error(`extension not loaded: ${ext}`);
    const req = validateEnvelopeObject(p.request); if (!req.ok || !("method" in req.frame)) throw new Error(`request required${req.ok ? "" : `: ${req.message}`}`);
    const text = JSON.stringify(p.request); if (Buffer.byteLength(text, "utf8") > MAX_FRAME_BYTES) throw new Error(`request required: frame exceeds ${MAX_FRAME_BYTES} bytes`);
    const id = req.frame.id, res = jit ? await jit.call(id, text) : (await ask((seq) => ({ type: "call", seq, ext, id, request: text }))).response, checked = parseFrame(res ?? "");
    if (!checked.ok || "method" in checked.frame) throw new Error(`invalid extension response: ${checked.ok ? "not a response" : checked.message}`);
    return { response: checked.frame as JsonValue };
  }
  throw new Error(`method not found: ${method}`);
}
const dec = new TextDecoder(); let buf = "";
for await (const chunk of Bun.stdin.stream()) {
  const next = dec.decode(chunk, { stream: true });
  buf = buf ? buf + next : next;
  let pos = 0;
  for (let nl = buf.indexOf("\n", pos); nl >= 0; nl = buf.indexOf("\n", pos)) {
    const end = nl > pos && buf.charCodeAt(nl - 1) === 13 ? nl - 1 : nl;
    const line = buf.slice(pos, end); pos = nl + 1; if (!line) continue;
    const parsed = parseFrame(line); if (!parsed.ok) { log(undefined, `host: dropped a frame: ${parsed.message}`); continue; }
    const f = parsed.frame;
    if (!("method" in f)) { if (f.id === null) continue; const t = asked.get(f.id); asked.delete(f.id); if (!t) continue; const r = "error" in f ? { error: f.error.message } : { value: f.result }; if (t.jit) t.jit.hostResult(t.call, r); else worker?.postMessage({ type: "hostResult", call: t.call, ...r } satisfies ToWorker); }
    else { const done = serve(f.method, typeof f.params === "object" && f.params !== null && !Array.isArray(f.params) ? f.params as Params : {}).then((result) => send({ jsonrpc: JSONRPC_VERSION, id: f.id, result }), (e: unknown) => send({ jsonrpc: JSONRPC_VERSION, id: f.id, error: { code: -32000, message: e instanceof Error ? e.message : String(e) } })); inflight.add(done); void done.finally(() => inflight.delete(done)); }
  }
  buf = pos === 0 ? buf : pos >= buf.length ? "" : buf.slice(pos);
  if (buf.length > MAX_FRAME_BYTES) { log(undefined, `host: frame exceeds ${MAX_FRAME_BYTES} bytes`); process.exit(1); }
}
await Promise.all(inflight); process.exit(0);
