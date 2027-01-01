//! Tealstreet proxy JWT verification, as `getVerifiedProxyUserId` in NX
//! `services/exchange-server/src/server.ts`.
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use jsonwebtoken::jwk::{AlgorithmParameters, Jwk, JwkSet};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

pub(crate) const TOKEN_EXPIRED: &str = "Tealstreet proxy token expired";
pub(crate) const TOKEN_REFUSED: &str = "Access token refused";

pub const PROXY_PUBLIC_KEY: &str = "-----BEGIN PUBLIC KEY-----
MIICIjANBgkqhkiG9w0BAQEFAAOCAg8AMIICCgKCAgEAuQe6F/ux1LfEBUmfzqnc
slvMkUU2fr8jk6g1CotUpdCkIPjDzID4tVy+wmin+A9D7XqBicpRaE4utz/+CMmW
+VRBU7xPWqIPjWYuocV5uLlRGl2QPP9rjq0KHSGy1PepeRLaAaYR+zpYQEJL2m4i
DHnoiqdka5A3fn8CPkwc/xaoZyBh2q/qK+s8P+KlnLc4SnuArJ/xRqnZAtAl0EEG
uWoRey8IW4okSSvjqoallzji8i5wBjc0r8eMYTmbPrhWzfASHqnkGew+zEFgKg3S
Cyh5qJX24ue3s7rD2vQd7/aF0+YYIk7LdqJlNScBRoMnwb+fwW9JZX126tIfNbkg
iDSP0wI/qFMTxWQRyVewpzO0xEgoyfI/l4PGSJ76DLzuRpH+jFiVs4bM/mquyS4c
UR4XYvl5bX13jNQoMdJ1K3RB4NjuFgMm2MDwpw1uqZ8/ymYryfv83InsH7TxBPD1
DBqSEapHHsa1KIQnr+g5NpROYU7PAtp4YR7xlwR3A69nX0i8inj6ETXQYHpnHe+b
zJulL1PpiIbHVE9ct7EPtQjEGFTj8NghON8Wm6igo4TmcPS/JNNCj6MDAae0r9u2
J/oXFIM7efD4gC6HoRJa+OkoMsFwoMtJ+hDWXotO3qLejMFR2T2bgqu9g5EHtIle
FBzrmart0nDEAIIY+92qGqUCAwEAAQ==
-----END PUBLIC KEY-----";

/// User ids of tokens Flowstack's keys verified start with this. It comes from
/// WHICH KEY verified the token, never from a claim.
pub const FLOWSTACK_USER_PREFIX: &str = "fs:";

/// Whether an authenticated user id is in Flowstack's namespace.
pub(crate) fn is_flowstack_user(user_id: &str) -> bool {
    user_id.trim_start().starts_with(FLOWSTACK_USER_PREFIX)
}

/// The `iss` every Flowstack token carries.
const FLOWSTACK_ISSUER: &str = "https://api.flowstack.build";

