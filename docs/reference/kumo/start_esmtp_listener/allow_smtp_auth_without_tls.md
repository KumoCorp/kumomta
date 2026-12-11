# allow_smtp_auth_without_tls

{{since('dev')}}

!!! danger
    Credentials are sent in cleartext. Apply this ONLY in a `peer` block
    for networks that you trust.

When set to `true`, the listener advertises and accepts SMTP `AUTH` before
TLS is active. The default is `false`.

```lua
kumo.start_esmtp_listener {
  listen = '0.0.0.0:25',
  peer = {
    ['10.0.0.0/8'] = {
      allow_smtp_auth_without_tls = true,
    },
  },
}
```
