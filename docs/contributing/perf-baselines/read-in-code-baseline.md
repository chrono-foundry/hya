# HT-0.4 read-in-code baseline

This baseline measures the remaining HT candidates on
`002fa6870508c1cbc13f1808dff9c416addb9e07` (CHR-101). The checkout includes the
CHR-91–CHR-96 improvements. The grep results exercise the current native
`ScanQueue`, using `spawn_blocking` and scoped OS workers.

## Host and reproduction

The host was a Ryzen 9 5950X (16 cores, 32 logical CPUs), Linux
`6.8.0-142-generic` x86-64. SQLite fixtures lived on ext4 on
`/dev/nvme0n1p2` via `/tmp`. Rust was `rustc 1.100.1 (20ddd0171 2026-11-25)`
and Bun was `1.4.5`. The coordinator reserved the host CPU and disk for this
run. The host load averages were elevated, as recorded below. The harness
serializes compilation and timing, and the measured ranges include system
jitter.

- App and overlay window before `04:24:22 up 65 days, 16:12, 45 users,  load average: 55.05, 50.68, 48.54`.
- App and overlay window after `04:25:46 up 65 days, 16:13, 45 users,  load average: 53.77, 51.40, 48.98`.
- Remaining Rust and adapter window before `04:27:44 up 65 days, 16:15, 45 users,  load average: 55.15, 52.23, 49.54`.
- Remaining Rust and adapter window after `04:28:19 up 65 days, 16:15, 45 users,  load average: 52.72, 51.94, 49.55`.

Use a matching ABI v2 `hya/workspace-files` artifact and Python 3 for the
plugin subprocess. The artifact used here had SHA-256
`4a6e1ab0d862ca1d9e071c15434c31d89a085bb02c58151d79c491bf9e8263bd`.

```sh
export CARGO_TARGET_DIR=/home/yanweiye/Projects/hya/target
export HYA_BENCH_WORKSPACE_LIB=/home/yanweiye/Projects/hya-bundles/target/release/libhya_workspace_files.so
cargo test --locked --release --lib --no-run \
  -p hya-store -p hya-sdk -p hya-engine -p hya-core -p hya-app -p hya-mcp -p hya-plugin
uptime
cargo test --locked --release --lib \
  -p hya-store -p hya-sdk -p hya-engine -p hya-core -p hya-app -p hya-mcp -p hya-plugin \
  read_in_code_ -- --ignored --nocapture --test-threads=1
bun packages/hya-tui/bench/read-in-code.ts
bun scripts/bench-adapter-stdio.ts
uptime
```

The review rerun revised four probes serially. Its uptime readings were
`04:43:42 up 65 days, 16:31, 45 users,  load average: 56.85, 54.08, 51.63` before and
`04:44:11 up 65 days, 16:31, 45 users,  load average: 55.92, 54.08, 51.69` after.
With the same environment variables, build once and then run the exact
filters below.

```sh
cargo test --locked --release -p hya-store -p hya-engine -p hya-app --lib --no-run
for probe in read_in_code_writer_fanout read_in_code_project_changes \
  read_in_code_event_publish read_in_code_workspace_chat_params
do
  cargo test --locked --release -p hya-store -p hya-engine -p hya-app --lib "$probe" \
    -- --ignored --nocapture --test-threads=1
done
```

Each table cell gives the median of five sample statistics and the observed
`[min–max]` across samples. Each latency statistic uses elapsed monotonic
time. Percentiles are nearest-rank within each sample. Where the fixture
changes a client-side input such as session count or payload size, the sample
count remains five per condition. The verdicts address the measured
mechanisms. The implementation acceptance criteria are separate tests.

## Verdicts

