//! Each command owns a Preflight then serial Plan; the journal owns outcomes.
//! Venue policy controls continuation and order locks. Calls sign Primary.
//! Native Unknowns emit passive accepted/current-request/withheld identity events.
use crate::account::{Axis, NativeOrder};
use crate::sign::Params;
use crate::wire::Str;
use crate::{BitunixFutures, Pending, codes, error};
use safe_cex_engine::classify::{
    self, BatchItem, Intent, Native, NativeCode, Released, SatisfiedIntent, Verdict, WriteFact,
};
use safe_cex_engine::credential_selection::CredentialRole;
use safe_cex_engine::model::*;
use safe_cex_engine::request_context::plan::{CallAuth, SerialCall, SerialPolicy, Slot};
use safe_cex_engine::request_context::{
    Context, Credential, HttpOwnerRetirement, Operation, PendingCancel, PendingPlacement, Plan,
    Policy, Preflight, PreflightPolicy, PreflightPurpose, ReconciliationData, RetryPolicy,
    WriteResult,
};
use safe_cex_engine::signing::Identity as SigningIdentity;
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::write_plan::{AppliedEffect, Element, ElementResult, WritePlan};
use safe_cex_engine::{Command, Cx, ErrorKind, Method, Outcome, Response, VenueError, num};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

mod cover;
const PLACE: &str = "/api/v1/futures/trade/place_order";
const BATCH: &str = "/api/v1/futures/trade/batch_order";
const TPSL: &str = "/api/v1/futures/tpsl/place_order";
const FULL_TPSL: &str = "/api/v1/futures/tpsl/position/place_order";
pub(crate) const ORDER_DETAIL: &str = "/api/v1/futures/trade/get_order_detail";
const CANCEL: &str = "/api/v1/futures/trade/cancel_orders";
const CANCEL_ALL: &str = "/api/v1/futures/trade/cancel_all_orders";
const CANCEL_TPSL: &str = "/api/v1/futures/tpsl/cancel_order";
pub(crate) const TPSL_HISTORY: &str = "/api/v1/futures/tpsl/get_history_orders";
const AMEND: &str = "/api/v1/futures/trade/modify_order";
const AMEND_TPSL: &str = "/api/v1/futures/tpsl/modify_order";
const AMEND_FULL: &str = "/api/v1/futures/tpsl/position/modify_order";

fn unknown_inventory_row(
    cx: &mut Cx<'_, Pending>,
    command: u32,
    scope: &'static str,
    path: Option<&str>,
    identity: Option<(&'static str, &str)>,
) {
    let mut fields = vec![("commandId", command.into()), ("scope", scope.into())];
    if let Some(path) = path {
        fields.push(("requestPath", path.into()));
    }
    if let Some((kind, id)) = identity {
        fields.push((kind, id.into()));
    }
    cx.event(
        safe_cex_engine::Level::Warn,
        "command.unknown_inventory",
        "We couldn’t confirm this change. Check your open orders before trying again.",
        fields,
    );
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Payload {
    #[serde(skip)]
    closing_side: Option<OrderSide>,
    /// Its other leg comes from an order not proven to be the position's own.
    #[serde(skip)]
    copies_unproven: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    qty: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    side: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trade_side: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    position_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effect: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reduce_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_stop_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_order_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_order_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_qty: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_stop_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_order_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_order_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_qty: Option<String>,
    /// An entry placed again: the stop loss and take profit it had before, at their old prices.
    #[serde(skip)]
    had: (Option<f64>, Option<f64>),
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Batch<'a> {
    symbol: &'a str,
    order_list: Vec<Payload>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Cancel<'a> {
    symbol: &'a str,
    order_list: Vec<Identity<'a>>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Identity<'a> {
    order_id: &'a str,
}

/// Each call's own bound; the streamed Plan has no whole-job deadline.
pub(crate) const CALL_MS: u32 = 20_000;
/// An edit waits for this read.
const LEGS_READ_MS: u32 = 2_000;

pub struct Request {
    pub command: u32,
    step: Step,
    slot: Slot,
    context: Context,
    resent: bool,
}
impl Request {
    /// Bounded correlation for a released write: its endpoint.
    pub(crate) fn reconciliation(
        &self,
    ) -> Result<ReconciliationData, safe_cex_engine::request_context::Error> {
        ReconciliationData::new(self.step.path.to_owned())
    }
}
enum Call {
    Place {
        clients: Vec<String>,
        batch: bool,
    },
    Cancel {
        protection_order_id: Option<String>,
        protection_position: Option<String>,
        ids: Vec<String>,
        /// Kept attached legs the native cancel of their entry also ends. They are never
        /// sent or counted as answer rows; they end, or stay, with the entry (AGT-71).
        covered: Vec<String>,
        require_ack: bool,
        /// The leg that stays when the write edits only `ids` out of a two-leg TP/SL.
        kept: Option<OrderType>,
    },
    /// Reaches orders the store has not seen; their rows follow from the stream.
    CancelSymbol {
        symbol: String,
    },
    ReconcilePositionProtection {
        receipt: Box<PendingPlacement>,
        target: Box<PositionProtection>,
    },
    ReconcileReplacement {
        parent: String,
        payload: Box<Payload>,
        /// The edit this replacement carries out: its order id and attached leg.
        amend: Option<(String, Option<&'static str>)>,
    },
    /// A TP/SL cancel's receipt, proven only by its exact row: CANCELED in history (TEAL-919),
    /// or still listed with the `kept` leg and without the other (TEAL-1104).
    ConfirmProtectionCancel {
        receipt: Box<PendingCancel>,
        symbol: String,
        order_id: String,
        ids: Vec<String>,
        kept: Option<OrderType>,
        /// Reads left after this one: Bitunix can list a change late.
        rereads: u8,
    },
    Amend {
        id: String,
        parent: String,
        leg: Option<&'static str>,
        fallback: Option<Box<Payload>>,
    },
    Leverage {
        symbol: String,
        value: f64,
    },
    Margin {
        symbol: String,
        isolated: bool,
    },
    Mode {
        hedged: bool,
    },
    /// The entry's own row, before a change that depends on legs not known yet (TEAL-1559).
    ReadLegs {
        entry: String,
        symbol: String,
        hints: crate::account::LegHints,
        /// When it goes out, and when the command stops waiting for a trustworthy answer.
        asked: f64,
        until: f64,
        change: Change,
    },
    /// A read for a filled part's separate stop (TEAL-1292).
    Keep {
        symbol: String,
        read: cover::KeepRead,
    },
}
#[derive(Clone)]
enum Change {
    Amend {
        id: String,
        price: Option<f64>,
        amount: Option<f64>,
    },
    Cancel(Vec<String>),
}
struct Step {
    protection: Option<Box<PositionProtection>>,
    path: &'static str,
    body: String,
    call: Call,
    delay: f64,
}
impl Step {
    fn read(&self) -> bool {
        matches!(
            self.call,
            Call::ReconcileReplacement { .. }
                | Call::ReconcilePositionProtection { .. }
                | Call::ConfirmProtectionCancel { .. }
                | Call::ReadLegs { .. }
                | Call::Keep { .. }
        )
    }
    /// What the trader is told when the read of a cancelled entry, or of its legs, fails.
    fn unread(&self) -> Option<VenueError> {
        if matches!(self.call, Call::ReadLegs { .. }) {
            return Some(legs_unread());
        }
        let Call::ReconcileReplacement { payload, amend, .. } = &self.call else {
            return None;
        };
        Some(Unplaced::Unread.error(payload, payload.removed_leg(amend.is_some())))
    }
    fn single_place(&self) -> bool {
        matches!(self.call, Call::Place { batch: false, .. })
    }
    fn batch_place(&self) -> bool {
        matches!(self.call, Call::Place { batch: true, .. })
    }
    fn cancels(&self) -> bool {
        matches!(self.call, Call::Cancel { .. })
    }
    fn report_unknown(&self, cx: &mut Cx<'_, Pending>, command: u32, scope: &'static str) {
        let mut report = |identity| {
            unknown_inventory_row(cx, command, scope, Some(self.path), identity);
        };
        match &self.call {
            Call::Place { clients, .. } if !clients.is_empty() => {
                for id in clients {
                    report(Some(("clientOrderId", id.as_str())));
                }
            }
            Call::Cancel { ids, covered, .. } if !ids.is_empty() => {
                for id in ids.iter().chain(covered) {
                    report(Some(("targetOrderId", id.as_str())));
                }
            }
            Call::Amend { id, .. } => report(Some(("targetOrderId", id.as_str()))),
            _ => report(None),
        }
    }
    fn setting(&self) -> bool {
        matches!(
            self.call,
            Call::Leverage { .. } | Call::Margin { .. } | Call::Mode { .. }
        )
    }
}
#[derive(Default)]
struct Job {
    steps: VecDeque<Step>,
    ids: Vec<String>,
    optimistic: Vec<String>,
    restore: Vec<OrderStatus>,
    recover: Option<Vec<PlaceOrderOpts>>,
    created: Vec<String>,
    cancel_report: Option<CancelReport>,
    /// The symbol of an unfilled entry being placed again without the stop loss it had.
    unstopped: Option<String>,
    /// Position identity and evidence of another in-flight write on that slot.
    active_position: Option<PositionWrite>,
    protection_cancel_positions: HashSet<String>,
}
struct CancelReport {
    targets: Vec<String>,
    journal: WritePlan,
    confirmed: HashSet<String>,
}
impl CancelReport {
    fn new(targets: &[String]) -> Self {
        Self {
            targets: targets.to_vec(),
            confirmed: HashSet::new(),
            journal: WritePlan::new(
                targets
                    .iter()
                    .enumerate()
                    .map(|(index, _)| Element {
                        index,
                        client_order_id: None,
                        role: None,
                    })
                    .collect(),
            ),
        }
    }
    fn record(&mut self, target: &str, result: ElementResult) {
        if matches!(result, ElementResult::Applied { .. }) {
            self.confirmed.insert(target.to_owned());
        } else if self.confirmed.contains(target) {
            return;
        }
        for (index, id) in self.targets.iter().enumerate() {
            if id == target {
                self.journal
                    .record(index, result.clone())
                    .expect("caller cancellation index");
            }
        }
    }
}
struct Prepare {
    orders: Vec<PlaceOrderOpts>,
    stage: u8,
    retried: bool,
}
/// One command's authority: its Preflight root, then its serial Plan.
struct Live {
    preflight: Preflight,
    plan: Option<Plan>,
    /// The delivered call the next one continues from.
    current: Option<(Slot, Context)>,
    telemetry_request: Option<safe_cex_engine::RequestId>,
    job: Job,
    prepare: Option<Prepare>,
    /// The settings scope this job holds (per symbol, or the account's mode).
    settings: Option<String>,
    /// A paced call waiting for the Plan timer.
    waiting: Option<Step>,
    /// A caught failure: permitted later writes still go out, then the job fails.
    failure: Option<VenueError>,
    /// Native text that follows the journal's selected error.
    note: Option<String>,
    /// The symbol of a cancelled entry whose replacement is being placed.
    replacing: Option<String>,
    /// A settings write is released without a definitive answer yet.
    settings_released: bool,
    /// An amend job: its fallback replacement is fenced as a placement.
    amend: bool,
    /// A resting entry's filled part is being given its stop.
    keep: Option<Box<cover::Keep>>,
}
#[derive(Default)]
pub struct TradingState {
    pub(crate) gone: crate::gone_order::GoneTargets,
    live: HashMap<u32, Live>,
    settings: HashSet<String>,
    /// Settings scopes whose change may still execute: held until a read
    /// issued at or after the serial lands (`None`: that read is not issued).
    held: HashMap<String, Option<u64>>,
    /// Jobs the engine sealed itself; their rows restore at the next callback.
    retired: Vec<Job>,
    separate: cover::Separate,
}
impl TradingState {
    pub(crate) fn plan(&self, command: u32) -> Option<&Plan> {
        self.live.get(&command)?.plan.as_ref()
    }
    pub(crate) fn preflight(&self, command: u32) -> Option<&Preflight> {
        self.live.get(&command).map(|live| &live.preflight)
    }
    /// Takes the continuation point for a prerequisite Read call.
    pub(crate) fn take_current(&mut self, command: u32) -> Option<(Slot, Context)> {
        self.live.get_mut(&command)?.current.take()
    }
    pub(crate) fn live(&self, command: u32) -> bool {
        self.live.contains_key(&command)
    }
    /// The hold's read failed: the next refused change issues another.
    pub(crate) fn settings_unread(&mut self, key: &str) {
        if let Some(issued) = self.held.get_mut(key) {
            *issued = None;
        }
    }
    /// A fresh settings read for `key` landed: release an uncertain hold.
    pub(crate) fn settings_observed(&mut self, key: &str, serial: u64) {
        if let Some(Some(threshold)) = self.held.get(key)
            && serial >= *threshold
        {
            self.held.remove(key);
        }
    }
}
fn text<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).expect("finite request fields")
}
/// Unproven until the engine settles it; stands only when the command fails on its own.
fn gone_element() -> ElementResult {
    ElementResult::Unknown {
        error: Box::new(safe_cex_engine::error::closed_unconfirmed(
            "",
            safe_cex_engine::error::GONE_ORDER_TEXT,
            false,
        )),
    }
}
fn empty_list() -> &'static serde_json::value::RawValue {
    serde_json::from_str("[]").expect("literal empty array")
}
/// A history page's `total` and rows, through the shared list and order-row decoders; one
/// unreadable row proves nothing.
pub(crate) fn history_rows(data: &str) -> Option<(f64, Vec<crate::wire::OrderRow<'_>>)> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct History<'a> {
        #[serde(default)]
        total: crate::wire::Num,
        #[serde(borrow, alias = "tradeList")]
        order_list: &'a serde_json::value::RawValue,
    }
    let history = serde_json::from_str::<History<'_>>(data).ok()?;
    let rows = ack_rows(history.order_list).ok()?;
    let rows: Option<Vec<_>> = rows
        .iter()
        .map(|raw| serde_json::from_str(raw.get()).ok())
        .collect();
    Some((history.total.0, rows?))
}
fn ack_rows(
    raw: &serde_json::value::RawValue,
) -> Result<Vec<&serde_json::value::RawValue>, String> {
    serde_json::from_str(raw.get()).map_err(|error| error.to_string())
}
fn empty_id() -> &'static serde_json::value::RawValue {
    serde_json::from_str(r#""""#).expect("literal empty string")
}
/// Extract fields independently: malformed ancillary metadata cannot erase a native ID.
fn ack_identity(raw: &str, allow_client: bool) -> Result<(Option<String>, bool), String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Identity<'a> {
        #[serde(borrow, default = "empty_id", alias = "id")]
        order_id: &'a serde_json::value::RawValue,
        #[serde(borrow, default = "empty_id")]
        client_id: &'a serde_json::value::RawValue,
    }
    // A partial TP/SL answers with a one-row array; every real row carries a null clientId.
    let first = if raw.trim_start().starts_with('[') {
        let rows: Vec<&serde_json::value::RawValue> =
            serde_json::from_str(raw).map_err(|e| e.to_string())?;
        rows.first().map_or("{}", |row| row.get())
    } else {
        raw
    };
    let row: Identity<'_> = serde_json::from_str(first).map_err(|e| e.to_string())?;
    let text = |raw: &'_ serde_json::value::RawValue| {
        serde_json::from_str::<Option<Str<'_>>>(raw.get())
            .map(|id| id.map_or_else(String::new, |id| id.into_owned()))
    };
    #[derive(Deserialize)]
    struct NativeId<'a>(#[serde(borrow, deserialize_with = "crate::wire::text")] Str<'a>);
    let order =
        serde_json::from_str::<NativeId<'_>>(row.order_id.get()).map(|id| id.0.into_owned());
    let client = text(row.client_id);
    let malformed = order.is_err()
        || client.is_err()
        || order
            .as_ref()
            .is_ok_and(|id| !id.is_empty() && id.trim().is_empty())
        || client
            .as_ref()
            .is_ok_and(|id| !id.is_empty() && id.trim().is_empty());
    let id = order.ok().filter(|id| !id.trim().is_empty()).or_else(|| {
        allow_client
            .then(|| client.ok().filter(|id| !id.trim().is_empty()))
            .flatten()
    });
    Ok((id, malformed))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AmendAck<'a> {
    #[serde(borrow, default, alias = "id", deserialize_with = "crate::wire::text")]
    order_id: Str<'a>,
}

/// The leg prices in an edit's own body.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SentLegs<'a> {
    #[serde(borrow)]
    tp_price: Option<&'a str>,
    #[serde(borrow)]
    sl_price: Option<&'a str>,
}

fn stop(t: Option<StopTriggerType>) -> &'static str {
    if t == Some(StopTriggerType::MarkPrice) {
        "MARK_PRICE"
    } else {
        "LAST_PRICE"
    }
}
fn effect(t: Option<TimeInForce>) -> &'static str {
    match t.unwrap_or(TimeInForce::GoodTillCancel) {
        TimeInForce::GoodTillCancel => "GTC",
        TimeInForce::ImmediateOrCancel => "IOC",
        TimeInForce::FillOrKill => "FOK",
        TimeInForce::PostOnly => "POST_ONLY",
    }
}
fn positive(v: f64, name: &str) -> Result<f64, String> {
    if v.is_finite() && v > 0.0 {
        Ok(v)
    } else {
        Err(format!("Bitunix {name} must be greater than zero"))
    }
}

fn split_quantities(
    amount: f64,
    step: f64,
    minimum: f64,
    maximum: f64,
) -> Result<Vec<f64>, String> {
    // Engine quantities are f64; native-unit counts must round-trip exactly.
    const MAX_TICKS: f64 = 9_007_199_254_740_991.0;
    let step = positive(step, "quantity step")?;
    let maximum = positive(maximum, "maximum quantity")?;
    let ticks = (amount / step).round();
    if !minimum.is_finite()
        || minimum < 0.0
        || !ticks.is_finite()
        || !(1.0..=MAX_TICKS).contains(&ticks)
    {
        return Err("Bitunix quantity cannot be represented in native units".into());
    }
    if maximum < step {
        return Err("Bitunix maximum quantity is smaller than one native unit".into());
    }
    let sizes = num::split_lots(amount, maximum, minimum, step, 10_000)
        .ok_or("Bitunix order exceeds split limit")?;
    if sizes
        .iter()
        .any(|value| !value.is_finite() || *value < minimum || *value <= 0.0)
    {
        return Err("Bitunix split quantity is outside native lot limits".into());
    }
    Ok(sizes)
}

fn unknown_failure_text(message: &str) -> String {
    if message.contains("Check your open orders") || message.contains("Check Open Orders") {
        return message.to_owned();
    }
    if message.is_empty() {
        "We couldn’t confirm this change. Check your open orders before trying again.".into()
    } else {
        format!(
            "{message}. We couldn’t confirm this change. Check your open orders before trying again."
        )
    }
}

