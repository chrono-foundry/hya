# Native ABI v3 prototype benchmark

HT-12.4 (CHR-151) measures the C-table call path, host-owned attachments,
segmented model encoding, and batched delivery against direct Native ABI v2
calls. The harness uses generated v3 protobuf and protojson messages and the
existing v2 Rust interfaces. Its synthetic implementations keep database,
network, scheduler, and provider latency out of the comparison.

## Run

From the prototype worktree, use its local Cargo target and build the
integration test:

```sh
unset CARGO_TARGET_DIR
cargo test --release --locked -p hya-native-v3-wire --test abi_v3_prototype --no-run
```

For a functional smoke, run one sample per case and path:

```sh
HYA_ABI_V3_SAMPLES=1 cargo test --release --locked -p hya-native-v3-wire \
  --test abi_v3_prototype workloads::abi_v3_prototype_bench \
  -- --exact --ignored --nocapture --test-threads=1
```

In an exclusive host window, change `HYA_ABI_V3_SAMPLES` to `5` or higher.
Capture stdout, the checked-out commit, the worktree changes if the prototype
is uncommitted, the release binary's SHA-256, the Rust toolchain, the CPU and
OS, and the conditions of the host. The default is five samples. The harness
rotates path order between repetitions and fails on mismatched results or
varying allocation or boundary counters. Exclude runs interrupted by competing
host work or with failed validation. Use the same release artifact for smoke
and the timing campaign.

## Prototype interface

The test endpoint uses the [standalone C header](../../../crates/hya-native-v3-wire/include/hya_bundle.h)
and the generated service and method IDs. `hya_v3_entry` fills the bundle
table, checks the v3.0 table sizes, and selects protobuf as the bootstrap
encoding. The benchmark drives either table with a `CallHeader`, an encoding,
and a synchronous completion callback. The test transport uses one fixed
context token. Its cancellation handle is zero since completion runs inline.

The host allocates a slab with `alloc_batch_buf(size, &id, &ptr)` and the
receiver releases it through `release_batch_buf(id)`. The public
`attachment.bytes` descriptor carries the valid pointer and length within the
slab, including subranges. An independent C bundle probe exports its own
entry and dispatcher and verifies slab pointer and length across a call and
conduit push/drain before releasing the slab. Control requests
borrow bytes until completion. For raw JSON echo, an incoming slab ID can
transfer directly back to the caller. Borrowed JSON is copied into a slab
once. A record can carry an inline payload and local attachment references.

The prototype implements bundle-to-host, lossless ordered
`hya_v3_conduit_open`, `push`, `drain`, and `close`. Push copies inline bytes,
takes slabs in the accepted prefix, and reports credit. Drain hands slab
ownership to the reader and exposes inline bytes until the next drain or close.
Close reports undelivered records and releases their queued slabs. A
`READABLE` or `WRITABLE` callback records each edge that would schedule a
wakeup. All operations run in process on the benchmark thread.

| Cases | v3 request and result | Work measured |
| --- | --- | --- |
| 1a, 1b, 1b-1k | `Protocol.Encode` returns a JSON-body slab and an encoder handle. | Encode 1,200,000 input text bytes cold. Warm retains 1,199,000 bytes, invalidates a 1,000-byte history slot, and sends its replacement plus a 10,000-byte tail (1b) or a 1,000-byte tail (1b-1k). Both return the same JSON as direct v2 for the matching case. |
| 2 | `ToolHost.CallNested` echoes raw JSON through a slab attachment. | Round trip exactly 500,000 bytes. V2 uses the `Tool` interface's owned JSON value and renders the result back to bytes. |
| 3 | `ToolHost.ApplyEffects`, `Tool.SubmitBatch`, and a `ToolCompletion` conduit. | 2,560 distinct 4,096-byte JSON inputs and matched outputs, 64 operations per batch. V2 calls one fixture permission decision and one `Tool` future per item. The futures complete inline. |
| 4 | `Reducer.Init`, `Apply`, `Read`, and `Release`. | Fold 2,300 extension events with 64 events per apply and release each intermediate generation. Check that the initial generation still reads as zero and the final generation holds the expected sum. V2 applies the same fold per event through `ProjectionReducer`. |
| 5a, 5b, 5c | `Protocol.OpenDecoder`, `DecodeRead`, `ReleaseDecoder`, and an `ObserverEvent` conduit. | Each stream has 100 in-memory reads representing a synthetic second. Each SSE frame represents one token. Each 10 ms read has 50 frames for 5,000 tokens/s or one for 100 tokens/s. Replay 1, 100, and 1,000 open decoders, respectively, in round-robin order. The host frames each read and passes borrowed slices of its buffer to one v3 call. V2 receives the same frames one at a time through `Decoder::push`. |

