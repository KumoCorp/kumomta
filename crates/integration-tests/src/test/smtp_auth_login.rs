use crate::kumod::{KumoArgs, KumoDaemon};
use anyhow::Context;
use data_encoding::BASE64;
use kumo_server_common::acct::AcctLogRecord;
use kumo_server_common::authn_authz::{Identity, IdentityContext};
use rfc5321::parser::Command;
use rfc5321::ClientError;

/// Start a sink daemon whose listener sets `smtp_auth_mechanisms` to
/// `mechanisms`, or leaves it at its default when `mechanisms` is `None`
async fn start(mechanisms: Option<&[&str]>) -> anyhow::Result<KumoDaemon> {
    start_with_auth_config(mechanisms, None).await
}

/// Starts a sink daemon, optionally setting `smtp_auth_mechanisms_without_tls`
/// to `without_tls` when it is `Some`.
async fn start_with_auth_config(
    mechanisms: Option<&[&str]>,
    without_tls: Option<&[&str]>,
) -> anyhow::Result<KumoDaemon> {
    let mut env = vec![];
    if let Some(mechanisms) = mechanisms {
        env.push((
            "KUMOD_SMTP_AUTH_MECHANISMS".to_string(),
            serde_json::to_string(mechanisms)?,
        ));
    }
    if let Some(without_tls) = without_tls {
        env.push((
            "KUMOD_SMTP_AUTH_MECHANISMS_WITHOUT_TLS".to_string(),
            serde_json::to_string(without_tls)?,
        ));
    }

    KumoDaemon::spawn(KumoArgs {
        policy_file: "sink.lua".to_string(),
        env,
    })
    .await
    .context("spawn sink")
}

/// Return the attempted identity and the resulting session identities of
/// each successful authentication in the acct log
async fn successful_authns(daemon: &KumoDaemon) -> anyhow::Result<Vec<(Identity, Vec<Identity>)>> {
    Ok(daemon
        .collect_acct_logs()
        .await?
        .into_iter()
        .filter_map(|record| match record {
            AcctLogRecord::Authentication(authn) if authn.success => {
                Some((authn.attempted_identity, authn.auth_info.identities))
            }
            _ => None,
        })
        .collect())
}

fn ident(identity: &str, context: IdentityContext) -> Identity {
    Identity {
        identity: identity.to_string(),
        context,
    }
}

/// Returns the acct log entry expected for a successful AUTH LOGIN as
/// `daniel`
fn expected_login_authn() -> Vec<(Identity, Vec<Identity>)> {
    let daniel = ident("daniel", IdentityContext::SmtpAuthLogin);
    vec![(daniel.clone(), vec![daniel])]
}

#[tokio::test]
async fn auth_login_ok() -> anyhow::Result<()> {
    let mut daemon = start(Some(&["PLAIN", "LOGIN"])).await?;
    let mut client = daemon.smtp_client_starttls("localhost").await?;

    k9::assert_equal!(
        client
            .capabilities()
            .get("AUTH")
            .and_then(|cap| cap.param.as_deref()),
        Some("PLAIN LOGIN")
    );

    client
        .auth_login("daniel", Some("tiger"))
        .await
        .context("auth_login")?;

    daemon.stop().await?;
    k9::assert_equal!(successful_authns(&daemon).await?, expected_login_authn());
    Ok(())
}

/// A username passed as the initial-response leaves only the password to
/// challenge for
#[tokio::test]
async fn auth_login_initial_response() -> anyhow::Result<()> {
    let mut daemon = start(Some(&["PLAIN", "LOGIN"])).await?;
    let mut client = daemon.smtp_client_starttls("localhost").await?;

    let response = client
        .send_command(&Command::Auth {
            sasl_mech: "LOGIN".to_string(),
            initial_response: Some(BASE64.encode(b"daniel")),
        })
        .await?;
    k9::assert_equal!(response.code, 334);
    k9::assert_equal!(response.content.trim(), BASE64.encode(b"Password:"));

    let response = client.send_sasl_response(&BASE64.encode(b"tiger")).await?;
    k9::assert_equal!(response.code, 235);

    daemon.stop().await?;
    k9::assert_equal!(successful_authns(&daemon).await?, expected_login_authn());
    Ok(())
}

#[tokio::test]
async fn auth_login_invalid_password() -> anyhow::Result<()> {
    let mut daemon = start(Some(&["PLAIN", "LOGIN"])).await?;
    let mut client = daemon.smtp_client_starttls("localhost").await?;

    match client.auth_login("daniel", Some("not-tiger")).await {
        Err(ClientError::Rejected(response)) => {
            k9::assert_equal!(response.code, 535);
        }
        result => anyhow::bail!("expected a 535 rejection, got {result:?}"),
    }

    daemon.stop().await?;
    Ok(())
}

/// RFC 4954 section 4 requires a server to reply 501 when the client
/// sends `*` in place of a SASL response, cancelling the exchange.
#[tokio::test]
async fn auth_login_cancelled() -> anyhow::Result<()> {
    let mut daemon = start(Some(&["PLAIN", "LOGIN"])).await?;
    let mut client = daemon.smtp_client_starttls("localhost").await?;

    let response = client
        .send_command(&Command::Auth {
            sasl_mech: "LOGIN".to_string(),
            initial_response: None,
        })
        .await?;
    k9::assert_equal!(response.code, 334);
    k9::assert_equal!(response.content.trim(), BASE64.encode(b"Username:"));

    let response = client.send_sasl_response("*").await?;
    k9::assert_equal!(response.code, 501);

    daemon.stop().await?;
    Ok(())
}

