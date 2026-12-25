# socks5_proxy_tls

{{since('dev')}}

Controls the connection to the [SOCKS5 proxy](socks5_proxy_server.md), independently of SMTP TLS to the recipient's MX.

| Value | Behavior |
|-------|----------|
| `Disabled` (default) | Use plain TCP. SOCKS5 does not encrypt the password. |
| `Required` | Require TLS and verify the proxy's certificate chain against the sender's system trust store and its identity against the configured proxy hostname or IP address. |
| `RequiredInsecure` | Require TLS without verifying the certificate chain or hostname. This encrypts the connection but does not authenticate the proxy; an impersonator could receive the SOCKS5 password and traffic. |

Both required modes finish the TLS handshake before sending the SOCKS5 greeting or credentials. Neither retries in plaintext.

This example also offers password authentication. Omit [`socks5_proxy_username`](socks5_proxy_username.md) and [`socks5_proxy_password`](socks5_proxy_password.md) to use TLS without credentials if the proxy allows it.

```lua
kumo.make_egress_source {
  name = 'proxied',
  socks5_proxy_server = 'proxy.example.com:1080',
  socks5_proxy_source_address = '192.0.2.10',
  socks5_proxy_tls = 'Required',
  socks5_proxy_username = 'sender',
  socks5_proxy_password = '/etc/kumomta/proxy-password',
}
```

For KumoProxy, set [`use_tls`](../../proxy/start_proxy_listener/use_tls.md) on the listener. For `Required`, supply a certificate and private key for the name or IP that senders use. Set [`require_auth`](../../proxy/start_proxy_listener/require_auth.md) on the listener to require SOCKS5 password authentication.
