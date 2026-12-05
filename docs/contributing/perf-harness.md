# Performance Bottleneck Harness

See [Performance SLOs and Regression Gates](perf-slos.md) for the PR gate, release profiles, and milestone baselines.

## Introduction

The harness measures tool dispatch, SQLite writes, projection cache misses,
request preparation, SSE decoding, event fan-out, and Git workspace capture.
Each component experiment is an ignored Rust test that reports measurements on stdout.
The harness uses scripted model responses, locally generated fixtures, and a
loopback SSE server. The SQLite tests use Linux's `/proc/self/status` for RSS
and the Git capture test requires `git` on PATH.

The [baseline verification report](perf-baselines/report.md) records the original
release-build campaign. Its [raw text summaries](perf-baselines/raw/) contain
the sample counts and measurements. The report preserves the original paths
and commands. The commands below exercise the same paths with synthetic inputs. Use the fixture overrides when comparing runs
that need identical inputs.

## Usage

Run the commands from the repository root. Each command builds its test
binary if needed. Capture stdout separately for each run.

| Experiment | Command |
| --- | --- |
| E4 paired request setup | `HYA_BENCH_WORKSPACE_PACKAGE=/path/to/hya-workspace-files.hyabundle cargo test --release -p hya-backend --lib e4_request_setup -- --ignored --nocapture` |
| E5a SSE frame decoder | `cargo test --release -p hya-backend --test it perf_decoder_per_frame -- --ignored --nocapture --test-threads=1` |
| E5b SSE loopback transport | `cargo test --release -p hya-backend --test it perf_sse_loopback -- --ignored --nocapture --test-threads=1` |
| E6 event hub | `cargo test --release -p hya-backend --lib hub_cost_per_event -- --ignored --nocapture` |
| Read-in-code writer occupancy | `cargo test --locked --release -p hya-backend --lib read_in_code_writer_fanout -- --ignored --nocapture --test-threads=1` |

The earlier standalone probes from the [baseline verification report](perf-baselines/report.md) — E1/E7 (`perf_fanout`), E2a/E2b (`perf_writer_closed`, `perf_writer_overload`), E3 (`perf_projection_cache`), and the standalone E4 binary (`--test perf_request`) — were retired when the workspace was consolidated. Their recorded measurements remain in the baseline report for historical reference.

The warm E4 check appends 10 KB to an active assistant after stocking the
render, token, digest, and OpenAI Chat wire caches with 0.64, 1.31 or 2.41 MB of projected text.
It times rendering, borrowed candidate setup, provider encode plus JSON
serialization, token estimation, and canonical hashing. `pass=sum` is total
elapsed time per sample, including wire preparation. `context_bytes` describes
the seeded text and `wire_bytes` describes the encoded request after the delta.
Every iteration checks wire bytes against the route’s JSON value encoder.
The fixture keeps the large history in earlier messages so the hash can reuse
that prefix. A change inside a large active assistant requires hashing that
whole message because its canonical metadata precedes the parts.

The paired E4 setup check uses 0.64, 1.31, and 2.41 MB of projected text with
a fixed 10 KB assistant delta. It compares full rendering plus an owned
candidate with incremental rendering plus a borrowed candidate. It runs with
hooks disabled and with the default profile’s actual `hya/workspace-files`
native chat-params hook. Supply the ABI v3 workspace-files package.

```sh
CARGO_TARGET_DIR="$PWD/target" HYA_BENCH_WORKSPACE_PACKAGE=/path/to/hya-workspace-files.hyabundle \
  cargo test --release -p hya-backend --lib e4_request_setup -- --ignored --nocapture
```

Each E4 row reports the median and range over 21 samples after warm-up.
Allocated bytes are requested bytes on the benchmark thread, including
reallocation sizes. The timed region starts with the projection and
invalidations in memory, includes scoped hook dispatch and candidate setup, and ends
before context token estimation, digesting, and wire encoding.

E5b opens one loopback HTTP stream per sample and sends chunks of 32
content frames. For both ordinary content and the literal `"error"` token, it runs five
samples unpaced and five with a 1 ms delay
between content writes. The allocator counts reallocation calls and their
new sizes as well as initial allocations. The per-batch denominator counts
nonempty batches emitted by the stream, including the finish batch. HTTP may
split a write into multiple body reads.

For example, run E5a or E6 and capture stdout for comparison across revisions:

