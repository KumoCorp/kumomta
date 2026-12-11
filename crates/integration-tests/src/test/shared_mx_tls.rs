use super::dane::tls_handshakes;
use crate::kumod::{DaemonWithMaildir, DaemonWithMaildirOptions, MailGenParams};
use anyhow::Context;
use kumo_api_types::{TraceSmtpClientV1Event, TraceSmtpClientV1Payload};
use kumo_log_types::RecordType::{Delivery, Reception, TransientFailure};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair};
use rfc5321::SmtpClient;
use sha2::{Digest, Sha256, Sha512};
use std::path::Path;
use std::time::Duration;

async fn submit(client: &mut SmtpClient, recipient: &str) -> anyhow::Result<()> {
    let response = MailGenParams {
        recip: Some(recipient),
        ..Default::default()
    }
    .send(client)
    .await?;
    anyhow::ensure!(
        response.code == 250,
        "submission for {recipient}: {response:?}"
    );
    Ok(())
}

enum TlsFailure {
    MessageRequiresStartTls,
    PathRequiresStartTls,
    MessageRequiresValidCertificate,
}

async fn check_shared_backoff(failure: TlsFailure) -> anyhow::Result<()> {
    let (path_tls, sibling_outcome, expected_failure) = match failure {
        TlsFailure::MessageRequiresStartTls => {
            ("Opportunistic", Delivery, "STARTTLS is not advertised")
        }
        TlsFailure::PathRequiresStartTls => {
            ("Required", TransientFailure, "STARTTLS is not advertised")
        }
        TlsFailure::MessageRequiresValidCertificate => (
            "OpportunisticInsecure",
            Delivery,
            "certificate verify failed",
        ),
    };
    let options = DaemonWithMaildirOptions::new()
        .policy_file("mta-sts-shared-queue.lua")
        .env("KUMOD_SHARED_MX_TLS", path_tls)
        .env("KUMOD_TEST_STS_FAILURE_BACKLOG", "1");
    let options = match failure {
        TlsFailure::MessageRequiresValidCertificate => {
            options.env("KUMOD_TEST_REMEMBER_BROKEN_TLS", "1 minute")
        }
        _ => options.env("KUMOD_HIDE_STARTTLS", "1"),
    };
    let mut daemon = options.start().await?;
    let mut client = daemon.smtp_client().await?;
    // The fixture queues the other two messages during the first deferral.
    let first = "first@enforce.example.com";
    let second = "second@enforce.example.com";
    let sibling = "queued@nopolicy.example.com";
    submit(&mut client, first).await?;
    anyhow::ensure!(
        daemon
            .wait_for_source_summary(
                |s| s.contains_key(&Delivery) || s.get(&TransientFailure) == Some(&3),
                Duration::from_secs(30),
            )
            .await,
        "no outcome for {sibling}"
    );
    daemon.stop_both().await?;
    let records = daemon.source.collect_logs().await?;
    let first_attempt = |recipient: &str| {
        records
            .iter()
            .find(|r| {
                r.recipient == [recipient]
                    && r.num_attempts == 0
                    && matches!(r.kind, Delivery | TransientFailure)
            })
            .with_context(|| format!("no first-attempt outcome for {recipient}"))
    };
    let outcome = first_attempt(sibling)?;
    k9::assert_equal!(outcome.kind, sibling_outcome);
    if sibling_outcome == TransientFailure {
        anyhow::ensure!(
            outcome
                .response
                .content
                .contains("bulk delay of ready queue"),
            "{:?}",
            outcome.response
        );
    } else {
        assert_eq!(
            outcome.tls_cipher.is_some(),
            matches!(failure, TlsFailure::MessageRequiresValidCertificate)
        );
    }
    for recipient in [first, second] {
        let failure = first_attempt(recipient)?;
        k9::assert_equal!(failure.site, outcome.site);
        anyhow::ensure!(
            failure.kind == TransientFailure && failure.response.content.contains(expected_failure),
            "{:?}",
            failure.response
        );
    }
    Ok(())
}

#[tokio::test]
async fn permissive_message_can_connect_after_enforce_deferral() -> anyhow::Result<()> {
    check_shared_backoff(TlsFailure::MessageRequiresStartTls).await
}

#[tokio::test]
async fn tls_failure_for_the_entire_egress_path_still_triggers_backoff() -> anyhow::Result<()> {
    check_shared_backoff(TlsFailure::PathRequiresStartTls).await
}

#[tokio::test]
async fn enforce_cert_rejection_preserves_starttls_for_other_mail() -> anyhow::Result<()> {
    check_shared_backoff(TlsFailure::MessageRequiresValidCertificate).await
}

