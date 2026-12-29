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

A slow disk sync blocks the reader, especially when [logs and checkpoints
share a disk][latency]. Larger batches reduce sync frequency but can delay
delivery at low log rates.

Filelog already supports [multiple in-flight batches][window]. Sharing a
sync would reduce the number of disk flushes while keeping batches small.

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

- The [OpenTelemetry Go Collector][go-filelog] saves file positions at the
  end of a poll, which can cover multiple batches.
- [Fluentd][fluentd] updates its position file without forcing a disk sync
  for each batch.
- [PostgreSQL][postgresql] can commit several transactions with one sync
  of its write-ahead log.

PostgreSQL's group commit is the closest match. Filelog would keep each
batch's transaction separate and release its slot only after the shared
sync succeeds.

## Unresolved questions

- Should we allow reading ahead under [strict sync](../docs/filelog-receiver-phase1-spec.md#sync-interval)
  with this explicit opt-in?
- Is the extra replay and recovery exposure acceptable?

## Future possibilities

If accepted, update the Phase 1 specification and conformance examples
before implementing the change. Keep the existing checkpoint format.

### Database receivers

SQL receivers wait for each acknowledged page's checkpoint to reach disk
before fetching the next page. A separate study could measure whether
sharing syncs would help them catch up on large backlogs.

[latency]: https://github.com/open-telemetry/otel-arrow/issues/5220
[window]: https://github.com/open-telemetry/otel-arrow/pull/5025
[go-filelog]: https://github.com/open-telemetry/opentelemetry-collector-contrib/blob/1042a67ab0cc6d2a5cbf8f1404f92e038526740f/pkg/stanza/fileconsumer/file.go#L166-L205
[fluentd]: https://github.com/fluent/fluentd/blob/fd22c727bb1ddacec858da9f7030c677b6d0f53c/lib/fluent/plugin/in_tail/position_file.rb#L217-L232
[postgresql]: https://www.postgresql.org/docs/current/wal-intro.html