| Candidate | Verdict | Median [min–max] | n | Downstream action |
| --- | --- | --- | --- | --- |
| HT-1.2 | confirmed | 50k ops: 1,060.4 [1,060.4–1,060.4] B/op queued, +2,944.0 [2,944.0–2,951.9] B/op for waiting callers. | 5 | Proceed with both a byte budget and a caller admission bound. |
| HT-2.3 | confirmed | 2,560 parts: SDK 5.138 [5.073–5.300] µs/event, Bun 8.011 [7.212–9.479] µs/event. Bun merge flush 248.986 [233.000–260.300] µs. | 5 | Proceed with part indexing. Measure merge separately when validating the frame budget. |
| HT-3.2 | confirmed | Default p99 8.718 [7.934–9.210] ms and >5 ms writer share 78.72 [75.33–81.54]%. Disabled p99 0.038 [0.030–0.039] ms and share 10.40 [7.58–10.72]%. | 5 | Proceed with controlled checkpoint scheduling and a bounded WAL. Investigate the residual single spike. |
| HT-3.3 | confirmed | Result-only p99 rose from 0.074 [0.068–0.095] ms at 1 session to 32.183 [30.302–52.739] ms at 32. At 32, 6,694 [6,251–7,130] results/s. | 5 | Proceed with result batching and validate the request durability fence in the whole turn. |
| HT-3.4 | partly confirmed | At 32 sessions, auxiliary work used 35.27 [26.93–41.05]% of non-overlapping held service. Fenced acquisition averaged 5.141 [4.613–7.193] ms/call. | 5 | Narrow scope to the barrier and high-share operations, then measure production operation frequencies. |
| HT-4.1 | confirmed | At 1,000 sessions, miss rates were 74.83 [73.70–75.22]% uniform and 25.75 [24.98–26.10]% Zipf. | 5 | Proceed with capacity sized for the active set and report the memory budget. |
| HT-4.2 | confirmed | At 256 sessions with uniform access, warm-hit p50 was 14.451 [14.310–21.940] µs. | 5 | Proceed with the in-memory committed-watermark hit path. |
| HT-4.3 | partly confirmed | 128 KiB transcript with held Arc: 16.507 [16.324–16.548] µs and 132,474 [132,474–132,474] B/apply. Unique Arc: 102.043 [101.052–103.502] ns and 0 B. | 5 | Narrow scope to shared-reader copy-on-write first. Miss-lock occupancy and discarded encodes need their own measurements. |
| HT-4.4 | partly confirmed | Query pair grew from 3.511 [3.458–3.597] to 38.260 [37.160–39.362] ms at 100→1,000 sessions. At 1,000, SQLite executed 799,708 [799,348–799,794] VM steps for sessions and 638,279 [637,789–642,934] for files. | 5 | Narrow scope to query shape. Measure pool wait before resizing it. |
| HT-6.3 | confirmed | Git capture (five subprocesses): 4.371 [4.309–4.421] ms vs 0.605 [0.585–0.617] ms in the shell body. | 5 | Proceed with amortizing Git capture for exclusive batch boundaries and verify file attribution. |
| HT-6.4 | partly confirmed | Warm watch 1.440 [1.399–1.910] µs. One edit 7.328 [7.220–8.223] µs. 256 KiB file hash 116.412 [116.195–116.462] µs. | 5 | Narrow scope to large/repeated blob work. Profile dense reader state before changing the normal watch path. |
| HT-6.5 | partly confirmed | Eight scan workers cost 144.024 [130.006–165.775] µs to start and join. The 32-file search took 174.994 [173.676–211.090] µs. | 5 | Narrow scope to the shared scan pool. Paged reads require their own baseline. |
| HT-8.4 | partly confirmed | 32 callers: installed wait 403.629 [374.988–422.909] µs, project wait 1,006.022 [949.465–1,023.770] µs. Fresh 32-entry auth lookup 16.812 [16.721–20.904] µs. | 5 | Narrow scope to generation-gated catalog refresh first. Measure retry routing and refresh-network contention separately. |
| HT-9.3 | partly confirmed | Eight mirror consumers: publisher 349.491 [318.884–393.624] ns/delta bare and 2,044.460 [996.083–2,311.113] ns/delta with one observer. One-part accumulation 4.089 [3.273–4.668] ns/delta. | 5 | Narrow scope to measured publication and observer costs. Profile populated plugin-chain checks separately. |
| HT-10.1 | partly confirmed | Real workspace hook, 2.4 MB: p50 377.836 [352.016–409.747] µs at one caller and 30,996.818 [30,647.452–31,431.295] µs at 32. Aggregate throughput 1,002 [949–1,037] calls/s at 32. | 5 | Narrow scope to measured concurrent hook cost. Profile the host callbacks before prescribing lock or dispatch changes. |
| HT-10.2 | partly confirmed | 32 callers, 1 KiB: plugin round-trip p99 124.352 [122.103–128.433] µs and MCP 131.692 [130.202–137.232] µs. | 5 | Narrow scope to bounded admission and measure real pipe contention at target frame sizes before replacing transport. |
| HT-10.3 | partly confirmed | Bun and Claude both admitted 4,096 [4,096–4,096] simultaneous promises. Bun drained 2.680 [2.221–3.159] µs/call with a fast sink. | 5 | Narrow scope to admission. Slow output drain needs a separate blocked-sink profile. |
| HT-10.4 | confirmed | Bun/Claude host requests were 1,333,917 and 2,635,717 B. Large Bun encode 1.833 [1.827–1.925] ms. Full replies crossed the 1 MiB cap in every sample in both kinds. | 5 | Proceed with smaller hook payloads and bounded reply error handling. |
| HT-11.3 | confirmed | Mutex hold 0.429 [0.425–0.539] µs at 32 scopes and 9.850 [9.798–9.870] µs for 1,000 scans without eviction. Cap 32 with 1,000 prefilled timestamps: 52.741 [52.361–53.644] µs. | 5 | Proceed with bounded per-bind bookkeeping where live scope counts exceed the default cap. |

## 1. WAL checkpoint tail

A fresh WAL database uses the production writer pool and SQLite
`synchronous=NORMAL`. After seeding one session, message and part, truncate
the WAL and submit 1,600 independent commits of an 8 KiB text delta.
The default arm keeps SQLite's 1,000-page autocheckpoint handler. For direct
correlation, a second arm installs a hook that records current WAL pages and
calls the same PASSIVE checkpoint at the default threshold. A third arm uses
`wal_autocheckpoint=0` and records page counts with a hook that performs no
checkpoint. All commits complete in healthy file-backed mode. No reader pins
the WAL.

