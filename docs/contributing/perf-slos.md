# Performance SLOs and regression gates

Performance gates catch regressions during the high-throughput milestones.
PR CI checks deterministic operation counts in a small offline fixture
(the `hya_backend::app` test `structural_counters_stay_within_the_baseline`).
Release checks (`xtask perf-gate --release`) use optimized builds and
repeated whole-process measurements.
The HT-0 budgets describe the measured starting point. The experience SLOs
describe acceptance at target load.

## Experience SLOs

| SLO | Target and measurement |
| --- | --- |
| Memory | Configure explicit queue and cache budgets, document the corresponding backend RSS ceiling on the reference host, and keep RSS within it. Verify no sustained growth after warm-up over 30 minutes at target. |
| Durability | Under healthy writes, acknowledge after commit. During a diagnosed write stall, a degraded queue may acknowledge ahead of commit with explicit durability status. After recovery, drain and verify ordered replay against the acknowledged events, including durable tool boundaries. Track P's `p43_store_robustness` exercises this with an exclusive SQLite lock and verifies complete disk replay after release. |
| Client-visible text latency | p99 ≤ 100 ms from a token arriving to its frame reaching the client. The driver timestamps provider emission, so its observed interval also includes upstream loopback transport. Check delivery fraction alongside latency. |
| Live delta update rate | At most 60 `partAppended` frames in a one-second window per stream for `seq == 0` live deltas. Verify durable `partStarted` and `toolStateChanged` losslessly with replay and boundary assertions. |
| Interactive actions | p99 ≤ 200 ms for each of cancel, permission reply, and mode switch, at target and during 3× overload. Measure request submission through confirmation of the action. |
| Harness overhead | Measure harness-attributable time in a model step with a matched reference run. Overhead is at most 10% of step time. |
| Tool fan-out | 2,560 no-op calls in one step complete in ≤ 1 s from dispatch of the batch through the last result. Measure this interval separately from whole-step latency. |
| Approval prompts | At most one prompt per `(tool, pattern)` group per step. Count requests before answering and verify all calls requiring approval are authorized. |
| 3× overload | Offer three times the measured sustainable capacity for the same workload. Verify backpressure, zero unexpected crashes or data loss, and the SLOs for admitted work. Record both offered and admitted work. |

## Usage

From the repository root, run the active isolated performance probes documented in [Performance Bottleneck Harness](perf-harness.md) (the earlier `counters` structural test and `xtask perf-gate` harness from the HT-0/HT-19 campaigns were retired after the milestone baselines were recorded):

```sh
# Round consumer CPU probe (HT-9.3)
CARGO_TARGET_DIR="$PWD/target" cargo test --release -p hya-backend --lib \
  round_emit_cpu_at_5000_tokens_per_second -- --ignored --nocapture --test-threads=1

# Event hub fan-out probe (E6)
CARGO_TARGET_DIR="$PWD/target" cargo test --release -p hya-backend --lib \
  hub_cost_per_event -- --ignored --nocapture

# SSE frame decoder and loopback transport probes (E5a / E5b)
CARGO_TARGET_DIR="$PWD/target" cargo test --release -p hya-backend --test it \
  perf_decoder_per_frame -- --ignored --nocapture --test-threads=1
CARGO_TARGET_DIR="$PWD/target" cargo test --release -p hya-backend --test it \
  perf_sse_loopback -- --ignored --nocapture --test-threads=1
```

The same executable can use a prebuilt release backend with
`--hya-bin PATH`. Record its revision, toolchain, artifact digest, host,
and competing load alongside comparisons. Run sequentially on a quiet
reference host. Measure the workload and check the spread before adopting
a threshold. If the threshold falls within the observed spread, bring the
range back for a decision before adopting the threshold. Keep the prior
run's data when revising a rule.

### Profiles

| Profile | Workload and driver |
| --- | --- |
| Structural | One in-process bare turn with a scripted provider, 32 text deltas followed by 16 reads, then a final text delta. A real session SSE subscriber reads through a durable fence, and an exclusive SQLite lock holds a second fixture at peak backlog. A warmed OpenAI Chat content frame fixture counts decoder allocations. A loopback provider fixture verifies one body serialization across an OAuth refresh and an engine round retry. |
| `text-8` | Eight bare streams, 5,000 logical tokens/s each, 5,000 marked text frames per step, per-session SSE, zero tools. |
| `tool-fanout` | One bare stream with the same token rate, one step with 2,560 reads, then a short model response. This profile measures the full step with actual reads. |
| `global-128` | 128 bare text streams and one global SSE subscriber. Select explicitly and record on the reference host. This case exposes marker loss even when resync counts are low. |
| Target acceptance | 1,000 streams × 5,000 tok/s × up to 2,560 calls per step, official default bundles, subscribers, at least 30 minutes. |
| Overload, soak, parity | 3× measured capacity; several hours at half target; one session at about 86 tok/s. These acceptance profiles require dedicated measurements. |

