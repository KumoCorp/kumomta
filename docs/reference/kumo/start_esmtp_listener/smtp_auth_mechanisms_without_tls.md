# smtp_auth_mechanisms_without_tls

{{since('dev')}}

!!! danger
    Credentials are sent in cleartext. Apply this ONLY in a `peer` block
    for networks that you trust, and work to secure those clients rather
    than deploy an insecure authentication method.

Lists the SASL mechanisms that the listener advertises and accepts before TLS
is active. The default is `{}`, which requires TLS for every mechanism.

A mechanism is only offered without TLS when it is also enabled by
[smtp_auth_mechanisms](smtp_auth_mechanisms.md). Mechanisms that are enabled
but not listed here still require TLS, and are refused with a `524` reply on
an unencrypted session. Listing a mechanism more than once is a configuration
error.

```lua
kumo.start_esmtp_listener {
  listen = '0.0.0.0:25',
  peer = {
    ['10.0.0.0/8'] = {
      smtp_auth_mechanisms_without_tls = { 'PLAIN' },
    },
  },
}
```
