use crate::kumod::{DaemonWithMaildirOptions, MailGenParams};
use anyhow::Context;
use kumo_api_types::TraceSmtpV1Payload;
use rfc5321::parser::Command;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// smtp_server_connection_closed fires once per session with the close reason
#[tokio::test]
async fn smtp_server_connection_closed() -> anyhow::Result<()> {
    let mut daemon = DaemonWithMaildirOptions::new()
        .policy_file("source-connection-closed.lua")
        .start()
        .await
        .context("DaemonWithMaildir::start")?;

    let log_path = daemon.source.dir.path().join("connection_closed.log");
    let read_log = || -> Vec<String> {
        std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .map(|s| s.to_string())
            .collect()
    };
    let wait_for_lines = |n: usize| async move {
        let deadline = Instant::now() + Duration::from_secs(10);
        while read_log().len() < n && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    // Disconnect without QUIT
    drop(daemon.smtp_client().await.context("make smtp_client")?);
    wait_for_lines(1).await;

    {
        let mut client = daemon.smtp_client().await.context("make smtp_client")?;
        let response = client
            .send_command(&Command::Quit)
            .await
            .context("send QUIT")?;
        anyhow::ensure!(response.code == 221, "{response:?}");
    }
    wait_for_lines(2).await;

    // Policy rejection with 421 disconnects
    {
        let mut client = daemon.smtp_client().await.context("make smtp_client")?;
        let _ = MailGenParams {
            sender: Some("disconnect-me@example.com"),
            recip: Some("allow@example.com"),
            ..Default::default()
        }
        .send(&mut client)
        .await;
    }
    wait_for_lines(3).await;

    daemon.stop_both().await.context("stop_both")?;

    k9::assert_equal!(
        read_log(),
        vec![
            "accepted peer_disconnected nil".to_string(),
            "accepted quit 221".to_string(),
            "accepted rejected 421".to_string(),
        ]
    );

    Ok(())
}

/// Opens a raw connection to a sink started with `env`, writes `send`, reads
/// until the sink closes, then returns the sink's "session closed" trace line
async fn sink_close_reason(env: (&str, &str), send: &[u8]) -> anyhow::Result<String> {
    let mut daemon = DaemonWithMaildirOptions::new()
        .env(env.0, env.1)
        .start()
        .await
        .context("DaemonWithMaildir::start")?;
    let tracer = daemon.sink.trace_server().await?;

    let mut stream = TcpStream::connect(daemon.sink.listener("smtp")).await?;
    stream.write_all(send).await?;
    let mut buf = vec![];
    let _ = tokio::time::timeout(Duration::from_secs(15), stream.read_to_end(&mut buf)).await;

    let closed = |payload: &TraceSmtpV1Payload| match payload {
        TraceSmtpV1Payload::Diagnostic { message, .. } if message.starts_with("session closed") => {
            Some(message.clone())
        }
        _ => None,
    };
    tracer
        .wait_for(
            |events| events.iter().any(|e| closed(&e.payload).is_some()),
            Duration::from_secs(10),
        )
        .await;
    let events = tracer.stop().await?;
    daemon.stop_both().await.context("stop_both")?;

    events
        .iter()
        .find_map(|e| closed(&e.payload))
        .context("no session closed trace event")
}

#[tokio::test]
async fn smtp_server_connection_closed_tls_failed() -> anyhow::Result<()> {
    // Plaintext sent to an implicit TLS listener
    let reason =
        sink_close_reason(("KUMOD_TEST_SINK_TLS_MODE", "ImplicitTls"), b"EHLO x\r\n").await?;
    k9::assert_equal!(reason, "session closed: tls_failed");
    Ok(())
}

#[tokio::test]
async fn smtp_server_connection_closed_proxy_failed() -> anyhow::Result<()> {
    // SMTP sent where a PROXY protocol header is required
    let reason =
        sink_close_reason(("KUMOD_TEST_REQUIRE_PROXY_PROTOCOL", "1"), b"EHLO x\r\n").await?;
    k9::assert_equal!(reason, "session closed: proxy_failed");
    Ok(())
}

#[tokio::test]
async fn smtp_server_connection_closed_timeout() -> anyhow::Result<()> {
    let reason = sink_close_reason(("KUMOD_TEST_SINK_CLIENT_TIMEOUT", "1s"), b"").await?;
    assert!(
        reason.starts_with("session closed: timeout 421 4.3.2 ")
            && reason.ends_with("idle too long"),
        "{reason}"
    );
    Ok(())
}
