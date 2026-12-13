use crate::kumod::{DaemonWithMaildir, DaemonWithMaildirOptions, MailGenParams};
use crate::kumoproxy::{ProxyArgs, ProxyDaemon};
use anyhow::Context;
use kumo_log_types::RecordType::{Delivery, TransientFailure};
use std::time::Duration;

/// Helper struct for end-to-end proxy tests
/// Spawns: source kumod -> proxy -> sink kumod
struct DaemonWithProxy {
    kumod: DaemonWithMaildir,
    proxy: ProxyDaemon,
}

impl DaemonWithProxy {
    async fn spawn(
        proxy_args: ProxyArgs,
        kumod_env: Vec<(String, String)>,
    ) -> anyhow::Result<Self> {
        Self::spawn_with_policy("source_with_proxy.lua", proxy_args, kumod_env).await
    }

    async fn spawn_with_policy(
        policy_file: &str,
        proxy_args: ProxyArgs,
        kumod_env: Vec<(String, String)>,
    ) -> anyhow::Result<Self> {
        let proxy = ProxyDaemon::spawn(proxy_args)
            .await
            .context("ProxyDaemon::spawn")?;

        let proxy_addr = proxy
            .listeners
            .get("proxy_tls")
            .or_else(|| proxy.listeners.get("proxy"))
            .context("no SOCKS5 listener")?;

        let mut options = DaemonWithMaildirOptions::new()
            .policy_file(policy_file)
            .env("KUMO_PROXY_SERVER_ADDRESS", proxy_addr.to_string());

        // Add any additional environment variables
        for (key, value) in kumod_env {
            options = options.env(key, value);
        }

        let kumod = options
            .start()
            .await
            .context("DaemonWithMaildirOptions::start")?;

        Ok(Self { kumod, proxy })
    }

    async fn stop(&mut self) -> anyhow::Result<()> {
        self.kumod.stop_both().await.context("stop kumod")?;
        self.proxy.stop().await.context("stop proxy")?;
        Ok(())
    }
}

// =============================================================================
// Test 1: Legacy mode still works without any visible change to existing users
// =============================================================================

#[tokio::test]
async fn proxy_legacy_mode() -> anyhow::Result<()> {
    let mut daemon = ProxyDaemon::spawn(ProxyArgs {
        proxy_config: None,
        env: vec![],
    })
    .await?;

    // Verify we got a listener
    let addr = daemon.listener("proxy");
    assert!(addr.port() > 0);

    daemon.stop().await?;
    Ok(())
}

// =============================================================================
// Test 2: Proxy server starts with Lua config (--proxy-config works)
// =============================================================================

#[tokio::test]
async fn proxy_with_lua_config() -> anyhow::Result<()> {
    let mut daemon = ProxyDaemon::spawn(ProxyArgs {
        proxy_config: Some("proxy_with_auth.lua".to_string()),
        env: vec![],
    })
    .await?;

    let addr = daemon.listener("proxy");
    assert!(addr.port() > 0);

    daemon.stop().await?;
    Ok(())
}

// =============================================================================
// Test 3: End-to-end test with source -> proxy -> sink (no auth)
// =============================================================================

#[tokio::test]
async fn proxy_end_to_end_noauth() -> anyhow::Result<()> {
    let mut daemon = DaemonWithProxy::spawn(
        ProxyArgs {
            proxy_config: Some("proxy_with_auth.lua".to_string()),
            env: vec![],
        },
        vec![],
    )
    .await
    .context("DaemonWithProxy::spawn")?;

    eprintln!("sending message through proxy");
    let mut client = daemon
        .kumod
        .smtp_client()
        .await
        .context("make smtp_client")?;

    let response = MailGenParams::default()
        .send(&mut client)
        .await
        .context("send message")?;

    eprintln!("response: {response:?}");
    anyhow::ensure!(response.code == 250, "expected 250, got {}", response.code);

    // Wait for delivery
    daemon
        .kumod
        .wait_for_maildir_count(1, Duration::from_secs(50))
        .await;

    daemon.stop().await?;
    Ok(())
}

// =============================================================================
// Test 4: End-to-end test with authentication (positive case - valid creds)
// =============================================================================

