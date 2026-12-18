# Unreleased Changes in The Mainline

## Breaking Changes

 * Take care to review your shaping automation rules when you upgrade.
   This release corrects some issues in a couple of areas that affect
   how often and which rules trigger.  Those changes are positive,
   but you should satisfy yourself that your rules now match as you
   expect.

## Other Changes and Enhancements

 * New
   [smtp_auth_mechanisms_without_tls](../reference/kumo/start_esmtp_listener/smtp_auth_mechanisms_without_tls.md)
   listener option to accept the listed SMTP `AUTH` mechanisms before TLS.

 * RocksDB spool writes with `force_sync` enabled no longer block the tokio
   scheduler while waiting for the fsync to complete. Concurrent store and
   remove operations are now batched to share one fsync. New
   [rocks_params](../reference/kumo/define_spool/rocks_params.md) tune the
   batching: `max_batch_size` (default 1024), `max_batch_linger` (default
   `"0s"`), `max_batch_bytes` (default 8 MiB), `max_pending_writes`
   (default 1024), and `max_pending_bytes` (default 1 GiB). The latter two
   bound the write queue by operation count and by queued payload memory
   respectively. The new `rocks_spool_write_batch_ops` batch-size histogram
   and `rocks_spool_write_queue_depth` queue-depth gauge expose this
   behavior. As a consequence, the
   [limit_concurrent_stores](../reference/kumo/define_spool/rocks_params.md#limit_concurrent_stores)
   and
   [limit_concurrent_removes](../reference/kumo/define_spool/rocks_params.md#limit_concurrent_removes)
   rocks_params are now deprecated and ignored. Setting either logs a warning.
   `limit_concurrent_loads` is unaffected.

## Fixes

 * The community shaping rules for Gmail were attached to a `gmail` provider
   that has no `match` rules, so they never applied. They are now attached to
   the `google` provider defined in `policy-extras/shaping.toml`. This will
   cause rules in the community shaping file to fire that did not fire
   previously.

 * `queue.lua`: queue options such as `max_age` placed in a
   `[tenant.'name'.campaigns.'campaign']` block were accepted but never
   applied. Only `overall_max_message_rate` was read from that position.
   They now apply to that tenant and campaign for every destination domain,
   taking precedence over the tenant's settings and below any
   `[queue.'domain'.'tenant']` block. #582

 * tsa-daemon: automation rules with a `Threshold` trigger counted matches over
   the rule's `duration` instead of the period given in the threshold. A rule
   with `{ Threshold = "3/1m" }` and `duration = "1h"` triggered after 3 matches
   spread across an hour. The threshold period is now the counting window, and
   `duration` controls only how long the action applies once triggered. Rules
   whose threshold period is shorter than their `duration` will now trigger less
   often than in affected releases, and rules whose period is longer will
   trigger more often. This behavior was a regression introduced in
   `2025.05.06-b29689af`.