```sh
PERF_FRAMES=200000 cargo test --release -p hya-backend --test it perf_decoder_per_frame -- --ignored --nocapture --test-threads=1 > e5a.txt
PERF_SUBS=1,10,100,1000 PERF_EVENTS=50000 cargo test --release -p hya-backend --lib hub_cost_per_event -- --ignored --nocapture > e6.txt
```

## Interfaces

Environment variables configure the active probes (`PERF_FRAMES` for E5, `PERF_SUBS` and `PERF_EVENTS` for E6, and `HYA_BENCH_WORKSPACE_PACKAGE` for E4 paired request setup). The historical `bench::phase` counters and E1–E3/E7 environment overrides from the original baseline campaign are preserved in [perf-baselines/report.md](perf-baselines/report.md).

| Environment variable | Experiment and contract |
| --- | --- |
| `HYA_BENCH_WORKSPACE_PACKAGE` | E4 paired request setup (`e4_request_setup`). Path to the ABI v3 `hya/workspace-files` package. |
| `PERF_FRAMES` | E5 (`perf_decoder_per_frame`, `perf_sse_loopback`). Positive frame count, default 200,000. |
| `PERF_SUBS`, `PERF_EVENTS` | E6 (`hub_cost_per_event`). Comma-separated positive subscriber counts (default `1,10,100,1000`) and a positive event count per run (default 100,000). Five repetitions per subscriber count. |

## Read-in-code baselines

The [HT-0.4 baseline](perf-baselines/read-in-code-baseline.md) records serial
release measurements for the writer, projection cache, client folds, event
publication, hook transports, and fixed round and tool costs. It includes
reproduction commands and five measured samples per scenario.

### Mixed writer occupancy

Run the five-sample release fixture serially from a checkout.

```sh
CARGO_TARGET_DIR="$PWD/target" cargo test --locked --release -p hya-backend \
  --lib read_in_code_writer_fanout -- --ignored --nocapture --test-threads=1
```

The fixture includes 1,000 concurrent root producers. In each mixed sample,
each producer submits 64 ordinary tool results, eight fenced results with
4 KiB blobs, two parent/child append batches with a claim acquisition and
release, one snapshot, two scoped state CAS writes, and two standalone claim
operations. The results-only control submits the 64 ordinary results.
Reported auxiliary time covers fence checks and savepoints, append batch
guards and claims, blobs, snapshots, CAS writes, and standalone claim
mutations. The numerator excludes event insertion, and the denominator is
elapsed writer time from successful SQLite reservation through group commit.
The fixture checks that its per-class times sum to total auxiliary time and
that no raw writer barriers occur.

## Whole-process load driver

`xtask load-driver` launches a real Linux `hya` backend against a loopback
OpenAI-compatible model. It measures provider pacing, backend resource use,
SQLite commits, tool dispatch and client SSE delivery in one run. It creates
a fresh home, database and fixture workdir, then stops and reaps the backend
process group on completion, failure, timeout, SIGINT or SIGTERM. The
[whole-process baseline](perf-baselines/whole-process-baseline.md) records the
release-build sweep and its comparison with CHR-97.

### Usage

Build and run from the repository root. The soft file descriptor limit must
be at least 4,096.

```sh
ulimit -n 4096
cargo build --release -p hya-backend
cargo run --release -p xtask -- load-driver --preset ci --mode bare

cargo run --release -p xtask -- load-driver \
  --preset target --mode default --bundles-dir ~/Projects/hya-bundles \
  --subscribers per-session --duration-secs 15 --timeout-secs 90 \
  --out /tmp/hya-target.json
```

CI offers 8 root sessions, 500 logical tokens/s per stream, 250 logical
tokens and 16 tool calls per step. Target offers 1,000 root sessions,
5,000 logical tokens/s per stream, 5,000 logical tokens and 2,560 tool calls
per step. Both presets use one token per frame and one step per session.

