//! A `private/order` body signed at dispatch: the nonce comes from the selected,
//! address-bound claim and the expiry from the dispatch stamp, so both are fixed
//! only once the request is about to leave. The same step adds the session-login
//! headers every private call carries.
use crate::sign::{E18, Network, TradeData, parse_address, parse_uint256};
use crate::statement;
use safe_cex_crypto::{ethereum, hex};
use safe_cex_engine::signing::{
    Algorithm, Context, Identity, KeyRef, Operation, PayloadPart, SignError, SignReceipt,
    SignRequest, SignResult,
};
use safe_cex_engine::{DispatchContext, HttpRequest, Method, SignStep};
use serde::Serialize;

/// The unsigned order fields, in the order the body lists them.
#[derive(Clone, Debug, Serialize)]
pub struct OrderParams {
    pub instrument_name: String,
    pub subaccount_id: u64,
    pub direction: &'static str,
    pub order_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<&'static str>,
    pub amount: String,
    pub limit_price: String,
    pub max_fee: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub referral_code: &'static str,
    /// Trigger orders only: `stoploss` or `takeprofit`, watching the mark price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_price_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_price: Option<String>,
    /// `private/replace` only: the open order this one replaces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id_to_cancel: Option<String>,
    /// `private/replace` only: refuse unless the old order has filled exactly this much.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_filled_amount: Option<String>,
}

/// What the signature commits to besides the body fields.
pub struct Terms {
    pub asset: String,
    pub sub_id: String,
    pub owner: String,
    pub network: Network,
    /// Seconds from the dispatch stamp to `signature_expiry_sec`.
    pub lifetime_sec: u64,
}

struct Prepared {
    work: SignRequest,
    statement: String,
    digest: [u8; 32],
    login: [u8; 32],
    stamp_ms: u64,
    nonce: u64,
    expiry: u64,
}

pub struct Order {
    signing: KeyRef,
    claim: safe_cex_engine::nonce::NonceClaim,
    address: [u8; 20],
    signer: String,
    url: String,
    host: String,
    path: String,
    params: OrderParams,
    data: TradeData,
    terms: Terms,
    prepared: Option<Prepared>,
}

pub const HEADERS: &[(&str, &str)] = &[("Content-Type", "application/json")];

impl Order {
    pub fn new(
        identity: &Identity,
        claim: safe_cex_engine::nonce::NonceClaim,
        url: String,
        params: OrderParams,
        terms: Terms,
    ) -> Result<Self, SignError> {
        let signing = identity.signing_ref()?.clone();
        let address = identity.verified_signing_address()?;
        let signer = ethereum::get_address(&format!("0x{}", hex(&address)))
            .map_err(|_| SignError::InvalidRequest)?;
        let (host, path) = url
            .strip_prefix("https://")
            .and_then(|rest| rest.find('/').map(|slash| rest.split_at(slash)))
            .map(|(host, path)| (host.to_owned(), path.to_owned()))
            .ok_or(SignError::InvalidRequest)?;
        let parse = |value: &str| E18::parse(value).map_err(|_| SignError::InvalidRequest);
        let data = TradeData {
            asset: parse_address(&terms.asset).map_err(|_| SignError::InvalidRequest)?,
            sub_id: parse_uint256(&terms.sub_id).map_err(|_| SignError::InvalidRequest)?,
            limit_price: parse(&params.limit_price)?,
            amount: parse(&params.amount)?,
            max_fee: parse(&params.max_fee)?,
            recipient_id: params.subaccount_id,
            is_bid: params.direction == "buy",
        };
        data.encode().map_err(|_| SignError::InvalidRequest)?;
        parse_address(&terms.owner).map_err(|_| SignError::InvalidRequest)?;
        Ok(Self {
            signing,
            claim,
            address,
            signer,
            url,
            host,
            path,
            params,
            data,
            terms,
            prepared: None,
        })
    }