Commit latency spans `tx.commit().await`. Writer time spans acquisition of
the one writer connection, the SQL statements and commit. Its denominator
excludes cache application and time waiting in the queue. The slow fraction
and share use the brief's strict threshold of 5 ms. WAL counts in the traced
arms are committed frames. The default arm leaves the SQLite hook in place,
so its frame counts are unavailable.

| Mode | p50 ms | p99 ms | p99.9 ms | Max ms | Commits >5 ms (%) | Writer time in >5 ms commits (%) |
| --- | --- | --- | --- | --- | --- | --- |
| default | 0.021 [0.017–0.023] | 8.718 [7.934–9.210] | 20.880 [20.773–21.961] | 21.056 [20.805–39.934] | 1.312 [1.312–1.312] | 78.718 [75.328–81.541] |
| traced | 0.021 [0.017–0.022] | 8.655 [8.642–9.023] | 20.716 [20.366–21.776] | 20.798 [20.457–22.928] | 1.312 [1.312–1.312] | 77.462 [75.818–80.495] |
| disabled | 0.023 [0.020–0.027] | 0.038 [0.030–0.039] | 0.217 [0.212–0.226] | 8.807 [8.609–9.001] | 0.062 [0.062–0.062] | 10.397 [7.578–10.722] |

| Mode | PASSIVE checkpoints | Checkpoint page range | Checkpoint commit mean ms | Peak pages | Slow checkpoint commits |
| --- | --- | --- | --- | --- | --- |
| traced | 10 [10–10] | 1,001 [1,001–1,001] (min), 1,003 [1,003–1,003] (max) | 20.598 [20.229–21.493] | 1,003 [1,003–1,003] | 10 [10–10] |
| disabled | 0 [0–0] | — | — | 10,047 [10,047–10,047] | 0 [0–0] |

All ten traced checkpoints per sample landed above 5 ms, at 1,001–1,003
pages. With checkpointing disabled, the peak reached 10,047 pages and each
sample still recorded one commit above 5 ms. The trace establishes which
commits executed a checkpoint. The remaining slow commits warrant a
separate look at WAL resets, syncs and scheduler delay.

[Raw WAL samples](raw/ht04-wal.txt)

## 2. Multi-session fan-out and auxiliary writer occupancy

One producer per session submits 64 individually durable tool results with
256-byte outputs. All requests already exist in the event log. The mixed
scenario adds eight fenced tool results, eight state CAS inserts, eight claim
renewals, eight 4 KiB file blobs, and one pre-encoded snapshot upsert per
session. The fenced probe uses the same transaction barrier, lease fence,
append and commit as the engine path. The snapshot probe acquires the writer
and executes the production SQL upsert. A real cache read only attempts that
write when it can take the writer without waiting, so this fixture controls
the number of snapshot writes.

Queued results, blobs and raw transactions start their held-service clock
after `BEGIN IMMEDIATE` returns. The SQLite worker ends each transaction
span in the `COMMIT` profile callback, before SQLx can return the
connection to the pool. Snapshot timing starts after pool acquisition and
ends while the connection is still held. The fixture checks the operation
counts and asserts that all six classes' spans are disjoint. Acquisition
and fence waits are recorded separately and excluded from service shares.
Raw wait includes the barrier, pool wait and `BEGIN IMMEDIATE`. The shares
describe the fixture's fixed operation mix.

| Sessions | Workload | Results/s | Result p50 ms | Result p99 ms |
| --- | --- | --- | --- | --- |
| 1 | results only | 20,739 [15,046–21,680] | 0.046 [0.045–0.064] | 0.074 [0.068–0.095] |
| 1 | mixed | 13,272 [10,661–14,485] | 0.047 [0.043–0.059] | 0.079 [0.066–0.093] |
| 8 | results only | 6,430 [6,312–9,163] | 0.361 [0.344–0.400] | 29.181 [25.699–30.606] |
| 8 | mixed | 5,477 [4,547–5,829] | 0.371 [0.353–0.531] | 29.075 [26.371–30.946] |
| 32 | results only | 6,694 [6,251–7,130] | 1.461 [1.360–1.559] | 32.183 [30.302–52.739] |
| 32 | mixed | 4,667 [4,442–4,840] | 1.537 [1.378–1.949] | 31.222 [30.803–31.994] |