#[tokio::test]
async fn proxy_end_to_end_auth_positive() -> anyhow::Result<()> {
    let mut daemon = DaemonWithProxy::spawn(
        ProxyArgs {
            proxy_config: Some("proxy_with_auth.lua".to_string()),
            env: vec![
                ("KUMO_PROXY_REQUIRE_AUTH".to_string(), "true".to_string()),
                (
                    "KUMO_PROXY_AUTH_USERNAME".to_string(),
                    "testuser".to_string(),
                ),
                (
                    "KUMO_PROXY_AUTH_PASSWORD".to_string(),
                    "testpass".to_string(),
                ),
            ],
        },
        vec![
            ("KUMO_PROXY_USERNAME".to_string(), "testuser".to_string()),
            ("KUMO_PROXY_PASSWORD".to_string(), "testpass".to_string()),
        ],
    )
    .await
    .context("DaemonWithProxy::spawn")?;

    eprintln!("sending message through proxy with valid auth");
    let mut client = daemon
        .kumod
        .smtp_client()
        .await
        .context("make smtp_client")?;

    let response = MailGenParams::default()
        .send(&mut client)
        .await
        .context("send message")?;

    eprintln!("response: {response:?}");
    anyhow::ensure!(response.code == 250, "expected 250, got {}", response.code);

    // Wait for delivery
    daemon
        .kumod
        .wait_for_maildir_count(1, Duration::from_secs(50))
        .await;

    daemon.stop().await?;
    Ok(())
}

// =============================================================================
// Test 5: End-to-end test with authentication (negative case - invalid creds)
// This test verifies that invalid credentials are rejected
// =============================================================================

#[tokio::test]
async fn proxy_end_to_end_auth_negative() -> anyhow::Result<()> {
    let mut daemon = DaemonWithProxy::spawn(
        ProxyArgs {
            proxy_config: Some("proxy_with_auth.lua".to_string()),
            env: vec![
                ("KUMO_PROXY_REQUIRE_AUTH".to_string(), "true".to_string()),
                (
                    "KUMO_PROXY_AUTH_USERNAME".to_string(),
                    "testuser".to_string(),
                ),
                (
                    "KUMO_PROXY_AUTH_PASSWORD".to_string(),
                    "testpass".to_string(),
                ),
            ],
        },
        vec![
            // Wrong credentials!
            ("KUMO_PROXY_USERNAME".to_string(), "wronguser".to_string()),
            ("KUMO_PROXY_PASSWORD".to_string(), "wrongpass".to_string()),
        ],
    )
    .await
    .context("DaemonWithProxy::spawn")?;

    eprintln!("sending message through proxy with invalid auth");
    let mut client = daemon
        .kumod
        .smtp_client()
        .await
        .context("make smtp_client")?;

    let response = MailGenParams::default()
        .send(&mut client)
        .await
        .context("send message")?;

    eprintln!("response: {response:?}");
    // Message should be accepted by the source kumod, but delivery will fail
    // because proxy auth fails. The message will be queued but not delivered.

    // Wait for transient failure to be logged (auth failure shows as transient failure)
    daemon
        .kumod
        .wait_for_source_summary(
            |summary| summary.get(&TransientFailure).copied().unwrap_or(0) > 0,
            Duration::from_secs(50),
        )
        .await;

    // Verify NO messages were delivered (auth should have failed)
    let delivery_summary = daemon.kumod.dump_logs().await?;
    anyhow::ensure!(
        delivery_summary
            .source_counts
            .get(&TransientFailure)
            .copied()
            .unwrap_or(0)
            > 0,
        "expected transient failure count > 0"
    );
    anyhow::ensure!(
        delivery_summary
            .source_counts
            .get(&Delivery)
            .copied()
            .unwrap_or(0)
            == 0,
        "expected delivery count == 0"
    );

    daemon.stop().await?;
    Ok(())
}

// =============================================================================
// Test 6: require_auth validation - reject clients without auth capability
// =============================================================================