    fn attest(&self, request: &HttpRequest) -> Result<(), SignError> {
        if request.method != Method::Post
            || request.url != self.url
            || request.body.is_some()
            || !request.signer_headers.is_empty()
            || !request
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

impl SignStep for Order {
    fn nonce_claim(&self) -> Option<&safe_cex_engine::nonce::NonceClaim> {
        Some(&self.claim)
    }
    fn unsigned_http_headers(&self) -> &'static [(&'static str, &'static str)] {
        HEADERS
    }
    fn prepare(
        &mut self,
        action: &mut safe_cex_engine::Action,
        dispatch: &DispatchContext<'_>,
    ) -> Result<SignRequest, SignError> {
        self.prepared = None;
        let safe_cex_engine::Action::Http(request) = action else {
            return Err(SignError::InvalidRequest);
        };
        self.attest(request)?;
        let nonce = dispatch
            .reserve_nonce(&self.claim)
            .map_err(|error| match error {
                safe_cex_engine::nonce::NonceError::InvalidTime
                | safe_cex_engine::nonce::NonceError::InvalidClaim => SignError::InvalidRequest,
                _ => SignError::Unavailable,
            })?;
        let stamp_ms = dispatch.stamp_ms();
        if !stamp_ms.is_finite() || stamp_ms < 0. {
            return Err(SignError::InvalidRequest);
        }
        let stamp = stamp_ms.floor() as u64;
        let expiry = stamp / 1000 + self.terms.lifetime_sec;
        let testnet = self.terms.network == Network::Testnet;
        let text = statement::order(&statement::Order {
            kind: statement::ORDER.into(),
            owner: self.terms.owner.clone(),
            testnet,
            subaccount_id: self.params.subaccount_id,
            nonce,
            expiry,
            timestamp: stamp,
            asset: self.terms.asset.clone(),
            sub_id: self.terms.sub_id.clone(),
            limit_price: self.params.limit_price.clone(),
            amount: self.params.amount.clone(),
            max_fee: self.params.max_fee.clone(),
            is_bid: self.data.is_bid,
        });
        // The device's derivation, so a hosted signature matches, without its
        // nonce bound: the engine's nonce and stamp come from different clocks.
        let (digest, login) = statement::engine_order_digests(
            &text,
            &statement::Signer {
                owner: &self.terms.owner,
                address: self.address,
                testnet,
                now_ms: stamp as f64,
            },
        )?;
        let work = SignRequest {
            receipt: SignReceipt {
                stamp_ms: Some(stamp_ms),
                nonce: Some(nonce),
                expiry_ms: Some(expiry as f64 * 1000.),
            },
            context: Context {
                venue: "derive".into(),
                method: "POST".into(),
                host: self.host.clone(),
                path: self.path.clone(),
            },
            operations: vec![
                Operation::Sha256 {
                    payload: vec![PayloadPart::Bytes {
                        bytes: text.clone().into_bytes(),
                    }],
                },
                Operation::PublicAddress {
                    key: self.signing.clone(),
                },
                Operation::Sign {
                    algorithm: Algorithm::Secp256k1Digest,
                    key: self.signing.clone(),
                    payload: vec![PayloadPart::Bytes {
                        bytes: digest.to_vec(),
                    }],
                },
                Operation::Sign {
                    algorithm: Algorithm::Secp256k1Digest,
                    key: self.signing.clone(),
                    payload: vec![PayloadPart::Bytes {
                        bytes: login.to_vec(),
                    }],
                },
            ],
        };
        work.validate()?;
        self.prepared = Some(Prepared {
            work: work.clone(),
            statement: text,
            digest,
            login,
            stamp_ms: stamp,
            nonce,
            expiry,
        });
        Ok(work)
    }
    fn apply(
        &mut self,
        action: &mut safe_cex_engine::Action,
        result: &SignResult,
    ) -> Result<(), SignError> {
        let prepared = self.prepared.take().ok_or(SignError::InvalidResult)?;
        let safe_cex_engine::Action::Http(request) = action else {
            return Err(SignError::InvalidRequest);
        };
        self.attest(request)?;
        prepared.work.validate_result(result)?;
        if result.values[0] != safe_cex_crypto::sha256(prepared.statement.as_bytes())
            || result.values[1].as_slice() != self.address
        {
            return Err(SignError::InvalidResult);
        }
        let signature = crate::auth::signature(&result.values, 2, &prepared.digest)?;
        let login = crate::auth::signature(&result.values, 3, &prepared.login)?;
        #[derive(Serialize)]
        struct Body<'a> {
            #[serde(flatten)]
            params: &'a OrderParams,
            nonce: String,
            signature_expiry_sec: u64,
            signer: &'a str,
            signature: String,
        }
        request.body = Some(
            serde_json::to_string(&Body {
                params: &self.params,
                nonce: prepared.nonce.to_string(),
                signature_expiry_sec: prepared.expiry,
                signer: &self.signer,
                signature,
            })
            .map_err(|_| SignError::InvalidResult)?,
        );
        request.headers.extend([
            ("X-DeriveWallet", self.terms.owner.clone()),
            ("X-DeriveTimestamp", prepared.stamp_ms.to_string()),
            ("X-DeriveSignature", login),
        ]);
        Ok(())
    }
    fn freshness_ms(&self) -> f64 {
        20_000.
    }
}
