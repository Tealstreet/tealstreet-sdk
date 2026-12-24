//! Native remote signing for the hosted exchange server. The server holds no
//! secrets: each engine sign request travels to the client's device as today's
//! ws-auth `sign-req` and resolves on its `sign-res`. Mirrors the TS
//! `DelegatedSignerSetup` + `createRemoteSignerProvider` + `WebSocketRemoteSigner`.
mod link;
mod policy;
mod provider;

use std::sync::Arc;

use safe_cex_engine::signing::{KeyRef, Provider};
use serde_json::{Map, Value, json};

pub use link::{
    ECHO_PAD_CAP, EchoSize, Failure, MAX_RESPONSE_FIELD, Outbox, SIGN_TIMEOUT, SignerLink,
    SocketId, StopCancel, TimeoutDiagnostic, TimeoutObserver,
};
pub use policy::supports_remote_signing;
pub use provider::{
    FATAL_MIN_STREAK, MAX_CONSECUTIVE_FAILURES, PublicBindingSource, RemoteProvider,
};
pub use safe_cex_venue_coinbase::sign::JwtAlgorithm as CoinbaseJwtAlgorithm;

use policy::PassphraseRule;
use provider::{Family, Inner, Owned, PublicProvider};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupError(pub &'static str);
impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for SetupError {}

/// One hosted account's signer and the engine options to construct it with.
pub struct RemoteAccount {
    pub provider: Provider,
    /// Credential-free options with the resolved public mode. Public accounts
    /// have empty identities and no remote signing authority.
    pub options_json: String,
    inner: Option<Arc<Inner>>,
}

impl RemoteAccount {
    /// Pin routed, validated registration before publishing any provider handle.
    /// Existing providers cannot adopt later key-slot rotations.
    pub fn with_registered_public_key(
        self,
        public: &safe_cex_crypto::admission::PublicKey,
    ) -> Result<Self, SetupError> {
        let inner = self.inner.as_ref().ok_or(SetupError("No private signer"))?;
        if Arc::strong_count(&self.provider) != 1
            || Arc::weak_count(&self.provider) != 0
            || Arc::strong_count(inner) != 2
            || Arc::weak_count(inner) != 0
        {
            return Err(SetupError("Signer already published"));
        }
        inner
            .bind_registered_public_key(public)
            .map_err(|_| SetupError("Invalid registered signer binding"))?;
        Ok(self)
    }

    /// Bound to this provider's original identities; no setup or device IO occurs.
    pub fn public_binding_source(&self) -> Option<PublicBindingSource> {
        self.inner.as_ref().map(|inner| {
            inner.publish();
            PublicBindingSource(inner.clone())
        })
    }

    /// Called once after `MAX_CONSECUTIVE_FAILURES` failures spanning at least
    /// `FATAL_MIN_STREAK`; the server disposes the account, as today.
    pub fn on_fatal(&self, callback: impl FnOnce() + Send + 'static) {
        if let Some(inner) = &self.inner {
            inner.set_fatal(Box::new(callback));
        }
    }
}

/// Fields that are signing material or credential slots, never engine options.
const CREDENTIAL_FIELDS: [&str; 8] = [
    "key",
    "secret",
    "passphrase",
    "secondary_key",
    "secondary_secret",
    "secondary_passphrase",
    "localSigner",
    "omniKeySeed",
];

fn reference(slot: &str) -> KeyRef {
    let mut bytes = [0u8; 12];
    getrandom::getrandom(&mut bytes).expect("OS entropy");
    let id: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    KeyRef(format!("delegated/{id}/{slot}"))
}

/// Build the keyless provider for `venue` from the engine options the server
/// would otherwise construct it with (the account's public `key`, optional
/// `passphrase`, and every non-secret field). `secret` must be absent or empty.
pub fn remote_account(
    link: Arc<SignerLink>,
    venue: &str,
    account_name: Option<String>,
    engine_options: &str,
) -> Result<RemoteAccount, SetupError> {
    remote_account_with_key_id(link, venue, account_name, engine_options, None)
}

/// Adds a canonical public credential hint while retaining the existing wire.
pub fn remote_account_with_key_id(
    link: Arc<SignerLink>,
    venue: &str,
    account_name: Option<String>,
    engine_options: &str,
    key_id: Option<String>,
) -> Result<RemoteAccount, SetupError> {
    if key_id.as_ref().is_some_and(|key| {
        key.is_empty() || key.len() > 1_048_576 || key.contains(['\r', '\n', '\0'])
    }) {
        return Err(SetupError("Invalid public key identity"));
    }
    let policy = policy::policy(venue)
        .filter(|policy| policy.enabled)
        .ok_or(SetupError("Remote signing is not supported for this venue"))?;
    let Ok(Value::Object(mut options)) = serde_json::from_str::<Value>(engine_options) else {
        return Err(SetupError("Invalid engine options"));
    };
    let text = |options: &Map<String, Value>, field: &str| {
        options
            .get(field)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let requested = options
        .get("publicMode")
        .filter(|mode| mode.is_object())
        .map_or_else(
            || options.get("publicDataOnly"),
            |mode| mode.get("requested"),
        )
        .filter(|value| value.is_boolean())
        .cloned()
        .unwrap_or(Value::Null);
    let kucoin = Family::of(venue) == Family::Kucoin;
    let public_only = requested == Value::Bool(true)
        || (kucoin
            && options
                .get("key")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty));
    if public_only {
        strip_credentials(&mut options);
        options.insert("signing".into(), json!({}));
        if secret_shaped(&options) {
            return Err(SetupError(
                "Engine options for a remote-signed account carry signing material",
            ));
        }
        options.insert("publicDataOnly".into(), true.into());
        options.insert("remoteSigning".into(), false.into());
        options.insert("payloadSigner".into(), false.into());
        options.insert(
            "publicMode".into(),
            json!({
                "requested": requested,
                "remoteSigner": false,
                "payloadSigner": false,
                "apiKeyIndexPresent": false,
            }),
        );
        return Ok(RemoteAccount {
            provider: Arc::new(PublicProvider),
            options_json: Value::Object(options).to_string(),
            inner: None,
        });
    }
    if text(&options, "secret").is_some_and(|secret| !secret.is_empty()) {
        return Err(SetupError("A remote-signed account holds no secret"));
    }
    if ["secondary_key", "secondary_secret", "secondary_passphrase"]
        .iter()
        .any(|field| options.get(*field).is_some_and(|value| !value.is_null()))
    {
        return Err(SetupError("Secondary remote signing is not supported"));
    }
    let mut key =
        text(&options, "key").ok_or(SetupError("A remote-signed account needs its public key"))?;
    if policy.trim_credential {
        key = key.trim().to_owned();
    }
    if key.is_empty() || key.contains(['\r', '\n', '\0']) || key.len() > 1_048_576 {
        return Err(SetupError("Invalid public key"));
    }
    let passphrase = text(&options, "passphrase").filter(|value| !value.is_empty());
    if !kucoin
        && passphrase.is_none()
        && policy
            .passphrase
            .is_some_and(|rule| rule != PassphraseRule::Optional)
    {
        return Err(SetupError(
            "Rust engine primary signing credentials require a passphrase",
        ));
    }
    let (passphrase, passphrase_value) = match (kucoin, &policy.passphrase_header, passphrase) {
        (true, _, _) => (Some(reference("passphrase")), None),
        (false, Some(_), Some(value)) => {
            if value.len() > 8192
                || value
                    .bytes()
                    .any(|byte| matches!(byte, 0..=8 | 10..=31 | 127))
            {
                return Err(SetupError("Invalid passphrase"));
            }
            (Some(reference("passphrase")), Some(value.into_bytes()))
        }
        _ => (None, None),
    };
    let broker = if kucoin {
        options
            .get_mut("extra")
            .and_then(|extra| extra.get_mut("kucoinBroker"))
            .and_then(Value::as_object_mut)
            .and_then(|broker| {
                ["partner", "brokerName"]
                    .iter()
                    .all(|field| {
                        broker
                            .get(*field)
                            .and_then(Value::as_str)
                            .is_some_and(|value| !value.trim().is_empty())
                    })
                    .then(|| reference("broker"))
            })
    } else {
        None
    };
    let primary = Owned {
        credential: reference("credential"),
        signing: reference("signing"),
        public: key.into_bytes(),
        passphrase,
        passphrase_value,
        broker,
        // Device-owned capability only; the server never receives an OmniKey seed.
        zklink_seed: (venue == "apexomni").then(|| reference("zklink-seed")),
    };
    let coinbase = if Family::of(venue) == Family::Coinbase {
        let algorithm = options
            .get("coinbaseJwtAlgorithm")
            .filter(|v| !v.is_null())
            .map(|value| {
                if !value.is_string() {
                    return Err(SetupError("Invalid Coinbase JWT algorithm"));
                }
                serde::Deserialize::deserialize(value)
                    .map_err(|_| SetupError("Invalid Coinbase JWT algorithm"))
            })
            .transpose()?
            .unwrap_or_default();
        let binding = safe_cex_venue_coinbase::sign::Binding {
            key_name: String::from_utf8(primary.public.clone())
                .map_err(|_| SetupError("Invalid Coinbase key name"))?,
            algorithm,
        };
        if let Some(provided) = options
            .get("coinbaseSigning")
            .filter(|value| !value.is_null())
        {
            if provided
                .get("algorithm")
                .is_none_or(|algorithm| !algorithm.is_string())
            {
                return Err(SetupError("Invalid Coinbase public binding"));
            }
            let provided: safe_cex_venue_coinbase::sign::Binding =
                serde::Deserialize::deserialize(provided)
                    .map_err(|_| SetupError("Invalid Coinbase public binding"))?;
            if provided.key_name != binding.key_name || provided.algorithm != binding.algorithm {
                return Err(SetupError("Inconsistent Coinbase public binding"));
            }
        }
        safe_cex_venue_coinbase::sign::Credentials::external(
            binding.clone(),
            safe_cex_engine::signing::Identity::new(
                primary.credential.clone(),
                Some(primary.signing.clone()),
            ),
        )
        .map_err(|_| SetupError("Invalid Coinbase key name"))?;
        options.insert(
            "coinbaseSigning".into(),
            serde_json::to_value(&binding)
                .map_err(|_| SetupError("Invalid Coinbase JWT binding"))?,
        );
        Some(binding)
    } else {
        None
    };
    let mut identity = json!({ "credential": primary.credential.0, "signing": primary.signing.0 });
    if let Some(passphrase) = &primary.passphrase {
        identity["passphrase"] = passphrase.0.clone().into();
    }
    if let Some(broker) = &primary.broker {
        identity["extra"] = json!({ "kucoinBroker": broker.0 });
    }
    if let Some(seed) = &primary.zklink_seed {
        identity["extra"]["zklinkSeed"] = seed.0.clone().into();
    }
    let api_key_index_present = options
        .get("apiKeyIndex")
        .is_some_and(|value| !value.is_null() && value != "" && value != 0);
    strip_credentials(&mut options);
    if secret_shaped(&options) {
        return Err(SetupError(
            "Engine options for a remote-signed account carry signing material",
        ));
    }
    options.insert("publicDataOnly".into(), false.into());
    options.insert("signing".into(), json!({ "primary": identity }));
    options.insert("remoteSigning".into(), true.into());
    options.insert("payloadSigner".into(), false.into());
    options.insert(
        "publicMode".into(),
        json!({
            "requested": requested,
            "remoteSigner": true,
            "payloadSigner": false,
            "apiKeyIndexPresent": api_key_index_present,
        }),
    );
    let inner = Arc::new(
        Inner::new(
            venue.to_owned(),
            policy,
            account_name,
            link,
            primary,
            key_id,
        )
        .with_coinbase_binding(coinbase),
    );
    inner
        .bind_public_metadata(&options)
        .map_err(|_| SetupError("Invalid public signer binding"))?;
    Ok(RemoteAccount {
        provider: Arc::new(RemoteProvider {
            inner: inner.clone(),
        }),
        options_json: Value::Object(options).to_string(),
        inner: Some(inner),
    })
}

fn strip_credentials(options: &mut Map<String, Value>) {
    for field in CREDENTIAL_FIELDS {
        options.remove(field);
    }
    if let Some(Value::Object(auth)) = options.get_mut("auth") {
        auth.remove("privateKey");
    }
    if let Some(Value::Object(broker)) = options
        .get_mut("extra")
        .and_then(|extra| extra.get_mut("kucoinBroker"))
    {
        broker.remove("brokerKey");
    }
}

/// Any field still named like signing material after stripping, at any depth.
/// The stripped options are keyless by contract and may be logged.
fn secret_shaped(options: &Map<String, Value>) -> bool {
    options.iter().any(|(name, value)| {
        let name = name.to_ascii_lowercase().replace(['_', '-'], "");
        [
            "secret",
            "privatekey",
            "seed",
            "mnemonic",
            "passphrase",
            "agentkey",
            "starkkey",
            "l2key",
        ]
        .iter()
        .any(|shape| name.contains(shape))
            || nested_secret(value)
    })
}

fn nested_secret(value: &Value) -> bool {
    match value {
        Value::Object(inner) => secret_shaped(inner),
        Value::Array(items) => items.iter().any(nested_secret),
        _ => false,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod join_proof_tests;
#[cfg(test)]
mod stop_tests;
