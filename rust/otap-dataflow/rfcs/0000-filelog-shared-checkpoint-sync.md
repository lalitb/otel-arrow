---
Proposal Name: filelog-shared-checkpoint-sync
Start Date: 2026-12-29
RFC PR: Pending
Tracking Issue: open-telemetry/otel-arrow#5051
---

# RFC 0000: Share checkpoint syncs across Filelog batches

## Summary

Let Filelog sync several acknowledged batches to disk together.
Keep one checkpoint transaction per batch. Off by default.

## Motivation

A slow disk sync blocks the file reader. Larger batches reduce sync frequency,
but increase message size and can delay delivery at low log rates.

## Guide-level explanation

Proposed receiver settings:

```yaml
batch:
  max_in_flight: 8
checkpoint:
  sync_interval: 0s
  max_sync_hold: 50ms
```

If batches 1, 2 and 4 are acknowledged, Filelog can sync 1 and 2 together.
Batch 4 waits for batch 3.

## Reference-level explanation

- `max_sync_hold: 0s` (default) keeps current behavior.
- A positive hold requires `sync_interval: 0s` and more than one in-flight slot.
- While collecting more records, Filelog may use free slots before syncing.
- Start one timer when the oldest batch becomes eligible. Later acknowledgements
  never extend it. The limit covers intentional waiting only.
- Sync sooner when the window fills, reading pauses, a retry is needed,
  registration needs an empty window, or shutdown begins.
- Release each slot only after a successful sync covers its transaction.
  A failed sync stops the receiver.

## Drawbacks

A crash can replay more acknowledged records. Several transactions may be
unsynced at once. Corruption in a complete transaction still blocks recovery.

## Rationale and alternatives

Larger batches also increase the retry size. A nonzero `sync_interval`
allows slot release before the checkpoint is durable.

## Prior art

Filelog already supports [multiple in-flight batches](https://github.com/open-telemetry/otel-arrow/pull/5025).
[Shared-disk measurements](https://github.com/open-telemetry/otel-arrow/issues/5220)
show how disk contention affects delivery latency.

## Unresolved questions

- Should we allow reading ahead under [strict sync](../docs/filelog-receiver-phase1-spec.md#sync-interval)
  with this explicit opt-in?
- Is the extra replay and recovery exposure acceptable?

## Future possibilities

If accepted, update the Phase 1 specification and conformance examples
before implementing the change. Keep the existing checkpoint format.