Request and response encoding, dispatch and result receipt are timed.
Fixture creation, warm-cache priming, conduit and decoder setup and teardown,
and final validation of model, unary and reducer output are outside the
interval. Tool completion and stream consumption are inside the interval.
The release harness reports elapsed wall time and Linux thread CPU time in
nanoseconds, followed by the median, nearest-rank p95, minimum and maximum.
The counting allocator counts allocation, zeroed allocation and reallocation
calls made on the benchmark thread during the same operation. Copies count
explicit whole-buffer duplication or assembly at the ownership boundary.
Codec transformations contribute to timing and allocations. In case 3 the
copy total includes one raw result copy and one encoded completion record
copy per item. Control wire-byte totals exclude attachments and conduit
records. Callbacks, pushes, drains and notification edges have separate
counters. V2's call count describes direct Rust operations.

## Review revision and warm scaling

The two warm probes use the same cached prefix and replace the same
1,000-byte history segment. Values are medians from the five-sample release run.

| Tail size | Direct v2 wall µs | Protobuf wall µs / request bytes | Protojson wall µs / request bytes |
| --- | ---: | ---: | ---: |
| 1,000 bytes | 636.552 | 121.483 / 2,202 | 123.362 / 2,537 |
| 10,000 bytes | 645.182 | 124.252 / 11,202 | 130.792 / 11,537 |

Both tail sizes pass the 5 ms latency budget. The request grows by exactly
9,000 bytes when the tail grows by 9,000 bytes. Request traffic scales with
the delta plus the fixed history replacement and metadata. End-to-end
encode still assembles the full contiguous JSON body from cached fragments,
so its cost includes work proportional to the retained prefix. The timing
ranges overlap for the two tail sizes in each encoding.

## Phase 2 results

Five samples per case and path ran in one release invocation with
`--test-threads=1`. All 135 samples passed the harness assertions and each
case/path pair had identical allocation and boundary counters across its five
samples. The baseline commit is `e2ce51f51a16ef18ae3de79874ccd5649c73019c`.
The prototype was uncommitted. The benchmark used an AMD Ryzen 9 5950X
(16 cores, 32 logical CPUs), Linux 6.8.0-142-generic x86_64, and rustc 1.100.1
(`20ddd0171`). The worktree-local release binary SHA-256 matched the smoke
artifact:

`6a8567211e8b253fe10f6f8f6415e2f680ab2857217e22179c373a0964e4631d`

The coordinator reported zero other workers during the exclusive window.
The host's load averages were elevated. Uptime is host-wide and does not
measure benchmark-thread preemption. Median wall and thread CPU times differ
by at most 408.888 µs on each of the four v3 stream paths with a 200 ns/token
budget. See the [raw log](raw/ht12-4-abi-v3-prototype.txt) for each sample,
exact CPU times, control message sizes, and uptime output.

```text
Uptime before:  05:53:56 up 65 days, 17:41, 45 users,  load average: 78.81, 81.67, 75.94
Uptime after:  05:54:02 up 65 days, 17:41, 45 users,  load average: 78.58, 81.58, 75.94
```

Timing columns give median, nearest-rank p95, and the inclusive
[min–max] range in nanoseconds per complete workload. At five samples p95
is the maximum. Calls count requests in v3 and direct Rust operations in v2.
The next three counters are C callbacks, conduit pushes, and conduit drains.
Readable and writable columns count notification callbacks as potential
wakeups on a real executor.

