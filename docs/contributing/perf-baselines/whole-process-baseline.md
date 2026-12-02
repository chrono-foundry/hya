# Whole-process load baseline

The Linux harness drove release-build `hya` at `57371d5c` on December 2,
2026 UTC. The runtime sources and ABI contract came from that revision. The
backend executable's SHA-256 was
`da1b5990b951fea3e9474e29424c7f4cde0c613422e007f03eb0b046c7245eb3`.
Default mode used the 21 bundles from the local official `hya-bundles`
checkout at `75cae0f`, packaged from the prebuilt release libraries into
each run's registry. These local packages have local provenance. Bare mode
used `--bare`. Both modes used fresh workdirs, homes, and SQLite databases.
The host exposed 32 logical CPUs and had a soft descriptor limit of
1,048,576.

## Reproduction

Build the two release executables with `cargo build --release -p hya-backend
-p xtask`. Use the same backend executable for every run. Run the N=8
command five times per mode, then run each later ramp point once. For
`--mode default`, pass `--bundles-dir ~/Projects/hya-bundles`.

```sh
xtask=target/release/xtask
hya=target/release/hya
mode=bare

# N=8 (five samples per mode). Repeat at 32, 64, and 128 (one sample each).
"$xtask" load-driver --hya-bin "$hya" --mode "$mode" --preset target \
  --concurrent-streams 8 --tool-calls-per-step 0 --subscribers per-session \
  --timeout-secs 90 --out /tmp/hya-load.json

# At 128, repeat the text case once each with --subscribers global and none.
# Single-session large fan-out.
"$xtask" load-driver --hya-bin "$hya" --mode "$mode" --preset target \
  --concurrent-streams 1 --timeout-secs 90 --out /tmp/hya-tools.json

# Text-only saturation with a 15 s load window.
"$xtask" load-driver --hya-bin "$hya" --mode "$mode" --preset target \
  --tool-calls-per-step 0 --duration-secs 15 --timeout-secs 90 \
  --out /tmp/hya-text-1000.json

# Combined target with a 10 s load window.
"$xtask" load-driver --hya-bin "$hya" --mode "$mode" --preset target \
  --duration-secs 10 --timeout-secs 90 --out /tmp/hya-target.json
```

The target preset paces 5,000 logical tokens/s per provider stream and
offers 5,000 marked frames per step. With tools enabled, the step appends
2,560 read calls and the provider sends a short final response after the tool
results. Step latency spans submission through turn completion, including
both model requests when tools run. Setup and teardown are outside the
measured load window. Provider and client ran on the same host as the
backend, so they compete for CPU. The achieved emission rate measures the
full load window and depends on admission, pacing, transport and overload.

## Measurements

N=8 values are medians across five runs with the observed range in brackets.
Other rows are individual ramp observations. Delivered percentage counts
received marker samples divided by emitted marked frames. Delta percentiles
describe delivered samples. Resyncs count client signals, including repeated
signals across subscriptions. CPU is time-weighted backend user plus
system cores. RSS is the backend's high-water mark including startup.
WAL size is the largest sampled value. The last SQLite sample and final
counters can differ slightly in timestamp at the cutoff.

| Case | Mode | Runs | Outcome | Completed | Peak streams | Delivered % | Resyncs | Delta p95 ms | Step p95 ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 8 text | bare | 5 | completed | 8 [8–8] | 8 [8–8] | 100.00 [100.00–100.00] | 0 [0–0] | 19.45 [19.45–20.48] | 1070.08 [1043.85–1070.69] |
| 8 text | default | 5 | completed | 8 [8–8] | 8 [8–8] | 100.00 [100.00–100.00] | 0 [0–0] | 20.48 [20.48–20.48] | 1304.92 [1232.51–1358.43] |
| 32 text | bare | 1 | completed | 32 | 32 | 19.07 | 788064 | 163.84 | 1167.94 |
| 32 text | default | 1 | completed | 32 | 28 | 46.58 | 658756 | 188.41 | 2228.22 |
| 64 text | bare | 1 | completed | 64 | 64 | 3.86 | 1080246 | 245.76 | 1355.12 |
| 64 text | default | 1 | completed | 64 | 28 | 28.42 | 1363972 | 221.18 | 3538.94 |
| 128 text | bare | 1 | completed | 128 | 128 | 1.58 | 1352734 | 1114.11 | 2210.82 |
| 128 text | default | 1 | completed | 128 | 28 | 6.55 | 3234694 | 221.18 | 5709.14 |
| 128 global | bare | 1 | completed | 128 | 128 | 1.55 | 18 | 73.73 | 1369.65 |
| 128 global | default | 1 | completed | 128 | 28 | 100.00 | 0 | 19.45 | 5767.17 |
| 128 no SSE | bare | 1 | completed | 128 | 128 | — | 0 | — | 1351.93 |
| 128 no SSE | default | 1 | completed | 128 | 28 | — | 0 | — | 5656.55 |
| 1 × 2,560 tools | bare | 1 | completed | 1 | 1 | 100.00 | 0 | 38.91 | 3402.98 |
| 1 × 2,560 tools | default | 1 | completed | 1 | 1 | 100.00 | 0 | 38.91 | 4903.84 |
| 1,000 text | bare | 1 | duration | 1 | 565 | 0.33 | 1634265 | 9437.18 | 11882.81 |
| 1,000 text | default | 1 | duration | 53 | 26 | 6.94 | 595878 | 4063.23 | 14680.06 |
| 1,000 × 2,560 tools | bare | 1 | duration | 0 | 760 | 0.39 | 240601 | 3276.80 | — |
| 1,000 × 2,560 tools | default | 1 | duration | 0 | 15 | 6.63 | 820756 | 4063.23 | — |

