use dns_resolver::Resolver;
use futures::future::BoxFuture;
use hickory_resolver::proto::rr::Name;
use kumo_chrono_helper::Instant;
use policy::MtaStsPolicy;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

lruttl::declare_cache! {
/// Caches MTA-STS policy information by domain
static CACHE: LruCacheWithTtl<Name, CachedPolicy>::new("mta_sts_policy", 64 * 1024);
}

lruttl::declare_cache! {
/// Caches the error from a failed policy discovery by domain
static FAILED_DISCOVERY: LruCacheWithTtl<Name, String>::new("mta_sts_failed_discovery", 64 * 1024);
}

/// How long a failed policy discovery for a domain is remembered before
/// discovery is attempted again.
pub const DISCOVERY_RETRY: Duration = Duration::from_secs(300);

pub mod dns;
pub mod policy;

#[derive(Clone, Debug)]
struct CachedPolicy {
    pub id: String,
    pub policy: Arc<MtaStsPolicy>,
}

struct Getter {}

impl policy::Get for Getter {
    fn http_get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, anyhow::Result<String>> {
        Box::pin(async move {
            let response = kumo_http_client::builder()
                // <https://datatracker.ietf.org/doc/html/rfc8461#section-3.3>
                // HTTP 3xx redirects MUST NOT be followed
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(20))
                .build()?
                .request(reqwest::Method::GET, url)
                .send()
                .await?;

            // <https://datatracker.ietf.org/doc/html/rfc8461#section-3.3>
            // Policies fetched via HTTPS are only valid if the HTTP
            // response code is 200 (OK)
            let status = response.status();
            if status != reqwest::StatusCode::OK {
                anyhow::bail!("failed to GET {url}: {status}");
            }

            // <https://datatracker.ietf.org/doc/html/rfc8461#section-3.2>
            // senders SHOULD validate that the media type is "text/plain"
            // to guard against cases where web servers allow untrusted users
            // to host non-text content.
            // We need to do some manual grubbing about for this, as reqwest's
            // Response::text() method doesn't verify that the type is textual,
            // just whether it decodes as text, which is precisely what we're
            // trying to guard against.

            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .ok_or_else(|| anyhow::anyhow!("missing required Content-Type header"))?;

            let content_type = content_type.to_str()?;

            let ct = if let Some((ct, _)) = content_type.split_once(';') {
                ct.trim()
            } else {
                content_type.trim()
            };
            if ct != "text/plain" {
                anyhow::bail!("Content-Type must be text/plain, got {content_type}");
            }

            Ok(response.text().await?)
        })
    }
}

/// Test hook. When set, [`get_policy_for_domain`] serves policies from this
/// fixed map instead of performing live DNS TXT + HTTPS fetching. A domain
/// absent from the map resolves to an error, exactly like a domain that
/// publishes no MTA-STS record.
static TEST_POLICIES: Mutex<Option<Arc<BTreeMap<String, Arc<MtaStsPolicy>>>>> = Mutex::new(None);

/// Install a fixed set of MTA-STS policies, keyed by policy domain (no trailing
/// dot), for use in tests. While installed, all policy resolution is served
/// from this map without touching the network.
pub fn set_test_policies(policies: BTreeMap<String, MtaStsPolicy>) {
    let map = policies
        .into_iter()
        .map(|(domain, policy)| (domain, Arc::new(policy)))
        .collect();
    *TEST_POLICIES.lock().unwrap() = Some(Arc::new(map));
}

pub async fn get_policy_for_domain(
    policy_domain: &str,
    resolver: Option<&dyn Resolver>,
) -> anyhow::Result<Arc<MtaStsPolicy>> {
    if let Some(policies) = TEST_POLICIES.lock().unwrap().clone() {
        let domain = policy_domain.trim_end_matches('.');
        return policies
            .get(domain)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no MTA-STS policy for {domain}"));
    }

    match resolver {
        Some(resolver) => get_policy_for_domain_impl(policy_domain, resolver, &Getter {}).await,
        None => {
            let resolver = dns_resolver::get_resolver();
            get_policy_for_domain_impl(policy_domain, &**resolver, &Getter {}).await
        }
    }
}

fn cache_lookup(name: &Name) -> Option<CachedPolicy> {
    CACHE.get(name)
}

async fn get_policy_for_domain_impl(
    policy_domain: &str,
    resolver: &dyn Resolver,
    getter: &dyn policy::Get,
) -> anyhow::Result<Arc<MtaStsPolicy>> {
    let name = Name::from_str_relaxed(policy_domain)?.to_lowercase();

    let cached = cache_lookup(&name);

    if let Some(cached) = &cached {
        // Removal of the DNS record does not invalidate our
        // cached result, only updating it with a different id
        let still_valid = dns::resolve_dns_record(policy_domain, resolver)
            .await
            .map(|r| cached.id == r.id)
            .unwrap_or(true);

        if still_valid {
            return Ok(Arc::clone(&cached.policy));
        }
    }

    // A recent discovery failure is retried only after DISCOVERY_RETRY. An
    // unexpired cached policy remains active during discovery failures (RFC
    // 8461 section 5.1); without one, the error is returned.
    let failure = match FAILED_DISCOVERY.get(&name) {
        Some(error) => anyhow::anyhow!("{error}"),
        None => match discover_policy(policy_domain, resolver, getter).await {
            Ok((id, policy)) => {
                // max_age comes from the remote domain's policy and is capped
                // on parse to the RFC 8461 limit of about a year. The addition
                // saturates anyway rather than panicking.
                let expires = Instant::now().saturating_add(Duration::from_secs(policy.max_age));
                CACHE
                    .insert(
                        name,
                        CachedPolicy {
                            id,
                            policy: Arc::clone(&policy),
                        },
                        expires,
                    )
                    .await;
                return Ok(policy);
            }
            Err(err) => {
                FAILED_DISCOVERY
                    .insert(
                        name,
                        format!("{err:#}"),
                        Instant::now().saturating_add(DISCOVERY_RETRY),
                    )
                    .await;
                err
            }
        },
    };

    match cached {
        Some(cached) => Ok(cached.policy),
        None => Err(failure),
    }
}