| Sessions | Writer operation | Held service ms per sample | Service share % | Barrier/acquisition wait ms per sample |
| --- | --- | --- | --- | --- |
| 1 | Queued result | 1.663 [1.389–1.918] | 62.87 [62.00–63.84] | 0.889 [0.830–1.268] |
| 1 | File blob | 0.205 [0.178–0.215] | 7.84 [7.16–7.93] | 0.112 [0.109–0.157] |
| 1 | Snapshot | 0.066 [0.055–0.071] | 2.47 [2.02–2.73] | 0.002 [0.002–0.003] |
| 1 | Fenced result | 0.356 [0.310–0.410] | 13.64 [13.10–13.84] | 0.125 [0.119–0.175] |
| 1 | State CAS | 0.140 [0.125–0.159] | 5.28 [5.01–5.58] | 0.135 [0.131–0.172] |
| 1 | Claim renewal | 0.206 [0.184–0.242] | 8.05 [7.77–8.21] | 0.119 [0.118–0.162] |
| 8 | Queued result | 29.271 [27.060–32.899] | 81.20 [79.45–81.94] | 8.984 [8.609–14.483] |
| 8 | File blob | 1.476 [1.423–1.893] | 4.23 [4.13–4.57] | 1.405 [1.359–2.161] |
| 8 | Snapshot | 0.300 [0.254–0.353] | 0.80 [0.74–0.97] | 0.746 [0.675–1.000] |
| 8 | Fenced result | 2.524 [2.351–3.226] | 7.52 [6.81–7.79] | 135.269 [26.014–205.773] |
| 8 | State CAS | 0.889 [0.836–1.197] | 2.47 [2.42–2.89] | 22.182 [20.846–31.172] |
| 8 | Claim renewal | 1.342 [1.307–1.867] | 3.79 [3.67–4.51] | 17.573 [17.096–26.038] |
| 32 | Queued result | 117.171 [103.850–121.254] | 64.73 [58.95–73.07] | 38.490 [34.371–46.716] |
| 32 | File blob | 15.905 [14.953–24.395] | 9.44 [8.69–13.74] | 25.701 [15.352–26.846] |
| 32 | Snapshot | 20.908 [10.428–21.717] | 11.34 [6.44–12.33] | 31.949 [31.521–33.583] |
| 32 | Fenced result | 9.921 [9.005–18.279] | 5.74 [5.24–10.38] | 1,316.187 [1,181.023–1,841.346] |
| 32 | State CAS | 3.287 [3.013–3.818] | 1.94 [1.75–2.04] | 416.978 [381.956–448.787] |
| 32 | Claim renewal | 5.642 [4.954–13.988] | 3.08 [2.81–7.73] | 323.000 [294.103–505.351] |

[Raw fan-out samples](raw/ht04-fanout.txt)

## 3. Projection reads and copy-on-write

Each session has one active message with one part and 24 256-byte deltas
(27 events total). A seeded PRNG selects a session uniformly or with
Zipf exponent 1.0. The cache resets for each condition. Each sample discards
2,000 reads before timing 4,000 single-client calls to
`read_projection_shared`. A cache lookup just before timing identifies a
hit or miss. It touches the same entry the read will touch and incurs its
own cost outside the window. The fixture avoids the default snapshot
interval, so misses replay the log. This measures a particular projection
size and read-pool concurrency of one. A dash for miss latency means fewer
than five batches recorded any misses.

The copy-on-write fixture advances a warmed cache using a `TextEnd` event,
which changes the watermark without growing the transcript. It times 1,000
applications and counts gross Rust allocation requests, with a reader's
`Arc<Projection>` either held across the call or absent. The held reader
verifies its earlier watermark. Requested allocation size includes vector,
string and Arc storage. It is an allocation proxy for clone cost.

The project query fixture varies session count with 35 log events and four
unique file changes per session. All timestamps are in the window. Each
sample discards the first query pair and averages 20 calls to each store
method with tracing off. A separate diagnostic pass runs both actual
queries with `SQLITE_TRACE_PROFILE`. It reads VM steps, full-scan steps
and sorts from `sqlite3_stmt_status` on the executed statements and uses
their expanded SQL for both `EXPLAIN QUERY PLAN` captures. VM steps measure
executed SQLite instructions. Full-scan steps count full table scan
advances. Indexed row visits fall outside that counter. Returned rows are
counted from the actual results. The raw output retains both plans for all
three sizes.

| Sessions | Access | Miss % | Read p50 µs | Read p99 µs | Hit p50 µs | Miss p50 µs |
| --- | --- | --- | --- | --- | --- | --- |
| 128 | Uniform | 0.000 [0.000–0.000] | 13.890 [12.651–22.291] | 23.841 [15.101–29.750] | 13.890 [12.651–22.291] | — |
| 128 | Zipf 1.0 | 0.025 [0.025–0.075] | 13.820 [13.450–21.231] | 24.090 [19.780–30.761] | 13.820 [13.450–21.231] | 60.241 [56.881–124.292] |
| 256 | Uniform | 0.000 [0.000–0.025] | 14.451 [14.310–21.940] | 24.410 [19.181–26.931] | 14.451 [14.310–21.940] | — |
| 256 | Zipf 1.0 | 0.500 [0.475–0.800] | 14.370 [13.450–21.770] | 25.651 [25.370–29.801] | 14.361 [13.440–21.751] | 58.621 [57.692–110.892] |
| 512 | Uniform | 49.975 [49.775–50.800] | 44.401 [29.200–49.761] | 122.662 [63.651–125.703] | 17.510 [14.550–19.970] | 63.851 [55.321–66.981] |
| 512 | Zipf 1.0 | 14.500 [13.175–14.850] | 15.310 [14.360–18.450] | 112.242 [61.312–123.303] | 14.810 [14.161–17.750] | 59.911 [56.121–62.641] |
| 1000 | Uniform | 74.825 [73.700–75.225] | 58.081 [54.481–59.651] | 127.853 [65.141–135.873] | 17.560 [15.351–19.891] | 61.281 [56.211–64.431] |
| 1000 | Zipf 1.0 | 25.750 [24.975–26.100] | 15.850 [14.220–20.671] | 65.031 [63.632–117.843] | 14.960 [13.710–17.920] | 58.461 [54.931–62.561] |