| Case | Mode | Peak turns | Emit/s | Events/s | CPU cores | RSS MiB | Tool results | WAL MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 8 text | bare | 8 [8–8] | 37377 [37356–38316] | 112 [112–115] | 3.38 [2.99–3.59] | 58 [57–58] | 0 [0–0] | 1.9 [1.8–1.9] |
| 8 text | default | 8 [8–8] | 30651 [29444–32452] | 104 [100–110] | 3.21 [3.20–3.41] | 1426 [1340–1558] | 0 [0–0] | 2.1 [2.1–2.1] |
| 32 text | bare | 32 | 136972 | 411 | 23.93 | 92 | 0 | 4.0 |
| 32 text | default | 32 | 71444 | 243 | 21.18 | 3377 | 0 | 3.9 |
| 64 text | bare | 64 | 236090 | 708 | 21.46 | 111 | 0 | 4.0 |
| 64 text | default | 64 | 90049 | 306 | 24.43 | 4559 | 0 | 3.9 |
| 128 text | bare | 128 | 289440 | 868 | 21.88 | 161 | 0 | 4.0 |
| 128 text | default | 128 | 112092 | 381 | 24.68 | 3646 | 0 | 4.1 |
| 128 global | bare | 128 | 467168 | 1401 | 7.96 | 134 | 0 | 4.0 |
| 128 global | default | 128 | 110240 | 375 | 4.57 | 4432 | 0 | 4.1 |
| 128 no SSE | bare | 128 | 473317 | 1420 | 7.72 | 120 | 0 | 4.0 |
| 128 no SSE | default | 128 | 113136 | 385 | 3.91 | 3384 | 0 | 4.0 |
| 1 × 2,560 tools | bare | 1 | 1469 | 3015 | 0.82 | 110 | 2560 | 3.9 |
| 1 × 2,560 tools | default | 1 | 1020 | 2093 | 0.94 | 848 | 2560 | 5.4 |
| 1,000 text | bare | 999 | 332965 | 666 | 26.03 | 464 | 0 | 4.0 |
| 1,000 text | default | 1000 | 27990 | 476 | 26.92 | 20929 | 0 | 4.0 |
| 1,000 × 2,560 tools | bare | 999 | 499453 | 694 | 24.14 | 441 | 0 | 4.0 |
| 1,000 × 2,560 tools | default | 1000 | 13999 | 777 | 25.64 | 5697 | 0 | 4.0 |

Host one-minute load average at load start ranged from 40.28 to 56.92.
The 1,000-session text cases ran for 15.002 s bare and 15.001 s default.
The two combined cases ran for 10.001 s each. Completed counts reflect
terminal responses received by the driver before cutoff. Both combined
runs reached the cutoff without a completed step or a follow-up model
request carrying the tool batch. The single-session tool run verified all
2,560 results in each mode. The trace recorded 10,260 committed events
bare and 10,264 default in those runs, with peak sampled rates of about
5,531/s and 5,447/s respectively over intervals of at least 150 ms.

## Binding order compared with CHR-97

CHR-97 projects hub saturation first, then projection reads and the writer,
followed by CPU pressure and step latency.

1. **SSE is the first observed delivery bottleneck.** At N=8, both modes
   delivered every marker in all five runs without resyncs. The first
   measured larger point, N=32, delivered 19.07% bare and 46.58% default.
   This is consistent with CHR-97's predicted per-session onset around
   14 streams. At N=128 bare, replacing per-session SSE with one global
   stream increased the achieved emit rate from 289k/s to 467k/s and reduced
   backend CPU from 21.88 to 7.96 cores. The global client still received
   1.55% of markers. That run's 18 resync signals covered large gaps.
   Default with one global stream delivered 100% of the 110k/s it achieved.
2. **Default also binds at the governor.** It reached 28 active model
   response bodies at N=32, 64 and 128, including all subscriber modes at
   N=128. The client observed all 128 turns admitted. The bundle's
   `SubagentGovernor` gives root turns 28 reserved permits and uses a
   separate general pool with a ceiling of 100 for child turns. The driver
   exercised the root pool. The much heavier N=1,000 cases peaked below
   28 in default mode, while bare reached 565 (text-only) and 760 (combined).
3. **The rest of CHR-97's ordering remains unresolved here.** The
   2,560-call step gave 3.403 s bare and 4.904 s default with under one
   average backend CPU core each. The highest sampled commit rates
   approached CHR-97's roughly 6,500 events/s reference. The whole-process
   step includes paced text, HTTP, tool hooks, and the terminal wait, so
   its latency has a different interval from CHR-97's tool-dispatch and
   writer measurements. At N=1,000 with per-session SSE, the backend used
   about 24–27 cores even while the aggregate commit rate stayed below
   800 events/s. Default's 1,000-session text case reached 20,929 MiB RSS.
   This sweep shows CPU pressure with delivery loss and slow terminal
   responses. It does not isolate projection reads, SQLite writer
   capacity, or the cause of the default profile's memory increase.

[CHR-97 performance baseline and projected binding order](report.md)
