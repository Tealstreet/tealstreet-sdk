//! Tealstreet proxy JWT verification, as `getVerifiedProxyUserId` in NX
//! `services/exchange-server/src/server.ts`.
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use serde::Deserialize;

pub(crate) const TOKEN_EXPIRED: &str = "Tealstreet proxy token expired";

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
    pub builder_fee_policy: BuilderFeePolicy,
    /// The signed `blofinBrokerId` claim (TEAL-634): the BrokerID NX resolved from the
    /// user's referring affiliate. Only a valid BrokerID is kept; anything else is none.
    pub blofin_broker_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BuilderFeePolicy {
    pub(crate) exempt: bool,
    revision: Option<u64>,
}

impl BuilderFeePolicy {
    pub(crate) fn new(exempt: bool, revision: u64) -> Self {
        Self {
            exempt,
            revision: Some(revision),
        }
    }

    pub(crate) fn confirmed(self) -> bool {
        self.revision.is_some()
    }

    pub(crate) fn accepts(self, incoming: Self) -> bool {
        self.exempt == incoming.exempt || incoming.revision > self.revision
    }

    pub(crate) fn newest(self, incoming: Self) -> Self {
        if incoming.revision > self.revision {
            incoming
        } else {
            self
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Claims {
    user_id: String,
    #[serde(default, deserialize_with = "chat_handle")]
    chat_handle: Option<ChatHandle>,
    #[serde(default)]
    builder_fee_exempt: serde_json::Value,
    #[serde(default)]
    builder_fee_policy_revision: serde_json::Value,
    #[serde(default, deserialize_with = "blofin_broker_claim")]
    blofin_broker_id: Option<String>,
    exp: u64,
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

pub struct Verifier {
    key: DecodingKey,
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
            key: DecodingKey::from_rsa_pem(public_key_pem.as_bytes())?,
            #[cfg(feature = "test-support")]
            unsigned: false,
        })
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

    /// RS256 only, `exp` required and unexpired, `userId` a nonempty string.
    pub fn verify(&self, token: &str, now_ms: u64) -> Option<Verified> {
        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = 0;
        validation.set_required_spec_claims(&["exp"]);
        #[cfg(feature = "test-support")]
        if self.unsigned {
            validation.insecure_disable_signature_validation();
        }
        let claims = decode::<Claims>(token, &self.key, &validation).ok()?.claims;
        let expires_at_ms = claims.exp.checked_mul(1000)?;
        // The signed revision alone orders policies; `iat` is not compared with this
        // host's clock, which a skewed box would turn into a silent fee-on.
        let revision = claims
            .builder_fee_policy_revision
            .as_str()
            .and_then(|revision| revision.parse().ok());
        let builder_fee_policy = match (claims.builder_fee_exempt.as_bool(), revision) {
            (Some(exempt), Some(revision)) => BuilderFeePolicy::new(exempt, revision),
            (exempt, _) => {
                if exempt.is_some() || !claims.builder_fee_policy_revision.is_null() {
                    crate::state::Log::warn(
                        "builder fee policy claim unconfirmed: exemption or revision missing or malformed; fees stay on",
                    );
                }
                BuilderFeePolicy::default()
            }
        };
        (!claims.user_id.is_empty() && Self::check_expiry(Some(expires_at_ms), now_ms).is_ok())
            .then_some(Verified {
                user_id: claims.user_id,
                chat_handle: claims.chat_handle,
                expires_at_ms,
                builder_fee_policy,
                blofin_broker_id: claims.blofin_broker_id,
            })
    }
}

/// A proxy token for `user` that only [`Verifier::unsigned`] accepts.
#[cfg(feature = "test-support")]
pub fn unsigned_token(user: &str, exp_seconds: u64) -> String {
    use base64::Engine as _;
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
    use base64::Engine as _;
    use serde_json::{Value, json};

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
        exempt_token_with_revision(claim, Some(json!(now)), Some(json!("11")))
    }

    fn exempt_token_with_revision(
        claim: Option<Value>,
        issued_at: Option<Value>,
        revision: Option<Value>,
    ) -> (String, u64) {
        let now = crate::accounts::now_ms() / 1000;
        let mut claims = json!({"userId": "auth0|opaque-user", "exp": now + 3600});
        if let Some(issued_at) = issued_at {
            claims["iat"] = issued_at;
        }
        if let Some(revision) = revision {
            claims["builderFeePolicyRevision"] = revision;
        }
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
    fn builder_fee_policy_does_not_depend_on_this_hosts_clock() {
        // Absent, malformed, or ahead of a box whose clock runs behind NX.
        for issued_at in [None, Some(json!("invalid")), Some(json!(u64::MAX))] {
            let (token, now) =
                exempt_token_with_revision(Some(json!(true)), issued_at, Some(json!("11")));
            let verified = Verifier::unsigned().verify(&token, now).unwrap();
            assert_eq!(verified.builder_fee_policy, BuilderFeePolicy::new(true, 11));
        }
    }

    #[test]
    fn builder_fee_policy_revision_orders_same_second_tokens_and_delayed_signing() {
        let verifier = Verifier::unsigned();
        let clock = crate::accounts::now_ms() / 1000;
        let read = |exempt, iat, revision| {
            let (token, _) =
                exempt_token_with_revision(Some(json!(exempt)), Some(json!(iat)), revision);
            verifier
                .verify(&token, clock * 1000)
                .unwrap()
                .builder_fee_policy
        };
        let exempt = read(true, clock - 1, Some(json!("11")));
        let removed = read(false, clock - 1, Some(json!("12")));
        let delayed = read(true, clock, Some(json!("11")));
        assert!(exempt.accepts(removed));
        assert!(!removed.accepts(delayed));
        for invalid in [
            None,
            Some(json!(12)),
            Some(json!("-1")),
            Some(json!("unavailable")),
        ] {
            assert_eq!(read(true, clock, invalid), BuilderFeePolicy::default());
        }
        assert!(read(false, clock, Some(json!("0"))).confirmed());
    }

    #[test]
    fn builder_fee_exemption_comes_only_from_a_signed_true_claim() {
        let (token, now) = exempt_token(Some(json!(true)));
        let verified = Verifier::unsigned().verify(&token, now).unwrap();
        assert!(verified.builder_fee_policy.exempt);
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
            assert!(!verified.builder_fee_policy.exempt, "{claim:?}");
            assert_eq!(
                verified.builder_fee_policy.confirmed(),
                claim == Some(json!(false))
            );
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
