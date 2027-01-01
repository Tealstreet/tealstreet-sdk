//! Today's `wss /account` JSON envelope (NX `services/exchange-server/src/server.ts`).
pub use crate::publication::{RequestedInterval, RequestedTickers};
use safe_cex_engine::builder_fee::BuilderFee;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Account settings and an optional encrypted handover; no plaintext API secret.
#[derive(Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InitPayload {
    pub account_name: String,
    pub exchange_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_mode: Option<String>,
    #[serde(
        default,
        deserialize_with = "coinbase_algorithm",
        skip_serializing_if = "Option::is_none"
    )]
    pub coinbase_jwt_algorithm: Option<safe_cex_remote_signer::CoinbaseJwtAlgorithm>,
    /// Consumed on this connection; never included in serialized settings.
    #[serde(default, skip_serializing)]
    pub sealed: Option<crate::delegated::Sealed>,
    /// AGT-54: claim this session's parked DELEGATED account without a handover.
    /// Connection-local, like `sealed`; never a setting or fingerprint field.
    #[serde(default, skip_serializing)]
    pub resume: Option<bool>,
    /// An explicit COSIGNED choice: once this join proves possession, a DELEGATED resident is
    /// stopped and its key erased instead of being joined. Connection-local, like `resume`.
    #[serde(default, skip_serializing)]
    pub release_delegated: Option<bool>,
    /// With `release_delegated`: the user was told this account's algos keep running, so a
    /// resident that would be released and stopped instead refuses (`mode_transition_changed`).
    #[serde(default, skip_serializing)]
    pub release_in_place_only: Option<bool>,
    /// An explicit DELEGATED choice: the only init that may lift the bar a release left on
    /// this account. Connection-local, like `release_delegated`.
    #[serde(default, skip_serializing)]
    pub claim_delegated: Option<bool>,
    /// Explicitly replace this owner's disconnected resident after the new proof succeeds.
    #[serde(default, skip_serializing)]
    pub replace_retained_account: Option<String>,
    /// TEAL-206: this client dedupes roll notices by `noticeId`, so it hears a pending one on
    /// every join rather than once per user. Connection-local, like `resume`.
    #[serde(default, skip_serializing)]
    pub server_notices_per_device: Option<bool>,
    /// TEAL-838: this client stands its Auto SL maintainer down while the resident advertises
    /// `autoStopWriter: "resident"`, so it does not count as a writer (§15.1). Connection-local.
    #[serde(default, skip_serializing)]
    pub auto_stop_stands_down: Option<bool>,
    /// The previous socket's in-band `resumeProof`; the URL's resume id alone is not enough.
    #[serde(default, skip_serializing)]
    pub resume_proof: Option<String>,
    /// Reply provenance only; never an engine option or account fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Output cadence for this connection only; never an engine setting or identity.
    #[serde(default, skip_serializing)]
    pub publish_interval_ms: RequestedInterval,
    /// The ticker rows this connection receives; absent or null is the full table.
    /// Connection-local, like `publish_interval_ms`; unrelated to `tuning.activeTickerSymbols`.
    #[serde(default, skip_serializing)]
    pub active_ticker_symbols: RequestedTickers,
    /// TEAL-406: the native-section revision this connection reads; `2` or more
    /// selects keyed patches. Absent or anything else keeps whole sections.
    #[serde(default, skip_serializing)]
    pub scxf_section_deltas: Option<serde_json::Value>,
    /// The trader's own builder rate (TEAL-758), `null` while the client does not know it.
    /// Never part of the fingerprint: a running resident takes it as `set-builder-fee`.
    #[serde(default, skip_serializing)]
    pub builder_fee_bps: BuilderFee,
    #[serde(default, deserialize_with = "key")]
    pub key: String,
    #[serde(default, deserialize_with = "text")]
    pub passphrase: Option<String>,
    pub testnet: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tuning: Option<safe_cex_venues::DisplayTuning>,
    #[serde(default, deserialize_with = "text")]
    pub application_id: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub api_key_index: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub paradex_address: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub subkey_address: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub subaccount: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub orderly_exchange_id: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub grvt_trading_account_id: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub grvt_signer_address: Option<String>,
    pub tealstreet_proxy: Option<bool>,
    pub tealstreet_tunnel: Option<bool>,
    pub tealstreet_ws_route: Option<bool>,
    #[serde(default, deserialize_with = "text")]
    pub proxy_region: Option<String>,
    pub public_only: Option<bool>,
    pub hyperliquid_builder: Option<HyperliquidBuilder>,
    /// Actual agent/wallet signer, distinct from the public account read address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hyperliquid_signer_address: Option<String>,
    /// The Hyperliquid vault the account trades; without it orders go to the main wallet.
    #[serde(default, deserialize_with = "text")]
    pub vault: Option<String>,
    /// Bybit's regional site (`BRA_BTL` selects the Brazil host and header).
    #[serde(default, deserialize_with = "text")]
    pub bybit_site_id: Option<String>,
    pub enable_spot_markets: Option<bool>,
    pub enable_inverse_markets: Option<bool>,
    pub enable_option_markets: Option<bool>,
    /// The client's OKX sub-broker code, untrusted: `engine_options` sends only a valid
    /// OKX `tag`, on OKX venues, and a malformed one never fails the init.
    #[serde(
        default,
        deserialize_with = "lenient_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub okx_broker_id: Option<String>,
    /// The browser's `options.extra`, of which only the HyroTrader demo mark is read.
    #[serde(
        default,
        deserialize_with = "hyrotrader_extra",
        skip_serializing_if = "Option::is_none"
    )]
    pub extra: Option<InitExtra>,
    /// Diagnostics only; excluded from the init fingerprint.
    #[serde(skip_serializing)]
    pub verbose: Option<bool>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InitExtra {
    pub hyrotrader_mode: HyrotraderDemo,
}

/// The one mode that changes anything: every other value is an ordinary account.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum HyrotraderDemo {
    Demo,
}

impl InitPayload {
    /// The shared HyroTrader demo account, which only the demo simulator knows.
    pub(crate) fn is_hyrotrader_demo(&self) -> bool {
        self.exchange_name == "hyrotrader" && self.extra.is_some() && self.testnet != Some(true)
    }

    /// Drops the client's own choice of broker or builder, leaving the server's defaults.
    pub(crate) fn drop_client_broker(&mut self) {
        self.hyperliquid_builder = None;
        self.okx_broker_id = None;
        self.builder_fee_bps = BuilderFee::Standard;
    }
}

impl std::fmt::Debug for InitPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InitPayload { .. }")
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HyperliquidBuilder {
    pub address: String,
    pub fee_tenths_bps: f64,
}

/// Browser account fields are JS values: a stored index may be a number and an
/// unset field may be null, and neither may fail the whole init.
fn text<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(text) => Some(text),
        Value::Number(number) => Some(number.to_string()),
        Value::Null => None,
        other => {
            return Err(serde::de::Error::invalid_type(
                serde::de::Unexpected::Other(&other.to_string()),
                &"a string",
            ));
        }
    })
}

/// A string, or nothing for any other JSON value.
fn lenient_text<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(text) => Some(text),
        _ => None,
    })
}

