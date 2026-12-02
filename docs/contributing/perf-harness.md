# Performance Bottleneck Harness

## Introduction

The harness measures tool dispatch, SQLite writes, projection cache misses,
request preparation, SSE decoding, event fan-out, and Git workspace capture.
Each experiment is an ignored Rust test that reports measurements on stdout.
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
binary if needed. Capture stdout separately for each run. E2 and E5 have
two tests each.

| Experiment | Command |
| --- | --- |
| E1 tool fan-out | `cargo test --release -p hya-engine --test it perf_fanout -- --ignored --nocapture` |
| E2a closed-loop SQLite writer | `cargo test --release -p hya-store --test it perf_writer_closed -- --ignored --nocapture` |
| E2b SQLite writer overload | `cargo test --release -p hya-store --test it perf_writer_overload -- --ignored --nocapture` |
| E3 round-robin projection reads | `cargo test --release -p hya-store --test it perf_projection_cache -- --ignored --nocapture` |
| E4 request preparation | `cargo test --release -p hya-core --test perf_request perf_request_passes -- --ignored --nocapture` |
| E5a SSE frame decoder | `cargo test --release -p hya-provider --test it perf_decoder_per_frame -- --ignored --nocapture` |
| E5b SSE loopback transport | `cargo test --release -p hya-provider --test it perf_sse_loopback -- --ignored --nocapture` |
| E6 event hub | `cargo test --release -p hya-server --lib hub_cost_per_event -- --ignored --nocapture` |
| E7 Git capture | `PERF_TOOL=bash cargo test --release -p hya-engine --test it perf_fanout -- --ignored --nocapture` |

For example, run E1 five times at 16 and 64 calls, then group the records by
call count and report the median and range for each metric.

```sh
PERF_N=16,64 PERF_REPS=5 cargo test --release -p hya-engine --test it perf_fanout -- --ignored --nocapture > e1.txt
python3 scripts/perf-summarize.py e1.txt E1 n wall_ms,dispatch_to_last_ms
```

The summarizer takes a text file, a record tag, a grouping key, and a
comma-separated list of fields. It consumes whitespace-delimited `key=value`
fields on matching lines and summarizes the numeric prefix of each selected
field. E7 uses the E1 record tag.

For E7 subprocess counts on Linux, run the E7 command once to build the
binary, then trace a second run. Count successful Git `status` and
`rev-parse` executions in the trace for workspace capture. The temporary
repository also runs `init`, `add`, and `commit` during setup.

```sh
PERF_TOOL=bash strace -f -e trace=execve -o e7-execve.txt cargo test --release -p hya-engine --test it perf_fanout -- --ignored --nocapture
```

## Interfaces

`hya_proto::bench::phase` is disabled at process startup. The harness enables it
with `set_enabled(bool)`. Environment variables configure the tests. Runtime
code uses `Timer::new(phase: usize)` to time a scope through drop, or pairs
`start() -> Option<Instant>` with `end(phase: usize, started: Option<Instant>)`.
A disabled start returns `None` without reading the clock. `snapshot() ->
[(u64, u64); 13]` returns cumulative call counts and elapsed nanoseconds in
`NAMES` order. Timings can overlap. `count(counter: usize, value: u64)` adds to
a counter when enabled, and `counters() -> [u64; 4]` returns cumulative values
in `COUNTER_NAMES` order. Enabling or disabling preserves totals. Take
before-and-after snapshots to measure a sample in isolation.

| Environment variable | Experiment and contract |
| --- | --- |
| `PERF_DIR` | E1–E3, E7. Optional scratch parent path. Defaults to the OS temporary directory. |
| `PERF_N` | E1, E7. Comma-separated positive tool counts. Defaults to `16,64,256,1024,2560` for E1 and `16` for E7. |
| `PERF_REPS` | E1, E2a, E3, E4, E7. Positive repetition count. Defaults to 21 for E4 and 1 otherwise. |
| `PERF_MODE` | E1, E7. Set to `counts` for SQLite and projection clone counts. Defaults to phase timing. |
| `PERF_TOOL`, `PERF_GITDIR` | E7. `PERF_TOOL=bash` runs `bash true` in a disposable Git repository. `PERF_GITDIR` optionally provides an existing Git worktree. |
| `PERF_C` | E2a. Comma-separated positive writer counts. Defaults to `1,32,1000`. |
| `PERF_SECS`, `PERF_RATE` | E2. Positive duration in seconds (defaults to 5 for E2a and 10 for E2b). E2b accepts a positive offered events/s rate (defaults to 50,000). |
| `PERF_S`, `PERF_PASSES` | E3. Comma-separated positive working-set sizes (default `128,256,512,1000`) and a positive timed pass count (default 3). The fixture seeds as many sessions as the largest working set. |
| `PERF_SRC` | E3. Optional directory of single-session SQLite v2 `*.db` event logs. The harness reads those logs in filename order and cycles through them to seed a fresh database. Unset uses 501 generated events and approximately 600 KB of serialized event payloads per session. |
| `PERF_CTX` | E4. Optional directory containing `ctx_512.jsonl`, `ctx_1024.jsonl`, and `ctx_2048.jsonl`, each with one serialized `Event` per line in replay order. Unset generates roughly 0.5, 1, and 2 MiB of request context with reasoning and read tool calls and results. |
| `PERF_FRAMES` | E5. Positive frame count, default 200,000. |
| `PERF_SUBS`, `PERF_EVENTS` | E6. Comma-separated positive subscriber counts (default `1,10,100,1000`) and a positive event count per run (default 100,000). Five repetitions per subscriber count. |
