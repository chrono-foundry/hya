# HT-19.1 whole-process acceptance

**PASS for the release campaigns and regression gates recorded here.**

The target, overload, default governor, and interactive parity campaigns
each completed five repetitions on `07b17004d`. The rotating soak,
refreshed `perf-gate`, SIGKILL recovery, and durable tool replay use
`5ae8bf400`, which preserves the unnumbered write suffix when the WAL
ceiling splits a group.

## Reference host and artifact

December 3, 2026 UTC, `jazz1`, AMD Ryzen 9 5950X with 16 physical cores and
32 logical CPUs, 125.7 GiB RAM, 8 GiB swap, ext4 on `/dev/nvme0n1p2`, Ubuntu
24.04.5 LTS, Linux `6.8.0-142-generic` x86-64, Rust
`1.100.1 (20ddd0171 2026-11-25)`. Soft and hard `RLIMIT_NOFILE` were both
1,048,576 and the Linux inotify user instance limit was 128. Builds, checks,
and campaigns were serial. The earlier authorized unrelated Bun process
(PID 3593373) still consumed about one logical CPU. Linux load averages
included pre-existing uninterruptible tasks. [Host inventory](raw/ht19-host.json)

The earlier release backend from `07b17004d`
had SHA-256 `fd5ecb9e486a21d81b39cbfd61bd9378491d1c1f1eaad0962357ca80941543c7`.
Its load driver had SHA-256
`7ea79c9d61fff3d05a68f3f8fec886570a136e113d01eb12fcd3d19b0e2e5904`.

The combined build at `5ae8bf400` took 9m 10s. Campaign C, the refreshed
release profiles, and both durability probes used the backend with SHA-256
`9ae0d9d2f30fe628efa553946335ae74dd6e2f0d61ef8f055cea4993c3e8ddb4`.
Campaign C used driver SHA-256
`f7f035b2437f8710ef9114f719338b28e321fa9c027a74ade75d560af046d263`.
The Cargo gate invocation linked the optimized driver reused by the
durability probes, with SHA-256
`b2fddc785a0bbfe7fc3ec6228d9d2252542be2f501d533397ff1adb022b59a2d`.
The host inventory's `prior_campaigns` field is derived provenance metadata
from the original host record for the earlier campaigns.

## Registry v2 and ABI

On `5ae8bf400`, the scratch registry signed all 31 input archives and the
advisory feed with the test suite's isolated Fulcio/Rekor authority. It served
discovery, the default profile, the 21 selected archives, and their detached
proofs on loopback. The unchanged host verifier assigned all 21 installed rows
`official` under the isolated test trust root. The profile contains 17
native ABI v3 packages at 0.2.0 and four portable packages at 0.1.0.
`nm -D --defined-only` found `hya_v3_entry` in every native library.
Binary inspection and the retired ABI source guard found zero retired
native ABI entry names. [Signed install](raw/ht19-registry.json)

## Refreshed gates

Both structural invocations passed all eight counters. The optimized
release gate passed all 14 budgets. SSE provider pacing uses `TCP_NODELAY`.
The model fixture supplies `limit = { context = 2000000 }` in
`models.toml`. The signed single-session tool probe on `07b17004d` verified all
2,560 returned reads, zero resyncs, and a maximum of 57 live part appends
in one rolling second. Its step includes paced generation, tool execution
and the provider follow-up. [Signed fan-out](raw/ht19-fanout.json)

| Structural counter | Observed | Ceiling |
| --- | ---: | ---: |
| SQLite statements | 203 | 410 |
| Committed transactions | 13 | 90 |
| Projection clones | 0 | 2 |
| Engine live text deltas | 33 | 33 |
| SSE live part appends | 33 | 49 |
| Stalled queue events | 32 | 32 |
| Decoder allocations per frame | 2 | 40 |
| Wire body serializations | 1 | 1 |

Release distributions use five independent samples per profile. The p95
and p99 across five run statistics both equal the observed maximum by the
nearest-rank rule. A metric labeled text p99 is the per-run percentile
computed over delivered markers.

