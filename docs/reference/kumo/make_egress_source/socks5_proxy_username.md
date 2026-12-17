# socks5_proxy_username

Optional string. Set this and [`socks5_proxy_password`](socks5_proxy_password.md) to offer SOCKS5 username/password authentication (RFC 1929). If either is unset, the sender offers only the no-authentication method.

Even with both fields set, the proxy can select the no-authentication method. To require credentials on a KumoProxy listener, set [`require_auth`](../../proxy/start_proxy_listener/require_auth.md).