/// Fetches the TXT record id and the policy for `policy_domain`.
async fn discover_policy(
    policy_domain: &str,
    resolver: &dyn Resolver,
    getter: &dyn policy::Get,
) -> anyhow::Result<(String, Arc<MtaStsPolicy>)> {
    let record = dns::resolve_dns_record(policy_domain, resolver).await?;
    let policy = policy::load_policy_for_domain(policy_domain, getter).await?;
    Ok((record.id, Arc::new(policy)))
}

#[cfg(test)]
mod cache_test {
    use super::*;
    use dns_resolver::TestResolver;
    use policy::test::TestGetter;
    use policy::PolicyMode;

    #[tokio::test]
    async fn cached_policy_survives_txt_lookup_failure() {
        let domain = "cached-enforce.example.com";
        let resolver = TestResolver::default()
            .with_txt("_mta-sts.cached-enforce.example.com", "v=STSv1; id=one;")
            .unwrap();
        let getter = TestGetter::new([(
            "https://mta-sts.cached-enforce.example.com/.well-known/mta-sts.txt",
            "version: STSv1\nmode: enforce\nmx: mail.example.com\nmax_age: 86400",
        )]);
        let fetched = get_policy_for_domain_impl(domain, &resolver, &getter)
            .await
            .unwrap();
        k9::assert_equal!(fetched.mode, PolicyMode::Enforce);

        // With DNS failing and the policy host unreachable, the cached policy
        // is still returned.
        let failing = TestResolver::default()
            .with_servfail("_mta-sts.cached-enforce.example.com")
            .unwrap();
        let cached = get_policy_for_domain_impl(domain, &failing, &TestGetter::new([]))
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&fetched, &cached));
    }

    #[tokio::test]
    async fn cached_policy_survives_failed_refresh() {
        let domain = "refresh.example.com";
        let resolver = TestResolver::default()
            .with_txt("_mta-sts.refresh.example.com", "v=STSv1; id=one;")
            .unwrap();
        let getter = TestGetter::new([(
            "https://mta-sts.refresh.example.com/.well-known/mta-sts.txt",
            "version: STSv1\nmode: enforce\nmx: mail.example.com\nmax_age: 86400",
        )]);
        let fetched = get_policy_for_domain_impl(domain, &resolver, &getter)
            .await
            .unwrap();

        // A changed id triggers a refresh attempt.
        let changed = TestResolver::default()
            .with_txt("_mta-sts.refresh.example.com", "v=STSv1; id=two;")
            .unwrap();
        // The empty getter makes the refresh attempt fail.
        let cached = get_policy_for_domain_impl(domain, &changed, &TestGetter::new([]))
            .await
            .unwrap();
        // The failed refresh falls back to the policy already cached.
        assert!(Arc::ptr_eq(&fetched, &cached));
    }

    #[tokio::test]
    async fn failed_discovery_is_not_retried() {
        let domain = "unreachable.example.com";
        let resolver = TestResolver::default()
            .with_txt("_mta-sts.unreachable.example.com", "v=STSv1; id=one;")
            .unwrap();
        let err = get_policy_for_domain_impl(domain, &resolver, &TestGetter::new([]))
            .await
            .unwrap_err();
        k9::assert_equal!(
            format!("{err:#}"),
            "404 https://mta-sts.unreachable.example.com/.well-known/mta-sts.txt"
        );

        // The second lookup finds the earlier failure in FAILED_DISCOVERY and
        // returns it without calling the getter, even though it would succeed now.
        let getter = TestGetter::new([(
            "https://mta-sts.unreachable.example.com/.well-known/mta-sts.txt",
            "version: STSv1\nmode: enforce\nmx: mail.example.com\nmax_age: 86400",
        )]);
        let err = get_policy_for_domain_impl(domain, &resolver, &getter)
            .await
            .unwrap_err();
        k9::assert_equal!(
            format!("{err:#}"),
            "404 https://mta-sts.unreachable.example.com/.well-known/mta-sts.txt"
        );
    }
}

/*
#[cfg(test)]
mod test {
    use super::*;

    #[tokio::test]
    async fn get_gmail_policy() {
        k9::snapshot!(
            get_policy_for_domain("gmail.com").await.unwrap(),
            r#"
MtaStsPolicy {
    mode: Enforce,
    mx: [
        "gmail-smtp-in.l.google.com",
        "*.gmail-smtp-in.l.google.com",
    ],
    max_age: 86400,
    fields: {},
}
"#
        );
    }
}
*/
