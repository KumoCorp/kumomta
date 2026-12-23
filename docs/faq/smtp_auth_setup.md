---
description: "Set up SMTP AUTH for injection with smtp_server_auth_plain — use AUTH PLAIN, TLS required by default, and why trusted hosts skip authentication."
---

# How Do I Set Up SMTP AUTH for Injection?

To accept authenticated injection, implement the `smtp_server_auth_plain` event:

```lua
-- Use this to lookup and confirm a user/password credential
kumo.on('smtp_server_auth_plain', function(authz, authc, password, conn_meta)
  -- This is just an example of how to populate the return value,
  -- not a recommended way to handle passwords in production!
  -- In particular, it is an absolutely terrible idea to hard code
  -- a password here in plain text!
  local password_database = {
    ['daniel'] = 'tiger',
  }
  if password == '' then
    return false
  end
  return password_database[authc] == password
end)
```

Three things to watch for:

## Use AUTH PLAIN

KumoMTA uses AUTH PLAIN by default. `AUTH LOGIN` is a deprecated legacy mechanism and should be avoided. It is disabled unless it is listed in [smtp_auth_mechanisms](../reference/kumo/start_esmtp_listener/smtp_auth_mechanisms.md).

## TLS is required for AUTH by default

By default, a TLS-protected connection (after STARTTLS) is required for
authentication to be offered and accepted. KumoMTA will not accept `AUTH PLAIN`
credentials over a cleartext connection, because they are only base64-encoded.
If you see no auth attempts at all, confirm the client is negotiating STARTTLS
first.

For trusted networks you can permit specific mechanisms without TLS by listing
them in
[smtp_auth_mechanisms_without_tls](../reference/kumo/start_esmtp_listener/smtp_auth_mechanisms_without_tls.md),
but you should work to secure those clients rather than deploy an insecure
authentication method.

## Trusted hosts skip authentication

The auth handler is not called for peers already permitted by `trusted_hosts` and `relay_hosts`. Do not add the IP of an authenticating client to `relay_hosts` — if you do, it is treated as trusted and never prompted to authenticate.

!!! note
    `require_authz` binds a user to a **tenant name**, not to a sending domain. If you need to enforce that an authenticated user may only send from a particular domain, add that check in Lua at reception.

## See also

* [Checking Inbound SMTP Authentication](../userguide/policy/inbound_auth.md)
* [smtp_server_auth_plain](../reference/events/smtp_server_auth_plain.md)
* [Why is KumoMTA Accepting Connections From Systems Not Listed in relay_hosts?](non_relay_hosts.md)