| Text bytes | Reader Arc held | Apply ns | Allocated B/apply |
| --- | --- | --- | --- |
| 8192 | false | 101.582 [100.473–102.622] | 0 [0–0] |
| 8192 | true | 318.924 [318.666–331.136] | 9,594 [9,594–9,594] |
| 131072 | false | 102.043 [101.052–103.502] | 0 [0–0] |
| 131072 | true | 16,507.227 [16,323.743–16,547.515] | 132,474 [132,474–132,474] |

| Sessions | Query | Returned rows | VM steps | Full-scan steps | Sorts | Latency ms |
| --- | --- | --- | --- | --- | --- | --- |
| 100 | Sessions | 100 [100–100] | 80,431 [80,431–80,432] | 0 [0–0] | 2 [2–2] | 1.384 [1.348–1.391] |
| 100 | Files | 200 [200–200] | 64,949 [64,949–65,554] | 0 [0–0] | 2 [2–2] | 2.120 [2.088–2.220] |
| 500 | Sessions | 200 [200–200] | 400,722 [400,688–400,862] | 0 [0–0] | 2 [2–2] | 7.966 [7.863–8.222] |
| 500 | Files | 200 [200–200] | 319,289 [319,289–321,434] | 0 [0–0] | 2 [2–2] | 10.805 [9.929–11.742] |
| 1000 | Sessions | 200 [200–200] | 799,708 [799,348–799,794] | 0 [0–0] | 2 [2–2] | 16.421 [16.234–16.623] |
| 1000 | Files | 200 [200–200] | 638,279 [637,789–642,934] | 0 [0–0] | 2 [2–2] | 21.637 [20.926–22.942] |

| Sessions | Query pair ms |
| --- | --- |
| 100 | 3.511 [3.458–3.597] |
| 500 | 18.867 [17.792–19.964] |
| 1000 | 38.260 [37.160–39.362] |

[Raw projection samples](raw/ht04-projection.txt)

## 4. SDK mirror and TUI overlay

Each sample creates one unfinished message with 16–2,560 text parts. Batches
of 16 eight-byte live deltas target the last part, a worst-case linear lookup.
At a hypothetical 1,000 deltas/s, that is one 16 ms flush interval. The
benchmarks omit pacing and time the work itself. The SDK flush consumes
`SessionMirror::messages()` and visits part lengths. The Bun flush calls
`TranscriptOverlay.messages()` and `mergeTranscript` against one unfinished
projected message with the same part IDs. Each sample discards 20 batches and
times 1,000 more. Actual rendering and the complete 5,000 tok/s UI path are
outside this measurement.

| Parts | SDK fold ns/event | SDK flush µs | Bun fold ns/event | Bun flush µs |
| --- | --- | --- | --- | --- |
| 16 | 34.881 [33.943–45.979] | 0.035 [0.034–0.044] | 123.583 [66.215–162.034] | 2.416 [1.778–3.803] |
| 64 | 168.135 [167.588–179.039] | 0.056 [0.056–0.061] | 190.050 [187.504–215.446] | 5.731 [5.528–6.112] |
| 256 | 532.431 [526.011–539.441] | 0.148 [0.146–0.154] | 679.257 [667.730–706.123] | 19.217 [18.611–19.446] |
| 1024 | 544.604 [536.431–591.362] | 0.747 [0.746–0.764] | 2,062.051 [1,955.356–2,154.206] | 79.221 [78.706–88.173] |
| 2560 | 5,138.123 [5,073.108–5,300.259] | 2.030 [2.006–2.451] | 8,010.859 [7,211.662–9,478.768] | 248.986 [233.000–260.300] |

[Raw mirror and overlay samples](raw/ht04-client.txt)

## 5. Per-delta publication

The existing isolated `Open::append` samples cover 16,384 32-byte deltas
into the last of one or four open parts. The revised publication probe
feeds the same delta sequence through `publish_live` on an eight-worker
Tokio runtime. Each of one or eight subscribers maps the delta into a typed
v2 frame, applies it to a real `hya_sdk::SessionMirror` and checks the final
text. The active chain has one native observer and the test checks full
delivery. Independent replays time chain checks, bus publish (including
the envelope clone when observing), and observer enqueue. Each replay
enables one phase timer. A separate replay with phase timers disabled
reports producer and drained wall time, including completion of the mirrors
and observer. The phase timings are elapsed time from separate replays.
The fixture covers in-process folding. Network transport and populated
global plugin chains fall outside the measurement.

| Open parts | Text accumulation ns/delta |
| --- | --- |
| 1 | 4.089 [3.273–4.668] |
| 4 | 5.563 [4.419–5.631] |