fn hyrotrader_extra<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<InitExtra>, D::Error> {
    let extra = Value::deserialize(deserializer)?;
    Ok((extra["hyrotraderMode"] == "demo").then_some(InitExtra {
        hyrotrader_mode: HyrotraderDemo::Demo,
    }))
}

fn key<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(text(deserializer)?.unwrap_or_default())
}

fn coinbase_algorithm<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<safe_cex_remote_signer::CoinbaseJwtAlgorithm>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(|value| {
            safe_cex_remote_signer::CoinbaseJwtAlgorithm::deserialize(
                serde::de::value::StringDeserializer::<D::Error>::new(value),
            )
            .map_err(|_| serde::de::Error::custom("Invalid Coinbase JWT algorithm"))
        })
        .transpose()
}

/// Builds a malformed publication field's refusal for an account name and init flag.
pub type PublicationRefusal = fn(Option<&str>, bool) -> String;

impl InitPayload {
    /// Identifies what an account's engine is built from; an init with the same
    /// one shares the account (see `accounts::build_fingerprint`).
    pub fn fingerprint(&self) -> String {
        crate::accounts::build_fingerprint(self)
    }

    /// This connection's publication choices, or the refusal for a malformed one.
    pub fn publication(&self) -> Result<crate::publication::Preferences, PublicationRefusal> {
        let interval: PublicationRefusal =
            |name, init| publish_interval_refused(name, "invalid_publish_interval", init);
        let tickers: PublicationRefusal =
            |name, init| active_ticker_symbols_refused(name, "invalid_active_ticker_symbols", init);
        let interval = self.publish_interval_ms.millis().ok_or(interval)?;
        let tickers = self.active_ticker_symbols.selection().ok_or(tickers)?;
        let section_deltas = self
            .scxf_section_deltas
            .as_ref()
            .and_then(serde_json::Value::as_u64)
            .is_some_and(|revision| {
                revision >= u64::from(safe_cex_engine::store_frame_wire::delta::REVISION)
            });
        Ok(crate::publication::Preferences {
            interval,
            tickers,
            section_deltas,
        })
    }
}

#[derive(Deserialize)]
pub struct AccountMsg {
    pub op: String,
    #[serde(default)]
    pub data: Value,
    #[serde(rename = "accountName")]
    pub account_name: Option<String>,
}

impl std::fmt::Debug for AccountMsg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccountMsg { .. }")
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApplySettings {
    pub account_name: String,
    /// Missing bindings deserialize so the handler can visibly refuse them.
    pub instance_id: Option<String>,
}

/// A client's risk policy report. `mode` alone serves the automated-opening gate; the resident's
/// Auto SL also needs every record, each `{}` when empty (`RiskPolicy::delivery`).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RiskPolicy {
    pub account_name: String,
    pub instance_id: Option<String>,
    pub revision: u64,
    pub mode: Value,
    /// The client holds records it cannot send (unreadable or over its size limit), so the ones the
    /// resident has may be out of date. An older client that never sends records leaves it out.
    #[serde(default)]
    pub unsendable: bool,
    #[serde(default)]
    pub planned_stops: Value,
    #[serde(default)]
    pub frozen: Value,
    #[serde(default)]
    pub excluded: Value,
    #[serde(default)]
    pub owned: Value,
    /// The opaque key this client's pages know the account by between devices (TEAL-1248). An
    /// older client leaves it out, and then no page is told that the resident writes.
    #[serde(default)]
    pub lease: Option<String>,
}

