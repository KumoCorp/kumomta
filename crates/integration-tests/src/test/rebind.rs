use crate::kumod::{DaemonWithMaildir, DaemonWithMaildirOptions, MailGenParams};
use anyhow::Context;
use chrono::Utc;
use kumo_api_types::SuspendV1Response;
use kumo_chrono_helper::DateTime;
use kumo_log_types::RecordType::{Delivery, Reception, TransientFailure};
use message::scheduling::Scheduling;
use std::time::Duration;

#[tokio::test]
async fn rebind_timerwheel() -> anyhow::Result<()> {
    rebind_impl("TimerWheel").await
}
#[tokio::test]
async fn rebind_skiplist() -> anyhow::Result<()> {
    rebind_impl("SkipList").await
}

async fn rebind_impl(strategy: &str) -> anyhow::Result<()> {
    let mut daemon =
        DaemonWithMaildir::start_with_env(vec![("KUMOD_QUEUE_STRATEGY", strategy)]).await?;
    let mut client = daemon.smtp_client().await?;

    let status: SuspendV1Response = daemon
        .kcli_json(["suspend", "--domain", "example.com", "--reason", "testing"])
        .await?;
    println!("kcli status: {status:?}");

    let response = MailGenParams {
        recip: Some("allow@example.com"),
        ..Default::default()
    }
    .send(&mut client)
    .await?;
    eprintln!("{response:?}");
    anyhow::ensure!(response.code == 250);

    daemon
        .wait_for_source_summary(
            |summary| summary.get(&Reception).copied().unwrap_or(0) > 0,
            Duration::from_secs(50),
        )
        .await;

    daemon
        .kcli([
            "rebind",
            "--domain",
            "example.com",
            "--reason",
            "testing",
            "--data",
            "{\"queue\":\"rebound.com\"}",
        ])
        .await?;

    daemon
        .wait_for_source_summary(
            |summary| summary.get(&Delivery).copied().unwrap_or(0) > 0,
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
        Reception: 1,
        Delivery: 1,
        TransientFailure: 1,
        AdminRebind: 1,
    },
    sink_counts: {
        Reception: 1,
        Delivery: 1,
    },
}
"
    );
    daemon.assert_no_acct_deny().await?;
    Ok(())
}

/// On SingletonTimerWheel, a rebind took messages out of their queue but
/// left their entries in the wheel. When an old entry came due, the wheel
/// batched the message with every other message due in that tick, and the
/// batch waited for the message's new due time before any of them went to
/// its ready queue. Here the held messages are first due 20 seconds after
/// they arrive, as is the probe of another domain, and the rebind sends
/// them to a suspended queue's retry 40 seconds later: the probe must not
/// wait for that.
#[tokio::test]
async fn rebind_to_another_queue_leaves_due_mail_on_time() -> anyhow::Result<()> {
    rebind_leaves_due_mail_on_time(Some("rebound.example.com")).await
}

/// As rebind_to_another_queue_leaves_due_mail_on_time, for a rebind that
/// flushes the messages back into their own queue.
#[tokio::test]
async fn rebind_to_the_same_queue_leaves_due_mail_on_time() -> anyhow::Result<()> {
    rebind_leaves_due_mail_on_time(None).await
}

async fn rebind_leaves_due_mail_on_time(target: Option<&str>) -> anyhow::Result<()> {
    // Below 40 seconds, kumod's retry jitter rounds to nothing.
    let mut daemon = DaemonWithMaildir::start_with_options(
        DaemonWithMaildirOptions::new().env("KUMOD_RETRY_INTERVAL", "20s"),
    )
    .await
    .context("DaemonWithMaildir::start_with_options")?;
    let mut client = daemon.smtp_client().await.context("make smtp_client")?;

    for domain in ["held.example.com"].into_iter().chain(target) {
        let _: SuspendV1Response = daemon
            .kcli_json(["suspend", "--domain", domain, "--reason", "testing"])
            .await
            .context("suspend")?;
    }

    // The suspension defers each held message at once, to 20 seconds after
    // it arrived. The probe's first attempt is due among them, and the held
    // messages 0.3 seconds before and after it place one in whichever
    // 3-second tick of the wheel the probe's entry falls in.
    let held = MailGenParams {
        recip: Some("allow@held.example.com"),
        ..Default::default()
    };
    let response = held.send(&mut client).await.context("send held")?;
    anyhow::ensure!(response.code == 250);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let schedule = Scheduling {
        restriction: None,
        first_attempt: Some(DateTime::from(Utc::now() + chrono::Duration::seconds(20)).into()),
        expires: None,
    };
    let schedule = serde_json::to_string(&schedule).unwrap();
    let body = format!(
        r#"Subject: probe
X-Schedule: {schedule}

Hello
"#
    );
    for params in [
        held.clone(),
        MailGenParams {
            recip: Some("allow@probe.example.com"),
            full_content: Some(&body),
            ..Default::default()
        },
    ] {
        let response = params.send(&mut client).await.context("send")?;
        anyhow::ensure!(response.code == 250);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let response = held.send(&mut client).await.context("send held")?;
    anyhow::ensure!(response.code == 250);

    daemon
        .wait_for_source_summary(
            |summary| summary.get(&TransientFailure).copied().unwrap_or(0) >= 3,
            Duration::from_secs(10),
        )
        .await;
    // kumod writes the record before it puts the message back in its queue.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let data = target.map(|queue| format!(r#"{{"queue":"{queue}"}}"#));
    let mut rebind = vec![
        "rebind",
        "--domain",
        "held.example.com",
        "--reason",
        "testing",
    ];
    match &data {
        Some(data) => rebind.extend(["--data", data]),
        None => rebind.push("--always-flush"),
    }
    daemon.kcli(rebind).await.context("rebind")?;

    // The probe is due within 20 seconds, the held messages 40 seconds
    // from now.
    let delivered = daemon
        .wait_for_source_summary(
            |summary| summary.get(&Delivery).copied().unwrap_or(0) > 0,
            Duration::from_secs(30),
        )
        .await;

    daemon.stop_both().await.context("stop_both")?;
    anyhow::ensure!(
        delivered,
        "the probe was not delivered within 30 seconds of the rebind: \
         it waited for the held messages' new due time"
    );
    Ok(())
}
