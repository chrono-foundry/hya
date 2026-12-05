# Performance bottleneck verification — report

Worktree `/home/yanweiye/.paseo/worktrees/3m8tvi8a/perf-bottleneck-verify`, branch `perf/bottleneck-verify` (base `4efde661`).
Raw outputs: `/tmp/tb4-analysis/perf-verify/raw/`. Binaries that produced them: `bin/` (sha256 prefixes in `progress.md`).
Tables below were produced by `tools/summarize.py` from the raw files. Notation: median [min–max], n = runs.

## 1. Outcome and host conditions

Outcome: of the ten candidates, the single SQLite writer (C2), the unbounded RAM-acknowledging write queue (C3), the 256-session projection cache (C4), the O(subscribers) event hub (C5) and the per-bash git capture (C8) are confirmed and large. Serial tool calls (C1), per-step request passes (C6) and per-frame decoding (C7) are confirmed but scale linearly. The quadratic part lookup (C9) is refuted up to 2,560 calls, and the per-call permission read (C10) is real but small. At the target load, the event hub binds first when clients are subscribed. Without clients, the projection cache's read path and the single writer bind next, at about 160–195 streams with 0.1 s steps and about 930–1,950 streams with 1 s steps.

Host: 32 cores, a Docker benchmark campaign running alongside. `uptime` load average during the timing runs was 25.9–37.1 (each raw file starts and ends with `uptime`). About 100 GB of memory was available. Everything ran under `nice -n 19 ionice -c3` with `CARGO_BUILD_JOBS=4`, in release builds. Absolute times are pessimistic. All counts are exact and do not depend on load.

## 2. Verdict table

| Candidate | Verdict | Key number (unit, n) | Scaling observed | Raw file |
|---|---|---|---|---|
| C1 serial tool calls | confirmed, linear | dispatch→last result 0.23 ms/call no-op (596 ms at N=2560, n=5); 13.4 ms/call for `bash true` in a git repo (n=5) | linear in N (0.125 ms/call at N≤64, 0.22–0.23 ms/call at N=256–2560) | e1_timing.txt, e7.txt |
| C2 one writer, one tx per submission | confirmed | 3.00 tx and 3.00 events and 11.0 statements per tool call (exact); writer 6,453 [5,934–6,587] events/s at c=1000, n=5 | throughput flat in concurrency (6,728 / 6,305 / 6,453 at c=1/32/1000); latency grows linearly with queue (p50 0.05 / 1.7 / 150 ms) | e1_counts.txt, e2a.txt |
| C3 unbounded queue, RAM ack after 2 s | confirmed | RAM-ack engaged at 3.0 s under 3× overload; queue peaked at 138,240 ops; drain 22.6 s after load stopped (n=1) | backlog grows at (offered − 6.5k/s); degrade once backlog > 2 s × capacity ≈ 13k ops | e2b.txt |
| C4 256-session projection cache | confirmed | hit 17.7 µs/read vs miss 2,076 µs/read at 1,000 sessions (n=5); 1 miss per read for round-robin S>256; 500 rows, 597 KB decoded per miss; 153 µs per miss held under the write-queue mutex | step at 256: miss rate 0 → 1.0 | e3.txt |
| C5 hub per-event subscriber scan | confirmed, larger than claimed | 2.8 / 6.6 / 98 / 1,053 µs per event at S=1/10/100/1000 (n=5 each); scan under mutex alone 11 ns → 6.7 µs | linear in S, ≈1.05 µs per subscriber per event; 1,000 subscribers deliver ≈950 events/s in total | e6_v2.txt, e6_v2_s100.txt, e6_v1.txt |
| C6 per-step context passes | confirmed, linear | sum of the 5 passes 0.95 / 1.66 / 4.47 ms per step at 0.64 / 1.31 / 2.41 MB request (n=21); each pass runs ≈1× per model step | linear in context, ≈1.9 ms/MB; token estimate and SHA-256 are 70–78% of it | e4.txt, e1_passes.txt |
| C7 per-frame SSE cost | confirmed, modest | decoder 1.87 µs/frame, 40 allocs and 3.4 KB allocated per ≈150 B frame (n=5); one loopback stream 282k [279k–305k] frames/s = 3.5 µs/frame (n=5) | constant per frame; the 64-slot channel did not bind | e5.txt |
| C8 git capture per bash call | confirmed | 5 git processes per bash call (80 for 16 calls, exact); ≈12.3 ms of capture vs 0.8 ms bash execute per call (n=5) | per call, independent of N | e7.txt, e7_strace.log |
| C9 linear part lookup | refuted at N≤2560 | cache apply 1.8 µs → 3.0 µs per commit from N=16 to 2560 | no visible quadratic term in step time | e1_timing.txt |
| C10 permission reads projection | partly (real, small) | permission 0.05 ms/call including one cached projection read; 2 projection reads per call, each a hit (≈25 µs) | linear; the 4-connection read pool only matters on cache misses (see C4) | e1_timing.txt |

