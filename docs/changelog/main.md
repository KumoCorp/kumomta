# Unreleased Changes in The Mainline

## Breaking Changes

## Other Changes and Enhancements

 * New
   [smtp_auth_mechanisms_without_tls](../reference/kumo/start_esmtp_listener/smtp_auth_mechanisms_without_tls.md)
   listener option to accept the listed SMTP `AUTH` mechanisms before TLS.

## Fixes

 * The community shaping rules for Gmail were attached to a `gmail`
   provider that has no `match` rules, so they never applied. They are now
   attached to the `google` provider defined in `policy-extras/shaping.toml`.
   **Note**: This will cause rules in the community shaping file to fire that
   did not fire previously.

 * `queue.lua`: queue options such as `max_age` placed in a
   `[tenant.'name'.campaigns.'campaign']` block were accepted but never
   applied. Only `overall_max_message_rate` was read from that position.
   They now apply to that tenant and campaign for every destination domain,
   taking precedence over the tenant's settings and below any
   `[queue.'domain'.'tenant']` block. #582

 * tsa-daemon: `trigger = {Threshold="N/period"}` counted events over the
   `duration` of the rule rather than over `period`. **Note**: automation
   rules, including those in the community shaping file, where the two differ
   will now trigger more or less often than they did previously.
   Thanks to @bjarn! #736
