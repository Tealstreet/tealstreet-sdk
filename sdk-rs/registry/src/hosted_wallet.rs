//! Device-side wallet signing for keyless servers. The device never signs a
//! digest it did not derive itself from an allowlisted, account-bound statement.
//! Synchronous over the local provider, without the HMAC capture codec.
use safe_cex_engine::signing::{Context, Identities, Operation, Provider, SignError, SignRequest};

#[cfg(any(
    feature = "derive",
    feature = "hyperliquid",
    feature = "txflow",
    feature = "lighter",
    feature = "paradex"
))]
use safe_cex_engine::signing::{Algorithm, PayloadPart};

#[cfg(feature = "grvt")]
#[path = "hosted_signing/grvt.rs"]
mod grvt;

#[cfg(feature = "asterdex")]
#[path = "hosted_signing/asterdex.rs"]
mod asterdex;

/// The signed-in account a device signs for, captured at construction.
#[derive(Clone, Debug, Default)]
pub struct Account {
    pub key: Option<String>,
    pub vault: Option<String>,
    pub testnet: bool,
    /// Lighter: the account index, when configured as the Application ID.
    pub application_id: Option<String>,
    pub api_key_index: Option<String>,
    /// Paradex: the account address this device's Stark key signs for.
    pub paradex_address: Option<String>,
    pub grvt_trading_account_id: Option<String>,
    pub asterdex_v3: bool,
    pub asterdex_user_address: Option<String>,
}

pub fn admitted(venue: &str) -> bool {
    (cfg!(feature = "derive") && venue == "derive")
        || (cfg!(feature = "hyperliquid") && matches!(venue, "hyperliquid" | "hyperliquidspot"))
        || (cfg!(feature = "grvt") && venue == "grvt")
        || (cfg!(feature = "txflow") && venue == "txflow")
        || (cfg!(feature = "asterdex") && venue == "asterdex")
        || lighter(venue)
        || (cfg!(feature = "paradex") && venue == "paradex")
}

/// The capture bound for a structured statement, from the device's own clock.
#[cfg(feature = "paradex")]
const PARADEX_CAPTURE_MS: f64 = safe_cex_engine::signing_capture::MAX_TIMEOUT_MS as f64;

/// Paradex: `paradex-public` returns the Stark public key for the device's own
/// account; `paradex-stark` rebuilds and hashes a closed `paradex/1` descriptor
/// for its own account and network at `now_ms`, returning each `r || s` in
/// item order. A supplied digest is never signed.
#[cfg(feature = "paradex")]
fn paradex(
    identities: &Identities,
    account: &Account,
    provider: &Provider,
    to_sign: &str,
    output_format: &str,
    now_ms: f64,
) -> Result<String, SignError> {
    use safe_cex_venue_paradex::hosted;
    let identity = identities.primary.as_ref().ok_or(SignError::Unavailable)?;
    let signing = identity.signing_ref()?.clone();
    let own = account
        .paradex_address
        .as_deref()
        .ok_or(SignError::Unavailable)?;
    let (operations, width) = match output_format {
        "paradex-public" => {
            if !to_sign.eq_ignore_ascii_case(own) {
                return Err(SignError::InvalidRequest);
            }
            let key = Operation::PublicKey {
                algorithm: Algorithm::StarkDigest,
                key: signing,
            };
            (vec![key], 32)
        }
        "paradex-stark" => {
            let binding = hosted::ParadexBinding::new(own, hosted::network_chain(account.testnet))
                .map_err(|_| SignError::InvalidRequest)?;
            let descriptor = hosted::ParadexDescriptor::from_json(to_sign)
                .map_err(|_| SignError::InvalidRequest)?;
            let digests = hosted::validated_digests(
                &descriptor,
                &binding,
                now_ms,
                now_ms + PARADEX_CAPTURE_MS,
            )
            .map_err(|_| SignError::InvalidRequest)?;
            let signs = digests
                .as_slice()
                .iter()
                .map(|digest| Operation::Sign {
                    algorithm: Algorithm::StarkDigest,
                    key: signing.clone(),
                    payload: vec![PayloadPart::Bytes {
                        bytes: digest.to_vec(),
                    }],
                })
                .collect();
            (signs, 64)
        }
        _ => return Err(SignError::InvalidRequest),
    };
    let work = SignRequest {
        receipt: Default::default(),
        context: Context {
            venue: "paradex".into(),
            method: "HOSTED".into(),
            ..Default::default()
        },
        operations,
    };
    work.validate()?;
    let result = provider.sign_ready(&work).ok_or(SignError::Unavailable)??;
    work.validate_result(&result)?;
    if !result.headers.is_empty()
        || result.values.len() != work.operations.len()
        || result.values.iter().any(|value| value.len() != width)
    {
        return Err(SignError::InvalidResult);
    }
    Ok(format!(
        "0x{}",
        safe_cex_crypto::hex(&result.values.concat())
    ))
}

