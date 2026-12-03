# Native ABI v3 projection reducers

## Introduction

A reducer folds durable extension events into bundle-owned state. The host
holds an immutable generation handle and sends ordered batches of events.
Bundles can share unchanged allocations across generations. Rollback and
historical replay can then read a prior generation while the live projection
continues to represent the committed session.

The store includes bundle-reported resident bytes in its projection cache
budget. It obtains JSON on the first extension-state read or durable
checkpoint and reuses it while batches leave the view unchanged. The same
JSON appears under the bundle ID in the v2 `SessionInfo.extensions` response
consumed by `tui.extension_state.read`.

## Usage

An installed ABI v3 bundle declares a `ReducerRegistration` in its
`DescribeResponse.registrations`. Set its registration `handle`, set
`owner_bundle` to the bundle's own ID, and start `schema_version` at 1. Increase
the schema version when changing snapshot format or replay semantics. List
other bundles in `observed_bundles` to receive their extension events.

For example, a bundle `example/inbox` can own `mail_received` events and observe
`example/team` events. Its `Init` creates an empty inbox and its `Apply` folds
both sources into an immutable inbox generation. `Read` returns JSON such as
`{"unread":2}`. With no change in the batch, return the existing state ID and
`dirty = false`. Persisted JSON must carry enough information for `Init`
to recreate the reducer state from a checkpoint.

## Interface

`hya.native.v3.bundle.Reducer` is interface 107. The registration handle goes
in every request's `handle` field. State IDs are nonzero and unique among
retained generations of this registration. The bundle may be called
concurrently on separate chains.

| RPC | Request | Success |
| --- | --- | --- |
| `Init` (1) | `session`, `watermark`, optional `snapshot` attachment of media `JSON` | `StateHandle { id, retained_bytes, watermark }` for a new lease. The initial watermark is 0. Restore receives the checkpoint cut. |
| `Apply` (2) | `state_id`, ordered `events[]`, `through_seq` equal to the last event's sequence | State at `through_seq`, `dirty`, and optional `tool_output_overrides[]` with `part_id` and `output`. |
| `Read` (3) | `state_id`, unset `field_mask` for a full snapshot | `view` attachment of media `JSON`. |
| `Release` (4) | `state_ids[]` | Empty. Reclaim each released generation when its bundle-owned references end. |

The host sends at most 32 events per call. Within a session it batches
consecutive extension events from the same owner. It runs the owner first
and observers in bundle-ID order, then makes the complete cut visible.
An event's `Extension.payload` refers to its attachment in the RPC packet.
Large control records may use `AttachedEvent` with the original event kind
and a JSON attachment containing the full event.

`Apply` preserves the contents of its base through success and failure.
A successful dirty batch transfers a new generation lease. A clean batch
can transfer a different generation with equivalent JSON or return the input
ID and keep its existing lease. Return the actual resident bytes attributed
to the generation even for clean batches. Arrange ownership and sharing so
the accounting captures allocations that remain live. Each batch must be
deterministic and side-effect free. Use only the input state and event
envelopes during a fold. Reverse projection reads from within a reducer can
depend on the fold that is still running.

Return tool output overrides in event order. The last override for a part
wins and is folded into the transcript before the next model request.
The host releases superseded generations, temporary writer or historical
generations, and leases retired by eviction and session deletion. A rendered
client snapshot remains usable as JSON after its generation is released.