/// `<app-slug>:<32 hex>`, the slug being a DNS label, as Flowstack issues it.
fn valid_flowstack_user_id(user_id: &str) -> bool {
    let Some((app, id)) = user_id.split_once(':') else {
        return false;
    };
    (1..=63).contains(&app.len())
        && !app.starts_with('-')
        && !app.ends_with('-')
        && app
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        && id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether a refused token names Flowstack as its issuer. The claim is unverified, so it may
/// only choose how the refusal is told, never what a caller gets.
pub(crate) fn names_flowstack(token: &str) -> bool {
    #[derive(Deserialize)]
    struct Issuer {
        iss: String,
    }
    token
        .split('.')
        .nth(1)
        .and_then(|payload| URL_SAFE_NO_PAD.decode(payload).ok())
        .and_then(|payload| serde_json::from_slice::<Issuer>(&payload).ok())
        .is_some_and(|claims| claims.iss == FLOWSTACK_ISSUER)
}

/// The app a Flowstack user signed in through; `None` for Tealstreet's users.
pub(crate) fn flowstack_app(user_id: &str) -> Option<&str> {
    let (app, _) = user_id
        .strip_prefix(FLOWSTACK_USER_PREFIX)?
        .split_once(':')?;
    Some(app)
}

/// A validated public chat handle, never an email or an account name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatHandle(String);

impl ChatHandle {
    pub fn parse(value: &str) -> Option<Self> {
        (!value.is_empty()
            && value.len() <= 32
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
        .then(|| Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A proxy token that verified: its user and its expiry in Unix milliseconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    pub user_id: String,
    pub chat_handle: Option<ChatHandle>,
    pub expires_at_ms: u64,
    /// The signed `builderFeeExempt` claim (TEAL-571): only JSON `true` exempts.
    pub builder_fee_exempt: bool,
    /// The signed `blofinBrokerId` claim (TEAL-634): the BrokerID NX resolved from the
    /// user's referring affiliate. Only a valid BrokerID is kept; anything else is none.
    pub blofin_broker_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Claims {
    user_id: String,
    #[serde(default, deserialize_with = "chat_handle")]
    chat_handle: Option<ChatHandle>,
    #[serde(default, deserialize_with = "exempt_claim")]
    builder_fee_exempt: bool,
    #[serde(default, deserialize_with = "blofin_broker_claim")]
    blofin_broker_id: Option<String>,
    exp: u64,
}

/// All that is read from a Flowstack token: the other claims are Tealstreet's own.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FlowstackClaims {
    user_id: String,
    iss: String,
    exp: u64,
}

/// Anything but `true` keeps the fee, and never refuses the token.
fn exempt_claim<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(serde_json::Value::deserialize(deserializer)? == serde_json::Value::Bool(true))
}

/// BloFin's payload `brokerId` as the venue accepts it: 1-32 ASCII alphanumerics.
fn valid_blofin_broker_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// Anything but a valid BrokerID string is none, and never refuses the token.
fn blofin_broker_claim<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_str()
        .filter(|id| valid_blofin_broker_id(id))
        .map(str::to_owned))
}

fn chat_handle<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ChatHandle>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_str().and_then(ChatHandle::parse))
}

/// One configured key with its `kid` and modulus.
fn configured_key(jwk: &Jwk) -> Result<(String, Vec<u8>, DecodingKey), &'static str> {
    let kid = jwk.common.key_id.clone().unwrap_or_default();
    if kid.is_empty() {
        return Err("a key has no kid");
    }
    let AlgorithmParameters::RSA(rsa) = &jwk.algorithm else {
        return Err("a key is not RSA");
    };
    let n = URL_SAFE_NO_PAD
        .decode(&rsa.n)
        .map_err(|_| "a modulus is not base64url")?;
    let n = n[n.iter().take_while(|byte| **byte == 0).count()..].to_vec();
    if n.len() < 256 {
        return Err("a key is shorter than 2048 bits");
    }
    let key = DecodingKey::from_jwk(jwk).map_err(|_| "a key is not a valid RSA public key")?;
    Ok((kid, n, key))
}

fn proxy_key_der() -> Vec<u8> {
    let body: String = PROXY_PUBLIC_KEY
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    STANDARD.decode(body).expect("the bundled key parses")
}

pub struct Verifier {
    /// Tealstreet's own keys, tried in turn: its tokens carry no `kid`.
    keys: Vec<DecodingKey>,
    /// The moduli of the configured ones ([`Verifier::with_tealstreet`]).
    moduli: Vec<Vec<u8>>,
    /// A second issuer's keys by `kid`, none unless configured ([`Verifier::with_flowstack`]).
    flowstack: HashMap<String, DecodingKey>,
    #[cfg(feature = "test-support")]
    unsigned: bool,
}

impl Verifier {
    /// Recheck the expiry captured from a verified token. Public sockets have
    /// no token; authenticated sockets have no expiry leeway.
    pub(crate) fn check_expiry(
        expires_at_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<(), &'static str> {
        if expires_at_ms.is_some_and(|expires| now_ms >= expires) {
            Err(TOKEN_EXPIRED)
        } else {
            Ok(())
        }
    }