| Observers | Subscribers | Checks ns/delta | Bus ns/delta | Enqueue ns/delta | Producer ns/delta | Drained wall ns/delta |
| --- | --- | --- | --- | --- | --- | --- |
| 0 | 1 | 39.791 [33.874–42.765] | 141.895 [111.981–263.782] | 0.000 [0.000–0.000] | 401.361 [219.740–447.323] | 567.999 [443.932–583.353] |
| 0 | 8 | 38.414 [35.356–49.274] | 298.056 [264.912–336.529] | 0.000 [0.000–0.000] | 349.491 [318.884–393.624] | 1,305.738 [790.043–1,929.694] |
| 1 | 1 | 276.312 [159.797–303.415] | 404.791 [182.529–619.268] | 470.566 [462.586–962.812] | 1,465.095 [703.518–2,053.497] | 1,500.837 [795.189–2,056.298] |
| 1 | 8 | 272.893 [144.470–320.814] | 991.238 [557.546–1,218.769] | 801.783 [492.510–1,096.057] | 2,044.460 [996.083–2,311.113] | 2,154.934 [1,513.418–2,713.586] |

[Raw per-delta samples](raw/ht04-round.txt)

## 6. Hook and stdio dispatch

- The actual `workspace-references` hook from `hya/workspace-files` is
  loaded through the v2 loader with the app host runtime, one session and
  one local reference. On eight Tokio workers, one or 32 barrier-started
  callers each run 32 calls through the same hook chain and verify the
  injected guidance. Latency includes the chain's input clone, hook body
  and real host callbacks. The caller's own input clone is outside that
  latency timer and inside the batch throughput window. This local-path
  fixture exercises concurrent hook calls. The Git reference materializer
  coordinates work in background tasks and falls outside the fixture.
  The hook exposes no lock-wait counter for the local path, so the table
  reports latency and throughput without attributing elapsed time to a
  mutex. A serial pass measures request-to-Value preparation, diagnostic
  JSON size and encoding time.

- Plugin and MCP transport loops use their actual clients over a Tokio
  duplex stream and a local JSON-RPC peer. Each of 1/8/32 callers sends
  128 1 KiB argument bodies. Latency includes per-client writer lock
  acquisition, JSON framing, flush, peer decode and reply demultiplexing.
  Kernel pipe costs are outside this fixture.
- For the large-plugin path, 200 code-like messages hold 1.2 or 2.4 million
  input text bytes. The host runs the real plugin hook adapter with Bun and
  Claude declarations, against an isolated Python stdio peer. The peer
  verifies the request and returns a compact rewritten response. The test
  also uses a fresh peer per sample to echo the full request and measure
  rejection at the host's 1 MiB inbound limit. Timed frame preparation
  separately reproduces the host's typed conversion and JSON-RPC encoding
  with a one-digit request ID.
- The adapter admission probe calls the checked-in copies of `runStdio`
  for Bun and Claude. An in-memory input offers 128, 1,024 or 4,096 requests
  with 1 KiB bodies. The handler holds all promises until the last
  request starts. The fixture records peak admission and verifies every
  reply. The sink accepts output immediately, so this measures admission,
  parsing, serialization and output chaining with a fast sink.

| Context bytes | Concurrent callers | Hook p50 µs | Hook p99 µs | Calls/s |
| --- | --- | --- | --- | --- |
| 1,200,000 | 1 | 333.066 [304.125–380.416] | 570.650 [461.708–1,391.613] | 1,701 [1,221–1,858] |
| 1,200,000 | 32 | 25,959.473 [25,453.074–28,492.875] | 34,249.612 [32,978.400–46,142.119] | 1,204 [1,032–1,240] |
| 2,400,000 | 1 | 377.836 [352.016–409.747] | 694.912 [676.061–808.093] | 1,449 [1,442–1,607] |
| 2,400,000 | 32 | 30,996.818 [30,647.452–31,431.295] | 40,784.861 [32,539.994–51,171.375] | 1,002 [949–1,037] |

| Workspace hook context bytes | Diagnostic JSON bytes | Prepare µs | Diagnostic encode µs |
| --- | --- | --- | --- |
| 1,200,000 | 1,333,927 | 225.294 [221.112–256.366] | 801.439 [787.044–932.508] |
| 2,400,000 | 2,635,727 | 308.739 [296.537–317.650] | 1,670.428 [1,542.166–1,704.430] |

| Client | Callers | p50 round trip µs | p99 round trip µs |
| --- | --- | --- | --- |
| plugin | 1 | 3.500 [3.440–4.261] | 5.730 [4.330–8.800] |
| plugin | 8 | 27.400 [26.950–27.681] | 31.311 [30.661–40.011] |
| plugin | 32 | 121.293 [118.723–122.822] | 124.352 [122.103–128.433] |
| mcp | 1 | 3.620 [3.450–3.660] | 5.600 [4.550–6.401] |
| mcp | 8 | 28.480 [27.851–28.641] | 34.490 [33.220–45.060] |
| mcp | 32 | 127.383 [124.352–127.863] | 131.692 [130.202–137.232] |

