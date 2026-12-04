# Native ABI v3 batch conduits

## Introduction

A conduit moves a batch of records between a native bundle and its host
over the C ABI. Use a control RPC to set up the conduit and share its handle.
Records then cross the boundary in batches without encoding their headers as
protobuf or copying their payload bytes. A conduit operates in one direction
and has one delivery policy. Each session has its own FIFO and capacity
watermarks. The conduit also has shared byte and record caps.

## Usage

For a bundle that produces durable observations, open a bundle-to-host
conduit during a scoped invocation. Check
`HYA_V3_HAS_FIELD(host, hya_v3_host_table_t, conduit_drain_batch)` and the
three batch function pointers before using the feature. Set
`bundle->conduit_notify` during entry. Pass the current call's
`context_token` and return the resulting conduit ID to the host in the
control reply. Peers agree on record kinds, nonzero numeric session IDs, and
the payload format in their own protocol.

This example sends one record. A batch uses the same call with an array of
headers initialized against host allocations. The sample payload is a
three-byte observation.

```c
const hya_v3_conduit_config_t config = {
    .struct_size = sizeof(config),
    .direction = HYA_V3_BUNDLE_TO_HOST,
    .delivery_class = HYA_V3_DELIVERY_LOSSLESS_ORDERED,
    .record_kind = HYA_V3_CONDUIT_RECORD_DATA,
    .session_byte_cap = 4096,
    .global_byte_cap = 65536,
    .session_record_cap = 16,
    .global_record_cap = 256,
};
hya_v3_conduit_handle_t id;
hya_v3_status_code_t status =
    host->conduit_open_batch(host->ctx, call->context_token, &config, &id);
if (status != HYA_V3_STATUS_OK) return status;

hya_v3_conduit_record_header_t record = {
    .header_size = sizeof(record),
    .kind = config.record_kind,
    .session_id = 1,
    .stream_id = 8,
    .seq = 1,
    .payload_len = 3,
};
uint8_t *payload;
status = host->alloc_batch_buf(host->ctx, 3, &record.slab_id, &payload);
if (status != HYA_V3_STATUS_OK) {
    hya_v3_conduit_close_result_t closed;
    host->conduit_close(host->ctx, id, &closed);
    return status;
}
memcpy(payload, "ack", 3);

hya_v3_conduit_push_batch_result_t result;
status = host->conduit_push_batch(host->ctx, id, &record, 1, sizeof(record),
                                  &result);
/* Keep record and its unconsumed slab for the next WRITABLE edge. */
if (status != HYA_V3_STATUS_OK && status != HYA_V3_STATUS_TRY_AGAIN)
    host->release_batch_buf(host->ctx, record.slab_id);
```

A bundle writer schedules retry work when it receives
`HYA_V3_CONDUIT_WRITABLE`. Store readiness in its executor or event loop
before returning from the callback since an edge can arrive concurrently with
the push. Retry from `headers[result.consumed]` and use a separate batch for
other sessions if a suffix is blocked. On `HYA_V3_CONDUIT_CLOSED`, release
the slabs in any unconsumed suffix. The worker never waits inside the push
call. For the opposite direction, the bundle schedules its drain on
`HYA_V3_CONDUIT_READABLE` and drains until empty before awaiting the next edge.

The host opens the owning control invocation with
`V3Client::invoke_for_session` and takes the returned endpoint on the same
client generation. This reader handles the configured record kind and drops
each received allocation after use.

```rust,ignore
use hya_native_v3_wire::ffi::{CONDUIT_RECORD_DATA, STATUS_CLOSED};

let conduit = client.take_conduit(id)?;
loop {
    match conduit.wait_readable(0).await {
        Ok(()) => {}
        Err(STATUS_CLOSED) => break,
        Err(status) => return Err(status),
    }
    let batch = match conduit.drain_batch(0, 64) {
        Ok(batch) => batch,
        Err(STATUS_CLOSED) => break,
        Err(status) => return Err(status),
    };
    for item in batch {
        if item.header.kind == CONDUIT_RECORD_DATA {
            if let Some(payload) = item.payload {
                apply(item.header.session_id, payload.bytes());
            }
        }
    }
}
```

## Interface definitions

The installed C definitions are in
[hya_bundle.h](../../crates/hya-native-v3-wire/include/hya_bundle.h).
Rust mirrors them in `hya_native_v3_wire::ffi`. The host endpoint is
`hya_backend::tool_loader::Conduit`.

### C tables

Each host call takes `host->ctx` as its first argument and returns a
`hya_v3_status_code_t` (`u32`). A conduit ID is a generation-local
`hya_v3_conduit_handle_t` (`ConduitHandle = u64`).

