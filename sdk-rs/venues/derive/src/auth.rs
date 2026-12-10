//! Session login signed by the provider: `X-Derive*` headers on private REST calls
//! and the `public/login` frame on the private socket. Both sign EIP-191 over the
//! decimal millisecond stamp; the owner wallet is public and never a credential.
use crate::sign::login_digest;
use safe_cex_crypto::{ethereum, hex};
use safe_cex_engine::signing::{
    Algorithm, Context, Identity, KeyRef, Operation, PayloadPart, SignError, SignReceipt,
    SignRequest, SignResult,
};
use safe_cex_engine::{Action, DispatchContext, Method, SignStep};
use serde::Serialize;

pub const HEADERS: &[(&str, &str)] = &[("Content-Type", "application/json")];
const PROTECTED_HEADERS: &[&str] = &[
    "X-DeriveWallet",
    "X-DeriveTimestamp",
    "X-DeriveSignature",
    "Content-Type",
];
/// The JSON-RPC id of the socket login; its reply is the only auth evidence.
pub const LOGIN_ID: &str = "login";

/// The stamp a login signature commits to, its digest and its statement's hash.
struct Prepared {
    stamp_ms: u64,
    digest: [u8; 32],
    statement: [u8; 32],
}

fn signing(identity: &Identity) -> Result<KeyRef, SignError> {
    Ok(identity.signing_ref()?.clone())
}

/// `[statement, address, login signature]`: the statement lets a keyless server
/// ask the device holding the session key, which rebuilds the digest itself.
fn login_work(
    key: &KeyRef,
    owner: &str,
    stamp_ms: u64,
    host: &str,
    path: &str,
    method: &str,
) -> Result<(SignRequest, Prepared), SignError> {
    let digest = login_digest(stamp_ms);
    let statement = crate::statement::login(owner, stamp_ms);
    let statement_hash = safe_cex_crypto::sha256(statement.as_bytes());
    let work = SignRequest {
        receipt: SignReceipt {
            stamp_ms: Some(stamp_ms as f64),
            nonce: None,
            expiry_ms: None,
        },
        context: Context {
            venue: "derive".into(),
            method: method.into(),
            host: host.into(),
            path: path.into(),
        },
        operations: vec![
            Operation::Sha256 {
                payload: vec![PayloadPart::Bytes {
                    bytes: statement.into_bytes(),
                }],
            },
            Operation::PublicAddress { key: key.clone() },
            Operation::Sign {
                algorithm: Algorithm::Secp256k1Digest,
                key: key.clone(),
                payload: vec![PayloadPart::Bytes {
                    bytes: digest.to_vec(),
                }],
            },
        ],
    };
    work.validate()?;
    Ok((
        work,
        Prepared {
            stamp_ms,
            digest,
            statement: statement_hash,
        },
    ))
}

/// The login signature, from a result whose statement hash is the one we sent.
fn login_signature(
    work: &SignRequest,
    prepared: &Prepared,
    result: &SignResult,
) -> Result<String, SignError> {
    work.validate_result(result)?;
    if result.values[0] != prepared.statement {
        return Err(SignError::InvalidResult);
    }
    signature(&result.values, 2, &prepared.digest)
}

/// `0x` + r || s || v (27/28) by the provider's own public address (value 1),
/// refusing a high-S signature or one that does not recover to that address.
pub(crate) fn signature(
    values: &[Vec<u8>],
    index: usize,
    digest: &[u8; 32],
) -> Result<String, SignError> {
    const HALF_ORDER: [u8; 32] = [
        0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x5d, 0x57, 0x6e, 0x73, 0x57, 0xa4, 0x50, 0x1d, 0xdf, 0xe9, 0x2f, 0x46, 0x68, 0x1b,
        0x20, 0xa0,
    ];
    let signature = values.get(index).ok_or(SignError::InvalidResult)?;
    let address = values
        .get(1)
        .filter(|a| a.len() == 20)
        .ok_or(SignError::InvalidResult)?;
    let signer = ethereum::get_address(&format!("0x{}", hex(address)))
        .map_err(|_| SignError::InvalidResult)?;
    if signature.len() != 65
        || signature[32..64] > HALF_ORDER[..]
        || !matches!(signature[64], 0 | 1 | 27 | 28)
        || !ethereum::signed_by(digest, signature, &signer)
    {
        return Err(SignError::InvalidResult);
    }
    let v = match signature[64] {
        0 | 1 => signature[64] + 27,
        v => v,
    };
    Ok(format!("0x{}{v:02x}", hex(&signature[..64])))
}

fn split_url(url: &str) -> Result<(&str, &str), SignError> {
    let rest = url
        .strip_prefix("https://")
        .ok_or(SignError::InvalidRequest)?;
    let slash = rest.find('/').ok_or(SignError::InvalidRequest)?;
    Ok((&rest[..slash], &rest[slash..]))
}