impl BitunixFutures {
    /// The Primary credential and identity every trading call signs with.
    pub(crate) fn trade_identity(&self) -> Option<(Credential, SigningIdentity)> {
        let (selection, identity) = self.slots.select(CredentialRole::Mutation).ok()?;
        Some((
            selection.credential(identity.credential.clone()),
            identity.clone(),
        ))
    }
    /// A validation refusal before any write: the command's one NotSent.
    fn refuse(&mut self, cx: &mut Cx<'_, Pending>, command: u32, error: String) {
        self.end(cx, command, error::not_sent(error, ErrorKind::InvalidInput));
    }
    fn preflight(&self, cx: &Cx<'_, Pending>, orders: &[PlaceOrderOpts]) -> Result<(), String> {
        // AGT-115: a stop-type entry becomes a position TP/SL order that never carries
        // the attached legs; refuse the whole command rather than drop them.
        if orders
            .iter()
            .any(PlaceOrderOpts::stop_entry_with_attached_legs)
        {
            return Err(safe_cex_engine::model::stop_entry_legs_refusal("Bitunix"));
        }
        let mut ids = HashSet::new();
        for o in orders {
            if o.stp_mode.is_some() {
                return Err("Bitunix does not support self-trade prevention controls".into());
            }
            if o.bybit_bbo.is_some() || o.bybit_slippage_tolerance_ticks.is_some() {
                return Err("Bybit BBO and TickSize controls are not supported by Bitunix".into());
            }
            let m = cx
                .store
                .market(&o.symbol)
                .ok_or_else(|| format!("Market {} not found", o.symbol))?;
            if let Some(id) = &o.client_order_id {
                if id.is_empty() || id.chars().any(char::is_whitespace) || !ids.insert(id) {
                    return Err(
                        "Bitunix clientOrderId must be nonempty, unique and contain no whitespace"
                            .into(),
                    );
                }
                if !matches!(o.kind, OrderType::Limit | OrderType::Market)
                    || o.trigger_price.is_some()
                    || o.stop_loss.is_some()
                    || o.take_profit.is_some()
                    || o.amount > m.limits.amount.max
                {
                    return Err(
                        "Bitunix clientOrderId requires exactly one plain native order".into(),
                    );
                }
            }
            // The app sends SL/TP with triggerPrice equal to price; TS places them from price.
            if matches!(o.kind, OrderType::TrailingStopLoss | OrderType::Conditional)
                || (o.trigger_price.is_some() && !o.redundant_protective_trigger())
            {
                return Err("Bitunix conditional and trailing orders are not supported".into());
            }
            if o.amount < 0.0 || !o.amount.is_finite() {
                return Err("Bitunix order amount is invalid".into());
            }
            if matches!(o.kind, OrderType::Limit | OrderType::Market) {
                positive(o.amount, "quantity")?;
            }
            if o.kind != OrderType::Market {
                positive(o.price.unwrap_or(0.0), "price")?;
            }
            for v in [o.take_profit, o.stop_loss].into_iter().flatten() {
                positive(v, "protection trigger")?;
            }
        }
        Ok(())
    }
    /// Root first: each command opens its Preflight before validation, so
    /// every refusal is that root's NotSent. Jobs stay concurrent (no FIFO);
    /// the engine's order lock holds each order for its whole job.
    pub(crate) fn trading_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        let settings = match &command {
            Command::PlaceOrders { .. }
            | Command::CancelOrders { .. }
            | Command::CancelSymbolOrders { .. }
            | Command::CoverFilledPart { .. }
            | Command::AmendOrder { .. } => None,
            Command::SetLeverage { symbol, .. } | Command::SetMarginType { symbol, .. } => {
                Some(format!("symbol:{symbol}"))
            }
            Command::SetPositionMode { .. } => Some("mode".to_owned()),
            _ => return,
        };
        // Keyless: no write root exists, so the local refusal authority answers.
        let Some((credential, _)) = self.trade_identity() else {
            let Ok(context) = cx.admit_http_command(local_mutation_policy()) else {
                return;
            };
            let _ = cx.fail_context(
                &context,
                error::not_sent("Bitunix credentials required", ErrorKind::AuthInvalid),
            );
            return;
        };
        let policy = PreflightPolicy {
            purpose: PreflightPurpose::WriteAfterReads,
            read_credential: Some(credential.clone()),
            write_credential: Some(credential),
        };
        let Ok(preflight) = cx.begin_preflight(policy) else {
            return;
        };
        let id = match &command {
            Command::PlaceOrders { command, .. }
            | Command::CancelOrders { command, .. }
            | Command::CancelSymbolOrders { command, .. }
            | Command::CoverFilledPart { command, .. }
            | Command::AmendOrder { command, .. }
            | Command::SetLeverage { command, .. }
            | Command::SetMarginType { command, .. }
            | Command::SetPositionMode { command, .. } => *command,
            _ => return,
        };
        self.trading.live.insert(
            id,
            Live {
                preflight,
                plan: None,
                current: None,
                telemetry_request: None,
                job: Job::default(),
                prepare: None,
                settings: None,
                waiting: None,
                failure: None,
                note: None,
                replacing: None,
                settings_released: false,
                amend: matches!(command, Command::AmendOrder { .. }),
                keep: None,
            },
        );
        self.restore_retired(cx);
        // (b): one settings change per scope; a second is refused, not queued.
        if let Some(key) = settings {
            if self.trading.settings.contains(&key) {
                return self.end(
                    cx,
                    id,
                    error::not_sent(
                        "Bitunix setting change is already in flight",
                        ErrorKind::InvalidInput,
                    ),
                );
            }
            // An uncertain change may still execute: wait for a fresh read
            // (issued once; a failed one is issued again here).
            if self.trading.held.contains_key(&key) {
                self.reread_held(cx);
                return self.end(
                    cx,
                    id,
                    error::not_sent(
                        "Bitunix setting change outcome is unresolved; a fresh settings read is pending",
                        ErrorKind::InvalidInput,
                    ),
                );
            }
            self.trading.settings.insert(key.clone());
            self.trading.live.get_mut(&id).expect("live job").settings = Some(key);
        }
        let result = match command {
            Command::PlaceOrders { command, orders } => {
                if let Err(e) = self.preflight(cx, &orders) {
                    return self.refuse(cx, command, e);
                }
                return self.start_place(cx, command, orders, false);
            }
            Command::CoverFilledPart { command, id } => return self.start_keep(cx, command, &id),
            Command::CancelOrders { ids, .. } => self.plan_change(cx, &Change::Cancel(ids), None),
            Command::CancelSymbolOrders { symbol, .. } => {
                let ids: Vec<_> = cx
                    .store
                    .orders()
                    .iter()
                    .filter(|o| o.symbol == symbol && o.status == OrderStatus::Open)
                    .map(|o| o.id.clone())
                    .collect();
                self.plan_cancel(cx, &ids).map(|mut job| {
                    if !symbol.is_empty() {
                        let payload = Payload {
                            symbol: Some(symbol.clone()),
                            ..Default::default()
                        };
                        job.steps.push_back(Step {
                            protection: None,
                            path: CANCEL_ALL,
                            body: text(&payload),
                            call: Call::CancelSymbol {
                                symbol: symbol.clone(),
                            },
                            delay: 0.0,
                        });
                    }
                    job
                })
            }
            Command::AmendOrder {
                id, price, amount, ..
            } => self.plan_change(cx, &Change::Amend { id, price, amount }, None),
            Command::SetLeverage {
                symbol, leverage, ..
            } => (|| {
                let m = cx
                    .store
                    .market(&symbol)
                    .ok_or_else(|| format!("Market {symbol} not found"))?;
                positive(leverage, "leverage")?;
                let value = leverage.clamp(m.limits.leverage.min, m.limits.leverage.max);
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct Body<'a> {
                    margin_coin: &'static str,
                    symbol: &'a str,
                    leverage: f64,
                }
                Ok(Job {
                    steps: VecDeque::from([Step {
                        protection: None,
                        path: "/api/v1/futures/account/change_leverage",
                        body: text(&Body {
                            margin_coin: "USDT",
                            symbol: &symbol,
                            leverage: value,
                        }),
                        call: Call::Leverage { symbol, value },
                        delay: 0.0,
                    }]),
                    ..Job::default()
                })
            })(),
            Command::SetMarginType {
                symbol, isolated, ..
            } => {
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct Body<'a> {
                    symbol: &'a str,
                    margin_mode: &'static str,
                    margin_coin: &'static str,
                }
                if cx.store.market(&symbol).is_none() {
                    Err(format!("Market {symbol} not found"))
                } else {
                    Ok(Job {
                        steps: VecDeque::from([Step {
                            protection: None,
                            path: "/api/v1/futures/account/change_margin_mode",
                            body: text(&Body {
                                symbol: &symbol,
                                margin_mode: if isolated { "ISOLATION" } else { "CROSS" },
                                margin_coin: "USDT",
                            }),
                            call: Call::Margin { symbol, isolated },
                            delay: 0.0,
                        }]),
                        ..Job::default()
                    })
                }
            }
            Command::SetPositionMode { hedged, .. } => {
                if !cx.store.positions().is_empty() {
                    Err("Please close all positions before switching position mode".into())
                } else {
                    Ok(Job {
                        steps: VecDeque::from([Step {
                            protection: None,
                            path: "/api/v1/futures/account/change_position_mode",
                            body: format!(
                                r#"{{"positionMode":"{}"}}"#,
                                if hedged { "HEDGE" } else { "ONE_WAY" }
                            ),
                            call: Call::Mode { hedged },
                            delay: 0.0,
                        }]),
                        ..Job::default()
                    })
                }
            }
            _ => return,
        };
        match result {
            Ok(job) => {
                self.trading.live.get_mut(&id).expect("live job").job = job;
                self.advance(cx, id);
            }
            Err(e) => self.refuse(cx, id, e),
        }
    }
    fn start_place(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: u32,
        orders: Vec<PlaceOrderOpts>,
        retried: bool,
    ) {
        let needs_read = orders.iter().any(|o| {
            let tpsl = matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit);
            (tpsl && o.amount == 0.0)
                || ((tpsl || o.reduce_only == Some(true))
                    && self.resolve_position(cx, o, tpsl).is_err())
        });
        if needs_read {
            let Some(live) = self.trading.live.get_mut(&command) else {
                return;
            };
            live.prepare = Some(Prepare {
                orders,
                stage: 0,
                retried,
            });
            self.read_axis_for(cx, Axis::Positions, Some(command));
            return;
        }
        self.place_prepared(cx, command, orders, retried);
    }
    /// A prerequisite read answered (positions, then orders, then TP/SL). Its
    /// delivery is the continuation point for the next read or the first write.
    pub(crate) fn prepared(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: u32,
        success: bool,
        custody: Option<crate::account::ReadCustody>,
    ) {
        let Some(live) = self.trading.live.get_mut(&command) else {
            return;
        };
        // The delivery hands off to the next read or the first write.
        let retired = match custody {
            Some(crate::account::ReadCustody::Plan(_, slot, context)) => {
                live.current = Some((slot, context));
                true
            }
            Some(crate::account::ReadCustody::Preflight(preflight, context)) => {
                cx.finish_preflight_call(&preflight, &context).is_ok()
            }
            _ => true,
        };
        if !success || !retired {
            live.prepare = None;
            return self.end(
                cx,
                command,
                error::not_sent(
                    "Bitunix preflight reconciliation failed",
                    ErrorKind::InvalidInput,
                ),
            );
        }
        if live.keep.is_some() {
            return self.keep_listed(cx, command);
        }
        let Some(p) = live.prepare.as_mut() else {
            return;
        };
        if p.stage < 2 {
            p.stage += 1;
            let axis = if p.stage == 1 {
                Axis::Orders
            } else {
                Axis::Tpsl
            };
            self.read_axis_for(cx, axis, Some(command));
        } else {
            let p = live.prepare.take().expect("prepared stage");
            self.place_prepared(cx, command, p.orders, p.retried);
        }
    }
    fn resolve_position(
        &self,
        cx: &Cx<'_, Pending>,
        o: &PlaceOrderOpts,
        tpsl: bool,
    ) -> Result<String, String> {
        let side = if o.side == OrderSide::Buy {
            PositionSide::Short
        } else {
            PositionSide::Long
        };
        let side_text = if side == PositionSide::Long {
            "long"
        } else {
            "short"
        };
        if !cx
            .store
            .positions()
            .iter()
            .any(|p| p.symbol == o.symbol && p.side == side && p.contracts > 0.0)
        {
            return Err(format!(
                "No {side_text} position open for {} - nothing to reduce",
                o.symbol
            ));
        }
        let key = format!("{}:{side_text}", o.symbol);
        let rest = self.account.position_ids.get(&key);
        let ws = self.account.ws_position_ids.get(&key);
        if tpsl { ws.or(rest) } else { rest.or(ws) }
            .cloned()
            .ok_or_else(|| format!("Missing positionId for {}", o.symbol))
    }
    fn payloads(
        &self,
        cx: &Cx<'_, Pending>,
        o: &PlaceOrderOpts,
    ) -> Result<Vec<(&'static str, Payload)>, String> {
        let m = cx
            .store
            .market(&o.symbol)
            .ok_or_else(|| format!("Market {} not found", o.symbol))?;
        let tpsl = matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit);
        let mut p = Payload {
            symbol: Some(o.symbol.clone()),
            ..Payload::default()
        };
        if tpsl {
            let position_id = self.resolve_position(cx, o, true)?;
            let full = o.amount == 0.0;
            p.position_id = Some(position_id.clone());
            p.closing_side = Some(o.side);
            let price = num::format(positive(
                num::adjust(o.price.unwrap_or(0.0), m.precision.price),
                "TP/SL price",
            )?);
            let qty = num::format(
                positive(num::adjust(o.amount, m.precision.amount), "TP/SL quantity")
                    .or_else(|e| if full { Ok(0.0) } else { Err(e) })?,
            );
            if o.kind == OrderType::TakeProfit {
                p.tp_price = Some(price);
                p.tp_stop_type = Some(stop(o.tp_trigger_type));
                if !full {
                    p.tp_qty = Some(qty);
                    p.tp_order_type = Some("MARKET".into());
                }
            } else {
                p.sl_price = Some(price);
                p.sl_stop_type = Some(stop(o.sl_trigger_type));
                if !full {
                    p.sl_qty = Some(qty);
                    p.sl_order_type = Some("MARKET".into());
                }
            }
            if full {
                let proven = self.account.native.values().any(|n| {
                    n.full_position && n.untyped_size.is_none() && n.position_id == position_id
                });
                for row in cx.store.orders().iter().filter(|r| {
                    r.symbol == o.symbol && r.status == OrderStatus::Open && r.kind != o.kind
                }) {
                    // Only the position's own full leg pairs; a partial stop keeps its size.
                    if let Some(n) = self.account.native.get(&row.id).filter(|n| {
                        !n.attached
                            && n.full_position
                            && n.position_id == position_id
                            && (n.untyped_size.is_none() || !proven)
                    }) {
                        p.copies_unproven |= n.untyped_size.is_some();
                        if row.kind == OrderType::StopLoss {
                            p.sl_price = Some(num::format(row.price));
                            p.sl_stop_type = Some(stop(row.trigger_type));
                        } else if row.kind == OrderType::TakeProfit {
                            p.tp_price = Some(num::format(row.price));
                            p.tp_stop_type = Some(stop(row.trigger_type));
                        }
                    }
                }
            }
            return Ok(vec![(if full { FULL_TPSL } else { TPSL }, p)]);
        }
        let amount = positive(num::adjust(o.amount, m.precision.amount), "quantity")?;
        let reduce = o.reduce_only.unwrap_or(false);
        p.reduce_only = Some(reduce);
        p.side = Some(if o.side == OrderSide::Buy {
            "BUY"
        } else {
            "SELL"
        });
        p.trade_side = Some(if reduce { "CLOSE" } else { "OPEN" });
        if reduce {
            p.position_id = Some(self.resolve_position(cx, o, false)?);
        }
        p.order_type = Some(if o.kind == OrderType::Market {
            "MARKET"
        } else {
            "LIMIT"
        });
        p.effect = Some(effect(o.time_in_force));
        if o.kind != OrderType::Market {
            p.price = Some(num::format(positive(
                num::adjust(o.price.unwrap_or(0.0), m.precision.price),
                "price",
            )?));
        }
        if let Some(v) = o.take_profit {
            p.tp_price = Some(num::format(v));
            p.tp_stop_type = Some(stop(o.tp_trigger_type));
            p.tp_order_type = Some("MARKET".into());
        }
        if let Some(v) = o.stop_loss {
            p.sl_price = Some(num::format(v));
            p.sl_stop_type = Some(stop(o.sl_trigger_type));
            p.sl_order_type = Some("MARKET".into());
        }
        // A MARKET order (a Nuke close included) answers to maxMarketOrderVolume.
        let maximum = self
            .market_maxima
            .get(&o.symbol)
            .filter(|_| o.kind == OrderType::Market)
            .map_or(m.limits.amount.max, |max| *max);
        let sizes = split_quantities(amount, m.precision.amount, m.limits.amount.min, maximum)?;
        if o.client_order_id.is_some() && sizes.len() != 1 {
            return Err("Bitunix clientOrderId cannot be split".into());
        }
        sizes
            .into_iter()
            .map(|qty| {
                positive(qty, "split quantity")?;
                let mut payload = p.clone();
                payload.qty = Some(num::format(qty));
                payload.client_id = Some(if let Some(id) = &o.client_order_id {
                    id.clone()
                } else {
                    format!(
                        "ts_{}",
                        safe_cex_crypto::uuid::uuid_with_entropy(|bytes| cx.fill_entropy(bytes))?
                    )
                });
                Ok((PLACE, payload))
            })
            .collect()
    }
    /// The private channel leaves out a new order's stop loss price: its own message finds it here.
    fn remember_legs(&mut self, p: &Payload) {
        let Some(id) = &p.client_id else {
            return;
        };
        let price = |text: &Option<String>| text.as_deref().map(num::parse);
        let stop = |text: Option<&str>| text.map(crate::account::trigger);
        let legs = crate::account::PlacedLegs {
            tp: price(&p.tp_price),
            sl: price(&p.sl_price),
            tp_stop: stop(p.tp_stop_type),
            sl_stop: stop(p.sl_stop_type),
        };
        self.account.legs.insert(id.clone(), legs);
    }
    fn place_prepared(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: u32,
        orders: Vec<PlaceOrderOpts>,
        retried: bool,
    ) {
        let result = (|| {
            let mut plan: Vec<(&'static str, Payload)> = vec![];
            for o in &orders {
                for (path, p) in self.payloads(cx, o)? {
                    if path == FULL_TPSL
                        && let Some((_, existing)) = plan.iter_mut().find(|(kind, row)| {
                            *kind == FULL_TPSL
                                && row.symbol == p.symbol
                                && row.position_id == p.position_id
                        })
                    {
                        // Each payload carries an old sibling; merge only the requested leg.
                        if o.kind == OrderType::TakeProfit {
                            existing.tp_price = p.tp_price;
                            existing.tp_stop_type = p.tp_stop_type;
                        } else {
                            existing.sl_price = p.sl_price;
                            existing.sl_stop_type = p.sl_stop_type;
                        }
                    } else {
                        plan.push((path, p));
                    }
                }
            }
            // A sized order's leg must not become whole; with both legs requested, none is copied.
            for (_, p) in plan.iter().filter(|(_, p)| p.copies_unproven) {
                let asked = |kind| {
                    orders.iter().any(|o| {
                        o.kind == kind
                            && o.amount == 0.0
                            && Some(o.side) == p.closing_side
                            && Some(&o.symbol) == p.symbol.as_ref()
                    })
                };
                if !asked(OrderType::StopLoss) || !asked(OrderType::TakeProfit) {
                    return Err(unproven_whole(p.symbol.as_deref().unwrap_or_default()));
                }
            }
            let mut job = Job::default();
            if orders.len() == 1 && !retried {
                job.recover = Some(orders.clone());
            }
            for path in [FULL_TPSL, TPSL] {
                for (_, p) in plan.iter().filter(|(kind, _)| *kind == path) {
                    job.steps.push_back(Step {
                        protection: if path == FULL_TPSL {
                            PositionProtection::from_payload(p, None)
                        } else {
                            None
                        },
                        path,
                        body: text(p),
                        call: Call::Place {
                            clients: vec![],
                            batch: false,
                        },
                        delay: 0.0,
                    });
                }
            }
            let mut grouped: Vec<(String, Vec<Payload>)> = vec![];
            for (_, p) in plan.into_iter().filter(|(path, _)| *path == PLACE) {
                let symbol = p.symbol.clone().unwrap();
                if let Some((_, rows)) = grouped.iter_mut().find(|(s, _)| *s == symbol) {
                    rows.push(p);
                } else {
                    grouped.push((symbol, vec![p]));
                }
            }
            for (symbol, payloads) in grouped {
                for (index, chunk) in payloads.chunks(5).enumerate() {
                    let clients: Vec<_> =
                        chunk.iter().filter_map(|p| p.client_id.clone()).collect();
                    for p in chunk {
                        self.remember_legs(p);
                        if let Some(id) = &p.client_id {
                            self.account
                                .tifs
                                .insert(id.clone(), crate::account::tif(p.effect.unwrap_or("GTC")));
                            self.account
                                .reduces
                                .insert(id.clone(), p.reduce_only.unwrap_or(false));
                        }
                    }
                    let batch = chunk.len() > 1;
                    let body = if batch {
                        text(&Batch {
                            symbol: &symbol,
                            order_list: chunk
                                .iter()
                                .map(|p| {
                                    let mut p = p.clone();
                                    p.symbol = None;
                                    p
                                })
                                .collect(),
                        })
                    } else {
                        text(&chunk[0])
                    };
                    job.steps.push_back(Step {
                        protection: None,
                        path: if batch { BATCH } else { PLACE },
                        body,
                        call: Call::Place { clients, batch },
                        delay: if index > 0 { 1000.0 } else { 0.0 },
                    });
                }
            }
            if job.steps.len() != 1
                || !matches!(
                    job.steps.front().map(|s| &s.call),
                    Some(Call::Place { batch: false, .. })
                )
            {
                job.recover = None;
            }
            Ok::<_, String>(job)
        })();
        match result {
            Ok(mut job) => {
                for (index, order) in orders
                    .iter()
                    .enumerate()
                    .filter(|(_, o)| matches!(o.kind, OrderType::Market | OrderType::Limit))
                {
                    let id = format!("creating:{command}:{index}");
                    cx.store.upsert_order(Order {
                        id: id.clone(),
                        parent_id: None,
                        status: OrderStatus::Creating,
                        symbol: order.symbol.clone(),
                        kind: order.kind,
                        side: order.side,
                        price: order.price.unwrap_or(0.0),
                        amount: order.amount,
                        filled: 0.0,
                        remaining: order.amount,
                        reduce_only: order.reduce_only.unwrap_or(false),
                        close: None,
                        client_order_id: order.client_order_id.clone(),
                        time_in_force: order.time_in_force,
                        last_update: cx.now,
                        trigger_type: None,
                        take_profit: order.take_profit,
                        stop_loss: order.stop_loss,
                        extra: None,
                    });
                    job.created.push(id);
                }
                self.account.generations[2] += 1;
                cx.store.invalidate_order_snapshots();
                let Some(live) = self.trading.live.get_mut(&command) else {
                    return Self::cleanup(cx, &job);
                };
                live.job = job;
                self.advance(cx, command);
            }
            Err(e) => self.refuse(cx, command, e),
        }
    }
    /// The change itself, or first the read of an entry whose legs it would otherwise lose.
    /// `again`: a first read came too early, and the command waits no longer than that.
    fn plan_change(
        &self,
        cx: &Cx<'_, Pending>,
        change: &Change,
        again: Option<f64>,
    ) -> Result<Job, String> {
        let native = |id: &String| self.account.native.get(id);
        let unread = match change {
            Change::Amend { id, .. } => native(id).filter(|n| n.legs_unread.is_some()),
            // A cancel of the entry itself takes its legs along.
            Change::Cancel(ids) => (ids.iter().filter_map(native))
                .find(|n| n.attached && n.legs_unread.is_some() && !ids.contains(&n.raw_id)),
        };
        let Some((n, hints)) = unread.and_then(|n| Some((n, n.legs_unread?))) else {
            return match change {
                Change::Amend { id, price, amount } => self.plan_amend(cx, id, *price, *amount),
                Change::Cancel(ids) => self.plan_cancel(cx, ids),
            };
        };
        let entry = (cx.store.order(&n.raw_id)).ok_or("Bitunix entry is not listed")?;
        // Only a command under way can wait, so the first read goes out at once.
        let changed = self.account.legs_changed.get(&n.raw_id);
        let delay = (again.and(changed)).map_or(0.0, |at| {
            (at + crate::account::LEGS_SETTLE_MS - cx.now).max(0.0)
        });
        Ok(Job {
            steps: VecDeque::from([Step {
                protection: None,
                path: crate::account::ORDERS,
                body: String::new(),
                call: Call::ReadLegs {
                    entry: n.raw_id.clone(),
                    symbol: entry.symbol.clone(),
                    hints,
                    asked: cx.now + delay,
                    until: again.unwrap_or(cx.now + f64::from(LEGS_READ_MS)),
                    change: change.clone(),
                },
                delay,
            }]),
            ..Job::default()
        })
    }
    fn legs_answer(&mut self, cx: &mut Cx<'_, Pending>, request: Request, response: Response<'_>) {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Listed<'a> {
            #[serde(borrow)]
            order_list: Vec<crate::wire::OrderRow<'a>>,
        }
        let command = request.command;
        let Call::ReadLegs {
            entry,
            hints,
            asked,
            until,
            change,
            ..
        } = request.step.call
        else {
            return;
        };
        let Some(live) = self.trading.live.get_mut(&command) else {
            return;
        };
        live.current = Some((request.slot, request.context));
        // Changed since, or just before: the answer may still show the old legs.
        if !self.account.legs_settled(&entry, asked) {
            let at = self.account.legs_changed[&entry] + crate::account::LEGS_SETTLE_MS;
            return if at < until {
                self.go_on_with_change(cx, command, &change, Some(until))
            } else {
                self.end(cx, command, legs_unread())
            };
        }
        let listed = error::response_data(&response, false)
            .ok()
            .and_then(|data| serde_json::from_str::<Listed<'_>>(data).ok());
        let row = (listed.iter().flat_map(|listed| &listed.order_list)).find(|row| {
            row.order_id == entry.as_str()
                && (!hints.tp || row.tp_price.is_some())
                && (!hints.sl || row.sl_price.is_some())
                && (!hints.either || row.tp_price.is_some() || row.sl_price.is_some())
        });
        let Some(row) = row else {
            return self.end(cx, command, legs_unread());
        };
        let (rows, native) = self.map_orders(cx, row, false, false);
        self.account.legs.remove(row.client_id.as_ref());
        for row in rows.into_iter().filter(|row| row.id != entry) {
            if !cx
                .store
                .update_order(&row.id, |known| known.price = row.price)
            {
                cx.store.upsert_order(row);
            }
        }
        // A leg the answer does not have is gone.
        let gone: Vec<_> = (self.account.native.iter())
            .filter(|(id, n)| n.raw_id == entry && !native.iter().any(|(listed, _)| listed == *id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &gone {
            self.account.native.remove(id);
        }
        cx.store
            .remove_orders(&gone.iter().map(String::as_str).collect::<Vec<_>>());
        self.account.native.extend(native);
        self.go_on_with_change(cx, command, &change, Some(until));
    }
    fn go_on_with_change(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: u32,
        change: &Change,
        again: Option<f64>,
    ) {
        match self.plan_change(cx, change, again) {
            Ok(job) => {
                self.trading.live.get_mut(&command).expect("live job").job = job;
                self.advance(cx, command);
            }
            Err(error) => {
                let error = error::not_sent(error, ErrorKind::InvalidInput);
                self.end(cx, command, error);
            }
        }
    }
    fn plan_cancel(&self, cx: &Cx<'_, Pending>, ids: &[String]) -> Result<Job, String> {
        let mut job = Job {
            cancel_report: Some(CancelReport::new(ids)),
            ..Default::default()
        };
        let mut regular: Vec<(String, Vec<String>)> = vec![];
        let mut seen = HashSet::new();
        let selected: HashSet<_> = ids.iter().map(String::as_str).collect();
        let mut replacements = vec![];
        for id in ids {
            let Some(o) = cx.store.order(id) else {
                let Some(copy) = routable_lost_order(cx.store, id) else {
                    // A kept attached leg rides its entry's one cancel when the entry is asked too.
                    if kept_leg_entry(cx.store, id).is_some_and(|entry| {
                        selected.contains(entry) && self.regular_entry(cx.store, entry)
                    }) {
                        continue;
                    }
                    return Err(unreconciled_cancel(cx.store, id));
                };
                if seen.insert(copy.id.clone()) {
                    if let Some((_, rows)) = regular.iter_mut().find(|(s, _)| s == &copy.symbol) {
                        rows.push(copy.id.clone());
                    } else {
                        regular.push((copy.symbol.clone(), vec![copy.id.clone()]));
                    }
                }
                continue;
            };
            let n = self
                .account
                .native
                .get(id)
                .ok_or_else(|| format!("Bitunix order {id} is not reconciled"))?;
            // A listed leg of a kept entry asked too rides that entry's cancel.
            if n.attached
                && cx.store.order(&n.raw_id).is_none()
                && selected.contains(n.raw_id.as_str())
                && routable_lost_order(cx.store, &n.raw_id).is_some()
            {
                continue;
            }
            if !seen.insert(n.raw_id.clone()) {
                continue;
            }
            let mut replaced = false;
            if n.attached {
                let parent = cx
                    .store
                    .order(&n.raw_id)
                    .ok_or("Bitunix attached parent missing")?;
                if parent.filled > 0.0 && !selected.contains(parent.id.as_str()) {
                    return Err(part_filled_leg(parent, o.kind));
                }
                let keep_tp =
                    n.tp.is_some() && !selected.contains(format!("{}__tp", parent.id).as_str());
                let keep_sl =
                    n.sl.is_some() && !selected.contains(format!("{}__sl", parent.id).as_str());
                // Only a cancel of the entry itself ends it: without its legs it is placed again.
                if !selected.contains(parent.id.as_str()) {
                    let mut metadata = n.clone();
                    if !keep_tp {
                        metadata.tp = None;
                        metadata.tp_execution.clear();
                    }
                    if !keep_sl {
                        metadata.sl = None;
                        metadata.sl_execution.clear();
                    }
                    let mut p = (self.replacement(cx, parent, &metadata)?)
                        .ok_or("Bitunix entry cannot be placed again")?;
                    p.had = (n.sl, n.tp);
                    replacements.push((parent.id.clone(), p));
                    replaced = true;
                }
            }
            let standalone =
                matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit) && !n.attached;
            let mut affected: Vec<_> = cx
                .store
                .orders()
                .iter()
                .filter(|row| self.account.native_order_id(&row.id, standalone) == n.raw_id)
                .map(|r| r.id.clone())
                .collect();
            if standalone {
                // One order holds both legs: a leg the caller keeps never leaves the venue, the
                // other is edited out (TEAL-1104).
                let kept = cx.store.orders().iter().find(|r| {
                    affected.contains(&r.id)
                        && !selected.contains(r.id.as_str())
                        && r.status == OrderStatus::Open
                        && matches!(r.kind, OrderType::StopLoss | OrderType::TakeProfit)
                });
                let (path, p) = if let Some(kept) = kept {
                    affected.retain(|id| *id != kept.id);
                    self.without_other_leg(kept)?
                } else {
                    let p = Payload {
                        symbol: Some(o.symbol.clone()),
                        order_id: Some(n.raw_id.clone()),
                        ..Default::default()
                    };
                    (CANCEL_TPSL, p)
                };
                job.steps.push_back(Step {
                    protection: None,
                    path,
                    body: text(&p),
                    call: Call::Cancel {
                        protection_order_id: Some(n.raw_id.clone()),
                        protection_position: (n.full_position && !n.position_id.is_empty())
                            .then(|| n.position_id.clone()),
                        ids: affected.clone(),
                        covered: Vec::new(),
                        require_ack: false,
                        kept: kept.map(|r| r.kind),
                    },
                    delay: 0.0,
                });
            } else if !replaced {
                if let Some((_, rows)) = regular.iter_mut().find(|(s, _)| s == &o.symbol) {
                    rows.push(n.raw_id.clone());
                } else {
                    regular.push((o.symbol.clone(), vec![n.raw_id.clone()]));
                }
            }
            for id in affected {
                if let Some(row) = cx.store.order(&id) {
                    job.optimistic.push(id);
                    job.restore.push(row.status);
                }
            }
        }
        for (symbol, ids) in regular {
            job.steps.push_back(self.cancel_entries(cx, &symbol, &ids));
        }
        // One entry at a time: if one is not placed again, the next is still untouched.
        for (parent, p) in replacements {
            let symbol = p.symbol.as_deref().unwrap_or_default();
            job.steps
                .push_back(self.cancel_entries(cx, symbol, std::slice::from_ref(&parent)));
            job.steps.push_back(Step {
                protection: None,
                path: ORDER_DETAIL,
                body: String::new(),
                call: Call::ReconcileReplacement {
                    parent,
                    payload: Box::new(p),
                    amend: None,
                },
                delay: 0.0,
            });
        }
        Ok(job)
    }
    /// One native cancel of entries on `symbol`, with every row that ends with them.
    fn cancel_entries(&self, cx: &Cx<'_, Pending>, symbol: &str, ids: &[String]) -> Step {
        let mut affected: Vec<_> = ids
            .iter()
            .flat_map(|id| {
                cx.store
                    .orders()
                    .iter()
                    .filter(|o| {
                        o.id == *id
                            || self
                                .account
                                .native
                                .get(&o.id)
                                .is_some_and(|n| n.raw_id == *id)
                    })
                    .map(|o| o.id.clone())
            })
            .collect();
        affected.extend(
            ids.iter()
                .filter_map(|id| routable_lost_order(cx.store, id))
                .map(|o| o.id.clone()),
        );
        let covered = ids.iter().flat_map(|id| kept_legs(cx.store, id)).collect();
        Step {
            protection: None,
            path: CANCEL,
            body: text(&Cancel {
                symbol,
                order_list: ids.iter().map(|id| Identity { order_id: id }).collect(),
            }),
            call: Call::Cancel {
                protection_order_id: None,
                protection_position: None,
                ids: affected,
                covered,
                require_ack: true,
                kept: None,
            },
            delay: 0.0,
        }
    }
    /// The edit that leaves a two-leg TP/SL with only its `kept` leg, unchanged.
    fn without_other_leg(&self, kept: &Order) -> Result<(&'static str, Payload), String> {
        let n = self
            .account
            .native
            .get(&kept.id)
            .ok_or("Bitunix order identity not reconciled")?;
        // The edit restates the kept price, so it would undo a whole placement still in flight.
        // The engine's order lock already holds back a second change to this order.
        if self.trading.live.values().any(|live| {
            live.job
                .active_position
                .as_ref()
                .is_some_and(|active| active.position_id == n.position_id)
        }) {
            return Err(format!(
                "Your {} TP/SL is still being changed, so nothing was cancelled. Try again in a moment.",
                kept.symbol
            ));
        }
        let mut p = Payload::default();
        // Two unproven orders could each be the position's own: name this one by its ID.
        let full = (n.full_position || kept.amount == 0.0) && !self.rivals_unproven(n);
        if full {
            if n.position_id.is_empty() {
                return Err("Missing positionId for Bitunix full-position TP/SL".into());
            }
            p.symbol = Some(kept.symbol.clone());
            p.position_id = Some(n.position_id.clone());
        } else {
            p.order_id = Some(n.raw_id.clone());
        }
        let tp = kept.kind == OrderType::TakeProfit;
        append_protection(
            &mut p,
            tp,
            positive(kept.price, "TP/SL price")?,
            kept.trigger_type,
            if tp {
                (&n.tp_execution, n.tp_limit)
            } else {
                (&n.sl_execution, n.sl_limit)
            },
            (!full).then_some(n.untyped_size.unwrap_or(kept.amount)),
            !full,
        )?;
        Ok((if full { AMEND_FULL } else { AMEND_TPSL }, p))
    }
    /// Whether `entry` is cancelled by `/trade/cancel_orders`: a placed plain row or its
    /// routable kept copy.
    fn regular_entry(&self, store: &safe_cex_engine::Store, entry: &str) -> bool {
        routable_lost_order(store, entry).is_some()
            || store.order(entry).is_some_and(|o| {
                matches!(o.kind, OrderType::Limit | OrderType::Market)
                    && self.account.native.get(entry).is_some_and(|n| !n.attached)
            })
    }
    fn replacement(
        &self,
        cx: &Cx<'_, Pending>,
        parent: &Order,
        n: &NativeOrder,
    ) -> Result<Option<Payload>, String> {
        if n.tp_execution == "LIMIT" || n.sl_execution == "LIMIT" {
            return Err("Bitunix cannot recreate attached LIMIT-execution protection".into());
        }
        let o = PlaceOrderOpts {
            symbol: parent.symbol.clone(),
            kind: parent.kind,
            side: parent.side,
            amount: parent.remaining,
            price: Some(parent.price),
            trigger_price: None,
            max_slippage_pct: None,
            stp_mode: None,
            bybit_bbo: None,
            bybit_slippage_tolerance_ticks: None,
            implied_volatility: None,
            stop_loss: n.sl,
            take_profit: n.tp,
            reduce_only: Some(parent.reduce_only),
            time_in_force: parent.time_in_force,
            trigger_type: None,
            tp_trigger_type: n.tp_stop,
            sl_trigger_type: n.sl_stop,
            client_order_id: None,
            close: None,
            attached_stop_scope: None,
            replaces_order_id: None,
        };
        Ok(self.payloads(cx, &o)?.into_iter().next().map(|(_, p)| p))
    }
    fn plan_amend(
        &self,
        cx: &Cx<'_, Pending>,
        id: &str,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<Job, String> {
        let o = cx
            .store
            .order(id)
            .ok_or_else(|| format!("Bitunix order {id} not found"))?;
        if o.status != OrderStatus::Open {
            return Err("Bitunix only pending orders can be amended".into());
        }
        let n = self
            .account
            .native
            .get(id)
            .ok_or("Bitunix order identity not reconciled")?;
        let m = cx.store.market(&o.symbol).ok_or("Bitunix market missing")?;
        let attached = n.attached;
        let leg = if matches!(o.kind, OrderType::TakeProfit | OrderType::StopLoss) {
            Some(if o.kind == OrderType::TakeProfit {
                "tp"
            } else {
                "sl"
            })
        } else {
            None
        };
        // The position endpoint names no order, so an unproven one is edited by its own ID and
        // size: exact for both kinds, and a whole one stays whole (live 2026-12-23).
        let full = n.untyped_size.is_none() && (n.full_position || o.amount == 0.0);
        // A LIMIT-executed TP/SL rests its limit at the old trigger: moving the trigger alone
        // would leave a stop that fires and then rests unfilled.
        if let Some(leg) = leg
            && price.is_some_and(|price| price != o.price)
            && (if leg == "tp" {
                &n.tp_execution
            } else {
                &n.sl_execution
            })
            .eq_ignore_ascii_case("LIMIT")
        {
            return Err(format!(
                "Your {} {} was not changed: its LIMIT execution would keep the old limit price; cancel it and place a new one",
                o.symbol,
                if leg == "tp" { "take profit" } else { "stop" }
            ));
        }
        if (attached || full || n.untyped_size.is_some()) && amount.is_some() {
            return Err(
                "Bitunix full-position or attached TP/SL quantity cannot be amended".into(),
            );
        }
        let mut p = Payload::default();
        let mut fallback = None;
        let path = if !attached && leg.is_some() {
            if full {
                if n.position_id.is_empty() {
                    return Err("Missing positionId for Bitunix full-position amend".into());
                }
                p.symbol = Some(o.symbol.clone());
                p.position_id = Some(n.position_id.clone());
            } else {
                p.order_id = Some(n.raw_id.clone());
            }
            for kind in [OrderType::TakeProfit, OrderType::StopLoss] {
                let row = if kind == o.kind {
                    Some(o)
                } else {
                    cx.store
                        .orders()
                        .iter()
                        .filter(|r| {
                            r.symbol == o.symbol && r.kind == kind && r.status == OrderStatus::Open
                        })
                        .find(|r| {
                            self.account
                                .native
                                .get(&r.id)
                                .is_some_and(|meta| !meta.attached && meta.raw_id == n.raw_id)
                        })
                        .or_else(|| {
                            cx.store
                                .orders()
                                .iter()
                                .filter(|r| {
                                    r.symbol == o.symbol
                                        && r.kind == kind
                                        && r.status == OrderStatus::Open
                                })
                                .find(|r| {
                                    // Only a full-position pair shares one modify; a separate
                                    // order on the position would be copied onto this one.
                                    self.account.native.get(&r.id).is_some_and(|meta| {
                                        full && meta.full_position
                                            && !meta.attached
                                            && !n.position_id.is_empty()
                                            && meta.position_id == n.position_id
                                    })
                                })
                        })
                };
                if let Some(row) = row {
                    let meta = self.account.native.get(&row.id).unwrap();
                    let tp = kind == OrderType::TakeProfit;
                    let v = positive(
                        num::adjust(
                            if row.id == id {
                                price.unwrap_or(row.price)
                            } else {
                                row.price
                            },
                            m.precision.price,
                        ),
                        "TP/SL price",
                    )?;
                    let qty = positive(
                        num::adjust(
                            if row.id == id {
                                amount.unwrap_or(row.amount)
                            } else {
                                row.amount
                            }
                            .max(meta.untyped_size.unwrap_or(0.0)),
                            m.precision.amount,
                        ),
                        "TP/SL quantity",
                    );
                    append_protection(
                        &mut p,
                        tp,
                        v,
                        row.trigger_type,
                        (
                            if tp {
                                &meta.tp_execution
                            } else {
                                &meta.sl_execution
                            },
                            if tp { meta.tp_limit } else { meta.sl_limit },
                        ),
                        if full { None } else { Some(qty?) },
                        !full,
                    )?;
                }
            }
            if full { AMEND_FULL } else { AMEND_TPSL }
        } else {
            let parent = if attached {
                cx.store
                    .order(&n.raw_id)
                    .ok_or("Bitunix attached parent not found")?
            } else {
                o
            };
            if parent.kind != OrderType::Limit {
                return Err("Bitunix native amend requires a pending LIMIT order".into());
            }
            p.symbol = Some(parent.symbol.clone());
            p.order_id = Some(parent.id.clone());
            p.qty = Some(num::format(positive(
                num::adjust(amount.unwrap_or(parent.amount), m.precision.amount),
                "quantity",
            )?));
            if num::parse(p.qty.as_deref().unwrap()) <= parent.filled {
                return Err("Bitunix amended quantity must exceed filled quantity".into());
            }
            p.price = Some(num::format(positive(
                num::adjust(
                    if attached {
                        parent.price
                    } else {
                        price.unwrap_or(parent.price)
                    },
                    m.precision.price,
                ),
                "price",
            )?));
            for (tp, trigger, stop_type, execution, limit) in [
                (true, n.tp, n.tp_stop, &n.tp_execution, n.tp_limit),
                (false, n.sl, n.sl_stop, &n.sl_execution, n.sl_limit),
            ] {
                let value = if attached && leg == Some(if tp { "tp" } else { "sl" }) {
                    price
                } else {
                    trigger
                };
                if let Some(value) = value {
                    append_protection(
                        &mut p,
                        tp,
                        positive(num::adjust(value, m.precision.price), "protection trigger")?,
                        stop_type,
                        (execution, limit),
                        None,
                        true,
                    )?;
                }
            }
            if attached {
                if price.is_none() {
                    return Err("Bitunix attached amend requires trigger price".into());
                }
                if let Ok(Some(mut replace)) = self.replacement(cx, parent, n) {
                    replace.tp_price = p.tp_price.clone();
                    replace.sl_price = p.sl_price.clone();
                    replace.had = (n.sl, n.tp);
                    fallback = Some(Box::new(replace));
                }
            }
            AMEND
        };
        Ok(Job {
            steps: VecDeque::from([Step {
                protection: if path == AMEND_FULL && n.full_position {
                    p.closing_side = Some(o.side);
                    PositionProtection::from_payload(&p, Some((&n.raw_id, id)))
                } else {
                    None
                },
                path,
                body: text(&p),
                call: Call::Amend {
                    id: id.into(),
                    parent: n.raw_id.clone(),
                    leg: if attached { leg } else { None },
                    fallback,
                },
                delay: 0.0,
            }]),
            ..Job::default()
        })
    }
    /// The serial Plan's next call: admitted at the first call, else continued
    /// from the delivery that decided it.
    fn next_slot(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: u32,
        next: SerialCall,
    ) -> Result<Slot, VenueError> {
        let Some((credential, _)) = self.trade_identity() else {
            return Err(error::not_sent(
                "Bitunix credentials required",
                ErrorKind::AuthInvalid,
            ));
        };
        let live = self.trading.live.get_mut(&command).expect("live job");
        match live.plan.clone() {
            None => {
                let policy = SerialPolicy {
                    credential: Some(credential),
                    pacing: None,
                    // A symbol sweep may skip a definitively absent protection.
                    refusals_complete: live
                        .job
                        .steps
                        .iter()
                        .any(|step| matches!(step.call, Call::CancelSymbol { .. })),
                };
                let (plan, slot) = cx
                    .admit_serial_plan(&live.preflight, next, policy)
                    .map_err(|reason| {
                        error::not_sent(reason.venue_error().message, ErrorKind::Internal)
                    })?;
                live.plan = Some(plan);
                Ok(slot)
            }
            Some(plan) => {
                let Some((slot, current)) = live.current.take() else {
                    return Err(VenueError::new("Bitunix job lost its continuation"));
                };
                cx.continue_serial_plan(&plan, &slot, &current, next)
                    .map_err(|reason| VenueError::new(reason.venue_error().message))
            }
        }
    }
    fn advance(&mut self, cx: &mut Cx<'_, Pending>, command: u32) {
        if (self.trading.live.get(&command)).is_some_and(|live| live.job.steps.is_empty())
            && let Err(error) = self.keep_next(cx, command)
        {
            return self.end(cx, command, error);
        }
        let Some(live) = self.trading.live.get_mut(&command) else {
            return;
        };
        let Some(mut step) = live.job.steps.pop_front() else {
            return self.finish(cx, command);
        };
        if let Some(plan) = &live.plan {
            // The engine ends an unproven reply itself, with these words.
            if step.path != PLACE && live.replacing.take().is_some() {
                let _ = cx.present_plan_failure(plan, safe_cex_engine::UNKNOWN_OUTCOME_TEXT);
            } else if let Some(symbol) = &live.replacing {
                let gone = safe_cex_engine::error::order_gone_text(symbol, true);
                let _ = cx.present_plan_failure(plan, gone);
            }
        }
        // Native's gap between batch chunks: the Plan timer issues the call.
        if step.delay > 0.0
            && let Some(plan) = live.plan.clone()
            && let Some((slot, current)) = live.current.take()
        {
            let delay = step.delay as u32;
            step.delay = 0.0;
            let next = serial(&step);
            live.waiting = Some(step);
            if let Err(reason) = cx.continue_serial_plan_after(&plan, &slot, &current, delay, next)
            {
                let error = VenueError::new(reason.venue_error().message);
                return self.end(cx, command, error);
            }
            return;
        }
        let slot = match self.next_slot(cx, command, serial(&step)) {
            Ok(slot) => slot,
            Err(error) => return self.end(cx, command, error),
        };
        self.issue(cx, command, slot, step, false);
    }
    /// A paced continuation's Plan timer fired: issue its waiting call.
    pub(crate) fn trading_plan_ready(&mut self, cx: &mut Cx<'_, Pending>, plan: &Plan) {
        let Some(command) = self.trading.live.iter().find_map(|(command, live)| {
            live.plan
                .as_ref()
                .filter(|own| own.owner() == plan.owner() && live.waiting.is_some())
                .map(|_| *command)
        }) else {
            return;
        };
        let slot = cx
            .plan_slots(plan)
            .ok()
            .and_then(|slots| slots.into_iter().next());
        let step = self
            .trading
            .live
            .get_mut(&command)
            .and_then(|live| live.waiting.take());
        match (slot, step) {
            (Some(slot), Some(step)) => self.issue(cx, command, slot, step, false),
            _ => self.end(
                cx,
                command,
                VenueError::new("Bitunix job lost its schedule"),
            ),
        }
    }
    /// Queues one Plan call; every call signs Primary.
    fn issue(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: u32,
        slot: Slot,
        mut step: Step,
        resent: bool,
    ) {
        let Some(live) = self.trading.live.get(&command) else {
            return;
        };
        let Some(plan) = live.plan.clone() else {
            return;
        };
        // An amend fallback's replacement may leave a live order on a lost
        // ACK: fence it as a placement, not as the amended order.
        let context = if live.amend && step.path == PLACE {
            cx.plan_leg_context_with_intent(&plan, &slot, Intent::Place)
        } else {
            cx.plan_leg_context(&plan, &slot)
        };
        let context = match context {
            Ok(context) => context,
            Err(reason) => {
                let error = VenueError::new(reason.venue_error().message);
                return self.end(cx, command, error);
            }
        };
        let Some((_, identity)) = self.trade_identity() else {
            let error = error::not_sent("Bitunix credentials required", ErrorKind::AuthInvalid);
            return self.end(cx, command, error);
        };
        if let Call::Cancel { ids, .. } = &step.call
            && !resent
        {
            self.account.generations[2] += 1;
            let live = self.trading.live.get_mut(&command).expect("live job");
            for id in ids {
                let Some(row) = cx.store.order(id) else {
                    continue;
                };
                if matches!(row.status, OrderStatus::Closed | OrderStatus::Canceled) {
                    continue;
                }
                if !live.job.optimistic.contains(id) {
                    live.job.optimistic.push(id.clone());
                    live.job.restore.push(row.status);
                }
                cx.store.set_order_status(id, OrderStatus::Canceling);
            }
        }
        let (method, params, body) = match &step.call {
            Call::ReconcilePositionProtection { target, .. } => (
                Method::Get,
                Params::default()
                    .str("symbol", &target.symbol)
                    .str("positionId", &target.position_id)
                    .str("limit", "100"),
                None,
            ),
            Call::ReconcileReplacement { parent, .. } => {
                (Method::Get, Params::default().str("orderId", parent), None)
            }
            // The order detail answers without the legs, even for an order that has them.
            Call::ReadLegs { entry, symbol, .. } => (
                Method::Get,
                Params::default()
                    .str("orderId", entry)
                    .str("symbol", symbol),
                None,
            ),
            Call::Keep {
                symbol,
                read: cover::KeepRead::Price { .. },
            } => (Method::Get, Params::default().str("symbols", symbol), None),
            // Both the history and the pending list are read by symbol.
            Call::ConfirmProtectionCancel { symbol, .. } | Call::Keep { symbol, .. } => (
                Method::Get,
                Params::default().str("symbol", symbol).str("limit", "100"),
                None,
            ),
            _ => (Method::Post, Params::default(), Some(step.body.clone())),
        };
        if !step.read() {
            cx.store.invalidate_order_snapshots();
        }
        let query = params.query();
        let url = format!(
            "{}{}{}{}",
            crate::REST,
            step.path,
            if query.is_empty() { "" } else { "?" },
            query
        );
        let recipe = crate::sign::dispatch::Http::new(
            identity,
            method,
            url.clone(),
            params.signing(),
            body.clone(),
            self.options.testnet,
        );
        if step.setting()
            && let Some(live) = self.trading.live.get_mut(&command)
        {
            live.settings_released = true;
        }
        if let Some(target) = &mut step.protection {
            self.capture_protection_baseline(cx, target);
        }
        let cancel_position = match &step.call {
            Call::Cancel {
                protection_position,
                ..
            } => protection_position.as_deref(),
            _ => None,
        };
        if !resent
            && let Some(position) = cancel_position.or_else(|| {
                step.protection
                    .as_ref()
                    .map(|target| target.position_id.as_str())
            })
        {
            let mut overlapping = false;
            for (other, live) in &mut self.trading.live {
                if *other == command {
                    continue;
                }
                overlapping |= live.job.protection_cancel_positions.contains(position);
                if let Some(active) = &mut live.job.active_position
                    && active.position_id == position
                {
                    active.overlap = true;
                    overlapping = true;
                }
            }
            let job = &mut self.trading.live.get_mut(&command).expect("live job").job;
            if let Some(target) = &step.protection {
                job.active_position = Some(PositionWrite {
                    position_id: target.position_id.clone(),
                    symbol: target.symbol.clone(),
                    sparse_updates: HashSet::new(),
                    expected_id: target.expected_id().map(str::to_owned),
                    previous_expected_id: None,
                    overlap: overlapping,
                    private_conflict: false,
                    awaiting_readback: false,
                    witness: None,
                });
            } else {
                job.protection_cancel_positions.insert(position.to_owned());
            }
        }
        let pending = Pending::Trade(Request {
            command,
            step,
            slot,
            context: context.clone(),
            resent,
        });
        match cx.request_signed_managed(context, None, method, url, body, Box::new(recipe), pending)
        {
            Ok(id) => {
                if let Some(live) = self.trading.live.get_mut(&command) {
                    live.telemetry_request = Some(id);
                }
            }
            Err((pending, reason)) => {
                if let Pending::Trade(request) = pending {
                    self.trade_error(cx, request, reason.venue_error());
                }
            }
        }
    }
    /// Restores the job's optimistic rows: Creating removed, Canceling reopened.
    fn cleanup(cx: &mut Cx<'_, Pending>, job: &Job) {
        cx.store.invalidate_order_snapshots();
        cx.store
            .remove_orders(&job.created.iter().map(String::as_str).collect::<Vec<_>>());
        for (id, status) in job.optimistic.iter().zip(&job.restore) {
            if cx
                .store
                .order(id)
                .is_some_and(|o| o.status == OrderStatus::Canceling)
            {
                cx.store.set_order_status(id, *status);
            }
        }
    }
    /// Ends a job's authority. A settings scope whose write may still execute
    /// stays held until a fresh read; any other ends with the job.
    fn take_live(&mut self, command: u32) -> Option<Live> {
        let live = self.trading.live.remove(&command)?;
        if let Some(key) = &live.settings {
            self.trading.settings.remove(key);
            if live.settings_released {
                self.trading.held.entry(key.clone()).or_insert(None);
            }
        }
        Some(live)
    }
    /// Issues the read that can release each hold not yet waiting on one.
    fn reread_held(&mut self, cx: &mut Cx<'_, Pending>) {
        let keys: Vec<_> = self
            .trading
            .held
            .iter()
            .filter(|(_, issued)| issued.is_none())
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            self.reread_settings(cx, &key);
        }
    }
    /// The symbol's settings read, or the account read for position mode.
    fn reread_settings(&mut self, cx: &mut Cx<'_, Pending>, key: &str) {
        let threshold = if let Some(symbol) = key.strip_prefix("symbol:") {
            let threshold = self.account.recovery.settings_sequence() + 1;
            self.account.symbol_settings.remove(symbol);
            self.read_symbol_settings(cx, symbol);
            threshold
        } else {
            let threshold = self.account.serials[0] + 1;
            self.read_axis(cx, Axis::Balance);
            threshold
        };
        self.trading.held.insert(key.to_owned(), Some(threshold));
    }
    /// Restores rows of jobs the engine sealed, at the first callback after.
    pub(crate) fn restore_retired(&mut self, cx: &mut Cx<'_, Pending>) {
        for job in std::mem::take(&mut self.trading.retired) {
            Self::cleanup(cx, &job);
        }
        self.reread_held(cx);
    }
    // This observes existing identities only; the engine journal owns outcomes.
    fn report_unknown(&self, cx: &mut Cx<'_, Pending>, request: &Request) {
        let Some(live) = self.trading.live.get(&request.command) else {
            return;
        };
        for id in &live.job.ids {
            unknown_inventory_row(cx, request.command, "accepted", None, Some(("orderId", id)));
        }
        request
            .step
            .report_unknown(cx, request.command, "currentRequest");
        for step in &live.job.steps {
            step.report_unknown(cx, request.command, "withheld");
        }
    }
    /// Fails the job under its owner; the journal projects the outcome.
    fn end(&mut self, cx: &mut Cx<'_, Pending>, command: u32, mut error: VenueError) {
        let unknown = error.outcome == Some(Outcome::Unknown);
        let replacing = (self.trading.live.get_mut(&command))
            .and_then(|live| live.replacing.take())
            .map(|symbol| safe_cex_engine::error::order_gone_text(&symbol, unknown));
        // The entry is gone, so these words describe it better than the first leg's refusal.
        if let Some(gone) = &replacing {
            error.message = safe_cex_engine::error::with_detail(gone, &error.message);
            error.presents = true;
        } else if unknown {
            error.message = unknown_failure_text(&error.message);
            error.presents = true;
        }
        let Some(mut live) = self.take_live(command) else {
            return;
        };
        if let Some(keep) = &mut live.keep {
            error = keep.failed(error, cx.store, &mut self.trading.separate);
            cover::tell(cx, &mut keep.plan);
        }
        Self::cleanup(cx, &live.job);
        self.reread_held(cx);
        if let Some(report) = &live.job.cancel_report {
            error = report.journal.attach(error);
        }
        match &live.plan {
            None => {
                let failed = cx.fail_preflight(&live.preflight, error);
                debug_assert!(failed.is_ok(), "Preflight terminal stranded");
            }
            Some(plan) => {
                if let Some((slot, context)) = &live.current {
                    let _ = cx.finish_plan_call(plan, slot, context);
                }
                let failed = match &live.note {
                    Some(note) => cx.fail_plan_noted(plan, error, note),
                    None => cx.fail_plan(plan, error),
                };
                debug_assert!(failed.is_ok(), "Plan terminal stranded");
            }
        }
        self.debounce(cx, Axis::Orders);
    }
    fn finish(&mut self, cx: &mut Cx<'_, Pending>, command: u32) {
        if let Some(error) = self
            .trading
            .live
            .get_mut(&command)
            .and_then(|live| live.failure.take())
        {
            return self.end(cx, command, error);
        }
        let Some(live) = self.take_live(command) else {
            return;
        };
        Self::cleanup(cx, &live.job);
        let result = text(&live.job.ids);
        match &live.plan {
            // Every cancel target was already closed: nothing was sent.
            None => {
                let _ = cx.done_empty_plan(&live.preflight, result);
            }
            Some(plan) => {
                if let Some((slot, context)) = &live.current {
                    let _ = cx.finish_plan_call(plan, slot, context);
                }
                let done = match live.keep {
                    // Its reads may find nothing to place.
                    Some(_) => cx.done_unwritten_plan(plan, result),
                    None => cx.done_plan(plan, result),
                };
                if done.is_err() {
                    let error = VenueError::new("Bitunix job ended without its call");
                    let failed = cx.fail_plan(plan, error);
                    debug_assert!(failed.is_ok(), "Plan terminal stranded");
                }
            }
        }
    }
    /// The engine retired a trading owner itself (no Cx here); its rows and
    /// any settings read follow at the next callback.
    pub(crate) fn trading_retired(&mut self, owner: &HttpOwnerRetirement) {
        let commands: Vec<u32> = self
            .trading
            .live
            .iter()
            .filter(|(_, live)| owner.matches_preflight(&live.preflight))
            .map(|(command, _)| *command)
            .collect();
        for command in commands {
            if let Some(live) = self.take_live(command) {
                self.trading.retired.push(live.job);
            }
        }
    }
    /// Native restore for sealed jobs, then Primary order snapshots.
    pub(crate) fn reconcile_trading(&mut self, cx: &mut Cx<'_, Pending>) {
        self.restore_retired(cx);
        // The engine re-asks while fenced and no write has turned uncertain
        // since; with a debt still owed, keep paid slots and the owed census.
        // Nothing owed is a new request, so the census can never stall.
        let reask = cx.reconcile_reask() && self.account.owed.iter().any(Option::is_some);
        self.account.reconcile = true;
        self.account.reask = reask;
        if !reask {
            self.account.paid = [None, None];
            self.account.paid_unproven.clear();
        }
        for (slot, axis) in [(0, Axis::Orders), (1, Axis::Tpsl)] {
            if !reask || self.account.owed[slot].is_some() {
                self.read_axis(cx, axis);
            }
        }
        self.account.reask = false;
        self.account.reconcile = false;
    }
    pub(crate) fn capture_cancel_prefix(
        &self,
        request: &Request,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        if request.step.path == CANCEL_ALL
            && let Some(report) = self
                .trading
                .live
                .get(&request.command)
                .and_then(|live| live.job.cancel_report.as_ref())
        {
            evidence.write_plan(&report.journal);
        }
    }

    fn cancel_failure(&mut self, request: &Request, error: &VenueError) {
        let Some(report) = self
            .trading
            .live
            .get_mut(&request.command)
            .and_then(|live| live.job.cancel_report.as_mut())
        else {
            return;
        };
        let ids = match &request.step.call {
            Call::Cancel { ids, covered, .. } => ids.iter().chain(covered).cloned().collect(),
            Call::CancelSymbol { .. } => report.targets.clone(),
            _ => return,
        };
        for id in ids {
            let result = if error.outcome == Some(Outcome::Unknown) {
                ElementResult::Unknown {
                    error: Box::new(error.clone()),
                }
            } else {
                ElementResult::NotSent {
                    error: Some(Box::new(error.clone())),
                }
            };
            report.record(&id, result);
        }
    }
    fn amend_fallback(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        message: &str,
    ) -> bool {
        if !message
            .to_ascii_lowercase()
            .contains("order does not support this operation")
        {
            return false;
        }
        let Call::Amend {
            fallback: Some(p),
            parent,
            id,
            leg,
        } = &request.step.call
        else {
            return false;
        };
        let command = request.command;
        if let Some(live) = self.trading.live.get_mut(&command) {
            live.current = Some((request.slot.clone(), request.context.clone()));
        }
        // The cancel's answer says nothing about fills, and Bitunix also accepts the cancel of
        // a filled order: the replacement waits for a read of what was left (TEAL-1166).
        let symbol = p.symbol.clone().unwrap_or_default();
        let ids: Vec<_> = cx
            .store
            .orders()
            .iter()
            .filter(|o| {
                o.id == *parent
                    || self
                        .account
                        .native
                        .get(&o.id)
                        .is_some_and(|n| n.raw_id == *parent)
            })
            .map(|o| o.id.clone())
            .collect();
        if let Some(live) = self.trading.live.get_mut(&command) {
            live.job.steps.push_front(Step {
                protection: None,
                path: ORDER_DETAIL,
                body: String::new(),
                call: Call::ReconcileReplacement {
                    parent: parent.clone(),
                    payload: p.clone(),
                    amend: Some((id.clone(), *leg)),
                },
                delay: 0.0,
            });
            live.job.steps.push_front(Step {
                protection: None,
                path: CANCEL,
                body: text(&Cancel {
                    symbol: &symbol,
                    order_list: vec![Identity { order_id: parent }],
                }),
                call: Call::Cancel {
                    protection_order_id: None,
                    protection_position: None,
                    ids,
                    covered: Vec::new(),
                    require_ack: true,
                    kept: None,
                },
                delay: 0.0,
            });
        }
        self.advance(cx, command);
        true
    }
    /// A call failed in transport; a released write is Unknown.
    pub(crate) fn trade_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        message: &str,
    ) {
        let write = !request.step.read();
        if let Some(plan) = self.trading.plan(request.command).cloned() {
            let _ = cx.finish_plan_failed_call(&plan, &request.slot, &request.context);
        }
        if let Some(error) = request.step.unread() {
            unplaced_cause(cx, message);
            return self.end(cx, request.command, error);
        }
        // A lost in-job read leaves earlier facts selected; its text follows.
        if !write && let Some(live) = self.trading.live.get_mut(&request.command) {
            live.note = Some(message.to_owned());
        }
        let error = error::transport(message, write);
        self.cancel_failure(&request, &error);
        self.end(cx, request.command, error);
    }
    /// A call refused before release (signing): NotSent for this call.
    pub(crate) fn trade_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        mut error: VenueError,
    ) {
        self.cancel_failure(&request, &error);
        // Never released: a settings scope ends with the job.
        if let Some(live) = self.trading.live.get_mut(&request.command) {
            live.settings_released = false;
        }
        // An unreleased call the engine already stopped leaves it the terminal. The read of a
        // cancelled entry wrote nothing to stop: its own words end the job below.
        if request.step.unread().is_none()
            && let Some(plan) = self.trading.plan(request.command).cloned()
            && cx
                .finish_plan_failed_call(&plan, &request.slot, &request.context)
                .is_err()
        {
            if let Some(live) = self.take_live(request.command) {
                Self::cleanup(cx, &live.job);
            }
            return self.debounce(cx, Axis::Orders);
        }
        if let Some(unplaced) = request.step.unread() {
            unplaced_cause(cx, &error.message);
            error = unplaced;
        }
        self.end(cx, request.command, error);
    }
    pub(crate) fn trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let command = request.command;
        let Some(plan) = self.trading.plan(command).cloned() else {
            return;
        };
        if cx.validate_plan_delivery(&plan, &request.context).is_err() {
            return;
        }
        if matches!(request.step.call, Call::ReconcilePositionProtection { .. }) {
            return self.position_protection_answer(cx, request, response);
        }
        if matches!(request.step.call, Call::ConfirmProtectionCancel { .. }) {
            return self.protection_cancel_answer(cx, request, response);
        }
        if matches!(request.step.call, Call::Keep { .. }) {
            return self.keep_answer(cx, request, response);
        }
        if matches!(request.step.call, Call::ReadLegs { .. }) {
            return self.legs_answer(cx, request, response);
        }
        if request.step.read() {
            return self.replacement_answer(cx, request, response);
        }
        self.cancel_failure(
            &request,
            &error::malformed("Unacknowledged Bitunix cancellation", true),
        );
        // Fence before parsing: a partial ACK can apply accepted effects and
        // then stop on a rejected or malformed sibling.
        cx.store.invalidate_order_snapshots();
        let (data, skipped_cancel) =
            match error::response_data(&response, true) {
                Ok(data) => (data, None),
                // A symbol sweep can skip an already absent row, with no sibling to recreate.
                Err(error)
                    if request.step.path == CANCEL_TPSL
                        && (200..300).contains(&response.status)
                        && error.venue_code.as_deref() == Some("20007")
                        && self.trading.live.get(&command).is_some_and(|live| {
                            live.job
                                .steps
                                .iter()
                                .any(|step| matches!(step.call, Call::CancelSymbol { .. }))
                                && !live.job.steps.iter().any(|step| {
                                    matches!(step.call, Call::ReconcileReplacement { .. })
                                })
                        }) =>
                {
                    ("null", Some(error.message))
                }
                // Its documented answer carries only the code, which already read 0 here.
                Err(_) if request.step.path == CANCEL_ALL && error::empty_success(&response) => {
                    ("null", None)
                }
                Err(error) if self.target_gone(&request, &response, &error) => {
                    return self.cancel_gone(cx, request, &response, error);
                }
                Err(error) => return self.write_refused(cx, request, &response, error),
            };
        if (request.step.path == FULL_TPSL || request.step.path == AMEND_FULL)
            && !request.step.cancels()
        {
            let object = data.trim_start().starts_with('{');
            let numeric_success = response.body.trim_start().starts_with('{')
                && serde_json::from_str::<NumericSuccess>(response.body)
                    .is_ok_and(|ack| ack.code == 0);
            if object
                && numeric_success
                && serde_json::from_str::<NullProtectionAck>(data).is_ok()
                && request.step.protection.is_some()
            {
                return self.reconcile_position_protection(cx, request);
            }
            let proven_native_id = object
                && match &request.step.call {
                    Call::Amend { parent, .. } => serde_json::from_str::<AmendAck<'_>>(data)
                        .is_ok_and(|ack| {
                            !ack.order_id.trim().is_empty() && ack.order_id.as_ref() == parent
                        }),
                    _ => ack_identity(data, false)
                        .is_ok_and(|(id, malformed)| id.is_some() && !malformed),
                };
            if !proven_native_id {
                return self.write_refused(
                    cx,
                    request,
                    &response,
                    error::malformed("Unproven Bitunix position TP/SL acknowledgement", true),
                );
            }
        }
        if skipped_cancel.is_some()
            && let Call::Cancel { ids, .. } = &request.step.call
        {
            let ids: Vec<_> = ids.iter().map(String::as_str).collect();
            self.note_gone(cx, &request, &ids);
        }
        let accepted = match &request.step.call {
            Call::Place {
                clients,
                batch: false,
            } => self.place_answer(cx, &request, data, clients),
            Call::Place {
                clients,
                batch: true,
            } => self.batch_answer(cx, &request, data, clients.len()),
            Call::Cancel { .. } if skipped_cancel.is_some() => cx
                .classify_write(
                    &request.context,
                    &codes::BITUNIX,
                    Some(&Native {
                        code: NativeCode::Int(20007),
                        message: "",
                    }),
                    skipped_cancel.expect("skipped cancel message"),
                )
                .and_then(|fact| {
                    cx.http_write_fact(
                        &request.context,
                        WriteFact::Failed {
                            fact,
                            known_effects: false,
                        },
                        Some(safe_cex_engine::request_context::RejectionReports::tolerated_serial_refusal()),
                    )
                })
                .map(drop)
                .map_err(|_| None),
            Call::Cancel { ids, covered, .. } => {
                self.cancel_answer(cx, &request, &response, data, ids, covered)
            }
            Call::CancelSymbol { symbol } => {
                let ids: Vec<_> = cx
                    .store
                    .orders()
                    .iter()
                    .filter(|o| o.symbol == *symbol)
                    .map(|o| o.id.clone())
                    .collect();
                self.cancel_answer(cx, &request, &response, data, &ids, &[])
            }
            Call::Amend {
                id, parent, leg, ..
            } => self.amend_answer(cx, &request, data, id, parent, *leg),
            Call::Leverage { symbol, value } => {
                self.account.generations[Axis::Positions.index()] += 1;
                self.account.position_write_revision += 1;
                cx.store.update_setting(symbol, |s| s.leverage = *value);
                cx.store.update_positions(|p| {
                    if p.symbol == *symbol {
                        p.leverage = *value;
                    }
                });
                Ok(())
            }
            Call::Margin { symbol, isolated } => {
                self.account.generations[Axis::Positions.index()] += 1;
                self.account.position_write_revision += 1;
                let margin = if *isolated {
                    MarginType::Isolated
                } else {
                    MarginType::Cross
                };
                cx.store
                    .update_setting(symbol, |s| s.margin_type = Some(margin));
                cx.store.update_positions(|p| {
                    if p.symbol == *symbol {
                        p.margin_type = Some(margin);
                    }
                });
                Ok(())
            }
            Call::Mode { hedged } => {
                self.account.balance_write_revision += 1;
                self.account.generations[Axis::Balance.index()] += 1;
                self.account.generations[Axis::Positions.index()] += 1;
                self.account.position_write_revision += 1;
                cx.store.set_hedged(*hedged);
                self.debounce(cx, Axis::Positions);
                Ok(())
            }
            Call::ReconcileReplacement { .. }
            | Call::ReconcilePositionProtection { .. }
            | Call::ConfirmProtectionCancel { .. }
            | Call::ReadLegs { .. }
            | Call::Keep { .. } => unreachable!("a Read call"),
        };
        // Settings writes record their acceptance here; order writes did above.
        if accepted.is_ok()
            && request.step.setting()
            && cx
                .http_write_fact(
                    &request.context,
                    WriteFact::Accepted {
                        order_ids: Vec::new(),
                    },
                    None,
                )
                .is_err()
        {
            return;
        }
        if request.step.setting()
            && let Some(live) = self.trading.live.get_mut(&command)
        {
            live.settings_released = false;
        }
        self.account.generations[2] += 1;
        self.debounce(cx, Axis::Orders);
        match accepted {
            Ok(()) => {
                if let Some(live) = self.trading.live.get_mut(&command) {
                    live.job.active_position = None;
                    live.current = Some((request.slot, request.context));
                }
                self.advance(cx, command);
            }
            Err(Some(error)) => {
                if error.outcome == Some(Outcome::Unknown) {
                    self.report_unknown(cx, &request);
                }
                self.native_unknown(
                    cx,
                    &request,
                    response.status,
                    &error,
                    error.outcome == Some(Outcome::Unknown),
                );
                let continues =
                    error.outcome != Some(Outcome::Unknown) && request.step.batch_place();
                if let Some(live) = self.trading.live.get_mut(&command) {
                    live.current = Some((request.slot, request.context));
                }
                if continues {
                    if let Some(live) = self.trading.live.get_mut(&command) {
                        live.failure.get_or_insert(error);
                    }
                    self.advance(cx, command);
                } else {
                    self.end(cx, command, error);
                }
            }
            // The journal refused the fact; the engine owns this job now.
            Err(None) => {}
        }
    }
    /// A refused write: the classified fact, then native's recoveries on a
    /// definitive refusal, else the job ends.
    fn write_refused(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: &Response<'_>,
        error: VenueError,
    ) {
        let command = request.command;
        self.cancel_failure(&request, &error);
        // HTTP status owns classification; a native code decides only a 2xx.
        let code = error
            .venue_code
            .as_deref()
            .filter(|_| (200..300).contains(&response.status))
            .and_then(|code| code.parse::<i64>().ok());
        let mut error = error;
        let mut refused = false;
        // Live: a batch answered 20003 with its orders resting. Only 10007's signature refusal,
        // which the venue resends past, proves a batch sent nothing.
        let batch_unproven = request.step.batch_place() && code.is_some_and(|code| code != 10007);
        if batch_unproven {
            error = error.outcome(Outcome::Unknown);
        }
        let native = code.map(|code| Native {
            code: NativeCode::Int(code),
            message: if request.step.path == CANCEL_ALL {
                error.venue_message.as_ref().map_or("", AsRef::as_ref)
            } else {
                ""
            },
        });
        let classified = if batch_unproven {
            Err(())
        } else {
            cx.classify_write(
                &request.context,
                &codes::BITUNIX,
                native.as_ref(),
                error.message.clone(),
            )
            .map_err(|_| ())
        };
        let (grant, unknown) = match classified {
            Ok(fact) => {
                let cause = error
                    .cause_code
                    .or_else(|| safe_cex_engine::ErrorCause::unproven_write_http(response.status));
                let fact = fact.with_unknown_cause(cause);
                refused = fact.verdict().is_refusal();
                let unknown = fact.error().outcome == Some(Outcome::Unknown);
                (
                    cx.http_write_fact(
                        &request.context,
                        WriteFact::Failed {
                            fact,
                            known_effects: false,
                        },
                        None,
                    ),
                    unknown,
                )
            }
            Err(_) => (
                cx.http_write_unproven(&request.context, error.message.clone())
                    .map(|()| None),
                true,
            ),
        };
        let grant = match grant {
            Ok(grant) => grant,
            Err(_) => return,
        };
        self.native_unknown(cx, &request, response.status, &error, unknown);
        // A proven refusal settles a settings write; a resend re-releases it.
        if refused
            && grant.is_none()
            && let Some(live) = self.trading.live.get_mut(&command)
        {
            live.settings_released = false;
        }
        let plan = self.trading.plan(command).cloned().expect("delivered Plan");
        // 10007: the one re-signed resend, with a fresh nonce.
        if let Some(grant) = grant
            && !request.resent
        {
            return match cx.plan_resend_context(&plan, &request.slot, &request.context, grant) {
                Ok(context) => {
                    let request = Request { context, ..request };
                    self.issue_resent(cx, request)
                }
                Err(reason) => self.end(cx, command, VenueError::new(reason.venue_error().message)),
            };
        }
        let definitive = (200..300).contains(&response.status)
            && error.outcome == Some(Outcome::Rejected)
            && error.venue_code.is_some();
        let message = error.message.to_ascii_lowercase();
        if let Some(live) = self.trading.live.get_mut(&command) {
            live.current = Some((request.slot.clone(), request.context.clone()));
        }
        if definitive
            && message.contains("not exist")
            && request.step.single_place()
            && let Some(orders) = self
                .trading
                .live
                .get_mut(&command)
                .filter(|live| live.job.ids.is_empty())
                .and_then(|live| live.job.recover.take())
        {
            // Native `recover`: forget the stale position IDs, re-read and
            // re-place once, as continuations of this Plan.
            if let Some(live) = self.trading.live.get_mut(&command) {
                Self::cleanup(cx, &live.job);
                live.job.created.clear();
            }
            for o in &orders {
                self.account
                    .ws_position_ids
                    .remove(&format!("{}:long", o.symbol));
                self.account
                    .ws_position_ids
                    .remove(&format!("{}:short", o.symbol));
            }
            if let Some(live) = self.trading.live.get_mut(&command) {
                live.prepare = Some(Prepare {
                    orders,
                    stage: 0,
                    retried: true,
                });
            }
            return self.read_axis_for(cx, Axis::Positions, Some(command));
        }
        if refused && self.amend_fallback(cx, &request, &message) {
            return;
        }
        if refused && request.step.batch_place() {
            if let Some(live) = self.trading.live.get_mut(&command) {
                live.failure.get_or_insert(error);
            }
            return self.advance(cx, command);
        }
        if error.outcome == Some(Outcome::Unknown) {
            self.report_unknown(cx, &request);
        }
        self.end(cx, command, error);
    }
    /// The same call bytes under the resend Context, re-signed.
    fn capture_protection_baseline(&self, cx: &Cx<'_, Pending>, target: &mut PositionProtection) {
        target.already_matched = false;
        target.baseline_id = None;
        let mut unique = None;
        let mut multiple = false;
        for (id, row) in &self.account.native {
            if row.position_id != target.position_id
                || row.attached
                || !row.full_position
                || !cx.store.order(id).is_some_and(|order| {
                    matches!(order.status, OrderStatus::Open | OrderStatus::Updating)
                })
                || self.account.terminal.contains_key(&row.raw_id)
                || target
                    .original_id
                    .as_ref()
                    .is_some_and(|id| id != &row.raw_id)
            {
                continue;
            }
            multiple |= unique.is_some_and(|id| id != row.raw_id.as_str());
            unique = Some(row.raw_id.as_str());
            target.already_matched |= target.matches_triggers(
                row.tp,
                row.tp_stop.map(stop_value).unwrap_or_default(),
                row.sl,
                row.sl_stop.map(stop_value).unwrap_or_default(),
            );
        }
        if !multiple {
            target.baseline_id = unique.map(str::to_owned);
        }
    }

    fn issue_resent(&mut self, cx: &mut Cx<'_, Pending>, request: Request) {
        let Request {
            command,
            mut step,
            slot,
            context,
            ..
        } = request;
        let Some((_, identity)) = self.trade_identity() else {
            let error = error::not_sent("Bitunix credentials required", ErrorKind::AuthInvalid);
            return self.end(cx, command, error);
        };
        let url = format!("{}{}", crate::REST, step.path);
        let body = Some(step.body.clone());
        let recipe = crate::sign::dispatch::Http::new(
            identity,
            Method::Post,
            url.clone(),
            String::new(),
            body.clone(),
            self.options.testnet,
        );
        if let Some(target) = &mut step.protection {
            self.capture_protection_baseline(cx, target);
            if let Some(live) = self.trading.live.get_mut(&command) {
                live.telemetry_request = None;
                if let Some(active) = &mut live.job.active_position {
                    active.witness = None;
                    active.private_conflict = false;
                    active.sparse_updates.clear();
                    active.previous_expected_id = active.expected_id.take();
                    active.expected_id = target.expected_id().map(str::to_owned);
                    active.awaiting_readback = false;
                }
            }
        }
        let pending = Pending::Trade(Request {
            command,
            step,
            slot,
            context: context.clone(),
            resent: true,
        });
        match cx.request_signed_managed(
            context,
            None,
            Method::Post,
            url,
            body,
            Box::new(recipe),
            pending,
        ) {
            Ok(id) => {
                if let Some(live) = self.trading.live.get_mut(&command) {
                    live.telemetry_request = Some(id);
                }
            }
            Err((pending, reason)) => {
                if let Pending::Trade(request) = pending {
                    self.trade_error(cx, request, reason.venue_error());
                }
            }
        }
    }
    fn native_unknown(
        &self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        status: u16,
        error: &VenueError,
        unknown: bool,
    ) {
        // Engine-sealed statuses (408/429/5xx) never reach the venue; every
        // status that does, 3xx and other 4xx included, is reported here.
        if unknown
            && let Some(id) = self
                .trading
                .live
                .get(&request.command)
                .and_then(|live| live.telemetry_request)
        {
            let event = crate::unknown_outcome::project(request.command, id, Some(status), error);
            cx.event(event.level, event.code, event.message, event.fields);
        }
    }
    /// Records an accepted or unproven write fact; `Err(None)` means the
    /// journal refused it and the engine owns the job.
    fn record(
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        accepted: Result<Vec<String>, String>,
    ) -> Result<(), Option<VenueError>> {
        match accepted {
            Ok(order_ids) => cx
                .http_write_fact(&request.context, WriteFact::Accepted { order_ids }, None)
                .map(drop)
                .map_err(|_| None),
            // A 2xx that does not prove the write is Unknown.
            Err(message) => {
                let error = error::malformed(message, true);
                let fact = safe_cex_engine::classify::unproven_reply(error.message.clone())
                    .with_unknown_cause(error.cause_code);
                match cx.http_write_fact(
                    &request.context,
                    WriteFact::Failed {
                        fact,
                        known_effects: false,
                    },
                    None,
                ) {
                    Ok(_) => Err(Some(error)),
                    Err(_) => Err(None),
                }
            }
        }
    }
    fn place_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        data: &str,
        clients: &[String],
    ) -> Result<(), Option<VenueError>> {
        let accepted = match ack_identity(data, true) {
            Ok((Some(id), false)) => Ok(id),
            // code=0 proves acceptance; keep the client-ID identity fallback.
            Ok((None, false)) => clients
                .first()
                .cloned()
                .ok_or_else(|| "Bitunix place response has no order ID".to_owned()),
            Ok((_, true)) => Err("Bitunix’s order reply couldn’t be read".to_owned()),
            Err(error) => Err(error),
        };
        if let Ok(id) = &accepted
            && request.step.path == FULL_TPSL
        {
            self.account.full_position_ids.insert(id.clone());
        }
        if let (Ok(id), Some(live)) = (&accepted, self.trading.live.get_mut(&request.command)) {
            live.job.ids.push(id.clone());
        }
        let result = Self::record(cx, request, accepted.map(|id| vec![id]));
        if result.is_ok()
            && let Some(symbol) = (self.trading.live.get_mut(&request.command))
                .and_then(|live| live.job.unstopped.take())
        {
            cx.event(
                safe_cex_engine::log::Level::Warn,
                safe_cex_engine::log::code::ORDER_WITHOUT_STOP,
                format!("Your {symbol} order was placed again without a stop loss."),
                vec![("symbol", symbol.into())],
            );
        }
        result
    }
    /// A batch ACK retains accepted identities; the caller applies the TS
    /// catch policy to later chunks without erasing uncertain outcomes.
    fn batch_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        data: &str,
        expected: usize,
    ) -> Result<(), Option<VenueError>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct BatchResult<'a> {
            #[serde(borrow, default = "empty_list")]
            success_list: &'a serde_json::value::RawValue,
            #[serde(borrow, default = "empty_list")]
            failure_list: &'a serde_json::value::RawValue,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Failure<'a> {
            #[serde(borrow, default)]
            error_msg: Str<'a>,
            #[serde(default, deserialize_with = "error::present_code")]
            error_code: Option<error::Code>,
        }
        let Ok(rows) = serde_json::from_str::<BatchResult<'_>>(data) else {
            return Self::record(
                cx,
                request,
                Err("Bitunix’s batch reply couldn’t be read".into()),
            );
        };
        let (successes, mut malformed) = match ack_rows(rows.success_list) {
            Ok(rows) => (rows, false),
            Err(_) => (Vec::new(), true),
        };
        let rejected = ack_rows(rows.failure_list).unwrap_or_else(|_| {
            malformed = true;
            Vec::new()
        });
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        // Decode independently: a malformed sibling cannot erase observed IDs,
        // and a missing one leaves the count short (Unknown).
        for raw in successes {
            match ack_identity(raw.get(), true) {
                Ok((Some(id), bad)) => {
                    malformed |= bad;
                    if seen.insert(id.clone()) {
                        ids.push(id);
                    }
                }
                _ => malformed = true,
            }
        }
        let failures: Vec<_> = rejected
            .iter()
            .filter_map(|raw| {
                let failure = serde_json::from_str::<Failure<'_>>(raw.get()).ok();
                malformed |= failure.is_none();
                failure
            })
            .collect();
        let messages: Vec<_> = failures
            .iter()
            .map(|f| {
                format!(
                    "{} ({})",
                    f.error_msg,
                    f.error_code.map_or(0, |code| code.0)
                )
            })
            .collect();
        let mut items: Vec<_> = ids.iter().map(|id| BatchItem::Accepted(id)).collect();
        items.extend(failures.iter().map(|f| {
            BatchItem::Native(Native {
                code: NativeCode::Int(f.error_code.map_or(0, |code| code.0)),
                message: &f.error_msg,
            })
        }));
        // An unreadable row proves nothing: the empty identity makes it Unknown.
        if malformed {
            items.push(BatchItem::Accepted(""));
        }
        let message = if messages.is_empty() {
            "Bitunix batch response has incomplete order acknowledgements".to_owned()
        } else {
            messages.join_with("; ")
        };
        if let Some(live) = self.trading.live.get_mut(&request.command) {
            live.job.ids.extend(ids.iter().cloned());
        }
        // Definite refusals allow later chunks. Uncertainty stops the action.
        match cx.http_write_batch(
            &request.context,
            &codes::BITUNIX,
            expected,
            &items,
            message,
            None,
        ) {
            Ok(WriteResult::Accepted { .. }) => Ok(()),
            Ok(WriteResult::Rejected(error) | WriteResult::KnownPartial(error)) => {
                if let Some(live) = self.trading.live.get_mut(&request.command) {
                    live.failure.get_or_insert(error);
                }
                Ok(())
            }
            Ok(WriteResult::PartialUnknown(error) | WriteResult::Failed(error)) => Err(Some(error)),
            Err(_) => Err(None),
        }
    }
    /// This cancel only removes: no later step of its command places anything.
    fn only_removes(&self, command: u32) -> bool {
        self.trading.live.get(&command).is_some_and(|live| {
            !live.amend
                && live.job.steps.iter().all(|step| {
                    matches!(step.call, Call::Cancel { .. } | Call::CancelSymbol { .. })
                })
        })
    }
    /// Bitunix's own cancel, as when the position closes, also ends the order. A command that
    /// places something afterwards still needs the requested one.
    fn cancel_proven(&self, command: u32, status: &str) -> bool {
        status == "CANCELED" || status == "SYSTEM_CANCELED" && self.only_removes(command)
    }
    fn cancel_codes(&self, command: u32) -> &'static classify::CodeTable {
        if self.only_removes(command) {
            &codes::BITUNIX_CANCEL
        } else {
            &codes::BITUNIX
        }
    }
    /// The whole reply says "order not found" for a cancel of one native order.
    /// Not for a leg removed by an edit: the leg it meant to keep is gone too.
    fn target_gone(&self, request: &Request, response: &Response<'_>, error: &VenueError) -> bool {
        let Call::Cancel {
            ids,
            protection_order_id,
            kept: None,
            ..
        } = &request.step.call
        else {
            return false;
        };
        let native: HashSet<_> = ids
            .iter()
            .map(|id| self.account.native_order_id(id, false))
            .collect();
        (200..300).contains(&response.status)
            && error
                .venue_code
                .as_deref()
                .and_then(|code| code.parse().ok())
                == Some(codes::NOT_FOUND)
            && (protection_order_id.is_some() || native.len() == 1)
            && self.only_removes(request.command)
    }
    /// Ends the command's cancel of an order Bitunix no longer has. The rows keep their status
    /// for the order read that follows: 20007 does not say how the order ended.
    fn cancel_gone(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: &Response<'_>,
        error: VenueError,
    ) {
        let fact = match cx.classify_write(
            &request.context,
            &codes::BITUNIX_CANCEL,
            Some(&Native {
                code: NativeCode::Int(codes::NOT_FOUND),
                message: "",
            }),
            error.message.clone(),
        ) {
            Ok(fact) if fact.verdict() == Verdict::Satisfied(SatisfiedIntent::Cancel) => fact,
            _ => return self.write_refused(cx, request, response, error),
        };
        let Call::Cancel { ids, covered, .. } = &request.step.call else {
            return;
        };
        let recorded = cx.http_write_fact(
            &request.context,
            WriteFact::Failed {
                fact,
                known_effects: false,
            },
            None,
        );
        if recorded.is_err() {
            return;
        }
        let targets: Vec<_> = ids.iter().chain(covered).map(String::as_str).collect();
        self.note_gone(cx, &request, &targets);
        cx.store.forget_lost_orders(&targets);
        self.account.generations[2] += 1;
        self.debounce(cx, Axis::Orders);
        let command = request.command;
        if let Some(live) = self.trading.live.get_mut(&command) {
            live.current = Some((request.slot, request.context));
        }
        self.advance(cx, command);
    }
    /// Bitunix no longer has these, which does not say how they ended: the engine settles
    /// each one the caller named. Call before their rows go.
    fn note_gone(&mut self, cx: &mut Cx<'_, Pending>, request: &Request, ids: &[&str]) {
        let tpsl = match &request.step.call {
            Call::Cancel {
                protection_order_id,
                ..
            } => protection_order_id.as_deref(),
            _ => None,
        };
        let live = self.trading.live.get_mut(&request.command);
        let mut report = live.and_then(|live| live.job.cancel_report.as_mut());
        let mut named = Vec::new();
        for id in ids {
            if let Some(report) = &mut report {
                if !report.targets.iter().any(|target| target == id) {
                    continue;
                }
                report.record(id, gone_element());
            }
            named.push(*id);
        }
        for id in named {
            self.cancel_found_gone(cx, request.command, id, tpsl);
        }
    }
    fn unproven_cancel(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        message: &str,
    ) -> Result<(), Option<VenueError>> {
        self.cancel_failure(request, &error::malformed(message, true));
        Self::record(cx, request, Err(message.into()))
    }

    fn confirm_protection_cancel(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        target: &str,
        ids: &[String],
        kept: Option<OrderType>,
    ) -> Result<(), Option<VenueError>> {
        const UNCONFIRMED: &str =
            "Bitunix acknowledged the cancellation request but didn’t confirm the cancellation";
        let symbol = ids
            .iter()
            .find_map(|id| cx.store.order(id))
            .map(|row| row.symbol.clone())
            .filter(|symbol| !symbol.is_empty());
        let Some(symbol) = symbol else {
            return self.unproven_cancel(cx, request, UNCONFIRMED);
        };
        let Ok(receipt) = cx.http_pending_cancel(&request.context) else {
            return self.unproven_cancel(cx, request, UNCONFIRMED);
        };
        // Unknown until the read proves it; a proof records Applied over this.
        self.cancel_failure(request, &error::malformed(UNCONFIRMED, true));
        if let Some(live) = self.trading.live.get_mut(&request.command) {
            live.job.steps.push_front(Step {
                protection: None,
                path: if kept.is_some() {
                    crate::account::TPSL
                } else {
                    TPSL_HISTORY
                },
                body: String::new(),
                call: Call::ConfirmProtectionCancel {
                    receipt: Box::new(receipt),
                    symbol,
                    order_id: target.to_owned(),
                    ids: ids.to_vec(),
                    kept,
                    rereads: 3,
                },
                delay: 0.0,
            });
        }
        Ok(())
    }

    /// Positive-only (TEAL-808): the one row with this exact ID and symbol reads CANCELED in
    /// history, or is listed with only its kept leg. Anything else is read again, since the
    /// venue can list a change late (TEAL-1104), then stays Unknown; the write never resends.
    fn protection_cancel_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let command = request.command;
        let Call::ConfirmProtectionCancel {
            receipt,
            symbol,
            order_id,
            ids,
            kept,
            rereads,
        } = request.step.call
        else {
            return;
        };
        let rows = error::response_data(&response, false)
            .ok()
            .and_then(|data| {
                if kept.is_some() {
                    serde_json::from_str(data).ok()
                } else {
                    history_rows(data).map(|(_, rows)| rows)
                }
            });
        let listed = rows.is_some_and(|rows| {
            let mut rows = rows.iter().filter(|row| row.order_id == order_id.as_str());
            rows.next().is_some_and(|row| {
                row.symbol == symbol.as_str()
                    && match kept {
                        None => self.cancel_proven(command, &row.order_status),
                        Some(OrderType::StopLoss) => {
                            row.sl_price.is_some() && row.tp_price.is_none()
                        }
                        Some(_) => row.tp_price.is_some() && row.sl_price.is_none(),
                    }
            }) && rows.next().is_none()
        });
        // The kept leg's own cancel can end the whole order meanwhile.
        let canceled = listed
            || kept.is_some()
                && ids.iter().all(|id| {
                    cx.store
                        .order(id)
                        .is_some_and(|row| row.status == OrderStatus::Canceled)
                });
        let Some(live) = self.trading.live.get_mut(&command) else {
            return;
        };
        live.current = Some((request.slot, request.context));
        if !canceled && rereads > 0 {
            live.job.steps.push_front(Step {
                protection: None,
                path: request.step.path,
                body: String::new(),
                call: Call::ConfirmProtectionCancel {
                    receipt,
                    symbol,
                    order_id,
                    ids,
                    kept,
                    rereads: rereads - 1,
                },
                delay: 500.0,
            });
            return self.advance(cx, command);
        }
        if !canceled || cx.confirm_pending_cancel(*receipt).is_err() {
            return self.end(
                cx,
                command,
                error::malformed(
                    match kept {
                        None => "Bitunix acknowledged the cancellation request but didn’t confirm the cancellation",
                        Some(OrderType::StopLoss) => "Bitunix didn’t confirm that your take profit was removed. The request kept your stop",
                        Some(_) => "Bitunix didn’t confirm that your stop was removed. The request kept your take profit",
                    },
                    true,
                ),
            );
        }
        if let Some(report) = live.job.cancel_report.as_mut() {
            for id in &ids {
                report.record(
                    id,
                    ElementResult::Applied {
                        effect: AppliedEffect::Cancel,
                        target_order_id: Some(id.clone()),
                        position_key: None,
                    },
                );
            }
        }
        if kept.is_none() {
            self.account.terminal.insert(order_id.clone(), cx.now);
            self.account.full_position_ids.remove(&order_id);
        }
        // A list read issued before the edit cannot bring the removed leg back.
        self.account.generations[Axis::Tpsl.index()] += 1;
        cx.store.invalidate_order_snapshots();
        for id in &ids {
            cx.store.update_order(id, |row| {
                if !matches!(row.status, OrderStatus::Closed | OrderStatus::Canceled) {
                    row.status = OrderStatus::Canceled;
                }
            });
        }
        cx.store
            .forget_lost_orders(&ids.iter().map(String::as_str).collect::<Vec<_>>());
        self.debounce(cx, Axis::Orders);
        self.advance(cx, command);
    }

    fn cancel_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        response: &Response<'_>,
        data: &str,
        ids: &[String],
        covered: &[String],
    ) -> Result<(), Option<VenueError>> {
        let (require_ack, sweep, protection_id, kept) = match &request.step.call {
            Call::Cancel {
                require_ack,
                protection_order_id,
                kept,
                ..
            } => (*require_ack, false, protection_order_id.as_deref(), *kept),
            Call::CancelSymbol { .. } => (false, true, None, None),
            _ => unreachable!("cancellation response"),
        };
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase")]
        struct Item<'a> {
            #[serde(borrow, default, alias = "id")]
            order_id: Str<'a>,
            #[serde(borrow, default)]
            error_msg: Str<'a>,
            #[serde(default, deserialize_with = "error::present_code")]
            error_code: Option<error::Code>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Canceled<'a> {
            #[serde(borrow, default = "empty_list")]
            success_list: &'a serde_json::value::RawValue,
            #[serde(borrow, default = "empty_list")]
            failure_list: &'a serde_json::value::RawValue,
        }
        // Live: `{"orderId":"…","clientId":null}`. TP/SL orders take no caller ID.
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct CancelReceipt<'a> {
            #[serde(borrow, deserialize_with = "crate::wire::text")]
            order_id: Str<'a>,
            #[serde(default, rename = "clientId")]
            _client_id: Option<()>,
        }
        if let Some(target) = protection_id
            && data.trim_start().starts_with('{')
            && (serde_json::from_str::<CancelReceipt<'_>>(data)
                .is_ok_and(|receipt| receipt.order_id == target)
                || kept.is_some() && serde_json::from_str::<NullProtectionAck>(data).is_ok())
        {
            // The receipt only acknowledges the request; a read must prove it.
            return self.confirm_protection_cancel(cx, request, target, ids, kept);
        }
        if kept.is_some() {
            return self.unproven_cancel(
                cx,
                request,
                "Bitunix’s TP/SL edit reply couldn’t be read",
            );
        }
        let ack = match data.trim() {
            "null" => Some(Canceled {
                success_list: empty_list(),
                failure_list: empty_list(),
            }),
            body if body.starts_with('{') => serde_json::from_str::<Canceled<'_>>(body).ok(),
            _ => None,
        };
        let Some(ack) = ack else {
            return self.unproven_cancel(
                cx,
                request,
                "Bitunix’s cancellation reply couldn’t be read",
            );
        };
        let raw_ids: Vec<_> = ids
            .iter()
            .map(|id| {
                self.account
                    .native_order_id(id, protection_id.is_some())
                    .to_owned()
            })
            .collect();
        // Kept attached legs answer under their entry's native order (AGT-71).
        let covered_raw: Vec<_> = covered
            .iter()
            .map(|id| id.split_once("__").map_or(id.as_str(), |(entry, _)| entry))
            .collect();
        let (successes, rows_valid) = match ack_rows(ack.success_list) {
            Ok(rows) => (rows, true),
            Err(_) => (Vec::new(), false),
        };
        let (rejected, failures_valid) = match ack_rows(ack.failure_list) {
            Ok(rows) => (rows, true),
            Err(_) => (Vec::new(), false),
        };
        let mut contradictory_successes = HashSet::new();
        let echoed: Vec<String> = successes
            .iter()
            .filter_map(|raw| {
                let (id, client) = ack_identity(raw.get(), false).ok()?;
                let row = serde_json::from_str::<Item<'_>>(raw.get()).ok()?;
                if client {
                    return None;
                }
                let id = id?;
                if row.error_code.is_some_and(|code| code.0 != 0) {
                    contradictory_successes.insert(id.clone());
                }
                Some(id)
            })
            .collect();
        let succeeded: HashSet<&String> = echoed.iter().collect();
        let failures: Vec<_> = rejected
            .iter()
            .filter(|raw| raw.get().trim_start().starts_with('{'))
            .filter_map(|raw| serde_json::from_str::<Item<'_>>(raw.get()).ok())
            .collect();
        let malformed = !rows_valid
            || !failures_valid
            || successes.len() != succeeded.len()
            || failures.len() != rejected.len();
        if let Some(raw) = protection_id {
            let attributed = successes.len() + rejected.len() <= 1
                && echoed.iter().all(|id| id == raw)
                && failures
                    .iter()
                    .all(|failure| failure.order_id.as_ref() == raw);
            if malformed || !contradictory_successes.is_empty() || !attributed {
                return self.unproven_cancel(
                    cx,
                    request,
                    "Bitunix didn’t confirm the requested cancellation",
                );
            }
        }
        // Native: a clean code-0 answer cancels every target unless an ACK is
        // required; otherwise only the echoed IDs are proven. A sweep's targets are its rows.
        let clean = !require_ack
            && !malformed
            && rejected.is_empty()
            && (!sweep || contradictory_successes.is_empty())
            && protection_id.is_none_or(|raw| {
                successes.is_empty() || succeeded.iter().any(|id| id.as_str() == raw)
            });
        let all = clean && !sweep;
        // A target's answer is evidence only from a well-formed reply that answers it exactly
        // once; a contradictory or malformed reply proves nothing, so its kept copies stay.
        // A failure row without an order identity could be any target's answer.
        let attributed = failures.iter().all(|f| !f.order_id.is_empty());
        let sole_answer = |raw: &str| {
            let echoed = succeeded.iter().any(|id| id.as_str() == raw);
            let mut failed = failures.iter().filter(|f| f.order_id == raw);
            let answer = match (echoed, failed.next()) {
                (true, None) => Ok(()),
                (false, Some(f)) => Err(f.error_code),
                _ => return None,
            };
            (!malformed
                && attributed
                && !contradictory_successes.contains(raw)
                && failed.next().is_none())
            .then_some(answer)
        };
        // Several display legs can share one native target. Preserve request order
        // for error selection while requiring one attributable answer per target.
        let mut seen_targets = HashSet::new();
        let targets: Vec<_> = raw_ids
            .iter()
            .filter(|raw| seen_targets.insert(raw.as_str()))
            .collect();
        let ordinary = protection_id.is_none() && !sweep;
        // An amend fallback needs affirmative cancellation before its replacement.
        let amend_fallback_refusal = !failures.is_empty()
            && self
                .trading
                .live
                .get(&request.command)
                .is_some_and(|live| live.amend);
        let unproven_cancel_batch = ordinary
            && !(clean && successes.is_empty())
            && (echoed.len() + failures.len() != targets.len()
                || targets.iter().any(|raw| sole_answer(raw).is_none())
                || amend_fallback_refusal);
        let accepted =
            |raw: &str| !unproven_cancel_batch && (all || matches!(sole_answer(raw), Some(Ok(()))));
        // Absent at Bitunix: the target's sole answer is `20007`.
        let not_found =
            |raw: &str| matches!(sole_answer(raw), Some(Err(Some(code))) if code.0 == 20007);
        if let Some(raw) = protection_id.filter(|raw| accepted(raw)) {
            self.account.terminal.insert(raw.to_owned(), cx.now);
            self.account.full_position_ids.remove(raw);
        }
        let mut canceled = Vec::new();
        for (id, raw) in ids.iter().zip(&raw_ids) {
            if protection_id.is_some_and(|requested| requested != raw) {
                continue;
            }
            if sweep
                && accepted(raw)
                && self
                    .account
                    .native
                    .get(id)
                    .is_some_and(|meta| meta.full_position)
            {
                self.account.terminal.insert(raw.clone(), cx.now);
                self.account.full_position_ids.remove(raw);
            }
            let proven = accepted(raw);
            let legacy_live_echo = protection_id.is_none()
                && !sweep
                && succeeded.contains(raw)
                && cx.store.order(id).is_some();
            if proven {
                canceled.push(id.clone());
            }
            if proven || legacy_live_echo {
                cx.store.update_order(id, |row| {
                    if !matches!(row.status, OrderStatus::Closed | OrderStatus::Canceled) {
                        row.status = OrderStatus::Canceled;
                    }
                });
            }
        }
        if unproven_cancel_batch {
            return self.unproven_cancel(
                cx,
                request,
                "Bitunix didn’t confirm the requested cancellation",
            );
        }
        // A covered leg ends with its entry, also as a row a CREATE restored before the reply.
        let mut canceled_covered = Vec::new();
        for (id, raw) in covered.iter().zip(&covered_raw) {
            if accepted(raw) {
                canceled_covered.push(id.clone());
                cx.store.update_order(id, |row| {
                    if !matches!(row.status, OrderStatus::Closed | OrderStatus::Canceled) {
                        row.status = OrderStatus::Canceled;
                    }
                });
            }
        }
        let reported: Vec<(&String, &str)> = ids
            .iter()
            .zip(raw_ids.iter().map(String::as_str))
            .chain(covered.iter().zip(covered_raw.iter().copied()))
            .collect();
        // Cancelled or absent at Bitunix: a dropped row's kept copy ends; a census relists it if live.
        let ended: Vec<&str> = reported
            .iter()
            .filter(|(_, raw)| {
                protection_id.is_none_or(|requested| requested == *raw)
                    && (accepted(raw) || not_found(raw))
            })
            .map(|(id, _)| id.as_str())
            .collect();
        let gone: Vec<&str> = reported
            .iter()
            .filter(|(_, raw)| not_found(raw))
            .map(|(id, _)| id.as_str())
            .collect();
        self.note_gone(cx, request, &gone);
        cx.store.forget_lost_orders(&ended);
        if let Some(report) = self
            .trading
            .live
            .get_mut(&request.command)
            .and_then(|live| live.job.cancel_report.as_mut())
        {
            // Only trustworthy evidence reports Applied; an untrusted echo stays Unknown below.
            let applied = ids
                .iter()
                .zip(&raw_ids)
                .filter(|(id, raw)| canceled.contains(id) && accepted(raw))
                .map(|(id, _)| id);
            for id in applied.chain(&canceled_covered) {
                report.record(
                    id,
                    ElementResult::Applied {
                        effect: AppliedEffect::Cancel,
                        target_order_id: Some(id.clone()),
                        position_key: None,
                    },
                );
            }
        }
        fn native<'a>(f: &'a Item<'_>) -> Native<'a> {
            Native {
                code: NativeCode::Int(f.error_code.map_or(0, |code| code.0)),
                message: f.error_msg.as_ref(),
            }
        }
        if clean {
            return Self::record(cx, request, Ok(Vec::new()));
        }
        let table = self.cancel_codes(request.command);
        let mut items: Vec<_> = if ordinary {
            targets
                .iter()
                .map(|raw| {
                    if accepted(raw) {
                        BatchItem::Accepted(raw.as_str())
                    } else {
                        let failure = failures
                            .iter()
                            .find(|f| f.order_id == raw.as_str())
                            .expect("attributed cancellation failure");
                        BatchItem::Native(native(failure))
                    }
                })
                .collect()
        } else {
            echoed
                .iter()
                .map(String::as_str)
                .filter(|raw| accepted(raw))
                .map(BatchItem::Accepted)
                .chain(
                    failures
                        .iter()
                        .filter(|f| matches!(sole_answer(f.order_id.as_ref()), Some(Err(_))))
                        .map(|f| BatchItem::Native(native(f))),
                )
                .collect()
        };
        if let Some(report) = self
            .trading
            .live
            .get_mut(&request.command)
            .and_then(|live| live.job.cancel_report.as_mut())
        {
            for (id, raw) in &reported {
                if (canceled.contains(id) && accepted(raw)) || canceled_covered.contains(id) {
                    continue;
                }
                // An echo this reply cannot vouch for leaves the cancel Unknown, never Rejected.
                let error = if succeeded.iter().any(|echo| echo.as_str() == *raw) {
                    error::malformed("Unconfirmed Bitunix cancellation echo", true)
                } else if let Some(failure) = failures.iter().find(|f| {
                    f.order_id == *raw && (!sweep || matches!(sole_answer(raw), Some(Err(_))))
                }) {
                    let native = native(failure);
                    let verdict = table.verdict(&native, Intent::Cancel);
                    if matches!(verdict, Verdict::Satisfied(_)) {
                        report.record(id, gone_element());
                        continue;
                    }
                    classify::error(
                        verdict,
                        Intent::Cancel,
                        Released::Response(response),
                        Some(&native),
                        native.message,
                    )
                } else {
                    error::malformed("Unacknowledged Bitunix cancellation", true)
                };
                let result = if error.outcome == Some(Outcome::Unknown) {
                    ElementResult::Unknown {
                        error: Box::new(error),
                    }
                } else {
                    ElementResult::NotSent {
                        error: Some(Box::new(error)),
                    }
                };
                report.record(id, result);
            }
        }
        if malformed || (sweep && items.len() != echoed.len() + failures.len()) {
            items.push(BatchItem::Accepted(""));
        }
        let expected = if protection_id.is_some() {
            1
        } else if sweep {
            items.len()
        } else {
            targets.len()
        };
        let message = failures
            .iter()
            .map(|f| {
                if f.error_msg.is_empty() {
                    format!("Bitunix cancel failed for {}", f.order_id)
                } else {
                    format!("Bitunix cancel failed for {}: {}", f.order_id, f.error_msg)
                }
            })
            .collect::<Vec<_>>();
        let message = if require_ack && canceled.len() != ids.len() {
            "Bitunix cancellation not acknowledged for every order; replacement was not placed"
                .to_owned()
        } else if message.is_empty() {
            "Bitunix didn’t confirm the requested cancellation".to_owned()
        } else {
            message.join_with("; ")
        };
        match cx.http_write_applied_batch(&request.context, table, expected, &items, message, None)
        {
            Ok(WriteResult::Accepted { .. }) => Ok(()),
            Ok(
                WriteResult::Rejected(error)
                | WriteResult::KnownPartial(error)
                | WriteResult::PartialUnknown(error)
                | WriteResult::Failed(error),
            ) => {
                if error.outcome == Some(Outcome::Unknown) {
                    const UNKNOWN: &str = "We couldn’t confirm this change. Check your open orders before trying again.";
                    if let Some(live) = self.trading.live.get_mut(&request.command) {
                        live.note = Some(match live.note.take() {
                            Some(note) => format!("{note}; {UNKNOWN}"),
                            None => UNKNOWN.to_owned(),
                        });
                    }
                    // `native_unknown` reports this once with the closed NX projection.
                }
                Err(Some(error))
            }
            Err(_) => Err(None),
        }
    }
    fn amend_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        data: &str,
        id: &str,
        parent: &str,
        leg: Option<&'static str>,
    ) -> Result<(), Option<VenueError>> {
        let accepted = match serde_json::from_str::<AmendAck<'_>>(data) {
            Ok(ack) => {
                let raw = if ack.order_id.is_empty() {
                    parent
                } else {
                    ack.order_id.as_ref()
                };
                Ok(if let Some(leg) = leg {
                    format!("{raw}__{leg}")
                } else if id == parent {
                    raw.to_owned()
                } else {
                    id.to_owned()
                })
            }
            Err(error) => Err(error.to_string()),
        };
        if let (Ok(id), Some(live)) = (&accepted, self.trading.live.get_mut(&request.command)) {
            live.job.ids.push(id.clone());
        }
        // A replacement is a new order; it remembers its own legs.
        if accepted.is_ok() && request.step.path != PLACE {
            self.hold_sent_legs(cx, parent, &request.step.body);
        }
        Self::record(cx, request, accepted.map(|id| vec![id]))
    }
    /// Bitunix holds the legs an accepted edit carried: the next edit sends these, not the earlier ones.
    fn hold_sent_legs(&mut self, cx: &mut Cx<'_, Pending>, parent: &str, body: &str) {
        let Ok(sent) = serde_json::from_str::<SentLegs<'_>>(body) else {
            return;
        };
        let price = |text: Option<&str>| text.map(num::parse).filter(|price| *price > 0.0);
        let (tp, sl) = (price(sent.tp_price), price(sent.sl_price));
        if tp.is_some() || sl.is_some() {
            self.account.note_legs_changed(parent, cx.now);
        }
        for (id, n) in &mut self.account.native {
            if n.raw_id != parent {
                continue;
            }
            n.tp = tp.or(n.tp);
            n.sl = sl.or(n.sl);
            cx.store.update_order(id, |row| match row.kind {
                OrderType::TakeProfit => row.price = tp.unwrap_or(row.price),
                OrderType::StopLoss => row.price = sl.unwrap_or(row.price),
                _ => {}
            });
        }
    }
    fn reconcile_position_protection(&mut self, cx: &mut Cx<'_, Pending>, request: Request) {
        let command = request.command;
        let Some(target) = request.step.protection else {
            return;
        };
        let Ok(receipt) = cx.http_pending_placement(&request.context) else {
            return self.end(
                cx,
                command,
                error::malformed("Bitunix protection identity could not be retained", true),
            );
        };
        let Some(live) = self.trading.live.get_mut(&command) else {
            return;
        };
        if let Some(active) = &mut live.job.active_position {
            active.awaiting_readback = true;
        }
        live.current = Some((request.slot, request.context));
        live.job.steps.push_front(Step {
            protection: None,
            path: crate::account::TPSL,
            body: String::new(),
            call: Call::ReconcilePositionProtection {
                receipt: Box::new(receipt),
                target,
            },
            delay: 0.0,
        });
        self.advance(cx, command);
    }

    pub(crate) fn retire_protection_witnesses(&mut self) {
        for live in self.trading.live.values_mut() {
            if let Some(active) = &mut live.job.active_position {
                active.witness = None;
            }
        }
    }

    /// Only an explicit, live private full-position update can corroborate a typeless list row.
    pub(crate) fn observe_position_protection(
        &mut self,
        cx: &Cx<'_, Pending>,
        row: &crate::wire::OrderRow<'_>,
    ) {
        for live in self.trading.live.values_mut() {
            let Some(active) = live.job.active_position.as_mut() else {
                continue;
            };
            let raw = row.order_id.as_ref();
            let trusted_id = active.expected_id.as_deref() == Some(raw)
                || active.previous_expected_id.as_deref() == Some(raw);
            let follows_release = active.awaiting_readback
                || live
                    .telemetry_request
                    .is_some_and(|id| cx.http_was_released(id));
            if follows_release
                && !raw.is_empty()
                && row.event == "UPDATE"
                && (row.symbol.is_empty() || row.position_id.is_empty())
                && (row.symbol.is_empty() || active.symbol == row.symbol.as_ref())
                && (row.position_id.is_empty() || active.position_id == row.position_id.as_ref())
            {
                if active.sparse_updates.len() < 16 {
                    active.sparse_updates.insert(raw.to_owned());
                } else if !active.sparse_updates.contains(raw) {
                    active.private_conflict = true;
                }
                continue;
            }
            if active.position_id != row.position_id.as_ref()
                && !trusted_id
                && !active
                    .witness
                    .as_ref()
                    .is_some_and(|witness| witness.id == row.order_id.as_ref())
            {
                continue;
            }
            if follows_release
                && active.position_id == row.position_id.as_ref()
                && !row.symbol.is_empty()
                && active
                    .previous_expected_id
                    .as_deref()
                    .is_none_or(|id| id != raw || active.expected_id.as_deref() == Some(raw))
                && row.kind.eq_ignore_ascii_case("POSITION_TPSL")
                && row.order_status.eq_ignore_ascii_case("NEW")
                && matches!(row.event.as_ref(), "CREATE" | "UPDATE")
                && !row.order_id.trim().is_empty()
            {
                let witness = ProtectionWitness {
                    id: row.order_id.to_string(),
                    created: row.event == "CREATE",
                    symbol: row.symbol.to_string(),
                    side: row.side.to_ascii_uppercase(),
                    tp: row.tp_price.map(|n| n.0),
                    sl: row.sl_price.map(|n| n.0),
                    tp_stop: row.tp_stop_type.to_string(),
                    sl_stop: row.sl_stop_type.to_string(),
                };
                active.private_conflict |= match &active.witness {
                    Some(previous) => previous != &witness,
                    None => witness.created && self.account.full_position_ids.contains(&witness.id),
                };
                active.witness = Some(witness);
            } else {
                // A newer conflicting private update can outrank the pending list.
                active.private_conflict = true;
            }
        }
    }

    fn position_protection_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let command = request.command;
        let Call::ReconcilePositionProtection { receipt, target } = request.step.call else {
            return;
        };
        let Some(live) = self.trading.live.get_mut(&command) else {
            return;
        };
        live.current = Some((request.slot, request.context));
        let active = live.job.active_position.take();
        let row = active
            .as_ref()
            .filter(|active| !active.overlap && !active.private_conflict)
            .and_then(|active| {
                let body = error::response_data(&response, false).ok()?;
                let row = target.unique_row(body, active.witness.as_ref())?;
                let raw = row.order_id.as_ref();
                let terminal = self.account.terminal.contains_key(raw)
                    || cx.store.orders().iter().any(|order| {
                        matches!(order.status, OrderStatus::Canceled | OrderStatus::Closed)
                            && self.account.native_order_id(&order.id, true) == raw
                    });
                let lost_baseline = active.previous_expected_id.as_deref() == Some(raw)
                    && active.expected_id.as_deref() != Some(raw);
                (!terminal && !lost_baseline && !active.sparse_updates.contains(raw)).then_some(row)
            });
        if let Some(mut row) = row {
            let raw = row.order_id.to_string();
            let id = format!("{raw}{}", target.suffix);
            if cx
                .resolve_placement_identity(*receipt, vec![id.clone()])
                .is_ok()
            {
                live.job.ids.push(id);
                row.kind = Str::Borrowed("POSITION_TPSL");
                row.order_status = Str::Borrowed("NEW");
                // Stale snapshots cannot undo the just-proven baseline before the next edit.
                self.account.generations[Axis::Tpsl.index()] += 1;
                cx.store.invalidate_order_snapshots();
                row.side = Str::Borrowed(match target.side {
                    OrderSide::Buy => "BUY",
                    OrderSide::Sell => "SELL",
                });
                let (rows, native) = self.map_orders(cx, &row, true, false);
                let stale: Vec<_> = self
                    .account
                    .native
                    .iter()
                    .filter(|(id, meta)| {
                        meta.raw_id == raw && !rows.iter().any(|row| &row.id == *id)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                cx.store
                    .remove_orders(&stale.iter().map(String::as_str).collect::<Vec<_>>());
                for id in stale {
                    self.account.native.remove(&id);
                }
                for mut row in rows {
                    row.side = target.side;
                    cx.store.upsert_order(row);
                }
                self.remember_full_positions(&native);
                self.account.native.extend(native);
                self.debounce(cx, Axis::Tpsl);
                return self.advance(cx, command);
            }
        }
        self.end(
            cx,
            command,
            error::malformed(
                "Bitunix position TP/SL could not be uniquely identified",
                true,
            ),
        );
    }

    /// A cancellation rebuild or a refused attached edit reconciles its canceled
    /// parent before re-placing the remainder.
    fn replacement_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let command = request.command;
        let Call::ReconcileReplacement {
            parent,
            payload,
            amend,
        } = &request.step.call
        else {
            return;
        };
        let symbol = payload.symbol.as_deref().unwrap_or_default();
        let removed = payload.removed_leg(amend.is_some());
        let mut part_filled = None;
        let mut unstopped = None;
        let result = (|| {
            let unread = |cause: String| (Unplaced::Unread, cause);
            let body = error::response_data(&response, false).map_err(|e| unread(e.message))?;
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct FinalOrder<'a> {
                #[serde(borrow)]
                order_id: Str<'a>,
                #[serde(borrow)]
                symbol: Str<'a>,
                #[serde(borrow, alias = "orderStatus")]
                status: Str<'a>,
                qty: crate::wire::StrictNum,
                trade_qty: crate::wire::StrictNum,
            }
            let row: FinalOrder<'_> =
                serde_json::from_str(body).map_err(|e| unread(e.to_string()))?;
            if row.order_id != parent.as_str() || row.symbol != symbol {
                return Err(unread("The read answered for another order".into()));
            }
            let status = row.status.to_ascii_uppercase();
            match status.as_str() {
                // Live 2026-12-24: an entry cancelled after a partial fill.
                "CANCELED" | "CANCELLED" | "PART_FILLED_CANCELED" => {}
                "FILLED" => return Err((Unplaced::Filled, status)),
                "SYSTEM_CANCELED" | "EXPIRED" | "REJECTED" | "FAILED" => {
                    return Err((Unplaced::Ended, status));
                }
                "INIT" | "NEW" | "NEW_" | "PART_FILLED" => {
                    return Err((Unplaced::Working, status));
                }
                _ => return Err(unread(format!("Unknown order status {status}"))),
            }
            let m = (cx.store.market(&row.symbol))
                .ok_or_else(|| unread("Bitunix market missing".into()))?;
            if row.qty.0 <= 0.0
                || row.trade_qty.0 < 0.0
                || row.trade_qty.0 > row.qty.0
                || self
                    .account
                    .filled
                    .get(parent)
                    .is_some_and(|filled| row.trade_qty.0 < *filled)
            {
                return Err(unread("The filled total is stale or invalid".into()));
            }
            let remaining = unfilled(row.qty.0, row.trade_qty.0, m.precision.amount);
            if !remaining.is_finite() {
                return Err(unread("The unfilled rest is invalid".into()));
            }
            let left = num::decimal_subtract(row.qty.0, row.trade_qty.0);
            if left <= 0.0 {
                return Err((Unplaced::Filled, status));
            }
            let minimum = (self.minima.get(&*row.symbol).copied())
                .unwrap_or(m.limits.amount.min)
                .max(m.precision.amount);
            if remaining < minimum {
                return Err((
                    Unplaced::TooSmall {
                        filled: row.trade_qty.0,
                        qty: row.qty.0,
                        left,
                        minimum,
                    },
                    status,
                ));
            }
            if row.trade_qty.0 > 0.0 {
                part_filled = Some(payload.filled_part(row.trade_qty.0, row.qty.0, removed));
            } else if removed.is_some() && payload.had.0.is_some() && payload.sl_price.is_none() {
                unstopped = payload.symbol.clone();
            }
            let mut p = (**payload).clone();
            p.qty = Some(num::format(remaining));
            Ok(Some(Step {
                protection: None,
                path: PLACE,
                body: text(&p),
                call: match amend {
                    Some((id, leg)) => Call::Amend {
                        id: id.clone(),
                        parent: parent.clone(),
                        leg: *leg,
                        fallback: None,
                    },
                    None => Call::Place {
                        clients: p.client_id.into_iter().collect(),
                        batch: false,
                    },
                },
                delay: 0.0,
            }))
        })();
        let result = result.map_err(|(why, cause)| {
            unplaced_cause(cx, &cause);
            why.error(payload, removed)
        });
        // Said even if placing the rest then fails: the filled part is on the position either way.
        if let Some(message) = part_filled {
            cx.notice(
                safe_cex_engine::log::Level::Warn,
                safe_cex_engine::log::code::ORDER_PARTIALLY_FILLED,
                message,
            );
        }
        let Some(live) = self.trading.live.get_mut(&command) else {
            return;
        };
        live.current = Some((request.slot, request.context));
        live.job.unstopped = unstopped;
        match result {
            Ok(replacement) => {
                if let Some(step) = replacement {
                    live.replacing = payload.symbol.clone();
                    live.job.steps.push_front(step);
                    self.remember_legs(payload);
                }
                self.advance(cx, command);
            }
            Err(error) => self.end(cx, command, error),
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NullProtectionAck {
    #[serde(rename = "orderId")]
    _order_id: (),
    #[serde(rename = "clientId")]
    _client_id: (),
}

#[derive(Deserialize)]
struct NumericSuccess {
    code: u8,
}

struct PositionWrite {
    position_id: String,
    symbol: String,
    sparse_updates: HashSet<String>,
    expected_id: Option<String>,
    previous_expected_id: Option<String>,
    overlap: bool,
    private_conflict: bool,
    awaiting_readback: bool,
    witness: Option<ProtectionWitness>,
}

#[derive(PartialEq)]
struct ProtectionWitness {
    id: String,
    created: bool,
    symbol: String,
    side: String,
    tp: Option<f64>,
    sl: Option<f64>,
    tp_stop: String,
    sl_stop: String,
}

struct PositionProtection {
    symbol: String,
    position_id: String,
    tp: Option<(f64, &'static str)>,
    sl: Option<(f64, &'static str)>,
    side: OrderSide,
    original_id: Option<String>,
    baseline_id: Option<String>,
    suffix: String,
    already_matched: bool,
}

fn stop_value(value: StopTriggerType) -> &'static str {
    stop(Some(value))
}

impl PositionProtection {
    fn from_payload(payload: &Payload, original: Option<(&str, &str)>) -> Option<Box<Self>> {
        let leg = |price: Option<&str>, trigger: Option<&'static str>| {
            Some((price?.parse().ok()?, trigger?))
        };
        Some(Box::new(Self {
            symbol: payload.symbol.clone()?,
            position_id: payload.position_id.clone()?,
            tp: leg(payload.tp_price.as_deref(), payload.tp_stop_type),
            sl: leg(payload.sl_price.as_deref(), payload.sl_stop_type),
            side: payload.closing_side?,
            original_id: original.map(|(raw, _)| raw.to_owned()),
            baseline_id: None,
            suffix: original
                .and_then(|(raw, id)| id.strip_prefix(raw))
                .unwrap_or_default()
                .to_owned(),
            already_matched: false,
        }))
    }

    fn expected_id(&self) -> Option<&str> {
        self.original_id.as_deref().or(self.baseline_id.as_deref())
    }

    fn matches_triggers(
        &self,
        tp: Option<f64>,
        tp_stop: &str,
        sl: Option<f64>,
        sl_stop: &str,
    ) -> bool {
        let leg = |wanted: Option<(f64, &str)>, actual: Option<f64>, trigger: &str| match wanted {
            Some((price, stop)) => {
                let trigger = if trigger.eq_ignore_ascii_case("Last") {
                    "LAST_PRICE"
                } else if trigger.eq_ignore_ascii_case("Mark") {
                    "MARK_PRICE"
                } else {
                    trigger
                };
                actual == Some(price) && stop.eq_ignore_ascii_case(trigger)
            }
            None => actual.is_none(),
        };
        leg(self.tp, tp, tp_stop) && leg(self.sl, sl, sl_stop)
    }

    fn unique_row<'a>(
        &self,
        body: &'a str,
        witness: Option<&ProtectionWitness>,
    ) -> Option<crate::wire::OrderRow<'a>> {
        if self.already_matched {
            return None;
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct PendingProtection<'a> {
            #[serde(flatten, borrow)]
            row: crate::wire::OrderRow<'a>,
            qty: Option<crate::wire::StrictNum>,
            tp_qty: Option<crate::wire::StrictNum>,
            sl_qty: Option<crate::wire::StrictNum>,
        }
        let mut rows: Vec<PendingProtection<'_>> = serde_json::from_str(body).ok()?;
        if rows.len() >= 100 {
            return None;
        }
        let side = if self.side == OrderSide::Buy {
            "BUY"
        } else {
            "SELL"
        };
        let mut matches = rows.iter().enumerate().filter(|(_, candidate)| {
            let row = &candidate.row;
            let explicit = row.kind.eq_ignore_ascii_case("POSITION_TPSL")
                && row.side.eq_ignore_ascii_case(side)
                && (row.order_status.eq_ignore_ascii_case("NEW")
                    || row.order_status.eq_ignore_ascii_case("OPEN"))
                && [&candidate.qty, &candidate.tp_qty, &candidate.sl_qty]
                    .into_iter()
                    .all(|qty| qty.as_ref().is_none_or(|qty| qty.0 == 0.0));
            let agrees_with_private = witness.is_none_or(|witness| {
                witness.id == row.order_id.as_ref()
                    && witness.symbol == self.symbol
                    && witness.side == side
                    && if witness.created {
                        self.expected_id().is_none()
                    } else {
                        self.baseline_id.as_deref() == Some(witness.id.as_str())
                    }
                    && self.matches_triggers(
                        witness.tp,
                        &witness.tp_stop,
                        witness.sl,
                        // The push omits only a lone stop's MARK trigger; the list row must state it (TEAL-1144).
                        if witness.tp.is_none() && witness.sl_stop.is_empty() {
                            "MARK_PRICE"
                        } else {
                            &witness.sl_stop
                        },
                    )
            });
            let corroborated = witness.is_some()
                && row.kind.is_empty()
                && (row.side.is_empty() || row.side.eq_ignore_ascii_case(side))
                && (row.order_status.is_empty() || row.order_status.eq_ignore_ascii_case("NEW"));
            row.symbol == self.symbol.as_str()
                && row.position_id == self.position_id.as_str()
                && !row.order_id.trim().is_empty()
                && self.expected_id().is_none_or(|id| row.order_id == id)
                && agrees_with_private
                && (explicit || corroborated)
                && self.matches_triggers(
                    row.tp_price.map(|n| n.0),
                    &row.tp_stop_type,
                    row.sl_price.map(|n| n.0),
                    &row.sl_stop_type,
                )
        });
        let (index, candidate) = matches.next()?;
        if matches.next().is_some()
            || rows.iter().enumerate().any(|(other_index, other)| {
                other_index != index && other.row.order_id == candidate.row.order_id
            })
        {
            return None;
        }
        Some(rows.swap_remove(index).row)
    }
}
fn serial(step: &Step) -> SerialCall {
    let read = step.read();
    SerialCall {
        auth: CallAuth::Preflight,
        operation: if read {
            Operation::Read
        } else {
            Operation::Mutation
        },
        timeout_ms: if matches!(
            step.call,
            Call::ReconcilePositionProtection { .. }
                | Call::ConfirmProtectionCancel { .. }
                | Call::Keep { .. }
        ) {
            5_000
        } else if let Call::ReadLegs { asked, until, .. } = &step.call {
            (until - asked).max(1.0) as u32
        } else {
            CALL_MS
        },
        // A write's one 10007 RefusedResend.
        attempts: if read { 1 } else { 2 },
        pacing: None,
    }
}
fn local_mutation_policy() -> Policy {
    Policy {
        operation: Operation::Mutation,
        credential: None,
        timeout_ms: CALL_MS,
        pacing: None,
        retry: RetryPolicy::Never,
    }
}
/// A row a snapshot dropped may still rest (AGT-394, TEAL-289). Only a placed plain limit
/// or market copy proves its route: its row id is its native id. A placement still creating
/// has a placeholder id; a TP/SL leg needs metadata the copy lacks (AGT-71).
fn routable_lost_order<'s>(store: &'s safe_cex_engine::Store, id: &str) -> Option<&'s Order> {
    store.lost_order(id).filter(|o| {
        matches!(o.kind, OrderType::Limit | OrderType::Market)
            && o.status != OrderStatus::Creating
            && o.parent_id.is_none()
            && !o.id.contains("__")
    })
}
/// The entry whose kept attached leg `id` is. Bitunix derives an attached leg's row as
/// `{entry}__tp`/`{entry}__sl` (a position TP/SL leg has three parts); the copy must be
/// that leg's kind, reduce-only, on its entry's symbol (AGT-71).
fn kept_leg_entry<'s>(store: &safe_cex_engine::Store, id: &'s str) -> Option<&'s str> {
    let copy = store.lost_order(id)?;
    let (entry, leg) = id.split_once("__")?;
    let kind = match leg {
        "tp" => OrderType::TakeProfit,
        "sl" => OrderType::StopLoss,
        _ => return None,
    };
    let parent = store.order(entry).or_else(|| store.lost_order(entry))?;
    (!entry.is_empty()
        && copy.kind == kind
        && copy.reduce_only
        && copy.parent_id.is_none()
        && copy.symbol == parent.symbol
        && matches!(parent.kind, OrderType::Limit | OrderType::Market))
    .then_some(entry)
}
/// The kept attached legs that end with `entry`'s native cancel.
fn kept_legs(store: &safe_cex_engine::Store, entry: &str) -> Vec<String> {
    ["tp", "sl"]
        .map(|leg| format!("{entry}__{leg}"))
        .into_iter()
        .filter(|id| kept_leg_entry(store, id) == Some(entry))
        .collect()
}
/// Why a write that would place an unproven TP/SL's leg again is refused unsent. An edit's own
/// push names the order's type, so moving a leg settles it.
fn unproven_whole(symbol: &str) -> String {
    format!(
        "Bitunix doesn’t say whether your {symbol} TP/SL covers the whole position, so nothing was changed. Move its stop or take profit and try again, or cancel both."
    )
}
/// Why a cancel of `id` with no row or routable kept copy is refused unsent.
fn unreconciled_cancel(store: &safe_cex_engine::Store, id: &str) -> String {
    if store.loaded().orders {
        format!(
            "Order {id} isn’t among your open orders, so it wasn’t cancelled. Check Open Orders."
        )
    } else {
        format!(
            "Open orders are still loading, so order {id} wasn’t cancelled. Try again in a moment."
        )
    }
}
/// Before anything is sent: only the position can drop a leg of what already filled.
fn part_filled_leg(parent: &Order, kind: OrderType) -> String {
    format!(
        "{} of {} of your {} order has filled, so its {} was not cancelled. Bitunix puts it on the position once the order finishes or is cancelled. Cancel it on the position then.",
        num::format(parent.filled),
        num::format(parent.amount),
        parent.symbol,
        if kind == OrderType::TakeProfit {
            "take profit"
        } else {
            "stop loss"
        }
    )
}
const BOTH_LEGS: &str = "stop loss and take profit";
/// "was" or "were", "is" or "are": after one leg's name, or both.
fn verb(leg: &str, one: &'static str, both: &'static str) -> &'static str {
    if leg == BOTH_LEGS { both } else { one }
}
impl Payload {
    /// What a cancel took off the entry placed again; none for an edit.
    fn removed_leg(&self, edit: bool) -> Option<&'static str> {
        let sl = self.had.0.is_some() && self.sl_price.is_none();
        let tp = self.had.1.is_some() && self.tp_price.is_none();
        match (edit, sl, tp) {
            (true, ..) => None,
            (false, true, true) => Some(BOTH_LEGS),
            (false, false, true) => Some("take profit"),
            (false, _, false) => Some("stop loss"),
        }
    }
    /// The stop loss and take profit Bitunix put on the filled part (live 2026-12-24).
    fn old_legs(&self) -> String {
        [("stop loss", self.had.0), ("take profit", self.had.1)]
            .into_iter()
            .filter_map(|(leg, price)| Some(format!("{leg} at {}", num::format(price?))))
            .collect::<Vec<_>>()
            .join(" and ")
    }
    fn filled_part(&self, filled: f64, qty: f64, removed: Option<&str>) -> String {
        let (filled, qty) = (num::format(filled), num::format(qty));
        let symbol = self.symbol.as_deref().unwrap_or_default();
        let old = self.old_legs();
        match removed {
            None => format!(
                "{filled} of {qty} of your {symbol} order had filled before this edit. That part keeps its old {old}; the edit covers only the rest. Check your position."
            ),
            Some(leg) => format!(
                "{filled} of {qty} of your {symbol} order had filled before its {leg} {} cancelled. That part still has its {old}; only the rest goes without the {leg}. Check your position.",
                verb(leg, "was", "were")
            ),
        }
    }
}
/// Why the rest of an entry cancelled for an edit, or to drop a leg, was not placed again.
enum Unplaced {
    /// It filled first: any TP/SL it had went live at the old prices.
    Filled,
    /// What had not filled is under the smallest order Bitunix takes.
    TooSmall {
        filled: f64,
        qty: f64,
        left: f64,
        minimum: f64,
    },
    /// Its cancel is not final yet.
    Working,
    /// Bitunix ended it, not our cancel.
    Ended,
    /// How much of it filled is not known.
    Unread,
}
impl Unplaced {
    fn error(self, entry: &Payload, removed: Option<&str>) -> VenueError {
        let symbol = entry.symbol.as_deref().unwrap_or_default();
        let mut error = VenueError::new(match (self, removed) {
            (Self::Filled, None) => format!(
                "Your {symbol} order filled before its edit; the edit was not applied. Any stop loss or take profit it had stays at its old price. Check your position."
            ),
            (Self::Filled, Some(leg)) => format!(
                "Your {symbol} order filled before its {leg} {} cancelled, so the {leg} {} still active. Check your position.",
                verb(leg, "was", "were"),
                verb(leg, "is", "are")
            ),
            (
                Self::TooSmall {
                    filled,
                    qty,
                    left,
                    minimum,
                },
                removed,
            ) => format!(
                "{} of {} of your {symbol} order had filled before {}. The remaining {} was not placed again because Bitunix’s smallest order is {}. The filled part {} {}. Check your position.",
                num::format(filled),
                num::format(qty),
                removed.map_or("this edit".into(), |leg| format!(
                    "its {leg} {} cancelled",
                    verb(leg, "was", "were")
                )),
                num::format(left),
                num::format(minimum),
                if removed.is_none() {
                    "keeps its old"
                } else {
                    "still has its"
                },
                entry.old_legs()
            ),
            (Self::Working, None) => format!(
                "Bitunix hasn’t finished cancelling your {symbol} order for this edit, so the edit was not applied and nothing was placed. The order may still be open. Check your open orders and position before trying again."
            ),
            (Self::Working, Some(leg)) => format!(
                "Bitunix hasn’t finished cancelling your {symbol} order to remove its {leg}, so nothing was placed. The order may still be open. Check your open orders and position before trying again."
            ),
            (Self::Ended, None) => format!(
                "Bitunix ended your {symbol} order before its edit, so the edit was not applied and nothing was placed again. Check your position before trying again."
            ),
            (Self::Ended, Some(leg)) => format!(
                "Bitunix ended your {symbol} order before its {leg} {} cancelled, so nothing was placed again. Check your position before trying again.",
                verb(leg, "was", "were")
            ),
            (Self::Unread, None) => format!(
                "Bitunix didn’t confirm how much of your {symbol} order filled before it was cancelled for this edit, so the rest was not placed again. Check your open orders and position before trying again."
            ),
            (Self::Unread, Some(leg)) => format!(
                "Bitunix didn’t confirm how much of your {symbol} order filled before it was cancelled to remove its {leg}, so the rest was not placed again. Check your open orders and position before trying again."
            ),
        });
        // The cancel landed, so these words describe it better than the first leg's refusal.
        error.presents = true;
        error
    }
}
/// Diagnostics only: the cause can be parser text.
fn legs_unread() -> VenueError {
    error::not_sent(
        "Bitunix hasn’t confirmed this order’s stop loss and take profit yet, so it wasn’t changed. Try again in a moment.",
        ErrorKind::Network,
    )
}
fn unplaced_cause(cx: &mut Cx<'_, Pending>, cause: &str) {
    cx.notice(
        safe_cex_engine::log::Level::Debug,
        safe_cex_engine::log::code::REQUEST_FAILED,
        format!("Bitunix cancelled entry was not placed again: {cause}"),
    );
}
/// What had not filled, down to a whole size step: never more than was asked for.
fn unfilled(qty: f64, filled: f64, step: f64) -> f64 {
    let rest = num::decimal_subtract(qty, filled);
    let near = num::adjust(rest, step);
    if near > rest {
        num::adjust(near - step, step)
    } else {
        near
    }
}