| Slot and arguments after `ctx` | Contract |
| --- | --- |
| `conduit_open_batch(token, const config *, handle *out_id)` | Configures and opens in one call. Requires a live host-minted context token and a bundle notification callback. Returns `PERMISSION_DENIED` for a stale or missing token and `FAILED_PRECONDITION` if notifications are unavailable. Returns `CLOSED` after a generation fault or shutdown, or once the inbound endpoint has dropped. The handle can outlive the call that opened it. |
| `conduit_push_batch(id, const void *headers, size_t len, size_t stride, push_batch_result *out)` | Bundle-to-host. Consumes a prefix, validates the entire batch before transfer, and reports the result synchronously. `TRY_AGAIN` (17) arms a capacity edge for the first unconsumed record. |
| `conduit_drain_batch(id, uint64_t session_id, conduit_read *out, size_t capacity, size_t *out_len)` | Host-to-bundle. Writes up to `capacity` records into the caller's array and returns the count, including zero when empty. Zero session ID selects round robin. A nonzero ID selects one session. |
| `conduit_close(id, conduit_close_result *out)` | Either endpoint can close. Returns the count of unread lossless records as `uint64_t undelivered_lossless`. Other classes report zero. |
| `bundle->conduit_notify(bundle->ctx, id, uint32_t edge)` | Delivers `READABLE` (1), `WRITABLE` (2), or `CLOSED` (3) asynchronously. Callbacks serialize per conduit and run outside the queue lock. They may run concurrently with the originating operation. |

Push and drain return `FAILED_PRECONDITION` for a direction mismatch.
Invalid configuration, headers, stride, or slab ranges return
`INVALID_ARGUMENT`. An unknown or closed ID returns `CLOSED` (18) for
push, drain, or close. Edge notifications are readiness hints since a
concurrent operation can consume capacity or data before retry. The reader's
`READABLE` edge is conduit-wide and follows an empty-to-nonempty transition.
The producer's `WRITABLE` edge follows an armed record becoming admissible
at both its session and the shared watermark. Keep one blocked head per
session and retry the blocked sessions when that edge arrives. Multiple eligible retries can share one edge. A terminal
`CLOSED` edge supersedes queued readiness edges, and any callback already
selected for delivery completes before the terminal edge. The host drains conduit callbacks
before calling bundle `finish`.

### Records, limits, and ownership

- `hya_v3_conduit_config_t` (`ConduitConfig`) has `uint32_t struct_size,
  direction, delivery_class, record_kind`, `uint64_t session_byte_cap,
  global_byte_cap`, and `size_t session_record_cap, global_record_cap`.
  Direction is `HOST_TO_BUNDLE` (1) or `BUNDLE_TO_HOST` (2).
  Each per-session cap must be positive and at most half its shared cap.
  The byte watermark must admit at least a fixed header. The host charges
  the fixed header plus the size of the backing allocation, even when only a
  slice is referenced.
- `hya_v3_conduit_record_header_t` (`ConduitRecordHeader`) has
  `uint32_t header_size, kind, flags`, `uint64_t session_id, stream_id,
  conflation_key, seq, slab_id`, and `size_t slab_offset, payload_len`.
  `kind` and `session_id` must be nonzero. The configured kind is the
  nominal payload format. Unknown kinds can be skipped by the reader and
  still require slab release. Batches with extensions use one stride for
  the array and set each `header_size` between the known prefix size and
  the stride. The host reads the known prefix and returns that prefix with
  `header_size` set to its size. Flags, sequence, and stream ID are
  peer-defined metadata.
- The slab ID is zero for a header-only record, with zero offset and length.
  A nonzero ID must be caller-owned, appear once in the input batch, and
  name a valid range. Allocate with `alloc_batch_buf` and initialize that
  range before push. Each consumed record transfers its allocation to the
  queue. That includes dropped inputs. The sender retains the unconsumed
  suffix and every slab in a malformed batch.
- `hya_v3_conduit_push_batch_result_t` (`ConduitPushBatchResult`) contains
  three `size_t` counts: `consumed`, `dropped`, `conflated`.
  `hya_v3_conduit_read_t` (`ConduitRead`) contains the `header` and
  `hya_v3_bytes_t payload`. Each returned allocation has a newly issued
  slab ID. Its pointer and range remain valid across drain and close until
  the reader releases it. Use `release_batch_bufs(ctx, ids, len)` or
  `release_batch_buf(ctx, id)`. The host alone frees the allocation.
- Close and fault reclaim queued allocations and wake pending readers and
  writers. A host-side unwind caught at the ABI boundary closes the
  generation's conduits. Ordinary RPC errors, including `INTERNAL`, leave
  conduits usable. A bundle that catches its own unwind can close the affected
  conduits explicitly. Sender-owned and drained slabs remain
  with their current owners. Generation shutdown closes every remaining
  conduit.

| Delivery class | Admission and ordering |
| --- | --- |
| `LOSSLESS_ORDERED` (1) | FIFO per session. Accepts the prefix that fits and returns `TRY_AGAIN` at the first blocked record. A record larger than its session watermark is invalid. |
| `CONFLATABLE` (2) | Each unread `(session_id, conflation_key)` has one slot. A fitting replacement reclaims the old slab and moves the latest update to the tail in O(1), preserving FIFO among surviving records. A new key or growing replacement that cannot fit returns `TRY_AGAIN` before consuming that record. |
| `DROPPABLE` (3) | Consumes the batch and drops each input that cannot fit, returning the exact count in `dropped`. Queued records keep their FIFO order. |

