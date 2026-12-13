//! Dispatch-time GRVT login and immutable order signing, including hosted statements.
use crate::account::{BUILDER_MAINNET, BUILDER_TESTNET};
use crate::sign;
use safe_cex_crypto::{ethereum, hex};
use safe_cex_engine::model::TimeInForce;
use safe_cex_engine::signing::{
    Algorithm, Context, Identity, KeyRef, Operation, PayloadPart, SignError, SignReceipt,
    SignRequest, SignResult,
};
use safe_cex_engine::{Action, DispatchContext, Method, SignStep};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

const CREATE: &str = "/lite/v1/create_order";
const LOGIN: &str = "/auth/api_key/login";
const ORDER_HEADERS: &[(&str, &str)] = &[("Content-Type", "application/json")];
const LOGIN_HEADERS: &[(&str, &str)] = &[
    ("Content-Type", "application/json"),
    ("X-Grvt-Remember-Me", "true"),
    ("Cookie", "rm=true"),
];

#[derive(Clone, Debug)]
pub struct OrderFields {
    pub subaccount: String,
    pub instrument: String,
    pub asset_id: [u8; 32],
    pub base_decimals: i32,
    pub amount: String,
    pub limit_price: Option<String>,
    pub buying: bool,
    pub time_in_force: TimeInForce,
    pub reduce_only: bool,
    pub nonce: u32,
    pub expiration_ns: i64,
    pub client_id: String,
    pub created_ns: u64,
    pub trigger: Option<Trigger>,
}

/// Materialized once after call admission; preparing a packet never changes these fields.
#[derive(Clone)]
pub struct FrozenOrder {
    fields: OrderFields,
    digest: [u8; 32],
    testnet: bool,
    builder_fee_exempt: bool,
    time_in_force: &'static str,
    post_only: bool,
    statement: String,
}
impl FrozenOrder {
    pub fn new(
        fields: OrderFields,
        testnet: bool,
        builder_fee_exempt: bool,
    ) -> Result<Self, SignError> {
        let sub_account_id = fields
            .subaccount
            .parse::<u64>()
            .map_err(|_| SignError::InvalidRequest)?;
        let contract_size = sign::scaled_u64(&fields.amount, fields.base_decimals)
            .map_err(|_| SignError::InvalidRequest)?;
        let limit_price = fields
            .limit_price
            .as_deref()
            .map(|price| sign::scaled_u64(price, 9))
            .transpose()
            .map_err(|_| SignError::InvalidRequest)?
            .unwrap_or(0);
        if fields.instrument.is_empty()
            || contract_size == 0
            || (fields.limit_price.is_some() && limit_price == 0)
            || !crate::trading::valid_client(&fields.client_id)
            || fields.expiration_ns <= 0
            || fields.expiration_ns % 1_000_000 != 0
            || fields.created_ns >= fields.expiration_ns as u64
        {
            return Err(SignError::InvalidRequest);
        }
        let (time_in_force, code, post_only) = match fields.time_in_force {
            TimeInForce::GoodTillCancel => ("GOOD_TILL_TIME", 1, false),
            TimeInForce::PostOnly => ("GOOD_TILL_TIME", 1, true),
            TimeInForce::ImmediateOrCancel => ("IMMEDIATE_OR_CANCEL", 3, false),
            TimeInForce::FillOrKill => ("FILL_OR_KILL", 4, false),
        };
        if fields.limit_price.is_none() && post_only {
            return Err(SignError::InvalidRequest);
        }
        let legs = [sign::OrderLeg {
            asset_id: fields.asset_id,
            contract_size,
            limit_price,
            is_buying: fields.buying,
        }];
        let digest = sign::digest(
            &sign::Order {
                sub_account_id,
                is_market: fields.limit_price.is_none(),
                time_in_force: code,
                post_only,
                reduce_only: fields.reduce_only,
                legs: &legs,
                builder: tealstreet_builder(testnet, builder_fee_exempt)?,
                nonce: fields.nonce,
                expiration: fields.expiration_ns,
            },
            if testnet { 326 } else { 325 },
        )
        .map_err(|_| SignError::InvalidRequest)?;
        let statement = serde_json::to_string(&Statement {
            subaccount: sub_account_id.to_string(),
            testnet,
            asset_id: hex(&fields.asset_id),
            amount: contract_size.to_string(),
            price: limit_price.to_string(),
            buying: fields.buying,
            market: fields.limit_price.is_none(),
            tif: code,
            post_only,
            reduce_only: fields.reduce_only,
            nonce: fields.nonce,
            expiration: fields.expiration_ns.to_string(),
            builder_fee_exempt,
        })
        .map_err(|_| SignError::InvalidRequest)?;
        Ok(Self {
            fields,
            digest,
            statement,
            testnet,
            builder_fee_exempt,
            time_in_force,
            post_only,
        })
    }
    /// Preflight-only wire shape; never released to transport before signing.
    pub(crate) fn preview(&self, signer: String) -> Result<String, SignError> {
        self.render(signer, &[0; 65])
    }
    pub(crate) fn restore_client(&mut self, client: String) {
        self.fields.client_id = client;
    }
    pub fn statement(&self) -> &str {
        &self.statement
    }
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }
    pub fn expiry_ms(&self) -> f64 {
        (self.fields.expiration_ns / 1_000_000) as f64
    }
    fn render(&self, signer: String, signature: &[u8]) -> Result<String, SignError> {
        let f = &self.fields;
        serde_json::to_string(&Create {
            o: Placement {
                sa: f.subaccount.clone(),
                im: f.limit_price.is_none(),
                ti: self.time_in_force,
                po: self.post_only,
                ro: f.reduce_only,
                l: [Leg {
                    i: f.instrument.clone(),
                    s: f.amount.clone(),
                    lp: f.limit_price.clone(),
                    ib: f.buying,
                }],
                s: Signature {
                    s: signer,
                    r: format!("0x{}", hex(&signature[..32])),
                    s1: format!("0x{}", hex(&signature[32..64])),
                    v: match signature[64] {
                        0 | 1 => signature[64] + 27,
                        value => value,
                    },
                    e: f.expiration_ns.to_string(),
                    n: f.nonce,
                    ci: if self.testnet { "326" } else { "325" },
                },
                m: Metadata {
                    co: f.client_id.clone(),
                    ct: f.created_ns.to_string(),
                    t: f.trigger.clone(),
                },
                b: (!self.builder_fee_exempt).then_some(if self.testnet {
                    BUILDER_TESTNET
                } else {
                    BUILDER_MAINNET
                }),
                bf: (!self.builder_fee_exempt).then_some("0.03"),
            },
        })
        .map_err(|_| SignError::InvalidResult)
    }
}