## 3. Binding order at the target load

Measured per-unit costs (all on the loaded host):

| Resource | Capacity / cost | Source |
|---|---|---|
| SQLite writer | ≈6,500 tx/s, one tx per submission | E2a |
| Writer demand | 4 tx per model step + 3 tx per tool call | E1 counts (56 tx for 2 steps + 16 calls; 11 for 2 steps + 1 call) |
| Projection reads | 4 per step + 2 per tool call; a miss costs 2.05 ms and holds one of the 4 read connections for the fold (code: `load_prepared_projection` folds on the pooled connection) | E1, E3 |
| Hub | ≈1.05 µs per subscriber per live event, single task | E6 |
| SSE path | 3.5 µs CPU per frame end to end | E5 |
| Request passes | 1.9 ms CPU per MB of request per step | E4 |

Assumptions: 1,000 streams. One live delta event per output token, so 5,000 events/s per stream and 5M/s in total (one SSE frame per token). Step time T between 0.1 and 1 s, so 1,000/T steps/s in total. Within a step the session is read several times in quick succession, so a step causes about 1 cache miss when more than 256 other sessions were read since its last step (true at 1,000 streams). Contexts of 1–2 MB. One UI subscriber per stream when clients are attached. Cores are counted as if all 32 were free.

1. **First: the event hub, when clients are subscribed.** Demand is 5,000·S events/s. Capacity is about 1/(1.05 µs·S). They meet at S ≈ 14 streams. Even with a single global subscriber (2.8 µs/event), capacity is about 357k events/s, or about 70 streams. Past that point the bus (8,192 slots) lags and subscribers get resyncs. A headless process with no subscribers pays only the scan (11 ns/event), so this limit does not apply there.
2. **Second: the projection-read path and the single writer, nearly tied.**
   - Cache misses: 1,000/T per second against about 4 / 2.05 ms ≈ 1,950/s from the read pool. That saturates at T ≈ 0.5 s, or about 195 streams at T = 0.1 s. Misses also hold the write-queue mutex for about 153 µs each, which adds 15% (T = 1 s) to 150% (T = 0.1 s) mutex occupancy.
   - Writer: (4 + 3k)·1,000/T tx/s against 6,500. With k = 0 tool calls per step it saturates at T ≈ 0.62 s (about 1,600 streams at T = 1 s, about 160 at T = 0.1 s). With k = 1 it saturates at T ≈ 1.1 s, so 1,000 streams at 1 s steps already exceed it.
   - One step requesting 2,560 calls needs 7,684 tx, about 1.2 s of the whole process's writer capacity. When demand passes capacity, the backlog exceeds 13k ops within seconds and the store switches to RAM acknowledgement with no bound (C3).
3. **Third: CPU.**
   - SSE: 5M frames/s × 3.5 µs ≈ 17.5 cores, independent of T.
   - Request passes: 1,000/T × 1.7–4.5 ms ≈ 1.7–4.5 cores at T = 1 s, 17–45 at T = 0.1 s.
   - Cache misses: 1,000/T × 2 ms ≈ 2 cores at T = 1 s, 20 at T = 0.1 s.
   - At T = 1 s the total is about 21–24 cores, two-thirds of the machine. At T = 0.1 s it is 55–83 cores, 1.7–2.6× the machine.
