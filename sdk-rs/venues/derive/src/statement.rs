//! Hosted signing statements. A keyless server sends one to the device holding the
//! session key, and the device rebuilds every digest from it for its own owner wallet,
//! its own signer and its account's network. Only trade actions exist: the module is
//! fixed, so no statement can sign a transfer or withdrawal. The venue derives its
//! own digests through the same functions, so the two sides cannot disagree.
use crate::sign::{
    Action, E18, Network, TRADE_MODULE, TradeData, login_digest, parse_address, parse_uint256,
};
use safe_cex_engine::signing::SignError;
use serde::{Deserialize, Serialize};

pub const LOGIN: &str = "derive-login/1";
pub const ORDER: &str = "derive-order/1";
/// A statement's stamp may differ from the signing clock by at most this.
pub const FRESH_MS: u64 = 60_000;
/// Derive's longest order expiry.
pub const MAX_LIFETIME_SEC: u64 = 120 * 86_400;
const MAX_LEN: usize = 4096;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Login<'a> {
    kind: &'a str,
    owner: &'a str,
    timestamp: u64,
}

/// The order fields an action signature commits to; the recipient is the subaccount.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Order {
    pub kind: String,
    pub owner: String,
    pub testnet: bool,
    pub subaccount_id: u64,
    pub nonce: u64,
    pub expiry: u64,
    /// The login stamp in milliseconds; the action's clock is checked against it.
    pub timestamp: u64,
    pub asset: String,
    pub sub_id: String,
    pub limit_price: String,
    pub amount: String,
    pub max_fee: String,
    pub is_bid: bool,
}

/// Who signs: the device's own wallet and session key, and its clock.
pub struct Signer<'a> {
    pub owner: &'a str,
    pub address: [u8; 20],
    pub testnet: bool,
    pub now_ms: f64,
}

fn invalid<T>(_: T) -> SignError {
    SignError::InvalidRequest
}

fn fresh(timestamp: u64, now_ms: f64) -> Result<(), SignError> {
    if !now_ms.is_finite() || now_ms < 0. || (timestamp as f64 - now_ms).abs() > FRESH_MS as f64 {
        return Err(SignError::InvalidRequest);
    }
    Ok(())
}

fn same_owner(claimed: &str, own: &str) -> Result<[u8; 20], SignError> {
    let claimed = parse_address(claimed).map_err(invalid)?;
    if claimed != parse_address(own).map_err(invalid)? {
        return Err(SignError::InvalidRequest);
    }
    Ok(claimed)
}

pub fn login(owner: &str, timestamp: u64) -> String {
    serde_json::to_string(&Login {
        kind: LOGIN,
        owner,
        timestamp,
    })
    .expect("login statement")
}

pub fn order(statement: &Order) -> String {
    serde_json::to_string(statement).expect("order statement")
}

/// The login digest, for a fresh stamp under the signer's own wallet.
pub fn login_digest_for(text: &str, owner: &str, now_ms: f64) -> Result<[u8; 32], SignError> {
    if text.len() > MAX_LEN {
        return Err(SignError::InvalidRequest);
    }
    let statement: Login<'_> = serde_json::from_str(text).map_err(invalid)?;
    if statement.kind != LOGIN {
        return Err(SignError::InvalidRequest);
    }
    same_owner(statement.owner, owner)?;
    fresh(statement.timestamp, now_ms)?;
    Ok(login_digest(statement.timestamp))
}

/// The action digest and the login digest of an order statement, as the device
/// checks it: the nonce must also sit within the freshness window of the stamp.
pub fn order_digests(text: &str, signer: &Signer<'_>) -> Result<([u8; 32], [u8; 32]), SignError> {
    digests(text, signer, true)
}

/// The engine's own derivation. Its nonce comes from the raw host clock and its
/// stamp from the calibrated protocol clock, which can sit apart after a suspend
/// or a clock correction, so it does not bind one to the other.
pub(crate) fn engine_order_digests(
    text: &str,
    signer: &Signer<'_>,
) -> Result<([u8; 32], [u8; 32]), SignError> {
    digests(text, signer, false)
}

fn digests(
    text: &str,
    signer: &Signer<'_>,
    bind_nonce: bool,
) -> Result<([u8; 32], [u8; 32]), SignError> {
    if text.len() > MAX_LEN {
        return Err(SignError::InvalidRequest);
    }
    let s: Order = serde_json::from_str(text).map_err(invalid)?;
    let owner = same_owner(&s.owner, signer.owner)?;
    let stamp_sec = s.timestamp / 1000;
    if s.kind != ORDER
        || s.testnet != signer.testnet
        || s.expiry <= stamp_sec
        // A stamp within the freshness window can still carry an expiry already past.
        || (s.expiry as f64) * 1000. <= signer.now_ms
        || s.expiry > stamp_sec + MAX_LIFETIME_SEC
        || bind_nonce && (s.nonce / 1_000_000).abs_diff(s.timestamp) > FRESH_MS
    {
        return Err(SignError::InvalidRequest);
    }
    fresh(s.timestamp, signer.now_ms)?;
    let parse = |value: &str| E18::parse(value).map_err(invalid);
    let data = TradeData {
        asset: parse_address(&s.asset).map_err(invalid)?,
        sub_id: parse_uint256(&s.sub_id).map_err(invalid)?,
        limit_price: parse(&s.limit_price)?,
        amount: parse(&s.amount)?,
        max_fee: parse(&s.max_fee)?,
        recipient_id: s.subaccount_id,
        is_bid: s.is_bid,
    }
    .encode()
    .map_err(invalid)?;
    let network = if s.testnet {
        Network::Testnet
    } else {
        Network::Mainnet
    };
    let action = Action {
        subaccount_id: s.subaccount_id,
        nonce: s.nonce,
        module: TRADE_MODULE,
        data: &data,
        expiry: s.expiry,
        owner,
        signer: signer.address,
    }
    .digest(network);
    Ok((action, login_digest(s.timestamp)))
}
