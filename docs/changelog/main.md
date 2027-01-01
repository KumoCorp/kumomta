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

 * New `source_address` option for
   [kumo.http.build_client](../reference/kumo.http/build_client.md) to bind
   outgoing HTTP connections to a specific local IP address.

 * Outbound SMTP connections that use OpenSSL, either through
   [tls_prefer_openssl](../reference/kumo/make_egress_path/tls_prefer_openssl.md)
   or because the destination publishes DANE TLSA records, now share a cached
   TLS context. Previously a new context was built for every connection, which
   loaded the system certificate store each time. The cache is named
   `openssl_connector` and its capacity can be tuned with
   [kumo.set_lruttl_cache_capacity](../reference/kumo/set_lruttl_cache_capacity.md).
   Thanks to @bjarn! #726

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

 * Shaping: when the same `[provider."name"]` block appeared in more than one
   shaping file, a
   [provider_max_message_rate](../userguide/trafficshaping/rollups.md) set in a
   later file was silently ignored. So a site's shaping file could not add or
   change the rate for a provider already defined in the default or community
   file. With `replace_base = true`, the rate from the earlier file was kept
   instead of being discarded with the rest of its settings. The rate is now
   merged in the same way as `provider_connection_limit`.