/// A private REST call authenticated by fresh login headers. The body is the
/// call's own params, fixed before signing.
pub struct Headers {
    identity: Identity,
    wallet: String,
    url: String,
    body: Option<String>,
    prepared: Option<(SignRequest, Prepared)>,
}

impl Headers {
    pub fn new(identity: Identity, wallet: String, url: String, body: Option<String>) -> Self {
        Self {
            identity,
            wallet,
            url,
            body,
            prepared: None,
        }
    }

    fn attest(&self, outbound: &Action) -> Result<(), SignError> {
        let Action::Http(http) = outbound else {
            return Err(SignError::InvalidRequest);
        };
        if http.method != Method::Post
            || http.url != self.url
            || http.body != self.body
            || !http.signer_headers.is_empty()
            || !http
                .headers
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .eq(HEADERS.iter().copied())
        {
            return Err(SignError::InvalidRequest);
        }
        Ok(())
    }
}

impl SignStep for Headers {
    fn unsigned_http_headers(&self) -> &'static [(&'static str, &'static str)] {
        HEADERS
    }

    fn prepare(
        &mut self,
        outbound: &mut Action,
        dispatch: &DispatchContext<'_>,
    ) -> Result<SignRequest, SignError> {
        self.prepared = None;
        self.attest(outbound)?;
        ethereum::get_address(&self.wallet).map_err(|_| SignError::InvalidRequest)?;
        let key = signing(&self.identity)?;
        let (host, path) = split_url(&self.url)?;
        let (work, prepared) = login_work(
            &key,
            &self.wallet,
            dispatch.stamp_ms().floor() as u64,
            host,
            path,
            "POST",
        )?;
        self.prepared = Some((work.clone(), prepared));
        Ok(work)
    }

    fn apply(&mut self, outbound: &mut Action, result: &SignResult) -> Result<(), SignError> {
        let (work, prepared) = self.prepared.take().ok_or(SignError::InvalidResult)?;
        self.attest(outbound)?;
        let signature = login_signature(&work, &prepared, result)?;
        let Action::Http(http) = outbound else {
            return Err(SignError::InvalidRequest);
        };
        http.headers.extend([
            ("X-DeriveWallet", self.wallet.clone()),
            ("X-DeriveTimestamp", prepared.stamp_ms.to_string()),
            ("X-DeriveSignature", signature),
        ]);
        Ok(())
    }

    fn freshness_ms(&self) -> f64 {
        20_000.
    }

    fn result_header_policy(&self) -> safe_cex_engine::signing_headers::ResultHeaderPolicy {
        result_header_policy()
    }
}

/// The login headers are signing results; a caller may not supply them.
pub(crate) fn result_header_policy() -> safe_cex_engine::signing_headers::ResultHeaderPolicy {
    safe_cex_engine::signing_headers::ResultHeaderPolicy::Http {
        protected: PROTECTED_HEADERS,
    }
}

/// The private socket's `public/login`, replacing an empty frame at dispatch.
pub struct WsLogin {
    identity: Identity,
    wallet: String,
    host: &'static str,
    prepared: Option<(SignRequest, Prepared)>,
}

impl WsLogin {
    pub fn new(identity: Identity, wallet: String, host: &'static str) -> Self {
        Self {
            identity,
            wallet,
            host,
            prepared: None,
        }
    }
}

impl SignStep for WsLogin {
    fn prepare(
        &mut self,
        outbound: &mut Action,
        dispatch: &DispatchContext<'_>,
    ) -> Result<SignRequest, SignError> {
        self.prepared = None;
        if !matches!(outbound, Action::WsSend { .. }) {
            return Err(SignError::InvalidRequest);
        }
        ethereum::get_address(&self.wallet).map_err(|_| SignError::InvalidRequest)?;
        let key = signing(&self.identity)?;
        let (work, prepared) = login_work(
            &key,
            &self.wallet,
            dispatch.stamp_ms().floor() as u64,
            self.host,
            "/v3/ws",
            "WS",
        )?;
        self.prepared = Some((work.clone(), prepared));
        Ok(work)
    }

    fn apply(&mut self, outbound: &mut Action, result: &SignResult) -> Result<(), SignError> {
        let (work, prepared) = self.prepared.take().ok_or(SignError::InvalidResult)?;
        let signature = login_signature(&work, &prepared, result)?;
        let Action::WsSend { text, .. } = outbound else {
            return Err(SignError::InvalidRequest);
        };
        #[derive(Serialize)]
        struct Params<'a> {
            wallet: &'a str,
            timestamp: String,
            signature: &'a str,
        }
        #[derive(Serialize)]
        struct Login<'a> {
            id: &'static str,
            method: &'static str,
            params: Params<'a>,
        }
        *text = serde_json::to_string(&Login {
            id: LOGIN_ID,
            method: "public/login",
            params: Params {
                wallet: &self.wallet,
                timestamp: prepared.stamp_ms.to_string(),
                signature: &signature,
            },
        })
        .map_err(|_| SignError::InvalidResult)?;
        Ok(())
    }

    fn freshness_ms(&self) -> f64 {
        20_000.
    }
}