The HT-0 release gate defaults to `text-8` and `tool-fanout`. Its observed
latencies give an early diagnostic for delivered text. SLO acceptance also
requires the target and overload profiles and the contract-specific probes
in the SLO table. See the [whole-process baseline](perf-baselines/whole-process-baseline.md)
for the bare/default ramp, the [HT-19.1 acceptance report](perf-baselines/ht19-acceptance.md)
for the ABI v3 campaigns, and the [bottleneck harness](perf-harness.md)
for isolated subsystem measurements.

The tracked HT-0 release reference was recorded on December 2, 2026
using the Linux release backend from `860bfb36`
(SHA-256 `88c2033f66ff07fb88f27521d452ccf47b31279358b3e4786988e3d574632f27`).
The shared host exposed 32 logical CPUs with a soft descriptor limit of
1,048,576. The two profiles ran serially. The reference captures this
host's observed spread and should be calibrated before using another host
for milestone acceptance.

### Round consumer CPU (HT-9.3)

Run the Linux release probe serially from the repository root:

```sh
CARGO_TARGET_DIR="$PWD/target" cargo test --release -p hya-backend --lib \
  round_emit_cpu_at_5000_tokens_per_second -- --ignored --nocapture --test-threads=1
```

The fixture feeds one round 500 canonical reads with 10 logical tokens each
at 2 ms intervals. Eight subscribers drain the client event bus and a
registered in-process global plugin observes live and durable frames. Each sample
checks complete text delivery, plugin delivery, and zero observer drops.
A sample is invalid if it exceeds 1.10 s. `cpu_ns_per_token` divides
Linux process CPU time by 5,000, including the pacing fixture, round
collector, `TurnEmit`, SQLite commit, bus readers, and plugin dispatch.
`cpu_share_percent` divides that CPU time by the step's elapsed time. This
probe measures the consumer path from canonical reads through publication
and replay persistence. The whole-step SLO covers provider transport,
request construction, and other engine work as well.

