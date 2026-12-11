use crate::kumod::{DaemonWithMaildirOptions, MailGenParams};
use anyhow::Context;
use kumo_log_types::RecordType::{Delivery, TransientFailure};
use rfc5321::SmtpClient;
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

#[tokio::test]
async fn permissive_message_can_connect_after_enforce_deferral() -> anyhow::Result<()> {
    let mut daemon = DaemonWithMaildirOptions::new()
        .policy_file("mta-sts-shared-queue.lua")
        .env("KUMOD_HIDE_STARTTLS", "1")
        .env("KUMOD_TEST_STS_FAILURE_BACKLOG", "1")
        .start()
        .await?;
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
    k9::assert_equal!(outcome.kind, Delivery);
    assert!(outcome.tls_cipher.is_none());
    for recipient in [first, second] {
        let failure = first_attempt(recipient)?;
        k9::assert_equal!(failure.site, outcome.site);
        anyhow::ensure!(
            failure.kind == TransientFailure
                && failure
                    .response
                    .content
                    .contains("STARTTLS is not advertised"),
            "{:?}",
            failure.response
        );
    }
    Ok(())
}