4. **Per-step latency rather than throughput: serial tool calls.**
   - No-op calls: 2,560 calls take 0.6 s to run after dispatch. The rest of the 1.37 s turn (0.78 s, which also includes the short second step) goes mostly to persisting 2 × 2,560 stream-start events before the first call runs.
   - `bash` in a git workspace: 13.4 ms per call, so 34 s for 2,560 calls.

## 4. Experiments

### E1 Tool fan-out (C1, C2, C9, C10)
Method: `crates/hya-backend/tests/it/engine/perf_fanout.rs` runs the production turn path (`kernel_engine`, file-backed `SessionStore`, scripted `FakeProvider`). One step requests N no-op tool calls and the next step answers. Counts come from `hya_store::bench` (SQLite trace). Times come from new bench-gated phase timers (`hya_native_v3_wire::domain::bench::phase`) around permission, execute, file capture, result emission, queue submit, writer transaction, cache apply, locked fold and projection read. Dispatch→last result is measured from event-log timestamps (last `tool_call_requested` to last `tool_result`).

| N | n | turn wall ms | dispatch→last ms | tx (exact) | statements | proj. clones |
|---|---|---|---|---|---|---|
| 16 | 5 | 5 [5–6] | 2 [2–3] | 56 | 219 | 1 |
| 64 | 5 | 18 [16–19] | 8 [7–9] | 200 | 747 | 1 |
| 256 | 5 | 114 [110–132] | 57 [55–61] | 776 | 2,859 | 1 |
| 1024 | 5 | 541 [524–562] | 235 [229–254] | 3,080 | 11,309 | 1 |
| 2560 | 5 | 1,371 [1,311–1,470] | 596 [538–678] | 7,688 | 28,206 | 1 |

Time split at N = 2560 (rep 0–4): writer tx 1.08–1.20 s for 7,688 tx (0.15 ms each), permission 123–149 ms, projection reads 118–145 ms for 5,128 reads, execute 1–2 ms, cache apply 20–23 ms, locked fold 1.6 ms. Per step outside calls, each request pass runs about once: per 2-step turn, `projection_to_messages` 2, request hash 2, model attempts (request clones) 2, token estimates 3 (`e1_passes.txt`).

Does not show: real provider HTTP or hook and plugin overhead; tools with real work (only E7 covers bash); several sessions doing fan-out concurrently, which would share the writer.

### E2 Writer throughput (C2, C3)
Method: `perf_store.rs`, a fresh database file. **E2a** is a closed loop: C sessions, each appending single small `Extension` events back to back for 5 s, all sessions cached. **E2b** is an open loop: 20,000 events/s offered across 1,000 sessions for 10 s, sampled every 0.5 s (committed count from the SQLite trace).

| c | n | committed events/s | latency p50 µs | p99 µs | max µs |
|---|---|---|---|---|---|
| 1 | 5 | 6,728 [6,477–6,786] | 50 [48–60] | 102 [97–110] | 21,454 [20,958–53,571] |
| 32 | 5 | 6,305 [4,883–6,632] | 1,746 [1,618–1,824] | 32,270 [30,274–61,559] | 63,570 |
| 1000 | 5 | 6,453 [5,934–6,587] | 149,963 [146,782–164,411] | 195,656 | 204,451 |

E2b (n=1, `e2b.txt`):

| t s | submitted | committed | queue depth | RSS MB | degraded |
|---|---|---|---|---|---|
| 1.0 | 20,008 | 6,257 | 13,751 | 85 | no |
| 2.5 | 50,077 | 15,536 | 34,541 | 193 | no |
| 3.0 | 60,096 | 18,346 | 41,750 | 233 | yes (RAM ack) |
| 10.0 | 200,021 | 61,781 | 138,240 (peak) | 246 | yes |
| 32.6 | 200,021 | 200,021 | 0 | 246 | no |

