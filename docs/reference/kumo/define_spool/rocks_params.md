# rocks_params

Specifies additional tuning parameters for RocksDB when `kind = "RocksDB"`.

The following parameters are possible:

## increase_parallelism

{{since('2023.03.31-36aa20de')}}

By default, RocksDB uses only one background thread for flush and compaction.
You can use this option to increase the number of threads available for this purpose.
A good number is the number of cores available to the system:

```lua
kumo.on('init', function()
  local params = {
    increase_parallelism = kumo.available_parallelism(),
  }
  kumo.define_spool {
    name = 'data',
    path = '/var/spool/kumo/data',
    kind = 'RocksDB',
    rocks_params = params,
  }
  kumo.define_spool {
    name = 'meta',
    path = '/var/spool/kumo/meta',
    kind = 'RocksDB',
    rocks_params = params,
  }
end)
```

## optimize_level_style_compaction

{{since('2023.03.31-36aa20de')}}

When set, its value is the number of bytes to use for the
`memtable_memory_budget` and enable the use of level-style compaction.

Level style compaction is the default.

Larger values allocate more memory to use for write and compaction buffers
and can increase throughput to RocksDB.

This option is incompatible with `optimize_universal_style_compaction`.

```lua
kumo.on('init', function()
  local params = {
    -- Use 64MB as the base write_buffer size
    optimize_level_style_compaction = 64 * 1024 * 1024,
  }
  kumo.define_spool {
    name = 'data',
    path = '/var/spool/kumo/data',
    kind = 'RocksDB',
    rocks_params = params,
  }
  kumo.define_spool {
    name = 'meta',
    path = '/var/spool/kumo/meta',
    kind = 'RocksDB',
    rocks_params = params,
  }
end)
```

## optimize_universal_style_compaction

{{since('2023.03.31-36aa20de')}}

When set, its value is the number of bytes to use for the
`memtable_memory_budget` and enable the use of universal-style compaction.

Larger values allocate more memory to use for write and compaction buffers
and can increase throughput to RocksDB.

This option is incompatible with `optimize_level_style_compaction`.

```lua
kumo.on('init', function()
  local params = {
    -- Use 64MB as the base write_buffer size
    optimize_universal_style_compaction = 64 * 1024 * 1024,
  }
  kumo.define_spool {
    name = 'data',
    path = '/var/spool/kumo/data',
    kind = 'RocksDB',
    rocks_params = params,
  }
  kumo.define_spool {
    name = 'meta',
    path = '/var/spool/kumo/meta',
    kind = 'RocksDB',
    rocks_params = params,
  }
end)
```

## paranoid_checks

{{since('2023.03.31-36aa20de')}}

When `true`, RocksDB performs additional consistency checks during
open and on every read/write operation, including block-level
checksum verification.  This catches more on-disk corruption at the
cost of additional CPU.  Defaults to `false`.

## compression_type

{{since('2023.03.31-36aa20de')}}

Controls the compression algorithm applied to SST blocks.

The official kumod builds link a statically-built RocksDB that
includes only the `"None"` and `"Snappy"` (the default) backends.
Other values are accepted by the configuration parser but will
fail at runtime unless you are running a custom build of kumod
that links a RocksDB compiled with the corresponding compression
backend enabled:

| Value | Available in official builds? |
|---|---|
| `"None"` | yes |
| `"Snappy"` (default) | yes |
| `"Zlib"` | no -- requires a custom build |
| `"Bz2"` | no -- requires a custom build |
| `"Lz4"` | no -- requires a custom build |
| `"Lz4hc"` | no -- requires a custom build |
| `"Zstd"` | no -- requires a custom build |

Snappy offers a good balance of CPU cost and compression ratio
for typical message payloads.  `"None"` is appropriate when the
underlying storage is already compressed (e.g. a btrfs or ZFS
volume with compression enabled) or when CPU is tightly
constrained.

### Changing compression_type on an existing spool

The compression algorithm is recorded per-SST at write time;
RocksDB happily mixes SSTs written with different algorithms in
the same database.  Changing this option therefore does **not**
require any migration step:

* SSTs already on disk continue to be read using whatever
  algorithm they were originally written with.
* New SSTs (memtable flushes and compaction output) are written
  using the newly-configured algorithm.
* Over time, normal background compaction rewrites old SSTs and
  the database gradually migrates to the new algorithm.  You can
  force the migration to complete immediately by running
  [kcli spool-compact](../../kcli/spool-compact.md), at the cost
  of pausing background work for the duration of the compaction.

The one caveat is that the build of `kumod` you switch to must
still link the algorithm used by your existing SSTs.  Because the
official builds only include `"None"` and `"Snappy"`, the only
safe switches without a custom build are between those two
values.

If disk-space budgeting is a concern, note that switching from
Snappy to `"None"` increases the on-disk footprint as old SSTs
are rewritten by compaction.  Plan capacity before flipping the
switch in that direction.

## compaction_readahead_size

{{since('2023.03.31-36aa20de')}}

If non-zero, RocksDB performs larger reads when doing compaction.
If you're running RocksDB on spinning disks, you should set this to
at least 2MB so that RocksDB's compaction is doing sequential
instead of random reads.

## level_compaction_dynamic_level_bytes

{{since('2023.03.31-36aa20de')}}

When `true`, RocksDB dynamically picks target sizes for each level
to keep the overall LSM tree balanced even under heavily skewed
write patterns.  Recommended for level-style compaction with
variable load.  Defaults to `false`.

## max_open_files

{{since('2023.03.31-36aa20de')}}

Upper bound on the number of SST files RocksDB may keep open
simultaneously.  When unset, RocksDB defaults to keeping every SST
file open, which gives the best read latency but can exhaust file
descriptors on very large spools.  Set this to bound descriptor
use; closed files are reopened on demand at a small per-read cost.

## write_buffer_size

{{since('2026.09.22-a276d4a8')}}

Size in bytes of the rocksdb memtable that buffers writes before
being flushed to disk as a new SST file.

Smaller values produce smaller, more frequent SST files and
trigger compactions sooner -- useful in test setups that need to
force the storage through its full write/compact lifecycle
quickly.  Larger values amortize compaction overhead but increase
memory use and recovery time after restart.  Leave unset to use
the rocksdb default.

## level0_stop_writes_trigger

{{since('2026.09.22-a276d4a8')}}

Number of level-0 SST files at which rocksdb will stop accepting
writes.  Lower values transition the database into the
write-stopped state more quickly when background compaction cannot
keep up, which is useful for tests that need to deterministically
observe that condition.  Leave unset to use the rocksdb default.

## log_level

{{since('2023.03.31-36aa20de')}}

Controls the verbosity of the RocksDB `LOG` file that lives
alongside the SST files in the spool directory.  Possible values:
`"Debug"`, `"Info"` (the default), `"Warn"`, `"Error"`, `"Fatal"`,
`"Header"`.  `Info` is verbose enough to surface background
compaction errors and is generally what you want; raise to `Warn`
or `Error` only if log volume is a concern.

## memtable_huge_page_size

{{since('2023.03.31-36aa20de')}}