Round-robin drains take one record from each ready session in turn.
Session-specific drains let consumers process independent sessions in parallel.
Keep a single ordered consumer per session when application processing order
matters. A stalled session can occupy up to half of each shared cap. With
multiple stalled sessions, their queued bytes and records count against the
same shared caps. Two stalled sessions can exhaust a cap when both reach half.
Healthy sessions can use the remaining shared capacity and drain their already
queued records independently.

### Rust host endpoint

| Method or type | Contract |
| --- | --- |
| `V3Client::take_conduit(id: ConduitHandle) -> Result<Conduit, StatusCode>` | Takes the host endpoint once in the matching generation. Returns `ALREADY_EXISTS` for a second take or `CLOSED` for an unavailable ID. The endpoint closes on drop, including during unwinding. |
| `Conduit::config(&self) -> ConduitConfig` | Returns the configuration selected by the opener. |
| `Conduit::push_batch(&self, items: &mut VecDeque<ConduitItem>) -> (StatusCode, ConduitPushBatchResult)` | Host-to-bundle. Removes the consumed prefix from `items`. The suffix stays with the caller. |
| `Conduit::drain_batch(&self, session_id: u64, capacity: usize) -> Result<Vec<ConduitItem>, StatusCode>` | Bundle-to-host. Returns owned items, with the same session selector as C. |
| `Conduit::wait_readable(&self, session_id: u64).await -> Result<(), StatusCode>` | Waits for a session or any session (zero) to have data. |
| `Conduit::wait_writable(&self, item: &ConduitItem).await -> Result<(), StatusCode>` | Waits until the pending record fits. Retrying can still encounter backpressure from concurrent writers. |
| `Conduit::close(&self) -> u64` | Closes the conduit and returns its unread lossless count. A repeated close returns zero. |
| `ConduitItem { header: ConduitRecordHeader, payload: Option<Slab> }` | Owns its payload. Rust fills the outgoing header size and slab range from the allocation. Use `Slab::bytes()` for the received range. Dropping the `Slab` releases its host allocation. |

See the [Native ABI v3 ADR](../architecture/native-abi-v3.md#36-conduits) for
the transport's place in the ABI lifecycle.

## Filtered host event subscriptions

Use a unary `hya.native.v3.host.EventBus.Subscribe` (interface 5, method 1)
to receive selected live events in a host-to-bundle conduit. The app filters
before buffering for the subscriber. For example, to observe only
`example/inbox` extension events in one session, send this request in
protojson and replace the session value with the actual session ID.

```json
{
  "filter": {
    "sessions": ["hysec_ABCDEFGHIJKLMNOPQRST"],
    "eventKinds": ["extension"],
    "ownerBundles": ["example/inbox"]
  },
  "deliveryClass": "DELIVERY_CLASS_LOSSLESS_ORDERED",
  "sessionByteCap": "65536"
}
```

Values within one selector are alternatives. Populated selectors are
combined with AND. Empty selectors match any value. `event_kinds` uses
the original event kind, such as `session_titled` or `extension`.
`owner_bundles` matches extension-event owners. Omit `after_seq` to start
at the live edge. Supply `after_seq` with exactly one session to replay
durable records above that sequence and then tail live events. A zero
sequence in a record denotes a transient event.

The response contains `ConduitRef { id, conduit_cap, max_record_bytes }`.
A zero `session_byte_cap` requests 1 MiB. Explicit caps range from 4 KiB
to 16 MiB and include headers. The conduit has four times the session byte
cap globally and limits of 256 records per session and 1,024 globally.

The payload of each `HYA_V3_CONDUIT_RECORD_DATA` slab is a
`hya.native.v3.stream.ObserverRecord` in the Subscribe call's encoding.
`event.envelope` carries the full session ID, sequence, timestamp, and event.
Resolve attachment references by index into `ObserverRecord.attachments`,
whose entries contain the media tag and bytes. The header's numeric
`session_id` is a subscription-local routing key. Drain once after receiving
the handle and again on `HYA_V3_CONDUIT_READABLE` using
`hya_v3_conduit_drain_batch_fn`. Release each returned slab and close the
subscription with `hya_v3_conduit_close_fn` when finished.

`LOSSLESS_ORDERED` preserves FIFO order within each session and backpressures
the producer when the conduit fills. `CONFLATABLE` replaces pending records
with the same session and event kind. `DROPPABLE` skips records that exceed
available capacity. If the bounded live source overruns or a record exceeds
the advertised cap, ordered and conflatable subscriptions close. For durable
recovery, resubscribe using the last processed sequence. The counted RPC
form continues to deliver one `ObserverEvent` per credit.
