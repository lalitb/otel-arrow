# Filelog Receiver

The experimental Filelog receiver (`urn:otel:receiver:filelog`) tails local
files on Linux and resumes from saved checkpoints after a restart.
Log rotation is not yet supported.

## Setup

Build with `--features experimental-filelog`. Set `engine.state_dir` to a
persistent directory, run the pipeline on one core and connect the receiver
directly to one destination that acknowledges delivery.

This receiver `config` reads new files from the beginning.

```yaml
include: [/var/log/my-app/*.log]
start_at: beginning
```

## Throughput and durability

By default, Filelog syncs the checkpoint to disk after each batch is
acknowledged (`checkpoint.sync_interval: 0s`).
For large backlogs, try increasing `batch.max_records` from `1024` to `4096`
to reduce sync frequency. Larger batches can increase memory use and latency.

Heavy log writes can slow checkpoint syncs and delay collection. For
high-volume workloads, consider placing `engine.state_dir` on a separate
storage device from the log files.

A nonzero `checkpoint.sync_interval` delays disk synchronization. After a
power failure, Filelog may replay records or refuse to start if the
checkpoint is damaged.

See [receiver configuration and limitations](docs/configuration.md)
and the [configuration reference][settings] for available settings
and defaults.

[settings]: ../../../../../docs/filelog-receiver-phase1-spec.md#fields-defaults-and-variants