Before degradation, memory grows about 5 KB per waiting submission (this includes the harness's waiting task). After degradation, submits return at once and the queue grows at the full excess rate. Commit throughput during overload was about 6,200/s.

Does not show: larger multi-event batches, or a slower disk (fsync is `NORMAL` in WAL mode). The degradation time has 0.5 s resolution and comes from one run.

### E3 Projection cache (C4)
Method: 1,000 sessions in one database file, each a copy of one of the 25 real `hya.db` logs (207–1,112 events, 0.2–1.7 MB; fresh session ids), appended through the store. For each S, a fresh store does a warm pass, then 3 round-robin passes over S sessions. Counters record misses, rows and bytes decoded, and snapshot bytes.

| S | n | µs/read | miss rate | rows/read | row bytes/read | snapshot bytes/read | locked fold µs/read |
|---|---|---|---|---|---|---|---|
| 128 | 5 | 20.3 [16.4–23.8] | 0 | 0 | 0 | 0 | 0.2 |
| 256 | 5 | 17.7 [17.1–23.7] | 0 | 0 | 0 | 0 | 0.2 |
| 512 | 5 | 2,023 [2,014–2,096] | 1.000 | 499 | 595,940 | 73,524 | 134–149 |
| 1000 | 5 | 2,076 [2,048–2,114] | 1.000 | 500 | 596,795 | 73,719 | 153–161 |

The resident set was about 1 MB per cached projection (RSS ≈ 250–275 MB with 256 cached). A hit still costs a SQLite tail query, about 17 µs.

Does not show: access patterns other than round-robin. Uniform random access would miss about 1 − 256/S of the time. Sessions longer than about 1,100 events, where snapshot-plus-tail replaces full replay more often.

### E4 Per-step request path (C6)
Method: `crates/hya-backend/tests/perf_request.rs` with a counting global allocator. Contexts are prefixes or extensions of the largest real session (`tools/gen_ctx.py`, copies get fresh UUIDs), folded into a `Projection`. Each pass runs 21 times; the table shows medians.

| Request (clone bytes) | rebuild | clone | encode→Value | Value→bytes | token estimate | SHA-256 | sum | bytes allocated |
|---|---|---|---|---|---|---|---|---|
| 0.64 MB (body 117 KB) | see raw | 37 µs | 95 µs | 48 µs | 382 µs | 346 µs | 946 µs | 2.0 MB |
| 1.31 MB (body 192 KB) | 63 µs | 52 µs | 124 µs | 74 µs | 664 µs | 681 µs | 1,658 µs | 3.9 MB |
| 2.41 MB (body 613 KB) | 152 µs | 133 µs | 449 µs | 246 µs | 2,153 µs | 1,340 µs | 4,473 µs | 9.5 MB |

Min–max per pass is within ±10%, except rebuild, where max was 2–5× the median in one or two of the 21 runs. The OpenAI-chat wire body is much smaller than the in-memory request because reasoning is not replayed for this model. Hashing and estimation still walk the whole request.

Does not show: other protocols' encoders; compaction or rewrite passes that run when the context window is near its limit.

### E5 SSE decode (C7)
Method: `crates/hya-backend/tests/it/provider/perf_sse.rs`. (a) `OpenAiChatDecoder::push` on 200k identical content or reasoning frames. (b) A real `HttpProvider` stream from a loopback server sending a 30 MB body of 200k frames as fast as possible.

| Measure | n | value |
|---|---|---|
| decoder ns/frame (content) | 5 | 1,871 [1,857–1,901]; 40 allocs, 3,401 B allocated |
| decoder ns/frame (reasoning) | 5 | 1,702 [1,699–1,707]; 36 allocs |
| end-to-end frames/s, one stream | 5 | 282,102 [279,090–305,335] (3.5 µs/frame; 45 allocs, 12.3 KB allocated per frame) |

The decoder is about 54% of the end-to-end cost per frame. The consumer was trivial, so the 64-slot channel never filled. Under the real round loop, backpressure would come from the consumer (bus publish, accumulation), not from the channel.

Does not show: the cost of the round loop consuming the events; TLS.

### E6 Event hub (C5)
Method: `crates/hya-backend/src/server/v2/events_perf_tests.rs` (in-crate test). S `frame_stream` subscribers each watch their own session, and `TextDelta` live events are published round-robin to them. The publisher bounds the slowest subscriber's backlog, so the measure is cost, not lag. The table also gives the isolated `wants_engine` scan per event.

| S | n | µs/event | events/s | scan ns/event | resyncs | file |
|---|---|---|---|---|---|---|
| 1 | 5 | 2.80 [2.60–3.78] | 356,537 | 11 | 0 | e6_v2.txt |
| 10 | 5 | 6.61 [5.64–9.65] | 151,303 | 50 | 0 | e6_v2.txt |
| 100 | 5 | 97.7 [85.4–104.7] | 10,238 | 412 | 0 | e6_v2_s100.txt (v1: 95.9 [93.1–104.4]) |
| 1000 | 5 | 1,052.5 [953–1,060] | 950 | 6,740 | 0 | e6_v1.txt |

The v1 harness let subscribers at S=10 lag (resyncs, two timeouts), so those rows are replaced by v2. Its S=1000 rows had no resyncs and are kept. Every subscriber task filters every published frame. That per-subscriber wakeup, not the mutex scan, is about 99% of the cost.

Does not show: real HTTP/SSE or gRPC egress per subscriber; descendant-scoped or global subscribers mixed in.

### E7 Git capture per bash call (C8)
Method: the E1 harness with `PERF_TOOL=bash`: the builtin `bash` runs `true` with this worktree as the workdir, 16 calls per step, 5 reps. A separate traced run uses `strace -f -e execve`.

| Measure | n | value |
|---|---|---|
| dispatch→last for 16 calls | 5 | 214 [208–217] ms (13.4 ms/call) |
| file capture time per call (before + after) | 5 | 11.9–12.4 ms |
| bash execute per call | 5 | 0.78–0.84 ms |
| git processes per call | 1 (exact) | 5: `rev-parse --show-toplevel` ×1, `status --porcelain … --untracked-files=all` ×2, `rev-parse HEAD^{tree}` ×2 |

The 1,040 failed `execve` calls in the trace are the PATH search (13 misses per git launch on this host), not extra processes.

Does not show: larger or dirtier repositories. `git status --untracked-files=all` grows with the work tree.

## 5. New findings not in the candidate list

1. **The writer's time is dominated by rare slow commits (hypothesis: WAL auto-checkpoint on the writer connection).** At c=1, 0.6% of commits take over 1 ms (up to 20–97 ms) and they carry 77% [67–80%] of total writer time (n=5, `e2a_tail.txt`). The median commit is 48 µs, against a 149 µs mean (`e2a.txt`), so the other commits alone would allow 3–4× the measured throughput. I did not test whether these are checkpoints; that needs a `wal_autocheckpoint` change on the writer connection.
2. **The write-queue mutex is held for each cache-miss fold.** About 150 µs per miss (E3, `fold_locked`), against about 0.2 µs on a hit. Under thrash this blocks submits and the writer task.
3. **Fan-out persistence before dispatch.** Each requested call is persisted twice, as two separate transactions (`tool_input_start`, `tool_call_requested`), before any call runs. At N=2560, turn wall time minus dispatch→last is 0.78 s of 1.37 s (E1). That remainder also includes the short second step.
4. **Every projection read queries SQLite even on a hit** (17–25 µs, E1/E3). There are 4 reads per step plus 2 per tool call.
5. **The hub cost is per-subscriber task filtering, not the scan.** At S=1000 the scan is 6.7 µs of a 1,053 µs per-event cost (E6).

## 6. Not verified, and why

- WAL checkpoint as the cause of the slow-commit tail: it needs a production change (pragma on the writer connection). I did not make it.
- C7 backpressure under a realistic consumer: E5 used a trivial consumer. The cost of the round loop per delta (bus publish, accumulation) was not measured separately.
- Concurrent fan-out from several sessions, and a whole-process run at 1,000 streams: not run, because of the host budget. The binding-order section extrapolates from per-unit costs with the assumptions stated there.
- Memory per queued op after degradation: the RSS stayed flat at 233–246 MB while the queue grew from 42k to 138k ops, because freed waiter memory was reused. The per-op size is therefore not isolated.
- Projection access patterns other than round-robin.

## 7. Harness

Code added on the branch (one commit). The bench-gated phase timers and counters are no-ops unless enabled:
- `crates/hya-native-v3-wire/src/domain/bench.rs`: `phase` module (13 timers, 4 counters, a `Timer` guard).
- Timer and counter call sites: `crates/hya-backend/src/engine/engine/turn/tool_gate.rs`, `crates/hya-backend/src/engine/engine/turn.rs`, `crates/hya-backend/src/store/{mod.rs,write_queue.rs,projection_cache.rs}`, `crates/hya-backend/src/core_kernel/kernel/request.rs`, `crates/hya-native-v3-wire/src/domain/context_tokens.rs`.
- Tests, all `#[ignore]`: `crates/hya-backend/tests/it/engine/perf_fanout.rs` (E1, E7), `crates/hya-store/tests/it/perf_store.rs` (E2a, E2b, E3), `crates/hya-backend/tests/perf_request.rs` (E4), `crates/hya-backend/tests/it/provider/perf_sse.rs` (E5), `crates/hya-backend/src/server/v2/events_perf_tests.rs` (E6).
- Outside the repo: `tools/gen_ctx.py` (E4 contexts), `tools/summarize.py` (tables), `tools/run_e7.sh`, `tools/run_rest.sh`.

Historical rerun commands from the original pre-consolidation baseline worktree (`P=/tmp/tb4-analysis/perf-verify`, `N="nice -n 19 ionice -c3"`, `export CARGO_BUILD_JOBS=4`). On current `HEAD`, E1, E2a/E2b, E3, the standalone E4 `perf_request` binary, and E7 have been retired; only E5 (`cargo test --release -p hya-backend --test it perf_decoder_per_frame` / `perf_sse_loopback -- --ignored --nocapture --test-threads=1`) and E6 (`cargo test --release -p hya-backend --lib hub_cost_per_event -- --ignored --nocapture`) remain runnable (see [Performance Bottleneck Harness](../perf-harness.md)):

```sh
# Historical E1 counts / timing (retired at HEAD)
PERF_MODE=counts PERF_N=16,64,256,1024,2560 PERF_DIR=$P/scratch/e1 $N cargo test --release -p hya-engine --test it perf_fanout -- --ignored --nocapture
PERF_MODE=timing PERF_REPS=5 PERF_N=16,64,256,1024,2560 PERF_DIR=$P/scratch/e1 $N cargo test --release -p hya-engine --test it perf_fanout -- --ignored --nocapture
# Historical E7 (retired at HEAD)
$P/tools/run_e7.sh
# Historical E2a / E2b (retired at HEAD)
PERF_C=1,32,1000 PERF_REPS=5 PERF_SECS=5 PERF_DIR=$P/scratch/e2 $N cargo test --release -p hya-store --test it perf_writer_closed -- --ignored --nocapture
PERF_RATE=20000 PERF_SECS=10 PERF_DIR=$P/scratch/e2 $N cargo test --release -p hya-store --test it perf_writer_overload -- --ignored --nocapture
# Historical E3 (retired at HEAD)
PERF_SRC=$P/scratch/srcdb PERF_DIR=$P/scratch/e3 PERF_REPS=5 PERF_PASSES=3 $N cargo test --release -p hya-store --test it perf_projection_cache -- --ignored --nocapture
# Historical E4 standalone binary (retired at HEAD; see e4_request_setup in perf-harness.md)
python3 -I $P/tools/gen_ctx.py $P/scratch/srcdb/db4.db $P/scratch/e4
PERF_CTX=$P/scratch/e4 $N cargo test --release -p hya-backend --test perf_request -- --ignored --nocapture
# E5 (still active on hya-backend)
$N cargo test --release -p hya-backend --test it perf_decoder_per_frame -- --ignored --nocapture --test-threads=1
$N cargo test --release -p hya-backend --test it perf_sse_loopback -- --ignored --nocapture --test-threads=1
# E6 (still active on hya-backend)
PERF_SUBS=1,10,100,1000 PERF_EVENTS=50000 $N cargo test --release -p hya-backend --lib hub_cost_per_event -- --ignored --nocapture
# tables
python3 -I $P/tools/summarize.py $P/raw/e1_timing.txt E1 n wall_ms,dispatch_to_last_ms
```