| Profile and metric | Median | p95 / p99 across runs | Min–max | Budget |
| --- | ---: | ---: | ---: | ---: |
| text-8 text p95, ms | 18.431 | 18.431 | 18.431–18.431 | 19.455 |
| text-8 text p99, ms | 18.973 | 19.166 | 18.431–19.166 | 27.647 |
| text-8 step p95/p99, ms | 1046.337 | 1053.472 | 1045.565–1053.472 | 1128.872 |
| text-8 peak RSS, MiB | 51.430 | 52.344 | 50.598–52.344 | 61.945 |
| tool-fanout text p95, ms | 18.431 | 18.431 | 18.431–18.431 | 38.911 |
| tool-fanout text p99, ms | 18.724 | 18.772 | 18.431–18.772 | 42.281 |
| tool-fanout step p95/p99, ms | 1795.113 | 1958.099 | 1727.272–1958.099 | 3875.997 |
| tool-fanout peak RSS, MiB | 87.086 | 90.484 | 80.500–90.484 | 134.086 |
| Both profiles, delivered fraction | 1 | 1 | 1–1 | ≥ 1 |
| Both profiles, resyncs | 0 | 0 | 0–0 | 0 |

The bare `text-8` RSS median dropped 24.9% from the prior 68.449 MiB
sample distribution. The structural gate still lists stream conversion
counting as a pending probe beyond its eight scored counters.

## Interactive profile

All five signed single-session turns completed at an offered 86 logical
tokens/s with full marker delivery, zero resyncs, and one title provider
request each. Overall wall-clock throughput was 85.431 logical tokens/s
median. Peak RSS includes startup, and final RSS had a 286.469 MiB median.

| Metric | Median | p95 / p99 across runs | Min–max |
| --- | ---: | ---: | ---: |
| Text p95, ms | 18.413 | 18.431 | 17.407–18.431 |
| Text p99, ms | 18.413 | 18.858 | 18.340–18.858 |
| Step p95/p99, ms | 2013.211 | 2015.135 | 2011.296–2015.135 |
| Peak RSS, MiB | 703.129 | 706.750 | 674.203–706.750 |
| Logical tok/s | 85.431 | 85.514 | 85.349–85.514 |

Peak RSS is 79.3% below the 3,396.340 MiB median on the previous
signed 86 tok/s fixture at `16a46c1cb` and 50.7% below the
1,426 MiB median published for the pre-program default profile. The
published run used eight streams at 5,000 tok/s with local provenance.
HT-0.4 measured isolated operations and supplies no matched single-session
86 tok/s reference. [Current samples](raw/ht19-parity.json),
[whole-process reference](whole-process-baseline.md),
[HT-0.4 reference](read-in-code-baseline.md)

## Target and default governor

Five target waves completed all 1,000 sessions per repetition with
900 simultaneous roots, 50 children, and 50 grandchildren. The `target.toml`
admission overlay set those tier caps and allowed 2,560 tools per root
step. The interactive 28/50/50 governor was exercised in its separate
probe below. Each target wave
verified all 2,560 fixture reads in one tool step. Each ordinary stream
offered 5,000 logical tokens/s in 50-token frames for a 125,000-token
step. The tool stream used a 50,000-token response before the batch.
The median steady throughput was 4,995,924 logical tok/s. The steady
intervals covered 21–22 seconds per run with at least 999 provider
bodies active at both ends of each interval. Whole-wave throughput
includes ramp-up, the tool step, and drain. The global SSE subscriber
received 99.134–99.221% of markers. SSE registered one or two resyncs
per wave, and gRPC registered one. Eight replay readers made 2,368–2,424
successful requests per wave. The `steady_intervals` field is derived
summary metadata computed from the raw one-second samples.
[Target samples and interval summaries](raw/ht19-target.json)

| Target metric | Median | p95 / p99 across runs | Min–max |
| --- | ---: | ---: | ---: |
| Text p95, ms | 19.455 | 19.455 | 19.455–19.455 |
| Text p99, ms | 21.503 | 21.503 | 20.479–21.503 |
| Step p95/p99, ms | 30154.911 | 30660.056 | 29964.384–30660.056 |
| Peak RSS, MiB | 1846.691 | 1878.559 | 1794.039–1878.559 |
| Steady interval median, logical tok/s | 4995924 | 4997200 | 4995638–4997200 |
| Whole-wave logical tok/s | 4141916 | 4167934 | 4072377–4167934 |
| Peak WAL, bytes | 126385152 | 153857312 | 114498952–153857312 |
| Open FD peak | 2262 | 2532 | 2222–2532 |
| Inotify instance peak | 3 | 3 | 3–3 |
| Max live appends per stream in one second | 58 | 58 | 57–58 |