| Case | Path | Wall ns median / p95 [min–max] | Thread CPU ns median / p95 [min–max] | Heap allocations | Whole-payload copies | Calls / callbacks / pushes / drains | Readable / writable |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1a | direct-v2 | 643,103 / 1,047,849 [634,552–1,047,849] | 643,520 / 1,048,600 [635,150–1,048,600] | 10 | 1 | 1 / 0 / 0 / 0 | 0 / 0 |
| 1a | protobuf | 804,895 / 1,051,340 [792,845–1,051,340] | 805,240 / 1,052,040 [793,190–1,052,040] | 24 | 1 | 1 / 1 / 0 / 0 | 0 / 0 |
| 1a | protojson | 1,198,223 / 1,287,774 [1,193,102–1,287,774] | 1,198,550 / 1,288,150 [1,193,551–1,288,150] | 30 | 1 | 1 / 1 / 0 / 0 | 0 / 0 |
| 1b | direct-v2 | 645,182 / 658,843 [636,062–658,843] | 645,501 / 659,371 [636,481–659,371] | 11 | 1 | 1 / 0 / 0 / 0 | 0 / 0 |
| 1b | protobuf | 124,252 / 125,043 [120,913–125,043] | 124,700 / 125,440 [121,281–125,440] | 23 | 1 | 1 / 1 / 0 / 0 | 0 / 0 |
| 1b | protojson | 130,792 / 137,692 [125,982–137,692] | 131,260 / 138,190 [126,430–138,190] | 33 | 1 | 1 / 1 / 0 / 0 | 0 / 0 |
| 1b-1k | direct-v2 | 636,552 / 703,144 [635,462–703,144] | 636,981 / 703,690 [635,821–703,690] | 11 | 1 | 1 / 0 / 0 / 0 | 0 / 0 |
| 1b-1k | protobuf | 121,483 / 131,283 [116,922–131,283] | 121,760 / 131,820 [117,270–131,820] | 23 | 1 | 1 / 1 / 0 / 0 | 0 / 0 |
| 1b-1k | protojson | 123,362 / 132,772 [101,572–132,772] | 123,840 / 133,430 [102,280–133,430] | 32 | 1 | 1 / 1 / 0 / 0 | 0 / 0 |
| 2 | direct-v2 | 195,053 / 261,285 [191,314–261,285] | 195,300 / 261,510 [191,560–261,510] | 8 | 0 | 1 / 0 / 0 / 0 | 0 / 0 |
| 2 | protobuf | 16,001 / 20,261 [14,951–20,261] | 16,260 / 20,570 [15,250–20,570] | 7 | 1 | 1 / 1 / 0 / 0 | 0 / 0 |
| 2 | protojson | 16,560 / 18,391 [15,210–18,391] | 16,820 / 18,680 [15,470–18,680] | 7 | 1 | 1 / 1 / 0 / 0 | 0 / 0 |
| 3 | direct-v2 | 4,961,223 / 5,015,304 [4,862,352–5,015,304] | 4,961,552 / 5,015,783 [4,862,663–5,015,783] | 20,480 | 0 | 5,120 / 0 / 0 / 0 | 0 / 0 |
| 3 | protobuf | 4,141,607 / 4,810,970 [4,066,316–4,810,970] | 4,142,223 / 4,812,273 [4,066,742–4,812,273] | 24,576 | 5,120 | 80 / 80 / 40 / 40 | 40 / 0 |
| 3 | protojson | 6,933,600 / 7,587,292 [6,809,718–7,587,292] | 6,934,424 / 7,588,414 [6,810,204–7,588,414] | 43,136 | 5,120 | 80 / 80 / 40 / 40 | 40 / 0 |
| 4 | direct-v2 | 8,651 / 8,750 [8,630–8,750] | 8,990 / 9,050 [8,920–9,050] | 0 | 0 | 2,300 / 0 / 0 / 0 | 0 / 0 |
| 4 | protobuf | 761,844 / 791,875 [758,274–791,875] | 762,101 / 792,210 [758,610–792,210] | 7,223 | 0 | 71 / 71 / 0 / 0 | 0 / 0 |
| 4 | protojson | 1,956,157 / 1,991,517 [1,935,856–1,991,517] | 1,956,481 / 1,991,881 [1,936,361–1,991,881] | 16,888 | 0 | 71 / 71 / 0 / 0 | 0 / 0 |
| 5a | direct-v2 | 401,658 / 404,788 [399,837–404,788] | 401,820 / 404,981 [400,020–404,981] | 10,000 | 0 | 5,001 / 0 / 0 / 0 | 0 / 0 |
| 5a | protobuf | 2,796,713 / 2,817,863 [2,773,452–2,817,863] | 2,796,901 / 2,818,102 [2,773,592–2,818,102] | 56,717 | 5,000 | 100 / 100 / 100 / 100 | 100 / 0 |
| 5a | protojson | 5,884,150 / 5,904,190 [5,873,370–5,904,190] | 5,884,434 / 5,904,423 [5,873,473–5,904,423] | 82,117 | 5,000 | 100 / 100 / 100 / 100 | 100 / 0 |
| 5b | direct-v2 | 40,780,005 / 41,609,621 [40,644,733–41,609,621] | 40,779,614 / 41,609,595 [40,638,904–41,609,595] | 1,000,000 | 0 | 500,100 / 0 / 0 / 0 | 0 / 0 |
| 5b | protobuf | 278,041,206 / 278,480,534 [275,408,677–278,480,534] | 277,909,173 / 278,476,374 [275,398,282–278,476,374] | 5,670,017 | 500,000 | 10,000 / 10,000 / 10,000 / 10,000 | 10,000 / 0 |
| 5b | protojson | 584,722,429 / 585,021,145 [582,672,541–585,021,145] | 584,576,754 / 584,976,004 [582,444,443–584,976,004] | 8,210,017 | 500,000 | 10,000 / 10,000 / 10,000 / 10,000 | 10,000 / 0 |
| 5c | direct-v2 | 8,930,078 / 8,965,848 [8,891,387–8,965,848] | 8,930,326 / 8,966,075 [8,891,625–8,966,075] | 200,000 | 0 | 101,000 / 0 / 0 / 0 | 0 / 0 |
| 5c | protobuf | 105,272,135 / 106,334,325 [104,816,487–106,334,325] | 105,270,832 / 106,325,602 [104,809,152–106,325,602] | 2,400,005 | 100,000 | 100,000 / 100,000 / 100,000 / 100,000 | 100,000 / 0 |
| 5c | protojson | 192,424,820 / 197,066,127 [191,716,326–197,066,127] | 192,015,932 / 197,064,046 [191,692,613–197,064,046] | 2,900,005 | 100,000 | 100,000 / 100,000 / 100,000 / 100,000 | 100,000 / 0 |