/// With the default mechanism list, LOGIN is neither advertised nor
/// accepted, and PLAIN still works
#[tokio::test]
async fn auth_login_not_enabled() -> anyhow::Result<()> {
    let mut daemon = start(None).await?;
    let mut client = daemon.smtp_client_starttls("localhost").await?;

    k9::assert_equal!(
        client
            .capabilities()
            .get("AUTH")
            .and_then(|cap| cap.param.as_deref()),
        Some("PLAIN")
    );

    let response = client
        .send_command(&Command::Auth {
            sasl_mech: "LOGIN".to_string(),
            initial_response: None,
        })
        .await?;
    k9::assert_equal!(response.code, 504);

    client
        .auth_plain("daniel", Some("tiger"))
        .await
        .context("auth_plain")?;

    daemon.stop().await?;
    k9::assert_equal!(
        successful_authns(&daemon).await?,
        vec![(
            ident("daniel", IdentityContext::SmtpAuthPlainAuthentication),
            vec![
                ident("daniel", IdentityContext::SmtpAuthPlainAuthorization),
                ident("daniel", IdentityContext::SmtpAuthPlainAuthentication),
            ]
        )]
    );
    Ok(())
}

/// LOGIN is refused on an unencrypted channel, just like PLAIN
#[tokio::test]
async fn auth_login_requires_tls() -> anyhow::Result<()> {
    let mut daemon = start(Some(&["PLAIN", "LOGIN"])).await?;
    let mut client = daemon.smtp_client("localhost").await?;

    let response = client
        .send_command(&Command::Auth {
            sasl_mech: "LOGIN".to_string(),
            initial_response: None,
        })
        .await?;
    k9::assert_equal!(response.code, 524);

    daemon.stop().await?;
    Ok(())
}

/// Before TLS, EHLO advertises only the mechanisms listed in
/// `smtp_auth_mechanisms_without_tls`, and only those mechanisms succeed when
/// used with AUTH. Any mechanism left out still gets the 524 TLS-required
/// rejection.
#[tokio::test]
async fn auth_without_tls_per_mechanism() -> anyhow::Result<()> {
    let mut daemon = start_with_auth_config(Some(&["PLAIN", "LOGIN"]), Some(&["PLAIN"])).await?;

    let mut client = daemon.smtp_client("localhost").await?;
    k9::assert_equal!(
        client
            .capabilities()
            .get("AUTH")
            .and_then(|cap| cap.param.as_deref()),
        Some("PLAIN")
    );
    assert!(client.capabilities().contains_key("STARTTLS"));

    let response = client
        .send_command(&Command::Auth {
            sasl_mech: "LOGIN".to_string(),
            initial_response: None,
        })
        .await?;
    k9::assert_equal!(response.code, 524);

    client
        .auth_plain("daniel", Some("tiger"))
        .await
        .context("auth_plain")?;

    daemon.stop().await?;
    Ok(())
}

/// Verifies that a mechanism listed only in `smtp_auth_mechanisms_without_tls`
/// is neither advertised nor accepted.
#[tokio::test]
async fn auth_without_tls_requires_enabled_mechanism() -> anyhow::Result<()> {
    let mut daemon = start_with_auth_config(Some(&["PLAIN"]), Some(&["LOGIN"])).await?;

    let mut client = daemon.smtp_client("localhost").await?;
    k9::assert_equal!(client.capabilities().get("AUTH"), None);

    let response = client
        .send_command(&Command::Auth {
            sasl_mech: "LOGIN".to_string(),
            initial_response: None,
        })
        .await?;
    k9::assert_equal!(response.code, 504);

    daemon.stop().await?;
    Ok(())
}

/// Tests that a list without PLAIN advertises only LOGIN and refuses PLAIN
#[tokio::test]
async fn smtp_auth_login_only() -> anyhow::Result<()> {
    let mut daemon = start(Some(&["LOGIN"])).await?;
    let mut client = daemon.smtp_client_starttls("localhost").await?;

    k9::assert_equal!(
        client
            .capabilities()
            .get("AUTH")
            .and_then(|cap| cap.param.as_deref()),
        Some("LOGIN")
    );

    match client.auth_plain("daniel", Some("tiger")).await {
        Err(ClientError::Rejected(response)) => {
            k9::assert_equal!(response.code, 504);
        }
        result => anyhow::bail!("expected a 504 rejection, got {result:?}"),
    }

    client
        .auth_login("daniel", Some("tiger"))
        .await
        .context("auth_login")?;

    daemon.stop().await?;
    Ok(())
}

/// Tests that an empty list disables AUTH entirely
#[tokio::test]
async fn smtp_auth_disabled() -> anyhow::Result<()> {
    let mut daemon = start(Some(&[])).await?;
    let mut client = daemon.smtp_client_starttls("localhost").await?;

    k9::assert_equal!(
        client
            .capabilities()
            .get("AUTH")
            .and_then(|cap| cap.param.as_deref()),
        None
    );

    match client.auth_plain("daniel", Some("tiger")).await {
        Err(ClientError::Rejected(response)) => {
            k9::assert_equal!(response.code, 504);
        }
        result => anyhow::bail!("expected a 504 rejection, got {result:?}"),
    }

    daemon.stop().await?;
    Ok(())
}