The separate default-governor probe offered 32 root, 55 child, and 55
grandchild sessions at 86 tok/s. All five runs completed all 142 turns,
and each reached exactly 28, 50, and 50 active provider bodies by tier.
Median text p99 was 19.435 ms [19.257–19.455 ms]. [Governor samples](raw/ht19-governor.json)

## Three-times overload

Five waves each offered 3,000 turns against the measured 1,000-stream
envelope. Each admitted 900 roots, 50 children and 50 grandchildren, and
all 1,000 admitted turns finished. Across the five repetitions, 2,722
offers returned HTTP 429 and 7,278 returned gRPC `RESOURCE_EXHAUSTED`.
There were zero post-admission overload failures and no admitted turn
reported native status 12. `overload.toml` applies the same 900/50/50 tier
caps and 2,560-tool root limit as `target.toml`. It sets the step and stream
wait queues to zero for immediate shedding. RSS, WAL and reader activity
were sampled throughout each wave. Separate internal WriteQueue and
sidecar heap sizes were not exposed in these whole-process samples.
[Overload samples](raw/ht19-overload.json)

| Overload metric | Median | p95 / p99 across runs | Min–max |
| --- | ---: | ---: | ---: |
| Text p95, ms | 19.455 | 19.455 | 19.455–19.455 |
| Text p99, ms | 21.503 | 21.503 | 20.479–21.503 |
| Step p95/p99, ms | 31156.770 | 31488.049 | 31096.314–31488.049 |
| Peak RSS, MiB | 1931.887 | 2015.574 | 1873.313–2015.574 |
| Whole-wave logical tok/s | 4008025 | 4015457 | 3965696–4015457 |
| HTTP 429 per wave | 548 | 598 | 504–598 |
| gRPC RESOURCE_EXHAUSTED per wave | 1452 | 1496 | 1402–1496 |
| Peak WAL, bytes | 148999832 | 201167272 | 138226032–201167272 |
| Text markers delivered, % | 99.135 | 100.000 | 99.066–100.000 |
| Max live appends per stream in one second | 58 | 59 | 57–59 |
| SSE resyncs | 1 | 43 | 0–43 |
| gRPC resyncs | 1 | 30 | 0–30 |

## SIGKILL recovery

At the 8.001-second cutoff on `5ae8bf400`, eight provider streams were
active. The probe stopped the backend to capture a committed SQLite prefix
and issued SIGKILL. After restart, all **440 committed rows** matched the
original ordered prefix by count, watermark and SHA-256. The restarted backend
replayed 55 pre-crash events for a selected session through the API.
Zero committed rows were lost. [Recovery evidence](raw/ht19-crash.json)

## Campaign C — rotating half-target soak

**Pass.** The signed daemon ran for **300.001 seconds** with `soak.toml`,
which sets a 512 MiB projection cache and keeps the target overlay's
900/50/50 stream caps and 2,560-tool root limit. The half-target workload
reached 450 root, 25 child, and 25 grandchild
streams, with 499–500 median active streams in every minute and 500 at
cutoff. It completed 5,489 sessions, created 5,489 replacements, and
advanced the committed-event watermark by 111,893. Both subscribers had
zero resyncs. Eight replay readers completed 23,633 requests. The single
tool batch returned all 2,560 reads verbatim. [Authoritative raw sample](raw/ht19-soak.json)

The longest observed commit stall was **21.000 seconds**. The runner
reported zero failures and `invalid: null`. The WAL peaked at 200,644,032
bytes (191.349 MiB). Inotify settled at three and open FDs stayed near
1,217 at full concurrency, with a maximum of 1,219. Delivered text
p95/p99 was 18.431/19.455 ms, with 99.904% marker delivery and a worst
one-second p99 of 43.007 ms. The maximum live append rate was 58 frames
in a rolling second per session. The captured backend stderr contained
only the expected `--yolo on serve` fixture warning.

RSS was 1,298.078, 1,650.922, 2,024.715, 2,067.215, and 2,120.551 MiB at
60, 120, 180, 240, and 300 seconds. It peaked at 2,143.949 MiB. RSS grew
4.7% in the last 120 seconds under sustained load, with a fitted slope of
+52.609 MiB/min versus +358.402 MiB/min in seconds 60–140.