fn lighter(venue: &str) -> bool {
    cfg!(feature = "lighter") && matches!(venue, "lighter" | "lighter-robinhood")
}

/// Lighter signs only words it re-derives from an allowlisted statement for this
/// deployment's chain and this account's API key, and only while the statement's
/// expiry is ahead of the device clock by no more than the venue's lifetime.
#[cfg(feature = "lighter")]
fn lighter_sign(
    venue: &str,
    identities: &Identities,
    account: &Account,
    provider: &Provider,
    to_sign: &str,
    now_ms: f64,
) -> Result<String, SignError> {
    use safe_cex_venue_lighter::sign::{chain_id, statement};
    // Engine and device clocks may differ by this much at most.
    const SKEW_MS: f64 = 30_000.;
    let identity = identities.primary.as_ref().ok_or(SignError::Unavailable)?;
    let decimal = |value: Option<&str>| value.and_then(|text| text.trim().parse::<u64>().ok());
    let api_key_index = decimal(account.api_key_index.as_deref())
        .and_then(|index| u8::try_from(index).ok())
        .ok_or(SignError::Unavailable)?;
    let owner = statement::Owner {
        chain_id: chain_id(venue == "lighter-robinhood", account.testnet),
        account_index: decimal(account.application_id.as_deref()),
        api_key_index,
    };
    let derived = statement::derive(to_sign, &owner).map_err(|_| SignError::InvalidRequest)?;
    let expiry = derived.expiry_ms as f64;
    if !now_ms.is_finite()
        || expiry <= now_ms
        || expiry > now_ms + statement::MAX_LIFETIME_MS as f64 + SKEW_MS
    {
        return Err(SignError::InvalidRequest);
    }
    let signing = identity.signing_ref()?.clone();
    // The hedged nonce is keyed by the scalar and the message, so fixed entropy
    // degrades to deterministic signing, never to a reused nonce.
    let operations = derived
        .preimages
        .into_iter()
        .map(|preimage| {
            let mut bytes = vec![0; 32];
            bytes.extend_from_slice(&preimage);
            Operation::Sign {
                algorithm: Algorithm::SchnorrDigest,
                key: signing.clone(),
                payload: vec![PayloadPart::Bytes { bytes }],
            }
        })
        .collect::<Vec<_>>();
    let work = SignRequest {
        receipt: Default::default(),
        context: Context {
            venue: venue.into(),
            method: "HOSTED".into(),
            ..Default::default()
        },
        operations,
    };
    work.validate()?;
    let result = provider.sign_ready(&work).ok_or(SignError::Unavailable)??;
    work.validate_result(&result)?;
    if !result.headers.is_empty() || result.values.iter().any(|value| value.len() != 80) {
        return Err(SignError::InvalidResult);
    }
    Ok(format!(
        "0x{}",
        safe_cex_crypto::hex(&result.values.concat())
    ))
}