    pub fn new(public_key_pem: &str) -> Result<Self, jsonwebtoken::errors::Error> {
        Ok(Self {
            keys: vec![DecodingKey::from_rsa_pem(public_key_pem.as_bytes())?],
            moduli: Vec::new(),
            flowstack: HashMap::new(),
            #[cfg(feature = "test-support")]
            unsigned: false,
        })
    }

    /// Replaces the built-in key with the keys of `TEALSTREET_TOKEN_JWKS`, in the format of
    /// `FLOWSTACK_JWKS`: a list, so a change of key accepts both for a while. Absent changes
    /// nothing. Present but blank, empty or broken is an error: it must never fall back in
    /// silence, nor refuse every token in silence. Call it before [`Verifier::with_flowstack`],
    /// which refuses these keys.
    pub fn with_tealstreet(mut self, jwks: Option<&str>) -> Result<Self, String> {
        let Some(jwks) = jwks else {
            return Ok(self);
        };
        let set: JwkSet = serde_json::from_str(jwks)
            .map_err(|error| format!("TEALSTREET_TOKEN_JWKS: {error}"))?;
        let mut kids = HashSet::new();
        self.keys.clear();
        for jwk in &set.keys {
            let (kid, n, key) =
                configured_key(jwk).map_err(|reason| format!("TEALSTREET_TOKEN_JWKS: {reason}"))?;
            if !kids.insert(kid) || self.moduli.contains(&n) {
                return Err("TEALSTREET_TOKEN_JWKS: a key or kid is repeated".into());
            }
            self.moduli.push(n);
            self.keys.push(key);
        }
        if self.keys.is_empty() {
            return Err("TEALSTREET_TOKEN_JWKS: no keys".into());
        }
        Ok(self)
    }

    /// How many of Tealstreet's own keys are accepted.
    pub fn tealstreet_keys(&self) -> usize {
        self.keys.len()
    }

    /// Also accepts tokens signed by the keys of `FLOWSTACK_JWKS`,
    /// `{"keys":[{"kty":"RSA","kid","n","e"}]}`: a list, so a rotation can keep the old
    /// key until its last token expires. Unset or blank changes nothing.
    pub fn with_flowstack(mut self, jwks: Option<&str>) -> Result<Self, String> {
        let jwks = jwks.unwrap_or_default().trim();
        if jwks.is_empty() {
            return Ok(self);
        }
        let set: JwkSet =
            serde_json::from_str(jwks).map_err(|error| format!("FLOWSTACK_JWKS: {error}"))?;
        for jwk in &set.keys {
            let (kid, n, key) =
                configured_key(jwk).map_err(|reason| format!("FLOWSTACK_JWKS: {reason}"))?;
            let built_in = proxy_key_der();
            if self.moduli.contains(&n) || built_in.windows(n.len()).any(|window| window == n) {
                return Err("FLOWSTACK_JWKS: a key is Tealstreet's own".into());
            }
            if self.flowstack.insert(kid, key).is_some() {
                return Err("FLOWSTACK_JWKS: a kid is repeated".into());
            }
        }
        Ok(self)
    }

    /// Loopback test servers: claims are checked as ever, the signature is not,
    /// so tests need no private key ([`unsigned_token`]).
    #[cfg(feature = "test-support")]
    pub fn unsigned() -> Self {
        Self {
            unsigned: true,
            ..Self::new(PROXY_PUBLIC_KEY).expect("the bundled key parses")
        }
    }

    /// RS256 only, `exp` required and unexpired, `userId` a nonempty string. The key
    /// that verified the token decides its user's namespace.
    pub fn verify(&self, token: &str, now_ms: u64) -> Option<Verified> {
        let live = |exp: u64| {
            let expires_at_ms = exp.checked_mul(1000)?;
            Self::check_expiry(Some(expires_at_ms), now_ms).ok()?;
            Some(expires_at_ms)
        };
        let own = |key| self.claims::<Claims>(key, token);
        if let Some(claims) = self.keys.iter().find_map(own) {
            return (!claims.user_id.is_empty() && !is_flowstack_user(&claims.user_id)).then_some(
                Verified {
                    user_id: claims.user_id,
                    chat_handle: claims.chat_handle,
                    expires_at_ms: live(claims.exp)?,
                    builder_fee_exempt: claims.builder_fee_exempt,
                    blofin_broker_id: claims.blofin_broker_id,
                },
            );
        }
        let kid = decode_header(token).ok()?.kid?;
        let claims = self.claims::<FlowstackClaims>(self.flowstack.get(&kid)?, token)?;
        (claims.iss == FLOWSTACK_ISSUER && valid_flowstack_user_id(&claims.user_id)).then_some(
            Verified {
                user_id: format!("{FLOWSTACK_USER_PREFIX}{}", claims.user_id),
                chat_handle: None,
                expires_at_ms: live(claims.exp)?,
                builder_fee_exempt: false,
                blofin_broker_id: None,
            },
        )
    }