| Flag | Contract |
| --- | --- |
| `--preset ci\|target` | Default `ci`. Sets the workload and hard timeout defaults. |
| `--mode bare\|default` | Default `bare`, which runs `hya --bare`. Default mode runs `hya --profile default` with a locally installed bundle registry. |
| `--hya-bin PATH` | Backend executable, default `target/release/hya`. |
| `--bundles-dir PATH` | Offline default bundle source checkout with prebuilt ABI-compatible `target/release/lib*.so` libraries. Defaults to `~/Projects/hya-bundles`. The driver packages and installs the sources under `bundles/builtin` into a fresh registry with local provenance. |
| `--data-dir PATH` | Alternative to `--bundles-dir`. Snapshot the installed registry at `PATH/bundles/registry.sqlite3` into the temporary home. Supply a clean data directory containing the enabled default bundle set. |
| `--sigstore-trusted-root PATH` | Pass this trust root to the backend while it verifies an offline fixture registry supplied with `--data-dir`. |
| `--config-overlay PATH` | Append a TOML fragment to the generated Config v3 file, for example an `[admission]` table. |
| `--depth-streams ROOT CHILD GRANDCHILD` | Create this many sessions at each depth instead of specifying `--concurrent-streams`. Each populated child tier uses a session from the preceding tier as its parent. |
| `--tool-streams N` | Apply the configured tool batch to the first N streams. Defaults to all streams. |
| `--tool-tokens-per-step N` | Set the paced text length on streams that issue tool batches. Defaults to `--tokens-per-step`. |
| `--grpc-subscriber` | Keep a gRPC `Events.StreamGlobalEvents` subscriber open alongside the configured SSE subscribers. |
| `--replay-readers N` | Run N concurrent readers against the backend's SQLite-backed event replay endpoint. |
| `--offer-overload` | Alternate turn submissions between HTTP and gRPC. Count HTTP 429, gRPC `RESOURCE_EXHAUSTED`, and overload failures returned after admission separately. |
| `--crash-recovery` | At the configured duration cutoff, freeze the backend, read the committed SQLite event prefix, SIGKILL and restart the backend, then compare the committed prefix and replay a session over the API. |
| `--subscribers none\|global\|per-session` | Default `per-session`. Open zero subscriptions, one `GET /v2/events/stream`, or one `GET /v2/sessions/{session}/events/stream` per root. |
| `--concurrent-streams N`, `--tokens-per-sec N`, `--tokens-per-frame N`, `--tokens-per-step N`, `--steps N` | Positive integers overriding preset values. |
| `--tool-calls-per-step N`, `--padding-bytes N` | Nonnegative integers. Zero tool calls exercises text only. Padding adds this many spaces to each marked content delta. |
| `--duration-secs N` | Optional positive load window starting after session and SSE setup. A deliberate duration cutoff writes telemetry and succeeds even with steps in progress. |
| `--rotate-sessions` | Requires `--duration`. Start the next turn in a fresh session after each successful turn. The original root and child used as parents stay in place, so replacements keep their configured depths. Completed sessions stay available for event replay and normal projection-cache eviction. By default workers continue until the duration cutoff. An explicit `--steps` limits turns per worker slot. |
| `--timeout-secs N` | Positive hard wall-clock budget including setup. Defaults to 15 for CI and 120 for target, plus the requested duration when supplied. The driver reserves two seconds for final sampling, reporting and teardown. Allow extra time for crash recovery startup. A deadline hit exits unsuccessfully. |
| `--out PATH` | Additionally write the JSON object to a file. Stdout always contains the Markdown summary and JSON when measurement starts successfully. |

Run the signed HT-19.1 rotating profile with
`python3 scripts/ht19-acceptance.py soak --home PATH --out PATH` after the
offline registry install. It uses `scripts/ht19-overlays/soak.toml`, a
512 MiB projection cache, 450 root, 25 child and 25 grandchild slots, one
2,560-call tool stream, global SSE and gRPC subscribers, and eight replay
readers. `--duration` defaults to 300 seconds. Use 1,800 or 7,200 seconds
for operator runs. The runner writes the evidence and exits unsuccessfully
if a rotating run ends early, reports a failure, completes zero sessions,
exceeds 30 seconds without observed commit progress while work is active,
or reaches the 256 MiB WAL ceiling.

### Interfaces

The synthetic listener binds `127.0.0.1:0`. It accepts
`POST /v1/chat/completions` with an OpenAI-compatible JSON `messages` array.
A root request identifies its stream with a user message
`load-driver synthetic step <zero-based index>`. The provider paces
`choices[0].delta.content` frames against absolute deadlines and adds
`~ht:<index>:<monotonic microseconds>~` to each frame. Logical token counts
are configured pacing units. Marker text and padding change the byte size
and the model tokenizer's token count. Timer wakeups and socket buffering
can coalesce closely spaced emissions.
The synthetic listener sets `TCP_NODELAY` to avoid delayed acknowledgments
adding to the provider-to-client latency measured by the driver.
The model fixture uses a 2,000,000-token context limit so the result-verification
round can replay the full 2,560-call batch under the default compaction bundle.

