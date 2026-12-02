use crate::kumod::{DaemonWithMaildir, MailGenParams};
use kumo_api_types::SuspendV1Response;
use kumo_log_types::RecordType::TransientFailure;
use rfc5321::ClientError;
use std::time::Duration;

const LIMIT_TWO: &str = "Subject: queue size limit\r\n\
    X-Test-Max-Scheduled: 2\r\n\
    \r\n\
    hello\r\n";

const LIMIT_TWO_OTHER_TENANT: &str = "Subject: queue size limit\r\n\
    X-Test-Max-Scheduled: 2\r\n\
    Tenant: other\r\n\
    \r\n\
    hello\r\n";

/// Verify that kumo.get_scheduled_queue_size reports the depth of the
/// scheduled queue, and that policy can use it to reject reception into
/// a deep queue without affecting other queues.
#[tokio::test]
async fn scheduled_queue_size_limit() -> anyhow::Result<()> {
    let mut daemon = DaemonWithMaildir::start().await?;
    let mut client = daemon.smtp_client().await?;

    // Hold everything for example.com in its scheduled queue
    let status: SuspendV1Response = daemon
        .kcli_json(["suspend", "--domain", "example.com", "--reason", "testing"])
        .await?;
    println!("kcli status: {status:?}");

    // The queue doesn't exist yet (size is nil), then has 1 message:
    // both are below the limit of 2 and must be accepted.
    for i in 0..2 {
        let response = MailGenParams {
            recip: Some("allow@example.com"),
            full_content: Some(LIMIT_TWO),
            ..Default::default()
        }
        .send(&mut client)
        .await?;
        eprintln!("send {i}: {response:?}");
        anyhow::ensure!(response.code == 250);
    }

    // The example.com queue now holds 2 messages, so this one is rejected
    let failed_send = MailGenParams {
        recip: Some("allow@example.com"),
        full_content: Some(LIMIT_TWO),
        ..Default::default()
    }
    .send(&mut client)
    .await
    .unwrap_err();
    eprintln!("{failed_send:#?}");
    let ClientError::Rejected(response) = failed_send.downcast_ref::<ClientError>().unwrap() else {
        panic!("expected ClientError::Rejected");
    };
    k9::assert_equal!(response.code, 451);
    k9::assert_equal!(
        response.content,
        "queue example.com has 2 scheduled messages"
    );

    // A different tenant maps to a different scheduled queue for the
    // same domain, which is unaffected by the depth of example.com
    let mut client = daemon.smtp_client().await?;
    let response = MailGenParams {
        recip: Some("allow@example.com"),
        full_content: Some(LIMIT_TWO_OTHER_TENANT),
        ..Default::default()
    }
    .send(&mut client)
    .await?;
    eprintln!("other tenant: {response:?}");
    anyhow::ensure!(response.code == 250);

    daemon
        .wait_for_source_summary(
            |summary| summary.get(&TransientFailure).copied().unwrap_or(0) >= 3,
            Duration::from_secs(50),
        )
        .await;

    daemon.stop_both().await?;
    let delivery_summary = daemon.dump_logs().await?;
    k9::snapshot!(
        delivery_summary,
        "
DeliverySummary {
    source_counts: {
        Reception: 3,
        TransientFailure: 3,
        Rejection: 1,
    },
    sink_counts: {},
}
"
    );
    daemon.source.assert_no_acct_deny().await?;
    Ok(())
}

/// Verify that kumo.get_scheduled_queue_size can be used in
/// smtp_server_rcpt_to, with a queue name built by the policy, to reject
/// a recipient before the message content is transmitted.
#[tokio::test]
async fn scheduled_queue_size_limit_rcpt_to() -> anyhow::Result<()> {
    let mut daemon = DaemonWithMaildir::start().await?;
    let mut client = daemon.smtp_client().await?;

    // Hold everything for example.com in its scheduled queue
    let status: SuspendV1Response = daemon
        .kcli_json(["suspend", "--domain", "example.com", "--reason", "testing"])
        .await?;
    println!("kcli status: {status:?}");

    // The queue doesn't exist yet (size is nil), then has 1 message:
    // both are below the limit of 2 and must be accepted.
    for recip in ["rcpt-max-scheduled-2@example.com", "allow@example.com"] {
        let response = MailGenParams {
            recip: Some(recip),
            ..Default::default()
        }
        .send(&mut client)
        .await?;
        eprintln!("send {recip}: {response:?}");
        anyhow::ensure!(response.code == 250);
    }

    // The example.com queue now holds 2 messages, so the recipient is
    // rejected at RCPT TO. The mixed case domain verifies that the policy
    // lowercases it the same way that msg:queue_name() does.
    let failed_send = MailGenParams {
        recip: Some("rcpt-max-scheduled-2@EXAMPLE.com"),
        ..Default::default()
    }
    .send(&mut client)
    .await
    .unwrap_err();
    eprintln!("{failed_send:#?}");
    let ClientError::Rejected(response) = failed_send.downcast_ref::<ClientError>().unwrap() else {
        panic!("expected ClientError::Rejected");
    };
    k9::assert_equal!(response.code, 451);
    k9::assert_equal!(response.content, "queue example.com is too deep");

    daemon
        .wait_for_source_summary(
            |summary| summary.get(&TransientFailure).copied().unwrap_or(0) >= 2,
            Duration::from_secs(50),
        )
        .await;

    daemon.stop_both().await?;
    let delivery_summary = daemon.dump_logs().await?;
    // There are 2 Rejection records: the 451 for RCPT TO, and the 503 for
    // the pipelined DATA that followed it with no valid recipients.
    // No message content was received for the rejected recipient.
    k9::snapshot!(
        delivery_summary,
        "
DeliverySummary {
    source_counts: {
        Reception: 2,
        TransientFailure: 2,
        Rejection: 2,
    },
    sink_counts: {},
}
"
    );
    daemon.source.assert_no_acct_deny().await?;
    Ok(())
}
