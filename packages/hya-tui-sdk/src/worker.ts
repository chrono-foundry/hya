import { createContext, runInContext } from "node:vm";
import type { ExtensionVm } from "./host";
import { VM_DEADLINE_MS } from "./wire";
export type ToWorker = { readonly type: "prewarm" } | { readonly type: "load"; readonly seq: number; readonly ext: string; readonly script: string; readonly jit?: boolean; readonly deadlineMs?: number } | { readonly type: "unload"; readonly seq: number; readonly ext: string } | { readonly type: "call"; readonly seq: number; readonly ext: string; readonly id: string | number; readonly request: string } | { readonly type: "hostResult"; readonly call: number; readonly value?: unknown; readonly error?: string };
export type FromWorker = { readonly type: "done"; readonly seq: number; readonly response?: string; readonly error?: string } | { readonly type: "host"; readonly call: number; readonly ext: string; readonly method: string; readonly params: Record<string, unknown> } | { readonly type: "log"; readonly ext: string; readonly line: string };
declare const self: Worker;
const post = (m: FromWorker) => self.postMessage(m), vms = new Map<string, ExtensionVm>(), queues = new Map<string, Promise<void>>(), hostCalls = new Map<number, PromiseWithResolvers<unknown>>();
let nextCall = 1, jitExt = "", jitOut = 0, jitKey = 1, jitCur: { key: number; id: string | number; seq: number } | undefined, realm: { start: (k: number, id: string | number, j: string) => void; poll: (k: number) => unknown; drain: () => unknown; settle: (c: number, ok: boolean, j: string) => void } | undefined;
const enqueue = (ext: string, work: () => Promise<void>) => { const n = (queues.get(ext) ?? Promise.resolve()).then(work, work); queues.set(ext, n); void n.finally(() => { if (queues.get(ext) === n) queues.delete(ext); }); };
const prelude = `(()=>{const c=[],l=[],w=new Map(),r=new Map();let n=1;const tx=v=>{if(typeof v==="string")return v;try{return JSON.stringify(v)}catch{return String(v)}},wr=(...a)=>l.push(a.map(tx).join(" ").slice(0,4000)),f=(id,e)=>JSON.stringify({jsonrpc:"2.0",id,error:{code:-32000,message:e instanceof Error?e.message:String(e)}});globalThis.console={log:wr,info:wr,warn:wr,error:wr,debug:wr};globalThis.__hyaHost=(m,p)=>new Promise((resolve,reject)=>{const id=n++;w.set(id,{resolve,reject});c.push([id,String(m),String(p)])});return[(k,id,j)=>{Promise.resolve().then(()=>globalThis.__hyaHandle(j)).then(o=>r.set(k,typeof o==="string"?o:f(id,"handler returned no response")),e=>r.set(k,f(id,e)))},k=>{const o=r.get(k);r.delete(k);return o??""},()=>{const o=JSON.stringify({calls:c,logs:l});c.length=l.length=0;return o},(id,ok,j)=>{const x=w.get(id);w.delete(id);if(x)ok?x.resolve(j):x.reject(new Error(j))}]})()`;
const pumpJit = () => {
  if (!realm) return;
  const d = realm.drain();
  if (typeof d === "string") {
    const { calls, logs } = JSON.parse(d) as { calls: [number, string, string][]; logs: string[] };
    for (const line of logs) post({ type: "log", ext: jitExt, line });
    for (const [call, method, pj] of calls) { jitOut += 1; let params: Record<string, unknown> = {}; try { params = JSON.parse(pj) as Record<string, unknown>; } catch {} post({ type: "host", call, ext: jitExt, method, params }); }
  }
  if (!jitCur) return;
  const out = realm.poll(jitCur.key);
  if (typeof out === "string" && out) { post({ type: "done", seq: jitCur.seq, response: out }); jitCur = undefined; }
  else if (!jitOut) { post({ type: "done", seq: jitCur.seq, response: JSON.stringify({ jsonrpc: "2.0", id: jitCur.id, error: { code: -32000, message: "handler never settles (extensions have no timers; only host APIs are asynchronous)" } }) }); jitCur = undefined; }
};
self.onmessage = ({ data: m }: MessageEvent<ToWorker>) => {
  if (m.type === "prewarm") { void import("./host").then((h) => h.quickJsModule()).catch(() => undefined); return; }
  if (m.type === "load" && m.jit) {
    jitExt = m.ext; const ctx = createContext(Object.create(null) as object), [start, poll, drain, settle] = runInContext(prelude, ctx) as [NonNullable<typeof realm>["start"], NonNullable<typeof realm>["poll"], NonNullable<typeof realm>["drain"], NonNullable<typeof realm>["settle"]];
    realm = { start, poll, drain, settle };
    try { runInContext(m.script, ctx, { timeout: Math.max(m.deadlineMs ?? VM_DEADLINE_MS, VM_DEADLINE_MS), filename: "extension.js" }); } catch (e) { realm = undefined; post({ type: "done", seq: m.seq, error: `extension failed to load: ${typeof e === "object" && e && "message" in e ? String(e.message) : String(e)}` }); return; }
    pumpJit(); post({ type: "done", seq: m.seq }); return;
  }
  if (m.type === "load") return enqueue(m.ext, async () => { try { const { ExtensionVm } = await import("./host"); vms.get(m.ext)?.dispose(); vms.set(m.ext, await ExtensionVm.create(m.script, { ...(m.deadlineMs !== undefined ? { deadlineMs: m.deadlineMs } : {}), log: (line) => post({ type: "log", ext: m.ext, line }), hostCall: (method, params) => { const call = nextCall++, w = Promise.withResolvers<unknown>(); hostCalls.set(call, w); post({ type: "host", call, ext: m.ext, method, params }); return w.promise; } })); post({ type: "done", seq: m.seq }); } catch (e) { post({ type: "done", seq: m.seq, error: e instanceof Error ? e.message : String(e) }); } });
  if (m.type === "unload") return realm ? undefined : enqueue(m.ext, async () => { vms.get(m.ext)?.dispose(); vms.delete(m.ext); post({ type: "done", seq: m.seq }); });
  if (m.type === "hostResult") { if (realm) { jitOut -= 1; realm.settle(m.call, m.error === undefined, m.error ?? JSON.stringify(m.value ?? null)); setImmediate(pumpJit); return; } const w = hostCalls.get(m.call); hostCalls.delete(m.call); if (m.error !== undefined) w?.reject(new Error(m.error)); else w?.resolve(m.value); return; }
  if (realm) { jitCur = { key: jitKey++, id: m.id, seq: m.seq }; realm.start(jitCur.key, m.id, m.request); setImmediate(pumpJit); return; }
  enqueue(m.ext, async () => { const vm = vms.get(m.ext); post(vm ? { type: "done", seq: m.seq, response: await vm.handle(m.request, m.id) } : { type: "done", seq: m.seq, error: `extension not loaded: ${m.ext}` }); });
};