#[tokio::test]
async fn proxy_require_auth_rejects_noauth_client() -> anyhow::Result<()> {
    let mut daemon = DaemonWithProxy::spawn(
        ProxyArgs {
            proxy_config: Some("proxy_with_auth.lua".to_string()),
            env: vec![("KUMO_PROXY_REQUIRE_AUTH".to_string(), "true".to_string())],
        },
        // No auth credentials provided - client won't offer UsernamePassword
        vec![],
    )
    .await
    .context("DaemonWithProxy::spawn")?;

    eprintln!("sending message through proxy without auth (should fail)");
    let mut client = daemon
        .kumod
        .smtp_client()
        .await
        .context("make smtp_client")?;

    let response = MailGenParams::default()
        .send(&mut client)
        .await
        .context("send message")?;

    eprintln!("response: {response:?}");

    // Wait for transient failure to be logged (require_auth rejection shows as transient failure)
    daemon
        .kumod
        .wait_for_source_summary(
            |summary| summary.get(&TransientFailure).copied().unwrap_or(0) > 0,
            Duration::from_secs(50),
        )
        .await;

    // Verify transient failures occurred (require_auth rejected the client)
    let delivery_summary = daemon.kumod.dump_logs().await?;
    anyhow::ensure!(
        delivery_summary
            .source_counts
            .get(&TransientFailure)
            .copied()
            .unwrap_or(0)
            > 0,
        "expected transient failure count > 0 when require_auth rejects client"
    );
    anyhow::ensure!(
        delivery_summary
            .source_counts
            .get(&Delivery)
            .copied()
            .unwrap_or(0)
            == 0,
        "expected delivery count == 0"
    );

    daemon.stop().await?;
    Ok(())
}

// =============================================================================
// Test 7: Optional auth - client with auth succeeds even when not required
// =============================================================================

#[tokio::test]
async fn proxy_optional_auth_client_offers_auth() -> anyhow::Result<()> {
    let mut daemon = DaemonWithProxy::spawn(
        ProxyArgs {
            proxy_config: Some("proxy_with_auth.lua".to_string()),
            env: vec![
                // require_auth is false, but we still have an auth handler
                ("KUMO_PROXY_REQUIRE_AUTH".to_string(), "false".to_string()),
                (
                    "KUMO_PROXY_AUTH_USERNAME".to_string(),
                    "testuser".to_string(),
                ),
                (
                    "KUMO_PROXY_AUTH_PASSWORD".to_string(),
                    "testpass".to_string(),
                ),
            ],
        },
        vec![
            // Client offers valid auth
            ("KUMO_PROXY_USERNAME".to_string(), "testuser".to_string()),
            ("KUMO_PROXY_PASSWORD".to_string(), "testpass".to_string()),
        ],
    )
    .await
    .context("DaemonWithProxy::spawn")?;

    eprintln!("sending message with optional auth (client offers creds)");
    let mut client = daemon
        .kumod
        .smtp_client()
        .await
        .context("make smtp_client")?;

    let response = MailGenParams::default()
        .send(&mut client)
        .await
        .context("send message")?;

    eprintln!("response: {response:?}");
    anyhow::ensure!(response.code == 250, "expected 250, got {}", response.code);

    // Wait for delivery
    daemon
        .kumod
        .wait_for_maildir_count(1, Duration::from_secs(50))
        .await;

    daemon.stop().await?;
    Ok(())
}

// =============================================================================
// Test: SOCKS5 proxy identified by DNS host name (rather than IP literal).
// Validates that EgressSource::connect_to resolves a hostname-form
// socks5_proxy_server at connect time and uses the resolved address.
// Asserts on the source-side Delivery log to confirm both that delivery
// went via SOCKS5 and that the proxy server address recorded matches the
// DNS-resolved IP (127.0.0.1) rather than the configured hostname.
// =============================================================================