## CHR-151 budget verdicts

Stream overhead is the difference between the v3 and v2 median elapsed time
divided by token count. The four stream misses also hold for thread CPU
time and when subtracting the slowest v2 sample from the fastest v3 sample.
The warm model step passes even at the slowest v3 sample.

| Target | Protobuf | Protojson |
| --- | --- | --- |
| Warm 1.2 MB model step ≤ 5 ms | **Pass**. 0.124 ms total, −0.521 ms vs v2. | **Pass**. 0.131 ms total, −0.514 ms vs v2. |
| ≤ 1 whole-payload copy per attachment | **Pass**. One copy for the 500 KB borrowed result and zero on slab transfer. | **Pass**. Same copy counts. |
| 5b, 100 × 5,000 tokens/s, ≤ 200 ns/token overhead | **Fail**. 474.52 ns/token overhead, 556.08 total. | **Fail**. 1,087.88 ns/token overhead, 1,169.44 total. |
| 5c, 1,000 × 100 tokens/s, ≤ 200 ns/token overhead | **Fail**. 963.42 ns/token overhead, 1,052.72 total. | **Fail**. 1,834.95 ns/token overhead, 1,924.25 total. |
| Bounded crossings and wakeups for 2,560 tool calls | **Pass**. 40 effects queries, 40 submissions, 80 callbacks, 40 pushes, 40 drains, 40 readable edges, zero writable edges. | **Pass**. Same counts. |
| Bounded crossings and wakeups for 2,300 reducer events | **Pass**. 36 applies, 35 intermediate releases, 71 callbacks, zero conduit crossings or wakeups. | **Pass**. Same counts. |

Each tool completion copies the 4,096-byte output once into a slab. The
second copy per completion in the results table is its separate encoded
metadata record. Warm model control input fell from 1,200,199 to 11,202 bytes
for protobuf and from 1,200,460 to 11,537 bytes for protojson. The response
still assembles the full contiguous JSON body. Case 4 meets the crossing
budget with 71 control calls, and its elapsed cost is higher than the direct
in-place fold. CHR-151 gives case 4 a crossing and wakeup budget.

## Streaming breakdown and HT-15.5 options

| Case | Direct v2 CPU ns/token | Protobuf extra CPU ns/token | Protojson extra CPU ns/token | Allocations/token, v2 / protobuf / protojson | v3 calls, pushes, drains, and readable edges, each per sample |
| --- | ---: | ---: | ---: | ---: | ---: |
| 5b | 81.56 | 474.26 | 1,087.59 | 2.00 / 11.34 / 16.42 | 10,000 |
| 5c | 89.30 | 963.41 | 1,830.86 | 2.00 / 24.00 / 29.00 | 100,000 |

The 50-frame reads in 5b amortize the call, callback, push, drain and
notification over 50 tokens. The single-frame reads in 5c exercise all five
once per token. Both cases still encode and decode an `ObserverEvent` and
copy one complete encoded record per token. The two encodings have identical
crossing and copy counts. Protojson spends an additional 613.34 CPU ns/token
over protobuf in 5b and 867.45 in 5c. This is an encoding-path comparison
including allocation effects. The benchmark times the combined path and
does not isolate costs by stage.

- Batch output records into a reusable host slab per read, with a compact
  offset table and shared stream identity. Transfer the slab handle through
  the existing lossless conduit. This targets per-token record allocations
  and the extra encoded-record copy in both cases.
- In 5c, drain once per group of ready streams and keep the readable edge
  pending across the group. Prototype a batched read-descriptor call only if
  the remaining per-read dispatch budget warrants it. Preserve per-stream
  ordering, EOF, cancellation, and credit, and measure any added wait time.
- Prioritize protobuf on the stream hot path, where the measured deficit is
  smaller. Keep framing and coalescing in the host transport, and keep
  encoding, slab ownership, and record layouts at the existing wire boundary.
  Re-run the same v2 comparison and both target workloads after each change.

At the measured v2 medians, v3 needs total wall time at or below 281.56
ns/token in 5b and 289.30 in 5c to meet the overhead budget. Those totals
require reducing protobuf's measured time by roughly 49% and 73%,
respectively. The corresponding protojson reductions are 76% and 85%.
