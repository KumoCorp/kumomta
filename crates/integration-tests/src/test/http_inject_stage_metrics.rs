use crate::kumod::DaemonWithMaildir;
use anyhow::Context;
use k9::assert_equal;
use std::time::Duration;

async fn histogram_count(
    daemon: &DaemonWithMaildir,
    name: &str,
    label: Option<(&str, &str)>,
) -> anyhow::Result<f64> {
    let counts: Vec<f64> = daemon
        .source
        .api_client()
        .get_metrics(|m| {
            if m.name().as_str() == name
                && label.is_none_or(|(k, v)| m.label_is(k, v))
            {
                Some(m.as_histogram().count)
            } else {
                None
            }
        })
        .await
        .with_context(|| format!("scraping {name}"))?;
    Ok(counts.into_iter().sum())
}

/// Verifies that `/api/inject/v1` exports stage-latency histograms covering
/// request total, body read, JSON parse, pool dispatch wait, template compile
/// (by dialect), per-recipient render (by dialect), and MIME build, with
/// request-scoped vs recipient-scoped counts matching the requests sent.
#[tokio::test]
async fn http_inject_stage_metrics() -> anyhow::Result<()> {
    let mut daemon = DaemonWithMaildir::start()
        .await
        .context("DaemonWithMaildir::start")?;

    let url = format!("http://{}/api/inject/v1", daemon.source.listener("http"));
    let client = kumo_http_client::builder().build().unwrap();

    // 1) Jinja Content::Builder request with 2 recipients.
    let jinja_payload = serde_json::json!({
        "envelope_sender": "sender@example.com",
        "recipients": [
            { "email": "alice@example.com", "name": "Alice" },
            { "email": "bob@example.com", "name": "Bob" },
        ],
        "content": {
            "subject": "Hi {{ name }}",
            "text_body": "Hello {{ name }}!",
            "headers": {
                "X-Static": "constant",
                "X-Dynamic": "for {{ name }}",
            },
        },
    });
    let resp = client.post(&url).json(&jinja_payload).send().await?;
    assert_equal!(resp.status().as_u16(), 200);

    // 2) Handlebars Content::Rfc822 request with 1 recipient.
    let hbs_payload = serde_json::json!({
        "envelope_sender": "sender@example.com",
        "template_dialect": "Handlebars",
        "recipients": [
            { "email": "carol@example.com", "name": "Carol" },
        ],
        "content": "From: sender@example.com\r\nSubject: Hi {{ name }}\r\n\r\nHello {{ name }}!",
    });
    let resp = client.post(&url).json(&hbs_payload).send().await?;
    assert_equal!(resp.status().as_u16(), 200);

    // 3) Static dialect request with 1 recipient.
    let static_payload = serde_json::json!({
        "envelope_sender": "sender@example.com",
        "template_dialect": "Static",
        "recipients": [
            { "email": "dave@example.com", "name": "Dave" },
        ],
        "content": {
            "subject": "Plain",
            "text_body": "No {{ expansion }} here",
        },
    });
    let resp = client.post(&url).json(&static_payload).send().await?;
    assert_equal!(resp.status().as_u16(), 200);

    daemon
        .wait_for_maildir_count(4, Duration::from_secs(10))
        .await;

    // Request-level histograms: 3 requests.
    assert_equal!(
        histogram_count(&daemon, "httpinject_request_duration", None).await?,
        3.0
    );
    assert_equal!(
        histogram_count(&daemon, "httpinject_read_body_duration", None).await?,
        3.0
    );
    assert_equal!(
        histogram_count(&daemon, "httpinject_parse_duration", None).await?,
        3.0
    );
    assert_equal!(
        histogram_count(&daemon, "httpinject_dispatch_wait_duration", None).await?,
        3.0
    );

    // Compile histogram: 1 per request, labeled by dialect.
    assert_equal!(
        histogram_count(&daemon, "httpinject_compile_duration", Some(("dialect", "jinja"))).await?,
        1.0
    );
    assert_equal!(
        histogram_count(
            &daemon,
            "httpinject_compile_duration",
            Some(("dialect", "handlebars"))
        )
        .await?,
        1.0
    );
    assert_equal!(
        histogram_count(
            &daemon,
            "httpinject_compile_duration",
            Some(("dialect", "static"))
        )
        .await?,
        1.0
    );

    // Per-recipient render & MIME build histograms: 2 jinja + 1 handlebars + 1 static = 4.
    assert_equal!(
        histogram_count(&daemon, "httpinject_render_duration", Some(("dialect", "jinja"))).await?,
        2.0
    );
    assert_equal!(
        histogram_count(
            &daemon,
            "httpinject_render_duration",
            Some(("dialect", "handlebars"))
        )
        .await?,
        1.0
    );
    assert_equal!(
        histogram_count(
            &daemon,
            "httpinject_render_duration",
            Some(("dialect", "static"))
        )
        .await?,
        1.0
    );
    assert_equal!(
        histogram_count(&daemon, "httpinject_mime_build_duration", None).await?,
        4.0
    );

    // A non-JSON request is still rejected with 415 without recording read_body,
    // parse, or dispatch_wait, while total request_duration captures the request.
    let resp = client
        .post(&url)
        .header("Content-Type", "text/plain")
        .body("not json")
        .send()
        .await?;
    assert_equal!(resp.status().as_u16(), 415);

    assert_equal!(
        histogram_count(&daemon, "httpinject_request_duration", None).await?,
        4.0
    );
    assert_equal!(
        histogram_count(&daemon, "httpinject_read_body_duration", None).await?,
        3.0
    );
    assert_equal!(
        histogram_count(&daemon, "httpinject_parse_duration", None).await?,
        3.0
    );
    assert_equal!(
        histogram_count(&daemon, "httpinject_dispatch_wait_duration", None).await?,
        3.0
    );

    daemon.stop_both().await.context("stop_both")?;
    Ok(())
}