/// Derive: `derive-address` confirms the session key address the account names (its
/// `key`); `derive-login` and `derive-order` rebuild the login and trade digests from a
/// statement bound to the owner wallet (the Application ID), this signer and the
/// account's network, returning the address and each signature (v 27/28). A supplied
/// digest is never signed.
#[cfg(feature = "derive")]
fn derive(
    identities: &Identities,
    account: &Account,
    provider: &Provider,
    to_sign: &str,
    output_format: &str,
    now_ms: f64,
) -> Result<String, SignError> {
    use safe_cex_venue_derive::statement;
    let identity = identities.primary.as_ref().ok_or(SignError::Unavailable)?;
    let signing = identity.signing_ref()?.clone();
    let owner = account
        .application_id
        .as_deref()
        .ok_or(SignError::Unavailable)?;
    let run = |operations: Vec<Operation>| -> Result<Vec<Vec<u8>>, SignError> {
        let work = SignRequest {
            receipt: Default::default(),
            context: Context {
                venue: "derive".into(),
                method: "HOSTED".into(),
                ..Default::default()
            },
            operations,
        };
        work.validate()?;
        let result = provider.sign_ready(&work).ok_or(SignError::Unavailable)??;
        work.validate_result(&result)?;
        if !result.headers.is_empty() || result.values.first().is_none_or(|a| a.len() != 20) {
            return Err(SignError::InvalidResult);
        }
        Ok(result.values.clone())
    };
    let address = || Operation::PublicAddress {
        key: signing.clone(),
    };
    let sign = |digest: [u8; 32]| Operation::Sign {
        algorithm: Algorithm::Secp256k1Digest,
        key: signing.clone(),
        payload: vec![PayloadPart::Bytes {
            bytes: digest.to_vec(),
        }],
    };
    let values = match output_format {
        "derive-address" => {
            let claimed = safe_cex_venue_derive::sign::parse_address(to_sign)
                .map_err(|_| SignError::InvalidRequest)?;
            let values = run(vec![address()])?;
            if values[0].as_slice() != claimed {
                return Err(SignError::InvalidRequest);
            }
            values
        }
        "derive-login" => {
            let digest = statement::login_digest_for(to_sign, owner, now_ms)?;
            run(vec![address(), sign(digest)])?
        }
        "derive-order" => {
            // The action digest names the signer, so the device reads its own address first.
            let own: [u8; 20] = run(vec![address()])?[0]
                .as_slice()
                .try_into()
                .map_err(|_| SignError::InvalidResult)?;
            let (action, login) = statement::order_digests(
                to_sign,
                &statement::Signer {
                    owner,
                    address: own,
                    testnet: account.testnet,
                    now_ms,
                },
            )?;
            let values = run(vec![address(), sign(action), sign(login)])?;
            if values[0] != own {
                return Err(SignError::InvalidResult);
            }
            values
        }
        _ => return Err(SignError::InvalidRequest),
    };
    let mut joined = values[0].clone();
    for signature in &values[1..] {
        if signature.len() != 65 {
            return Err(SignError::InvalidResult);
        }
        let mut signature = signature.clone();
        match &mut signature[64] {
            v @ (0 | 1) => *v += 27,
            27 | 28 => {}
            _ => return Err(SignError::InvalidResult),
        }
        joined.extend_from_slice(&signature);
    }
    Ok(format!("0x{}", safe_cex_crypto::hex(&joined)))
}