impl RiskPolicy {
    /// What the resident reads: only this account's rows, filed under the name it runs as, since a
    /// second device may label the same venue account differently.
    pub fn delivery(&self, resident: &str) -> crate::resident_auto_stop::Delivery {
        let row = |record: &Value| match record.get(&self.account_name) {
            Some(row) => json!({ resident: row }),
            None => json!({}),
        };
        let planned = row(&self.planned_stops);
        let planned_stops = serde_json::from_value(planned).ok();
        let mode_only = self.unsendable
            || planned_stops.is_none()
            || [
                &self.planned_stops,
                &self.frozen,
                &self.excluded,
                &self.owned,
            ]
            .iter()
            .any(|record| !record.is_object());
        // the ownership record is maps by account, beside a few members of its own
        let owned = self.owned.as_object().into_iter().flatten();
        let owned = owned.map(|(key, member)| {
            let member = if member.is_object() {
                row(member)
            } else {
                member.clone()
            };
            (key.clone(), member)
        });
        crate::resident_auto_stop::Delivery {
            revision: self.revision,
            mode: self.mode.clone(),
            planned_stops: planned_stops.unwrap_or_default(),
            frozen: row(&self.frozen),
            excluded: row(&self.excluded),
            owned: Value::Object(owned.collect()),
            mode_only,
            unsendable: self.unsendable,
            lease: self
                .lease
                .clone()
                .filter(|key| tealstreet_events::v1::valid_lease_key(key)),
            saved: false,
            auto_stop_off_at: None,
            transit: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "t", content = "d", rename_all = "kebab-case")]
pub enum Inbound {
    #[serde(rename = "order.submit")]
    OrderSubmit(crate::order_contract::OrderSubmit),
    #[serde(rename = "order.action")]
    OrderAction(crate::order_actions::WireRequest),
    #[serde(rename = "order.actionCancelQueued")]
    OrderActionCancelQueued(crate::order_actions::CancelQueued),
    #[serde(rename = "order.cancelQueued")]
    OrderCancelQueued(crate::order_contract::CancelQueued),
    Init(Box<InitPayload>),
    ApplySettings(ApplySettings),
    #[serde(rename = "risk.policy")]
    RiskPolicy(RiskPolicy),
    Msg(AccountMsg),
    SignRes(Value),
    Dispose {
        #[serde(rename = "accountName")]
        account_name: String,
        /// The page keeps its signer for the algos' stop cancels until `account:stopped`.
        #[serde(default, rename = "signStop")]
        sign_stop: bool,
    },
    EchoRes(Value),
    Ping(Option<PingData>),
    Perf(Value),
    Verbose(Value),
}

impl std::fmt::Debug for Inbound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Inbound { .. }")
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct PingData {
    #[serde(default)]
    pub accounts: Vec<String>,
}

/// `t` first: the client routes `session`, `pong`, `echo` and `sign-req` by
/// their exact `{"t":"<type>"` prefix, and this crate's `json!` maps serialize
/// keys sorted, which put `d` ahead.
fn envelope(t: &str, d: Value) -> String {
    format!(r#"{{"t":"{t}","d":{d}}}"#)
}

/// A dropped frame's `t`, for the log only: a short `[A-Za-z.-]` name, or a fixed label.
/// Nothing else from the frame is ever read for it (TEAL-1264).
pub(crate) fn frame_kind(text: &str) -> String {
    let Ok(frame) = serde_json::from_str::<Value>(text) else {
        return "unparsable".into();
    };
    let Some(kind) = frame.get("t") else {
        return "untyped".into();
    };
    match kind.as_str() {
        Some(kind)
            if (1..=32).contains(&kind.len())
                && kind
                    .bytes()
                    .all(|b| b.is_ascii_alphabetic() || b == b'.' || b == b'-') =>
        {
            kind.into()
        }
        _ => "unnamed".into(),
    }
}

pub(crate) fn account_name(text: &str) -> Option<String> {
    let frame: Value = serde_json::from_str(text).ok()?;
    frame["d"]["accountName"].as_str().map(str::to_owned)
}

pub(crate) fn with_instance_id(text: String, instance_id: &str) -> String {
    let Ok(mut frame) = serde_json::from_str::<Value>(&text) else {
        return text;
    };
    let kind = match frame["t"].as_str() {
        Some("msg") => "msg",
        Some("sign-req") => "sign-req",
        Some("order.ack") => "order.ack",
        Some("order.outcome") => "order.outcome",
        Some("order.actionAck") => "order.actionAck",
        Some("order.actionOutcome") => "order.actionOutcome",
        _ => return text,
    };
    let Some(data) = frame["d"].as_object_mut() else {
        return text;
    };
    data.insert("instanceId".into(), instance_id.into());
    envelope(kind, frame["d"].take())
}

pub(crate) fn with_account_label(text: String, label: &str) -> String {
    let Ok(mut frame) = serde_json::from_str::<Value>(&text) else {
        return text;
    };
    let kind = match frame["t"].as_str() {
        Some("msg") => "msg",
        Some("sign-req") => "sign-req",
        _ => return text,
    };
    let Some(data) = frame["d"].as_object_mut() else {
        return text;
    };
    if data.get("accountName").and_then(Value::as_str) == Some(label) {
        return text;
    }
    if data.get("op").and_then(Value::as_str) == Some("twap:stateUpdate")
        && let Some(rows) = data.get_mut("data").and_then(Value::as_object_mut)
    {
        for row in rows.values_mut() {
            for field in ["options", "state"] {
                if let Some(fields) = row.get_mut(field).and_then(Value::as_object_mut) {
                    fields.insert("accountName".into(), label.into());
                }
            }
        }
    }
    let named = data.insert("accountName".into(), label.into());
    // the ownership record is keyed by account name, and a client reads only its own (TEAL-656)
    if data.get("op").and_then(Value::as_str) == Some("auto-stop-owned")
        && let Some(named) = named.as_ref().and_then(Value::as_str)
        && let Some(maps) = data
            .get_mut("data")
            .and_then(|data| data.get_mut("autoStopOwned"))
            .and_then(Value::as_object_mut)
    {
        for map in maps.values_mut().filter_map(Value::as_object_mut) {
            if let Some(rows) = map.remove(named) {
                map.insert(label.into(), rows);
            }
        }
    }
    envelope(kind, frame["d"].take())
}

pub fn msg(account_name: &str, op: &str, data: Value) -> String {
    envelope(
        "msg",
        json!({"op": op, "accountName": account_name, "data": data}),
    )
}

pub fn order_frame(kind: &str, account_name: &str, mut data: Value) -> String {
    data["accountName"] = account_name.into();
    envelope(kind, data)
}

pub fn delegated_key(account_name: &str, offer: &crate::delegated::KeyOffer) -> String {
    let mut data = serde_json::to_value(offer).expect("public offer serializes");
    data["op"] = "delegated-key".into();
    data["accountName"] = account_name.into();
    envelope("msg", data)
}

pub fn frame(account_name: &str, seq: u64, snapshot: bool, scxf: &[u8]) -> String {
    use base64::Engine as _;
    envelope(
        "msg",
        json!({
            "op": "frame",
            "accountName": account_name,
            "seq": seq,
            "snapshot": snapshot,
            "data": base64::engine::general_purpose::STANDARD.encode(scxf),
        }),
    )
}

pub fn error(account_name: Option<&str>, message: &str) -> String {
    envelope(
        "msg",
        json!({"op": "error", "accountName": account_name, "data": [message]}),
    )
}

/// Diagnostic stop reasons; these never authorize retries or lifecycle changes.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum AccountStopReason {
    ResumeExpired,
    Removed,
    Replaced,
    Crashed,
    Unknown,
}

pub fn account_stopped(account_name: &str, reason: AccountStopReason) -> String {
    envelope(
        "msg",
        json!({"op":"error", "accountName":account_name,
        "data":["account stopped", {"reason":reason}]}),
    )
}

/// Optional error metadata; old clients still receive the original first argument.
pub fn moving(account_name: &str, message: &str) -> String {
    envelope(
        "msg",
        json!({"op":"error", "accountName":account_name,
        "data":[message, {"reason":"moving"}]}),
    )
}

/// An algo error: shown even over a reconnect or to a hidden tab (`forceToast`), which
/// would otherwise only log it, since it can mean an order is left resting.
pub fn algo_error(account_name: &str, message: Value) -> String {
    envelope(
        "msg",
        json!({
            "op": "error",
            "accountName": account_name,
            "data": [message, {"forceToast": true}],
        }),
    )
}

/// A server-wide algo notice the page decides whether to show: it is sent to every
/// user after a roll, a reassignment or a fence, whether or not they ran anything,
/// so the page shows it only to an account with TWAPs or chases. Closed set: a new
/// code needs the page's allowlist (`serverAlgoNotice.ts` in tealstreet-next) too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeCode {
    /// A roll left the account needing its key on this box.
    ServerInterruptedKeyNeeded,
    /// The previous box's owner was released, or its lease expired.
    ServerOwnerReleased,
    /// The router fenced this box: chases stopped, TWAPs paused.
    ServerFenceAlgosStopped,
}

impl NoticeCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ServerInterruptedKeyNeeded => "server_interrupted_key_needed",
            Self::ServerOwnerReleased => "server_owner_released",
            Self::ServerFenceAlgosStopped => "server_fence_algos_stopped",
        }
    }
}

/// An algo error, and for an algo's stop notice the algo it names
/// (`{"kind": "chase"|"twap", "id"}`), so the page can dedupe it exactly.
pub fn algo_notice(
    account_name: &str,
    message: &str,
    algo: Option<&crate::algos::AlgoRef>,
) -> String {
    coded_algo_notice(account_name, message, algo, None)
}

/// An algo notice that also names its closed `noticeCode`, so the page routes it
/// by code rather than by its English text (see `NoticeCode`).
pub fn coded_algo_notice(
    account_name: &str,
    message: &str,
    algo: Option<&crate::algos::AlgoRef>,
    code: Option<NoticeCode>,
) -> String {
    let mut options = json!({"forceToast": true});
    if let Some(algo) = algo {
        options["algo"] = json!({"kind": algo.kind, "id": algo.id});
    }
    if let Some(code) = code {
        options["noticeCode"] = json!(code.as_str());
    }
    notice_frame(account_name, message, options)
}

/// A roll notice an opted-in client may hear on every join: `noticeId` names the
/// interruption, so each device shows it once (TEAL-206). Older clients ignore it.
pub fn server_notice(
    account_name: &str,
    message: &str,
    code: NoticeCode,
    notice_id: &str,
) -> String {
    let options = json!({"forceToast": true, "noticeCode": code.as_str(), "noticeId": notice_id});
    notice_frame(account_name, message, options)
}

