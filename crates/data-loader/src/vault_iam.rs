//! AWS IAM login for Vault KV v2. Only the signed STS request goes to Vault.
//! Neither the AWS credentials nor the issued Vault token enter the KeySource.
use crate::AwsIamAuth;
use anyhow::{anyhow, ensure, Context};
use aws_config::default_provider::credentials::DefaultCredentialsChain;
use aws_config::meta::region::RegionProviderChain;
use aws_config::Region;
use aws_sdk_sts::config::endpoint::{DefaultResolver, Params, ResolveEndpoint};
use aws_sdk_sts::config::{Credentials, ProvideCredentials};
use aws_sigv4::http_request::{sign, SignableBody, SignableRequest, SigningSettings};
use aws_sigv4::sign::v4;
use data_encoding::BASE64;
use http::HeaderValue;
use kumo_chrono_helper::Instant;
use lru_cache::LruCache;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;
use url::Url;
use vaultrs::client::{Client, VaultClient, VaultClientSettingsBuilder};
use vaultrs::error::ClientError;

const BODY: &[u8] = b"Action=GetCallerIdentity&Version=2011-06-15";
const TIMEOUT: Duration = Duration::from_secs(30);

struct Session {
    client: Arc<VaultClient>,
    refresh_at: Instant,
}

// Separate authentication from secret caching. All paths for one Vault login
// share a session, but different roles, servers or signing settings never do.
type Slot = Arc<AsyncMutex<Option<Session>>>;
static SESSIONS: LazyLock<Mutex<LruCache<(Url, AwsIamAuth), Slot>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(128)));

impl AwsIamAuth {
    fn slot(&self, address: &Url) -> Slot {
        let key = (address.clone(), self.clone());
        let mut sessions = SESSIONS.lock();
        if let Some(slot) = sessions.get_mut(&key) {
            return slot.clone();
        }
        let slot = Slot::default();
        sessions.insert(key, slot.clone());
        slot
    }

    pub(super) async fn read(
        &self,
        address: &Url,
        mount: &str,
        path: &str,
    ) -> anyhow::Result<serde_json::Value> {
        timeout(
            TIMEOUT,
            self.read_with(address, mount, path, || self.credentials()),
        )
        .await
        .context("Vault AWS IAM login or KV read timed out")?
    }

    async fn credentials(&self) -> anyhow::Result<Credentials> {
        let region = RegionProviderChain::first_try(self.region.clone().map(Region::new))
            .or_default_provider()
            .or_else("us-east-1");
        DefaultCredentialsChain::builder()
            .region(region)
            .build()
            .await
            .provide_credentials()
            .await
            .context("resolving AWS credentials for Vault")
    }

    async fn read_with<F: Future<Output = anyhow::Result<Credentials>>>(
        &self,
        address: &Url,
        mount: &str,
        path: &str,
        credentials: impl Fn() -> F,
    ) -> anyhow::Result<serde_json::Value> {
        let slot = self.slot(address);
        let mut retried = false;
        loop {
            let client = {
                // Serialize logins for this identity only. Don't hold the
                // lock during KV reads, which can proceed concurrently.
                let mut current = slot.lock().await;
                match current.as_ref() {
                    Some(session) if Instant::now() < session.refresh_at => session.client.clone(),
                    _ => {
                        let session = self.login(address, credentials()).await?;
                        let client = session.client.clone();
                        *current = Some(session);
                        client
                    }
                }
            };
            match vaultrs::kv2::read(client.as_ref(), mount, path).await {
                Err(err) if invalid_token(&err) => {
                    // A revoked token can fail before its lease expires. A
                    // late error must not evict a more recent login.
                    let mut current = slot.lock().await;
                    if current
                        .as_ref()
                        .is_some_and(|s| Arc::ptr_eq(&s.client, &client))
                    {
                        *current = None;
                    }
                    if retried {
                        return Err(err.into());
                    }
                    retried = true;
                }
                result => return result.map_err(Into::into),
            }
        }
    }