    fn claims<T: serde::de::DeserializeOwned>(&self, key: &DecodingKey, token: &str) -> Option<T> {
        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = 0;
        validation.set_required_spec_claims(&["exp"]);
        #[cfg(feature = "test-support")]
        if self.unsigned {
            validation.insecure_disable_signature_validation();
        }
        Some(decode::<T>(token, key, &validation).ok()?.claims)
    }
}

/// A proxy token for `user` that only [`Verifier::unsigned`] accepts.
#[cfg(feature = "test-support")]
pub fn unsigned_token(user: &str, exp_seconds: u64) -> String {
    let part = |value: serde_json::Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
    };
    let header = part(serde_json::json!({"alg": "RS256", "typ": "JWT"}));
    let claims = part(serde_json::json!({"userId": user, "exp": exp_seconds}));
    format!("{header}.{claims}.unsigned")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    struct Issuer {
        sign: jsonwebtoken::EncodingKey,
        public_pem: String,
        jwk: Value,
    }

    fn openssl(args: &[&str], input: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        let mut child = Command::new("openssl")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("openssl generates the test keys");
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "openssl {args:?}");
        output.stdout
    }

    impl Issuer {
        fn generate() -> Self {
            let bits = ["-pkeyopt", "rsa_keygen_bits:2048"];
            let private = openssl(&["genpkey", "-algorithm", "RSA", bits[0], bits[1]], b"");
            let modulus = openssl(&["rsa", "-noout", "-modulus"], &private);
            let modulus = String::from_utf8(modulus).unwrap();
            let hex = modulus.trim().strip_prefix("Modulus=").unwrap();
            let n: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
                .collect();
            let n = URL_SAFE_NO_PAD.encode(n);
            Self {
                jwk: json!({"kty": "RSA", "kid": n[..16], "n": n, "e": "AQAB"}),
                sign: jsonwebtoken::EncodingKey::from_rsa_pem(&private).unwrap(),
                public_pem: String::from_utf8(openssl(&["pkey", "-pubout"], &private)).unwrap(),
            }
        }

        fn kid(&self) -> &str {
            self.jwk["kid"].as_str().unwrap()
        }

        fn token(&self, claims: Value) -> String {
            self.token_as(claims, Some(self.kid()))
        }

        fn token_as(&self, claims: Value, kid: Option<&str>) -> String {
            let mut header = jsonwebtoken::Header::new(Algorithm::RS256);
            header.kid = kid.map(str::to_owned);
            jsonwebtoken::encode(&header, &claims, &self.sign).unwrap()
        }
    }

    fn jwks(issuers: &[&Issuer]) -> String {
        let keys: Vec<_> = issuers.iter().map(|issuer| &issuer.jwk).collect();
        json!({ "keys": keys }).to_string()
    }

    const NOW: u64 = 1_800_000_000_000;
    const EXP: u64 = 9_999_999_999;

    fn issuers() -> (Issuer, Issuer, Verifier) {
        let (tealstreet, flowstack) = (Issuer::generate(), Issuer::generate());
        let verifier = Verifier::new(&tealstreet.public_pem)
            .unwrap()
            .with_flowstack(Some(&jwks(&[&flowstack])))
            .unwrap();
        (tealstreet, flowstack, verifier)
    }

    const USER: &str = "my-app:0123456789abcdef0123456789abcdef";

    fn claims(user: &str) -> Value {
        json!({"userId": user, "iss": FLOWSTACK_ISSUER, "iat": 1, "exp": EXP})
    }

    #[test]
    fn the_verifying_key_and_never_a_claim_decides_the_namespace() {
        let (tealstreet, flowstack, verifier) = issuers();
        let user = |token: &str| verifier.verify(token, NOW).map(|verified| verified.user_id);
        assert_eq!(
            user(&flowstack.token(claims(USER))),
            Some(format!("fs:{USER}"))
        );
        for claimed in ["auth0|1", USER] {
            let token = tealstreet.token(claims(claimed));
            assert_eq!(user(&token).as_deref(), Some(claimed));
        }
        for claimed in [&format!("fs:{USER}"), "fs:", " fs:u1"] {
            let token = tealstreet.token(claims(claimed));
            assert_eq!(user(&token), None, "{claimed:?}");
        }
    }

    #[test]
    fn a_forged_claim_verifies_under_neither_key() {
        let (tealstreet, flowstack, verifier) = issuers();
        let stranger = Issuer::generate();
        for issuer in [&tealstreet, &flowstack] {
            let token = issuer.token(claims(USER));
            let parts: Vec<_> = token.split('.').collect();
            for claimed in ["auth0|victim", &USER.replace('0', "1")] {
                let other = stranger.token(claims(claimed));
                assert!(verifier.verify(&other, NOW).is_none());
                let payload = other.split('.').nth(1).unwrap();
                let forged = format!("{}.{payload}.{}", parts[0], parts[2]);
                assert!(verifier.verify(&forged, NOW).is_none());
            }
        }
    }

    #[test]
    fn only_a_token_naming_flowstack_is_told_by_close_frame() {
        let (tealstreet, _, _) = issuers();
        assert!(names_flowstack(&tealstreet.token(claims(USER))));
        let mut other = claims(USER);
        other["iss"] = json!("https://example.invalid");
        assert!(!names_flowstack(&tealstreet.token(other)));
        for token in ["", "not-a-jwt", "a.b.c", "a.e30.c"] {
            assert!(!names_flowstack(token), "{token:?}");
        }
    }

    #[test]
    fn flowstack_tokens_carry_no_tealstreet_claims() {
        let (tealstreet, flowstack, verifier) = issuers();
        let mut claims = claims(USER);
        claims["chatHandle"] = json!("Trader");
        claims["builderFeeExempt"] = json!(true);
        claims["blofinBrokerId"] = json!("SyntheticAffil02");
        assert_eq!(
            verifier.verify(&flowstack.token(claims.clone()), NOW),
            Some(Verified {
                user_id: format!("fs:{USER}"),
                chat_handle: None,
                expires_at_ms: EXP * 1000,
                builder_fee_exempt: false,
                blofin_broker_id: None,
            })
        );
        let verified = verifier.verify(&tealstreet.token(claims), NOW).unwrap();
        assert!(verified.builder_fee_exempt && verified.blofin_broker_id.is_some());
    }

    #[test]
    fn a_flowstack_token_needs_its_issuer_expiry_and_user_shape() {
        let (_, flowstack, verifier) = issuers();
        let with = |field: &str, value: Value| {
            let mut claims = claims(USER);
            claims[field] = value;
            verifier.verify(&flowstack.token(claims), NOW)
        };
        for iss in [Value::Null, json!("https://api.flowstack.build/")] {
            assert_eq!(with("iss", iss), None);
        }
        assert_eq!(with("exp", Value::Null), None);
        assert_eq!(with("aud", json!("tealstreet")), None);
        let token = flowstack.token(claims(USER));
        assert!(verifier.verify(&token, EXP * 1000 - 1).is_some());
        assert!(verifier.verify(&token, EXP * 1000).is_none());
        let hex = "a".repeat(32);
        for user in [
            String::new(),
            "auth0|1".into(),
            hex.clone(),
            format!(":{hex}"),
            format!("app:{hex}0"),
            format!("app:{}", &hex[1..]),
            format!("app:{}", hex.to_uppercase()),
            format!("App:{hex}"),
            format!("-app:{hex}"),
            format!("app-:{hex}"),
            format!("fs:app:{hex}"),
            format!(" app:{hex}"),
            format!("app:{hex}\n"),
            format!("{}:{hex}", "a".repeat(64)),
        ] {
            assert_eq!(with("userId", json!(user)), None, "{user:?}");
        }
    }

    #[test]
    fn a_flowstack_token_is_checked_against_the_key_its_kid_names() {
        let (tealstreet, old, _) = issuers();
        let next = Issuer::generate();
        let user = |issuers: &[&Issuer], token: &str| {
            Verifier::new(&tealstreet.public_pem)
                .unwrap()
                .with_flowstack(Some(&jwks(issuers)))
                .unwrap()
                .verify(token, NOW)
                .map(|verified| verified.user_id)
        };
        let (old_token, next_token) = (old.token(claims(USER)), next.token(claims(USER)));
        let fs = Some(format!("fs:{USER}"));
        // Mid-rotation both verify; dropping the old key stops only its tokens.
        for token in [&old_token, &next_token] {
            assert_eq!(user(&[&old, &next], token), fs);
        }
        assert_eq!(user(&[&next], &next_token), fs);
        assert_eq!(user(&[&next], &old_token), None);
        for kid in [None, Some(""), Some("unknown"), Some(next.kid())] {
            let token = old.token_as(claims(USER), kid);
            assert_eq!(user(&[&old, &next], &token), None, "{kid:?}");
        }
        // Tealstreet's tokens ignore the kid, as they always have.
        for kid in [None, Some(old.kid())] {
            let token = tealstreet.token_as(claims(USER), kid);
            assert_eq!(user(&[&old], &token).as_deref(), Some(USER));
        }
    }

    #[test]
    fn a_tealstreet_token_passes_under_any_listed_key_and_no_other() {
        let [old, next, unknown, flowstack] = [(); 4].map(|()| Issuer::generate());
        let user = |verifier: &Verifier, token: &str| {
            let verified = verifier.verify(token, NOW);
            verified.map(|verified| verified.user_id)
        };
        // `old` is the built-in key here, as the bundled one is in production.
        let verifier = |listed: Option<&[&Issuer]>| {
            Verifier::new(&old.public_pem)
                .unwrap()
                .with_tealstreet(listed.map(jwks).as_deref())
                .unwrap()
                .with_flowstack(Some(&jwks(&[&flowstack])))
                .unwrap()
        };
        let fs = format!("fs:{USER}");
        let cases: [(Option<&[&Issuer]>, [bool; 3]); 4] = [
            (None, [true, false, false]),
            (Some(&[&old]), [true, false, false]),
            (Some(&[&old, &next]), [true, true, false]),
            (Some(&[&next]), [false, true, false]),
        ];
        for (listed, accepted) in cases {
            let verifier = verifier(listed);
            for (issuer, accepted) in [&old, &next, &unknown].into_iter().zip(accepted) {
                // As the web app signs them, without a kid, or naming Flowstack's.
                for kid in [None, Some(flowstack.kid())] {
                    let token = issuer.token_as(claims("auth0|1"), kid);
                    let expected = accepted.then(|| "auth0|1".to_owned());
                    assert_eq!(user(&verifier, &token), expected);
                    for claimed in [&fs, "fs:", " fs:u1"] {
                        let token = issuer.token_as(claims(claimed), kid);
                        assert_eq!(user(&verifier, &token), None, "{claimed:?}");
                    }
                }
            }
            let token = flowstack.token(claims(USER));
            assert_eq!(user(&verifier, &token).as_ref(), Some(&fs));
        }
    }

    #[test]
    fn a_broken_tealstreet_list_is_refused_and_no_key_is_in_both_lists() {
        let (own, flowstack) = (Issuer::generate(), Issuer::generate());
        let configured = |jwks: &str| {
            let verifier = Verifier::new(PROXY_PUBLIC_KEY).unwrap();
            verifier.with_tealstreet(Some(jwks))
        };
        let edited = |field: &str, value: Value| {
            let mut jwk = own.jwk.clone();
            jwk[field] = value;
            jwk
        };
        let list = |keys: &[Value]| json!({ "keys": keys }).to_string();
        for refused in [
            String::new(),
            " ".to_owned(),
            "not json".to_owned(),
            "{}".to_owned(),
            list(&[]),
            own.public_pem.clone(),
            jwks(&[&own, &own]),
            list(&[own.jwk.clone(), edited("kid", json!("again"))]),
            list(&[edited("kid", Value::Null)]),
            list(&[edited("n", json!("AQAB"))]),
        ] {
            let error = configured(&refused).err();
            let error = error.unwrap_or_else(|| panic!("accepted {refused:?}"));
            assert!(error.starts_with("TEALSTREET_TOKEN_JWKS: "), "{error}");
        }
        let verifier = configured(&jwks(&[&own])).unwrap();
        assert_eq!(verifier.tealstreet_keys(), 1);
        let both = jwks(&[&flowstack, &own]);
        assert!(verifier.with_flowstack(Some(&both)).is_err());
    }

    #[test]
    fn the_configured_keys_are_optional_and_strictly_checked() {
        let flowstack = Issuer::generate();
        let configured = |jwks: Option<&str>| {
            let verifier = Verifier::new(PROXY_PUBLIC_KEY).unwrap();
            verifier.with_flowstack(jwks)
        };
        let token = flowstack.token(claims(USER));
        for unset in [None, Some(""), Some(" "), Some(r#"{"keys":[]}"#)] {
            assert!(configured(unset).unwrap().verify(&token, NOW).is_none());
        }
        let edited = |field: &str, value: Value| {
            let mut jwk = flowstack.jwk.clone();
            jwk[field] = value;
            json!({ "keys": [jwk] }).to_string()
        };
        // The modulus of a 4096-bit SPKI key ends 5 bytes before its end.
        let der = proxy_key_der();
        let own = &der[der.len() - 5 - 512..der.len() - 5];
        for refused in [
            "not json".to_owned(),
            "{}".to_owned(),
            flowstack.public_pem.clone(),
            jwks(&[&flowstack, &flowstack]),
            edited("kid", Value::Null),
            edited("n", json!("AQAB")),
            edited("n", json!(URL_SAFE_NO_PAD.encode(own))),
        ] {
            assert!(configured(Some(&refused)).is_err(), "{refused}");
        }
    }

    fn token(handle: Option<Value>) -> (String, u64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut claims = json!({"userId": "auth0|opaque-user", "exp": now + 3600,
            "email": "private@example.invalid", "nickname": "not-the-public-handle"});
        if let Some(handle) = handle {
            claims["chatHandle"] = handle;
        }
        let part = |value: Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
        };
        (
            format!(
                "{}.{}.unsigned",
                part(json!({"alg":"RS256","typ":"JWT"})),
                part(claims)
            ),
            now * 1000,
        )
    }

    #[test]
    fn proxy_claim_keeps_only_a_valid_public_chat_handle() {
        for handle in [
            "Trader-063249",
            "Renolo_the_Delusional_Bear",
            "a",
            &"X".repeat(32),
        ] {
            let (token, now) = token(Some(json!(handle)));
            let verified = Verifier::unsigned().verify(&token, now).unwrap();
            assert_eq!(verified.user_id, "auth0|opaque-user");
            assert_eq!(
                verified.chat_handle.as_ref().map(ChatHandle::as_str),
                Some(handle)
            );
            assert!(!format!("{verified:?}").contains("private@example.invalid"));
            assert!(!format!("{verified:?}").contains("not-the-public-handle"));
            assert!(
                Verifier::new(PROXY_PUBLIC_KEY)
                    .unwrap()
                    .verify(&token, now)
                    .is_none(),
                "the handle never bypasses signature verification"
            );
        }
    }

    #[test]
    fn invalid_or_absent_chat_handle_claim_falls_back_without_refusing_the_user() {
        let invalid = [
            None,
            Some(Value::Null),
            Some(json!(42)),
            Some(json!(true)),
            Some(json!([])),
            Some(json!({"username":"Trader-063249"})),
            Some(json!("")),
            Some(json!("X".repeat(33))),
            Some(json!("private@example.invalid")),
            Some(json!("Trader\nforged log")),
            Some(json!("Trader\r\nforged")),
            Some(json!("Trader\tname")),
            Some(json!("Trader\u{001b}[31m")),
            Some(json!("Trader\u{202e}")),
            Some(json!("交易者")),
            Some(json!(" Trader")),
            Some(json!("Trader ")),
            Some(json!("chat=forged")),
            Some(json!("Daxx (web)")),
        ];
        for handle in invalid {
            let (token, now) = token(handle.clone());
            let verified = Verifier::unsigned().verify(&token, now).unwrap();
            assert_eq!(verified.user_id, "auth0|opaque-user");
            assert_eq!(verified.chat_handle, None, "{handle:?}");
        }
    }

    fn exempt_token(claim: Option<Value>) -> (String, u64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut claims = json!({"userId": "auth0|opaque-user", "exp": now + 3600});
        if let Some(claim) = claim {
            claims["builderFeeExempt"] = claim;
        }
        let part = |value: Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
        };
        (
            format!(
                "{}.{}.unsigned",
                part(json!({"alg":"RS256","typ":"JWT"})),
                part(claims)
            ),
            now * 1000,
        )
    }

    fn broker_token(claim: Option<Value>) -> (String, u64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut claims = json!({"userId": "auth0|opaque-user", "exp": now + 3600});
        if let Some(claim) = claim {
            claims["blofinBrokerId"] = claim;
        }
        let part = |value: Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
        };
        (
            format!(
                "{}.{}.unsigned",
                part(json!({"alg":"RS256","typ":"JWT"})),
                part(claims)
            ),
            now * 1000,
        )
    }

    #[test]
    fn a_blofin_broker_id_comes_only_from_a_signed_valid_claim() {
        let (token, now) = broker_token(Some(json!("SyntheticAffil02")));
        let verified = Verifier::unsigned().verify(&token, now).unwrap();
        assert_eq!(
            verified.blofin_broker_id.as_deref(),
            Some("SyntheticAffil02")
        );
        assert!(
            Verifier::new(PROXY_PUBLIC_KEY)
                .unwrap()
                .verify(&token, now)
                .is_none(),
            "the claim never bypasses signature verification"
        );
        for claim in [
            None,
            Some(Value::Null),
            Some(json!("")),
            Some(json!("bad-broker")),
            Some(json!("A".repeat(33))),
            Some(json!(42)),
            Some(json!({"id": "SyntheticAffil02"})),
        ] {
            let (token, now) = broker_token(claim.clone());
            let verified = Verifier::unsigned().verify(&token, now).unwrap();
            assert_eq!(verified.user_id, "auth0|opaque-user", "{claim:?}");
            assert_eq!(verified.blofin_broker_id, None, "{claim:?}");
        }
    }

    #[test]
    fn builder_fee_exemption_comes_only_from_a_signed_true_claim() {
        let (token, now) = exempt_token(Some(json!(true)));
        let verified = Verifier::unsigned().verify(&token, now).unwrap();
        assert!(verified.builder_fee_exempt);
        assert!(
            Verifier::new(PROXY_PUBLIC_KEY)
                .unwrap()
                .verify(&token, now)
                .is_none(),
            "the claim never bypasses signature verification"
        );
        for claim in [
            None,
            Some(json!(false)),
            Some(Value::Null),
            Some(json!("true")),
            Some(json!(1)),
            Some(json!({"exempt": true})),
        ] {
            let (token, now) = exempt_token(claim.clone());
            let verified = Verifier::unsigned().verify(&token, now).unwrap();
            assert_eq!(verified.user_id, "auth0|opaque-user", "{claim:?}");
            assert!(!verified.builder_fee_exempt, "{claim:?}");
        }
    }

    #[test]
    fn token_expiry_uses_the_verified_exp_without_leeway() {
        let (token, now) = token(None);
        let verifier = Verifier::unsigned();
        let expires = verifier.verify(&token, now).unwrap().expires_at_ms;
        assert!(verifier.verify(&token, expires - 1).is_some());
        assert!(verifier.verify(&token, expires).is_none());
        assert!(verifier.verify(&token, expires + 1).is_none());
    }
}
