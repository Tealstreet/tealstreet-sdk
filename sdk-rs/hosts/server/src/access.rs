//! Cloudflare Access authentication for the release-proof endpoints.
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde::Deserialize;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// Fetched again after this, beside the requests that go on with the keys at hand.
const KEY_REFRESH_AFTER: Duration = Duration::from_secs(300);
/// Keys older than this are not used. Until then a failed fetch refuses nobody: every lease
/// renewal passes here, and the shortest lease lasts 45 seconds.
const KEY_MAX_AGE: Duration = Duration::from_secs(3_600);
const KEY_RETRY_EVERY: Duration = Duration::from_secs(5);
/// Anyone can name a key we don't know, so those ask less often.
const UNKNOWN_KEY_RETRY_EVERY: Duration = Duration::from_secs(30);
const MAX_KEY_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug)]
pub struct Config {
    issuer: String,
    audience: String,
    /// Client ids of the router's service logins. Empty refuses what only the router may ask.
    routers: Vec<String>,
}

impl Config {
    pub fn parse(domain: Option<&str>, audience: Option<&str>) -> Option<Self> {
        let domain = domain?.to_ascii_lowercase();
        let team = domain.strip_suffix(".cloudflareaccess.com")?;
        let audience = audience?;
        if team.is_empty()
            || team.len() > 63
            || team.starts_with('-')
            || team.ends_with('-')
            || !team.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            || audience.is_empty()
            || audience.len() > 256
            || !audience.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return None;
        }
        Some(Self {
            issuer: format!("https://{domain}"),
            audience: audience.into(),
            routers: Vec::new(),
        })
    }

    /// `ids` is a comma-separated list, as two of them overlap during a rotation. One malformed
    /// entry empties it: a list nobody can trust admits nobody.
    pub fn with_routers(mut self, ids: Option<&str>) -> Self {
        let ids: Vec<&str> = ids.unwrap_or_default().split(',').map(str::trim).collect();
        let valid = |id: &&str| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
        };
        if ids.iter().all(valid) {
            self.routers = ids.into_iter().map(str::to_owned).collect();
        }
        self
    }
}

struct Keys {
    set: JwkSet,
    fetched: Option<Instant>,
    attempted: Option<Instant>,
    /// Closed when the fetch that runs now is over.
    fetching: Option<tokio::sync::watch::Receiver<()>>,
}

impl Keys {
    fn older_than(&self, age: Duration) -> bool {
        self.fetched.is_none_or(|at| at.elapsed() >= age)
    }

    fn store(&mut self, set: Option<JwkSet>) {
        match set {
            Some(set) => {
                self.set = set;
                self.fetched = Some(Instant::now());
            }
            None => crate::state::Log::warn(&format!(
                "Access keys not refreshed; the ones in use are {} s old",
                self.fetched.map_or(0, |at| at.elapsed().as_secs())
            )),
        }
    }
}

pub struct Verifier {
    config: Option<Config>,
    client: Option<reqwest::Client>,
    keys: Arc<tokio::sync::Mutex<Keys>>,
}