| Declared adapter | Context bytes | Request NDJSON bytes | Typed prep ms | Encode ms | Compact reply ms | Oversized rejection ms |
| --- | --- | --- | --- | --- | --- | --- |
| bun | 1,200,000 | 1,333,917 | 0.447 [0.443–0.504] | 0.955 [0.948–0.993] | 5.338 [4.921–5.456] | 8.149 [8.052–8.325] |
| bun | 2,400,000 | 2,635,717 | 0.572 [0.569–0.598] | 1.833 [1.827–1.925] | 8.803 [8.692–9.928] | 14.488 [14.285–15.143] |
| claude | 1,200,000 | 1,333,917 | 0.603 [0.451–0.634] | 1.554 [0.999–1.627] | 7.239 [4.899–8.054] | 8.105 [8.017–8.517] |
| claude | 2,400,000 | 2,635,717 | 0.581 [0.571–0.582] | 1.834 [1.823–1.843] | 8.649 [8.565–8.862] | 15.140 [14.974–15.390] |

| Adapter | Offered | Peak active | Admission µs/call | Drained µs/call |
| --- | --- | --- | --- | --- |
| bun | 128 | 128 [128–128] | 3.193 [2.301–12.955] | 4.228 [2.997–15.670] |
| bun | 1,024 | 1,024 [1,024–1,024] | 2.458 [1.927–2.920] | 3.097 [2.680–3.567] |
| bun | 4,096 | 4,096 [4,096–4,096] | 1.640 [1.458–2.188] | 2.680 [2.221–3.159] |
| claude | 128 | 128 [128–128] | 2.203 [1.982–3.658] | 3.203 [2.716–4.831] |
| claude | 1,024 | 1,024 [1,024–1,024] | 1.344 [1.212–1.529] | 1.975 [1.765–3.071] |
| claude | 4,096 | 4,096 [4,096–4,096] | 1.431 [1.355–1.659] | 2.017 [1.929–2.657] |

[Raw hook and transport samples](raw/ht04-hooks.txt)

## 7. Fixed cost per round and tool call

- Installed refresh repeats `refresh_scoped` against an unchanged local
  SQLite bundle registry. Project refresh repeats `refresh_project` on one
  trusted root with an unchanged config and no project bundles. Using one
  current-thread runtime, 1/8/32 logical callers each make 64 calls. Timers
  cover the outer watched-config lock, inner generation lock and the
  per-project lock. The inner generation interval is part of the outer
  hold. Configs, scopes, and generation are initialized before sampling.
- The scope sweep fills the engine's timestamp map with 32 or 1,000
  unpinned scopes. It times 100 sweeps per sample with no expiry and with
  caps of 32 or 1,000. Per-scope checks use the real runtime registry.
  Dropping overlays with large loaded catalogs and pinning under load are
  outside this fixture.
- OAuth calls resolve a fresh synthetic bearer 1,000 times per sample from
  a local `auth.json` with either 1 or 32 entries. This includes file
  read and parse, credential lookup and expiry check, with zero HTTP refresh
  calls. A separate loop times path canonicalization with an existing
  directory or a three-component missing suffix. The request digest uses
  the post-CHR-95 canonical encoder on the same context as the hook tests.
- Git capture times `GitCapture::before`, `bash -c true`, and
  `GitCapture::after` on a clean single-file Git repository. Thirty-two
  repetitions per sample exercise the three pre-command and two
  post-command Git subprocesses.
- The Linux workspace fixture inventories 1,024 files, then compares 100
  unchanged checkpoints with 100 single-file edits per sample. Changed
  timings include decoding and collecting the file stamp. The file
  snapshot probe compares 4 KiB and 256 KiB raw content hash CPU time and
  the full read/hash/blob path against an in-memory store. Snapshots of the
  same contents use the store's normal hash deduplication.
- Grep measures starting and joining the real `ScanQueue`, an empty
  `spawn_blocking` round trip, and native directory searches over zero
  and 32 tiny files. Each sample uses 100 repetitions per condition and
  checks the result count. The search timings characterize fixed costs on small directories.

| Refresh | Callers | Outer wait µs | Outer hold µs | Inner generation wait µs | Inner generation hold µs |
| --- | --- | --- | --- | --- | --- |
| installed | 1 | 0.030 [0.029–0.041] | 12.799 [11.798–13.811] | 0.032 [0.030–0.039] | 0.042 [0.040–0.053] |
| installed | 8 | 88.020 [76.965–95.042] | 12.263 [10.758–13.224] | 0.030 [0.029–0.036] | 0.040 [0.040–0.050] |
| installed | 32 | 403.629 [374.988–422.909] | 12.785 [11.914–13.450] | 0.035 [0.035–0.039] | 0.041 [0.041–0.049] |
| project | 1 | 0.058 [0.042–0.100] | 35.033 [31.455–47.269] | — | — |
| project | 8 | 223.256 [222.063–287.544] | 31.819 [31.646–40.847] | — | — |
| project | 32 | 1,006.022 [949.465–1,023.770] | 32.256 [30.404–32.800] | — | — |

| Scope timestamps | Limit | Hold µs | Total sweep µs |
| --- | --- | --- | --- |
| 32 | 32 | 0.429 [0.425–0.539] | 0.540 [0.534–0.649] |
| 1000 | 32 | 52.741 [52.361–53.644] | 86.419 [85.949–87.379] |
| 1000 | 1000 | 9.850 [9.798–9.870] | 10.399 [10.347–10.418] |

