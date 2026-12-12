# socks5_proxy_password

Optional [KeySource](../../keysource.md) used with [`socks5_proxy_username`](socks5_proxy_username.md). To load the password from a file, pass its path as a string. The file contents are used verbatim, including any trailing newline.

On an untrusted network, use [`socks5_proxy_tls = 'Required'`](socks5_proxy_tls.md) to verify the proxy before sending credentials. That page includes an example using a password file.