impl Verifier {
    pub fn new(config: Option<Config>) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(2))
            .build()
            .ok();
        if config.is_none() || client.is_none() {
            crate::state::Log::warn(
                "release proof disabled: Access team domain or AUD missing or invalid, or verifier unavailable",
            );
        }
        if config
            .as_ref()
            .is_some_and(|config| config.routers.is_empty())
        {
            crate::state::Log::warn(
                "user stop disabled: TEALSTREET_ACCESS_ROUTER_CLIENT_IDS missing or invalid",
            );
        }
        Self {
            config,
            client,
            keys: Arc::new(tokio::sync::Mutex::new(Keys {
                set: JwkSet { keys: Vec::new() },
                fetched: None,
                attempted: None,
                fetching: None,
            })),
        }
    }

    pub async fn verify(&self, token: &str) -> bool {
        self.verify_with(token, |client, issuer| async move {
            fetch_keys(&client, &issuer).await
        })
        .await
    }

    /// `verify`, and the token is one of the router's own service logins.
    pub async fn verify_router(&self, token: &str) -> bool {
        let claims = self
            .claims_with(token, |client, issuer| async move {
                fetch_keys(&client, &issuer).await
            })
            .await;
        let Some((config, claims)) = self.config.as_ref().zip(claims) else {
            return false;
        };
        // Access names a service login by its client id here. A person's login has no such name.
        claims
            .common_name
            .as_str()
            .is_some_and(|name| config.routers.iter().any(|router| router == name))
    }

    async fn verify_with<F, Fut>(&self, token: &str, fetch: F) -> bool
    where
        F: FnOnce(reqwest::Client, String) -> Fut,
        Fut: std::future::Future<Output = Option<JwkSet>> + Send + 'static,
    {
        self.claims_with(token, fetch).await.is_some()
    }

    async fn claims_with<F, Fut>(&self, token: &str, fetch: F) -> Option<Claims>
    where
        F: FnOnce(reqwest::Client, String) -> Fut,
        Fut: std::future::Future<Output = Option<JwkSet>> + Send + 'static,
    {
        let (Some(config), Some(client)) = (&self.config, &self.client) else {
            return None;
        };
        if token.len() > 16 * 1024 {
            return None;
        }
        let Ok(header) = decode_header(token) else {
            return None;
        };
        if header.alg != Algorithm::RS256 {
            return None;
        }
        let Some(kid) = header.kid.filter(|kid| !kid.is_empty() && kid.len() <= 256) else {
            return None;
        };
        let mut keys = self.keys.lock().await;
        let usable = !keys.older_than(KEY_MAX_AGE) && keys.set.find(&kid).is_some();
        let due = keys.older_than(KEY_REFRESH_AFTER);
        let wait = if due {
            KEY_RETRY_EVERY
        } else {
            UNKNOWN_KEY_RETRY_EVERY
        };
        let mut fetching = keys
            .fetching
            .clone()
            .filter(|running| running.has_changed().is_ok());
        if fetching.is_none()
            && (due || !usable)
            && keys.attempted.is_none_or(|at| at.elapsed() >= wait)
        {
            keys.attempted = Some(Instant::now());
            let (running, over) = tokio::sync::watch::channel(());
            let fetched = fetch(client.clone(), config.issuer.clone());
            let shared = self.keys.clone();
            tokio::spawn(async move {
                let set = fetched.await;
                shared.lock().await.store(set);
                drop(running);
            });
            keys.fetching = Some(over.clone());
            fetching = Some(over);
        }
        // Only who can't go on without new keys waits for them, and never with the lock.
        if !usable && let Some(mut running) = fetching {
            drop(keys);
            let _ = running.changed().await;
            keys = self.keys.lock().await;
        }
        if keys.older_than(KEY_MAX_AGE) {
            return None;
        }
        let Some(key) = keys
            .set
            .find(&kid)
            .and_then(|key| DecodingKey::from_jwk(key).ok())
        else {
            return None;
        };
        validate(token, &key, config)
    }
}

#[derive(Deserialize)]
struct Claims {
    exp: u64,
    iss: String,
    #[serde(default, deserialize_with = "deserialize_not_before")]
    nbf: Option<u64>,
    /// Any shape: only `verify_router` reads it, and a login without one stays valid.
    #[serde(default)]
    common_name: serde_json::Value,
}

fn deserialize_not_before<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    u64::deserialize(deserializer).map(Some)
}

fn validate(token: &str, key: &DecodingKey, config: &Config) -> Option<Claims> {
    let mut validation = Validation::new(Algorithm::RS256);
    validation.leeway = 0;
    validation.validate_nbf = true;
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    validation.set_audience(&[&config.audience]);
    validation.set_issuer(&[&config.issuer]);
    decode::<Claims>(token, key, &validation)
        .ok()
        .map(|token| token.claims)
        .filter(|claims| {
            let now = crate::accounts::now_ms() / 1000;
            claims.iss == config.issuer
                && claims.exp > now
                && claims.nbf.is_none_or(|not_before| not_before <= now)
        })
}