fn append_protection(
    p: &mut Payload,
    tp: bool,
    price: f64,
    trigger: Option<StopTriggerType>,
    execution: (&str, f64),
    qty: Option<f64>,
    with_execution: bool,
) -> Result<(), String> {
    let (execution, limit) = execution;
    let execution = if execution.is_empty() {
        "MARKET"
    } else {
        execution
    };
    if !matches!(execution, "MARKET" | "LIMIT") {
        return Err("Bitunix protection execution type is not reconciled".into());
    }
    let limit = if with_execution && execution == "LIMIT" {
        Some(num::format(positive(limit, "protection LIMIT price")?))
    } else {
        None
    };
    if tp {
        p.tp_price = Some(num::format(price));
        p.tp_stop_type = Some(stop(trigger));
        p.tp_qty = qty.map(num::format);
        if with_execution {
            p.tp_order_type = Some(execution.into());
            p.tp_order_price = limit;
        }
    } else {
        p.sl_price = Some(num::format(price));
        p.sl_stop_type = Some(stop(trigger));
        p.sl_qty = qty.map(num::format);
        if with_execution {
            p.sl_order_type = Some(execution.into());
            p.sl_order_price = limit;
        }
    }
    Ok(())
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[cfg(test)]
mod split_tests {
    use super::split_quantities;

    #[test]
    fn lots_add_up_and_keep_input_checks_and_the_lot_count_bound() {
        let off_step_maximum = split_quantities(1.9, 0.1, 0.1, 0.95).unwrap();
        assert_eq!(off_step_maximum, [0.6, 0.6, 0.6, 0.1]);
        let awkward = split_quantities(2.0, 0.1, 0.1, 0.95).unwrap();
        assert_eq!(awkward, [0.6, 0.6, 0.6, 0.2]);
        let tenths = split_quantities(1.0, 0.1, 0.1, 0.3).unwrap();
        assert_eq!(tenths, [0.3, 0.2, 0.2, 0.2, 0.1]);
        // The remainder of 0.25 is below the minimum, so it joins the other lots.
        assert_eq!(split_quantities(1.25, 0.25, 0.5, 1.0).unwrap(), [0.75, 0.5]);
        let with_remainder = split_quantities(9_999.5, 0.1, 0.1, 1.0).unwrap();
        assert_eq!(with_remainder.len(), 10_001);
        let tenths: f64 = with_remainder.iter().map(|lot| (lot * 10.0).round()).sum();
        assert_eq!(tenths, 99_995.0);
        let exact = split_quantities(10_000.0, 0.1, 0.1, 1.0).unwrap();
        assert_eq!(exact, vec![1.0; 10_000]);
        assert_eq!(exact.iter().sum::<f64>(), 10_000.0);
        assert!(split_quantities(10_000.1, 0.1, 0.1, 1.0).is_err());
        assert!(split_quantities(1e16, 1.0, 1.0, 1e16).is_err());
        assert!(split_quantities(1.0, 0.0, 0.0, 1.0).is_err());
        assert!(split_quantities(1.0, 0.25, 0.0, 0.1).is_err());
    }
}

#[cfg(test)]
mod serial_auth_tests {
    use super::*;

    #[test]
    fn serial_reads_and_writes_keep_the_declared_preflight_credential_policy() {
        let step = |path: &'static str, call: Call| Step {
            protection: None,
            path,
            body: String::new(),
            call,
            delay: 0.0,
        };
        let read = step(
            ORDER_DETAIL,
            Call::ReconcileReplacement {
                parent: "one".into(),
                payload: Box::default(),
                amend: None,
            },
        );
        let write = step(
            "/api/v1/futures/account/change_leverage",
            Call::Leverage {
                symbol: "BTCUSDT".into(),
                value: 5.0,
            },
        );
        for (step, operation, attempts) in [
            (&read, Operation::Read, 1),
            (&write, Operation::Mutation, 2),
        ] {
            let call = serial(step);
            assert_eq!(call.auth, CallAuth::Preflight);
            assert_eq!(call.operation, operation);
            assert_eq!(call.attempts, attempts);
            assert_eq!(call.timeout_ms, CALL_MS);
        }
    }
}