The runner keeps the last 64 KiB of backend stderr through teardown. It
scores the longest sampled span without observed commit progress while
turns are admitted or provider streams are active after five seconds of
warm-up. A rotating sample is invalid if that span exceeds 30 seconds,
the WAL reaches 256 MiB, work fails, no session completes, or the sample
ends before the requested duration. The current backend includes the
WAL-split numbering fix and its regression test.

The `one_minute_windows` field and fitted RSS slopes are derived summary
metadata computed from the raw one-second samples. The latency columns
give each minute's median and maximum one-second percentiles. The JSON
includes min–max, p95 and p99 for the latency and resource distributions.

| Window, s | RSS median [min–max], MiB | FDs median [min–max] | Peak inotify | Peak WAL, bytes | Text p95 median / max, ms | Text p99 median / max, ms | Median active streams | Logical tok/s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 0–60 | 1010.695 [314.465–1295.410] | 1209 [647–1217] | 3 | 113085792 | 18.431 / 24.575 | 19.455 / 29.695 | 500 | 2252542 |
| 60–120 | 1485.373 [1298.078–1648.980] | 1217 [952–1218] | 3 | 200644032 | 18.431 / 24.575 | 19.455 / 32.767 | 500 | 2403292 |
| 120–180 | 1751.025 [1650.922–2017.898] | 1217 [1013–1218] | 3 | 193100312 | 18.431 / 26.623 | 19.455 / 43.007 | 500 | 2404721 |
| 180–240 | 2044.859 [2024.715–2074.262] | 1216.5 [1085–1219] | 3 | 193994352 | 18.431 / 20.479 | 19.455 / 31.743 | 499 | 2441737 |
| 240–300 | 2102.953 [2064.258–2127.102] | 1217 [1125–1219] | 3 | 195407512 | 18.431 / 25.599 | 19.455 / 36.863 | 500 | 2452121 |

## Durable tool replay

The `repeat --verify-tool-replay 2560` probe read committed events over
the public API on a signed two-session run on `5ae8bf400`. It verified
the same 2,560 call IDs in ordered durable part starts, running states and
successful results containing the fixture text. Its first durable running
event to last durable OK interval was 1,288 ms, including the real fixture
reads and commit time. The full probe took 25.020 s.
[Tool-boundary replay](raw/ht19-tool-replay.json)

## HT-0.3 scorecard

| SLO | Result |
| --- | --- |
| Memory | **300-second half-target bounded. Strict target SLO deferred.** With the 512 MiB cache overlay, RSS growth slowed from 358.4 to 52.6 MiB/min. RSS rose 4.7% in the final 120 seconds and peaked at 2,143.9 MiB. The run had zero failures and no commit stall over 30 s. Strict HT-0.3 sign-off requires a separate 30-minute target-rate soak and a formal target RSS ceiling. |
| Durability | On `5ae8bf400`, all 440 committed crash-probe rows survived and the signed replay probe matched all 2,560 durable starts, running states and results. The rotating soak committed 111,893 events and its longest observed commit stall was 21.000 s. The full target and overload waves lack a measured healthy/degraded acknowledgment-order audit. |
| Client-visible text latency | **Pass.** Target and overload passed the 100 ms p99 bound on delivered markers. The rotating soak measured 19.455 ms p99 with zero resyncs and a maximum one-second p99 of 43.007 ms. |
| Live delta update rate | **Pass.** Target, overload, and the rotating soak peaked at 58, 59, and 58 live appends per session per rolling second, respectively. |
| Interactive actions | The load waves verified admitted root and descendant turn completion. The separate 3× server test passed with p99 of 0.174 ms for cancel, 0.228 ms for permission reply and 3.038 ms for mode switch. Whole-process control timing under the full signed workload remains unmeasured. |
| Harness overhead | A matched harness-only reference for model-step overhead remains unmeasured. |
| Tool fan-out | All five target and overload waves and the rotating soak delivered 2,560 verified reads per batch. The durable replay interval took 1,288 ms for fixture reads. The ≤1 s isolated no-op dispatch benchmark remains unmeasured. |
| Approval prompts | The throughput fixture uses automatic permission approval. Per-group prompt counts and authorization under interactive approval remain unmeasured in the target and overload waves. |
| Three-times overload | **Pass for admission and drain.** Both transports shed the 2,000 excess offers per wave before returning handles, and every admitted root and descendant finished. Per-sidecar queue allocation peaks were unmeasured. |
| WAL ceiling and FD stability | **Pass.** The rotating soak reached 200,644,032 WAL bytes against a ceiling of 268,435,456. Inotify settled at three instances, and full-concurrency FD counts stayed near 1,217. |