fn trusted_sink(
    hostname: &str,
    ca_file: &Path,
) -> anyhow::Result<(DaemonWithMaildirOptions, rcgen::Certificate)> {
    let mut params = CertificateParams::default();
    params
        .distinguished_name
        .push(DnType::CommonName, "Shared MX test CA");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(params, KeyPair::generate()?)?;
    std::fs::write(ca_file, ca.pem())?;
    let key = KeyPair::generate()?;
    let cert = CertificateParams::new(vec![hostname.to_string()])?.signed_by(&key, &ca)?;
    let options = DaemonWithMaildirOptions::new()
        .sink_policy_file("sink-dane.lua")
        .env("KUMOD_SINK_TLS_CERT", cert.pem())
        .env("KUMOD_SINK_TLS_KEY", key.serialize_pem())
        .env("SSL_CERT_FILE", ca_file.display().to_string());
    Ok((options, cert))
}

async fn submit_and_wait_for_delivery(
    daemon: &DaemonWithMaildir,
    client: &mut SmtpClient,
    recipient: &str,
    count: usize,
) -> anyhow::Result<()> {
    submit(client, recipient).await?;
    anyhow::ensure!(
        daemon
            .wait_for_source_summary(
                |s| s.get(&Delivery) == Some(&count),
                Duration::from_secs(30)
            )
            .await,
        "no delivery for {recipient}"
    );
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpectedSession {
    NewAuthenticated,
    NewUnauthenticated,
    Reused,
}
use ExpectedSession::{NewAuthenticated, NewUnauthenticated, Reused};

fn trace_recipient(event: &TraceSmtpClientV1Event) -> Option<&str> {
    let [recipient] = event.conn_meta["recipient"].as_array()?.as_slice() else {
        return None;
    };
    recipient.as_str()
}

fn diagnostic(event: &TraceSmtpClientV1Event) -> Option<&str> {
    match &event.payload {
        TraceSmtpClientV1Payload::Diagnostic { message, .. } => Some(message),
        _ => None,
    }
}

async fn check_tls_handoff(
    options: DaemonWithMaildirOptions,
    messages: &[(&str, ExpectedSession)],
) -> anyhow::Result<Vec<TraceSmtpClientV1Event>> {
    let mut daemon = options.start().await?;
    let tracer = daemon.source.trace_client().await?;
    let mut client = daemon.smtp_client().await?;
    for (index, &(recipient, _)) in messages.iter().enumerate() {
        submit_and_wait_for_delivery(&daemon, &mut client, recipient, index + 1).await?;
    }
    // Delivery logs and the trace reader advance independently. MessageObtained
    // follows setup or reuse, including any handshake for the final message.
    let last = messages.last().context("no messages")?.0;
    anyhow::ensure!(
        tracer
            .wait_for(
                |events| {
                    events.iter().any(|e| {
                        e.payload == TraceSmtpClientV1Payload::MessageObtained
                            && trace_recipient(e) == Some(last)
                    })
                },
                Duration::from_secs(5),
            )
            .await,
        "trace did not reach delivery for {last}"
    );
    let events = tracer.stop().await?;
    let expected: Vec<_> = messages
        .iter()
        .filter(|(_, session)| *session != Reused)
        .map(|&(recipient, session)| (Some(recipient), session == NewAuthenticated))
        .collect();
    let handshakes: Vec<_> = tls_handshakes(&events)
        .map(|(event, authenticated)| (trace_recipient(event), authenticated))
        .collect();
    k9::assert_equal!(handshakes, expected);
    daemon.stop_both().await?;
    let source = daemon.source.collect_logs().await?;
    anyhow::ensure!(
        !source.iter().any(|r| r.kind == TransientFailure),
        "handoff counted as a delivery failure"
    );
    let mut deliveries = source.iter().filter(|r| r.kind == Delivery);
    let first = deliveries.next().context("missing delivery")?;
    anyhow::ensure!(
        deliveries.all(|r| r.site == first.site),
        "messages did not share a ready queue"
    );
    let records = daemon.sink.collect_logs().await?;
    assert_eq!(
        records.iter().filter(|r| r.kind == Reception).count(),
        messages.len()
    );
    let mut previous_session = None;
    for &(recipient, expected) in messages {
        let session = records
            .iter()
            .find(|r| r.kind == Reception && r.recipient == [recipient])
            .and_then(|r| r.session_id)
            .with_context(|| format!("no receiver session for {recipient}"))?;
        assert_eq!(
            previous_session == Some(session),
            expected == Reused,
            "unexpected receiver session for {recipient}"
        );
        previous_session = Some(session);
    }
    Ok(events)
}

async fn check_sts_handoff(recipients: [&str; 3]) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (options, _) = trusted_sink("shared.example.com", &dir.path().join("ca.pem"))?;
    let [first, second, third] = recipients;
    check_tls_handoff(
        options
            .policy_file("mta-sts-shared-queue.lua")
            .env("KUMOD_SHARED_MX_TLS", "OpportunisticInsecure"),
        &[
            (first, NewUnauthenticated),
            (second, NewAuthenticated),
            (third, Reused),
        ],
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn shared_mx_reconnects_for_enforce_and_reuses_authenticated_peer() -> anyhow::Result<()> {
    check_sts_handoff([
        "first@nopolicy.example.com",
        "second@enforce.example.com",
        "third@nopolicy.example.com",
    ])
    .await
}

#[tokio::test]
async fn later_promotion_honors_refreshed_policy_on_the_same_mx() -> anyhow::Result<()> {
    check_sts_handoff([
        "first@refresh.example.com",
        "second@refresh.example.com",
        "third@refresh.example.com",
    ])
    .await
}

fn dane_rollover_sink(
    ca_file: &Path,
) -> anyhow::Result<(DaemonWithMaildirOptions, rcgen::Certificate)> {
    let (options, cert) = trusted_sink("mx.dane.example", ca_file)?;
    let options = options
        .policy_file("source-dane.lua")
        .env("KUMOD_DANE_SECURE", "true")
        .env(
            "KUMOD_DANE_TLSA",
            format!("3 0 1 {}", hex::encode(Sha256::digest(cert.der()))),
        );
    Ok((options, cert))
}

#[tokio::test]
async fn reconnects_on_tlsa_rollover_and_reuses_the_new_proof() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (options, cert) = dane_rollover_sink(&dir.path().join("ca.pem"))?;
    // Both published records match the same valid certificate.
    check_tls_handoff(
        options.env(
            "KUMOD_DANE_ROTATED_TLSA",
            format!("3 0 2 {}", hex::encode(Sha512::digest(cert.der()))),
        ),
        &[
            ("first@dane.example", NewAuthenticated),
            ("second@dane.example", NewAuthenticated),
            ("third@dane.example", Reused),
        ],
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn replacement_rejects_trusted_peer_absent_from_rotated_tlsa() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (options, cert) = dane_rollover_sink(&dir.path().join("ca.pem"))?;
    // PKIX and the original TLSA still accept the peer. Only the new pin differs.
    let mut digest = Sha256::digest(cert.der());
    digest[0] ^= 1;
    let mut daemon = options
        .env(
            "KUMOD_DANE_ROTATED_TLSA",
            format!("3 0 1 {}", hex::encode(digest)),
        )
        .start()
        .await?;
    let mut client = daemon.smtp_client().await?;
    let first = "first@dane.example";
    let second = "second@dane.example";
    submit_and_wait_for_delivery(&daemon, &mut client, first, 1).await?;
    submit(&mut client, second).await?;
    anyhow::ensure!(
        daemon
            .wait_for_source_summary(
                |s| s.contains_key(&TransientFailure) || s.get(&Delivery) == Some(&2),
                Duration::from_secs(30),
            )
            .await,
        "no replacement outcome for {second}"
    );
    daemon.stop_both().await?;
    let source = daemon.source.collect_logs().await?;
    let failure = source
        .iter()
        .find(|r| r.kind == TransientFailure && r.recipient == [second])
        .context("replacement did not defer")?;
    let reason = &failure.response.content;
    anyhow::ensure!(
        reason.contains("TLS handshake") && reason.contains("certificate verify failed"),
        "unexpected deferral for {second}: {reason}"
    );
    k9::assert_equal!(daemon.extract_maildir_messages()?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn reused_connection_checks_mx_dnssec_for_each_message() -> anyhow::Result<()> {
    let first = "first@dane.example";
    let second = "second@unsigned-mx.example";
    // The host publishes no TLSA records. Only the MX selection changes, so both
    // messages can legitimately use the same opportunistic TLS session.
    let events = check_tls_handoff(
        DaemonWithMaildirOptions::new()
            .policy_file("source-dane.lua")
            .env("KUMOD_DANE_SECURE", "true")
            .env("KUMOD_DANE_SHARED_MX_WITHOUT_TLSA", "true")
            .env("KUMOD_TEST_SINK_CLIENT_TIMEOUT", "1 minute"),
        &[(first, NewUnauthenticated), (second, Reused)],
    )
    .await?;
    for (recipient, expected) in [
        (first, "mx.dane.example. is not DANE-eligible"),
        (second, "mx_selection_secure=false, address_secure=true"),
    ] {
        anyhow::ensure!(
            events.iter().any(|e| {
                trace_recipient(e) == Some(recipient)
                    && diagnostic(e).is_some_and(|m| m.contains(expected))
            }),
            "missing {expected:?} for {recipient}"
        );
    }
    Ok(())
}