After the text, a tool step emits indexed OpenAI `delta.tool_calls` for
`read({"path":"fixture.txt"})` and finishes with `tool_calls`. A follow-up
carrying the expected number of tool results receives a short completion
with finish reason `stop`. Text-only steps finish directly with `stop`.
Every response ends with `data: [DONE]`. System or developer messages
containing `You are a title generator.` receive an immediate fixed title
on a separate counter. The driver creates root sessions with
`POST /v2/sessions`, submits one prompt per step via `POST
/v2/sessions/{session}/turns`, and detects terminal state via the
`POST /v2/sessions/{session}/turns/{turn}/wait` endpoint.

The report is a JSON object with `schema_version: 1`. Numeric memory
values use MiB and latencies use milliseconds.

| Field | Meaning |
| --- | --- |
| `options`, `load` | Parsed CLI options and effective workload values. |
| `outcome` | Status `completed\|duration\|timeout\|failed`, measured seconds, starting host load average, completed sessions, failure count and first error (string or null). In rotation mode each successful turn counts as one completed session. |
| `backend_pid`, `peak_rss_mib`, `final_rss_mib` | PID, kernel high-water RSS and last observed RSS before teardown. |
| `backend_stderr` | Last 64 KiB of backend stderr, decoded as UTF-8 with replacement for invalid bytes. Captured through teardown, including on successful runs. |
| `committed_events`, `committed_events_per_sec` | Last observed event-log SQLite autoincrement watermark delta since setup and its rate over the measured interval. Includes title and tool activity. |
| `max_commit_stall_secs`, `max_wal_bytes` | Longest sampled interval without watermark progress while an admitted turn or provider stream is active, after five seconds of warm-up, and the peak sampled WAL size. A missing watermark does not establish commit progress. |
| `peak_admitted_turns`, `peak_active_provider_streams`, `peak_active_provider_streams_by_depth` | Highest simultaneous admitted turns observed by the client and active provider response bodies, including independent peaks per depth. Background title requests affect neither count. |
| `root_provider_requests`, `title_provider_requests`, `observed_tool_results`, `verified_fixture_reads`, `emitted_delta_frames`, `emitted_logical_tokens` | Cumulative counters. Tool results are counted when they arrive in a follow-up model request. The fixture read counter requires the expected file content in the result. |
| `delta_latency_ms`, `step_latency_ms` | Each is `{samples, p50, p95, p99, max}`. Delta latency runs from provider emission to live SSE receipt of the marker, and step latency runs from prompt submission through terminal turn response. Percentiles are histogram upper bounds capped at the exact maximum. Empty distributions have null latency fields. |
| `live_part_appended_frames`, `live_part_appended_frames_per_sec`, `streams[]` | Aggregate and per-stream counts and rates for live `partAppended` frames for root sessions, including tool-argument fragments, plus per-stream index and completed step count. Counts and rates are null for `none`. Rates divide by the measured load window. |
| `streams[].live_part_appended_frames_max_1s` | Highest live part append count in a rolling one-second window, timestamped at SSE receipt. |
| `grpc_event_frames`, `grpc_resyncs`, `replay_reads` | Counts for the additional gRPC subscriber and successful API replay requests. |
| `rotated_sessions` | Fresh sessions created after successful turns. Excludes the original fixture sessions. In rotation mode, replay readers follow current slot sessions, and the one-second live append maximum is calculated separately for each session before reporting the maximum per slot. |
| `offered_turns`, `accepted_turns`, `http_429`, `grpc_resource_exhausted`, `terminal_overload` | Attempted submissions, returned turn handles, and outcomes specific to overload. Terminal overloads follow a returned handle. |
| `subscription_resyncs`, `samples[]` | Resync count and approximately 250 ms snapshots, sampled once per second with gRPC or replay readers. Samples include elapsed seconds, current and high-water RSS, anonymous/file/shared RSS, CPU cores, committed events (nullable if SQLite is temporarily busy), WAL bytes, active provider requests, admitted turns, emitted delta frames and resyncs. Samples with extra readers also include open FDs and inotify instances. |
| `samples[].emitted_logical_tokens`, `samples[].interval_text_latency_ms` | Cumulative logical tokens and the SSE marker latency histogram summary since the previous resource sample. Subtract successive token counts and divide by the elapsed interval for achieved throughput. |
| `outcome.crash_recovery` | Null unless the SIGKILL probe finishes. Contains active provider streams, committed watermark and row count, the verified SHA-256 of the committed prefix, the count of replayed pre-crash events in one session, and the lost committed event count. |

## Native ABI v3 prototype

The [HT-12.4 benchmark](perf-baselines/abi-v3-prototype-bench.md) compares
the protobuf and protojson C call paths with direct Native ABI v2 calls.
