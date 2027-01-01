use super::*;
use crate::{KeySource, VaultAuth};
use mockito::{Matcher, Mock, Server};
use serde_json::{json, Value};

fn iam() -> AwsIamAuth {
    AwsIamAuth {
        role: "reader".into(),
        auth_mount: "workloads".into(),
        region: Some("us-west-2".into()),
        server_id: Some("vault.example.com".into()),
    }
}

#[test]
fn iam_does_not_inflate_the_key_source_future() {
    // SMTP workers can nest this future several times. Inlining the AWS
    // credential chain here grew it from about 1 KiB to 12 KiB, overflowing
    // the worker stack even for callers that never use Vault.
    let source = KeySource::File("example.pem".into());
    let size = std::mem::size_of_val(&source.get());
    assert!(size < 4096, "KeySource::get future is {size} bytes");
}

async fn credentials() -> anyhow::Result<Credentials> {
    Ok(Credentials::new(
        "example-id",
        "example-key",
        Some("temporary-example".into()),
        None,
        "test",
    ))
}

#[tokio::test]
async fn signing_and_endpoints() -> anyhow::Result<()> {
    let auth = iam();
    let url = sts_url(auth.region.as_deref()).await?;
    assert_eq!(url.as_str(), "https://sts.us-west-2.amazonaws.com/");
    let global = sts_url(None).await?;
    assert_eq!(global.as_str(), "https://sts.amazonaws.com/");
    assert_eq!(
        sts_url(Some("cn-north-1")).await?.as_str(),
        "https://sts.cn-north-1.amazonaws.com.cn/"
    );
    assert!(sts_url(Some("bad/region")).await.is_err());

    // Fixed time and dummy credentials, cross-checked against botocore.
    let time = SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(1767323045))
        .unwrap();
    let headers: Value = serde_json::from_slice(&signed_headers(
        &url,
        "us-west-2",
        auth.server_id.as_deref(),
        credentials().await?,
        time,
    )?)?;
    assert_eq!(headers["X-Vault-AWS-IAM-Server-ID"][0], "vault.example.com");
    assert_eq!(headers["x-amz-security-token"][0], "temporary-example");
    assert_eq!(headers["x-amz-date"][0], "20260102T030405Z");
    assert_eq!(headers["authorization"][0], concat!(
        "AWS4-HMAC-SHA256 Credential=example-id/20260102/us-west-2/sts/aws4_request, ",
        "SignedHeaders=content-type;host;x-amz-date;x-amz-security-token;x-vault-aws-iam-server-id, ",
        "Signature=a4c0a32bbf7f4187ffdf5608fe82e1325aeffeab3dd4cc67f27389077640fd74"
    ));
    let headers: Value = serde_json::from_slice(&signed_headers(
        &global,
        "us-east-1",
        None,
        Credentials::new("example-id", "example-key", None, None, "test"),
        time,
    )?)?;
    assert!(headers.get("x-amz-security-token").is_none());
    assert!(headers.get("X-Vault-AWS-IAM-Server-ID").is_none());
    assert_eq!(
        headers["authorization"][0],
        concat!(
            "AWS4-HMAC-SHA256 Credential=example-id/20260102/us-east-1/sts/aws4_request, ",
            "SignedHeaders=content-type;host;x-amz-date, ",
            "Signature=6c58f91d4eb7aa4e2d008acb34d3987680e9e8ee7a49d076cacb70d6bf2bb015"
        )
    );
    Ok(())
}

#[tokio::test]
async fn lua_options() -> anyhow::Result<()> {
    let lua = mlua::Lua::new();
    let table = lua
        .load(
            r#"return {
                vault_mount = 'secret', vault_path = 'example',
                vault_auth = { method = 'aws_iam', role = 'reader' },
            }"#,
        )
        .eval::<mlua::Value>()?;
    let source: KeySource = config::from_lua_value(&lua, table)?;
    let KeySource::Vault {
        vault_auth: Some(auth),
        vault_token: None,
        vault_key,
        ..
    } = source
    else {
        panic!("expected IAM auth");
    };
    let VaultAuth::AwsIam(auth) = *auth;
    assert_eq!(auth.auth_mount, "aws");
    assert_eq!(vault_key, "key");
    assert!(auth.region.is_none());
    assert!(auth.server_id.is_none());

    let mut config = json!({
        "vault_mount": "secret", "vault_path": "example", "vault_token": "dummy-token",
        "vault_auth": {"method": "aws_iam", "role": "reader"}
    });
    let source = serde_json::from_value::<KeySource>(config.clone())?;
    let err = format!("{:#}", source.get().await.unwrap_err());
    assert!(err.contains("mutually exclusive"));
    assert!(!err.contains("dummy-token"));
    for invalid in [
        json!({"method": "aws_iam"}),
        json!({"method": "unknown", "role": "reader"}),
        json!({"method": "aws_iam", "role": "reader", "typo": true}),
    ] {
        config["vault_auth"] = invalid;
        assert!(serde_json::from_value::<KeySource>(config.clone()).is_err());
    }
    Ok(())
}