async fn fetch_keys(client: &reqwest::Client, issuer: &str) -> Option<JwkSet> {
    let mut response = client
        .get(format!("{issuer}/cdn-cgi/access/certs"))
        .send()
        .await
        .ok()?;
    if response.status() != reqwest::StatusCode::OK
        || response
            .content_length()
            .is_some_and(|n| n > MAX_KEY_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > MAX_KEY_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let keys: JwkSet = serde_json::from_slice(&bytes).ok()?;
    (!keys.keys.is_empty() && keys.keys.len() <= 64).then_some(keys)
}

/// At most forty immediately, then ten per second per peer; bounded source map.
pub struct Limiter<K = IpAddr>(std::sync::Mutex<HashMap<K, (Instant, f64)>>, f64, f64);

impl Default for Limiter {
    fn default() -> Self {
        Self(Default::default(), 40., 10.)
    }
}

impl Limiter {
    /// Refused heartbeat requests stay separate from authenticated per-user budgets and proofs.
    pub fn router_heartbeats() -> Self {
        Self(Default::default(), 1024., 512.)
    }
    /// Idle asks, one for each idle user now and then, apart from the proofs a connect waits for.
    pub fn idle_asks() -> Self {
        Self(Default::default(), 128., 50.)
    }
    pub fn allow(&self, peer: IpAddr) -> bool {
        self.take(peer.to_canonical(), 1024)
    }
}

impl<K: std::hash::Hash + Eq> Limiter<K> {
    /// `burst` at once, then `per_second`, for each key.
    pub fn keyed(burst: f64, per_second: f64) -> Self {
        Self(Default::default(), burst, per_second)
    }
    /// One token of `source`'s own budget; at most `most` sources are tracked at once.
    pub fn take(&self, source: K, most: usize) -> bool {
        let mut sources = self.0.lock().unwrap();
        let now = Instant::now();
        sources.retain(|_, (last, _)| now.duration_since(*last) < Duration::from_secs(60));
        if !sources.contains_key(&source) && sources.len() >= most {
            return false;
        }
        let (at, tokens) = sources.entry(source).or_insert((now, self.1));
        *tokens = (*tokens + now.duration_since(*at).as_secs_f64() * self.2).min(self.1);
        *at = now;
        if *tokens < 1. {
            return false;
        }
        *tokens -= 1.;
        true
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header, encode};
    use serde_json::{Value, json};

    // Public test-only key material, never trusted by the production verifier.
    pub(crate) fn fixture() -> (&'static EncodingKey, JwkSet) {
        static KEY: std::sync::OnceLock<EncodingKey> = std::sync::OnceLock::new();
        let key = KEY.get_or_init(|| {
            EncodingKey::from_rsa_der(include_bytes!(
                "../tests/fixtures/access-test-signing-key.der"
            ))
        });
        (
            key,
            serde_json::from_str(include_str!("../tests/fixtures/access-test-jwks.json")).unwrap(),
        )
    }

    pub(crate) fn token(patch: Value, kid: &str) -> String {
        let (key, _) = fixture();
        let now = crate::accounts::now_ms() / 1000;
        let mut claims =
            json!({"iss":"https://test-team.cloudflareaccess.com","aud":["abcdef"],"exp":now+3600});
        claims
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(kid.into());
        encode(&header, &claims, key).unwrap()
    }

    pub(crate) async fn verifier() -> Verifier {
        verifier_for(Some("router-1.access,router-2.access")).await
    }

    pub(crate) async fn verifier_for(routers: Option<&str>) -> Verifier {
        let config = Config::parse(Some("test-team.cloudflareaccess.com"), Some("abcdef"));
        let verifier = Verifier::new(config.map(|config| config.with_routers(routers)));
        let mut keys = verifier.keys.lock().await;
        keys.set = fixture().1;
        keys.fetched = Some(Instant::now());
        keys.attempted = Some(Instant::now());
        drop(keys);
        verifier
    }

    #[test]
    fn config_rejects_urls_paths_userinfo_ports_and_nonhex_audiences() {
        assert!(Config::parse(Some("test-team.cloudflareaccess.com"), Some("abcdef")).is_some());
        for domain in [
            "https://test-team.cloudflareaccess.com",
            "test-team.cloudflareaccess.com/path",
            "test-team.cloudflareaccess.com:443",
            "user@test-team.cloudflareaccess.com",
            "test-team.cloudflareaccess.com.evil",
            "test.team.cloudflareaccess.com",
            "-test.cloudflareaccess.com",
            "test_.cloudflareaccess.com",
            "test.cloudflareaccess.com/",
            "",
        ] {
            assert!(
                Config::parse(Some(domain), Some("abcdef")).is_none(),
                "{domain}"
            );
        }
        for aud in [None, Some(""), Some("not-hex"), Some("a b")] {
            assert!(Config::parse(Some("test-team.cloudflareaccess.com"), aud).is_none());
        }
        assert!(Config::parse(None, Some("abcdef")).is_none());
    }

    #[tokio::test]
    async fn only_the_configured_routers_pass_as_the_router() {
        let named = |name: Value| token(json!({ "common_name": name }), "test");
        let own = verifier().await;
        for name in ["router-1.access", "router-2.access"] {
            assert!(own.verify_router(&named(json!(name))).await, "{name}");
        }
        for name in [
            json!("someone-else.access"),
            json!("router-1"),
            json!("Router-1.access"),
            json!("router-1.access,router-2.access"),
            json!(""),
            json!(null),
            json!(["router-1.access"]),
        ] {
            let other = named(name.clone());
            assert!(own.verify(&other).await, "{name} is a valid login");
            assert!(!own.verify_router(&other).await, "{name}");
        }
        assert!(!own.verify_router(&token(json!({}), "test")).await);
        let expired = token(json!({"common_name":"router-1.access","exp":1}), "test");
        assert!(!own.verify_router(&expired).await);
        for routers in [None, Some(""), Some(","), Some("router-1.access, bad id")] {
            let nobody = verifier_for(routers).await;
            for name in ["router-1.access", ""] {
                let login = named(json!(name));
                assert!(nobody.verify(&login).await);
                assert!(!nobody.verify_router(&login).await, "{routers:?} {name}");
            }
        }
    }

    #[tokio::test]
    async fn verifies_signature_issuer_audience_and_expiry_without_accepting_proxy_tokens() {
        let verifier = verifier().await;
        assert!(verifier.verify(&token(json!({}), "test")).await);
        assert!(
            verifier
                .verify(&token(json!({"aud":["other","abcdef"]}), "test"))
                .await
        );
        for claims in [
            json!({"iss":"https://other.cloudflareaccess.com"}),
            json!({"aud":["different"]}),
            json!({"aud":null}),
            json!({"exp":1}),
            json!({"nbf":crate::accounts::now_ms()/1000+3600}),
        ] {
            assert!(
                !verifier.verify(&token(claims.clone(), "test")).await,
                "{claims}"
            );
        }
        let mut forged = token(json!({}), "test");
        let signature = forged.rfind('.').unwrap() + 1;
        forged.replace_range(
            signature..signature + 1,
            if &forged[signature..signature + 1] == "A" {
                "B"
            } else {
                "A"
            },
        );
        assert!(!verifier.verify(&forged).await);
        assert!(
            !verifier
                .verify(&crate::auth::unsigned_token(
                    "u",
                    crate::accounts::now_ms() / 1000 + 3600
                ))
                .await
        );
        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some("test".into());
        assert!(
            !verifier
                .verify(
                    &encode(
                        &header,
                        &json!({"exp":u64::MAX}),
                        &EncodingKey::from_secret(b"test")
                    )
                    .unwrap()
                )
                .await
        );
        assert!(!Verifier::new(None).verify(&token(json!({}), "test")).await);
    }

    /// Answers with the fixture's keys while `up`, and counts.
    struct Source {
        up: std::sync::atomic::AtomicBool,
        reads: std::sync::atomic::AtomicUsize,
    }

    async fn ask(verifier: &Verifier, source: &Arc<Source>, kid: &str) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        let source = source.clone();
        let verified = verifier
            .verify_with(&token(json!({}), kid), move |_, _| async move {
                source.reads.fetch_add(1, SeqCst);
                source.up.load(SeqCst).then(|| fixture().1)
            })
            .await;
        // Lets a refresh beside the request finish.
        tokio::task::yield_now().await;
        verified
    }

    fn fresh() -> (Verifier, Arc<Source>) {
        let verifier = Verifier::new(Config::parse(
            Some("test-team.cloudflareaccess.com"),
            Some("abcdef"),
        ));
        let source = Arc::new(Source {
            up: true.into(),
            reads: 0.into(),
        });
        (verifier, source)
    }

    #[tokio::test(start_paused = true)]
    async fn keys_are_kept_refreshed_and_asked_for_when_unknown() {
        use std::sync::atomic::Ordering::SeqCst;
        let (verifier, source) = fresh();
        assert!(ask(&verifier, &source, "test").await);
        assert!(ask(&verifier, &source, "test").await);
        assert_eq!(source.reads.load(SeqCst), 1);
        assert!(!ask(&verifier, &source, "rotated").await);
        assert_eq!(source.reads.load(SeqCst), 1);
        tokio::time::advance(UNKNOWN_KEY_RETRY_EVERY).await;
        assert!(!ask(&verifier, &source, "rotated").await);
        assert_eq!(source.reads.load(SeqCst), 2);
        tokio::time::advance(KEY_REFRESH_AFTER).await;
        assert!(ask(&verifier, &source, "test").await);
        assert!(ask(&verifier, &source, "test").await);
        assert_eq!(source.reads.load(SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_refresh_refuses_nobody_until_the_keys_are_too_old() {
        use std::sync::atomic::Ordering::SeqCst;
        let (verifier, source) = fresh();
        assert!(ask(&verifier, &source, "test").await);
        source.up.store(false, SeqCst);
        tokio::time::advance(KEY_REFRESH_AFTER).await;
        for _ in 0..30 {
            assert!(ask(&verifier, &source, "test").await);
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        assert_eq!(source.reads.load(SeqCst), 1 + 6, "it asks every 5 seconds");
        tokio::time::advance(KEY_MAX_AGE).await;
        assert!(!ask(&verifier, &source, "test").await);
        source.up.store(true, SeqCst);
        tokio::time::advance(KEY_RETRY_EVERY).await;
        assert!(ask(&verifier, &source, "test").await);
    }

    /// Verifies `kid` against a source that takes two seconds and may fail, and says how long
    /// that took.
    async fn ask_slow(
        verifier: &Verifier,
        reads: &Arc<std::sync::atomic::AtomicUsize>,
        kid: &str,
        up: bool,
    ) -> (bool, Duration) {
        let (begun, reads) = (Instant::now(), reads.clone());
        let verified = verifier
            .verify_with(&token(json!({}), kid), move |_, _| async move {
                reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(2)).await;
                up.then(|| fixture().1)
            })
            .await;
        (verified, begun.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn only_who_needs_new_keys_waits_for_them_and_one_fetch_runs_at_a_time() {
        use std::sync::atomic::Ordering::SeqCst;
        let two = Duration::from_secs(2);
        let (verifier, _) = fresh();
        let reads = Arc::default();
        // At the start everybody needs the keys: one fetch serves them all.
        let (a, b) = tokio::join!(
            ask_slow(&verifier, &reads, "test", true),
            ask_slow(&verifier, &reads, "test", true),
        );
        assert_eq!((a, b), ((true, two), (true, two)));
        assert_eq!(reads.load(SeqCst), 1);

        // Due for a refresh, with an unknown key first in line.
        for up in [false, true] {
            tokio::time::advance(KEY_REFRESH_AFTER).await;
            let before = reads.load(SeqCst);
            let (unknown, known, again) = tokio::join!(
                ask_slow(&verifier, &reads, "rotated", up),
                ask_slow(&verifier, &reads, "test", up),
                ask_slow(&verifier, &reads, "test", up),
            );
            assert_eq!(unknown, (false, two));
            assert_eq!(known, (true, Duration::ZERO));
            assert_eq!(again, (true, Duration::ZERO));
            assert_eq!(reads.load(SeqCst), before + 1);
        }

        // Not due: an unknown key alone asks, and still holds nobody up.
        tokio::time::advance(UNKNOWN_KEY_RETRY_EVERY).await;
        let (unknown, known) = tokio::join!(
            ask_slow(&verifier, &reads, "rotated", true),
            ask_slow(&verifier, &reads, "test", true),
        );
        assert_eq!((unknown, known), ((false, two), (true, Duration::ZERO)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_fetch_that_panics_does_not_end_the_refreshes() {
        let (verifier, source) = fresh();
        let broken = |_, _| async { panic!("the fetch broke") };
        let token = token(json!({}), "test");
        assert!(!verifier.verify_with(&token, broken).await);
        tokio::time::advance(KEY_RETRY_EVERY).await;
        assert!(ask(&verifier, &source, "test").await);
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_is_per_peer_refills_and_bounds_source_memory() {
        let limiter = Limiter::default();
        let one: IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..40 {
            assert!(limiter.allow(one));
        }
        assert!(!limiter.allow(one));
        assert!(limiter.allow("127.0.0.2".parse().unwrap()));
        tokio::time::advance(Duration::from_millis(100)).await;
        assert!(limiter.allow(one));
        assert!(!limiter.allow("::ffff:127.0.0.1".parse().unwrap()));
        for ip in 3..1025u32 {
            assert!(limiter.allow(IpAddr::V4(ip.into())));
        }
        assert!(!limiter.allow(IpAddr::V4(5000u32.into())));
        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(limiter.allow(IpAddr::V4(5000u32.into())));
        assert_eq!(limiter.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn review_3080_malformed_not_before_is_refused() {
        let verifier = verifier().await;
        assert!(verifier.verify(&token(json!({}), "test")).await);
        assert!(
            !verifier
                .verify(&token(
                    json!({"nbf":crate::accounts::now_ms()/1000+3600}),
                    "test"
                ))
                .await
        );
        assert!(
            !verifier
                .verify(&token(json!({"nbf":"9999999999"}), "test"))
                .await,
            "signed non-numeric nbf must fail closed"
        );
    }

    #[tokio::test]
    async fn review_3080_issuer_must_be_the_exact_string() {
        let verifier = verifier().await;
        assert!(verifier.verify(&token(json!({}), "test")).await);
        assert!(
            !verifier
                .verify(&token(
                    json!({"iss":"https://other.cloudflareaccess.com"}),
                    "test"
                ))
                .await
        );
        let array_issuer = json!({"iss":[
            "https://test-team.cloudflareaccess.com",
            "https://other.cloudflareaccess.com"
        ]});
        assert!(
            !verifier.verify(&token(array_issuer, "test")).await,
            "array issuer must fail closed"
        );
    }

    #[tokio::test]
    async fn optional_not_before_accepts_only_an_elapsed_numeric_date() {
        let verifier = verifier().await;
        let now = crate::accounts::now_ms() / 1000;
        for claims in [json!({}), json!({"nbf":now}), json!({"nbf":now-1})] {
            assert!(verifier.verify(&token(claims, "test")).await);
        }
        for not_before in [
            json!(null),
            json!(false),
            json!(-1),
            json!(0.5),
            json!("0"),
            json!([]),
            json!({}),
        ] {
            assert!(
                !verifier
                    .verify(&token(json!({"nbf":not_before}), "test"))
                    .await,
                "malformed nbf must fail closed: {not_before}"
            );
        }
    }
}