| Operation | Input | µs/op |
| --- | --- | --- |
| Fresh OAuth bearer | 1 entries / 854 B | 2.804 [2.783–6.015] |
| Fresh OAuth bearer | 32 entries / 18,545 B | 16.812 [16.721–20.904] |
| Path canonicalization | existing | 0.976 [0.967–1.071] |
| Path canonicalization | missing | 4.395 [4.385–4.481] |
| Canonical request digest | 1,200,000 B text | 1,226.667 [1,216.721–1,235.524] |
| Canonical request digest | 2,400,000 B text | 2,469.726 [2,417.024–2,471.560] |
| Git capture | before | 2,617.635 [2,541.956–2,699.678] |
| Git capture | after | 1,760.669 [1,695.917–1,772.413] |
| Git capture | before + after | 4,370.759 [4,309.460–4,421.108] |
| Bash body | true | 605.037 [584.783–616.658] |
| Workspace watch | cold 1,024 files | 1,242.683 [1,189.592–1,324.454] |
| Workspace watch | warm unchanged | 1.440 [1.399–1.910] |
| Workspace watch | warm one edit | 7.328 [7.220–8.223] |
| File hash | 4,096 B | 2.944 [2.934–3.167] |
| File snapshot | 4,096 B | 28.995 [27.608–41.525] |
| File hash | 262,144 B | 116.412 [116.195–116.462] |
| File snapshot | 262,144 B | 211.980 [203.963–217.460] |
| Grep | worker create + join | 144.024 [130.006–165.775] |
| Grep | empty blocking hop | 8.296 [7.329–8.507] |
| Grep | empty directory | 142.298 [139.076–168.482] |
| Grep | 32 files | 174.994 [173.676–211.090] |

[Raw fixed-cost samples](raw/ht04-fixed.txt)

## 8. Degraded writer queue memory

A held writer transaction prevents progress while the normal enqueue path
accepts 10,000 or 50,000 single-event writes. Each writes a text delta with
128 data bytes. In the degraded arm, submit returns immediately, leaving
queue entries and their owned events and JSON strings. In the healthy
waiting arm, tasks remain suspended with their oneshot receivers and output
copies. The current-thread counting allocator measures net live Rust
allocation requests. The difference between arms estimates waiting-call
overhead for this fixture. The preallocated collection of join handles,
SQLite's native allocations, OS thread stacks and allocator size-class
rounding are outside the count. The test cancels its waiters and clears the stalled entries before releasing
the writer.

| Queued ops | Degraded queue B/op | Waiting queue + task B/op | Waiting overhead B/op |
| --- | --- | --- | --- |
| 10,000 | 1,073.5 [1,073.5–1,073.5] | 4,017.5 [4,017.5–4,030.6] | 2,944.0 [2,944.0–2,957.1] |
| 50,000 | 1,060.4 [1,060.4–1,060.4] | 4,004.4 [4,004.4–4,012.3] | 2,944.0 [2,944.0–2,951.9] |

[Raw memory samples](raw/ht04-memory.txt)

## Verification

The original 24 ignored Rust benchmarks and both Bun benchmarks produced five usable
samples per scenario. The initial Rust command exited 101 after the eight
app tests passed because the grep search fixture lacked an allow rule. The
remaining 16 Rust tests passed in the corrected run. The first TUI suite
timed out in four extension-host tests. Installing the SDK's locked
dependencies resolved the failures.

| Gate | Exit | Result |
| --- | ---: | --- |
| `cargo test --locked -p hya-store -p hya-sdk -p hya-engine -p hya-core -p hya-app -p hya-mcp -p hya-plugin --no-run` | 0 | All touched Rust unit and integration targets compiled. |
| `(cd packages/hya-tui && bun test)` | 0 | 912 passed, 1 optional gRPC process test skipped, 0 failed. |
| `cargo run --locked -p xtask -- perf-gate --structural` | 0 | All seven active counters matched their ceilings. Stream conversions and wire encodes are pending in the gate. |
| `cargo run --locked -p xtask -- check-abi` | 0 | ABI semver `2.0.0`, contract `2e4340ea4bd9e7fd`. |
| `cargo run --locked -p xtask -- boundary-check` | 0 | No violations reported. |
| `git diff --check` | 0 | Clean. |

The review rerun supersedes the four revised probe results and removes the
synthetic native-lock result. Each revised probe passed individually with five
samples per condition. The post-review fast gates all exited 0.

| Review gate | Exit | Result |
| --- | ---: | --- |
| `cargo test --locked -p hya-store -p hya-engine -p hya-app --no-run` | 0 | Unit and integration targets compiled. |
| `cargo run --locked -p xtask -- perf-gate --structural` | 0 | All seven active counters passed. |
| `cargo run --locked -p xtask -- check-abi` | 0 | ABI semver `2.0.0`, contract `2e4340ea4bd9e7fd`. |
| `cargo run --locked -p xtask -- boundary-check` | 0 | No violations reported. |
| `git diff --check` | 0 | Clean. |

[Exact commands and gate output](raw/ht04-verification.txt)
