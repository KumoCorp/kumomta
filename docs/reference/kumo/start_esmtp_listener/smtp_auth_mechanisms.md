# smtp_auth_mechanisms

{{since('2026.12.14-73ab3827')}}

The list of SASL mechanisms that this listener accepts for SMTP `AUTH`.  The
default is `{ "PLAIN" }`.

The listener advertises the mechanisms in the `EHLO` response in the order
listed, and rejects an `AUTH` command for any mechanism that is not in the
list with a `504` reply.  Setting the list to `{}` turns off SMTP `AUTH` for
the listener entirely.  Listing a mechanism more than once is a configuration
error.

The session must be encrypted before a mechanism is advertised or accepted,
unless it is listed in
[smtp_auth_mechanisms_without_tls](smtp_auth_mechanisms_without_tls.md), but
you should work to secure those clients. See [tls_mode](tls_mode.md).

|Mechanism|Validated by|Notes|
|---------|------------|-----|
|`"PLAIN"`|[smtp_server_auth_plain](../../events/smtp_server_auth_plain.md)||
|`"LOGIN"`|[smtp_server_auth_plain](../../events/smtp_server_auth_plain.md)|A legacy mechanism that should be avoided|

```lua
kumo.start_esmtp_listener {
  listen = '0.0.0.0:587',
  smtp_auth_mechanisms = { 'PLAIN', 'LOGIN' },
}
```

This option can also be set inside a [peer](peer.md) or [via](via.md) block, to
enable `LOGIN` only for specific clients:

```lua
kumo.start_esmtp_listener {
  listen = '0.0.0.0:587',
  peer = {
    ['192.168.1.0/24'] = {
      smtp_auth_mechanisms = { 'PLAIN', 'LOGIN' },
    },
  },
}
```