On the shared Linux host, each version ran five samples
sequentially. The before run used `7ffc3b2d` with the same fixture
and already included live pacing. The
[HT-0.4 baseline](perf-baselines/read-in-code-baseline.md#verdicts)
measured unpaced publication and text accumulation separately.

| Revision | CPU ns/token, median [min–max] | CPU share of step, median [min–max] | Live delta frames per sample |
| --- | --- | --- | --- |
| Before HT-9.3 | 1,399.2 [1,235.2–1,548.4] | 0.699% [0.617–0.773%] | 57 |
| After HT-9.3 | 1,219.6 [1,069.6–1,481.1] | 0.609% [0.534–0.739%] | 57 |

The updated consumer's median CPU per token was 12.8% lower. The
observed ranges overlap. Its highest CPU share was 0.739% of step time,
within the 10% harness budget for this consumer path. The engine unit
tests assert the steady-state hook lock and chain-construction counts
and verify one wall-clock read per live frame.

### Invalid runs

Require a soft `RLIMIT_NOFILE` of at least 4,096. A fixed-work run is invalid
on a crash, request or subscription failure, timeout, incomplete profile
work, missing metric data, or empty latency samples. Release runs use a
fresh sandbox and backend process each time. Abruptly changing host load,
a different workload or build, or insufficient load for the claimed profile
invalidates the comparison. Preserve and diagnose invalid samples before
starting a new series.

Delivery loss with remaining valid samples is an observed outcome. Compare
the minimum delivered marker fraction and the maximum resync count across
all repetitions. Resyncs can cover many missed markers. Latencies measure
only the markers that arrive. The load driver's synthetic loopback provider
sets `TCP_NODELAY` to eliminate artificial Nagle stalls.

For the 300-second HT-19.1 half-target soak, the acceptance runner uses
`--rotate-sessions` with the 512 MiB projection-cache overlay
`scripts/ht19-overlays/soak.toml`. It preserves a bounded backend stderr
tail and rejects a run that ends early, completes zero sessions, reports
failed work, reaches a 256 MiB WAL, or spends over 30 seconds without
observed commit progress while work is active after warm-up.

## Interface

`perf-gate` requires `--release` and accepts `--milestone KEY`,
defaulting to `ht-0`, `--reps N`
(integer, minimum and default 5), `--profile NAME`, `--hya-bin PATH`,
`--record`, and `--enforce-slos` (aliases `--check-slo` and
`--strict-slo`). Pass `--slo-evidence PATH` together with enforcement. `--record` and SLO enforcement are mutually exclusive.
The command exits 1 on invalid evidence or a failed budget.

The structural test compares integer operation counts with the
`structural.ht-0` ceilings and prints the table.
Current checks cover SQLite statements, committed event transactions,
projection clones, emitted live text deltas at the engine bus, and peak
allocations for an individual decoder frame. The SSE probe counts live
`partAppended` frames in the fixture stream and checks durable part and
tool boundaries against replay. The SQLite stall probe measures queued
event rows at the end of 32 serialized appends under an exclusive lock,
then checks recovery. The existing
`one_conversion_per_event_independent_of_subscriber_count` server unit
test in Rust CI asserts one conversion and a shared encoded frame across
subscribers. An exact count of wire encodes remains pending.

The release table reports each run distribution's median and minimum–maximum
range. For latency and RSS, the HT-0 ceiling is the recorded maximum plus
twice the recorded max-minus-min spread. Compare the new median against
that ceiling. Delivery and resyncs compare worst observations directly
against the recorded worst observations. `--enforce-slos` fails closed
while any required target evidence is missing. HT-0's reduced release
profiles leave target evidence pending. Supply the target and overload
measurements collected by the owning benchmarks as versioned JSON.
The command evaluates all nine SLOs on each supplied sample.

`crates/xtask/perf-gate-baseline.json` has integer `schema_version: 1`,
`structural` keyed by milestone, and `release` keyed by milestone then
profile. Every structural row has unsigned integer `statements`,
`transactions`, `projection_clones`, `live_text_deltas`,
`decoder_allocations_per_frame`, `live_part_appended_frames`,
`stalled_queue_events`, and `wire_body_serializations`. Each release row has integer `reps`
and a `metrics` object. Each metric has numeric `min`, `median`,
and `max`. The required metrics are `delta_p95_ms`, `delta_p99_ms`,
`step_p95_ms`, `step_p99_ms`, `peak_rss_mib`, `resyncs`, and
`delivered_fraction` (0 through 1). A milestone compares against its
exact key. Record a new release milestone to preserve earlier data and
review the diff before adopting its budgets.

### SLO evidence schema

The top-level JSON object contains `schema_version: 1`,
`rss_budget_mib` (positive reference-host RSS ceiling), and the
`target` and `overload` arrays. Each array contains at least three
independent measured samples. Each sample contains:

| Fields | Type and meaning |
| --- | --- |
| `seconds`, `streams`, `tokens_per_sec_per_stream`, `tool_calls_per_step` | Unsigned integers for the measured workload. The target row requires 1,000 streams and at least 1,800 seconds. Both use 5,000 or more logical tokens/s and a 2,560-call step. |
| `using_official_default_bundles` | Boolean identifying the default bundle stack. |
| `peak_rss_mib`, `rss_stable_after_warmup` | Positive measured peak and a boolean result from the RSS time series. |
| `healthy_acks_committed`, `degraded_status_reported`, `durable_replay_complete` | Booleans from healthy commit ordering and degraded writer status and recovery checks. |
| `durable_part_and_tool_boundaries_complete` | Boolean from live wire and replay boundary comparisons. |
| `text_p99_ms`, `cancel_p99_ms`, `permission_reply_p99_ms`, `mode_switch_p99_ms` | Non-negative latency measurements in milliseconds. |
| `live_frames_per_stream_max` | Maximum count in any one-second window over live streams. |
| `harness_overhead_fraction`, `noop_batch_dispatch_to_last_ms` | Non-negative overhead fraction and isolated dispatch latency in milliseconds. |
| `prompts_per_group_step_max`, `approval_groups_observed`, `approval_calls_authorized` | Unsigned maximum prompt count across measured approval groups and steps (`<= 1`), positive count of observed approval groups (`> 0`), and boolean confirming every call requiring approval was authorized. |
| `offered_to_sustainable_capacity`, `backpressure_observed` | Non-negative load ratio and a boolean from overload admission observations. Overload requires a ratio of at least 3 with backpressure. |
| `unexpected_crashes`, `lost_admitted_work` | Unsigned counts. Both must be zero. |

Keep the raw observations and the derivation of each field with the
acceptance record. The gate validates the supplied summary against the
SLOs. The current reduced driver does not produce this evidence file.
