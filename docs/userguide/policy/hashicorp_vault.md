---
description: Use HashiCorp Vault with KumoMTA to securely store DKIM signing keys and secrets outside your policy code, loading them dynamically at runtime.
---

# Using HashiCorp Vault

## Introduction

[HashiCorp Vault](https://developer.hashicorp.com/vault) is a secure storage tool for maintaining a centralized and secure store of passwords, certificates and other secrets. Vault is only one of the ways you can store secrets outside of your running code, but it is very popular and KumoMTA has [native integration](https://docs.kumomta.com/reference/keysource/?h=hashi#hashicorp-vault).

Vault helps you keep passwords and other secrets separated from running code to help reduce the possibility of security leaks such as accidentally saving your API key in a GitHub repo.

## Configuring KumoMTA to use HashiCorp Vault

Choose token authentication or [AWS IAM authentication](#using-an-aws-identity).
Both use the same [Vault KeySource](../../reference/keysource.md#hashicorp-vault)
to read KV v2 secrets.

### Using a Vault token

The following example loads a DKIM signing key from Vault. Keep the Vault
address and token in environment variables accessible to KumoMTA. On systems
using systemd, you can set these in the service unit.

```lua
local vault_signer = kumo.dkim.rsa_sha256_signer {
  key = {
    vault_mount = 'secret',
    vault_path = 'dkim/' .. msg:from_header().domain,
    -- Optional: specify a custom key name (defaults to "key")
    -- vault_key = "private_key"
    -- vault_address = "http://127.0.0.1:8200"
    -- vault_token = "hvs.TOKENTOKENTOKEN"
  },
}
```

To modify the systemd service file, use the built in edit command in systemctl. The [man page is here](https://man7.org/linux/man-pages/man1/systemctl.1.html), but DigitalOcean has an excellent [tutorial](https://www.digitalocean.com/community/tutorials/how-to-use-systemctl-to-manage-systemd-services-and-units) that explains it in plain English.

The short version is that you can use `systemctl edit` to edit the file and add "Environment" values under the `[Service]` section so that those values will be available when the system service daemon starts KumoMTA. The example below modified the FULL service config. The `--full` option can be removed to modify a snippet instead of the full config.

```bash
sudo systemctl edit --full kumomta.service
```

You should disregard everything except the `[Service]` section.
At the bottom of that section, add 2 lines:

```txt
Environment=VAULT_ADDR='http://<YOUR_SERVER_LOCATION>:8200'
Environment=VAULT_TOKEN='<YOUR_ACCESS_TOKEN>'
```

When done, it should look something like this:

```txt
[Unit]
Description=KumoMTA SMTP service
After=syslog.target network.target
Conflicts=sendmail.service exim.service postfix.service

[Service]
Type=simple
Restart=always
ExecStart=/opt/kumomta/sbin/kumod --policy /opt/kumomta/etc/policy/init.lua --user kumod
User=kumod
Group=kumod
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
# Allow sufficient time to wrap up in-flight tasks and safely
# write out pending data
TimeoutStopSec=300
Environment=VAULT_ADDR='http://127.0.0.1:8200'
Environment=VAULT_TOKEN='SAMPLE-TOKEN'

[Install]
WantedBy=multi-user.target
```

Save the file, then reload with the `sudo systemctl daemon-reload` command.

### Using an AWS identity

{{since('dev')}}

If the host or container has an AWS identity, KumoMTA can obtain a Vault
token for it automatically.

1. Enable [Vault's AWS auth method](https://developer.hashicorp.com/vault/docs/auth/aws)
   and bind a Vault role to the workload's IAM principal. Grant its policy
   read access to the required KV v2 paths, such as `secret/data/dkim/*`.
2. Make the AWS credentials available to the account running `kumod`.
   The [AWS SDK for Rust](https://docs.aws.amazon.com/sdk-for-rust/latest/dg/credproviders.html)
   checks environment credentials, shared AWS profiles, web identity,
   container credentials and EC2 instance metadata. Profiles using IAM
   Identity Center or `credential_process` are unsupported. For web identity, set
   `AWS_ROLE_ARN` and `AWS_WEB_IDENTITY_TOKEN_FILE` and ensure that `kumod`
   can read the projected token file.
3. Set `VAULT_ADDR` to the trusted Vault URL and configure the signer with
   the Vault role from step 1. The SDK resolves the AWS identity separately.

For example, to sign mail for `example.org` with a private key stored in
the `key` field of `secret/dkim/example.org`, create the signer in your
signing policy.

```lua
local vault_signer = kumo.dkim.rsa_sha256_signer {
  domain = 'example.org',
  selector = 'default',
  headers = { 'From', 'To', 'Subject' },
  key = {
    vault_mount = 'secret',
    vault_path = 'dkim/example.org',
    vault_auth = {
      method = 'aws_iam',
      role = 'dkim-reader',
    },
  },
}
```

KumoMTA signs an STS `GetCallerIdentity` request and sends it to Vault for
verification. Use TLS and configure a signed server ID to bind the login to
your Vault deployment. See the [IAM options](../../reference/keysource.md#aws-iam-authentication)
for custom auth mounts, server IDs and regional STS endpoints.

## Storing secrets for later use

There are a number of ways to store secrets, and the method depends on how the vault was created. If configured via the Vault CLI, then a V2 password can be stored as follows:

```bash
vault kv put -mount=secret dkim/example.org key=@example-private-dkim-key.pem
```

It is important to ensure you are storing Version-2 secrets with a "key=<value>" format. In the preceding example, the `key` points to a filename `example-private-dkim-key.pem`.

## Using Custom Key Names
{{since('2025.10.06-5ec871ab')}}
By default, KumoMTA looks for a field named `key` in your vault secret. If you want to use a different field name, you can specify it with the `vault_key` parameter:

```lua
local vault_signer = kumo.dkim.rsa_sha256_signer {
  key = {
    vault_mount = 'secret',
    vault_path = 'dkim/' .. msg:from_header().domain,
    vault_key = 'private_key', -- Look for 'private_key' instead of 'key'
  },
}
```

And store it in vault like this:

```bash
vault kv put -mount=secret dkim/example.org private_key=@example-private-dkim-key.pem
```

This is particularly useful when you have multiple keys stored in the same vault secret or when your vault secrets follow a different naming convention.

## Ways to Use Vault With KumoMTA

Vault has a number of advantages over statically storing secrets. Aside from the obvious security benefits of not exposing your passwords and security keys in your code, it also allows you to _physically_ separate the information. One key use case is storing the vault server in a private network while the KumoMTA instances are deployed around the world or in public colocation or cloud services. If a remote server is compromised, the local vault server can be secured to prevent data leakage.

Another advantage is being able to dynamically load keys on demand. This can be very helpful with DKIM key rotation. With the keys stored within the vault, they can be loaded as-needed when messages pass through the server that need a particular key:

```lua
local vault_signer = kumo.dkim.rsa_sha256_signer {
  key = {
    vault_mount = 'secret',
    vault_path = 'dkim/' .. msg:from_header().domain,
  },
}
```