#[cfg(test)]
mod real_ack_tests {
    use super::ack_identity;

    #[test]
    fn real_bitunix_acks_with_null_client_ids_are_accepted() {
        for (raw, id) in [
            (
                r#"{"orderId":"2116901515347927040","clientId":null}"#,
                "2116901515347927040",
            ),
            (
                r#"{"orderId":"6851989027826864077","clientId":null}"#,
                "6851989027826864077",
            ),
            (
                r#"[{"orderId":"5158509051432141703","clientId":null}]"#,
                "5158509051432141703",
            ),
        ] {
            assert_eq!(
                ack_identity(raw, true).unwrap(),
                (Some(id.to_owned()), false)
            );
        }
        assert_eq!(
            ack_identity(r#"{"orderId":null,"clientId":null}"#, true).unwrap(),
            (None, false)
        );
    }
}

// Rule 5 (#3726): preserve current and retained guidance in inner write formatting.
#[cfg(test)]
mod notification_guard_tests {
    use super::*;
    #[test]
    fn guided_inner_write_text_stays_unchanged() {
        for message in [
            "The exchange reply didn’t confirm this change. Check your open orders before trying again.",
            "This change is unknown. Check Open Orders",
        ] {
            assert_eq!(unknown_failure_text(message), message);
        }
    }
    #[test]
    fn unguided_inner_write_text_keeps_one_action() {
        let message = unknown_failure_text("lost write");
        assert!(message.contains("lost write"));
        assert_eq!(message.matches("Check your open orders").count(), 1);
    }
}