pub struct CreateOrder {
    signing: KeyRef,
    expected_signer: String,
    expected_address: [u8; 20],
    order: Arc<FrozenOrder>,
    prepared: Option<SignRequest>,
    hosted: bool,
    session_headers: Vec<(&'static str, String)>,
}
impl CreateOrder {
    pub fn new(
        identity: &Identity,
        expected_signer: &str,
        order: Arc<FrozenOrder>,
    ) -> Result<Self, SignError> {
        identity.validate().map_err(|_| SignError::InvalidRequest)?;
        let expected_signer =
            ethereum::get_address(expected_signer).map_err(|_| SignError::InvalidRequest)?;
        let expected_address =
            sign::parse_address(&expected_signer).map_err(|_| SignError::InvalidRequest)?;
        Ok(Self {
            signing: identity.signing_ref()?.clone(),
            expected_signer,
            expected_address,
            order,
            prepared: None,
            hosted: false,
            session_headers: vec![],
        })
    }
    pub fn hosted(mut self, headers: Vec<(&'static str, String)>) -> Self {
        self.hosted = true;
        self.session_headers = headers;
        self
    }
    pub fn url(&self) -> String {
        format!(
            "https://trades{}.grvt.io{CREATE}",
            if self.order.testnet { ".testnet" } else { "" }
        )
    }
}
impl SignStep for CreateOrder {
    fn unsigned_http_headers(&self) -> &'static [(&'static str, &'static str)] {
        ORDER_HEADERS
    }
    fn prepare(
        &mut self,
        outbound: &mut Action,
        dispatch: &DispatchContext<'_>,
    ) -> Result<SignRequest, SignError> {
        self.prepared = None;
        attest(outbound, &self.url(), ORDER_HEADERS)?;
        if !dispatch.now_ms.is_finite() || dispatch.now_ms < 0. {
            return Err(SignError::InvalidRequest);
        }
        if dispatch.now_ms >= self.order.expiry_ms() {
            return Err(SignError::TimedOut);
        }
        let mut work = SignRequest {
            receipt: SignReceipt {
                stamp_ms: None,
                expiry_ms: Some(self.order.expiry_ms()),
                nonce: None,
            },
            operations: vec![
                Operation::PublicAddress {
                    key: self.signing.clone(),
                },
                Operation::Sign {
                    algorithm: Algorithm::Secp256k1Digest,
                    key: self.signing.clone(),
                    payload: vec![PayloadPart::Bytes {
                        bytes: self.order.digest.to_vec(),
                    }],
                },
            ],
            context: context(&self.url(), CREATE),
        };
        if self.hosted {
            work.operations.insert(
                0,
                Operation::Sha256 {
                    payload: vec![PayloadPart::Bytes {
                        bytes: self.order.statement.as_bytes().to_vec(),
                    }],
                },
            );
        }
        work.validate()?;
        self.prepared = Some(work.clone());
        Ok(work)
    }
    fn apply(&mut self, outbound: &mut Action, result: &SignResult) -> Result<(), SignError> {
        let work = self.prepared.take().ok_or(SignError::InvalidResult)?;
        attest(outbound, &self.url(), ORDER_HEADERS)?;
        work.validate_result(result)?;
        if self.hosted
            && result.values[0] != safe_cex_crypto::sha256(self.order.statement.as_bytes())
        {
            return Err(SignError::InvalidResult);
        }
        let offset = usize::from(self.hosted);
        if result.values[offset].as_slice() != self.expected_address
            || !ethereum::signed_by(
                &self.order.digest,
                &result.values[offset + 1],
                &self.expected_signer,
            )
        {
            return Err(SignError::InvalidResult);
        }
        let body = self
            .order
            .render(self.expected_signer.clone(), &result.values[offset + 1])?;
        let Action::Http(http) = outbound else {
            return Err(SignError::InvalidRequest);
        };
        http.body = Some(body);
        http.headers.extend(self.session_headers.clone());
        Ok(())
    }
    fn freshness_ms(&self) -> f64 {
        20_000.
    }
}

/// Nonempty installed login credential only; Empty-intent selection belongs to G3.
pub struct Login {
    credential: KeyRef,
    testnet: bool,
    prepared: Option<SignRequest>,
}
impl Login {
    pub fn new(credential: KeyRef, testnet: bool) -> Self {
        Self {
            credential,
            testnet,
            prepared: None,
        }
    }
    pub fn url(&self) -> String {
        format!(
            "https://edge{}.grvt.io{LOGIN}",
            if self.testnet { ".testnet" } else { "" }
        )
    }
}
impl SignStep for Login {
    fn unsigned_http_headers(&self) -> &'static [(&'static str, &'static str)] {
        LOGIN_HEADERS
    }
    fn prepare(
        &mut self,
        outbound: &mut Action,
        _: &DispatchContext<'_>,
    ) -> Result<SignRequest, SignError> {
        self.prepared = None;
        attest(outbound, &self.url(), LOGIN_HEADERS)?;
        let work = SignRequest {
            receipt: SignReceipt::default(),
            operations: vec![Operation::Present {
                key: self.credential.clone(),
            }],
            context: context(&self.url(), LOGIN),
        };
        work.validate()?;
        self.prepared = Some(work.clone());
        Ok(work)
    }
    fn apply(&mut self, outbound: &mut Action, result: &SignResult) -> Result<(), SignError> {
        let work = self.prepared.take().ok_or(SignError::InvalidResult)?;
        attest(outbound, &self.url(), LOGIN_HEADERS)?;
        work.validate_result(result)?;
        let api_key =
            std::str::from_utf8(&result.values[0]).map_err(|_| SignError::InvalidResult)?;
        #[derive(Serialize)]
        struct Body<'a> {
            api_key: &'a str,
        }
        let body =
            serde_json::to_string(&Body { api_key }).map_err(|_| SignError::InvalidResult)?;
        let Action::Http(http) = outbound else {
            return Err(SignError::InvalidRequest);
        };
        http.body = Some(body);
        Ok(())
    }
    fn freshness_ms(&self) -> f64 {
        20_000.
    }
}
fn context(url: &str, path: &str) -> Context {
    Context {
        venue: "grvt".into(),
        method: "POST".into(),
        host: url
            .strip_prefix("https://")
            .unwrap_or(url)
            .split('/')
            .next()
            .unwrap_or_default()
            .into(),
        path: path.into(),
    }
}
fn attest(outbound: &Action, url: &str, headers: &[(&str, &str)]) -> Result<(), SignError> {
    let Action::Http(http) = outbound else {
        return Err(SignError::InvalidRequest);
    };
    if http.method != Method::Post
        || http.url != url
        || http.body.is_some()
        || !http.signer_headers.is_empty()
        || http.headers.len() != headers.len()
        || !http.headers.iter().zip(headers).all(
            |((name, value), (expected_name, expected_value))| {
                name == expected_name && value == expected_value
            },
        )
    {
        return Err(SignError::InvalidRequest);
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Create {
    pub(crate) o: Placement,
}
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Placement {
    pub(crate) sa: String,
    pub(crate) im: bool,
    pub(crate) ti: &'static str,
    pub(crate) po: bool,
    pub(crate) ro: bool,
    pub(crate) l: [Leg; 1],
    pub(crate) s: Signature,
    pub(crate) m: Metadata,
    /// Absent for a builder-fee exempt account, whose signature is a plain `Order`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) b: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bf: Option<&'static str>,
}
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Leg {
    pub(crate) i: String,
    pub(crate) s: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) lp: Option<String>,
    pub(crate) ib: bool,
}
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Signature {
    pub(crate) s: String,
    pub(crate) r: String,
    pub(crate) s1: String,
    pub(crate) v: u8,
    pub(crate) e: String,
    pub(crate) n: u32,
    pub(crate) ci: &'static str,
}
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Metadata {
    pub(crate) co: String,
    pub(crate) ct: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) t: Option<Trigger>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Trigger {
    pub tt: &'static str,
    pub t: TriggerDetails,
}
#[derive(Clone, Debug, Serialize)]
pub struct TriggerDetails {
    pub tb: &'static str,
    pub tp: String,
    pub cp: bool,
    pub is: bool,
}

#[cfg(test)]
#[path = "../tests/support/provider_recipes.rs"]
mod tests;

/// Public, closed order statement. The device derives the digest itself.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Statement {
    subaccount: String,
    testnet: bool,
    asset_id: String,
    amount: String,
    price: String,
    buying: bool,
    market: bool,
    tif: u8,
    post_only: bool,
    reduce_only: bool,
    nonce: u32,
    expiration: String,
    /// Present only when true, so a fee-carrying statement keeps its original text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    builder_fee_exempt: bool,
}