When set, RocksDB attempts to allocate memtable memory backed by
transparent huge pages of the requested size, reducing TLB pressure
on systems with large memtables.  See the rocksdb [`set_memtable_huge_page_size`](https://docs.rs/rocksdb/latest/rocksdb/struct.Options.html#method.set_memtable_huge_page_size)
documentation for caveats.  Defaults to unset (use rocksdb's
default of regular pages).

## log_file_time_to_roll

{{since('2023.11.28-b5252a41')}}

How long a RocksDB `LOG` file may be appended to before it is
rolled to a new file.  Specified as a duration string (e.g.
`"24 hours"`).  Defaults to 24 hours.

## obsolete_files_period

{{since('2023.11.28-b5252a41')}}

How often RocksDB scans for and deletes obsolete SST and log
files.  Specified as a duration string (e.g. `"6 hours"`).
Defaults to 6 hours.  Smaller values reclaim disk space sooner at
the cost of additional periodic scanning work.

## max_batch_size

{{since('dev')}}

Maximum number of store and remove operations that one
background writer coalesces into one RocksDB write.  All writing to
the database funnels through that writer, which groups whatever
operations are queued when it starts a write into one RocksDB batch and,
for synced writes, one fsync -- the fsync cost is amortized across the
whole batch instead of paid once per message.  Defaults to 1024.

A batch never exceeds this many operations regardless of how many
are queued.  See [max_batch_linger](#max_batch_linger) for how long
the writer waits to grow a batch.

## max_batch_linger

{{since('dev')}}

How long the background writer waits to accumulate more operations
before committing a batch.  Specified as a duration string (e.g.
`"10ms"`).  Defaults to `"0s"`.

The default is zero because callers that set `force_sync` are typically
gating an SMTP accept on durability, and this option must never add latency
to that path without the operator asking for it.

A small nonzero value deliberately holds the batch open to gather
more operations, trading up to that much added latency per write
for larger batches and a lower fsync rate.  This is most useful
when `force_sync` is enabled and the fsync rate, rather than
latency, is the constraint.

Must be less than [store_deadline](#store_deadline), because the linger adds
to the same clock: a request can wait in the open batch for up to this long
before the writer attempts it, and that wait counts against `store_deadline`.
A linger at or beyond the deadline would make every request exceed it before
the writer ever attempts the write.

## max_batch_bytes

{{since('dev')}}

Soft ceiling, in bytes, on the total payload coalesced into one rocksdb write. A
batch stops taking more operations once it reaches this many bytes. An operation
larger than the ceiling would never fit alongside another under this cap, so it
is admitted as the only operation in its batch, rather than waiting indefinitely
for room that will never come. Defaults to 8 MiB.

This bounds the peak memory that one batch holds, since its payloads are copied
into the write buffer. It also bounds the duration of one atomic write,
independently of [max_batch_size](#max_batch_size). With small messages this
ceiling rarely binds because the operation count reaches
[max_batch_size](#max_batch_size) first. With large messages this ceiling binds
first and caps the batch. Lower it to hold less memory per batch. Raise it to
coalesce more large messages into each write.

## max_pending_writes

{{since('dev')}}

Maximum number of `store()` and `remove()` operations that may be queued
awaiting the background writer.  Defaults to 1024.

When the queue is full, a caller submitting a write waits for space, up to its
effective deadline (see [store_deadline](#store_deadline)), then fails with a
backpressure timeout. An injecting SMTP client sees that failure as
`451 4.4.5 spool write timed out`.

## max_pending_bytes

{{since('dev')}}

Maximum total payload bytes of `store()` and `remove()` operations that may be
queued awaiting the background writer.  Defaults to 1 GiB.

This bounds the memory that queued, not-yet-written operations can hold. The
operation count in [max_pending_writes](#max_pending_writes) only leaves memory
unbounded. 1024 queued operations of up to `max_message_size` each could still
pin many gigabytes. A caller whose operation would exceed this budget waits for
space, up to its effective deadline (see [store_deadline](#store_deadline)),
then fails with a backpressure timeout. An injecting SMTP client sees that
failure as `451 4.4.5 spool write timed out`.

## limit_concurrent_stores

{{since('2025.03.19-1d3f1f67')}}

!!! warning
    This option is deprecated and ignored. Setting it logs a warning and has no
    effect. Remove it from your configuration.
    {{since('dev', inline=True)}}

It originally bounded how many blocking tasks could sit parked waiting on
RocksDB during a store. One background writer now performs every store, one
blocking write at a time, leaving nothing for the option to bound. See
[max_batch_size](#max_batch_size) to tune how many operations share a write.

## limit_concurrent_loads

{{since('2025.03.19-1d3f1f67')}}

RocksDB does not have a non-blocking read API: `load()` always
runs the underlying `get()` call in a blocking task on the tokio
blocking pool, since the I/O wait must happen on some thread.

By default there is no spool-specific upper bound on the number
of outstanding loads, and the blocking pool can grow to up to 512
threads.

Setting an explicit cap reduces CPU contention and context
switches when many loads are in flight, at the cost of bounding
throughput when the cache is cold and most loads have to wait on
disk I/O.  When set, this option defines a semaphore that limits
how many `load()` calls may be running -- counting both the
waiting and the executing tasks -- at the same time.

You should experiment to find which setting works best for your workload,
but the recommended starting point is shown below:

```lua
kumo.on('init', function()
  local params = {
    -- Use double the number of cores
    limit_concurrent_loads = kumo.available_parallelism() * 2,
  }
  kumo.define_spool {
    name = 'data',
    path = '/var/spool/kumo/data',
    kind = 'RocksDB',
    rocks_params = params,
  }
  kumo.define_spool {
    name = 'meta',
    path = '/var/spool/kumo/meta',
    kind = 'RocksDB',
    rocks_params = params,
  }
end)
```

## limit_concurrent_removes

{{since('2025.03.19-1d3f1f67')}}

!!! warning
    This option is deprecated and ignored. Setting it logs a warning and has no
    effect. Remove it from your configuration.
    {{since('dev', inline=True)}}

Removes share the same single background writer as stores, leaving nothing
for this option to bound. See [max_batch_size](#max_batch_size) to tune how
many operations share a write.

## store_deadline

{{since('2026.09.22-a276d4a8')}}

Upper bound on the wait that `store()` and `remove()` will tolerate
when rocksdb is applying backpressure.  Specified as a duration
string (e.g. `"30s"`).  Defaults to 30 seconds.

Callers may provide a shorter deadline (typically derived from an
SMTP client's idle timeout); the effective deadline is the minimum
of the two.  Going longer than the caller-provided value risks the
client timing out and retrying, which would produce duplicate
deliveries -- this option therefore only narrows the effective
deadline, it never extends it.

When the caller-provided deadline is the one that fires, the SMTP
server surfaces a `4.4.5 data_processing_timeout exceeded` response
to the peer.  When this spool-side deadline is the one that fires,
the SMTP server surfaces `4.4.5 spool write timed out` instead, so
operators can tell the two cases apart.

## error_latch_duration

{{since('2026.09.22-a276d4a8')}}

Delay from the first observed error in an incident before the load-shedding
gate latches. Specified as a duration string. Defaults to 15 seconds.

New background errors, non-fatal foreground RocksDB errors, and exhausted
backpressure deadlines start this delay. Even an isolated error causes the gate
to latch, because a database that has stopped working may also stop reporting
errors. Transient errors follow the same latch policy.

Foreground `Corruption` and `IOError` latch the gate immediately,
bypassing the delay. See [rocks_spool_load_shed_active][load-shed-active].

Background errors and timed transitions are checked by a monitor that sleeps
5 seconds between iterations. Scheduling and time spent collecting statistics
can delay transitions further.

## error_unlatch_duration

{{since('2026.09.22-a276d4a8')}}

Minimum time both latched and without newly observed errors before the gate
reopens for a retry. Specified as a duration string. Defaults to 5 minutes.
Only consulted when [allow_error_unlatch](#allow_error_unlatch) is `true`,
in which case it must be greater than zero.

The interval starts at the later of the latch time and the most recent error
observation. Every new error observation restarts it. A shorter unlatch duration
than latch duration is allowed. The gate still remains latched for the full
unlatch duration. The monitor disables the gate when it next observes that the
interval has elapsed.

A relatively long value allows operators to inspect the database before writes
resume. Quiet error counters do not establish that the database has recovered or
that existing message data is intact.

## allow_error_unlatch

{{since('2026.09.22-a276d4a8')}}

When `true` (the default), writes resume automatically after
[error_unlatch_duration](#error_unlatch_duration) has elapsed since the later
of the latch time and the most recent error observation. A database that
remains damaged may latch again.

Background errors are sampled: a new error can occur between a sample and
reopening the gate. Automatic reopening is a best-effort recovery attempt, not a
guarantee that the spool is healthy.

Set to `false` to keep writes paused until an operator inspects the database
and restarts the process.

[load-shed-active]: ../../metrics/kumod/rocks_spool_load_shed_active.md