fn notice_frame(account_name: &str, message: &str, options: Value) -> String {
    envelope(
        "msg",
        json!({
            "op": "error",
            "accountName": account_name,
            "data": [message, options],
        }),
    )
}

/// An init the server will not build: shown to the user at once (`forceToast`),
/// and marked `initRefused` so the client can stop waiting for that account to load.
pub fn init_refused(account_name: &str, message: &str) -> String {
    envelope(
        "msg",
        json!({
            "op": "error",
            "accountName": account_name,
            "data": [message, {"forceToast": true, "initRefused": true}],
        }),
    )
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SessionRefusal {
    NotAdmitted,
    NameTooLong,
    SymbolTooLong,
    IntervalTooLong,
    EarlyNamesLimit,
    EarlyTopicsLimit,
    EarlyBytesLimit,
    RegistrationLimit,
}

pub(crate) fn session_refused(name: Option<&str>, reason: SessionRefusal, init: bool) -> String {
    let message = match reason {
        SessionRefusal::NotAdmitted => "Account is not admitted on this connection",
        SessionRefusal::NameTooLong => "Account name exceeds the connection limit",
        SessionRefusal::SymbolTooLong => "Topic symbol exceeds the connection limit",
        SessionRefusal::IntervalTooLong => "Topic interval exceeds the connection limit",
        _ => "Connection subscription or registration limit reached",
    };
    let mut options =
        json!({"sessionRefused":true,"kind":"session","reason":reason,"outcome":"notSent"});
    if init {
        options["initRefused"] = true.into();
    }
    envelope(
        "msg",
        json!({"op":"error","accountName":name,"data":[message,options]}),
    )
}

/// Verified credentials with incompatible shared settings are not a key refusal.
pub(crate) fn init_settings_conflict(
    account_name: &str,
    conflict: crate::accounts::SettingsConflict,
    stage: InitRefusalStage,
) -> String {
    let fields = conflict.names();
    let message = format!(
        "Shared account settings differ ({}). Existing orders and algos are unchanged. Join with the current settings and use apply-settings before reinitializing.",
        fields.join(", ")
    );
    msg(
        account_name,
        "error",
        json!([message, {
            "forceToast": true, "initRefused": true, "kind": "settings-conflict", "transient": false,
            "differing_fields": fields, "stage": stage,
        }]),
    )
}

/// A closed refusal for connection-local publication metadata; never echo input.
pub fn publish_interval_refused(
    account_name: Option<&str>,
    kind: &'static str,
    init: bool,
) -> String {
    let message = match kind {
        "not_admitted" => "Account is not admitted; publish interval was not changed",
        "auth_expired" => crate::auth::TOKEN_EXPIRED,
        _ => "Publish interval must be an integer number of milliseconds",
    };
    let mut options = json!({"kind":kind,"publishIntervalRefused":true});
    if init {
        options["initRefused"] = true.into();
        options["forceToast"] = true.into();
    }
    envelope(
        "msg",
        json!({"op":"error","accountName":account_name,"data":[message,options]}),
    )
}

/// A closed refusal for a connection-local ticker selection; never echo input.
pub fn active_ticker_symbols_refused(
    account_name: Option<&str>,
    kind: &'static str,
    init: bool,
) -> String {
    let message = match kind {
        "not_admitted" => "Account is not admitted; active ticker symbols were not changed",
        "auth_expired" => crate::auth::TOKEN_EXPIRED,
        _ => "Active ticker symbols must be null or a list of at most 1024 symbols of 1-128 bytes",
    };
    let mut options = json!({"kind":kind,"activeTickerSymbolsRefused":true});
    if init {
        options["initRefused"] = true.into();
        options["forceToast"] = true.into();
    }
    envelope(
        "msg",
        json!({"op":"error","accountName":account_name,"data":[message,options]}),
    )
}

/// A pre-probe registry refusal says nothing about credential validity.
/// Keep the reason opaque on the socket; closed sub-reasons belong in diagnostics.
pub fn init_signing_mode_refused(account_name: &str) -> String {
    msg(
        account_name,
        "error",
        json!([
            "The requested account signing mode is unavailable; account not attached",
            {"forceToast":true, "initRefused":true, "kind":"signing-mode", "transient":false}
        ]),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountSigningMode {
    Cosigned,
    Delegated,
}

impl AccountSigningMode {
    pub fn requested(init: &InitPayload) -> Self {
        if init.signing_mode.as_deref() == Some("delegated") {
            Self::Delegated
        } else {
            Self::Cosigned
        }
    }
}

/// An attachment acknowledgement, never a requested-mode or pending-proof hint.
/// A Delegated one also says whether a Cosigned choice would return the account in
/// place with its algos running (`returnsInPlace`, AGT-383) or release and rebuild it.
/// `accountDigest` is the account's host-notify digest, the id realtime events name it
/// by (REALTIME_EVENTS_v1 §6.1, the Phase 0 account join); clients keep it with the account.
pub fn account_signing_mode(
    account_name: &str,
    account_digest: &str,
    requested: AccountSigningMode,
    actual: AccountSigningMode,
    returns_in_place: bool,
) -> String {
    let mut data = json!({
        "version": 1,
        "requestedMode": requested,
        "actualMode": actual,
        "attached": true,
        "reason": if requested == actual { "requested" } else { "delegated-enabled-elsewhere" },
    });
    // The join's fields are the events crate's `AccountJoinV1`, so web and
    // mobile read them through its generated type (REALTIME_EVENTS_v1 §6.1).
    let join = tealstreet_events::v1::AccountJoinV1 {
        account_digest: account_digest.to_owned(),
    };
    if let (Some(data), Ok(Value::Object(join))) =
        (data.as_object_mut(), serde_json::to_value(join))
    {
        data.extend(join);
    }
    if actual == AccountSigningMode::Delegated {
        data["returnsInPlace"] = returns_in_place.into();
    }
    msg(account_name, "account-signing-mode", data)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeTransitionRefusal {
    Busy,
    Unavailable,
    /// An in-place-only release met a resident that would be stopped instead (TEAL-26).
    Changed,
}

impl ModeTransitionRefusal {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Busy => "mode_transition_busy",
            Self::Unavailable => "mode_transition_unavailable",
            Self::Changed => "mode_transition_changed",
        }
    }

    pub fn transient(self) -> bool {
        self != Self::Unavailable
    }
}

/// A registration whose DELEGATED account a verified explicit Cosigned choice released.
/// Permanent: an automatic re-init from it must not quietly upgrade the account again.
pub fn delegated_released(account_name: &str) -> String {
    msg(
        account_name,
        "error",
        json!([
            "Cosigned was chosen for this account in another tab or on another device, so Delegated stopped here. Choose Delegated again to switch back.",
            {
                "forceToast": true,
                "initRefused": true,
                "kind": "admission",
                "reason": "mode_released",
                "transient": false,
                "requestedMode": AccountSigningMode::Delegated,
                "residentMode": AccountSigningMode::Cosigned,
                "attached": false,
            }
        ]),
    )
}

/// Flowstack's users are offered COSIGNED only: their keys never reach this box.
pub(crate) const DELEGATED_NOT_OFFERED: &str =
    "Delegated is not available for this account. Connect it in Cosigned mode.";

pub(crate) fn delegated_not_offered(account_name: &str, message: &str) -> String {
    msg(
        account_name,
        "error",
        json!([
            message,
            {
                "forceToast": true,
                "initRefused": true,
                "kind": "admission",
                "reason": "delegated_not_offered",
                "transient": false,
                "requestedMode": AccountSigningMode::Delegated,
                "attached": false,
            }
        ]),
    )
}

/// This user's app may not open accounts on the exchange the init names.
pub(crate) fn exchange_not_offered(account_name: &str, message: &str) -> String {
    msg(
        account_name,
        "error",
        json!([
            message,
            {
                "forceToast": true,
                "initRefused": true,
                "kind": "admission",
                "reason": "exchange_not_offered",
                "transient": false,
                "outcome": "notSent",
                "attached": false,
            }
        ]),
    )
}

/// Resident mode describes the account, not authority granted to this candidate.
pub fn init_mode_transition_refused(
    account_name: &str,
    refusal: ModeTransitionRefusal,
    requested: AccountSigningMode,
    resident: AccountSigningMode,
) -> String {
    let message = match refusal {
        ModeTransitionRefusal::Busy => {
            "Delegated handover is busy with existing signing work; account not attached. Existing orders and algos are unchanged."
        }
        ModeTransitionRefusal::Unavailable => {
            "Delegated handover cannot safely change this account's signer; account not attached. Existing orders and algos are unchanged."
        }
        ModeTransitionRefusal::Changed => {
            "This account's Delegated session changed after Cosigned was chosen, so its algos would stop; account not attached. Existing orders and algos are unchanged."
        }
    };
    msg(
        account_name,
        "error",
        json!([
            message,
            {
                "forceToast": true,
                "initRefused": true,
                "kind": "admission",
                "reason": refusal.reason(),
                "transient": refusal.transient(),
                "requestedMode": requested,
                "residentMode": resident,
                "attached": false,
            }
        ]),
    )
}

/// Coarse v1 admission guidance; private error details never enter the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitRefusalReasonClass {
    KeyRejectedIpOrPermissions,
    KeyInvalid,
    VenueUnavailable,
    Unknown,
}

impl InitRefusalReasonClass {
    pub(crate) fn from_error(
        venue: &str,
        error_kind: Option<safe_cex_engine::ErrorKind>,
        venue_code: Option<i64>,
    ) -> Self {
        use safe_cex_engine::ErrorKind;
        match error_kind {
            Some(ErrorKind::AuthPermission) => Self::KeyRejectedIpOrPermissions,
            // HyroTrader can return 10003 (or, on its private socket, no code) for a
            // disabled challenge with unchanged valid credentials; its Bybit CLAUDE
            // contract forbids that inference.
            Some(ErrorKind::AuthInvalid)
                if venue == "hyrotrader" && matches!(venue_code, Some(10003) | None) =>
            {
                Self::Unknown
            }
            Some(ErrorKind::AuthInvalid | ErrorKind::AuthExpired) => {
                // Venue CLAUDE contracts and native auth tables define these broad
                // key refusals; the numeric namespace belongs to the exact venue.
                let broad_key_refusal = matches!(
                    (venue, venue_code),
                    (
                        "binance"
                            | "binancepm"
                            | "binanceinverse"
                            | "binancespot"
                            | "binanceoptions",
                        Some(-2015 | -2014)
                    ) | (
                        "bybit" | "bybitinverse" | "bybitspot" | "bybitdemo",
                        Some(10003 | 10010)
                    ) | (
                        "okx" | "okxeu" | "okxdemo" | "okxeudemo" | "okxspot" | "okxdemospot",
                        Some(50110 | 50111)
                    )
                );
                if broad_key_refusal {
                    Self::KeyRejectedIpOrPermissions
                } else {
                    Self::KeyInvalid
                }
            }
            Some(
                ErrorKind::Network
                | ErrorKind::Timeout
                | ErrorKind::RateLimited
                | ErrorKind::VenueUnavailable,
            ) => Self::VenueUnavailable,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InitRefusalStage {
    Unverified,
    PrivateRead,
    PrivateStartup,
    Options,
    Authority,
    Construction,
    ProbeJoin,
    ProbeClosed,
    SignerSetup,
    ProbeTimeout,
    AccountAttach,
    Authentication,
    VenuePolicy,
    PublicAccount,
    SigningMode,
    Capacity,
    Permit,
    MissingHandover,
    HandoverAttempt,
    HandoverOpen,
    KeyOffer,
}

#[derive(Clone, Default)]
pub struct InitRefusalMetadata {
    pub error_kind: Option<safe_cex_engine::ErrorKind>,
    pub venue_code: Option<i64>,
    pub venue_message: Option<String>,
    pub stage: Option<InitRefusalStage>,
}

impl std::fmt::Debug for InitRefusalMetadata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InitRefusalMetadata")
            .field("error_kind", &self.error_kind)
            .field("venue_code", &self.venue_code)
            .field("stage", &self.stage)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ResidentRefusal {
    #[serde(rename = "delegated-user-limit")]
    User,
    #[serde(rename = "delegated-box-limit")]
    Box,
    #[serde(rename = "retained-replacement-unavailable")]
    Replacement,
    /// Flowstack's users share one cap on this box, in either signing mode.
    #[serde(rename = "flowstack-box-limit")]
    FlowstackBox,
    /// One Flowstack app's share of that cap.
    #[serde(rename = "flowstack-app-limit")]
    FlowstackApp,
    /// One Flowstack user's share of their app's.
    #[serde(rename = "flowstack-user-limit")]
    FlowstackUser,
}

impl ResidentRefusal {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::User => {
                "Your hosted account limit has been reached. Replace a disconnected account to add another"
            }
            Self::Box => "Hosted account capacity is full. Please try again shortly",
            Self::Replacement => {
                "The retained account is unavailable for replacement. Check that it is disconnected"
            }
            Self::FlowstackBox => {
                "Flowstack's hosted account limit has been reached. Please try again shortly"
            }
            Self::FlowstackApp => {
                "This app's hosted account limit has been reached. Please try again shortly"
            }
            Self::FlowstackUser => {
                "Your hosted account limit for this app has been reached. Close an account to open another"
            }
        }
    }

    /// Capacity that frees up without a new choice by the user, so retrying later can succeed.
    pub(crate) fn transient(self) -> bool {
        matches!(self, Self::Box | Self::FlowstackBox | Self::FlowstackApp)
    }

    pub(crate) fn from_message(message: &str) -> Option<Self> {
        [
            Self::User,
            Self::Box,
            Self::Replacement,
            Self::FlowstackBox,
            Self::FlowstackApp,
            Self::FlowstackUser,
        ]
        .into_iter()
        .find(|reason| reason.message() == message)
    }
}

pub(crate) fn init_resident_refused(name: &str, reason: ResidentRefusal) -> String {
    envelope(
        "msg",
        json!({"op":"error", "accountName":name,
        "data":[reason.message(), {"forceToast":true, "initRefused":true, "kind":"admission",
        "reason":reason, "transient": reason.transient(), "outcome":"notSent", "attached":false}]}),
    )
}

pub fn init_unverified(
    account_name: &str,
    transient: bool,
    reason_class: InitRefusalReasonClass,
    metadata: InitRefusalMetadata,
) -> String {
    let mut options = json!({
        "forceToast": true, "initRefused": true,
        "kind": "unverified", "transient": transient, "reason_class": reason_class
    });
    if let Some(kind) = metadata.error_kind {
        options["error_kind"] = json!(kind);
    }
    if let Some(code) = metadata
        .venue_code
        .filter(|code| code.unsigned_abs() <= 9_007_199_254_740_991)
    {
        options["venue_code"] = json!(code);
    }
    if let Some(message) = metadata.venue_message {
        options["venue_message"] = json!(message);
    }
    if let Some(stage) = metadata.stage {
        options["stage"] = json!(stage);
    }
    envelope(
        "msg",
        json!({"op":"error", "accountName":account_name,
            "data":["Could not verify your key; account not attached", options]}),
    )
}

/// A supported venue without a possession proof never takes a legacy admission path.
pub fn init_proof_unavailable(account_name: &str) -> String {
    msg(
        account_name,
        "error",
        json!([
            "Key verification is not available for this venue; account not attached",
            {"forceToast": true, "initRefused": true, "kind": "proof-unavailable",
             "transient": false, "outcome": "notSent"}
        ]),
    )
}

/// Retired or unavailable venues refuse before routing, signing or engine work.
pub fn init_unsupported(account_name: &str, venue: &str) -> String {
    let error = safe_cex_venues::unsupported_venue(venue);
    msg(
        account_name,
        "error",
        json!([
            error.message,
            {
                "forceToast": true,
                "initRefused": true,
                "kind": error.kind,
                "outcome": error.outcome
            }
        ]),
    )
}

pub fn session(resume_id: &str, resumed: bool) -> String {
    envelope(
        "session",
        json!({"resumeId": resume_id, "resumed": resumed}),
    )
}

/// `resumeProof` travels only in-band and must accompany a later `resume` init;
/// `delegatedResume` names the labels this socket may claim with one. The latter
/// is omitted when empty, so clients only send that init to a box that offers it.
pub fn session_with_delegated(
    resume_id: &str,
    resumed: bool,
    proof: &str,
    delegated: &[String],
) -> String {
    let mut data = json!({"resumeId": resume_id, "resumed": resumed, "resumeProof": proof});
    if !delegated.is_empty() {
        data["delegatedResume"] = json!(delegated);
    }
    envelope("session", data)
}

/// A `{"t":"resume","d":{"resumeProof":..}}` frame: `Some` with its proof, if any.
pub fn resume_frame(text: &str) -> Option<Option<String>> {
    let frame = serde_json::from_str::<Value>(text).ok()?;
    (frame["t"] == "resume").then(|| frame["d"]["resumeProof"].as_str().map(str::to_owned))
}

/// The `resume` init found nothing to claim; the client falls back to a handover.
pub fn init_resume_unavailable(account_name: &str) -> String {
    msg(
        account_name,
        "error",
        json!([
            "Session resume is unavailable; a fresh key handover is required",
            {"initRefused": true, "kind": "admission", "reason": "resume_unavailable",
             "transient": true, "attached": false, "outcome": "notSent"}
        ]),
    )
}

pub fn pong(accounts: &[String]) -> String {
    envelope("pong", json!({"accounts": accounts}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TEAL-1248: a key that is no short token is dropped, never the report.
    #[test]
    fn a_risk_policy_names_the_accounts_key_only_as_a_short_token() {
        let lease = |key: serde_json::Value| {
            let policy = json!({
                "accountName": "a", "revision": 1, "mode": {"enabled": false},
                "plannedStops": {}, "frozen": {}, "excluded": {}, "owned": {}, "lease": key,
            });
            let policy: RiskPolicy = serde_json::from_value(policy).unwrap();
            let delivery = policy.delivery("a");
            assert!(!delivery.mode_only);
            delivery.lease
        };
        assert_eq!(lease(json!("asl:0123")).as_deref(), Some("asl:0123"));
        assert_eq!(lease(json!(null)), None);
        assert_eq!(lease(json!("has space")), None);
    }

    /// The dropped-frame warning names only a short, plain `t` (TEAL-1264).
    #[test]
    fn frame_kind_names_only_a_plain_short_type() {
        let long = format!(r#"{{"t":"{}"}}"#, "a".repeat(33));
        for (text, kind) in [
            (
                r#"{"t":"risk.policy","d":{"accountName":"secret-label"}}"#,
                "risk.policy",
            ),
            (r#"{"t":"sign-res","d":{}}"#, "sign-res"),
            (r#"{"t":"a b","d":{}}"#, "unnamed"),
            (r#"{"t":"x/\"secret\"","d":{}}"#, "unnamed"),
            (long.as_str(), "unnamed"),
            (r#"{"t":7}"#, "unnamed"),
            (r#"{"d":{}}"#, "untyped"),
            ("not json", "unparsable"),
        ] {
            assert_eq!(frame_kind(text), kind, "{text}");
        }
    }

    #[test]
    fn refusal_reason_class_is_a_closed_wire_enum() {
        for (class, name) in [
            (
                InitRefusalReasonClass::KeyRejectedIpOrPermissions,
                "key_rejected_ip_or_permissions",
            ),
            (InitRefusalReasonClass::KeyInvalid, "key_invalid"),
            (
                InitRefusalReasonClass::VenueUnavailable,
                "venue_unavailable",
            ),
            (InitRefusalReasonClass::Unknown, "unknown"),
        ] {
            let value = serde_json::to_value(class).unwrap();
            assert_eq!(value, name);
            assert_eq!(
                serde_json::from_value::<InitRefusalReasonClass>(value).unwrap(),
                class
            );
            let frame: Value = serde_json::from_str(&init_unverified(
                "acct",
                false,
                class,
                InitRefusalMetadata::default(),
            ))
            .unwrap();
            assert_eq!(frame["d"]["data"][1]["reason_class"], name);
        }
        assert!(
            serde_json::from_value::<InitRefusalReasonClass>(json!("raw venue detail")).is_err()
        );
    }

    #[test]
    fn refusal_reason_class_scopes_numeric_codes_to_the_venue_family() {
        use InitRefusalReasonClass::*;
        use safe_cex_engine::ErrorKind;
        for (venues, codes) in [
            (
                &[
                    "binance",
                    "binancepm",
                    "binanceinverse",
                    "binancespot",
                    "binanceoptions",
                ][..],
                &[-2015, -2014][..],
            ),
            (
                &["bybit", "bybitinverse", "bybitspot", "bybitdemo"][..],
                &[10003, 10010][..],
            ),
            (
                &[
                    "okx",
                    "okxeu",
                    "okxdemo",
                    "okxeudemo",
                    "okxspot",
                    "okxdemospot",
                ][..],
                &[50110, 50111][..],
            ),
        ] {
            for venue in venues {
                for code in codes {
                    assert_eq!(
                        InitRefusalReasonClass::from_error(
                            venue,
                            Some(ErrorKind::AuthInvalid),
                            Some(*code)
                        ),
                        KeyRejectedIpOrPermissions
                    );
                }
            }
        }
        for venue in [
            "bybit-compatible",
            "binance-other",
            "okx-other",
            "kucoin",
            "",
        ] {
            for code in [-2015, -2014, 10003, 10010, 50110, 50111] {
                assert_eq!(
                    InitRefusalReasonClass::from_error(
                        venue,
                        Some(ErrorKind::AuthInvalid),
                        Some(code)
                    ),
                    KeyInvalid
                );
            }
        }
        for (venue, code) in [("binance", 10003), ("bybit", 50111), ("okx", -2015)] {
            assert_eq!(
                InitRefusalReasonClass::from_error(venue, Some(ErrorKind::AuthInvalid), Some(code)),
                KeyInvalid
            );
        }
    }

    #[test]
    fn refusal_reason_class_reuses_other_venues_typed_permission_failures() {
        for (venue, code) in [
            ("bitget", 40018),
            ("blofin", 152406),
            ("kucoin", 400006),
            ("kucoinspot", 400006),
        ] {
            assert_eq!(
                InitRefusalReasonClass::from_error(
                    venue,
                    Some(safe_cex_engine::ErrorKind::AuthPermission),
                    Some(code)
                ),
                InitRefusalReasonClass::KeyRejectedIpOrPermissions,
            );
        }
    }

    #[test]
    fn refusal_reason_class_missing_or_unrelated_evidence_falls_back_safely() {
        use InitRefusalReasonClass::*;
        use safe_cex_engine::ErrorKind;
        for (kind, expected) in [
            (ErrorKind::AuthInvalid, KeyInvalid),
            (ErrorKind::AuthExpired, KeyInvalid),
            (ErrorKind::AuthPermission, KeyRejectedIpOrPermissions),
            (ErrorKind::Network, VenueUnavailable),
            (ErrorKind::Timeout, VenueUnavailable),
            (ErrorKind::RateLimited, VenueUnavailable),
            (ErrorKind::VenueUnavailable, VenueUnavailable),
            (ErrorKind::Rejected, Unknown),
            (ErrorKind::InvalidInput, Unknown),
            (ErrorKind::InsufficientBalance, Unknown),
            (ErrorKind::Unsupported, Unknown),
            (ErrorKind::Internal, Unknown),
        ] {
            assert_eq!(
                InitRefusalReasonClass::from_error("bybit", Some(kind), None),
                expected
            );
        }
        assert_eq!(
            InitRefusalReasonClass::from_error("bybit", None, Some(10003)),
            Unknown
        );
        assert_eq!(
            InitRefusalReasonClass::from_error("bybit", Some(ErrorKind::Internal), Some(10003)),
            Unknown
        );
        assert_eq!(
            InitRefusalReasonClass::from_error("bybit", Some(ErrorKind::Network), Some(10003)),
            VenueUnavailable
        );
    }

    #[test]
    fn refusal_reason_class_hyro_challenge_status_does_not_claim_an_invalid_key() {
        assert_eq!(
            InitRefusalReasonClass::from_error(
                "hyrotrader",
                Some(safe_cex_engine::ErrorKind::AuthPermission),
                Some(10010)
            ),
            InitRefusalReasonClass::KeyRejectedIpOrPermissions,
        );
        assert_eq!(
            InitRefusalReasonClass::from_error(
                "hyrotrader",
                Some(safe_cex_engine::ErrorKind::AuthInvalid),
                Some(10003)
            ),
            InitRefusalReasonClass::Unknown,
        );
        // Live Hyro's private-auth denial carries no code (TEALSTREET-NEXT-EC3).
        assert_eq!(
            InitRefusalReasonClass::from_error(
                "hyrotrader",
                Some(safe_cex_engine::ErrorKind::AuthInvalid),
                None
            ),
            InitRefusalReasonClass::Unknown,
        );
    }

    #[test]
    fn refusal_reason_class_unknown_is_additive_and_contains_no_private_details() {
        let frame: Value = serde_json::from_str(&init_unverified(
            "acct",
            false,
            InitRefusalReasonClass::Unknown,
            InitRefusalMetadata::default(),
        ))
        .unwrap();
        assert_eq!(
            frame,
            json!({"t":"msg", "d":{
                "op":"error", "accountName":"acct",
                "data":["Could not verify your key; account not attached", {
                    "forceToast":true, "initRefused":true, "kind":"unverified",
                    "transient":false, "reason_class":"unknown"
                }]
            }})
        );
    }

    #[test]
    fn init_unverified_preserves_classified_admission_metadata() {
        let text = with_instance_id(
            init_unverified(
                "account",
                false,
                InitRefusalReasonClass::KeyRejectedIpOrPermissions,
                InitRefusalMetadata {
                    error_kind: Some(safe_cex_engine::ErrorKind::AuthInvalid),
                    venue_code: Some(-2015),
                    venue_message: None,
                    stage: Some(InitRefusalStage::PrivateRead),
                },
            ),
            "instance",
        );
        let frame: Value = serde_json::from_str(&text).unwrap();
        assert!(text.starts_with(r#"{"t":"msg","d":"#));
        assert_eq!(frame["d"]["accountName"], "account");
        assert_eq!(frame["d"]["instanceId"], "instance");
        assert_eq!(frame["d"]["op"], "error");
        assert_eq!(
            frame["d"]["data"][0],
            "Could not verify your key; account not attached"
        );
        assert_eq!(
            frame["d"]["data"][1],
            json!({
                "forceToast": true, "initRefused": true, "kind": "unverified",
                "transient": false, "error_kind": "authInvalid", "venue_code": -2015,
                "stage": "private_read", "reason_class": "key_rejected_ip_or_permissions"
            })
        );
    }

    #[test]
    fn init_unverified_does_not_invent_unknown_metadata() {
        let frame: Value = serde_json::from_str(&init_unverified(
            "account",
            true,
            InitRefusalReasonClass::Unknown,
            InitRefusalMetadata::default(),
        ))
        .unwrap();
        assert_eq!(
            frame["d"]["data"][1],
            json!({
                "forceToast": true, "initRefused": true, "kind": "unverified", "transient": true, "reason_class": "unknown"
            })
        );
    }

    #[test]
    fn init_unverified_keeps_non_auth_classification_and_only_exact_js_codes() {
        for code in [
            i64::MIN,
            -9_007_199_254_740_992,
            9_007_199_254_740_992,
            i64::MAX,
        ] {
            let frame: Value = serde_json::from_str(&init_unverified(
                "account",
                true,
                InitRefusalReasonClass::VenueUnavailable,
                InitRefusalMetadata {
                    error_kind: Some(safe_cex_engine::ErrorKind::Network),
                    venue_code: Some(code),
                    venue_message: None,
                    stage: Some(InitRefusalStage::ProbeTimeout),
                },
            ))
            .unwrap();
            let options = &frame["d"]["data"][1];
            assert_eq!(options["error_kind"], "network");
            assert_eq!(options["stage"], "probe_timeout");
            assert!(options.get("venue_code").is_none());
        }
        for code in [-9_007_199_254_740_991, 0, 9_007_199_254_740_991] {
            let frame: Value = serde_json::from_str(&init_unverified(
                "account",
                false,
                InitRefusalReasonClass::Unknown,
                InitRefusalMetadata {
                    venue_code: Some(code),
                    ..Default::default()
                },
            ))
            .unwrap();
            assert_eq!(frame["d"]["data"][1]["venue_code"], code);
        }
    }
    #[test]
    fn every_envelope_leads_with_its_type() {
        let session = session("r-1", true);
        assert_eq!(
            session,
            r#"{"t":"session","d":{"resumeId":"r-1","resumed":true}}"#
        );
        assert_eq!(
            pong(&["a".into()]),
            r#"{"t":"pong","d":{"accounts":["a"]}}"#
        );
        assert!(msg("a", "x", json!(1)).starts_with(r#"{"t":"msg","d":"#));
        assert!(frame("a", 1, true, b"x").starts_with(r#"{"t":"msg","d":"#));
        assert!(error(None, "e").starts_with(r#"{"t":"msg","d":"#));
        let parsed: Value = serde_json::from_str(&session).unwrap();
        assert_eq!(parsed["d"]["resumeId"], "r-1");
    }

    #[test]
    fn init_text_fields_accept_js_numbers_and_null() {
        let init: InitPayload = serde_json::from_value(json!({
            "accountName": "a",
            "exchangeName": "lighter",
            "key": null,
            "apiKeyIndex": 3,
            "applicationId": 281474976710654_u64,
            "subaccount": null,
        }))
        .unwrap();
        assert_eq!(init.key, "");
        assert_eq!(init.api_key_index.as_deref(), Some("3"));
        assert_eq!(init.application_id.as_deref(), Some("281474976710654"));
        assert_eq!(init.subaccount, None);
        let refused = serde_json::from_value::<InitPayload>(json!({
            "accountName": "a",
            "exchangeName": "lighter",
            "apiKeyIndex": {"index": 3},
        }));
        assert!(refused.is_err());
    }
}

/// `KeyRefusedT0.reasonClass` restates this vocabulary for the events crate's
/// self-contained gateway copy. Both directions are exhaustive, so a variant
/// added on either side fails to compile, and a respelling fails here.
#[cfg(test)]
#[test]
fn key_reason_classes_are_the_events_crates() {
    use tealstreet_events::v1::KeyReasonClass as Theirs;
    let forward = |ours: InitRefusalReasonClass| match ours {
        InitRefusalReasonClass::KeyRejectedIpOrPermissions => Theirs::KeyRejectedIpOrPermissions,
        InitRefusalReasonClass::KeyInvalid => Theirs::KeyInvalid,
        InitRefusalReasonClass::VenueUnavailable => Theirs::VenueUnavailable,
        InitRefusalReasonClass::Unknown => Theirs::Unknown,
    };
    let backward = |theirs: Theirs| match theirs {
        Theirs::KeyRejectedIpOrPermissions => InitRefusalReasonClass::KeyRejectedIpOrPermissions,
        Theirs::KeyInvalid => InitRefusalReasonClass::KeyInvalid,
        Theirs::VenueUnavailable => InitRefusalReasonClass::VenueUnavailable,
        Theirs::Unknown => InitRefusalReasonClass::Unknown,
    };
    for ours in [
        InitRefusalReasonClass::KeyRejectedIpOrPermissions,
        InitRefusalReasonClass::KeyInvalid,
        InitRefusalReasonClass::VenueUnavailable,
        InitRefusalReasonClass::Unknown,
    ] {
        assert_eq!(
            serde_json::to_value(ours).unwrap(),
            serde_json::to_value(forward(ours)).unwrap()
        );
        assert_eq!(backward(forward(ours)), ours);
    }
}

#[cfg(test)]
mod mode_state_tests {
    use super::*;

    #[test]
    fn a_mode_confirmation_is_bound_to_the_attached_registration() {
        for requested in [AccountSigningMode::Cosigned, AccountSigningMode::Delegated] {
            let frame: Value = serde_json::from_str(&with_instance_id(
                account_signing_mode(
                    "alias",
                    "digest",
                    requested,
                    AccountSigningMode::Delegated,
                    false,
                ),
                "current-registration",
            ))
            .unwrap();
            assert_eq!(frame["t"], "msg");
            assert_eq!(frame["d"]["op"], "account-signing-mode");
            assert_eq!(frame["d"]["accountName"], "alias");
            assert_eq!(frame["d"]["instanceId"], "current-registration");
            assert_eq!(
                frame["d"]["data"],
                json!({"version":1,"requestedMode":requested,"actualMode":"delegated","attached":true,"reason":if requested == AccountSigningMode::Delegated {"requested"} else {"delegated-enabled-elsewhere"},"accountDigest":"digest","returnsInPlace":false})
            );
        }
    }

    #[test]
    fn handover_refusals_never_claim_an_actual_attached_mode() {
        for refusal in [
            ModeTransitionRefusal::Busy,
            ModeTransitionRefusal::Unavailable,
            ModeTransitionRefusal::Changed,
        ] {
            let frame: Value = serde_json::from_str(&init_mode_transition_refused(
                "candidate",
                refusal,
                AccountSigningMode::Delegated,
                AccountSigningMode::Cosigned,
            ))
            .unwrap();
            let fields = &frame["d"]["data"][1];
            assert_eq!(fields["kind"], "admission");
            assert_eq!(fields["reason"], refusal.reason());
            assert_eq!(
                fields["transient"],
                refusal != ModeTransitionRefusal::Unavailable
            );
            assert_eq!(fields["attached"], false);
            assert_eq!(fields["initRefused"], true);
            assert_eq!(fields["requestedMode"], "delegated");
            assert_eq!(fields["residentMode"], "cosigned");
            assert!(fields.get("actualMode").is_none());
        }
    }
}

#[cfg(test)]
mod resident_refusal_tests {
    use super::*;

    #[test]
    fn capacity_refusals_are_typed_calm_and_do_not_claim_bad_credentials() {
        for reason in [
            ResidentRefusal::User,
            ResidentRefusal::Box,
            ResidentRefusal::Replacement,
            ResidentRefusal::FlowstackBox,
            ResidentRefusal::FlowstackApp,
            ResidentRefusal::FlowstackUser,
        ] {
            let frame: Value =
                serde_json::from_str(&init_resident_refused("account", reason)).unwrap();
            let options = &frame["d"]["data"][1];
            assert_eq!(options["kind"], "admission");
            assert_eq!(options["reason"], serde_json::to_value(reason).unwrap());
            assert_eq!(options["outcome"], "notSent");
            assert_eq!(options["initRefused"], true);
            assert_eq!(options["attached"], false);
            assert!(options.get("actualMode").is_none());
            assert!(options.get("error_kind").is_none());
        }
    }

    #[test]
    fn retained_replacement_is_connection_local_and_not_an_identity_setting() {
        let init = InitPayload {
            account_name: "new".into(),
            exchange_name: "bybit".into(),
            key: "synthetic-key".into(),
            ..Default::default()
        };
        let mut replacement = init.clone();
        replacement.replace_retained_account = Some("old".into());
        assert_eq!(init.fingerprint(), replacement.fingerprint());
        assert!(
            serde_json::to_value(replacement)
                .unwrap()
                .get("replaceRetainedAccount")
                .is_none()
        );
    }
}