    async fn login(
        &self,
        address: &Url,
        credentials: impl Future<Output = anyhow::Result<Credentials>>,
    ) -> anyhow::Result<Session> {
        ensure!(!self.role.trim().is_empty(), "Vault AWS IAM role is empty");
        ensure!(
            self.auth_mount.split('/').all(|segment| {
                !matches!(segment, "" | "." | "..")
                    && segment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            }),
            "invalid Vault AWS IAM auth_mount"
        );
        if let Some(id) = &self.server_id {
            ensure!(
                !id.trim().is_empty() && HeaderValue::from_str(id).is_ok(),
                "invalid Vault AWS IAM server_id"
            );
        }

        // Explicitly suppress vaultrs' VAULT_TOKEN fallback on the login request.
        let mut client = VaultClient::new(
            VaultClientSettingsBuilder::default()
                .address(address)
                .token("")
                .build()?,
        )?;
        let url = sts_url(self.region.as_deref()).await?;
        let headers = signed_headers(
            &url,
            self.region.as_deref().unwrap_or("us-east-1"),
            self.server_id.as_deref(),
            credentials.await?,
            SystemTime::now(),
        )?;
        let start = Instant::now();
        let auth = vaultrs::auth::aws::iam_login(
            &client,
            &self.auth_mount,
            "POST",
            &BASE64.encode(url.as_str().as_bytes()),
            &BASE64.encode(&headers),
            &BASE64.encode(BODY),
            Some(&self.role),
        )
        .await
        .context("Vault AWS IAM login failed")?;
        ensure!(
            !auth.client_token.trim().is_empty()
                && HeaderValue::from_str(&auth.client_token).is_ok(),
            "Vault AWS IAM login returned an invalid client token"
        );
        client.set_token(&auth.client_token);
        // Leave 10% of the lease (at most one minute) for clock skew and I/O.
        // A zero lease is usable for this read only.
        let lease = Duration::from_secs(auth.lease_duration);
        let margin = Duration::from_millis(auth.lease_duration.min(600) * 100);
        Ok(Session {
            client: Arc::new(client),
            refresh_at: start.saturating_add(lease.saturating_sub(margin)),
        })
    }
}

fn invalid_token(err: &ClientError) -> bool {
    matches!(err, ClientError::APIError { code: 403, errors }
        if errors.iter().any(|s| s == "invalid token"))
}

// Vault defaults to global STS, signed for us-east-1. For regional STS use
// the SDK's partition-aware endpoint rules, independently of credential lookup.
async fn sts_url(region: Option<&str>) -> anyhow::Result<Url> {
    let Some(region) = region else {
        return Ok(Url::parse("https://sts.amazonaws.com/")?);
    };
    let params = Params::builder().region(region).build()?;
    let endpoint = DefaultResolver::new()
        .resolve_endpoint(&params)
        .await
        .map_err(|e| anyhow!("resolving regional STS endpoint: {e}"))?;
    Ok(Url::parse(endpoint.url())?)
}

fn signed_headers(
    url: &Url,
    region: &str,
    server_id: Option<&str>,
    credentials: Credentials,
    time: SystemTime,
) -> anyhow::Result<Vec<u8>> {
    let identity = credentials.into();
    let params = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name("sts")
        .time(time)
        .settings(SigningSettings::default())
        .build()?
        .into();

    let mut headers = BTreeMap::from([
        ("Host", [url.host_str().context("missing STS host")?]),
        (
            "Content-Type",
            ["application/x-www-form-urlencoded; charset=utf-8"],
        ),
    ]);
    if let Some(id) = server_id {
        headers.insert("X-Vault-AWS-IAM-Server-ID", [id]);
    }
    let request = SignableRequest::new(
        "POST",
        url.as_str(),
        headers.iter().map(|(&name, &[value])| (name, value)),
        SignableBody::Bytes(BODY),
    )?;
    let signature = sign(request, &params)?;
    for (name, value) in signature.output().headers() {
        headers.insert(name, [value]);
    }
    Ok(serde_json::to_vec(&headers)?)
}

#[cfg(test)]
mod tests;
