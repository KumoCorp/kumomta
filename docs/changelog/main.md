# Unreleased Changes in The Mainline

## Breaking Changes

* The `LocalDisk` spool kind is deprecated and slated for removal in a future
  release. It has not yet been removed, but defining a spool with it now logs
  an error to advise you of the future removal. Use the `RocksDB` kind instead;
  it is faster, more durable, uses less space (and thus IOPS), and is the
  recommended production configuration.  In addition, we've made the
  [kind](../reference/kumo/define_spool/kind.md) field of
  [kumo.define_spool](../reference/kumo/define_spool/index.md) a required field
  so that new users don't accidentally deploy with `LocalDisk` between now and
  the removal of the `LocalDisk` support.

* [kumo.dns.configure_unbound_resolver](../reference/kumo.dns/configure_unbound_resolver.md)
  is deprecated and slated for removal in a future release. It is not yet
  removed, but calling it now logs an error to advise you of the future removal.
  Use [kumo.dns.configure_resolver](../reference/kumo.dns/configure_resolver.md)
  instead.  The only reason to consider using the `configure_unbound_resolver`
  was if you required DANE support, but the hickory resolver has been able to
  satisfy that requirement since version `2026.09.22-a276d4a8` and works more
  reliably in KumoMTA.

* Site-name generation now preserves complete hostname branches instead of
  combining labels independently. Distinct MX sets that previously collided
  now have separate site names and ready queues. For example, two real-world
  Zoho MX sets:

  ```text
  Set A: mx.zoho.com, mx2.zoho.com, mx3.zoho.eu
  Set B: mx.zoho.com, mx2.zoho.eu,  mx3.zoho.com

  Before (both): (mx|mx2|mx3).zoho.(com|eu)
  After A:       ((mx|mx2).zoho.com|mx3.zoho.eu)
  After B:       ((mx|mx3).zoho.com|mx2.zoho.eu)
  ```

  This affects the site names that you may observe in metrics and kcli command
  output.  It is recommended that you review whether you have hardcoded any
  assumptions about the site name in your monitoring/orchestration integration
  prior to upgrading.  We do not anticipate this affecting anyone in practice.
  See [Site Names](../reference/queues.md#site-names) for details.

* The HTTP injection API now bounds the number of concurrently processed
  requests (default `32768`), configurable via
  [kumo.set_httpinject_concurrency_limit](../reference/kumo/set_httpinject_concurrency_limit.md).
  Requests above the limit are rejected with a `503` response rather than
  queued. The new
  [httpinject_requests_in_flight](../reference/metrics/kumod/httpinject_requests_in_flight.md)
  gauge and
  [httpinject_requests_rejected_total](../reference/metrics/kumod/httpinject_requests_rejected_total.md)
  counter expose the current load and rejections. #631

* If you deliver with DANE, you **MUST** also enable the new global
  [kumo.dns.set_dane_enabled](../reference/kumo.dns/set_dane_enabled.md) option
  (default off) during `init`. Without it, a domain whose MX selection is not
  DNSSEC-secure, but has the same [site_name](../reference/queues.md#site-names)
  as another DNSSEC-secure domain introduces the possibility of a DANE downgrade.
  Enabling the option separates these queues and makes this safe.  If you have
  [enable_dane](../reference/kumo/make_egress_path/enable_dane.md) set but have
  not set the global option, we will generate TransientFailure records instead
  of delivering mail on that egress path to protect you from this misconfiguration.

* Passing a number with a fractional part, such as `1.5` or `'3.5'`, as an
  integer argument to a KumoMTA Lua function is now an error that reports the
  value as `out of range`. Previously the value was silently truncated toward
  zero. Numbers with no fractional part, such as `2.0`, are still accepted.
  This comes from our upgrade of the `mlua` Lua bindings to version 0.12. If
  your policy computes such a value, round it explicitly with `math.floor` or
  `math.ceil`. Integer fields in configuration tables already rejected
  fractional numbers, and now also accept numbers with no fractional part,
  such as `2.0`.

* A queue configuration with a zero
  [retry_interval](../reference/kumo/make_queue_config/retry_interval.md) or
  [max_retry_interval](../reference/kumo/make_queue_config/max_retry_interval.md)
  is now rejected as a configuration error when the queue config is loaded.
  Previously such a value was accepted and could hang or panic when loading
  the spool at startup.

* [kumo.memoize](../reference/kumo/memoize.md) caches created at file scope now
  run their population function on a separate task. A caller that is
  cancelled (an HTTP request handler whose client disconnected) no longer
  cancels the population function. That function is now cancelled if it runs
  for longer than `populate_timeout` (120 seconds by default). Previously it
  always ran to completion. If yours can take longer, raise
  `populate_timeout`, set `retry_on_populate_timeout = true`, or set the new
  `detached` option to `false` to restore the previous behavior. This also
  applies to the `shaping.lua` and `sources.lua` helpers. #602

## Other Changes and Enhancements

 * New [smtp_server_connection_closed](../reference/events/smtp_server_connection_closed.md)
   event, called once per ESMTP server session after the connection to the
   client has closed. It receives the connection metadata and a `reason`
   table whose `kind` field says why the session ended, such as `quit`,
   `peer_disconnected`, `timeout` or `rejected`. Its `code` and `response`
   fields hold the final reply sent to the client. You can use it to release
   per-connection state set up in
   [smtp_server_connection_accepted](../reference/events/smtp_server_connection_accepted.md),
   or to track why sessions close.

 * Queue Helper: `queue_module:setup_with_options` accepts new optional
   `resolve_provider_cache_capacity` (default `128`) and
   `resolve_provider_cache_ttl` (default `"1 minute"`) parameters that size
   the cache used to infer the `provider_name` for each destination domain.
   See
   [Setup Options](../userguide/configuration/queuemanagement.md#setup-options).

 * [kumo.make_egress_pool](../reference/kumo/make_egress_pool/index.md) accepts
   a new
   [selection_strategy](../reference/kumo/make_egress_pool/selection_strategy.md)
   parameter. Setting it to `StickyWeightedRoundRobin` records the source
   chosen for a message's first attempt and reuses that source for later
   attempts, as long as the source remains part of the pool. #670

 * Implicit TLS (SMTPS) is now supported on both the inbound and outbound SMTP
   paths.
   [kumo.start_esmtp_listener](../reference/kumo/start_esmtp_listener/index.md)
   accepts a [tls_mode](../reference/kumo/start_esmtp_listener/tls_mode.md)
   parameter, and
   [kumo.make_egress_path](../reference/kumo/make_egress_path/index.md) accepts
   a [tls_mode](../reference/kumo/make_egress_path/tls_mode.md) parameter, each
   selecting `StartTls` (the default) or `ImplicitTls`. #199 #200

 * New [kumo.string.psl_suffix_is_known](../reference/string/psl_suffix_is_known.md)
   and [kumo.string.psl_domain_is_known](../reference/string/psl_domain_is_known.md)
   report whether the resolved public suffix is explicitly listed in the Public
   Suffix List. Thanks to @umutondersu! #592

 * The SOCKS5 proxy listener now accepts a
   [max_connections](../reference/proxy/start_proxy_listener/max_connections.md)
   parameter (default `32768`) that bounds the number of concurrent client
   connections. Connections above the limit are closed immediately and counted
   by the new
   [proxy_connections_denied_total](../reference/metrics/proxy-server/proxy_connections_denied_total.md)
   metric.

 * New
   [smtp_auth_mechanisms](../reference/kumo/start_esmtp_listener/smtp_auth_mechanisms.md)
   option to configure which SMTP `AUTH` mechanisms are enabled.  We now also
   support the legacy `LOGIN` mechanism, which you can enable using this
   option. Thanks to @ewandennis! #694

 * You may now monitor the status of your log consumers via kumod metrics. For
   [configure_local_logs](../reference/kumo/configure_local_logs/index.md) and
   [kumo.jsonl.new_writer](../reference/kumo.jsonl/new_writer.md), the status of
   jsonl log segments is reported based on the checkpoint files maintained in
   the corresponding log directories. The new
   [log_consumer_segments_behind](../reference/metrics/kumod/log_consumer_segments_behind.md),
   [log_consumer_bytes_behind](../reference/metrics/kumod/log_consumer_bytes_behind.md),
   and
   [log_consumer_lag_seconds](../reference/metrics/kumod/log_consumer_lag_seconds.md)
   metrics expose this information.

 * The systemd unit now launches kumod directly as the `kumod` user, with
   `CAP_NET_BIND_SERVICE` granted ambiently, matching the configuration that
   kumod would establish for itself when spawned as root, but doing so without
   ever having full root privilege.  If you deploy your own unit file, add
   `User=kumod`, `Group=kumod`, `AmbientCapabilities=CAP_NET_BIND_SERVICE` and
   `CapabilityBoundingSet=CAP_NET_BIND_SERVICE` to adopt the same model.

 * The `log_hooks` helper
   [new_disposition_hook](../reference/kumo/configure_log_disposition_hook.md#using-the-log_hooks-helper)
   now accepts a `log_parameters` table and forwards it to
   [kumo.configure_log_disposition_hook](../reference/kumo/configure_log_disposition_hook.md),
   letting you set options such as `per_record` through the helper. #499 #500 #519 #520

 * [kumo.memoize](../reference/kumo/memoize.md) caches with `allow_stale_reads`
   now return an expired value immediately while one refresh runs, rather than
   making callers wait up to `populate_timeout` for it. A refresh that fails,
   or a detached refresh that times out, keeps the expired value rather than
   caching the error. With `allow_stale_shaping_data` set, the `shaping.lua`
   helper now refreshes each egress path config every `refresh_interval`
   rather than only when the config epoch changes.

 * New [kumo.serde.load_files](../reference/kumo.serde/load_files.md) efficiently
   reads and parses a list of JSON and TOML files in a single call.
   The `policy-extras.policy_utils` helper gained a matching `load_json_or_toml_files`.

 * The `sources.lua` helper now loads its source and pool definition files with
   one call to `kumo.serde.load_files` instead of one call per file.

 * The `sources.lua` helper's `setup` now accepts an optional second table of
   options that tune its data cache: `cache_ttl`,
   `sources_data_populate_timeout`, `allow_stale_sources_data` and
   `retry_sources_data_fetch_on_populate_timeout`, mirroring the options the
   `shaping.lua` helper already exposes.

 * New metrics:
   [thread_pool_global_queue_depth](../reference/metrics/kumod/thread_pool_global_queue_depth.md),
   [thread_pool_alive_tasks](../reference/metrics/kumod/thread_pool_alive_tasks.md),
   [thread_pool_busy_seconds](../reference/metrics/kumod/thread_pool_busy_seconds.md),
   [thread_pool_blocking_threads](../reference/metrics/kumod/thread_pool_blocking_threads.md),
   [thread_pool_idle_blocking_threads](../reference/metrics/kumod/thread_pool_idle_blocking_threads.md),
   [thread_pool_blocking_queue_depth](../reference/metrics/kumod/thread_pool_blocking_queue_depth.md)
   report the state of each thread pool, and
   [lruttl_populate_duration](../reference/metrics/kumod/lruttl_populate_duration.md)
   reports how long each cache population takes.

 * Improved [HTTP injection API](../reference/http/kumod/api_inject_v1_post.md)
   performance for `content` fields and headers that are effectively static.
   Previously these would round-trip through the template engine, but now we
   recognize that we can precompile them once for the whole request and skip
   the engine overhead.  In a microbenchmark of expanding a marker-free value,
   this is 50-100x faster than routing it through the engine, depending on the
   template dialect. The benefit scales with the number of static fields and
   recipients in a batch injection. Thanks to @shivamgoel1009! #620

 * Further improved [HTTP injection API](../reference/http/kumod/api_inject_v1_post.md)
   performance for the `content` fields and headers that do vary per recipient.
   Previously the substitution context was re-serialized into the template
   engine's native form for every field expanded, but now we convert it once
   per recipient and render every field against that prepared context. In a
   microbenchmark this expands fields roughly 2-3x faster with the Jinja
   dialect and 3-5x faster with Handlebars.

 * Handlebars templates no longer copy the substitution context a second time
   when converting it into the engine's native form. This benefits the
   [HTTP injection API](../reference/http/kumod/api_inject_v1_post.md) with
   `"template_dialect": "Handlebars"`, as well as any other Handlebars
   template expansion. In a microbenchmark this expands Handlebars templates
   roughly 1.3-1.7x faster with a handful of substitution values, and roughly
   2x faster with a large, nested substitution context.
   Thanks to @akshitsethi0023! #637

 * The [HTTP injection API](../reference/http/kumod/api_inject_v1_post.md) now
   caches compiled templates across requests. A `content` field or header
   whose text was seen in an earlier request is reused from the cache instead
   of being compiled again. The win is largest for the `Handlebars` dialect,
   whose compiler is far slower than its renderer. Jinja compiles quickly
   enough that the gain there is modest. The cache is named
   `compiled_templates` and its capacity can be tuned with
   [kumo.set_lruttl_cache_capacity](../reference/kumo/set_lruttl_cache_capacity.md).
   A capacity of zero turns the cache off.
   Thanks to @akshitsethi0023! #638

 * Traffic shaping automation rules in a `provider` block can now set a
   configuration override scoped to the whole provider, the triggering
   `site_name`, or just the triggering domain:
    * [`SetProviderConfig`](../reference/kumo.shaping/load.md#traffic-shaping-automation-rules)
      (new) scopes the override to the whole provider, covering every
      `site_name` matched by the provider.
    * `SetConfig` now applies the override to the triggering domain's
      `site_name` (`mx_rollup=true`). It previously behaved like `SetDomainConfig`.
    * `SetDomainConfig` applies the override only to the triggering domain
      (`mx_rollup=false`).

 * The `queue.lua` helper loads a large `queues.toml` much faster. With
   2000 domain entries the load went from roughly 300ms to under 50ms, and
   resolving the configuration for a new scheduled queue from roughly 240us
   to roughly 10us.

## Fixes

 * When
   [kumo.suspend_delivery_when_spool_unhealthy](../reference/kumo/suspend_delivery_when_spool_unhealthy.md)
   suspended delivery because the local spool was unhealthy, messages in the
   ready queue were erroneously considered to be immediately eligible for retry
   and rapidly incremented the retry counter. This could cause an overflow
   leading to a panic, or prematurely attempt to expire the message from spool.
   The expiration attempt would fail but leave the system believing that it had
   succeeded. `kumo.suspend_delivery_when_spool_unhealthy(false)` was the
   mitigation. This is now fixed: suspending a message for an unhealthy spool
   no longer counts as a delivery attempt or advances its retry backoff.

 * The [AAA accounting log](../reference/kumo.aaa/configure_acct_log.md)
   didn't finalize its active segment on shutdown, resulting in incomplete
   writes unless you had set `max_segment_duration` to a relatively short value.

 * The `max_file_size` option of
   [kumo.aaa.configure_acct_log](../reference/kumo.aaa/configure_acct_log.md)
   had no effect. It now rotates the accounting log as documented.

 * A graceful shutdown could hang indefinitely, logging
   `Still waiting for 1 pending activities... Queue Manager Meta Maintainer`
   until the process was killed. This was most likely to occur when stopping
   while messages were being sent to a rate-limited destination. #654

 * With DNSSEC validation enabled, the hickory resolver backend could
   misclassify unsigned zones as DNSSEC-bogus and prevent delivery to the
   affected domains, due to an upstream hickory bug
   <https://github.com/hickory-dns/hickory-dns/issues/3974>. We now build
   against hickory `0.26.4`, which contains the fix. If you are a user of KumoMTA
   release `2026.09.22-a276d4a8` or `2026.09.29-b90d8bc1` you can switch to
   [kumo.dns.configure_unbound_resolver](../reference/kumo.dns/configure_unbound_resolver.md)
   in the meantime.  You only need to consider this if you require DNSSEC
   validation to be enabled (such as for DANE support).  Most users are unaffected.

 * A destination's published MTA-STS or DANE policy can no longer lower the
   [enable_tls](../reference/kumo/make_egress_path/enable_tls.md) configured for
   an egress path. Previously an MTA-STS `testing` policy replaced the
   configured value with `OpportunisticInsecure`, and DANE `TLSA` records that
   were present but unusable replaced it with `RequiredInsecure`. Both dropped
   certificate verification that the configured value required. The `testing`
   case also made STARTTLS optional. A published policy now only raises the
   effective posture, and a `testing` policy has no effect on it. Thanks to
   @terrorobe! #616

 * MTA-STS: When several domains share a ready queue (they resolve to the same
   MX hosts), a message is no longer delivered over a cleartext connection that
   another of those domains established, if the domain that message is
   addressed to publishes an MTA-STS enforce policy. Such a message is now
   deferred and logs a TransientFailure record with additional information,
   rather than being sent without TLS. An unexpired cached policy also now
   stays in force when the domain's MX or policy lookups fail. Thanks to
   @terrorobe! #674

 * DANE: new
   [kumo.dns.set_dane_enabled](../reference/kumo.dns/set_dane_enabled.md)
   (default off). When enabled, a domain that is not DNSSEC-secure but shares
   mail exchangers that publish DANE `TLSA` records with a DNSSEC-secure
   domain gets a `[dane-insecure]`-prefixed *site_name*, keeping it in a
   separate ready queue from that domain.

 * `AUTH PLAIN` credentials are now redacted from both inbound rejection logs
   and outbound delivery failure records, replaced with `[REDACTED]` in all log
   and diagnostic output. Thanks to @terrorobe! #636

 * DKIM relaxed body canonicalization now reduces an empty body, or a body
   consisting only of empty or whitespace-only lines, to zero octets as required
   by RFC 6376 section 3.4.4. Previously it retained a CRLF, producing a body
   hash that disagreed with verifiers such as Gmail and causing otherwise-valid
   signatures to fail. Thanks to @bjarn! #575

 * SMTP and SOCKS5 proxy listeners no longer stop serving when `accept` returns
   an error. Previously a transient error such as file-descriptor exhaustion
   (`EMFILE`/`ENFILE`) propagated out of the accept loop and permanently halted
   the listener while the process kept running. Because the process itself
   stayed up, a supervisor such as systemd's `Restart=always` saw a healthy
   process and would not restart it, leaving only a manual service restart to
   recover the listener. The listeners now log and continue, pausing briefly on
   resource-exhaustion errors to avoid spinning.

 * When started as root with `--user`, kumod now sets the real, effective and
   saved user and group ids to the target user, rather than lowering only the
   effective user id. Previously the real and saved ids remained `0`, which
   could potentially allow code running inside kumod to call `setresuid(0,0,0)`
   and regain full root privilege.  No such code exists in kumod itself, but
   it presented a potential avenue for an attacker, if they could contrive
   for kumod to execute arbitrary code through some other vulerability.
   No remote code execution vulnerabilities are known to exist.
   kumod now retains only `CAP_NET_BIND_SERVICE`, which it needs to bind
   privileged ports.

 * [kumo.generate_rfc3464_message](../reference/kumo/generate_rfc3464_message.md)
   no longer fails to produce a bounce when the original message has 8-bit
   headers or body. The returned copy of the original is encoded to keep the
   report 7-bit clean, and downgrades to just the headers, or is omitted, when
   its content cannot be represented that way.

 * The [mail_auth](../reference/policy-extras.mail_auth/index.md) iprev check now
   follows at most 10 of the connecting IP's PTR names with forward A/AAAA
   lookups, as required by RFC 8601 section 3. Previously it followed every
   name, letting the owner of the reverse zone drive an unbounded number of DNS
   lookups per connection. #623

 * The SMTP connection plan built for a delivery attempt is now bounded by two
   new [make_egress_path](../reference/kumo/make_egress_path/index.md) options,
   [max_mx_addresses_per_host](../reference/kumo/make_egress_path/max_mx_addresses_per_host.md)
   (default `10`) and
   [max_mx_plan_size](../reference/kumo/make_egress_path/max_mx_plan_size.md)
   (default `50`). Previously MX resolution retained every address of every MX
   host with no cap, which meant that the connection plan could be arbitrarily
   large. #622

 * Fixed a DANE downgrade that could occur when an A or AAAA lookup returned a
   bogus (DNSSEC validation failure) result. Such a result now defers delivery
   rather than being treated as ordinary unsigned addresses. #612

 * Fixed the handling of a failed MX lookup on the deprecated unbound resolver
   backend.  A DNS *failure* response (SERVFAIL, REFUSED, or any other
   non-NXDOMAIN failure RCODE) is now classified as a temporary error instead,
   and it no longer qualifies for the implicit `MX->A` fallback and is treated
   as an ordinary failed lookup, as RFC 5321 section 5.1 requires.  The default
   hickory backend already reports these failures as errors and its behavior is
   unchanged. #629

 * A DNSSEC-bogus MX answer (one that failed DNSSEC validation) is no longer
   used to route mail. The MX lookup now treats a bogus result as a temporary
   error and defers, rather than using forged or tampered MX hosts as an
   ordinary unsigned MX set, as RFC 7672 section 2.1.1 requires. This is the MX
   counterpart of the A/AAAA bogus fix above (#612). It applies both to the
   deprecated unbound backend and to a hickory backend that has been
   explicitly configured to perform DNSSEC validation (`validate = true`)
   against an upstream that does not validate (a validating upstream returns a
   SERVFAIL for bogus data, which hickory handles as an error). #629

 * A dual-stack address lookup where one family (A or AAAA) failed while the
   other succeeded no longer holds the partial result for the surviving
   family's full TTL, which could be up to a day. We now use the negative-cache
   TTL (60 seconds) to ensure that we will re-attempt the failed address family
   in a more reasonable time frame.  NXDOMAIN and NODATA answers are not
   failures and keep their normal TTL. #630

 * An explicit [mx_list](../reference/kumo/make_queue_config/protocol.md) with
   multiple entries would error out of the SMTP dispatcher setup if one of the
   entries failed to resolve, instead of continuing with a partial list of
   hosts. This could prevent delivery to that destination for as long as the
   entry failed to resolve, without a clear log of the reason. We now continue
   with whatever resolved in the partial success case, and include the failed
   DNS lookup results in the TransientFailure log record that we produce if they
   all fail. #628

 * Reduced lua context creation overhead in scheduled queue config refreshes,
   egress source and pool loading and `kumo.secrets` loading
   by reusing the cached context. Thanks to @edgarsendernet! #632

 * Improved performance of Lua context destruction by processing on a dedicated
   thread. This reduces contention especially when a config epoch is bumped.

 * The
   [message_data_resident_count](../reference/metrics/kumod/message_data_resident_count.md)
   metric could drift away from the true number of messages holding their body
   in memory: constructing a message with an empty body leaked the count
   upward, while messages received via node-to-node transfer were never counted
   and drove it downward (potentially negative).  The count is now bound to the
   lifetime of the resident body, which keeps it accurate in both directions.
   Thanks to @kayozaki! #588

 * KumoMTA no longer continues in cleartext after a failed STARTTLS handshake,
   on either the outbound or the inbound SMTP path. Thanks to @terrorobe for
   reporting and analyzing this in #615!

   On the outbound path, a failed handshake with
   [enable_tls](../reference/kumo/make_egress_path/enable_tls.md) set to
   `Opportunistic` or `OpportunisticInsecure` now fails the connection attempt
   rather than continuing the session in cleartext. Delivery behavior is
   unchanged; only the logged text for such a failure changes, from:

   ```text
   mx.example.com/192.0.2.1:25: EHLO after OpportunisticInsecure STARTTLS handshake status: failed: <tls error>
   ```

   to:

   ```text
   TLS handshake with ResolvedAddress { name: "mx.example.com", addr: 192.0.2.1, is_secure: false }:25 failed: <tls error>
   ```

   On the inbound SMTP listener, a failed STARTTLS handshake now drops the
   connection instead of continuing to read commands in cleartext.

 * RFC3464 parsing now correctly recognizes the RFC822 address type case
   insensitively and handles extraneous spaces in the `Original-Recipient`
   and `Final-Recipient` portions of the DSN. Thanks to @Harshjha3006! #640

 * smtp_dispatcher: now correctly clears the reported `tls_info` when establishing
   a fallback connection.

 * xfer: a message moved into an xfer queue could be expired, retried in a
   tight loop, or panic the process, depending on how many delivery attempts it
   had already made. Thanks to @edgarsendernet! #644

 * A per-message expiration set via
   [msg:set_scheduling](../reference/message/set_scheduling.md), or set on a
   message before it was transferred to another node, was not always honored,
   so a message could be delivered after its expiration. This is now fixed. #671

 * `queue.lua`: a known queue option with an invalid value, such as
   `max_age = 'bogus'` in a `[queue.'domain']` block, was silently treated as
   a tenant named `max_age` and the setting was discarded. It is now reported
   as a configuration error when the file is loaded.

 * Reading a [kumo.domain_map](../reference/kumo.domain_map/new.md),
   [kumo.cidr.make_map](../reference/kumo.cidr/make_map.md) or
   [kumo.regex_set_map](../reference/kumo.regex_set_map/new.md) value back
   out of a [kumo.memoize](../reference/kumo/memoize.md) cache copied the
   whole map on every access, an O(N) cost in the number of entries. It is now
   an O(1) reference count increment. The `queue.lua` helper reads its
   compiled `queues.toml` domain map from such a cache for every received
   message. In practical terms, that meant that the maximum ingress rate
   possible would fall as the size of `queues.toml` increased.

 * A filter function passed to
   [kumo.jsonl.new_tailer](../reference/kumo.jsonl/new_tailer.md) or
   [kumo.jsonl.new_multi_tailer](../reference/kumo.jsonl/new_multi_tailer.md)
   failed with `attempt to yield across a C-call boundary` if it called an
   async function, such as a [kumo.memoize](../reference/kumo/memoize.md)
   cached function that needed to populate its value, or `kumo.time.sleep`.
   Filters are now invoked asynchronously, and calling these functions from a
   filter now works.

 * A [retry_interval](../reference/kumo/make_queue_config/retry_interval.md) or
   [max_retry_interval](../reference/kumo/make_queue_config/max_retry_interval.md)
   of less than one second was treated as zero, and now backs off as
   configured. Loading the spool at startup could hang or panic for a message
   old enough to have had more than 65535 retry attempts, which a short
   `max_retry_interval` makes possible. The attempt count now saturates.
