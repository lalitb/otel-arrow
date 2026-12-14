# Coordinated Filelog on Linux (experimental)

`discovery.coordinated: true` opts a Filelog receiver into Basic coordination.
The default is `false`. Both modes require the `experimental-filelog` build
feature, one source core, one direct output and an exclusive checkpoint
namespace. Switching modes does not change file IDs, checkpoint keys or the
meaning of Ack. This prototype does not implement partitions or takeover.

```text
Controller -> Basic host -> managed discovery thread (scanner + reconciler)
                                   |
                            bounded offer + reply
                                   |
                  receiver's read/checkpoint thread (identity + leases)
                                   |
                          bounded batch/command
                                   |
                         Filelog -> exporter
                               <- Ack/Nack
```

## Run and restart

From `rust/otap-dataflow`, build and run the [example configuration][config].
Use a private directory under a [trusted state-directory parent][state].

```sh
cargo build --release --bin df_engine --features experimental-filelog
export FILELOG_DEMO_ROOT="$(mktemp -d "$HOME/filelog-demo.XXXXXX")"
mkdir "$FILELOG_DEMO_ROOT/input"
printf 'existing-a\n' > "$FILELOG_DEMO_ROOT/input/app-a.log"
printf 'existing-b\n' > "$FILELOG_DEMO_ROOT/input/b.log"
target/release/df_engine --config configs/filelog-coordinated.yaml &
engine=$!
```

The file exporter writes OTLP JSONL and Acks after synchronizing file data.
Inspect `"$FILELOG_DEMO_ROOT"/out-logs-*.jsonl`. After both existing records
appear, create a file while the engine is running:

```sh
printf 'late-file\n' > "$FILELOG_DEMO_ROOT/input/app-late.log"
```

After `late-file` appears, stop and restart with the **same** directory:

```sh
kill -TERM "$engine"
wait "$engine"
printf 'after-restart\n' >> "$FILELOG_DEMO_ROOT/input/app-a.log"
target/release/df_engine --config configs/filelog-coordinated.yaml &
engine=$!
```

After `after-restart` appears, stop and wait again. The capture should contain
each of the four bodies once, including those matching both include patterns.
A crash between downstream acceptance and checkpoint application can replay
data: this is not exactly-once delivery.

## Ownership and limitations

The provider publishes one `source` work item and signals provider readiness
without touching the filesystem. The receiver binds its exact participant,
accepts the offer and acknowledges activation. It then sends **one** request
containing initially empty bounded worker endpoints; the reader cannot populate
scanner setup until the provider confirms worker launch. Subsequent offers and
identity feedback go directly between the native workers. The async host does
not scan, open files, receive records or own the checkpoint store.

Two aspects need framework agreement:

- The adapter interprets bounded, empty in-process channel endpoints as
  admissible custom metadata. The queued request charges the observation
  channel block, control allocations and shared handles. Populated inventory
  remains subject to Filelog's existing discovery budget, not the custom queue.
- Only the receiver's private session constructs `Connect`, using the grant
  activated through that same binding. The provider checks the stamped session
  and work ID, rejects duplicates, and calls `try_admit` at receipt. Basic does
  **not** let the provider independently compare the grant's issuer with its
  own incarnation. This does not defend against arbitrary foreign grants.

The scanner holds its connection admission ticket until its native worker
returns or unwinds. The read/checkpoint worker has two distinct permissions:

- A short reservation admits a burst of at most 16 bounded identity/read
  turns. A turn performs at most one content read, within the configured
  source-byte and step limits. A wait for delivery, idle time, or exhaustion
  of the burst ends it. Closure refuses the next burst; the drain command
  stops the current one. There is no ticket per record, batch, or syscall.
- A worker-lifetime reservation covers namespace recovery and maintenance
  (including registration, quarantine and compaction), and processing,
  delivery, retry and Ack-gated checkpointing of the bytes already acquired.
  It does **not** by itself admit new input. The existing lock and leases
  remain authoritative; shared batches do not need a new reservation when
  a record spans bursts or a carry-over becomes the next batch.

Graceful drain freezes each reader at its provisional frontier. Complete
records below it still drain, even when the file is unlinked or its handle was
evicted. No post-cutoff bytes are read to finish a partial line or multiline
group, and no partial offset is committed just to meet the deadline. Restart
cannot recover bytes that no longer exist. An independent catalog withdrawal
uses the same bounded drain, then retires the grant and leaves only an idle
participant. Explicit engine shutdown is a separate lifecycle event.

Loss of the authority domain cancels the shared workers and publication. A late
Ack cannot authorize a fresh checkpoint append under an invalid ticket. Basic
does not atomically fence an already-running filesystem operation. Recovery
still uses the existing checkpoint-store guarantees.

Provider readiness (30 seconds), controller rollout readiness, namespace lock
acquisition (`checkpoint.ownership_timeout`), delivery drain (`drain_timeout`)
and native join (`worker_shutdown_timeout`) are distinct deadlines. Receiver
readiness follows successful checkpoint recovery and scanner setup, not the
first matching file. Both workers share fresh cancellation state per session.
The discovery join observer reports directly to the receiver after native
join. Timeout or channel closure is not success; the host never accepts a
replacement connection.

## Failure scenarios

The example has no production fault-injection options. These tests use real
Basic hosts and the engine Ack/Nack return path, with controlled failure and
checkpoint reopening where applicable:

```sh
cargo test -p otel-arrow-dfe-core-nodes --features experimental-filelog \
  --lib coordinated_
cargo test -p otel-arrow-dfe-core-nodes --features experimental-filelog \
  --lib connect_requires_activation_and_is_single_use
```

[config]: ../configs/filelog-coordinated.yaml
[state]: state-directory.md