/// Answer a remote wallet request: wallet formats use hex, Aster request
/// formats return a JSON credential/signature batch.
/// `now_ms` is the device's protocol clock, for families whose statements expire.
pub fn sign(
    venue: &str,
    identities: &Identities,
    account: &Account,
    provider: &Provider,
    to_sign: &str,
    output_format: &str,
    now_ms: f64,
) -> Result<String, SignError> {
    if !admitted(venue) {
        return Err(SignError::Unsupported);
    }
    #[cfg(feature = "asterdex")]
    if venue == "asterdex" {
        return asterdex::sign(
            identities,
            account,
            provider,
            to_sign,
            output_format,
            now_ms,
        );
    }
    #[cfg(feature = "derive")]
    if venue == "derive" {
        return derive(
            identities,
            account,
            provider,
            to_sign,
            output_format,
            now_ms,
        );
    }
    if output_format.starts_with("derive-") {
        return Err(SignError::Unsupported);
    }
    #[cfg(feature = "grvt")]
    if venue == "grvt" {
        return grvt::sign(
            identities,
            account,
            provider,
            to_sign,
            output_format,
            now_ms,
        );
    }
    if output_format.starts_with("grvt-") {
        return Err(SignError::Unsupported);
    }
    if (venue == "txflow") != output_format.starts_with("txflow-") {
        return Err(SignError::InvalidRequest);
    }
    if venue == "txflow" && !account.testnet {
        return Err(SignError::InvalidRequest);
    }
    let paradex_format = output_format.starts_with("paradex-");
    if paradex_format != (venue == "paradex") {
        return Err(SignError::InvalidRequest);
    }
    #[cfg(feature = "paradex")]
    if paradex_format {
        return paradex(
            identities,
            account,
            provider,
            to_sign,
            output_format,
            now_ms,
        );
    }
    // Lighter signs nothing but its own statements, and no other family signs them.
    if lighter(venue) != (output_format == "lighter-tx") {
        return Err(SignError::InvalidRequest);
    }
    #[cfg(feature = "lighter")]
    if lighter(venue) {
        return lighter_sign(venue, identities, account, provider, to_sign, now_ms);
    }
    let _ = now_ms;
    let identity = identities.primary.as_ref().ok_or(SignError::Unavailable)?;
    let signing = identity.signing_ref()?.clone();
    // A Lighter-only build has no Hyperliquid signature arm to push.
    #[cfg_attr(not(feature = "hyperliquid"), allow(unused_mut))]
    let mut operations = vec![Operation::PublicAddress {
        key: signing.clone(),
    }];
    match output_format {
        "hyperliquid-address" | "txflow-address" => {
            let own = account.key.as_deref().ok_or(SignError::Unavailable)?;
            if !to_sign.eq_ignore_ascii_case(own) {
                return Err(SignError::InvalidRequest);
            }
        }
        #[cfg(feature = "hyperliquid")]
        "hyperliquid-l1" => {
            use safe_cex_venue_hyperliquid::sign::statement;
            let digest = statement::derive(
                to_sign,
                &statement::Account {
                    mainnet: !account.testnet,
                    vault: account.vault.as_deref(),
                },
            )?;
            operations.push(Operation::Sign {
                algorithm: Algorithm::Secp256k1Digest,
                key: signing,
                payload: vec![PayloadPart::Bytes {
                    bytes: digest.to_vec(),
                }],
            });
        }
        #[cfg(feature = "txflow")]
        "txflow-agent" => {
            let digest = safe_cex_venue_txflow::sign::statement::derive(
                to_sign,
                account
                    .application_id
                    .as_deref()
                    .ok_or(SignError::Unavailable)?,
                account.vault.as_deref(),
            )?;
            operations.push(Operation::Sign {
                algorithm: Algorithm::Secp256k1Digest,
                key: signing,
                payload: vec![PayloadPart::Bytes {
                    bytes: digest.to_vec(),
                }],
            });
        }
        _ => return Err(SignError::InvalidRequest),
    }
    let work = SignRequest {
        receipt: Default::default(),
        context: Context {
            venue: venue.into(),
            method: "HOSTED".into(),
            ..Default::default()
        },
        operations,
    };
    work.validate()?;
    let result = provider.sign_ready(&work).ok_or(SignError::Unavailable)??;
    work.validate_result(&result)?;
    if !result.headers.is_empty() {
        return Err(SignError::InvalidResult);
    }
    let value = match result.values.as_slice() {
        [address] if address.len() == 20 && work.operations.len() == 1 => address.clone(),
        [address, signature] if address.len() == 20 && signature.len() == 65 => {
            let mut signature = signature.clone();
            match &mut signature[64] {
                v @ (0 | 1) => *v += 27,
                27 | 28 => {}
                _ => return Err(SignError::InvalidResult),
            }
            signature
        }
        _ => return Err(SignError::InvalidResult),
    };
    Ok(format!("0x{}", safe_cex_crypto::hex(&value)))
}