#[tokio::test]
async fn proxy_socks5_hostname() -> anyhow::Result<()> {
    let mut daemon = DaemonWithProxy::spawn_with_policy(
        "socks5_source_with_proxy_hostname.lua",
        ProxyArgs {
            proxy_config: Some("proxy_with_auth.lua".to_string()),
            env: vec![],
        },
        vec![],
    )
    .await
    .context("DaemonWithProxy::spawn_with_policy")?;

    let proxy_port = daemon.proxy.listener("proxy").port();

    let mut client = daemon
        .kumod
        .smtp_client()
        .await
        .context("make smtp_client")?;

    let response = MailGenParams::default()
        .send(&mut client)
        .await
        .context("send message")?;
    anyhow::ensure!(response.code == 250, "expected 250, got {}", response.code);

    daemon
        .kumod
        .wait_for_maildir_count(1, Duration::from_secs(50))
        .await;

    daemon.stop().await?;

    let logs = daemon.kumod.source.collect_logs().await?;
    let deliveries: Vec<_> = logs.iter().filter(|r| r.kind == Delivery).collect();
    k9::assert_equal!(deliveries.len(), 1, "expected exactly one Delivery record");
    let sa = deliveries[0]
        .source_address
        .as_ref()
        .expect("Delivery record should carry a source_address");
    k9::assert_equal!(sa.protocol.as_deref(), Some("socks5"));
    let server = sa.server.expect("socks5 delivery should record server");
    // The hostname `socks5.proxy.test` must have resolved to 127.0.0.1
    // and the connection went via that resolved address on the proxy's port.
    k9::assert_equal!(server.to_string(), format!("127.0.0.1:{proxy_port}"));

    Ok(())
}

mod tls {
    use super::*;
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    use std::fs;

    enum Listener {
        Tls(&'static str),
        Plaintext,
    }

    struct Sender {
        endpoint: &'static str,
        proxy_tls: &'static str,
        mx_tls: &'static str,
        password: Option<&'static str>,
        trust_test_ca: bool,
    }

    const VERIFIED: Sender = Sender {
        endpoint: "socks5.proxy.test",
        proxy_tls: "Required",
        // The SMTP sink uses a self-signed certificate. Still require inner STARTTLS.
        mx_tls: "RequiredInsecure",
        password: Some("testpass"),
        trust_test_ca: false,
    };
    const UNVERIFIED: Sender = Sender {
        endpoint: "127.0.0.1",
        proxy_tls: "RequiredInsecure",
        ..VERIFIED
    };