/// Tealstreet's builder and 0.03% fee, or none for a builder-fee exempt account.
fn tealstreet_builder(testnet: bool, exempt: bool) -> Result<Option<sign::BuilderFee>, SignError> {
    if exempt {
        return Ok(None);
    }
    Ok(Some(sign::BuilderFee {
        address: sign::parse_address(if testnet {
            BUILDER_TESTNET
        } else {
            BUILDER_MAINNET
        })
        .map_err(|_| SignError::InvalidRequest)?,
        fee: sign::builder_fee("0.03").map_err(|_| SignError::InvalidRequest)?,
    }))
}

pub fn hosted_digest(
    text: &str,
    subaccount: &str,
    testnet: bool,
    now: f64,
) -> Result<[u8; 32], SignError> {
    let input: Statement = serde_json::from_str(text).map_err(|_| SignError::InvalidRequest)?;
    let invalid = || SignError::InvalidRequest;
    let decimal = |s: &str| -> Result<u64, SignError> {
        let n = s.parse::<u64>().map_err(|_| invalid())?;
        if n.to_string() != s {
            return Err(invalid());
        }
        Ok(n)
    };
    let expiration = decimal(&input.expiration)?;
    if input.subaccount != subaccount
        || input.testnet != testnet
        || !now.is_finite()
        || now < 0.
        || expiration % 1_000_000 != 0
        || expiration as f64 / 1_000_000. <= now
        || expiration as f64 / 1_000_000. > now + 3_630_000.
        || !matches!(input.tif, 1 | 3 | 4)
        || (input.post_only && (input.market || input.tif != 1))
        || input.asset_id.len() != 64
    {
        return Err(invalid());
    }
    let mut asset = [0; 32];
    for (index, pair) in input
        .asset_id
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .enumerate()
    {
        asset[index] = u8::from_str_radix(std::str::from_utf8(pair).map_err(|_| invalid())?, 16)
            .map_err(|_| invalid())?;
    }
    let amount = decimal(&input.amount)?;
    let price = decimal(&input.price)?;
    if amount == 0 || (input.market && price != 0) || (!input.market && price == 0) {
        return Err(invalid());
    }
    sign::digest(
        &sign::Order {
            sub_account_id: decimal(&input.subaccount)?,
            is_market: input.market,
            time_in_force: input.tif,
            post_only: input.post_only,
            reduce_only: input.reduce_only,
            legs: &[sign::OrderLeg {
                asset_id: asset,
                contract_size: amount,
                limit_price: price,
                is_buying: input.buying,
            }],
            builder: tealstreet_builder(testnet, input.builder_fee_exempt)?,
            nonce: input.nonce,
            expiration: i64::try_from(expiration).map_err(|_| invalid())?,
        },
        if testnet { 326 } else { 325 },
    )
    .map_err(|_| invalid())
}