#[tokio::test]
async fn validate_before_resolving_credentials() -> anyhow::Result<()> {
    let address = Url::parse("https://vault.example.com")?;
    let mut empty_role = iam();
    empty_role.role.clear();
    let mut bad_mount = iam();
    bad_mount.auth_mount = "../other".into();
    let mut bad_header = iam();
    bad_header.server_id = Some("invalid\r\n".into());
    for (auth, field) in [
        (empty_role, "role"),
        (bad_mount, "auth_mount"),
        (bad_header, "server_id"),
    ] {
        let err = auth
            .read_with(&address, "kv", "key", || async {
                panic!("unexpected credential lookup")
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains(field));
    }
    Ok(())
}

fn login(server: &mut Server, role: &str, token: &str, lease: u64) -> Mock {
    server
        .mock("POST", "/v1/auth/workloads/login")
        .match_query(Matcher::Any)
        .match_header("x-vault-token", Matcher::Missing)
        .match_body(Matcher::PartialJson(json!({
            "role": role,
            "iam_http_request_method": "POST",
            "iam_request_url": BASE64.encode(b"https://sts.us-west-2.amazonaws.com/"),
            "iam_request_body": BASE64.encode(BODY),
        })))
        .with_body(
            json!({
                "request_id": "login", "lease_id": "", "renewable": false, "lease_duration": 0,
                "auth": {
                    "client_token": token, "accessor": "", "policies": [], "token_policies": [],
                    "lease_duration": lease, "renewable": true, "entity_id": "",
                    "token_type": "service", "orphan": true
                }
            })
            .to_string(),
        )
}

fn kv(server: &mut Server, path: &str, token: &str) -> Mock {
    server
        .mock("GET", format!("/v1/kv/data/{path}").as_str())
        .match_query(Matcher::Any)
        .match_header("x-vault-token", token)
        .with_body(
            json!({
                "request_id": "read", "lease_id": "", "renewable": false, "lease_duration": 0,
                "data": {"data": {"key": "result"}, "metadata": {
                    "created_time": "", "deletion_time": "", "destroyed": false, "version": 1
                }}
            })
            .to_string(),
        )
}

#[tokio::test]
async fn concurrent_reads_share_one_login_until_refresh() -> anyhow::Result<()> {
    let mut server = Server::new_with_opts_async(Default::default()).await;
    let addr = Url::parse(&server.url())?;
    let auth = iam();
    let first = login(&mut server, "reader", "first", 100)
        .create_async()
        .await;
    let a = kv(&mut server, "a", "first").create_async().await;
    let b = kv(&mut server, "b", "first").create_async().await;
    let (one, two) = tokio::try_join!(
        auth.read_with(&addr, "kv", "a", credentials),
        auth.read_with(&addr, "kv", "b", credentials)
    )?;
    assert_eq!(one["key"], "result");
    assert_eq!(two["key"], "result");
    first.assert_async().await;
    a.assert_async().await;
    b.assert_async().await;

    let other = AwsIamAuth {
        role: "other".into(),
        ..auth.clone()
    };
    let different_role = login(&mut server, "other", "different", 100)
        .create_async()
        .await;
    let read = kv(&mut server, "c", "different").create_async().await;
    other.read_with(&addr, "kv", "c", credentials).await?;
    different_role.assert_async().await;
    read.assert_async().await;

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(91)).await;
    tokio::time::resume();
    let refresh = login(&mut server, "reader", "new", 100)
        .create_async()
        .await;
    let after = kv(&mut server, "a", "new").create_async().await;
    auth.read_with(&addr, "kv", "a", credentials).await?;
    refresh.assert_async().await;
    after.assert_async().await;
    first.assert_async().await;
    Ok(())
}

#[tokio::test]
async fn invalid_and_unleased_tokens_are_not_reused() -> anyhow::Result<()> {
    let mut server = Server::new_with_opts_async(Default::default()).await;
    let addr = Url::parse(&server.url())?;
    let auth = iam();
    let invalid = login(&mut server, "reader", "", 300).create_async().await;
    let err = auth
        .read_with(&addr, "kv", "a", credentials)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("invalid client token"));
    invalid.assert_async().await;

    for token in ["one-use", "fresh"] {
        let issued = login(&mut server, "reader", token, 0).create_async().await;
        let read = kv(&mut server, "a", token).create_async().await;
        auth.read_with(&addr, "kv", "a", credentials).await?;
        issued.assert_async().await;
        read.assert_async().await;
    }
    Ok(())
}

#[tokio::test]
async fn only_retry_invalid_tokens_and_only_once() -> anyhow::Result<()> {
    let mut server = Server::new_with_opts_async(Default::default()).await;
    let addr = Url::parse(&server.url())?;
    let auth = iam();
    let login = login(&mut server, "reader", "issued", 300)
        .expect(2)
        .create_async()
        .await;
    let denied = kv(&mut server, "denied", "issued")
        .with_status(403)
        .with_body(r#"{"errors":["permission denied"]}"#)
        .create_async()
        .await;
    let revoked = kv(&mut server, "revoked", "issued")
        .with_status(403)
        .with_body(r#"{"errors":["invalid token","permission denied"]}"#)
        .expect(2)
        .create_async()
        .await;
    for path in ["denied", "revoked"] {
        let err = auth
            .read_with(&addr, "kv", path, credentials)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
        assert!(!format!("{err:#}").contains("issued"));
    }
    login.assert_async().await;
    denied.assert_async().await;
    revoked.assert_async().await;
    Ok(())
}