The reduced release gate compares historical budgets and passed all its
scored metrics. Strict evidence enforcement also requires a 1,800-second
target window and additional probes, and the 21–22-second steady windows
requested for this rerun do not meet that duration criterion.

`cargo test -p xtask` passed 66 tests with one ignored. `check-abi-v3`,
`check-native`, `boundary-check`, the retired ABI source guard, and
`git diff --check` passed on `5ae8bf400`. The ABI compatibility check found
28 live interfaces and 119 methods. The focused server control test
passed on `07b17004d`. [Gate and repository check output](raw/ht19-gates.json)

## Reproduction

Build the release backend and driver together, then reuse both executables.
Run one benchmark at a time. The `install` subcommand reads the two input
repositories and serves a signed scratch catalog. The `repeat` subcommand
takes that installed home and forwards options after `--` to
`load-driver`. It defaults to five repetitions, keeps raw reports and
stops on an invalid sample. The [performance harness guide](../perf-harness.md)
lists the driver interface and recorded fields. The `soak` subcommand uses
the 512 MiB overlay and session rotation.

```sh
export CARGO_TARGET_DIR="$PWD/target"
cargo build --release -p hya-backend -p xtask

python3 scripts/ht19-acceptance.py install \
  --registry "$HOME/Projects/hya-registry" \
  --artifacts "$HOME/Projects/hya-bundles/target/ht173-dist" \
  --home .dev/ht19/isolated-home --out .dev/ht19/registry.json

python3 scripts/ht19-acceptance.py soak --home .dev/ht19/isolated-home \
  --out .dev/ht19/soak.json
cargo run -p xtask -- perf-gate --structural
target/release/xtask perf-gate --structural
cargo run -p xtask -- perf-gate --release --hya-bin target/release/hya

repeat() {
  python3 scripts/ht19-acceptance.py repeat --home .dev/ht19/isolated-home "$@"
}

repeat --out .dev/ht19/target.json -- --preset target --depth-streams 900 50 50 \
  --config-overlay scripts/ht19-overlays/target.toml --tool-streams 1 \
  --tokens-per-frame 50 --tokens-per-step 125000 --tool-tokens-per-step 50000 \
  --subscribers global --grpc-subscriber --replay-readers 8 --timeout-secs 150

repeat --out .dev/ht19/overload.json -- --preset target --depth-streams 2700 150 150 \
  --config-overlay scripts/ht19-overlays/overload.toml --tool-streams 1 \
  --tokens-per-frame 50 --tokens-per-step 125000 --tool-tokens-per-step 50000 \
  --subscribers global --grpc-subscriber --replay-readers 8 --offer-overload --timeout-secs 200

repeat --out .dev/ht19/parity.json -- --preset target --concurrent-streams 1 \
  --tokens-per-sec 86 --tokens-per-step 172 --tool-calls-per-step 0 \
  --subscribers per-session --timeout-secs 90

repeat --out .dev/ht19/governor.json -- --preset target --depth-streams 32 55 55 \
  --tokens-per-sec 86 --tokens-per-step 860 --tool-calls-per-step 0 \
  --subscribers global --grpc-subscriber --replay-readers 8 --timeout-secs 150

repeat --reps 1 --out .dev/ht19/crash.json -- --preset ci --concurrent-streams 8 \
  --tokens-per-sec 86 --tokens-per-step 172 --tool-calls-per-step 0 \
  --steps 30 --duration 8 --timeout-secs 150 --crash-recovery
```

The `soak` subcommand accepts `--duration 1800` or `--duration 7200` for
longer operator runs and adjusts the hard timeout. These durations require
separate evidence.

For the supplemental signed durable replay probe, use the same installed home.

```sh
repeat --reps 1 --verify-tool-replay 2560 --out .dev/ht19/tool-replay.json \
  -- --preset target --concurrent-streams 2 \
  --config-overlay scripts/ht19-overlays/target.toml --tool-streams 1 \
  --tokens-per-frame 50 --tokens-per-step 125000 --tool-tokens-per-step 5000 \
  --subscribers global --grpc-subscriber --replay-readers 2 --timeout-secs 90
```