    // A message can reach the sink even if dropping the tunnel without a
    // TLS close_notify causes the proxy to count the session as failed.
    async fn wait_for_clean_close(proxy: &ProxyDaemon) -> anyhow::Result<()> {
        let endpoint = format!("http://{}", proxy.listener("http"));
        let client = kumo_api_client::KumoApiClient::new(endpoint.parse()?);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let sessions = client
                    .get_metrics(|m| match m.name().as_str() {
                        "proxy_connections_failed_total" if m.value() > 0.0 => Some("failed"),
                        "proxy_connections_completed_total" if m.value() > 0.0 => Some("completed"),
                        _ => None,
                    })
                    .await?;
                if !sessions.is_empty() {
                    anyhow::ensure!(sessions == ["completed"], "proxy sessions: {sessions:?}");
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("waiting for the proxy to finish the TLS session")?
    }

    async fn deliver(
        sender: Sender,
        listener: Listener,
        expected_error: Option<&[&str]>,
    ) -> anyhow::Result<()> {
        let use_tls = matches!(listener, Listener::Tls(_));
        let require_auth = sender.password.is_some();
        let mut proxy_env = vec![
            ("KUMO_PROXY_USE_TLS".into(), use_tls.to_string()),
            ("KUMO_PROXY_REQUIRE_AUTH".into(), require_auth.to_string()),
        ];
        let mut sender_env = vec![
            ("KUMO_PROXY_HOST".into(), sender.endpoint.into()),
            ("KUMO_SOCKS5_PROXY_TLS".into(), sender.proxy_tls.into()),
            ("KUMOD_ENABLE_TLS".into(), sender.mx_tls.into()),
        ];
        if let Some(password) = sender.password {
            sender_env.extend([
                ("KUMO_PROXY_USERNAME".into(), "testuser".into()),
                ("KUMO_PROXY_PASSWORD".into(), password.into()),
            ]);
        }

        let cert_dir;
        if let Listener::Tls(san) = listener {
            cert_dir = tempfile::tempdir()?;
            let path = |name: &str| cert_dir.path().join(name).display().to_string();
            let mut params = CertificateParams::default();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let ca = CertifiedIssuer::self_signed(params, KeyPair::generate()?)?;
            let key = KeyPair::generate()?;
            let cert = CertificateParams::new(vec![san.to_string()])?.signed_by(&key, &ca)?;
            fs::write(path("proxy.pem"), cert.pem())?;
            fs::write(path("proxy.key"), key.serialize_pem())?;
            proxy_env.extend([
                ("KUMO_PROXY_CERT_FILE".into(), path("proxy.pem")),
                ("KUMO_PROXY_KEY_FILE".into(), path("proxy.key")),
            ]);
            if sender.trust_test_ca {
                fs::write(path("ca.pem"), ca.pem())?;
                sender_env.push(("SSL_CERT_FILE".into(), path("ca.pem")));
            }
        }

        let mut daemon = DaemonWithProxy::spawn_with_policy(
            "socks5_source_with_proxy_hostname.lua",
            ProxyArgs {
                proxy_config: Some("proxy_with_auth.lua".into()),
                env: proxy_env,
            },
            sender_env,
        )
        .await?;
        let mut client = daemon.kumod.smtp_client().await?;
        let rsp = MailGenParams::default().send(&mut client).await?;
        anyhow::ensure!(rsp.code == 250, "submission failed: {rsp:?}");
        let timeout = Duration::from_secs(50);
        if expected_error.is_some() {
            anyhow::ensure!(
                daemon
                    .kumod
                    .wait_for_source_summary(
                        |counts| counts.contains_key(&TransientFailure),
                        timeout
                    )
                    .await
            );
        } else {
            anyhow::ensure!(
                daemon.kumod.wait_for_maildir_count(1, timeout).await,
                "no delivery through TLS proxy"
            );
            wait_for_clean_close(&daemon.proxy).await?;
        }

        daemon.stop().await?;
        let records = daemon.kumod.source.collect_logs().await?;
        if let Some(reasons) = expected_error {
            anyhow::ensure!(
                records.iter().any(|r| r.kind == TransientFailure
                    && reasons
                        .iter()
                        .all(|reason| r.response.content.contains(*reason))),
                "expected {reasons:?} in a transient failure: {records:#?}"
            );
            anyhow::ensure!(!records.iter().any(|r| r.kind == Delivery));
        } else {
            anyhow::ensure!(records.iter().any(|r| r.kind == Delivery
                && r.tls_protocol_version.is_some()
                && r.source_address
                    .as_ref()
                    .and_then(|a| a.protocol.as_deref())
                    == Some("socks5")));
        }
        Ok(())
    }

    #[tokio::test]
    async fn rejects_untrusted_proxy() -> anyhow::Result<()> {
        deliver(
            VERIFIED,
            Listener::Tls(VERIFIED.endpoint),
            Some(&["TLS handshake with SOCKS5 proxy", "UnknownIssuer"]),
        )
        .await
    }

    #[tokio::test]
    async fn refuses_plaintext_password_listener() -> anyhow::Result<()> {
        deliver(
            VERIFIED,
            Listener::Plaintext,
            Some(&["TLS handshake with SOCKS5 proxy"]),
        )
        .await
    }

    #[tokio::test]
    async fn required_insecure_accepts_untrusted_mismatched_certificate() -> anyhow::Result<()> {
        deliver(UNVERIFIED, Listener::Tls("smtp.example.test"), None).await
    }

    #[tokio::test]
    async fn required_insecure_refuses_plaintext() -> anyhow::Result<()> {
        deliver(
            UNVERIFIED,
            Listener::Plaintext,
            Some(&["TLS handshake with SOCKS5 proxy"]),
        )
        .await
    }

    #[tokio::test]
    async fn required_insecure_still_requires_correct_password() -> anyhow::Result<()> {
        deliver(
            Sender {
                password: Some("wrong-password"),
                ..UNVERIFIED
            },
            Listener::Tls("smtp.example.test"),
            Some(&["SOCKS5 username/password was incorrect"]),
        )
        .await
    }

    #[tokio::test]
    async fn required_insecure_does_not_relax_mx_verification() -> anyhow::Result<()> {
        // Security.framework reports errSecNotTrusted for the sink's self-signed leaf.
        let cause = if cfg!(target_vendor = "apple") {
            "-67843"
        } else {
            "UnknownIssuer"
        };
        deliver(
            Sender {
                mx_tls: "Required",
                ..UNVERIFIED
            },
            Listener::Tls("smtp.example.test"),
            Some(&[
                "TLS handshake with ResolvedAddress",
                "invalid peer certificate",
                cause,
            ]),
        )
        .await
    }

    // Only the file-based Unix verifier honors SSL_CERT_FILE in the child kumod.
    // These cases need a trusted test CA without changing the host trust store.
    #[cfg(all(unix, not(any(target_vendor = "apple", target_os = "android"))))]
    mod with_test_ca {
        use super::*;

        const SENDER: Sender = Sender {
            trust_test_ca: true,
            ..VERIFIED
        };

        #[tokio::test]
        async fn verified_tls_and_password() -> anyhow::Result<()> {
            deliver(SENDER, Listener::Tls(SENDER.endpoint), None).await
        }

        #[tokio::test]
        async fn verified_ip_literal_without_credentials() -> anyhow::Result<()> {
            deliver(
                Sender {
                    endpoint: "127.0.0.1",
                    password: None,
                    ..SENDER
                },
                Listener::Tls("127.0.0.1"),
                None,
            )
            .await
        }

        #[tokio::test]
        async fn rejects_certificate_for_resolved_ip_instead_of_hostname() -> anyhow::Result<()> {
            deliver(
                SENDER,
                Listener::Tls("127.0.0.1"),
                Some(&[
                    "TLS handshake with SOCKS5 proxy",
                    "certificate not valid for name",
                ]),
            )
            .await
        }
    }
}

#[tokio::test]
async fn proxy_end_to_end_unplumbed() -> anyhow::Result<()> {
    let mut daemon = DaemonWithProxy::spawn(
        ProxyArgs {
            proxy_config: Some("proxy_with_auth.lua".to_string()),
            env: vec![],
        },
        vec![],
    )
    .await
    .context("DaemonWithProxy::spawn")?;
    let sink_port = daemon.kumod.sink.listener("smtp").port();
    let proxy_port = daemon.proxy.listener("proxy").port();

    eprintln!("sending message through proxy");
    let mut client = daemon
        .kumod
        .smtp_client()
        .await
        .context("make smtp_client")?;

    let response = MailGenParams {
        recip: Some("user@unplumbed.example.com"),
        ..Default::default()
    }
    .send(&mut client)
    .await
    .context("send message")?;

    eprintln!("response: {response:?}");
    anyhow::ensure!(response.code == 250, "expected 250, got {}", response.code);

    daemon
        .kumod
        .wait_for_source_summary(
            |summary| summary.get(&TransientFailure).copied().unwrap_or(0) >= 1,
            Duration::from_secs(5),
        )
        .await;

    daemon.stop().await?;

    let logs = daemon.kumod.source.collect_logs().await?;
    let transient: Vec<String> = logs
        .into_iter()
        .filter_map(|r| match r.kind {
            TransientFailure => Some(
                format!("{:#?}", r.response)
                    .replace(&format!(":{proxy_port}"), ":PROXYPORT")
                    .replace(&format!(":{sink_port}"), ":PORT")
                    .replace(&format!(": {sink_port}"), ": PORT"),
            ),
            _ => None,
        })
        .collect();
    eprintln!("{transient:#?}");
    k9::snapshot!(
        &transient,
        r#"
[
    "Response {
    code: 400,
    enhanced_code: None,
    content: "KumoMTA internal: failed to connect to any candidate hosts: All failures are related to the proxy server having an unplumbed source address. Are the network interfaces provisioned correctly on the proxy? connect to 127.0.0.1:PORT and read initial banner: failed to perform proxy handshake with 127.0.0.1:PROXYPORT Socks5 { server: 127.0.0.1:PROXYPORT, source: 9.9.9.9, destination: 127.0.0.1:PORT, username_and_password: None }: The proxy server failed to bind 9.9.9.9 via Socks5 { server: 127.0.0.1:PROXYPORT, source: 9.9.9.9, destination: 127.0.0.1:PORT, username_and_password: None }: SocksV5Response { status: ServerFailure, host: Ipv4([0, 0, 0, 0]), port: 0 }",
    command: None,
}",
]
"#
    );
    Ok(())
}
