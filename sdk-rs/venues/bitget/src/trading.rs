use crate::account::{clean, first, is_algo, is_hedged, is_preset_child, margin, plan_type};
use crate::gone_order::{Book, Target};
use crate::wire::{Envelope, Identifier, Number, PositionRow, SymbolConfig, UtaSettings};
use crate::{BitgetFutures, Pending, paths, presets, sign};
use edit_check::{EditRead, Edited};
use safe_cex_engine::Level;
use safe_cex_engine::cancel_split::CancelGroup;
use safe_cex_engine::classify::{
    BatchItem, CodeTable, Intent, Key, Native, NativeCode, Row, Verdict, WriteFact,
};
use safe_cex_engine::log::code;
use safe_cex_engine::model::{
    MarginType, Market, Order, OrderExtra, OrderIdentityKind, OrderIdentityReceipt, OrderSide,
    OrderStatus, OrderType, PlaceOrderOpts, PositionMode, PositionSide, StopTriggerType,
    TimeInForce,
};
use safe_cex_engine::request_context::plan::{SerialCall, SerialPolicy, Slot};
use safe_cex_engine::request_context::{
    ConditionOwner, ConditionWait, Context, Credential, HttpOwnerRetirement, Operation, Plan,
    Policy, Preflight, PreflightPolicy, PreflightPurpose, ReconciliationData, ResendGrant,
    RetryPolicy, WriteResult,
};
use safe_cex_engine::setting_holds::SettingKey;
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::ticker_interest::unread;
use safe_cex_engine::write_plan::{
    AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult,
};
use safe_cex_engine::{
    Command, CommandId, CredentialSlot, Cx, ErrorKind, Method, Outcome, Response, VenueError, num,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

mod edit_check;
#[cfg(test)]
#[path = "protective_quote_tests.rs"]
mod protective_quote_tests;

/// Bitget's own cap on one Classic batch cancel.
const CANCEL_BATCH_LIMIT: usize = 50;
/// Each call's own bound; the streamed Plan has no whole-job deadline.
const CALL_MS: u32 = 20_000;
/// An edit waits for this read.
const PRESET_READ_MS: u32 = 2_000;
/// Native wait for Classic/UTA account detection (scoped engine condition wait).
const DETECTION_MS: u32 = 10_000;
const DETECTION: &str = "Bitget account detection did not complete";
const UNKNOWN_TEXT: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";

fn unproven_cancel_text(message: String) -> String {
    if message.contains("Check your open orders")
        || message.contains("Check Open Orders")
        || message.contains("check Open Orders")
    {
        return message;
    }
    format!("{message}. This change wasn’t confirmed. Check your open orders before trying again.")
}

/// Bitget's native write codes: 40009 earns the one fresh resend; 40010, 40725,
/// 45001 and the system, upgrade, busy and timeout codes prove nothing; the read side's key refusals keep their auth kind
/// (pinned by account::write_and_read_key_refusals_agree), and any other code is
/// a pre-execution refusal.
pub(crate) const CODES: CodeTable = CodeTable {
    rows: &[
        // 22002: Classic: no position to close.
        // https://www.bitget.com/legacy-docs/classic/affiliate/error-code/restapi
        Row {
            key: Key::Int(22002),
            verdict: Verdict::RefusedCause(safe_cex_engine::ErrorCause::ReduceOnlyNoPosition),
            only: None,
        },
        // 31008: Classic: no position for TP/SL.
        // https://www.bitget.com/legacy-docs/classic/affiliate/error-code/restapi
        Row {
            key: Key::Int(31008),
            verdict: Verdict::RefusedCause(safe_cex_engine::ErrorCause::ReduceOnlyNoPosition),
            only: None,
        },
        // 25227: UTA: no position available to close.
        // https://www.bitget.com/docs/uta/error-code/restapi
        Row {
            key: Key::Int(25227),
            verdict: Verdict::RefusedCause(safe_cex_engine::ErrorCause::ReduceOnlyNoPosition),
            only: None,
        },
        // 25601: UTA: no position for TP/SL.
        // https://www.bitget.com/docs/uta/error-code/restapi
        Row {
            key: Key::Int(25601),
            verdict: Verdict::RefusedCause(safe_cex_engine::ErrorCause::ReduceOnlyNoPosition),
            only: None,
        },
        Row {
            key: Key::Int(429),
            verdict: Verdict::Unknown(Some(ErrorKind::RateLimited)),
            only: None,
        },
        Row {
            key: Key::Int(25000),
            verdict: Verdict::Unknown(Some(ErrorKind::VenueUnavailable)),
            only: None,
        },
        Row {
            key: Key::Int(25001),
            verdict: Verdict::Unknown(Some(ErrorKind::Timeout)),
            only: None,
        },
        Row {
            key: Key::Int(40009),
            verdict: Verdict::RefusedResend(ErrorKind::AuthInvalid),
            only: None,
        },
        // UTA trailing stop refused, seen on one key; whether it is venue-wide is unconfirmed.
        refused(400172, ErrorKind::Rejected),
        refused(40001, ErrorKind::AuthInvalid),
        refused(40006, ErrorKind::AuthInvalid),
        refused(40011, ErrorKind::AuthInvalid),
        refused(40012, ErrorKind::AuthInvalid),
        refused(40037, ErrorKind::AuthInvalid),
        refused(40099, ErrorKind::AuthInvalid),
        refused(40014, ErrorKind::AuthPermission),
        refused(40018, ErrorKind::AuthPermission),
        // Balance and margin refusals (cross-checked against ccxt's Bitget map).
        refused(40711, ErrorKind::InsufficientBalance),
        refused(40712, ErrorKind::InsufficientBalance),
        refused(40762, ErrorKind::InsufficientBalance),
        refused(43012, ErrorKind::InsufficientBalance),
        // Order rules the order itself broke: unknown symbol or parameter value,
        // parameter verification (including the six-digit 400171), wrong quantity
        // or price, size precision, minimum and maximum order value, and a stop
        // price on the wrong side of the mark.
        refused(40034, ErrorKind::InvalidInput),
        refused(400171, ErrorKind::InvalidInput),
        refused(40108, ErrorKind::InvalidInput),
        refused(40706, ErrorKind::InvalidInput),
        refused(40808, ErrorKind::InvalidInput),
        refused(40917, ErrorKind::InvalidInput),
        refused(43011, ErrorKind::InvalidInput),
        refused(45110, ErrorKind::InvalidInput),
        refused(45113, ErrorKind::InvalidInput),
        refused(45122, ErrorKind::InvalidInput),
        // "Not enough position is available": a reduce-only size above the
        // position, refused at any price until the position changes. No capture
        // has carried 40757 yet, so the text names it under any code or none.
        refused(40757, ErrorKind::InvalidInput),
        Row {
            key: Key::Phrase("Not enough position is available"),
            verdict: Verdict::Refused(ErrorKind::InvalidInput),
            only: None,
        },
        Row {
            key: Key::Int(40010),
            verdict: Verdict::Unknown(None),
            only: None,
        },
        Row {
            key: Key::Int(40015),
            verdict: Verdict::Unknown(Some(ErrorKind::VenueUnavailable)),
            only: None,
        },
        Row {
            key: Key::Int(40200),
            verdict: Verdict::Unknown(Some(ErrorKind::VenueUnavailable)),
            only: None,
        },
        Row {
            key: Key::Int(40604),
            verdict: Verdict::Unknown(Some(ErrorKind::VenueUnavailable)),
            only: None,
        },
        Row {
            key: Key::Int(50008),
            verdict: Verdict::Unknown(Some(ErrorKind::Timeout)),
            only: None,
        },
        Row {
            key: Key::Int(40725),
            verdict: Verdict::Unknown(None),
            only: None,
        },
        Row {
            key: Key::Int(45001),
            verdict: Verdict::Unknown(None),
            only: None,
        },
    ],
    success: &[Key::Int(0)],
    unlisted: Verdict::Refused(ErrorKind::Rejected),
    status: &[
        (401, Verdict::Refused(ErrorKind::AuthInvalid)),
        (403, Verdict::Refused(ErrorKind::AuthPermission)),
        (429, Verdict::Unknown(Some(ErrorKind::RateLimited))),
    ],
};

const fn refused(code: i64, kind: ErrorKind) -> Row {
    Row {
        key: Key::Int(code),
        verdict: Verdict::Refused(kind),
        only: None,
    }
}

#[derive(Default)]
pub struct Trading {
    pub(crate) gone: crate::gone_order::GoneTargets,
    /// minTradeUSDT by symbol. Market limits carry no value minimum.
    pub(crate) min_order_value: HashMap<String, f64>,
    /// Published `buyLimitPriceRatio`/`sellLimitPriceRatio` by symbol; zero is unpublished.
    pub(crate) price_limits: HashMap<String, (f64, f64)>,
    acknowledged: HashMap<String, (String, Planned)>,
    /// Whole-position TP/SL accepted moments ago, whose rows may not have streamed yet, by
    /// symbol and `posSide`. This state belongs to one account.
    whole_placed: HashMap<(String, &'static str), WholePlaced>,
    /// Commands behind the active job, each a Preflight parked with no I/O.
    queue: VecDeque<Queued>,
    active: Option<Job>,
    metadata_at: HashMap<String, f64>,
    references: HashMap<String, crate::protective::Quote>,
    /// A released write whose Plan the engine sealed itself (unproven status):
    /// restore and reconcile at the next callback that holds Cx.
    retired_write: Option<(Planned, bool)>,
    /// That command's refused stop, told at the same callback.
    retired_gap: Option<(String, StopCover)>,
    /// Halves of a TP/SL pair whose own cancel got no answer, until when. Cancelling the other half
    /// meanwhile ends the order: resending this one could put it back.
    unanswered_legs: HashMap<String, f64>,
}

struct WholePlaced {
    id: String,
    payload: Payload,
    at: f64,
    /// Bitget's clock on the answer; a row updated after it is newer than the placement.
    answered: f64,
    /// Its own row or a newer one has streamed, so every later row is newer too.
    listed: bool,
}

impl WholePlaced {
    /// Takes the legs a streamed row shows, unless it is from before the placement.
    /// False when a leg's execution price is unknown, so only the row can speak for it.
    fn follow(&mut self, rows: &[Order]) -> bool {
        let mut shown = self.payload.clone();
        shown.forget_leg(OrderType::StopLoss);
        shown.forget_leg(OrderType::TakeProfit);
        for row in rows {
            if strategy_leg(&mut shown, row).is_err() {
                return false;
            }
        }
        self.listed |= shown.legs() == self.payload.legs()
            || rows.iter().any(|row| row.last_update > self.answered);
        if self.listed {
            self.payload = shown;
        }
        true
    }
}

struct Queued {
    preflight: Preflight,
    intent: Command,
    /// Detection expired while queued: fail NotSent in its ready custody.
    detection_failed: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Condition {
    Detection,
    Positions,
}
impl Condition {
    fn unmet(self) -> &'static str {
        match self {
            Self::Detection => DETECTION,
            Self::Positions => "Bitget position snapshot did not complete",
        }
    }
}

enum Parked {
    Preflight(Condition),
    Plan(ConditionWait, Condition),
}

struct Job {
    id: CommandId,
    /// Each order this cancel named, as a batch answer that failed over some of them says.
    cancel_rows: Vec<ElementResult>,
    preflight: Preflight,
    plan: Option<Plan>,
    parked: Option<Parked>,
    /// A read retry armed on the Plan's own timer.
    retry: Option<Request>,
    /// The write call in flight, kept for an engine-sealed retirement.
    live: Option<Planned>,
    /// Released transport uncertainty is reported by the engine's seal hook.
    engine_unknown_event: bool,
    telemetry_request: Option<safe_cex_engine::RequestId>,
    /// An answered plan cancel whose plan the confirming read must prove gone.
    plan_cancel_ack: Option<(safe_cex_engine::RequestId, u16)>,
    /// The current cancel-plan answer is exactly empty success and failure lists.
    empty_plan_ack: bool,
    /// '; <note>' appended to the projected failure (a failed protection rollback).
    note: Option<String>,
    intent: Command,
    original: Option<Order>,
    metadata: VecDeque<String>,
    waiting_positions: bool,
    positions_checked: bool,
    /// A Classic TP/SL amend already read its plan row for the execution price.
    execution_checked: bool,
    /// Entries whose presets this command read, so each is asked for once.
    presets_read: Vec<String>,
    /// The accepted edit whose stops are not settled yet.
    edited: Option<Box<Edited>>,
    /// When Bitget took that edit, by its own clock.
    edit_taken: Option<f64>,
    planned: bool,
    calls: VecDeque<Planned>,
    fallback: Option<VecDeque<Planned>>,
    rollback: Option<Planned>,
    error: Option<VenueError>,
    /// Failures this job went on past, in order, reported together when it ends.
    failures: Vec<VenueError>,
    /// The entries are done: each stop and resting close still queued stands alone.
    past_entries: bool,
    /// A stop Bitget refused, until its smaller second send is accepted: symbol and size.
    gap: Option<(String, StopCover)>,
    ids: Vec<String>,
    /// Strategies the stream ended while the current call was out.
    ended: Vec<String>,
    /// A write took effect, so a later failure cannot mean nothing happened.
    effective: bool,
    /// The symbol of a stop this amend cancels before replacing it.
    replaces_stop: Option<(String, OrderSide, OrderType)>,
    /// The symbol of a plain order this job cancels before placing its replacement.
    replaces_order: Option<String>,
    guard: Option<crate::protective::Guard>,
    /// Native ids this job already proved cancelled, or a symbol cancel's unnamed kept
    /// copies: a later per-order "does not exist" for one says it is done (TEAL-292).
    settled_if_absent: HashSet<String>,
    /// Those of them no answer has ended yet: "does not exist" does not say how they did.
    kept_unnamed: HashSet<String>,
    /// Why each named order a cancel left in place stayed, for the command's result.
    stayed: Vec<String>,
    /// Bitget refused one of them: the rest are still tried, then the command fails.
    cancel_refused: bool,
}

pub struct Request {
    command: CommandId,
    slot: Slot,
    context: Context,
    call: Planned,
    method: Method,
    path: String,
    body: Option<String>,
    stream_revision: u64,
    signature_retry: bool,
    read_retries: u8,
}

/// One call as native would send it: exact method, path and body.
struct Outgoing {
    call: Planned,
    method: Method,
    path: String,
    body: Option<String>,
}

enum Step {
    Wait(Condition),
    Call(Box<Outgoing>),
    Fail(VenueError),
    Finish,
}

/// Where the active job is driven from: Preflight custody (entry or ready),
/// the current call's DATA, or a Plan-ready callback holding the next slot.
enum At<'a> {
    Entry,
    Data(&'a Slot, &'a Context),
    Ready(Slot),
}

/// The legs a cancel names without their entry: the calls removing them, and why others stay.
struct PresetClears<'a> {
    calls: Vec<Planned>,
    legs: HashSet<&'a str>,
    stayed: Vec<String>,
}

/// What a write's native answer proves, for its journal fact.
enum Answer {
    Accepted(Vec<String>),
    Batch {
        expected: usize,
        accepted: Vec<String>,
        failures: Vec<(Option<i64>, String)>,
    },
    Unproven,
    Coded,
}

#[derive(Clone)]
struct Planned {
    path: &'static str,
    payload: Payload,
    effect: Effect,
}

#[derive(Clone)]
enum Effect {
    Metadata(String),
    ProtectiveQuote(String),
    /// Before a trailing stop is measured from a price nothing streams.
    PriceRead(String),
    ProtectiveAmend {
        sources: Vec<Order>,
        updated: Vec<Order>,
        /// Preset legs the accepted amend removed from their entry.
        cleared: Vec<String>,
    },
    ResolveAmend {
        id: String,
        price: f64,
        amount: f64,
        client: String,
        presets: Vec<Order>,
    },
    /// After a UTA stop edit that changed price and size together: Bitget accepts it
    /// on a whole-position stop but keeps that stop's own size.
    ConfirmStopSize {
        id: String,
        updated: Vec<Order>,
    },
    Place {
        expected: usize,
    },
    Cancel {
        orders: Vec<Order>,
        idempotent_missing: bool,
    },
    /// Before a Classic TP/SL amend with no recorded execution price: its plan row.
    ExecutionRead(Box<Order>),
    /// An entry's own row of the open-orders list, before a change that depends on its presets.
    PresetRead(Box<Order>),
    /// After an edit of a classic entry: does the new order still carry its stops?
    EditCheck {
        read: EditRead,
        id: String,
        symbol: String,
    },
    /// After Bitget refused to take one leg off a pair larger than the position (25157): that position's
    /// size, which `edit` then carries. Read from Bitget, as a stale one would leave the rest uncovered.
    HeldSize {
        edit: Box<Planned>,
        refusal: Box<VenueError>,
    },
    /// After an empty cancel-plan acknowledgement: does Bitget still list the plan?
    ConfirmPlanGone {
        order: Box<Order>,
        plan_type: &'static str,
        unproven: String,
    },
    Amend {
        id: String,
        price: f64,
        amount: f64,
        client: String,
        /// The fill the fallback replacement was sized from.
        filled: f64,
        presets: Vec<Order>,
    },
    Leverage {
        symbol: String,
        leverage: f64,
        side: Option<PositionSide>,
    },
    Margin {
        symbol: String,
        margin: MarginType,
    },
    Mode(bool),
}

#[derive(Clone, Serialize)]
#[serde(untagged)]
enum Leverage {
    Text(String),
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CancelId {
    order_id: String,
}

/// How a stop sent together with other orders was sized, in order units.
#[derive(Clone, Copy)]
struct StopCover {
    side: OrderSide,
    is_take_profit: bool,
    requested: f64,
    lot: f64,
    /// The position this stop can close without the entries sent with it.
    held: f64,
    entries: f64,
    /// This is the second, smaller send.
    retried: bool,
}

impl StopCover {
    fn fit(&self, cap: f64) -> f64 {
        self.requested.min(floor_lot(cap, self.lot))
    }
    /// The size covering the position and its entries; `None` under one lot.
    fn full(&self) -> Option<f64> {
        Some(self.fit(self.held + self.entries)).filter(|size| *size > 0.0 && *size >= self.lot)
    }
    /// The size to send once more after Bitget refused one raised for an unfilled entry.
    fn smaller(&self) -> Option<f64> {
        let size = self.fit(self.held);
        (!self.retried && size > 0.0 && size >= self.lot && self.full()? > size).then_some(size)
    }
}

/// One plain order of a batch, as the stops sent with it see it.
#[derive(Clone, Copy)]
struct Part {
    side: OrderSide,
    reducing: bool,
    amount: f64,
}

impl Part {
    fn closes(&self, stop: OrderSide, hedged: bool) -> bool {
        self.side == stop && (self.reducing || !hedged)
    }
    fn opens(&self, stop: OrderSide) -> bool {
        self.side != stop && !self.reducing
    }
}

/// The most legs behind a stop that may go on after an unknown answer: the engine allows 120
/// sends, and a leg may take three (a re-signed attempt, a smaller stop).
const INDEPENDENT_LEGS: usize = 39;

/// A closing order that rests is sent after the stop on its side: Bitget takes it off what a
/// later stop may cover, but leaves an earlier stop at its full size.
fn rests_after_stop(order: &PlaceOrderOpts, orders: &[PlaceOrderOpts], hedged: bool) -> bool {
    order.kind == OrderType::Limit
        && !matches!(
            order.time_in_force,
            Some(TimeInForce::ImmediateOrCancel | TimeInForce::FillOrKill)
        )
        && orders.iter().any(|stop| {
            matches!(stop.kind, OrderType::StopLoss | OrderType::TakeProfit)
                && stop.amount > 0.0
                && stop.symbol == order.symbol
                && order.side == stop.side
                && (reduces(order) || !hedged)
        })
}

fn reduces(order: &PlaceOrderOpts) -> bool {
    order.reduce_only == Some(true) || order.close == Some(true)
}

// Native request fields; variants are selected by the planned endpoint.
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Payload {
    /// Local diagnostic custody only; never part of signed native bytes.
    #[serde(skip)]
    close_diagnostic: Option<crate::telemetry::CloseRequest>,
    /// Set when the other leg was copied from a row that may not be whole-position.
    #[serde(skip)]
    copied_from: Option<(String, OrderType)>,
    /// The whole-position TP/SL this places, whose other leg is read again up to its release.
    #[serde(skip)]
    whole: Option<Box<PlaceOrderOpts>>,
    /// Set on a sized stop whose size the orders sent with it changed.
    #[serde(skip)]
    cover: Option<StopCover>,
    /// What this plain order does to a stop sent with it.
    #[serde(skip)]
    part: Option<Part>,
    #[serde(skip_serializing_if = "Option::is_none")]
    long_leverage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    short_leverage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trailing_stop_params: Option<Vec<TrailingParams>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_callback_ratio: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    product_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    margin_coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    margin_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_oid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_client_oid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    qty: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    side: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trade_side: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hold_side: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pos_side: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    force: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_in_force: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reduce_only: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    execute_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    range_rate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    callback_ratio: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tpsl_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    take_profit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_loss: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_trigger_by: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_trigger_by: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_order_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_order_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_limit_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_limit_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_preset_stop_surplus_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_preset_stop_loss_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preset_stop_surplus_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preset_stop_loss_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    leverage: Option<Leverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pos_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hold_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_list: Option<Vec<Payload>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_id_list: Option<Vec<CancelId>>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "type")]
    kind: Option<&'static str>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TrailingParams {
    activation_price: String,
    activation_type: &'static str,
    trail_type: &'static str,
    trail_variance: String,
    pre_order_type: &'static str,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReplyData<'a> {
    #[serde(default, borrow)]
    order_id: Identifier<'a>,
    #[serde(default, borrow)]
    client_oid: Identifier<'a>,
    #[serde(default, borrow)]
    success_list: Vec<ReplyItem<'a>>,
    #[serde(default)]
    failure_list: Vec<Failure>,
    /// UTA cancel-symbol-order answers one result per order here, each with its own code.
    #[serde(default)]
    list: Vec<ListResult>,
    #[serde(default, alias = "state", alias = "orderStatus")]
    status: String,
    #[serde(default, alias = "filledQty", alias = "cumExecQty")]
    base_volume: Number,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplyItem<'a> {
    #[serde(default, borrow)]
    order_id: Identifier<'a>,
    #[serde(default, borrow)]
    client_oid: Option<ReplyClientId<'a>>,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum ReplyClientId<'a> {
    Known(#[serde(borrow)] Identifier<'a>),
    Invalid(serde::de::IgnoredAny),
}
#[derive(Deserialize)]
struct ListResult {
    #[serde(default, rename = "orderId")]
    order_id: Option<FailureId>,
    #[serde(default)]
    code: Number,
    #[serde(default)]
    msg: String,
}
/// A per-order result that is a failure; 24056, not existed, is an order already gone, whose
/// own status settles it.
fn listed_failures(list: &[ListResult]) -> Vec<(Option<i64>, String)> {
    list.iter()
        .filter_map(|item| {
            let code = item
                .code
                .0
                .filter(|code| code.fract() == 0.0)
                .map(|code| code as i64)?;
            (code != 0 && code != 24056).then(|| (Some(code), item.msg.clone()))
        })
        .collect()
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Failure {
    #[serde(default)]
    error_msg: String,
    /// Which order of the batch this row refuses; anything unreadable names none.
    #[serde(default)]
    client_oid: Option<FailureId>,
    #[serde(default)]
    order_id: Option<FailureId>,
    #[serde(default)]
    error_code: Number,
}
impl Failure {
    fn absent(&self) -> bool {
        absent(self.error_code.0, &self.error_msg)
    }

    /// The order this row names by native or client id; an unnamed row names none.
    fn order<'o>(&self, orders: &'o [Order]) -> Option<&'o Order> {
        fn named(id: &Option<FailureId>) -> Option<&str> {
            match id {
                Some(FailureId::Text(id)) if !id.is_empty() => Some(id),
                _ => None,
            }
        }
        let (native, client) = (named(&self.order_id), named(&self.client_oid));
        orders.iter().find(|o| {
            native.is_some_and(|id| id == native_id(o) || id == o.id)
                || client.is_some_and(|id| o.client_order_id.as_deref() == Some(id))
        })
    }
}
/// Bitget's "does not exist" for an order: it already ended, by any means.
fn absent(code: Option<f64>, msg: &str) -> bool {
    code.is_some_and(|code| [24056.0, 25204.0, 40768.0].contains(&code))
        || matches!(msg, "notExistend" | "not existed" | "Order does not exist")
}
#[derive(Deserialize)]
#[serde(untagged)]
enum FailureId {
    Text(String),
    Other(serde::de::IgnoredAny),
}
#[derive(Deserialize)]
struct Reply<'a> {
    code: Number,
    #[serde(default)]
    msg: String,
    #[serde(default, rename = "requestTime")]
    request_time: Number,
    #[serde(borrow, default, deserialize_with = "reply_data")]
    data: Option<ReplyData<'a>>,
}

/// Settings writes answer with `"data":"success"`: a success with nothing to read.
fn reply_data<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<ReplyData<'de>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Data<'a> {
        Row(#[serde(borrow)] ReplyData<'a>),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Data::deserialize(d)? {
        Data::Row(row) => Some(row),
        Data::Other(_) => None,
    })
}

impl BitgetFutures {
    /// Whether a command is at work, so what the stream shows meanwhile is kept for its check.
    pub(crate) fn trade_active(&self) -> bool {
        self.trading.active.is_some()
    }

    pub(crate) fn trade_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        // The owed refresh allocates I/O, so it waits until this command has used
        // its own genuine admission.
        let refresh = self.restore_retired_write(cx);
        self.plan_command(cx, command);
        if refresh {
            self.refresh_orders(cx, false);
        }
    }

    fn plan_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        let observed: Vec<_> = self
            .trading
            .acknowledged
            .keys()
            .filter(|id| {
                cx.store
                    .orders()
                    .iter()
                    .any(|o| o.id == **id || o.parent_id.as_ref() == Some(*id))
                    || self.order_ended(id)
            })
            .cloned()
            .collect();
        for id in observed {
            self.trading.acknowledged.remove(&id);
        }
        let waits: Vec<String> = self.trading.acknowledged.keys().cloned().collect();
        self.prune_fired(&waits, cx.now);
        if command_id(&command).is_none() {
            return;
        }
        let validation = if !self.private_enabled() {
            Err("Bitget credentials are required".to_owned())
        } else {
            self.preflight(cx, &command)
        };
        if let Err(error) = validation {
            self.refuse_entry(cx, not_sent(error));
            return;
        }
        if let Command::PlaceOrders { orders, .. } = &command {
            for order in orders {
                if let Err(error) = self.tpsl_trigger_selection(order) {
                    self.refuse_entry(cx, not_sent(error).kind(ErrorKind::InvalidInput));
                    return;
                }
            }
        }
        // In-job reads sign with the static Read role; writes with Primary.
        let (read_credential, _) = self.read_selection(paths::ACCOUNT);
        let Ok(preflight) = cx.begin_preflight(PreflightPolicy {
            purpose: PreflightPurpose::WriteAfterReads,
            read_credential,
            write_credential: self.primary_credential(),
        }) else {
            return;
        };
        if self.trading.active.is_some() || !self.trading.queue.is_empty() {
            if let Err(reason) = cx.park_preflight_for(&preflight, None) {
                let _ = cx.fail_preflight(&preflight, not_sent(reason.venue_error().message));
                return;
            }
            self.trading.queue.push_back(Queued {
                preflight,
                intent: command,
                detection_failed: false,
            });
            return;
        }
        self.start_job(cx, preflight, command);
    }

    fn primary_credential(&self) -> Option<Credential> {
        self.options
            .credentials
            .as_ref()
            .filter(|identity| identity.validate().is_ok())
            .map(|identity| Credential {
                slot: CredentialSlot::Primary,
                reference: identity.credential.clone(),
            })
    }

    /// A write refused before I/O admits a terminal-only Mutation owner, so the
    /// engine caps it at NotSent. A rejected admission already failed the command.
    fn refuse_entry(&self, cx: &mut Cx<'_, Pending>, error: VenueError) {
        if let Ok(context) = cx.admit_http_command(Policy {
            operation: Operation::Mutation,
            credential: self.primary_credential(),
            timeout_ms: 20_000,
            pacing: None,
            retry: RetryPolicy::Never,
        }) {
            let _ = cx.fail_context(&context, error);
        }
    }

    fn preflight(&self, cx: &Cx<'_, Pending>, command: &Command) -> Result<(), String> {
        if let Command::PlaceOrders { orders, .. } = command {
            // AGT-115: stop and trailing payloads never carry the attached legs, so such an
            // entry would be placed without them; refuse the whole command before any write.
            if orders
                .iter()
                .any(PlaceOrderOpts::stop_entry_with_attached_legs)
            {
                return Err(safe_cex_engine::model::stop_entry_legs_refusal("Bitget"));
            }
            let mut ids = HashSet::new();
            for o in orders {
                if o.bybit_bbo.is_some() || o.bybit_slippage_tolerance_ticks.is_some() {
                    return Err("Bybit order controls are not supported by Bitget".into());
                }
                let market = cx
                    .store
                    .market(&o.symbol)
                    .ok_or_else(|| format!("Market {} not found", o.symbol))?;
                if o.kind == OrderType::Conditional
                    || (o.trigger_price.is_some()
                        && !o.redundant_protective_trigger()
                        && o.stop_limit_price().is_none())
                {
                    return Err("Bitget conditional orders are unsupported".into());
                }
                if !o.amount.is_finite() || o.amount < 0.0 {
                    return Err("invalid Bitget order amount".into());
                }
                if o.kind != OrderType::Market
                    && ![o.price, o.stop_trigger()].into_iter().all(|v| {
                        v.is_some_and(|v| {
                            v.is_finite()
                                && num::adjust(v, market.precision.price).is_finite()
                                && num::adjust(v, market.precision.price) > 0.0
                        })
                    })
                {
                    return Err("Bitget order requires a positive price".into());
                }
                for value in [o.stop_loss, o.take_profit].into_iter().flatten() {
                    if !value.is_finite() || value <= 0.0 {
                        return Err("invalid Bitget bracket price".into());
                    }
                }
                // TEAL-550: a standalone SL/TP is one plan or strategy order carrying `clientOid`;
                // a zero amount is its whole-position form, never a split.
                let standalone_stop = matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit);
                if let Some(id) = &o.client_order_id
                    && (id.is_empty()
                        || id.len() > 32
                        || !id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b".:/_-".contains(&b))
                        || !ids.insert(id)
                        || o.kind == OrderType::TrailingStopLoss
                        || o.stop_limit_price().is_some()
                        || o.take_profit.is_some()
                        || o.stop_loss.is_some()
                        || (!standalone_stop
                            && (num::adjust(o.amount, market.precision.amount) <= 0.0
                                || (market.limits.amount.max > 0.0
                                    && (o.amount > market.limits.amount.max
                                        || num::adjust(o.amount, market.precision.amount)
                                            > floor_lot(
                                                market.limits.amount.max,
                                                market.precision.amount,
                                            ))))))
                {
                    return Err(
                        "Bitget clientOrderId cannot be honored verbatim on one native order"
                            .into(),
                    );
                }
            }
        }
        Ok(())
    }

    fn start_job(&mut self, cx: &mut Cx<'_, Pending>, preflight: Preflight, mut intent: Command) {
        if let Command::AmendOrder { id, .. } = &mut intent {
            *id = self.row_now(cx.store, id).to_owned();
        }
        // Frame-fed: settings and hedge mode arrive as frames, never read here.
        let metadata = symbols(cx, &intent)
            .into_iter()
            .filter(|_| !cx.frame_fed())
            .filter(|symbol| {
                cx.store.setting(symbol).is_none()
                    || (!cx
                        .store
                        .positions()
                        .iter()
                        .any(|p| &p.symbol == symbol && p.contracts > 0.0)
                        && !self
                            .trading
                            .metadata_at
                            .get(symbol)
                            .is_some_and(|at| cx.now - *at < 5_000.0))
            })
            .collect();
        let job = Job {
            id: command_id(&intent).expect("trade command"),
            cancel_rows: Vec::new(),
            preflight,
            plan: None,
            parked: None,
            retry: None,
            live: None,
            engine_unknown_event: false,
            telemetry_request: None,
            plan_cancel_ack: None,
            empty_plan_ack: false,
            note: None,
            original: if let Command::AmendOrder { id, .. } = &intent {
                cx.store.order(id).cloned()
            } else {
                None
            },
            intent,
            metadata,
            waiting_positions: false,
            positions_checked: false,
            execution_checked: false,
            presets_read: Vec::new(),
            edited: None,
            edit_taken: None,
            planned: false,
            calls: VecDeque::new(),
            fallback: None,
            rollback: None,
            error: None,
            failures: vec![],
            past_entries: false,
            gap: None,
            ids: vec![],
            ended: vec![],
            effective: false,
            replaces_stop: None,
            replaces_order: None,
            guard: None,
            settled_if_absent: HashSet::new(),
            kept_unnamed: HashSet::new(),
            stayed: Vec::new(),
            cancel_refused: false,
        };
        self.drive(cx, job, At::Entry);
    }

    /// The native job order, without I/O except the borrowed position read.
    #[inline(never)]
    fn next_step(&mut self, cx: &mut Cx<'_, Pending>, job: &mut Job) -> Step {
        if !self.account.detected && !(job.planned && job.calls.is_empty()) {
            return Step::Wait(Condition::Detection);
        }
        if job.waiting_positions {
            if self.positions_in_flight() {
                return Step::Wait(Condition::Positions);
            }
            job.waiting_positions = false;
            job.positions_checked = true;
        }
        if let Some(symbol) = job.metadata.pop_front() {
            if cx.store.market(&symbol).is_none() {
                return Step::Fail(not_sent(format!("Market {symbol} not found")));
            }
            let call = Planned {
                path: paths::ACCOUNT,
                payload: Payload {
                    symbol: Some(symbol.clone()),
                    ..Payload::default()
                },
                effect: Effect::Metadata(symbol),
            };
            return self.call_step(cx, call);
        }
        if !job.planned {
            if let Some(symbol) = self.old_trailing_price(cx, &job.intent) {
                // The wait for positions holds a write's place: a read cannot follow it.
                if job.positions_checked {
                    return Step::Fail(unread("Bitget", &symbol));
                }
                return self.call_step(
                    cx,
                    Planned {
                        path: paths::TICKER,
                        payload: Payload::default(),
                        effect: Effect::PriceRead(symbol),
                    },
                );
            }
            if !job.positions_checked && needs_position_read(cx, &job.intent, self.account.uta) {
                self.refresh_positions(cx);
                if self.positions_in_flight() {
                    job.waiting_positions = true;
                    return Step::Wait(Condition::Positions);
                }
                job.positions_checked = true;
            }
            if !job.execution_checked
                && let Some(order) = self.execution_unproven(cx, &job.intent)
            {
                job.execution_checked = true;
                return self.call_step(
                    cx,
                    Planned {
                        path: paths::PLANS,
                        payload: Payload::default(),
                        effect: Effect::ExecutionRead(Box::new(order)),
                    },
                );
            }
            if let Some(entry) = self.untold_entry(cx, &job.intent, &job.presets_read) {
                job.presets_read.push(entry.id.clone());
                return self.call_step(
                    cx,
                    Planned {
                        path: paths::ORDERS,
                        payload: Payload::default(),
                        effect: Effect::PresetRead(Box::new(entry)),
                    },
                );
            }
            if let Err(error) = self.plan_job(cx, job) {
                return Step::Fail(error.outcome(Outcome::NotSent));
            }
            job.planned = true;
        }
        match job.calls.pop_front() {
            Some(mut call) => {
                // The leg sent along is read now: it may have changed since this was planned.
                if let Some(whole) = call.payload.whole.take() {
                    match self.whole_payload(cx, &whole) {
                        Ok(mut payload) => {
                            // A put-back keeps its own leg exactly as it rested.
                            payload.copy_leg(&call.payload, whole.kind);
                            call.payload = Payload {
                                whole: Some(whole),
                                ..payload
                            }
                        }
                        Err(error) => return Step::Fail(not_sent(error)),
                    }
                }
                if matches!(
                    call.effect,
                    Effect::Cancel { .. } | Effect::ProtectiveAmend { .. }
                ) && let Some(guard) = job.guard.as_ref()
                    && guard.frame_fed
                    && guard.quote.is_none()
                {
                    let symbol = guard.sources[0].symbol.clone();
                    job.calls.push_front(call);
                    return self.call_step(
                        cx,
                        Planned {
                            path: paths::TICKERS,
                            payload: Payload::default(),
                            effect: Effect::ProtectiveQuote(symbol),
                        },
                    );
                }
                self.call_step(cx, call)
            }
            None => Step::Finish,
        }
    }

    fn call_step(&self, cx: &Cx<'_, Pending>, call: Planned) -> Step {
        let read = call.read();
        let path = match &call.effect {
            Effect::Metadata(symbol) => {
                if self.account.uta {
                    paths::SETTINGS.to_owned()
                } else {
                    let coin = match self.margin_coin(cx, symbol) {
                        Ok(coin) => coin,
                        Err(error) => return Step::Fail(not_sent(error)),
                    };
                    format!(
                        "{}?symbol={symbol}&productType={}&marginCoin={}",
                        paths::ACCOUNT,
                        self.product(),
                        coin
                    )
                }
            }
            Effect::ExecutionRead(order) => format!(
                "{}?symbol={}&productType={}&planType=profit_loss&orderId={}",
                paths::PLANS,
                sign::encode(&order.symbol),
                self.product(),
                sign::encode(&native_id(order))
            ),
            Effect::PresetRead(entry) => format!(
                "{}?symbol={}&productType={}&orderId={}",
                paths::ORDERS,
                sign::encode(&entry.symbol),
                self.product(),
                sign::encode(&entry.id)
            ),
            Effect::EditCheck { read, id, symbol } => format!(
                "{}?symbol={}&productType={}{}",
                call.path,
                sign::encode(symbol),
                self.product(),
                match read {
                    EditRead::Plans => "&planType=profit_loss".to_owned(),
                    _ => format!("&orderId={}", sign::encode(id)),
                }
            ),
            Effect::ConfirmPlanGone {
                order, plan_type, ..
            } => format!(
                "{}?symbol={}&productType={}&planType={plan_type}&orderId={}",
                paths::PLANS,
                sign::encode(&order.symbol),
                self.product(),
                sign::encode(&native_id(order))
            ),
            Effect::ResolveAmend { client, .. } => format!(
                "{}?symbol={}&productType={}&clientOid={}",
                paths::ORDER_DETAIL,
                call.payload.symbol.as_deref().unwrap_or_default(),
                self.product(),
                sign::encode(client)
            ),
            Effect::ProtectiveQuote(_) => {
                format!("{}?productType={}", paths::TICKERS, self.product())
            }
            Effect::PriceRead(symbol) => self.ticker_path(symbol),
            Effect::HeldSize { edit, .. } => format!(
                "{}?category={}&symbol={}",
                paths::UTA_POSITIONS,
                self.product().to_uppercase(),
                sign::encode(&edit.kept_leg().expect("a leg stays").symbol)
            ),
            Effect::ConfirmStopSize { .. } => format!(
                "{}?category={}&type=tpsl",
                paths::UTA_STRATEGIES,
                self.product().to_uppercase()
            ),
            _ => call.path.to_owned(),
        };
        let body = (!read).then(|| serde_json::to_string(&call.payload).expect("Bitget payload"));
        let method = if read { Method::Get } else { Method::Post };
        Step::Call(Box::new(Outgoing {
            call,
            method,
            path,
            body,
        }))
    }

    /// Advances the active job from `at`: admit, continue, park, or settle.
    #[inline(never)]
    fn drive(&mut self, cx: &mut Cx<'_, Pending>, mut job: Job, at: At<'_>) {
        let current = match &at {
            At::Data(slot, context) => Some((*slot, *context)),
            _ => None,
        };
        match self.next_step(cx, &mut job) {
            Step::Call(outgoing) => {
                let mut next = serial(outgoing.call.operation());
                if matches!(
                    outgoing.call.effect,
                    Effect::PresetRead(_) | Effect::EditCheck { .. }
                ) {
                    next.timeout_ms = PRESET_READ_MS;
                }
                let slot = match at {
                    At::Entry => {
                        let Some(credential) = self.primary_credential() else {
                            return self.end(
                                cx,
                                job,
                                None,
                                not_sent("Bitget credentials are required"),
                            );
                        };
                        let policy = SerialPolicy {
                            credential: Some(credential),
                            pacing: None,
                            refusals_complete: true,
                        };
                        match cx.admit_serial_plan(&job.preflight, next, policy) {
                            Ok((plan, slot)) => {
                                job.plan = Some(plan);
                                slot
                            }
                            Err(reason) => {
                                let error = not_sent(reason.venue_error().message);
                                return self.end(cx, job, None, error);
                            }
                        }
                    }
                    At::Data(slot, context) => {
                        let plan = job.plan.clone().expect("live Plan");
                        match cx.continue_serial_plan(&plan, slot, context, next) {
                            Ok(slot) => slot,
                            Err(reason) => {
                                job.calls.push_front(outgoing.call);
                                let error = VenueError::new(reason.venue_error().message);
                                return self.end(cx, job, current, error);
                            }
                        }
                    }
                    At::Ready(slot) => slot,
                };
                self.issue(cx, job, slot, *outgoing);
            }
            Step::Wait(condition) => {
                let bound = (condition == Condition::Detection).then_some(DETECTION_MS);
                match at {
                    At::Entry => match cx.park_preflight_for(&job.preflight, bound) {
                        Ok(()) => {
                            job.parked = Some(Parked::Preflight(condition));
                            self.trading.active = Some(job);
                        }
                        Err(reason) => {
                            let error = not_sent(reason.venue_error().message);
                            self.end(cx, job, None, error);
                        }
                    },
                    At::Data(slot, context) => {
                        let plan = job.plan.clone().expect("live Plan");
                        let next = serial(job.next_operation());
                        match cx.serial_plan_condition_wait(&plan, slot, context, next, bound) {
                            Ok(wait) => {
                                job.parked = Some(Parked::Plan(wait, condition));
                                self.trading.active = Some(job);
                            }
                            Err(reason) => {
                                let error = VenueError::new(reason.venue_error().message);
                                self.end(cx, job, current, error);
                            }
                        }
                    }
                    // A released condition is issued in this same flush; it cannot park again.
                    At::Ready(_) => self.end(cx, job, None, not_sent(condition.unmet())),
                }
            }
            Step::Fail(error) => self.end(cx, job, current, error),
            Step::Finish => self.finish(cx, job, current),
        }
    }

    /// Queues one Plan call, applying native optimistic status after admission.
    #[inline(never)]
    fn issue(&mut self, cx: &mut Cx<'_, Pending>, mut job: Job, slot: Slot, outgoing: Outgoing) {
        let Outgoing {
            call,
            method,
            path,
            body,
        } = outgoing;
        let plan = job.plan.clone().expect("admitted Plan");
        if matches!(job.intent, Command::PlaceOrders { .. }) && call.is_stop_place() {
            job.past_entries = true;
            // Without it, an unknown answer to this stop leaves the rest unsent, and `end` names it.
            if (1..=INDEPENDENT_LEGS).contains(&job.calls.len()) {
                let _ = cx.plan_independent_placements(&plan, 120, 120_000);
            }
        }
        let context = if narrowable(&job.intent, call.intent()) {
            cx.plan_leg_context_with_intent(&plan, &slot, call.intent())
        } else {
            cx.plan_leg_context(&plan, &slot)
        };
        let context = match context {
            Ok(context) => context,
            Err(reason) => {
                let error = VenueError::new(reason.venue_error().message);
                return self.end(cx, job, None, error);
            }
        };
        let request = Request {
            command: job.id,
            slot,
            context,
            call,
            method,
            path,
            body,
            stream_revision: self.order_revision_clock(),
            signature_retry: false,
            read_retries: 0,
        };
        self.send_call(cx, job, request);
    }

    #[inline(never)]
    fn send_call(&mut self, cx: &mut Cx<'_, Pending>, mut job: Job, request: Request) {
        job.ended.clear();
        if request.call.is_place() {
            self.remember_close_requests(cx.now, &request.call.close_requests(cx));
        }
        // A confirming read stands for its cancel if the engine retires the owner.
        job.live = (!request.call.read()
            || matches!(request.call.effect, Effect::ConfirmPlanGone { .. }))
        .then(|| request.call.clone());
        if let Effect::Cancel { orders, .. } = &request.call.effect {
            for order in orders {
                cx.store.set_order_status(&order.id, OrderStatus::Canceling);
            }
        }
        let identity = if request.call.read() {
            self.read_selection(&request.path).1
        } else {
            self.signing_identity(Method::Post, &request.path).cloned()
        };
        let recipe = sign::Http::new(identity, request.path.clone());
        let url = [paths::REST, request.path.as_str()].concat();
        cx.command_progress(job.id, request.call.identities());
        let (context, method, body) = (
            request.context.clone(),
            request.method,
            request.body.clone(),
        );
        let plan = job.plan.clone().expect("live Plan");
        let command = job.id;
        self.trading.active = Some(job);
        if self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| job.error.is_some())
        {
            let _ = cx.present_plan_failure(&plan,
                "The Bitget replacement stop was declined, and restoring the original wasn’t confirmed. Check your open orders before adding another stop.");
        }
        if let Some(job) = self.trading.active.as_ref()
            && let Some(words) = self.edit_unanswered(cx, job)
        {
            let _ = cx.present_plan_failure(&plan, words);
        }
        // An unclear answer the engine seals itself must still name what stayed.
        if let Some(job) = self.trading.active.as_ref()
            && !job.stayed.is_empty()
        {
            let words = format!(
                "{} {}",
                job.stayed.join_with(" "),
                safe_cex_engine::UNKNOWN_HTTP_OUTCOME_TEXT
            );
            let _ = cx.present_plan_failure(&plan, words);
        }
        match cx.request_signed_managed(
            context,
            None,
            method,
            url,
            body,
            Box::new(recipe),
            Pending::Trade(Box::new(request)),
        ) {
            Ok(request) => {
                if let Some(job) = self.trading.active.as_mut()
                    && job.id == command
                {
                    job.telemetry_request = Some(request);
                }
            }
            Err((pending, reason)) => {
                if let Pending::Trade(request) = pending {
                    self.trade_call_failed(cx, *request, reason.venue_error(), false);
                }
            }
        }
    }

    /// Fails the job under its owner; after a write took effect it is never
    /// Rejected or NotSent. Then wakes the next queued command.
    #[inline(never)]
    fn end(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut job: Job,
        current: Option<(&Slot, &Context)>,
        mut error: VenueError,
    ) {
        self.note_gap(cx, job.gap.take(), error.outcome == Some(Outcome::Unknown));
        error = self.edit_failed(cx, &mut job, error);
        if !job.failures.is_empty() {
            error = job.take_failures(Some(error)).expect("a kept failure");
        }
        if let Some(unsent) = job.unsent_legs() {
            error.message = safe_cex_engine::error::join_note(&error.message, &unsent);
            error.presents = true;
        }
        // A rollback that cannot finish, whatever stops it, keeps the original
        // refusal and the protection note.
        if job.error.is_some() {
            let (original, note) = with_rollback(job.error.take(), error);
            error = original;
            job.note = note;
        }
        if error.outcome == Some(Outcome::Unknown)
            && job.live.as_ref().is_some_and(|call| !call.read())
        {
            // A prior refusal may supply the journal's projected message.
            // Keep the uncertainty visible even when that refusal wins selection.
            // The request itself is in the Requests Log, never the user's text.
            job.note = Some(match job.note.take() {
                Some(note) => format!("{note}; {UNKNOWN_TEXT}"),
                None => UNKNOWN_TEXT.to_owned(),
            });
        }
        if !job.stayed.is_empty() {
            let stayed = std::mem::take(&mut job.stayed).join_with(" ");
            job.note = Some(match job.note.take() {
                Some(note) => format!("{note}; {stayed}"),
                None => stayed,
            });
        }
        // A refused call seal is the engine's identity budget: it seals Unknown.
        let seal_refused = match (&job.plan, current) {
            (Some(plan), Some((slot, context))) => {
                cx.finish_plan_call(plan, slot, context).is_err()
            }
            _ => false,
        };
        if error.outcome == Some(Outcome::Unknown) || seal_refused {
            Self::report_unknown(cx, &job, error.elements.as_deref());
        }
        // The cancel landed and nothing replaced it: lead with what the user must act on.
        if job.effective
            && job.ids.is_empty()
            && let Some((symbol, side, kind)) = &job.replaces_stop
        {
            // The note, because a Plan's failure text is projected from its recorded fact.
            let stop = safe_cex_engine::error::stop_gone_text(
                symbol,
                *side,
                *kind,
                error.outcome == Some(Outcome::Unknown),
            );
            job.note = Some(match job.note.take() {
                Some(note) => format!("{stop}; {note}"),
                None => stop,
            });
        }
        if job.effective
            && job.ids.is_empty()
            && let Some(symbol) = &job.replaces_order
        {
            let order = safe_cex_engine::error::order_gone_text(
                symbol,
                error.outcome == Some(Outcome::Unknown),
            );
            job.note = Some(match job.note.take() {
                Some(note) => format!("{order}; {note}"),
                None => order,
            });
        }
        if job.guard.is_some()
            && job.effective
            && job.ids.is_empty()
            && error.outcome != Some(Outcome::Unknown)
        {
            error.protection = Some(safe_cex_engine::error::Protection::Unprotected);
            error.presents = true;
            error
                .message
                .push_str("; protection is not in place; re-place it now");
        }
        if (job.effective || !job.ids.is_empty())
            && matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent))
        {
            error.outcome = None;
        }
        if error.elements.is_none() && !job.cancel_rows.is_empty() {
            let rows = std::mem::take(&mut job.cancel_rows).into_iter();
            let rows = rows.enumerate().map(|(index, result)| ElementOutcome {
                element: Element {
                    index,
                    client_order_id: None,
                    role: None,
                },
                result,
            });
            error.elements = Some(Box::new(ElementOutcomes(rows.collect())));
        }
        match (&job.plan, job.note.take()) {
            (None, note) => {
                if let Some(note) = note {
                    error.message = format!("{}; {note}", error.message);
                }
                let failed = cx.fail_preflight(&job.preflight, error);
                debug_assert!(failed.is_ok(), "Preflight terminal stranded");
            }
            (Some(plan), note) => {
                // The rollback note is safety text: a protection order may remain.
                let failed = match note {
                    Some(note) => cx.fail_plan_noted(plan, error, &note),
                    None => cx.fail_plan(plan, error),
                };
                debug_assert!(failed.is_ok(), "Plan terminal stranded");
            }
        }
        self.next_job(cx);
    }

    #[inline(never)]
    fn finish(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut job: Job,
        current: Option<(&Slot, &Context)>,
    ) {
        let refresh = self.edit_settled(cx, &mut job);
        if let Some(error) = job.error.take().or_else(|| job.take_failures(None)) {
            let is_unknown = error.outcome == Some(Outcome::Unknown);
            self.end(cx, job, current, error);
            if is_unknown {
                self.refresh_orders(cx, false);
            }
            return;
        }
        if !job.stayed.is_empty() {
            let refused = job.cancel_refused;
            let mut words = std::mem::take(&mut job.stayed).join_with(" ");
            if !refused {
                words.push_str(" Your other orders were cancelled.");
            }
            if let Some(plan) = &job.plan {
                let _ = cx.override_plan_failure_message(plan, &words);
            }
            self.end(cx, job, current, VenueError::new(words));
            if refused {
                self.refresh_orders(cx, false);
            }
            return;
        }
        let ids = serde_json::to_string(&job.ids).expect("order ids");
        match &job.plan {
            None => {
                let ended = cx.done_empty_plan(&job.preflight, ids);
                debug_assert!(ended.is_ok(), "empty Plan terminal stranded");
            }
            Some(plan) => {
                // A refused call seal is the engine's identity budget: it seals Unknown.
                let seal_refused = current.is_some_and(|(slot, context)| {
                    cx.finish_plan_call(plan, slot, context).is_err()
                });
                if cx.done_plan(plan, ids).is_err() {
                    let failed =
                        cx.fail_plan(plan, VenueError::new("Bitget job ended without its call"));
                    debug_assert!(failed.is_ok(), "Plan terminal stranded");
                    if seal_refused && failed.is_ok() {
                        Self::report_unknown(cx, &job, None);
                    }
                }
            }
        }
        self.next_job(cx);
        if refresh {
            self.refresh_orders(cx, false);
        }
    }

    /// One `order.outcome_unknown` for the job unless the engine's seal hook owns
    /// it. Scrubbing drops an unreportable ID; it never drops the event.
    fn report_unknown(
        cx: &mut Cx<'_, Pending>,
        job: &Job,
        elements: Option<&safe_cex_engine::write_plan::ElementOutcomes>,
    ) {
        // A confirming read that cannot prove its plan gone reports the answered cancel.
        let source = match job.live.as_ref() {
            Some(call) if !call.read() => Some((job.telemetry_request, None)),
            Some(Planned {
                effect: Effect::ConfirmPlanGone { .. },
                ..
            }) => job
                .plan_cancel_ack
                .map(|(sent, answered)| (Some(sent), Some(answered))),
            _ => None,
        };
        if !job.engine_unknown_event
            && let Some((sent, answered)) = source
        {
            cx.event(
                Level::Warn,
                "order.outcome_unknown",
                UNKNOWN_TEXT,
                crate::telemetry::unknown_outcome_fields(
                    job.id, sent, answered, &job.ids, elements,
                ),
            );
        }
    }

    /// The active job ended: wake the oldest queued Preflight (FIFO).
    #[inline(never)]
    fn next_job(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.presets_shown.clear();
        if let Some(queued) = self.trading.queue.front() {
            let _ = cx.request_preflight_ready(&queued.preflight);
        }
    }

    /// From a borrowed callback: release the active job's wait once its
    /// condition holds. Never issues I/O itself.
    pub(crate) fn wake_trading(&mut self, cx: &mut Cx<'_, Pending>) {
        self.settle_retired_write(cx);
        let detected = self.account.detected;
        let positions = self.positions_in_flight();
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        let holds = |condition: &Condition| match condition {
            Condition::Detection => detected,
            Condition::Positions => !positions,
        };
        match &job.parked {
            Some(Parked::Preflight(condition))
                if holds(condition) && cx.request_preflight_ready(&job.preflight).is_ok() =>
            {
                job.parked = None;
            }
            Some(Parked::Plan(wait, condition))
                if holds(condition) && cx.release_condition_wait(wait).is_ok() =>
            {
                job.parked = None;
            }
            _ => {}
        }
    }

    pub(crate) fn trading_preflight_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        preflight: &Preflight,
    ) {
        if let Some(mut job) = self.trading.active.take() {
            if job.preflight.owner() == preflight.owner() {
                job.parked = None;
                return self.drive(cx, job, At::Entry);
            }
            self.trading.active = Some(job);
            // Woken behind a live job: park again, still in FIFO order.
            let _ = cx.park_preflight_for(preflight, None);
            return;
        }
        let front = self
            .trading
            .queue
            .front()
            .is_some_and(|queued| queued.preflight.owner() == preflight.owner());
        if !front {
            let _ = cx.park_preflight_for(preflight, None);
            return;
        }
        let queued = self.trading.queue.pop_front().expect("queued front");
        if queued.detection_failed {
            let _ = cx.fail_preflight(&queued.preflight, not_sent(DETECTION));
            self.next_job(cx);
            return;
        }
        self.start_job(cx, queued.preflight, queued.intent);
    }

    pub(crate) fn trading_plan_ready(&mut self, cx: &mut Cx<'_, Pending>, plan: &Plan) {
        let Some(mut job) = self.trading.active.take() else {
            return;
        };
        let slot = job
            .plan
            .as_ref()
            .filter(|own| own.owner() == plan.owner())
            .and_then(|_| cx.plan_slots(plan).ok())
            .and_then(|slots| slots.into_iter().next());
        let Some(slot) = slot else {
            self.trading.active = Some(job);
            return;
        };
        if let Some(retry) = job.retry.take() {
            return self.reissue(cx, job, slot, retry);
        }
        job.parked = None;
        self.drive(cx, job, At::Ready(slot));
    }

    /// Detection did not complete within its bound: the job and every queued
    /// command fail NotSent, each queued one in its own ready custody.
    pub(crate) fn trading_condition_expired(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        owner: &ConditionOwner,
    ) {
        let ours = self.trading.active.as_ref().is_some_and(|job| match owner {
            ConditionOwner::Preflight(preflight) => job.preflight.owner() == preflight.owner(),
            ConditionOwner::Plan(plan) => job
                .plan
                .as_ref()
                .is_some_and(|own| own.owner() == plan.owner()),
        });
        if !ours {
            return;
        }
        for queued in &mut self.trading.queue {
            queued.detection_failed = true;
        }
        let job = self.trading.active.take().expect("active job");
        self.end(cx, job, None, not_sent(DETECTION));
    }

    /// The engine retired a trading owner itself: forget it and name the next
    /// queued Preflight to wake.
    pub(crate) fn trading_retired(&mut self, owner: &HttpOwnerRetirement) -> Option<Preflight> {
        self.trading
            .queue
            .retain(|queued| !owner.matches_preflight(&queued.preflight));
        if self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| owner.matches_preflight(&job.preflight))
        {
            let job = self.trading.active.take().expect("retired job");
            let plain_cancel = job.is_plain_cancel();
            self.trading.retired_gap = job.gap;
            self.trading.retired_write = job.live.map(|call| (call, plain_cancel));
            return self
                .trading
                .queue
                .front()
                .map(|queued| queued.preflight.clone());
        }
        None
    }

    /// Engine-gated HTTP failure can retire the owner without response delivery.
    /// Export its targets once, before that same event's source refresh ask.
    pub(crate) fn take_retired_cancel_targets(
        &mut self,
    ) -> Vec<safe_cex_engine::model::CancelOrderRef> {
        let Some((call, plain)) = self.trading.retired_write.as_mut() else {
            return vec![];
        };
        if !std::mem::take(plain) {
            return vec![];
        }
        match &call.effect {
            Effect::ConfirmPlanGone { order, .. } => std::slice::from_ref(order.as_ref())
                .iter()
                .filter(|o| matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit))
                .map(|o| safe_cex_engine::model::CancelOrderRef {
                    id: o.id.clone(),
                    symbol: o.symbol.clone(),
                })
                .collect(),
            Effect::Cancel { orders, .. } => orders
                .iter()
                .filter(|o| matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit))
                .take(64)
                .map(|o| safe_cex_engine::model::CancelOrderRef {
                    id: o.id.clone(),
                    symbol: o.symbol.clone(),
                })
                .collect(),
            _ => vec![],
        }
    }

    /// Native restore and reconcile for a write the engine sealed as Unknown.
    pub(crate) fn settle_retired_write(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.restore_retired_write(cx) {
            self.refresh_orders(cx, false);
        }
    }

    /// The I/O-free half of the settle: exact Store restoration. Returns whether
    /// the order refresh is still owed.
    pub(crate) fn restore_retired_write(&mut self, cx: &mut Cx<'_, Pending>) -> bool {
        let gap = self.trading.retired_gap.take();
        self.note_gap(cx, gap, true);
        let Some((call, plain_cancel)) = self.trading.retired_write.take() else {
            return false;
        };
        restore_canceling(cx, &call);
        self.note_unanswered_leg(cx.now, &call);
        if plain_cancel && let Effect::Cancel { orders, .. } = &call.effect {
            self.check_unknown_cancels(cx, orders);
        }
        if let Effect::ConfirmPlanGone { order, .. } = &call.effect {
            self.check_unknown_cancels(cx, std::slice::from_ref(order.as_ref()));
        }
        if matches!(call.effect, Effect::Place { .. }) {
            self.account.orders_version = self.account.orders_version.wrapping_add(1);
        }
        true
    }

    fn note_unanswered_leg(&mut self, now: f64, call: &Planned) {
        self.trading.unanswered_legs.retain(|_, until| *until > now);
        if call.path == paths::UTA_MODIFY_STRATEGY
            && let Effect::ProtectiveAmend { cleared, .. } = &call.effect
        {
            let legs = cleared.iter().map(|id| (id.clone(), now + 10_000.0));
            self.trading.unanswered_legs.extend(legs);
        }
    }

    /// The row `id` names now: once one half of a TP/SL pair is gone, the other is listed under the
    /// order's own id, and a second cancel can still name it as it was.
    pub(crate) fn row_now<'a>(&self, store: &safe_cex_engine::Store, id: &'a str) -> &'a str {
        if store.order(id).is_some() {
            return id;
        }
        [
            ("__stop_loss", OrderType::StopLoss),
            ("__take_profit", OrderType::TakeProfit),
        ]
        .into_iter()
        .filter_map(|(suffix, kind)| Some((id.strip_suffix(suffix)?, kind)))
        .find(|(native, kind)| {
            store.order(native).is_some_and(|row| row.kind == *kind)
                && (self.account.plans.get(*native)).is_some_and(|plan| plan == "uta_tpsl")
        })
        .map_or(id, |(native, _)| native)
    }

    /// A dropped row's kept copy, when its cancel route is still proven: a trigger
    /// order routes by its plan entry (`cancel_calls`), which a later source frame
    /// may no longer carry, and a guessed plan type or endpoint could read 25204 as done.
    fn routable_lost_order<'s>(
        &self,
        store: &'s safe_cex_engine::Store,
        id: &str,
    ) -> Option<&'s Order> {
        store.lost_order(id).filter(|order| {
            if self.account.uta && is_preset_child(order) {
                // Presets share a regular entry's native identity, never a strategy's.
                return order.parent_id.as_deref().is_some_and(|id| {
                    store
                        .order(id)
                        .or_else(|| store.lost_order(id))
                        .is_some_and(|parent| {
                            parent.kind == OrderType::Limit
                                && parent.parent_id.is_none()
                                && parent.symbol == order.symbol
                                && !self.account.plans.contains_key(id)
                                && !self.account.plans.contains_key(&order.id)
                        })
                });
            }
            if !is_algo(order.kind) || is_preset_child(order) {
                return true;
            }
            let plan = self.account.plans.get(&order.id).map(String::as_str);
            match (self.account.uta, order.parent_id.is_some()) {
                // A strategy's TP/SL leg reaches the strategy endpoint only under `uta_tpsl`.
                (true, true) => plan == Some("uta_tpsl"),
                (true, false) => plan.is_some(),
                // A `normal_plan` trigger's leg would go to the regular batch, where
                // "does not exist" proves nothing; no cancel-plan type names it.
                (false, true) => false,
                (false, false) => plan.is_some_and(|plan| plan_type(plan).is_some()),
            }
        })
    }

    /// A preset TP/SL lives on its entry and shares the entry's native id, which a
    /// cancel would end. Named without its entry, a leg is removed alone by Classic
    /// `modify-order` with that preset at "0"; every case it cannot prove stays, with why.
    fn preset_leg_clears<'a>(
        &self,
        cx: &Cx<'_, Pending>,
        ids: &[&'a str],
    ) -> Result<PresetClears<'a>, String> {
        let mut by_parent: Vec<(&str, Vec<&Order>)> = Vec::new();
        let mut legs = HashSet::new();
        for &id in ids {
            let Some(leg) = cx.store.order(id).or_else(|| cx.store.lost_order(id)) else {
                continue;
            };
            let Some(parent) = leg.parent_id.as_deref() else {
                continue;
            };
            if !is_algo(leg.kind)
                || !is_preset_child(leg)
                || self.account.plans.get(id).is_some_and(|p| p == "uta_tpsl")
                || ids.contains(&parent)
            {
                continue;
            }
            legs.insert(id);
            match by_parent.iter_mut().find(|(p, _)| *p == parent) {
                Some((_, rows)) => rows.push(leg),
                None => by_parent.push((parent, vec![leg])),
            }
        }
        let mut calls = Vec::new();
        let mut stayed = Vec::new();
        for (parent_id, rows) in by_parent {
            let clear_sl = rows.iter().any(|r| r.kind == OrderType::StopLoss);
            let clear_tp = rows.iter().any(|r| r.kind == OrderType::TakeProfit);
            let named = match (clear_sl, clear_tp) {
                (true, true) => "take-profit and stop-loss",
                (true, false) => "stop-loss",
                _ => "take-profit",
            };
            let Some(parent) = cx
                .store
                .order(parent_id)
                .filter(|_| rows.iter().all(|r| cx.store.order(&r.id).is_some()))
            else {
                stayed.push(format!(
                    "The {named} on order {parent_id} wasn’t cancelled: that entry isn’t listed. Refresh Open Orders and try again."
                ));
                continue;
            };
            // UTA modify-order needs a qty or price beside the preset: not a preset-only edit.
            if self.account.uta {
                stayed.push(format!(
                    "The {named} on order {parent_id} wasn’t cancelled: Bitget can’t remove it from a unified-account entry on its own. Edit it, or cancel the entry with it."
                ));
                continue;
            }
            if parent.kind != OrderType::Limit
                || parent.status != OrderStatus::Open
                || parent.filled != 0.0
                || rows
                    .iter()
                    .any(|r| r.status != OrderStatus::Open || self.order_terminal(&r.id))
            {
                stayed.push(format!(
                    "The {named} on order {parent_id} wasn’t cancelled: Bitget removes it on its own only while that entry is an open, unfilled limit order."
                ));
                continue;
            }
            let linked: Vec<_> = cx
                .store
                .orders()
                .iter()
                .filter(|o| native_id(o) == parent.id)
                .cloned()
                .collect();
            let mut payload = self.classic(cx, &parent.symbol)?;
            payload.order_id = Some(parent.id.clone());
            payload.new_client_oid = Some(mint(cx)?);
            // Classic drops a preset the request omits, so a live sibling is restated.
            let mut unproven = self.presets_unread(&parent.id);
            let mut restated = |cleared: bool, kind: OrderType| {
                if cleared {
                    return Some("0".into());
                }
                let preset = self.live_preset(parent, &linked, kind);
                unproven |= preset.is_none();
                preset.flatten().map(num::format)
            };
            payload.new_preset_stop_loss_price = restated(clear_sl, OrderType::StopLoss);
            payload.new_preset_stop_surplus_price = restated(clear_tp, OrderType::TakeProfit);
            if unproven {
                stayed.push(format!(
                    "The {named} on order {parent_id} wasn’t cancelled: its other TP/SL isn’t confirmed. Refresh Open Orders and try again."
                ));
                continue;
            }
            let cleared: Vec<_> = rows.iter().map(|r| r.id.clone()).collect();
            let updated = linked
                .iter()
                .filter(|o| !cleared.contains(&o.id))
                .map(|o| {
                    let mut row = o.clone();
                    if clear_sl {
                        row.stop_loss = None;
                    }
                    if clear_tp {
                        row.take_profit = None;
                    }
                    row
                })
                .collect();
            calls.push(Planned {
                path: paths::MODIFY_ORDER,
                payload,
                effect: Effect::ProtectiveAmend {
                    sources: linked,
                    updated,
                    cleared,
                },
            });
        }
        Ok(PresetClears {
            calls,
            legs,
            stayed,
        })
    }

    /// A preset leg is present only while the entry's latest state carries it and a live
    /// child agrees: an entry without it wins over a retained child. `None` means unproven.
    fn live_preset(
        &self,
        parent: &Order,
        linked: &[Order],
        kind: OrderType,
    ) -> Option<Option<f64>> {
        let preset = match kind {
            OrderType::StopLoss => parent.stop_loss,
            _ => parent.take_profit,
        };
        let Some(preset) = preset else {
            return Some(None);
        };
        linked
            .iter()
            .find(|o| {
                is_preset_child(o)
                    && o.kind == kind
                    && o.status == OrderStatus::Open
                    && !self.order_terminal(&o.id)
            })
            .filter(|child| child.price == preset)
            .map(|_| Some(preset))
    }

    /// A Classic TP/SL whose amend would need an execution price nothing has recorded.
    fn execution_unproven(&self, cx: &Cx<'_, Pending>, intent: &Command) -> Option<Order> {
        let Command::AmendOrder { id, .. } = intent else {
            return None;
        };
        let order = cx.store.order(id)?;
        (!self.account.uta
            && matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
            && order.parent_id.is_none()
            && order.status == OrderStatus::Open
            && self
                .account
                .plans
                .get(id)
                .is_none_or(|plan| plan != "moving_plan")
            && !self.account.execution_prices.contains_key(id))
        .then(|| order.clone())
    }

    fn plan_job(&self, cx: &Cx<'_, Pending>, job: &mut Job) -> Result<(), VenueError> {
        match &job.intent {
            Command::PlaceOrders { orders, .. } => {
                if self.trading.acknowledged.len() >= 4096 {
                    return Err(
                        "Bitget unobserved placement capacity exceeded; reconcile before placing"
                            .into(),
                    );
                }
                job.calls = self.place_calls(cx, orders)?.into();
            }
            Command::CancelOrders { ids, .. } => {
                let ids: Vec<_> = ids.iter().map(|id| self.row_now(cx.store, id)).collect();
                let PresetClears {
                    calls: clears,
                    legs,
                    stayed,
                } = self.preset_leg_clears(cx, &ids)?;
                // A row a snapshot dropped may still rest: its kept copy names its
                // symbol and plan type (AGT-394, TEALSTREET-NEXT-DZG).
                let mut lost = Vec::new();
                let native = ids
                    .iter()
                    .filter(|id| !legs.contains(*id))
                    .map(|id| {
                        if let Some(order) = cx.store.order(id) {
                            Ok(native_id(order))
                        } else if self.trading.acknowledged.contains_key(*id) {
                            Ok((*id).to_owned())
                        } else if let Some(order) = self.routable_lost_order(cx.store, id) {
                            lost.push(order.clone());
                            Ok(native_id(order))
                        } else {
                            Err(unreconciled_cancel(cx.store, id))
                        }
                    })
                    .collect::<Result<HashSet<_>, String>>()?;
                let mut orders: Vec<_> = cx
                    .store
                    .orders()
                    .iter()
                    .filter(|o| native.contains(&native_id(o)))
                    // One leg of an order that holds a stop and a take profit is cancelled alone.
                    .filter(|o| {
                        self.account
                            .plans
                            .get(&o.id)
                            .is_none_or(|p| p != "uta_tpsl")
                            || ids.iter().any(|id| *id == o.id || *id == native_id(o))
                    })
                    .cloned()
                    .collect();
                orders.extend(lost);
                job.calls = self.cancel_calls(cx, &orders, true)?.into();
                for (_, call) in ids
                    .iter()
                    .filter_map(|id| self.trading.acknowledged.get(*id))
                {
                    if call.path.is_empty() {
                        return Err(
                            "Bitget cancellation needs the acknowledged order's native identity"
                                .into(),
                        );
                    }
                    job.calls.push_back(call.clone());
                }
                job.calls.extend(clears);
                job.keep_legs(stayed)?;
            }
            // An algo's own lost order is still cancelled by its id and symbol. Any other
            // caller's rowless id needs its row: 24056 on the wrong symbol would read as
            // cancelled while the order rests on its real one (TEAL-25).
            Command::CancelOrdersWithSymbols {
                orders, own_orders, ..
            } => {
                let ids: Vec<_> = (orders.iter())
                    .map(|named| self.row_now(cx.store, &named.id))
                    .collect();
                let PresetClears {
                    calls: clears,
                    legs,
                    stayed,
                } = self.preset_leg_clears(cx, &ids)?;
                let orders = orders
                    .iter()
                    .zip(&ids)
                    .filter(|(_, id)| !legs.contains(**id))
                    .map(|(named, id)| {
                        match cx
                            .store
                            .order(id)
                            .or_else(|| self.routable_lost_order(cx.store, id))
                        {
                            Some(order) => Ok(order.clone()),
                            None if *own_orders => Ok(named.limit_stand_in()),
                            None => Err(format!(
                                "Order {} not found; cancellation requires its row",
                                named.id
                            )),
                        }
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                job.calls = self.cancel_calls(cx, &orders, true)?.into();
                job.calls.extend(clears);
                job.keep_legs(stayed)?;
            }
            Command::CancelSymbolOrders { symbol, .. } => {
                let mut orders: Vec<_> = cx
                    .store
                    .orders()
                    .iter()
                    .filter(|o| o.symbol == *symbol)
                    .cloned()
                    .collect();
                let listed: HashSet<_> = orders.iter().map(native_id).collect();
                // A kept copy may have ended while the stream was down; the user did not
                // name it, so Bitget's "does not exist" ends it as done (TEAL-292).
                for kept in cx.store.lost_orders().filter(|o| o.symbol == *symbol) {
                    if let Some(kept) = self.routable_lost_order(cx.store, &kept.id) {
                        if !listed.contains(&native_id(kept)) {
                            job.settled_if_absent.insert(native_id(kept));
                            job.kept_unnamed.insert(native_id(kept));
                        }
                        orders.push(kept.clone());
                    }
                }
                // An acknowledged placement already reached by its row, under any id.
                let reached: HashSet<_> = orders
                    .iter()
                    .flat_map(|o| {
                        [
                            Some(&o.id),
                            o.parent_id.as_ref(),
                            o.client_order_id.as_ref(),
                        ]
                    })
                    .flatten()
                    .collect();
                job.calls = self.cancel_calls(cx, &orders, true)?.into();
                for (_, (_, call)) in self
                    .trading
                    .acknowledged
                    .iter()
                    .filter(|(id, (s, _))| s == symbol && !reached.contains(id))
                {
                    if call.path.is_empty() {
                        return Err(
                            "Bitget cancellation needs the acknowledged order's native identity"
                                .into(),
                        );
                    }
                    job.calls.push_back(call.clone());
                }
                // Reaches orders the store has not seen; their rows follow from the stream.
                if self.account.uta && !symbol.is_empty() {
                    job.calls.push_back(Planned {
                        path: paths::UTA_CANCEL_SYMBOL,
                        payload: Payload {
                            category: Some(self.product().to_uppercase()),
                            symbol: Some(symbol.clone()),
                            ..Payload::default()
                        },
                        effect: Effect::Cancel {
                            orders: Vec::new(),
                            idempotent_missing: false,
                        },
                    });
                }
            }
            Command::AmendOrder {
                id, price, amount, ..
            } => {
                let (id, price, amount) = (id.clone(), *price, *amount);
                self.plan_amend(cx, job, &id, price, amount)?;
            }
            Command::SetLeverage {
                symbol,
                leverage,
                side,
                ..
            } => {
                let m = cx.store.market(symbol).ok_or("unknown market")?;
                if !leverage.is_finite() || *leverage <= 0.0 {
                    return Err("invalid leverage".into());
                }
                let min = leverage_limit(m.limits.leverage.min, 1.0);
                let max = leverage_limit(m.limits.leverage.max, 20.0);
                let leverage = num::clamp_leverage(*leverage, min, max)?;
                let isolated_hedge = cx.store.hedged()
                    && cx
                        .store
                        .setting(symbol)
                        .is_some_and(|s| s.margin_type == Some(MarginType::Isolated));
                let requested_side = side.unwrap_or(PositionSide::Long);
                let side = isolated_hedge.then_some(requested_side);
                let side_text = (isolated_hedge || (self.inverse() && cx.store.hedged()))
                    .then_some(requested_side)
                    .map(|side| match side {
                        PositionSide::Long => "long",
                        PositionSide::Short => "short",
                    });
                let mut p = self.classic(cx, symbol)?;
                p.leverage = Some(Leverage::Text(num::format(leverage)));
                let path = if self.account.uta {
                    p = Payload {
                        category: Some(self.product().to_uppercase()),
                        symbol: Some(symbol.clone()),
                        coin: Some(self.coin().into()),
                        leverage: Some(Leverage::Text(num::format(leverage))),
                        pos_side: side_text,
                        ..Payload::default()
                    };
                    // Isolated hedge names both sides' leverage (25200 otherwise).
                    if isolated_hedge {
                        let setting = cx.store.setting(symbol);
                        let held = |kept: Option<f64>| num::format(kept.unwrap_or(leverage));
                        let (long, short) = if requested_side == PositionSide::Long {
                            (
                                num::format(leverage),
                                held(setting.and_then(|s| s.sell_leverage)),
                            )
                        } else {
                            (
                                held(setting.and_then(|s| s.buy_leverage)),
                                num::format(leverage),
                            )
                        };
                        p.margin_mode = Some(margin_text(MarginType::Isolated));
                        p.long_leverage = Some(long);
                        p.short_leverage = Some(short);
                    }
                    paths::UTA_SET_LEVERAGE
                } else {
                    p.hold_side = side_text;
                    paths::SET_LEVERAGE
                };
                job.calls.push_back(Planned {
                    path,
                    payload: p,
                    effect: Effect::Leverage {
                        symbol: symbol.clone(),
                        leverage,
                        side,
                    },
                });
            }
            Command::SetMarginType {
                symbol, isolated, ..
            } => {
                let margin = if *isolated {
                    MarginType::Isolated
                } else {
                    MarginType::Cross
                };
                let mut p = self.classic(cx, symbol)?;
                p.margin_mode = Some(margin_text(margin));
                let path = if self.account.uta {
                    p = Payload {
                        category: Some(self.product().to_uppercase()),
                        symbol: Some(symbol.clone()),
                        margin_mode: Some(margin_text(margin)),
                        leverage: Some(Leverage::Text(num::format(
                            cx.store.setting(symbol).map_or(1.0, |s| s.leverage),
                        ))),
                        ..Payload::default()
                    };
                    // Isolated hedge names both sides' leverage (25200 otherwise).
                    if margin == MarginType::Isolated && cx.store.hedged() {
                        p.leverage = None;
                        let setting = cx.store.setting(symbol);
                        let scalar = setting.map_or(1.0, |s| s.leverage);
                        p.long_leverage = Some(num::format(
                            setting.and_then(|s| s.buy_leverage).unwrap_or(scalar),
                        ));
                        p.short_leverage = Some(num::format(
                            setting.and_then(|s| s.sell_leverage).unwrap_or(scalar),
                        ));
                    }
                    paths::UTA_SET_LEVERAGE
                } else {
                    paths::SET_MARGIN
                };
                job.calls.push_back(Planned {
                    path,
                    payload: p,
                    effect: Effect::Margin {
                        symbol: symbol.clone(),
                        margin,
                    },
                });
            }
            Command::SetPositionMode { hedged, .. } => {
                let mode = if *hedged {
                    "hedge_mode"
                } else {
                    "one_way_mode"
                };
                let payload = if self.account.uta {
                    Payload {
                        hold_mode: Some(mode),
                        ..Payload::default()
                    }
                } else {
                    Payload {
                        product_type: Some(self.product().into()),
                        pos_mode: Some(mode),
                        ..Payload::default()
                    }
                };
                job.calls.push_back(Planned {
                    path: if self.account.uta {
                        paths::UTA_SET_MODE
                    } else {
                        paths::SET_MODE
                    },
                    payload,
                    effect: Effect::Mode(*hedged),
                });
            }
            // A nuke's: the product's every pending order, unseen ones included.
            Command::Venue {
                action: safe_cex_engine::VenueAction::CancelAccountOrders,
                ..
            } => {
                let (path, payload) = if self.account.uta {
                    let payload = Payload {
                        category: Some(self.product().to_uppercase()),
                        ..Payload::default()
                    };
                    (paths::UTA_CANCEL_SYMBOL, payload)
                } else {
                    let payload = Payload {
                        product_type: Some(self.product().into()),
                        margin_coin: (!self.inverse()).then(|| self.coin().into()),
                        ..Payload::default()
                    };
                    (paths::CANCEL_ALL, payload)
                };
                let plans = if self.account.uta {
                    Vec::new()
                } else {
                    // Classic cancel-all leaves plan orders; each type is cancelled product-wide.
                    NUKE_PLAN_TYPES
                        .iter()
                        .map(|plan| Payload {
                            plan_type: Some((*plan).into()),
                            ..payload.clone()
                        })
                        .collect()
                };
                for (path, payload) in std::iter::once((path, payload)).chain(
                    plans
                        .into_iter()
                        .map(|payload| (paths::CANCEL_PLAN, payload)),
                ) {
                    job.calls.push_back(Planned {
                        path,
                        payload,
                        effect: Effect::Cancel {
                            orders: Vec::new(),
                            idempotent_missing: false,
                        },
                    });
                }
            }
            _ => return Err("unsupported Bitget trading command".into()),
        }
        Ok(())
    }

    /// Bitget's refusal of a close beyond the position's unlocked size, worded
    /// as the action it needs. `client` names the refused order; without it only
    /// a batch whose closes share one side names that side.
    fn closable_refusal(
        &self,
        cx: &Cx<'_, Pending>,
        call: &Planned,
        message: &str,
        client: Option<&str>,
    ) -> Option<String> {
        if call.path != paths::BATCH_PLACE
            || !message
                .to_ascii_lowercase()
                .contains("not enough position is available")
        {
            return None;
        }
        let symbol = call.payload.symbol.as_deref()?;
        let rows = call.payload.order_list.as_deref()?;
        // A hedged close names its position's side; a one-way close sells a long.
        let closes_long = |o: &Payload| {
            (o.reduce_only == Some("YES") || o.trade_side == Some("close")).then(|| {
                if o.trade_side == Some("close") {
                    o.side == Some("buy")
                } else {
                    o.side == Some("sell")
                }
            })
        };
        let named = client.and_then(|client| {
            rows.iter()
                .find(|o| o.client_oid.as_deref() == Some(client))
        });
        let long = match named {
            Some(row) => closes_long(row),
            None => {
                let mut sides = rows.iter().filter_map(closes_long);
                let first = sides.next();
                first.filter(|long| sides.all(|other| other == *long))
            }
        };
        let side = match long {
            Some(true) => " long",
            Some(false) => " short",
            None => "",
        };
        // Numbers only from the split of the Store's admitted row for that side.
        let split = long.and_then(|long| {
            let side = if long {
                PositionSide::Long
            } else {
                PositionSide::Short
            };
            self.admitted_split(cx, symbol, side)
        });
        Some(match split {
            Some(split) => format!(
                "only {} of your {} {symbol}{side} position is free to close; {} is held by open close orders; cancel them first ({message})",
                num::format(split.available),
                num::format(split.total),
                num::format(split.locked)
            ),
            None => format!(
                "part of your {symbol}{side} position is held by open close orders; cancel them first ({message})"
            ),
        })
    }

    fn classic(&self, cx: &Cx<'_, Pending>, symbol: &str) -> Result<Payload, String> {
        Ok(Payload {
            symbol: Some(symbol.into()),
            product_type: Some(self.product().into()),
            margin_coin: Some(self.margin_coin(cx, symbol)?.into()),
            ..Payload::default()
        })
    }

    fn tpsl_trigger_selection(&self, order: &PlaceOrderOpts) -> Result<(), String> {
        let attached = order.take_profit.is_some() || order.stop_loss.is_some();
        let selections = [
            order.trigger_type,
            order.tp_trigger_type,
            order.sl_trigger_type,
        ];
        if (is_algo(order.kind) || attached)
            && selections.contains(&Some(StopTriggerType::IndexPrice))
        {
            return Err(
                "Bitget TP/SL cannot trigger from Index price. Choose Last or Mark price.".into(),
            );
        }
        if attached
            && !is_algo(order.kind)
            && selections.iter().any(Option::is_some)
            && !(self.account.detected && self.account.uta)
        {
            return Err("Bitget cannot choose a trigger price type for this entry’s TP/SL. Clear the trigger selection or use position TP/SL.".into());
        }
        Ok(())
    }

    /// The calls for `orders`. A row that rounds below one lot refuses them all (TEAL-1400).
    fn place_calls(
        &self,
        cx: &Cx<'_, Pending>,
        orders: &[PlaceOrderOpts],
    ) -> Result<Vec<Planned>, VenueError> {
        // Recheck the detected route after queued work or an account-mode change.
        for order in orders {
            self.tpsl_trigger_selection(order)?;
            // Refuses the whole command: an entry must not go out without its stop.
            if matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit) {
                let m = cx.store.market(&order.symbol).ok_or("unknown market")?;
                if let Some(refusal) = stop_below_lot(m, order.amount) {
                    return Err(refusal);
                }
            }
        }
        let hedged = cx.store.hedged();
        let (later, first): (Vec<_>, Vec<_>) = orders
            .iter()
            .filter(|o| !is_algo(o.kind))
            .partition(|o| rests_after_stop(o, orders, hedged));
        let mut calls = self.plain_calls(cx, &first)?;
        self.stop_calls(cx, orders, &mut calls)?;
        calls.extend(self.plain_calls(cx, &later)?);
        Ok(calls)
    }

    fn plain_calls(
        &self,
        cx: &Cx<'_, Pending>,
        orders: &[&PlaceOrderOpts],
    ) -> Result<Vec<Planned>, VenueError> {
        let mut calls = vec![];
        let mut groups: Vec<(String, Vec<Payload>)> = vec![];
        for &o in orders {
            let m = cx.store.market(&o.symbol).ok_or("unknown market")?;
            let total = num::adjust(o.amount, m.precision.amount);
            if total <= 0.0 {
                return Err(below_lot_refusal(m, o.amount));
            }
            let cap = self
                .order_caps
                .get(&o.symbol)
                .map_or(m.limits.amount.max, |caps| {
                    caps.for_order(m.limits.amount.max, o.kind == OrderType::Market)
                });
            let max = if cap > 0.0 && cap.is_finite() {
                floor_lot(cap, m.precision.amount)
            } else if cap == f64::INFINITY {
                total
            } else {
                return Err("Bitget market has no valid maximum order quantity".into());
            };
            if max <= 0.0 {
                return Err("Bitget maximum size is smaller than one lot".into());
            }
            let sizes =
                num::split_lots(total, max, m.limits.amount.min, m.precision.amount, 10_000)
                    .ok_or("Bitget order exceeds the split bound")?;
            if o.client_order_id.is_some() && sizes.len() > 1 {
                return Err("Bitget caller clientOrderId would split across native orders".into());
            }
            for size in sizes {
                let payload = self.normal_payload(cx, o, size)?;
                if self.account.uta {
                    calls.push(Planned {
                        path: paths::UTA_PLACE,
                        payload,
                        effect: Effect::Place { expected: 1 },
                    });
                } else if let Some((_, group)) =
                    groups.iter_mut().find(|(symbol, _)| symbol == &o.symbol)
                {
                    group.push(payload);
                } else {
                    groups.push((o.symbol.clone(), vec![payload]));
                }
            }
        }
        for (symbol, orders) in groups {
            for chunk in orders.chunks(50) {
                let mut payload = self.classic(cx, &symbol)?;
                payload.margin_mode = Some(margin_text(
                    cx.store
                        .setting(&symbol)
                        .and_then(|s| s.margin_type)
                        .unwrap_or(MarginType::Cross),
                ));
                payload.order_list = Some(chunk.to_vec());
                calls.push(Planned {
                    path: paths::BATCH_PLACE,
                    payload,
                    effect: Effect::Place {
                        expected: chunk.len(),
                    },
                });
            }
        }
        Ok(calls)
    }

    fn stop_calls(
        &self,
        cx: &Cx<'_, Pending>,
        orders: &[PlaceOrderOpts],
        calls: &mut Vec<Planned>,
    ) -> Result<(), String> {
        for o in orders.iter().filter(|o| is_algo(o.kind)) {
            let (path, payload) = if self.account.uta {
                let payload = if whole_position(o) {
                    Payload {
                        whole: Some(Box::new(o.clone())),
                        ..self.whole_payload(cx, o)?
                    }
                } else {
                    self.strategy_payload(cx, o, orders)?
                };
                (paths::UTA_STRATEGY, payload)
            } else {
                (
                    if o.kind == OrderType::TrailingStopLoss {
                        paths::PLACE_TRAILING
                    } else {
                        paths::PLACE_TPSL
                    },
                    self.algo_payload(cx, o, orders)?,
                )
            };
            calls.push(Planned {
                path,
                payload,
                effect: Effect::Place { expected: 1 },
            });
        }
        Ok(())
    }

    fn normal_payload(
        &self,
        cx: &Cx<'_, Pending>,
        o: &PlaceOrderOpts,
        amount: f64,
    ) -> Result<Payload, String> {
        let m = cx.store.market(&o.symbol).ok_or("unknown market")?;
        let reduce = o.reduce_only.unwrap_or(false);
        let hedge = cx.store.hedged();
        let mut p = Payload {
            client_oid: Some(o.client_order_id.clone().map_or_else(|| mint(cx), Ok)?),
            price: o
                .price
                .filter(|_| o.kind != OrderType::Market)
                .map(|v| number(v, m.precision.price)),
            side: Some(side_text(if hedge && reduce && !self.account.uta {
                o.side.opposite()
            } else {
                o.side
            })),
            order_type: Some(if o.kind == OrderType::Limit {
                "limit"
            } else {
                "market"
            }),
            part: Some(Part {
                side: o.side,
                reducing: reduces(o),
                amount,
            }),
            ..Payload::default()
        };
        if self.account.uta {
            p.category = Some(self.product().to_uppercase());
            p.symbol = Some(o.symbol.clone());
            p.qty = Some(num::format(amount));
            p.pos_side = hedge.then_some(if reduce {
                protected_side(o.side)
            } else {
                opening_side(o.side)
            });
            p.margin_mode = Some(margin_text(
                cx.store
                    .setting(&o.symbol)
                    .and_then(|s| s.margin_type)
                    .unwrap_or(MarginType::Cross),
            ));
            p.reduce_only = (!hedge).then_some(if reduce { "yes" } else { "no" });
            p.time_in_force = (o.kind == OrderType::Limit).then_some(tif(o.time_in_force));
            p.take_profit = o.take_profit.map(|v| number(v, m.precision.price));
            p.stop_loss = o.stop_loss.map(|v| number(v, m.precision.price));
            p.tp_trigger_by = o
                .take_profit
                .map(|_| uta_trigger(o.tp_trigger_type.or(o.trigger_type)));
            p.sl_trigger_by = o
                .stop_loss
                .map(|_| uta_trigger(o.sl_trigger_type.or(o.trigger_type)));
            p.tp_order_type = o.take_profit.map(|_| "market");
            p.sl_order_type = o.stop_loss.map(|_| "market");
        } else {
            p.size = Some(num::format(amount));
            p.trade_side = hedge.then_some(if reduce { "close" } else { "open" });
            p.force = (o.kind == OrderType::Limit).then_some(tif(o.time_in_force));
            p.reduce_only = (!hedge).then_some(if reduce { "YES" } else { "NO" });
            p.preset_stop_surplus_price = o.take_profit.map(|v| number(v, m.precision.price));
            p.preset_stop_loss_price = o.stop_loss.map(|v| number(v, m.precision.price));
        }
        Ok(diagnostic_payload(o, p))
    }

    /// The plan type and size of a TP/SL. `batch` is what is sent with it: its entries are open
    /// by the time the stop is sent, and its closing orders take from what the stop may close.
    fn plan_size(
        &self,
        cx: &Cx<'_, Pending>,
        o: &PlaceOrderOpts,
        batch: &[PlaceOrderOpts],
    ) -> Result<(String, f64, Option<StopCover>), String> {
        let m = cx.store.market(&o.symbol).ok_or("unknown market")?;
        let lot = m.precision.amount;
        let is_take_profit = o.kind == OrderType::TakeProfit;
        let protected = protected_position(o.side);
        let open_size = |is_protected: bool| -> Result<f64, String> {
            let Some(position) = cx.store.positions().iter().find(|p| {
                p.symbol == o.symbol && (p.side == protected) == is_protected && p.contracts > 0.0
            }) else {
                return Ok(0.0);
            };
            let size = if self.inverse() {
                position.notional
            } else {
                position.contracts
            };
            let capacity = floor_lot(size, lot);
            if !size.is_finite() || !capacity.is_finite() {
                return Err("Position size is unknown".into());
            }
            Ok(capacity)
        };
        let capacity = open_size(true)?;
        // Only a typed 0 means the whole position.
        if let Some(refusal) = stop_below_lot(m, o.amount) {
            return Err(refusal.message);
        }
        let requested = num::adjust(o.amount, lot);
        // No position seen yet keeps the typed size: an entry sent just before can fill first, and a
        // whole-position stop would then close all of it. Bitget refuses either while flat (31008).
        let mut size = if o.amount == 0.0 {
            0.0
        } else if capacity < m.precision.amount {
            requested
        } else {
            requested.min(capacity)
        };
        let mut cover = None;
        let hedged = cx.store.hedged();
        let (mut entries, mut closes) = (0.0, 0.0);
        for other in batch.iter().filter(|other| {
            other.symbol == o.symbol
                && !is_algo(other.kind)
                && !rests_after_stop(other, batch, hedged)
        }) {
            let part = Part {
                side: other.side,
                reducing: reduces(other),
                amount: num::adjust(other.amount, lot),
            };
            if part.closes(o.side, hedged) {
                closes += part.amount;
            } else if part.opens(o.side) {
                entries += part.amount;
            }
        }
        if o.amount != 0.0 && entries + closes > 0.0 {
            // One-way: an opposite position is closed by the entries first.
            let opposite = if hedged { 0.0 } else { open_size(false)? };
            let sized = StopCover {
                side: o.side,
                is_take_profit,
                requested,
                lot,
                held: capacity - opposite - closes,
                entries,
                retried: false,
            };
            // Under one lot the size stays as it was: a sized stop never becomes a whole one here.
            if let Some(full) = sized.full() {
                size = full;
                cover = Some(sized);
            }
        }
        let plan = match (size > 0.0, is_take_profit) {
            (true, true) => "profit_plan",
            (true, false) => "loss_plan",
            (false, true) => "pos_profit",
            (false, false) => "pos_loss",
        };
        Ok((plan.into(), size, cover))
    }

    /// Says which part of a stop's size its smaller second send left without one.
    fn note_uncovered(&self, cx: &mut Cx<'_, Pending>, call: &Planned) {
        let Some(cover) = call.payload.cover.filter(|cover| cover.retried) else {
            return;
        };
        let symbol = call.payload.symbol.as_deref().unwrap_or_default();
        let sent = cover.fit(cover.held);
        let missing = num::adjust(cover.full().unwrap_or(sent) - sent, cover.lot);
        if missing <= 0.0 {
            return;
        }
        let (leg, unit) = self.stop_words(cx, symbol, &cover);
        let message = format!(
            "Your {symbol} {leg} covers {} {unit}. The other {} {unit} has no {leg}. Check your position and add one if you need it.",
            num::format(sent),
            num::format(missing),
        );
        cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, message);
    }

    /// A refused stop whose smaller second send did not land either: nothing covers it.
    fn note_gap(&self, cx: &mut Cx<'_, Pending>, gap: Option<(String, StopCover)>, unknown: bool) {
        let Some((symbol, cover)) = gap else {
            return;
        };
        let (leg, unit) = self.stop_words(cx, &symbol, &cover);
        let size = num::format(cover.full().unwrap_or(cover.requested));
        let message = if unknown {
            format!(
                "We couldn’t confirm your {symbol} {leg}, so {size} {unit} may have no {leg}. Check your open orders and position."
            )
        } else {
            format!(
                "Your {symbol} {leg} was not placed, so {size} {unit} has no {leg}. Check your position and add one."
            )
        };
        cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, message);
    }

    /// The legs behind a failed stop or resting close do not depend on it: the failure is kept
    /// and reported once they are sent. The failed leg itself is never sent again.
    fn keep_failure(&self, cx: &mut Cx<'_, Pending>, job: &mut Job, error: VenueError) {
        let gap = job.gap.take();
        self.note_gap(cx, gap, error.outcome == Some(Outcome::Unknown));
        job.failures.push(error);
    }

    /// The engine's bound on the remaining legs ran out: say what was not sent.
    pub(crate) fn placement_expired(
        &mut self,
        owner: safe_cex_engine::request_context::Owner,
        mut error: VenueError,
    ) -> VenueError {
        let Some(job) = (self.trading.active.as_mut())
            .filter(|job| job.plan.as_ref().is_some_and(|plan| plan.owner() == owner))
        else {
            return error;
        };
        error.message = "Bitget did not answer in time".into();
        error = job.take_failures(Some(error)).expect("the expiry itself");
        if let Some(unsent) = job.unsent_legs() {
            error.message = safe_cex_engine::error::join_note(&error.message, &unsent);
        }
        error.presents = true;
        error
    }

    fn stop_words(
        &self,
        cx: &Cx<'_, Pending>,
        symbol: &str,
        cover: &StopCover,
    ) -> (&'static str, String) {
        let unit = cx.store.market(symbol).map_or_else(String::new, |market| {
            if self.inverse() {
                market.quote.clone()
            } else {
                market.base.clone()
            }
        });
        let leg = if cover.is_take_profit {
            "take profit"
        } else {
            "stop loss"
        };
        (leg, unit)
    }

    fn algo_payload(
        &self,
        cx: &Cx<'_, Pending>,
        o: &PlaceOrderOpts,
        batch: &[PlaceOrderOpts],
    ) -> Result<Payload, String> {
        let m = cx.store.market(&o.symbol).ok_or("unknown market")?;
        let mut p = self.classic(cx, &o.symbol)?;
        p.client_oid = Some(o.client_order_id.clone().map_or_else(|| mint(cx), Ok)?);
        p.reduce_only = (!cx.store.hedged()).then_some("YES");
        p.trigger_price = o.stop_trigger().map(|v| number(v, m.precision.price));
        p.execute_price = o.stop_limit_price().map(|v| number(v, m.precision.price));
        p.trigger_type = Some(trigger(if o.kind == OrderType::TakeProfit {
            o.tp_trigger_type.or(o.trigger_type)
        } else {
            o.sl_trigger_type.or(o.trigger_type)
        }));
        if o.kind == OrderType::TrailingStopLoss {
            let (size, _, ratio) = self.trailing_values(cx, o, None)?;
            p.size = Some(num::format(size));
            p.plan_type = Some("track_plan".into());
            p.side = Some(side_text(if cx.store.hedged() {
                o.side.opposite()
            } else {
                o.side
            }));
            p.trade_side = cx.store.hedged().then_some("close");
            p.order_type = Some("market");
            p.margin_mode = Some(margin_text(
                cx.store
                    .setting(&o.symbol)
                    .and_then(|s| s.margin_type)
                    .unwrap_or(MarginType::Cross),
            ));
            p.callback_ratio = Some(num::format(ratio));
        } else {
            let (plan, size, cover) = self.plan_size(cx, o, batch)?;
            p.cover = cover;
            if size == 0.0 && o.stop_limit_price().is_some() {
                return Err(stop_limit_size_unknown());
            }
            p.plan_type = Some(plan);
            p.size = (size > 0.0).then(|| num::format(size));
            p.hold_side = Some(if cx.store.hedged() {
                protected_side(o.side)
            } else if o.side == OrderSide::Sell {
                "buy"
            } else {
                "sell"
            });
        }
        Ok(diagnostic_payload(o, p))
    }

    fn trailing_values(
        &self,
        cx: &Cx<'_, Pending>,
        o: &PlaceOrderOpts,
        retained: Option<(&str, f64)>,
    ) -> Result<(f64, f64, f64), String> {
        let m = cx.store.market(&o.symbol).ok_or("unknown market")?;
        let stop = o
            .price
            .filter(|p| p.is_finite() && *p > 0.0)
            .ok_or("Bitget trailing stop requires a positive trigger price")?;
        let size = num::adjust(o.amount, m.precision.amount);
        if !size.is_finite() || size <= 0.0 {
            return Err("Bitget trailing stop requires an explicit positive size".into());
        }
        if let Some((kind, variance)) = retained {
            if !variance.is_finite()
                || variance <= 0.0
                || !matches!(kind, "ratio" | "distance")
                || (!self.account.uta && (kind != "ratio" || variance > 10.0))
            {
                return Err(
                    "Bitget native trailing parameters are invalid; refresh before editing".into(),
                );
            }
            return Ok((size, variance, variance));
        }
        let ticker = cx
            .store
            .ticker(&o.symbol)
            .filter(|t| t.last.is_finite() && t.last > 0.0)
            .ok_or("Bitget trailing stop requires a positive ticker")?;
        let distance = num::adjust((ticker.last - stop).abs(), m.precision.price);
        if !distance.is_finite() || distance <= 0.0 {
            return Err("Bitget trailing distance must be at least one price tick".into());
        }
        let ratio = num::adjust(distance * 100.0 / ticker.last, 0.1);
        if !self.account.uta && (!ratio.is_finite() || ratio <= 0.0 || ratio > 10.0) {
            return Err(
                "Bitget trailing callback percentage must be greater than zero and at most 10"
                    .into(),
            );
        }
        Ok((size, distance, ratio))
    }

    /// The first trailing stop this command measures from an old price: its symbol.
    fn old_trailing_price(&self, cx: &Cx<'_, Pending>, intent: &Command) -> Option<String> {
        let measured: Vec<&str> = match intent {
            Command::PlaceOrders { orders, .. } => orders
                .iter()
                .filter(|order| order.kind == OrderType::TrailingStopLoss)
                .map(|order| order.symbol.as_str())
                .collect(),
            // An amend that keeps its trigger keeps its retained distance.
            Command::AmendOrder {
                id, price: Some(_), ..
            } => cx
                .store
                .order(id)
                .filter(|order| order.kind == OrderType::TrailingStopLoss)
                .map(|order| order.symbol.as_str())
                .into_iter()
                .collect(),
            _ => return None,
        };
        measured
            .into_iter()
            .find(|symbol| self.ticker_stale(cx.store, symbol, cx.now))
            .map(str::to_owned)
    }

    fn strategy_payload(
        &self,
        cx: &Cx<'_, Pending>,
        o: &PlaceOrderOpts,
        batch: &[PlaceOrderOpts],
    ) -> Result<Payload, String> {
        self.strategy_payload_with_trailing(cx, o, None, batch)
    }

    /// Bitget keeps one whole-position TP/SL per side and placing another replaces both its
    /// legs, so the leg this order does not set is sent again (live, 2026-12-24).
    fn whole_payload(&self, cx: &Cx<'_, Pending>, o: &PlaceOrderOpts) -> Result<Payload, String> {
        let mut payload = self.strategy_payload(cx, o, &[])?;
        let sized = payload.clone();
        payload.tpsl_mode = Some("full");
        payload.qty = None;
        payload.client_oid.clone_from(&o.client_order_id);
        Ok(if self.add_other_leg(cx.store, cx.now, o, &mut payload)? {
            payload
        } else {
            sized
        })
    }

    /// False when the resting orders cannot be told apart, so none may be replaced.
    fn add_other_leg(
        &self,
        store: &safe_cex_engine::Store,
        now: f64,
        o: &PlaceOrderOpts,
        payload: &mut Payload,
    ) -> Result<bool, String> {
        let other = if o.kind == OrderType::StopLoss {
            OrderType::TakeProfit
        } else {
            OrderType::StopLoss
        };
        let recent = whole_slot(payload)
            .and_then(|slot| self.trading.whole_placed.get(&slot))
            .filter(|placed| {
                now - placed.at < WHOLE_ROW_WAIT_MS && !self.order_terminal(&placed.id)
            });
        if let Some(recent) = recent {
            payload.copy_leg(&recent.payload, other);
            return Ok(true);
        }
        let contracts = store
            .positions()
            .iter()
            .find(|p| {
                p.symbol == o.symbol
                    && (!store.hedged() || p.side == protected_position(o.side))
                    && p.contracts > 0.0
            })
            .map_or(0.0, |p| p.contracts);
        let resting: Vec<_> = store
            .orders()
            .iter()
            .filter(|row| {
                row.symbol == o.symbol
                    && row.side == o.side
                    && row.kind == other
                    && matches!(row.status, OrderStatus::Open | OrderStatus::Canceling)
                    && self
                        .account
                        .plans
                        .get(&row.id)
                        .is_some_and(|plan| plan == "uta_tpsl")
            })
            .collect();
        if let Some(leg) = resting.iter().find(|row| row.amount == 0.0) {
            strategy_leg(payload, leg)?;
            return Ok(true);
        }
        // One Bitget named itself (its app, or an entry's own TP/SL) never says which kind it is.
        // Limit: only a size exactly equal to the position's counts. If the position changes before
        // the row does, a whole-position leg is missed here and Bitget drops it.
        let mut unmarked = resting.iter().filter(|row| {
            row.amount == contracts
                && row
                    .client_order_id
                    .as_ref()
                    .is_none_or(|client| *client == native_id(row))
        });
        if let Some(leg) = unmarked.next() {
            if unmarked.next().is_some() {
                return Ok(false);
            }
            strategy_leg(payload, leg)?;
            payload.copied_from = Some((native_id(leg), other));
        }
        Ok(true)
    }

    fn strategy_payload_with_trailing(
        &self,
        cx: &Cx<'_, Pending>,
        o: &PlaceOrderOpts,
        retained: Option<(&str, f64)>,
        batch: &[PlaceOrderOpts],
    ) -> Result<Payload, String> {
        if o.kind == OrderType::TrailingStopLoss {
            let (size, distance, _) = self.trailing_values(cx, o, retained)?;
            let m = cx.store.market(&o.symbol).ok_or("unknown market")?;
            return Ok(diagnostic_payload(
                o,
                Payload {
                    category: Some(self.product().to_uppercase()),
                    symbol: Some(o.symbol.clone()),
                    kind: Some("trailing_stop"),
                    side: Some(side_text(o.side)),
                    pos_side: cx.store.hedged().then_some(protected_side(o.side)),
                    qty: Some(num::format(size)),
                    reduce_only: (!cx.store.hedged()).then_some("yes"),
                    margin_mode: Some(margin_text(
                        cx.store
                            .setting(&o.symbol)
                            .and_then(|s| s.margin_type)
                            .unwrap_or(MarginType::Cross),
                    )),
                    // UTA only accepts clientOid for tpsl. Distance avoids an
                    // undocumented ratio unit conversion and keeps chart prices exact.
                    trailing_stop_params: Some(vec![TrailingParams {
                        activation_price: number(
                            o.price.ok_or("trailing price is required")?,
                            m.precision.price,
                        ),
                        activation_type: uta_trigger(o.sl_trigger_type.or(o.trigger_type)),
                        trail_type: if retained.is_some_and(|(kind, _)| kind == "ratio") {
                            "ratio"
                        } else {
                            "distance"
                        },
                        trail_variance: num::format(distance),
                        pre_order_type: "market",
                    }]),
                    ..Payload::default()
                },
            ));
        }
        if !matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit) {
            return Err("unsupported Bitget UTA strategy type".into());
        }
        let m = cx.store.market(&o.symbol).ok_or("unknown market")?;
        let (_, mut size, cover) = self.plan_size(cx, o, batch)?;
        if size == 0.0 && o.stop_limit_price().is_some() {
            return Err(stop_limit_size_unknown());
        }
        if size == 0.0 {
            size = cx
                .store
                .positions()
                .iter()
                .find(|p| {
                    p.symbol == o.symbol
                        && (!cx.store.hedged() || p.side == protected_position(o.side))
                        && p.contracts > 0.0
                })
                .map_or(0.0, |p| num::adjust(p.contracts, m.precision.amount));
        }
        let mut p = Payload {
            category: Some(self.product().to_uppercase()),
            symbol: Some(o.symbol.clone()),
            kind: Some("tpsl"),
            side: Some(side_text(o.side)),
            // One-way too: Bitget refuses a tpsl without it, 40019.
            pos_side: Some(protected_side(o.side)),
            tpsl_mode: Some(if size > 0.0 { "partial" } else { "full" }),
            qty: (size > 0.0).then(|| num::format(size)),
            cover,
            reduce_only: Some("yes"),
            // The mark reads back as amount 0, so only `whole_payload` may send it.
            client_oid: Some(
                o.client_order_id
                    .clone()
                    .filter(|client| !is_whole_tag(client))
                    .map_or_else(|| mint(cx), Ok)?,
            ),
            // Without it an isolated position is not found: 31008.
            margin_mode: (cx.store.setting(&o.symbol).and_then(|s| s.margin_type)
                == Some(MarginType::Isolated))
            .then(|| margin_text(MarginType::Isolated)),
            ..Payload::default()
        };
        let trigger = o.stop_trigger().map(|v| number(v, m.precision.price));
        let limit = o.stop_limit_price().map(|v| number(v, m.precision.price));
        let execution = Some(if limit.is_some() { "limit" } else { "market" });
        if o.kind == OrderType::TakeProfit {
            p.take_profit = trigger;
            p.tp_trigger_by = Some(uta_trigger(o.tp_trigger_type.or(o.trigger_type)));
            p.tp_order_type = execution;
            p.tp_limit_price = limit;
        } else {
            p.stop_loss = trigger;
            p.sl_trigger_by = Some(uta_trigger(o.sl_trigger_type.or(o.trigger_type)));
            p.sl_order_type = execution;
            p.sl_limit_price = limit;
        }
        Ok(diagnostic_payload(o, p))
    }

    /// Which cancels one request can hold: a Classic batch of one symbol's plain orders.
    pub(crate) fn shared_cancel(&self, order: &Order) -> CancelGroup {
        if self.account.uta || is_algo(order.kind) {
            return CancelGroup::ALONE;
        }
        CancelGroup {
            key: 1,
            max: CANCEL_BATCH_LIMIT,
            one_symbol: true,
        }
    }

    fn cancel_calls(
        &self,
        cx: &Cx<'_, Pending>,
        orders: &[Order],
        idempotent_missing: bool,
    ) -> Result<Vec<Planned>, String> {
        let mut calls = vec![];
        let mut normal: Vec<(String, Vec<Order>)> = vec![];
        let mut seen = HashSet::new();
        for order in orders {
            let id = native_id(order);
            let strategy = is_algo(order.kind)
                && (order.parent_id.is_none()
                    || self
                        .account
                        .plans
                        .get(&order.id)
                        .is_some_and(|p| p == "uta_tpsl"));
            if !seen.insert((strategy, id.clone())) {
                continue;
            }
            if self.account.uta
                && strategy
                && let Some(kept) = cx.store.orders().iter().find(|row| {
                    native_id(row) == id
                        && row.kind != order.kind
                        && row.status == OrderStatus::Open
                        && !orders.iter().any(|named| named.id == row.id)
                        && (self.trading.unanswered_legs.get(&row.id))
                            .is_none_or(|until| *until <= cx.now)
                })
            {
                // This leg is gone already, so nothing is left to send for it.
                if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
                    continue;
                }
                // Cancelling the order itself would end the leg nobody asked to cancel.
                let mut payload = Payload {
                    order_id: Some(id),
                    ..Payload::default()
                };
                strategy_leg(&mut payload, kept)?;
                payload.drop_leg(order.kind);
                calls.push(Planned {
                    path: paths::UTA_MODIFY_STRATEGY,
                    payload,
                    effect: Effect::ProtectiveAmend {
                        sources: vec![kept.clone()],
                        updated: vec![],
                        cleared: vec![order.id.clone()],
                    },
                });
            } else if self.account.uta {
                let payload = Payload {
                    category: (!strategy).then(|| self.product().to_uppercase()),
                    order_id: (!order
                        .client_order_id
                        .as_ref()
                        .is_some_and(|client| client == &id))
                    .then_some(id),
                    client_oid: order.client_order_id.clone(),
                    ..Payload::default()
                };
                calls.push(Planned {
                    path: if strategy {
                        paths::UTA_CANCEL_STRATEGY
                    } else {
                        paths::UTA_CANCEL
                    },
                    payload,
                    effect: Effect::Cancel {
                        orders: related(orders, order),
                        idempotent_missing: strategy && idempotent_missing,
                    },
                });
            } else if strategy {
                let mut payload = self.classic(cx, &order.symbol)?;
                payload.order_id_list = Some(vec![CancelId { order_id: id }]);
                payload.plan_type = Some(
                    self.account
                        .plans
                        .get(&order.id)
                        .and_then(|v| plan_type(v))
                        .unwrap_or_else(|| fallback_plan(order))
                        .into(),
                );
                calls.push(Planned {
                    path: paths::CANCEL_PLAN,
                    payload,
                    effect: Effect::Cancel {
                        orders: vec![order.clone()],
                        idempotent_missing: false,
                    },
                });
            } else if let Some((_, rows)) = normal.iter_mut().find(|(s, _)| s == &order.symbol) {
                rows.push(order.clone());
            } else {
                normal.push((order.symbol.clone(), vec![order.clone()]));
            }
        }
        let mut normal_calls = vec![];
        for (symbol, rows) in normal {
            for chunk in rows.chunks(CANCEL_BATCH_LIMIT) {
                let mut p = self.classic(cx, &symbol)?;
                p.order_id_list = Some(
                    chunk
                        .iter()
                        .map(|o| CancelId {
                            order_id: native_id(o),
                        })
                        .collect(),
                );
                normal_calls.push(Planned {
                    path: paths::BATCH_CANCEL,
                    payload: p,
                    effect: Effect::Cancel {
                        orders: chunk.iter().flat_map(|o| related(orders, o)).collect(),
                        idempotent_missing: false,
                    },
                });
            }
        }
        normal_calls.extend(calls);
        Ok(normal_calls)
    }

    pub(crate) fn trading_seed_reference(&mut self, symbol: &str, last: f64, at: f64) {
        self.trading
            .references
            .entry(symbol.into())
            .or_default()
            .last
            .get_or_insert((last, at));
    }

    pub(crate) fn observe_protective_quote(
        &mut self,
        symbol: &str,
        last: Option<f64>,
        mark: Option<f64>,
        at: f64,
    ) {
        if last.is_some() || mark.is_some() {
            // Borrow the usual seeded symbol instead of allocating a lookup key per ticker.
            if let Some(quote) = self.trading.references.get_mut(symbol) {
                quote.update(last, mark, at);
            } else {
                self.trading
                    .references
                    .entry(symbol.into())
                    .or_default()
                    .update(last, mark, at);
            }
        }
    }

    pub(crate) fn protective_release_veto(
        &self,
        store: &safe_cex_engine::Store,
        pending: &Pending,
        release: &safe_cex_engine::request_context::HttpRelease,
    ) -> Result<(), VenueError> {
        let Pending::Trade(request) = pending else {
            return Ok(());
        };
        let sources = match &request.call.effect {
            Effect::ProtectiveAmend { sources, .. } => Some(sources),
            Effect::Amend { presets, .. } if !presets.is_empty() => Some(presets),
            _ => None,
        };
        if let Some(sources) = sources {
            let unchanged = sources.iter().all(|source| {
                store.order(&source.id).is_some_and(|current| {
                    let mut expected = source.clone();
                    // An identical refresh changes its receipt, not the native amendment.
                    expected.last_update = current.last_update;
                    current == &expected
                })
            });
            if !unchanged {
                return Err(VenueError::new(
                    "Bitget protective edit source changed; no amendment sent, refresh before editing",
                )
                .kind(ErrorKind::InvalidInput)
                .outcome(Outcome::NotSent));
            }
        }
        let payload = &request.call.payload;
        if let Some(order) = payload.whole.as_deref()
            && payload.tpsl_mode == Some("full")
        {
            let mut now = payload.clone();
            now.forget_leg(if order.kind == OrderType::StopLoss {
                OrderType::TakeProfit
            } else {
                OrderType::StopLoss
            });
            if self.add_other_leg(store, release.time.raw_ms, order, &mut now) != Ok(true)
                || now.legs() != payload.legs()
            {
                let mut error = VenueError::new(format!(
                    "Your {} order was not placed: the position's other stop or take profit changed at the same time. Try again",
                    order.symbol
                ))
                .kind(ErrorKind::InvalidInput)
                .outcome(Outcome::NotSent);
                error.presents = true;
                return Err(error);
            }
        }
        // Sizing one leg of a whole-position pair takes it off by an edit, not a cancel.
        let (Effect::Cancel { .. } | Effect::ProtectiveAmend { .. }) = &request.call.effect else {
            return Ok(());
        };
        let Some(job) = self.trading.active.as_ref() else {
            return Ok(());
        };
        // Taking a copied leg off a put-back edits nothing the guard watches.
        if !request.call.trims_copied_leg()
            && job.id == request.command
            && job
                .plan
                .as_ref()
                .is_some_and(|plan| plan.owner() == request.context.owner())
            && let Some(guard) = &job.guard
        {
            if guard
                .trailing
                .iter()
                .any(|(id, retained)| self.account.trailing.get(id) != Some(retained))
            {
                return Err(crate::protective::refusal());
            }
            guard.validate(
                store,
                // Quote receipts use scheduling time; corrected protocol UTC cannot age them.
                release.time.raw_ms,
                self.trading.references.get(&guard.sources[0].symbol),
            )?;
            let source = &guard.sources[0];
            let minimum = self
                .trading
                .min_order_value
                .get(&source.symbol)
                .copied()
                .unwrap_or(0.0);
            if !source.reduce_only
                && guard.size > 0.0
                && let Some(entry) = guard.entry_price
                && guard.size * entry < minimum
            {
                return Err(crate::protective::refusal());
            }
        }
        Ok(())
    }

    fn plan_amend(
        &self,
        cx: &Cx<'_, Pending>,
        job: &mut Job,
        id: &str,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<(), VenueError> {
        let order = cx
            .store
            .order(id)
            .cloned()
            .ok_or("Bitget order not found")?;
        if matches!(
            order.status,
            OrderStatus::Closed | OrderStatus::Canceled | OrderStatus::Canceling
        ) {
            return Err("Bitget order is terminal or canceling; refresh before amending".into());
        }
        if self.presets_unread(&native_id(&order)) {
            return Err(not_sent(presets::UNREAD));
        }
        let m = cx.store.market(&order.symbol).ok_or("unknown market")?;
        let next_price = num::adjust(price.unwrap_or(order.price), m.precision.price);
        let next_amount = num::adjust(amount.unwrap_or(order.amount), m.precision.amount);
        if !next_price.is_finite()
            || next_price <= 0.0
            || !next_amount.is_finite()
            || next_amount < 0.0
        {
            return Err("invalid Bitget amendment".into());
        }
        let linked: Vec<_> = cx
            .store
            .orders()
            .iter()
            .filter(|o| native_id(o) == native_id(&order))
            .cloned()
            .collect();
        let standalone = is_algo(order.kind)
            && (order.parent_id.is_none()
                || self
                    .account
                    .plans
                    .get(&order.id)
                    .is_some_and(|p| p == "uta_tpsl"));
        let moving = self
            .account
            .plans
            .get(&order.id)
            .is_some_and(|plan| plan == "moving_plan");
        if standalone && !self.account.uta && order.kind == OrderType::TrailingStopLoss && !moving {
            let mut opts = place_opts(&order);
            opts.price = Some(next_price);
            opts.amount = next_amount;
            let retained = if price.is_none() {
                Some(self.account.trailing.get(&order.id)
                    .map(|(kind, variance)| (kind.as_str(), *variance))
                    .ok_or("Bitget native trailing parameters are unavailable; refresh before editing")?)
            } else {
                None
            };
            let (_, _, ratio) = self.trailing_values(cx, &opts, retained)?;
            job.calls.push_back(Planned {
                path: "/api/v2/mix/order/modify-plan-order",
                payload: diagnostic_payload(
                    &opts,
                    Payload {
                        product_type: Some(self.product().into()),
                        order_id: Some(native_id(&order)),
                        new_size: amount.map(|_| num::format(next_amount)),
                        new_trigger_price: price.map(|_| num::format(next_price)),
                        new_callback_ratio: Some(num::format(ratio)),
                        ..Payload::default()
                    },
                ),
                effect: Effect::Place { expected: 1 },
            });
            return Ok(());
        }
        if standalone && !self.account.uta {
            let mut p = self.classic(cx, &order.symbol)?;
            p.order_id = Some(native_id(&order));
            p.trigger_price = Some(num::format(next_price));
            p.trigger_type = Some(trigger(order.trigger_type));
            if moving {
                let (kind, rate) = self
                    .account
                    .trailing
                    .get(&order.id)
                    .filter(|(kind, rate)| {
                        kind == "ratio" && rate.is_finite() && *rate > 0.0 && *rate <= 10.0
                    })
                    .ok_or(
                        "Bitget native moving-plan range is unavailable; refresh before editing",
                    )?;
                debug_assert_eq!(kind, "ratio");
                p.range_rate = Some(num::format(*rate));
            } else {
                // Even its own plan row did not say: a guess could turn a limit stop into market.
                let execution = self
                    .account
                    .execution_prices
                    .get(&order.id)
                    .copied()
                    .ok_or_else(execution_unavailable)?;
                p.execute_price = Some(num::format(execution));
            }
            p.size = Some(if amount.is_some_and(|a| a > 0.0) {
                num::format(next_amount)
            } else if order.amount > 0.0 {
                number(order.amount, m.precision.amount)
            } else {
                String::new()
            });
            job.calls.push_back(Planned {
                path: paths::MODIFY_TPSL,
                payload: diagnostic_payload(&place_opts(&order), p),
                effect: Effect::Place { expected: 1 },
            });
            return Ok(());
        }
        let attached = linked.iter().find(|o| o.kind == OrderType::Limit);
        if !self.account.uta
            && matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
            && amount.is_none()
            && attached.is_some_and(|parent| parent.filled == 0.0)
        {
            let parent = attached.expect("an attached entry");
            let mut presets = [OrderType::StopLoss, OrderType::TakeProfit].map(|kind| {
                self.live_preset(parent, &linked, kind).ok_or(
                    "Bitget TP/SL wasn’t changed: the entry’s TP/SL isn’t confirmed. Refresh Open Orders and try again.",
                )
            });
            let edited = usize::from(order.kind == OrderType::TakeProfit);
            match presets[edited] {
                Ok(Some(_)) => {}
                Ok(None) => return Err("Bitget TP/SL wasn’t changed: the entry no longer carries it. Refresh Open Orders and try again.".into()),
                Err(unproven) => return Err(unproven.into()),
            }
            presets[edited] = Ok(Some(next_price));
            let [stop_loss, take_profit] = presets;
            let (stop_loss, take_profit) = (stop_loss?, take_profit?);
            let mut payload = self.classic(cx, &order.symbol)?;
            payload.order_id = Some(native_id(&order));
            payload.new_client_oid = Some(mint(cx)?);
            payload.new_preset_stop_loss_price = stop_loss.map(num::format);
            payload.new_preset_stop_surplus_price = take_profit.map(num::format);
            let mut updated = linked.clone();
            for row in &mut updated {
                if row.id == id {
                    row.price = next_price;
                }
                row.stop_loss = stop_loss;
                row.take_profit = take_profit;
            }
            job.calls.push_back(Planned {
                path: paths::MODIFY_ORDER,
                payload,
                effect: Effect::ProtectiveAmend {
                    sources: linked,
                    updated,
                    cleared: Vec::new(),
                },
            });
            return Ok(());
        }
        // A whole-position stop holds no size: its edit sends none, and it keeps following
        // the position (live, 2026-12-24).
        let whole = order.amount == 0.0 && next_amount == 0.0;
        if standalone
            && self.account.uta
            && order.kind != OrderType::TrailingStopLoss
            && (whole || order.amount > 0.0 && amount != Some(0.0))
        {
            if !whole
                && (next_amount <= 0.0
                    || next_amount < m.limits.amount.min
                    || next_amount > m.limits.amount.max)
            {
                return Err(
                    "Bitget amended size is outside market limits; the stop is unchanged".into(),
                );
            }
            let mut payload = Payload {
                order_id: Some(native_id(&order)),
                qty: (!whole).then(|| num::format(next_amount)),
                ..Payload::default()
            };
            let mut updated = linked.clone();
            for row in &mut updated {
                if row.id == id {
                    row.price = next_price;
                }
                row.amount = next_amount;
                strategy_leg(&mut payload, row)?;
            }
            job.calls.push_back(Planned {
                path: paths::UTA_MODIFY_STRATEGY,
                payload,
                effect: Effect::ProtectiveAmend {
                    sources: linked,
                    updated,
                    cleared: Vec::new(),
                },
            });
            return Ok(());
        }
        let mut opts = place_opts(&order);
        opts.client_order_id = None;
        if let Some(parent) = attached {
            opts = place_opts(parent);
            opts.client_order_id = None;
            opts.stop_loss = linked
                .iter()
                .find(|o| o.kind == OrderType::StopLoss)
                .map(|o| if o.id == id { next_price } else { o.price });
            opts.take_profit = linked
                .iter()
                .find(|o| o.kind == OrderType::TakeProfit)
                .map(|o| if o.id == id { next_price } else { o.price });
            opts.sl_trigger_type = linked
                .iter()
                .find(|o| o.kind == OrderType::StopLoss)
                .and_then(crate::protective::reference);
            opts.tp_trigger_type = linked
                .iter()
                .find(|o| o.kind == OrderType::TakeProfit)
                .and_then(crate::protective::reference);
            opts.price = Some(if parent.id == id {
                next_price
            } else {
                parent.price
            });
            opts.amount = replacement_size(amount.unwrap_or(parent.amount), parent.filled, m)?;
        } else {
            opts.price = Some(next_price);
            opts.amount = replacement_size(next_amount, order.filled, m)?;
        }
        // Checked before the cancel: an amend must not cost the order its place on the book.
        let replacement_value = opts.amount * opts.price.unwrap_or(0.0);
        let min_value = self
            .trading
            .min_order_value
            .get(&order.symbol)
            .copied()
            .unwrap_or(0.0);
        if !standalone && replacement_value > 0.0 && replacement_value < min_value {
            return Err(format!(
                "Bitget amendment would leave {replacement_value} USDT, below the {min_value} USDT minimum; the order is unchanged"
            )
            .into());
        }
        if !standalone
            && opts.kind == OrderType::Limit
            && let Some(refusal) = self.price_limit_refusal(cx, &opts)
        {
            return Err(refusal.into());
        }
        if !self.account.uta
            && order.kind == OrderType::Limit
            && (linked.len() > 1 || order.stop_loss.is_some() || order.take_profit.is_some())
        {
            self.live_preset(&order, &linked, OrderType::StopLoss)
                .ok_or("Bitget TP/SL isn’t confirmed. Refresh Open Orders before editing.")?;
            self.live_preset(&order, &linked, OrderType::TakeProfit)
                .ok_or("Bitget TP/SL isn’t confirmed. Refresh Open Orders before editing.")?;
            if next_amount <= 0.0 {
                return Err("Bitget amended size must be positive".into());
            }
            let client = mint(cx)?;
            // Price/size edits leave preset fields absent to retain the original values;
            // Bitget ignores TP/SL changes combined with both price and size.
            job.calls.push_back(Planned {
                path: paths::MODIFY_ORDER,
                payload: Payload {
                    symbol: Some(order.symbol.clone()),
                    product_type: Some(self.product().into()),
                    order_id: Some(order.id.clone()),
                    new_client_oid: Some(client.clone()),
                    new_price: Some(num::format(next_price)),
                    new_size: Some(num::format(next_amount)),
                    ..Payload::default()
                },
                effect: Effect::Amend {
                    id: order.id,
                    price: next_price,
                    amount: next_amount,
                    client,
                    filled: order.filled,
                    presets: linked,
                },
            });
            return Ok(());
        }
        // Sizing one leg of a whole-position pair leaves the other one whole.
        let alone = standalone
            && self.account.uta
            && order.amount == 0.0
            && linked
                .iter()
                .any(|row| row.id != order.id && row.status == OrderStatus::Open);
        let mut replacement = if standalone && self.account.uta {
            vec![]
        } else {
            self.place_calls(cx, &[opts.clone()])
                .map_err(|refusal| refusal.message.to_string())?
        };
        if standalone && self.account.uta {
            let retained = if order.kind == OrderType::TrailingStopLoss {
                Some(self.account.trailing.get(&order.id)
                    .map(|(kind, variance)| (kind.as_str(), *variance))
                    .ok_or("Bitget native trailing parameters are unavailable; refresh before editing")?)
            } else {
                None
            };
            let mut original =
                self.strategy_payload_with_trailing(cx, &place_opts(&order), retained, &[])?;
            if order.kind == OrderType::TrailingStopLoss {
                if order.amount <= 0.0 {
                    return Err(
                        "Bitget original trailing quantity is unavailable; refresh before editing"
                            .into(),
                    );
                }
                original.qty = Some(num::format(order.amount));
            }
            let mut next = self.strategy_payload_with_trailing(
                cx,
                &opts,
                if price.is_none() { retained } else { None },
                &[],
            )?;
            if order.kind != OrderType::TrailingStopLoss {
                original.tpsl_mode = Some(if order.amount > 0.0 {
                    "partial"
                } else {
                    "full"
                });
                original.qty = (order.amount > 0.0).then(|| num::format(order.amount));
                // Put back as the caller marked it, under an ID Bitget has not seen.
                if order.amount == 0.0 && order.client_order_id.as_deref().is_some_and(is_whole_tag)
                {
                    original.client_oid = Some(format!("{WHOLE_TAG}{}", mint(cx)?));
                }
            }
            if order.kind != OrderType::TrailingStopLoss {
                for related in &linked {
                    strategy_leg(&mut original, related)?;
                    let mut changed = related.clone();
                    if related.id == id {
                        changed.price = next_price;
                    } else if alone {
                        continue;
                    }
                    strategy_leg(&mut next, &changed)?;
                }
                if order.amount == 0.0 {
                    original.whole = Some(Box::new(PlaceOrderOpts {
                        client_order_id: original.client_oid.clone(),
                        ..place_opts(&order)
                    }));
                }
            }
            replacement = vec![Planned {
                path: paths::UTA_STRATEGY,
                payload: next,
                effect: Effect::Place { expected: 1 },
            }];
            job.rollback = Some(Planned {
                path: paths::UTA_STRATEGY,
                payload: original,
                effect: Effect::Place { expected: 1 },
            });
        }
        // A resting limit's bracket protects nothing until the limit has filled.
        if linked.iter().any(|o| is_algo(o.kind)) && attached.is_none_or(|limit| limit.filled > 0.0)
        {
            job.replaces_stop = linked
                .iter()
                .find(|o| is_algo(o.kind) && (!alone || o.id == order.id))
                .map(|stop| (stop.symbol.clone(), stop.side, stop.kind));
        } else {
            job.replaces_order = Some(order.symbol.clone());
        }
        if linked.iter().any(|row| is_algo(row.kind)) {
            job.guard = Some(crate::protective::Guard {
                sources: linked.clone(),
                trailing: linked
                    .iter()
                    .filter(|row| row.kind == OrderType::TrailingStopLoss)
                    .filter_map(|row| {
                        self.account
                            .trailing
                            .get(&row.id)
                            .cloned()
                            .map(|retained| (row.id.clone(), retained))
                    })
                    .collect(),
                target: id.into(),
                price: next_price,
                size: if standalone && order.amount == 0.0 && amount.is_none_or(|a| a == 0.0) {
                    0.0
                } else {
                    opts.amount
                },
                entry_price: attached.and(opts.price),
                hedged: cx.store.hedged(),
                frame_fed: cx.frame_fed(),
                quote: None,
            });
        }
        let mut fallback: VecDeque<_> = self
            .cancel_calls(
                cx,
                if alone {
                    std::slice::from_ref(&order)
                } else {
                    &linked
                },
                false,
            )?
            .into();
        fallback.extend(replacement);
        if !standalone
            && order.kind == OrderType::Limit
            && attached.is_some_and(|_| linked.len() == 1)
            && !self.account.uta
        {
            if next_amount <= 0.0 {
                return Err("Bitget amended size must be positive".into());
            }
            let client = mint(cx)?;
            let payload = Payload {
                symbol: Some(order.symbol.clone()),
                product_type: Some(self.product().into()),
                order_id: Some(order.id.clone()),
                new_client_oid: Some(client.clone()),
                new_price: Some(num::format(next_price)),
                new_size: Some(num::format(next_amount)),
                ..Payload::default()
            };
            job.calls.push_back(Planned {
                path: paths::MODIFY_ORDER,
                payload,
                effect: Effect::Amend {
                    id: order.id,
                    price: next_price,
                    amount: next_amount,
                    client,
                    filled: order.filled,
                    presets: Vec::new(),
                },
            });
            job.fallback = Some(fallback);
        } else {
            job.calls = fallback;
        }
        Ok(())
    }

    /// Bitget's published limit-price band, checked before an amend sends anything (TEAL-31).
    /// Bitget does not name the band's reference price, so a breach of any live mark, last or
    /// index price refuses; without a published ratio or a live price nothing is guessed.
    fn price_limit_refusal(&self, cx: &Cx<'_, Pending>, opts: &PlaceOrderOpts) -> Option<String> {
        let price = opts.price?;
        let (buy, sell) = self.trading.price_limits.get(&opts.symbol).copied()?;
        let ticker = cx.store.ticker(&opts.symbol)?;
        let references = [ticker.mark, ticker.last, ticker.index]
            .into_iter()
            .filter(|reference| reference.is_finite() && *reference > 0.0);
        let (direction, ratio, limit) = match opts.side {
            OrderSide::Buy if buy > 0.0 => (
                "above",
                buy,
                references.map(|r| r * (1.0 + buy)).reduce(f64::min)?,
            ),
            OrderSide::Sell if sell > 0.0 && sell < 1.0 => (
                "below",
                sell,
                references.map(|r| r * (1.0 - sell)).reduce(f64::max)?,
            ),
            _ => return None,
        };
        let breached = match opts.side {
            OrderSide::Buy => price > limit,
            OrderSide::Sell => price < limit,
        };
        breached.then(|| {
            format!(
                "Your {} order was not changed: Bitget refuses a {} limit {direction} {} ({}% from the current price)",
                opts.symbol,
                if opts.side == OrderSide::Buy { "buy" } else { "sell" },
                num::format(num::adjust(limit, 1e-8)),
                num::format(num::adjust(ratio * 100.0, 1e-6)),
            )
        })
    }

    /// A 40922 replacement is sized from the store's fill. It is placed only when the store
    /// already holds a fill and it is the one the replacement was sized from; otherwise the fill
    /// that caused the 40922 is unseen and the replacement would add it again (TEAL-31).
    fn fallback_fill_is_known(&self, cx: &Cx<'_, Pending>, effect: &Effect) -> bool {
        let Effect::Amend { id, filled, .. } = effect else {
            return false;
        };
        *filled > 0.0
            && cx
                .store
                .order(id)
                .is_some_and(|order| order.filled == *filled)
    }

    /// One call's DATA, validated as this Plan's exact delivery before decode.
    pub(crate) fn trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let Some(mut job) = self.trading.active.take() else {
            return;
        };
        let delivered = job.id == request.command
            && job
                .plan
                .as_ref()
                .is_some_and(|plan| cx.validate_plan_delivery(plan, &request.context).is_ok());
        if !delivered {
            self.trading.active = Some(job);
            return;
        }
        let current = Some((&request.slot, &request.context));
        // Before any mode promotion: a confirming read never replans its cancel.
        if let Effect::ConfirmPlanGone {
            order,
            plan_type,
            unproven,
        } = &request.call.effect
        {
            let listed = (response.status == 200)
                .then(|| pending_plan_listed(response.body, &native_id(order)))
                .flatten();
            let (order, plan_type, unproven) = (order.clone(), *plan_type, unproven.clone());
            if listed == Some(false) {
                let target = Target {
                    native: native_id(&order),
                    by_client: false,
                    symbol: order.symbol.clone(),
                    book: Book::Plan(plan_type),
                };
                self.cancel_found_gone(cx, request.command, &order.id, Some(target));
                self.plan_cancel_proven_gone(cx, &order, plan_type);
                job.plan_cancel_ack = None;
                return self.drive(cx, job, At::Data(&request.slot, &request.context));
            }
            return self.plan_cancel_unproven(cx, job, current, &order, unproven);
        }
        let read = request.call.read();
        if serde_json::from_str::<Envelope<serde::de::IgnoredAny>>(response.body)
            .ok()
            .is_some_and(|r| r.code.0 == Some(40085.0))
            && self.promote_uta(cx)
        {
            restore_canceling(cx, &request.call);
            // A 5xx proves nothing: the call's fact is Unknown and reconciles.
            let reply = serde_json::from_str::<Reply>(response.body).ok();
            let message = reply.as_ref().map_or_else(String::new, |reply| {
                format!(
                    "Bitget {}: {} (HTTP {})",
                    reply.code.get(),
                    reply.msg,
                    response.status
                )
            });
            let native = native_code(reply.as_ref(), response.status);
            let proven = read
                || self
                    .record_once(cx, &request, native, Answer::Coded, &message, &mut false)
                    .0;
            if job.ids.is_empty() && proven {
                job.calls.clear();
                job.planned = false;
                job.positions_checked = false;
                job.execution_checked = false;
                job.presets_read.clear();
                job.waiting_positions = false;
                job.metadata = symbols(cx, &job.intent).into();
                job.fallback = None;
                job.rollback = None;
                job.gap = None;
                self.trading.metadata_at.clear();
                return self.drive(cx, job, At::Data(&request.slot, &request.context));
            }
            let error = if proven {
                VenueError::new(format!(
                    "Bitget switched to UTA after partial success; acknowledged IDs {:?}",
                    job.ids
                ))
            } else {
                VenueError::new("Bitget requires UTA (HTTP status unproven)")
                    .outcome(Outcome::Unknown)
            };
            self.end(cx, job, current, error);
            if !proven {
                self.refresh_orders(cx, false);
            }
            return;
        }
        if let Effect::ProtectiveQuote(symbol) = &request.call.effect {
            let rows = (response.status == 200)
                .then(|| {
                    serde_json::from_str::<Envelope<Vec<crate::wire::TickerRow>>>(response.body)
                        .ok()
                })
                .flatten()
                .and_then(|envelope| envelope.checked().ok());
            let quote = rows.and_then(|rows| {
                let mut matching = rows.iter().filter(|row| {
                    (row.symbol == symbol.as_str()
                        && (row.inst_id.is_empty() || row.inst_id == symbol.as_str()))
                        || (row.symbol.is_empty() && row.inst_id == symbol.as_str())
                });
                let row = matching.next()?;
                if matching.next().is_some() {
                    return None;
                }
                let mut quote = crate::protective::Quote::default();
                quote.update(
                    row.value(crate::wire::TickerField::LastPr),
                    row.value(crate::wire::TickerField::MarkPrice),
                    cx.now,
                );
                Some(quote)
            });
            if let (Some(guard), Some(quote)) = (&mut job.guard, quote) {
                guard.quote = Some(quote);
                return self.drive(cx, job, At::Data(&request.slot, &request.context));
            }
            return self.end(cx, job, current, crate::protective::refusal());
        }
        if let Effect::PriceRead(symbol) = &request.call.effect {
            if self.store_read_price(cx, symbol, Some(&response)) {
                return self.drive(cx, job, At::Data(&request.slot, &request.context));
            }
            return self.end(cx, job, current, unread("Bitget", symbol));
        }
        if let Effect::ConfirmStopSize { id, updated } = &request.call.effect {
            // Only a row already at its new price speaks for the edit; Bitget's
            // acceptance says nothing about the size.
            let listed = (response.status == 200)
                .then(|| listed_stop_size(response.body, id, updated))
                .flatten();
            let Some(size) = listed else {
                return self.stop_size_unconfirmed(cx, job, current, &updated[0].symbol);
            };
            for row in updated {
                if self.order_revision(&row.id) <= request.stream_revision {
                    cx.store.update_order(&row.id, |order| order.amount = size);
                }
            }
            if updated.iter().all(|row| row.amount == size) {
                return self.drive(cx, job, At::Data(&request.slot, &request.context));
            }
            let error = stop_size_kept(&updated[0].symbol, Some(size));
            self.end(cx, job, current, error);
            self.refresh_orders(cx, false);
            return;
        }
        if let Effect::HeldSize { edit, refusal } = &request.call.effect {
            let kept = edit.kept_leg().expect("a leg stays");
            let lot = (cx.store.market(&kept.symbol)).map_or(0.0, |m| m.precision.amount);
            let size = (response.status == 200)
                .then(|| listed_position_size(response.body, kept))
                .flatten()
                .map(|size| floor_lot(size, lot))
                .filter(|size| *size > 0.0 && *size < kept.amount);
            let Some(size) = size else {
                self.end(cx, job, current, (**refusal).clone());
                self.refresh_orders(cx, false);
                return;
            };
            job.calls.push_front(edit.at_held_size(size));
            return self.drive(cx, job, At::Data(&request.slot, &request.context));
        }
        if let Effect::ExecutionRead(order) = &request.call.effect {
            if response.status == 200
                && let Some(price) = listed_execution_price(response.body, &native_id(order))
                && cx.store.order(&order.id).is_some()
                && self.order_revision(&order.id) <= request.stream_revision
            {
                self.account
                    .execution_prices
                    .insert(order.id.clone(), price);
            }
            return self.drive(cx, job, At::Data(&request.slot, &request.context));
        }
        if let Effect::EditCheck { .. } = &request.call.effect {
            return self.edit_read_answered(cx, job, &request, &response);
        }
        if let Effect::PresetRead(entry) = &request.call.effect {
            // Planning refuses what this leaves unknown.
            if response.status == 200 && self.order_revision(&entry.id) <= request.stream_revision {
                self.take_presets(cx, entry, response.body);
            }
            return self.drive(cx, job, At::Data(&request.slot, &request.context));
        }
        if let Effect::Metadata(symbol) = &request.call.effect {
            let resolved = if self.account.uta {
                let parsed = (response.status == 200)
                    .then(|| serde_json::from_str::<Envelope<UtaSettings>>(response.body).ok())
                    .flatten()
                    .and_then(|e| e.checked().ok());
                match parsed {
                    Some(settings) if !settings.hold_mode.is_empty() => {
                        self.apply_settings(cx, &settings);
                        if cx.store.setting(symbol).is_none() {
                            cx.store.update_setting(symbol, |s| {
                                s.leverage = 1.0;
                                s.margin_type = Some(MarginType::Cross);
                            });
                        }
                        Ok(())
                    }
                    _ => Err("Bitget UTA metadata could not be resolved"),
                }
            } else {
                let parsed = (response.status == 200)
                    .then(|| serde_json::from_str::<Envelope<SymbolConfig>>(response.body).ok())
                    .flatten()
                    .and_then(|e| e.checked().ok());
                match parsed {
                    Some(row) if !row.pos_mode.is_empty() && !row.margin_mode.is_empty() => {
                        self.apply_symbol_config(cx, symbol, &row);
                        Ok(())
                    }
                    _ => Err("Bitget position mode or margin type could not be resolved"),
                }
            };
            return match resolved {
                Ok(()) => {
                    self.trading.metadata_at.insert(symbol.clone(), cx.now);
                    self.drive(cx, job, At::Data(&request.slot, &request.context))
                }
                Err(error) => self.end(cx, job, current, not_sent(error)),
            };
        }
        let diagnostic = crate::telemetry::NativeReply::parse(response.body);
        let status = response.status;
        let parsed = serde_json::from_str::<Reply>(response.body).map_err(|e| e.to_string());
        job.empty_plan_ack = request.call.path == paths::CANCEL_PLAN
            && status == 200
            && empty_plan_ack(response.body);
        if let Effect::ResolveAmend { id, .. } = &request.call.effect {
            let ready = parsed.as_ref().is_ok_and(|reply| {
                status == 200
                    && reply.code.0 == Some(0.0)
                    && reply.data.as_ref().is_some_and(|d| {
                        !d.order_id.text().is_empty() && d.order_id.text().as_ref() != id
                    })
            });
            if !ready && request.read_retries < 3 {
                return self.retry_read(cx, job, request);
            }
        }
        let explicit_rejection = parsed.as_ref().is_ok_and(|reply| {
            status < 500
                && status != 408
                && status != 429
                // Every code the table marks unknown (busy, timeout), not a hand-kept subset.
                && !reply.code.0.is_some_and(|code| {
                    matches!(
                        CODES.verdict(
                            &safe_cex_engine::classify::Native {
                                code: safe_cex_engine::classify::NativeCode::Int(code as i64),
                                message: "",
                            },
                            safe_cex_engine::classify::Intent::Amend,
                        ),
                        safe_cex_engine::classify::Verdict::Unknown(_)
                    )
                })
                && (status >= 400 || reply.code.0.is_some_and(|code| code != 0.0))
        });
        // The one native resend: a fresh Context re-signed under the same owner.
        if !read
            && parsed
                .as_ref()
                .is_ok_and(|reply| reply.code.0 == Some(40009.0))
            && !request.signature_retry
        {
            let message = format!("Bitget 40009: sign signature error (HTTP {status})");
            let native = native_code(parsed.as_ref().ok(), status);
            let (_, grant, _) =
                self.record_once(cx, &request, native, Answer::Coded, &message, &mut false);
            let plan = job.plan.clone().expect("live Plan");
            if let Some(context) = grant.and_then(|grant| {
                cx.plan_resend_context(&plan, &request.slot, &request.context, grant)
                    .ok()
            }) {
                let request = Request {
                    context,
                    signature_retry: true,
                    ..request
                };
                return self.send_call(cx, job, request);
            }
            return self.call_settled(
                cx,
                job,
                request,
                parsed,
                status,
                explicit_rejection,
                true,
                &diagnostic,
            );
        }
        self.call_settled(
            cx,
            job,
            request,
            parsed,
            status,
            explicit_rejection,
            false,
            &diagnostic,
        )
    }

    /// The native answer of a call that will not be resent: record its write
    /// fact once, then fall back, roll back, fail, or continue as native.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn call_settled(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut job: Job,
        request: Request,
        parsed: Result<Reply<'_>, String>,
        status: u16,
        explicit_rejection: bool,
        mut recorded: bool,
        diagnostic: &crate::telemetry::NativeReply,
    ) {
        let current = Some((&request.slot, &request.context));
        let native = native_code(parsed.as_ref().ok(), status);
        let mut error = match &parsed {
            Ok(reply) if status == 200 && reply.code.0 == Some(0.0) => None,
            Ok(reply) => {
                let text = self
                    .closable_refusal(cx, &request.call, &reply.msg, None)
                    .unwrap_or_else(|| reply.msg.to_string());
                Some(format!(
                    "Bitget {}: {text} (HTTP {status})",
                    reply.code.get()
                ))
            }
            Err(error) => Some(error.clone()),
        };
        // 25204 means the order is gone, which is what a cancel wants. Not an amend's cancel:
        // gone may mean filled, and its replacement must not then be placed.
        let is_replacing = job.replaces_stop.is_some() || job.replaces_order.is_some();
        // An edit's cancel refused with 25204: the order already filled or was cancelled.
        let edit_cancel_missing = is_replacing
            && parsed
                .as_ref()
                .is_ok_and(|reply| reply.code.0 == Some(25204.0))
            && request.call.is_cancel();
        // A sweep's unnamed kept copies, on their proven route: any "does not exist" ends them.
        let unnamed_kept = match &request.call.effect {
            Effect::Cancel { orders, .. } => {
                !orders.is_empty()
                    && orders
                        .iter()
                        .all(|o| job.settled_if_absent.contains(&native_id(o)))
            }
            _ => false,
        };
        let gone = !is_replacing
            && matches!(request.call.effect, Effect::Cancel { .. })
            && parsed.as_ref().is_ok_and(|reply| {
                reply.code.0 == Some(25204.0) || unnamed_kept && absent(reply.code.0, &reply.msg)
            });
        if gone {
            error = None;
            if let Effect::Cancel { orders, .. } = &request.call.effect {
                self.note_gone(cx, &job, &request, orders);
                for order in orders {
                    self.retire_acknowledged(order);
                }
            }
        }
        if let Effect::Cancel {
            idempotent_missing: true,
            orders,
        } = &request.call.effect
            && parsed
                .as_ref()
                .is_ok_and(|reply| reply.msg == STRATEGY_NOT_FOUND)
        {
            error = None;
            self.note_gone(cx, &job, &request, orders);
        }
        let mut answer = if error.is_none() {
            Answer::Accepted(vec![])
        } else {
            Answer::Coded
        };
        if error.is_some()
            && request.call.is_amend()
            && explicit_rejection
            && parsed
                .as_ref()
                .is_ok_and(|reply| reply.code.0.is_some_and(modify_refusal_allows_replacement))
            && self.fallback_fill_is_known(cx, &request.call.effect)
            && let Some(fallback) = job.fallback.take()
        {
            let message = error.clone().unwrap_or_default();
            self.record_once(cx, &request, native, answer, &message, &mut recorded);
            job.calls = fallback;
            return self.drive(cx, job, At::Data(&request.slot, &request.context));
        }
        let mut write_noted = false;
        // A 2xx success answer that does not account for every order.
        let mut unproven = false;
        // An empty acknowledgement of one plan's cancel, and the pending type to read it under.
        let mut confirm_plan: Option<(&'static str, Order)> = None;
        if error.is_none()
            && !gone
            && let Effect::Cancel { orders, .. } = &request.call.effect
        {
            let data = parsed.as_ref().ok().and_then(|r| r.data.as_ref());
            let retained = orders
                .iter()
                .any(|o| self.trading.acknowledged.contains_key(&native_id(o)));
            let mut accepted: HashSet<_> = data.map_or_else(HashSet::new, |d| {
                d.success_list
                    .iter()
                    .map(|i| i.order_id.text().into_owned())
                    .filter(|id| !id.is_empty())
                    .collect()
            });
            if request.call.path == paths::CANCEL_PLAN
                && let Some(data) = data
            {
                for item in &data.success_list {
                    if !item.order_id.text().is_empty() {
                        continue;
                    }
                    let Some(ReplyClientId::Known(client)) = &item.client_oid else {
                        continue;
                    };
                    let client = client.text();
                    if !client.is_empty() {
                        for order in orders {
                            if order.client_order_id.as_deref() == Some(client.as_ref()) {
                                accepted.insert(native_id(order));
                            }
                        }
                    }
                }
            }
            if let Some(data) = data {
                let native = data.order_id.text();
                let client = data.client_oid.text();
                for order in orders {
                    if !native.is_empty() && native == native_id(order)
                        || !client.is_empty()
                            && request.call.payload.client_oid.as_deref() == Some(client.as_ref())
                    {
                        accepted.insert(native_id(order));
                    }
                }
            }
            let failure_list = data.map_or(&[][..], |d| d.failure_list.as_slice());
            let ended = |failure: &Failure| {
                failure.absent()
                    && failure
                        .order(orders)
                        .is_some_and(|o| job.settled_if_absent.contains(&native_id(o)))
            };
            accepted.extend(
                failure_list
                    .iter()
                    .filter(|f| ended(f))
                    .filter_map(|f| f.order(orders))
                    .map(native_id),
            );
            let gone: Vec<_> = failure_list
                .iter()
                .filter(|f| ended(f))
                .filter_map(|f| f.order(orders))
                .flat_map(|order| related(orders, order))
                .collect();
            self.note_gone(cx, &job, &request, &gone);
            let swept: Vec<_> = data
                .map_or(&[][..], |d| d.list.as_slice())
                .iter()
                .filter(|item| item.code.0 == Some(24056.0))
                .filter_map(|item| match &item.order_id {
                    Some(FailureId::Text(id)) => Some(id),
                    _ => None,
                })
                .filter(|id| !job.settled_if_absent.contains(*id))
                .collect();
            for id in swept {
                let target = Target {
                    native: id.clone(),
                    by_client: false,
                    symbol: request.call.payload.symbol.clone().unwrap_or_default(),
                    book: Book::Regular,
                };
                self.cancel_found_gone(cx, request.command, id, Some(target));
            }
            let failures: Vec<_> = failure_messages(failure_list.iter().filter(|f| !ended(f)))
                .into_iter()
                .chain(data.map_or_else(Vec::new, |d| listed_failures(&d.list)))
                .collect();
            for order in orders {
                if accepted.contains(&native_id(order)) {
                    self.retire_acknowledged(order);
                    job.settled_if_absent.insert(native_id(order));
                    job.kept_unnamed.remove(&native_id(order));
                    self.mark_canceled(cx, &order.id);
                    if !write_noted {
                        self.note_write(cx);
                        write_noted = true;
                    }
                }
            }
            if request.call.path == paths::BATCH_CANCEL {
                job.cancel_rows = batch_cancel_rows(&job.intent, orders, &accepted, failure_list);
            }
            if !failures.is_empty() {
                error = Some(format!(
                    "Bitget cancel failure: {}",
                    failure_text(&failures)
                ));
                answer = if orders.is_empty() {
                    // An account-wide cancel names no orders to count: some may still be live.
                    unproven = true;
                    Answer::Unproven
                } else {
                    Answer::Batch {
                        expected: orders.len(),
                        accepted: accepted.into_iter().collect(),
                        failures,
                    }
                };
            } else if request.call.path == paths::UTA_CANCEL_STRATEGY && data.is_none() {
                // One strategy's cancel: a success code is its acknowledgement, data null.
                for order in orders {
                    self.retire_acknowledged(order);
                }
            } else if (request.call.path == paths::BATCH_CANCEL
                || request.call.path == paths::CANCEL_PLAN
                || retained)
                && orders.iter().any(|o| !accepted.contains(&native_id(o)))
            {
                unproven = true;
                answer = Answer::Unproven;
                confirm_plan = (request.call.path == paths::CANCEL_PLAN
                    && job.is_plain_cancel()
                    && accepted.is_empty()
                    && job.empty_plan_ack)
                    .then(|| {
                        request
                            .call
                            .payload
                            .plan_type
                            .as_deref()
                            .and_then(pending_plan_type)
                    })
                    .flatten()
                    .zip(match orders.as_slice() {
                        [order] => Some(order.clone()),
                        _ => None,
                    });
                // Name them: the user otherwise believes every order is gone.
                let rest: Vec<_> = orders
                    .iter()
                    .filter(|o| !accepted.contains(&native_id(o)))
                    .map(|o| {
                        let side = if o.side == OrderSide::Buy {
                            "buy"
                        } else {
                            "sell"
                        };
                        let kind = format!("{:?}", o.kind).to_ascii_lowercase();
                        format!("{} {side} {kind} {}", o.symbol, o.id)
                    })
                    .collect();
                // What Bitget did list, and the plan type asked for, tell an unlisted
                // success from a cancel aimed at the wrong plan type.
                let mut listed: Vec<_> = accepted.iter().cloned().collect();
                listed.sort_unstable();
                let plan = request
                    .call
                    .payload
                    .plan_type
                    .as_deref()
                    .map(|plan| format!(", planType {plan}"))
                    .unwrap_or_default();
                error = Some(format!(
                    "Bitget didn’t confirm cancellation of these orders, which may still be open: {} (confirmed [{}]{plan}). Check your open orders before trying again.",
                    rest.join_with(", "),
                    listed.join_with(", ")
                ));
            }
        }
        if error.is_none() && job.error.is_some() && request.call.is_place() {
            let proven = parsed
                .as_ref()
                .ok()
                .and_then(|reply| reply.data.as_ref())
                .is_some_and(|data| {
                    let client = data.client_oid.text();
                    !data.order_id.text().is_empty()
                        && (client.is_empty()
                            || request
                                .call
                                .payload
                                .client_oid
                                .as_ref()
                                .is_none_or(|expected| expected == client.as_ref())
                            // Joined the leg that stayed whole, which keeps its first client ID.
                            || request.call.payload.tpsl_mode == Some("full")
                                && job.guard.as_ref().is_some_and(|guard| {
                                    guard
                                        .sources
                                        .iter()
                                        .any(|row| native_id(row) == data.order_id.text())
                                }))
                });
            if !proven {
                unproven = true;
                answer = Answer::Unproven;
                error = Some("Bitget put-back identity is unproven; check Open Orders".into());
            }
        }
        let confirming = confirm_plan.is_some();
        if let Some((plan_type, order)) = confirm_plan {
            job.plan_cancel_ack = job.telemetry_request.map(|sent| (sent, status));
            // The request was answered; whether the plan is gone is the read's to prove.
            let unproven_text = error.take().unwrap_or_default();
            unproven = false;
            answer = Answer::Accepted(vec![]);
            job.calls.push_front(Planned {
                path: paths::PLANS,
                payload: Payload::default(),
                effect: Effect::ConfirmPlanGone {
                    order: Box::new(order),
                    plan_type,
                    unproven: unproven_text,
                },
            });
        }
        if error.is_none() {
            let data = parsed.as_ref().ok().and_then(|r| r.data.as_ref());
            if let Effect::Place { expected } = request.call.effect {
                let mut ids: Vec<_> = data.map_or_else(Vec::new, |d| {
                    d.success_list
                        .iter()
                        .map(|i| i.order_id.text().into_owned())
                        .filter(|s| !s.is_empty())
                        .collect()
                });
                if ids.is_empty()
                    && let Some(d) = data
                {
                    let native = d.order_id.text();
                    let client = d.client_oid.text();
                    let id = if !native.is_empty() { native } else { client };
                    if !id.is_empty() {
                        ids.push(id.into_owned());
                    }
                }
                answer = Answer::Accepted(ids.clone());
                if let Some(mut failures) = data
                    .map(|d| failure_messages(&d.failure_list))
                    .filter(|f| !f.is_empty())
                {
                    let rows = data.map_or(&[][..], |d| d.failure_list.as_slice());
                    for (row, (_, message)) in rows.iter().zip(&mut failures) {
                        let client = match &row.client_oid {
                            Some(FailureId::Text(client)) => Some(client.as_str()),
                            _ => None,
                        };
                        if let Some(clear) =
                            self.closable_refusal(cx, &request.call, message, client)
                        {
                            *message = clear;
                        }
                    }
                    let text = failure_text(&failures);
                    error = Some(if ids.is_empty() {
                        format!("Bitget: {text}")
                    } else {
                        format!("Bitget placed some of these orders but not all: {text}")
                    });
                    answer = Answer::Batch {
                        expected,
                        accepted: ids.clone(),
                        failures,
                    };
                } else if ids.len() != expected {
                    unproven = true;
                    answer = Answer::Unproven;
                    error = Some(format!(
                        "Bitget acknowledged {} of {expected} orders; ids {ids:?}",
                        ids.len()
                    ));
                }
                if !ids.is_empty() {
                    let closes = request.call.close_requests(cx);
                    if let Some(data) = data {
                        for item in &data.success_list {
                            if let Some(ReplyClientId::Known(client)) = &item.client_oid {
                                self.bind_close_identity(
                                    client.text().as_ref(),
                                    item.order_id.text().as_ref(),
                                );
                            }
                        }
                    }
                    if closes.len() == 1 && ids.len() == 1 {
                        self.bind_close_identity(&closes[0].client, &ids[0]);
                    }
                    if let (Some(data), Some(sent)) = (data, &request.call.payload.order_list) {
                        for item in &data.success_list {
                            let Some(ReplyClientId::Known(client)) = &item.client_oid else {
                                continue;
                            };
                            let client = client.text();
                            let plain = |order: &&Payload| {
                                order.client_oid.as_deref() == Some(client.as_ref())
                                    && order.preset_stop_loss_price.is_none()
                                    && order.preset_stop_surplus_price.is_none()
                            };
                            if sent.iter().any(|order| plain(&order)) {
                                self.presets_none(cx.store, cx.now, item.order_id.text().as_ref());
                            }
                        }
                    }
                    self.acknowledge(cx, &request, data, &ids);
                    self.note_write(cx);
                    write_noted = true;
                }
                if error.is_none() {
                    self.retain_trailing(&request, &ids);
                    self.note_uncovered(cx, &request.call);
                    if request.call.payload.cover.is_some() {
                        job.gap = None;
                    }
                    let answered = parsed.as_ref().ok().and_then(|reply| reply.request_time.0);
                    if let Some(trim) =
                        self.whole_accepted(cx, &request, &ids, &job.ended, answered)
                    {
                        job.calls.push_front(trim);
                    }
                }
                job.ids.extend(ids);
            }
        }
        if error.is_none()
            && let Effect::ProtectiveAmend { .. } = &request.call.effect
        {
            let echoed = parsed
                .as_ref()
                .ok()
                .and_then(|reply| reply.data.as_ref())
                .map(|data| data.order_id.text());
            if echoed.as_deref() != request.call.payload.order_id.as_deref() {
                unproven = true;
                answer = Answer::Unproven;
                error = Some("Bitget protective amend identity is unproven".into());
            }
        }
        if let Some(mut message) = error {
            let closes = request.call.close_requests(cx);
            if !closes.is_empty() {
                if diagnostic.failures.is_empty() {
                    self.close_rejection_event(
                        cx,
                        &closes,
                        diagnostic.code.as_deref(),
                        diagnostic.message.as_deref(),
                        explicit_rejection,
                    );
                } else {
                    let rows = request
                        .call
                        .payload
                        .order_list
                        .as_deref()
                        .unwrap_or(std::slice::from_ref(&request.call.payload));
                    for failure in &diagnostic.failures {
                        let matching: Vec<_> =
                            rows.iter()
                                .filter(|row| {
                                    failure.client.as_deref().is_some_and(|client| {
                                        row.client_oid.as_deref() == Some(client)
                                    })
                                })
                                .collect();
                        let row = if matching.len() == 1 {
                            Some(matching[0])
                        } else if failure.client.is_none() && rows.len() == 1 {
                            Some(&rows[0])
                        } else {
                            None
                        };
                        if let Some(row) = row {
                            if let Some(close) = &row.close_diagnostic {
                                self.close_rejection_event(
                                    cx,
                                    std::slice::from_ref(close),
                                    failure.code.as_deref(),
                                    failure.message.as_deref(),
                                    true,
                                );
                            } else if rows.len() == 1 {
                                self.close_rejection_event(
                                    cx,
                                    &closes,
                                    failure.code.as_deref(),
                                    failure.message.as_deref(),
                                    true,
                                );
                            }
                            // A matched opening row has no closing metadata.
                        } else {
                            self.unattributed_close_failure(
                                cx,
                                failure.code.as_deref(),
                                failure.message.as_deref(),
                                true,
                            );
                        }
                    }
                }
            }
            let batch_unknown = if let Answer::Batch { failures, .. } = &answer {
                failures.iter().any(|(code, _)| {
                    let verdict = CODES.verdict(
                        &Native {
                            code: code.map_or(NativeCode::None, NativeCode::Int),
                            message: "",
                        },
                        request.call.intent(),
                    );
                    matches!(verdict, Verdict::Unknown(_))
                })
            } else {
                false
            };
            let uncertain = unproven
                || (!explicit_rejection
                    && !parsed
                        .as_ref()
                        .is_ok_and(|reply| status == 200 && reply.code.0 == Some(0.0)))
                || batch_unknown;
            if uncertain && !request.call.read() {
                message.push_str("; ");
                message.push_str(UNKNOWN_TEXT);
            }
            let native_unchanged = !uncertain
                && explicit_rejection
                && matches!(
                    request.call.effect,
                    Effect::ProtectiveAmend { .. } | Effect::Amend { .. }
                );
            if native_unchanged {
                let symbol = request.call.payload.symbol.as_deref().unwrap_or_default();
                message = match &request.call.effect {
                    Effect::Amend { .. } => {
                        format!("Your {symbol} order was not changed: {message}")
                    }
                    _ if request.call.trims_copied_leg() => format!(
                        "{message}; your new stop or take profit is placed, but it also carries a copy of the other one. Check your open orders"
                    ),
                    // Live: a whole-position stop answers a new size with "no changes made".
                    Effect::ProtectiveAmend {
                        sources, updated, ..
                    } if request.call.path == paths::UTA_MODIFY_STRATEGY
                        && parsed
                            .as_ref()
                            .is_ok_and(|reply| reply.code.0 == Some(25600.0))
                        && resized(sources, updated) =>
                    {
                        stop_size_kept(&sources[0].symbol, None).message
                    }
                    // One leg was to be cancelled and the other kept: both still rest.
                    Effect::ProtectiveAmend { cleared, .. }
                        if !cleared.is_empty() && job.replaces_stop.is_none() =>
                    {
                        format!("{message}; your stop loss and take profit are both unchanged")
                    }
                    _ => format!("{message}; your stop is unchanged"),
                };
            }
            let (_, _, native_unknown) =
                self.record_once(cx, &request, native, answer, &message, &mut recorded);
            let mut error = match &parsed {
                _ if unproven || batch_unknown => {
                    VenueError::new(message).outcome(Outcome::Unknown)
                }
                Ok(reply) if explicit_rejection => {
                    // The table's kind for the native code, else its documented
                    // status row; a 401/403/429 carries no code (`native_code`).
                    // Place reads the row any intent would: every row is unscoped
                    // (pinned in code_table_tests).
                    let kind = native
                        .as_ref()
                        .and_then(|native| CODES.verdict(native, Intent::Place).kind())
                        .or_else(|| {
                            CODES
                                .status
                                .iter()
                                .find(|(documented, _)| *documented == status)
                                .and_then(|(_, verdict)| verdict.kind())
                        })
                        .unwrap_or(ErrorKind::Rejected);
                    let error = VenueError::new(message).kind(kind);
                    let error = match reply.code.0 {
                        Some(code) => error.venue_code(code.to_string()),
                        None => error,
                    };
                    let error = error.outcome(Outcome::Rejected);
                    if edit_cancel_missing {
                        error.cause_code(safe_cex_engine::error::ErrorCause::OrderGone)
                    } else {
                        error
                    }
                }
                // Explicit per-order refusals in a 2xx answer, without a documented code table.
                Ok(reply) if status == 200 && reply.code.0 == Some(0.0) => VenueError::new(message),
                // 408, 5xx, malformed answers and Bitget's ambiguous codes.
                _ => VenueError::new(message).outcome(Outcome::Unknown),
            };
            if native_unchanged {
                error.presents = true;
            }
            if request.call.is_place() {
                self.account.orders_version = self.account.orders_version.wrapping_add(1);
            }
            restore_canceling(cx, &request.call);
            if native_unknown || error.outcome == Some(Outcome::Unknown) {
                self.note_unanswered_leg(cx.now, &request.call);
            }
            if explicit_rejection
                && parsed
                    .as_ref()
                    .is_ok_and(|reply| reply.code.0 == Some(25157.0))
                && job.replaces_stop.is_none()
                && request.call.payload.qty.is_none()
                && request.call.kept_leg().is_some()
            {
                job.calls.push_front(Planned {
                    path: paths::UTA_POSITIONS,
                    payload: Payload::default(),
                    effect: Effect::HeldSize {
                        edit: Box::new(request.call.clone()),
                        refusal: Box::new(error),
                    },
                });
                return self.drive(cx, job, At::Data(&request.slot, &request.context));
            }
            // Bitget refuses a stop above the open size, so one raised for an entry that has
            // not filled is sent once more, as a new order, at the position's own size.
            if explicit_rejection
                && job.error.is_none()
                && let Some(cover) = request.call.payload.cover
                && let Some(size) = cover.smaller()
            {
                let symbol = request.call.payload.symbol.clone().unwrap_or_default();
                job.gap = Some((symbol, cover));
                if let Ok(id) = mint(cx) {
                    job.calls.push_front(request.call.at_smaller_size(size, id));
                    return self.drive(cx, job, At::Data(&request.slot, &request.context));
                }
            }
            if job.past_entries && request.call.is_place() {
                error = request.call.named_failure(&job.intent, error);
                if !job.calls.is_empty() {
                    self.keep_failure(cx, &mut job, error);
                    return self.drive(cx, job, At::Data(&request.slot, &request.context));
                }
            }
            if explicit_rejection
                && request.call.is_place()
                && job.error.is_none()
                && let Some(rollback) = job.rollback.take()
            {
                job.error = Some(error);
                job.calls.clear();
                job.calls.push_back(rollback);
                return self.drive(cx, job, At::Data(&request.slot, &request.context));
            }
            // TS Classic batches throw on failureList or HTTP failure, but
            // continue after a bare HTTP-200 business refusal. Keep its fact.
            if status == 200
                && explicit_rejection
                && request.call.path == paths::BATCH_PLACE
                && parsed.as_ref().is_ok_and(|reply| {
                    reply
                        .data
                        .as_ref()
                        .is_none_or(|data| data.failure_list.is_empty())
                })
            {
                job.failures.push(error);
                let refused = request.call.payload.order_list.as_deref();
                let hedged = cx.store.hedged();
                for call in &mut job.calls {
                    call.without(&request.call, refused.unwrap_or_default(), hedged);
                }
                return self.drive(cx, job, At::Data(&request.slot, &request.context));
            }
            if (native_unknown || error.outcome == Some(Outcome::Unknown))
                && job.is_plain_cancel()
                && let Effect::Cancel { orders, .. } = &request.call.effect
            {
                self.check_unknown_cancels(cx, orders);
                let data = parsed.as_ref().ok().and_then(|r| r.data.as_ref());
                let endpoint = if request.call.path == paths::CANCEL_PLAN {
                    "cancel-plan-order"
                } else if request.call.path == paths::UTA_CANCEL_STRATEGY {
                    "cancel-strategy-order"
                } else {
                    "cancel-order"
                };
                cx.event(
                    safe_cex_engine::Level::Warn,
                    "bitget.cancel.check",
                    "An uncertain cancel requests native order confirmation",
                    vec![
                        (
                            "accountMode",
                            if self.account.uta { "uta" } else { "classic" }.into(),
                        ),
                        ("endpoint", endpoint.into()),
                        ("httpStatus", (status as f64).into()),
                        (
                            "nativeCode",
                            parsed
                                .as_ref()
                                .ok()
                                .and_then(|r| r.code.0)
                                .unwrap_or(-1.0)
                                .into(),
                        ),
                        (
                            "dataShape",
                            if data.is_some() {
                                "object"
                            } else {
                                "none-or-unrecognized"
                            }
                            .into(),
                        ),
                        (
                            "successCount",
                            (data.map_or(0, |d| d.success_list.len()) as f64).into(),
                        ),
                        (
                            "failureCount",
                            (data.map_or(0, |d| {
                                d.failure_list.len() + listed_failures(&d.list).len()
                            }) as f64)
                                .into(),
                        ),
                        ("reconciliation", "requested".into()),
                    ],
                );
            }
            if !native_unknown
                && error.outcome == Some(Outcome::Rejected)
                && let Effect::ProtectiveAmend { .. } | Effect::Place { .. } = request.call.effect
                && self.edit_stop_refused(&mut job)
            {
                return self.drive(cx, job, At::Data(&request.slot, &request.context));
            }
            if !native_unknown && job.keep_refused(&request.call, &error) {
                return self.drive(cx, job, At::Data(&request.slot, &request.context));
            }
            self.end(cx, job, current, error);
            self.refresh_orders(cx, false);
            return;
        }
        match &request.call.effect {
            Effect::ProtectiveAmend {
                sources,
                updated,
                cleared,
            } => {
                for id in cleared {
                    self.mark_canceled(cx, id);
                }
                let confirm_size = request.call.path == paths::UTA_MODIFY_STRATEGY
                    && resized(sources, updated)
                    && !same_prices(sources, updated);
                for (source, row) in sources.iter().zip(updated) {
                    if self.order_revision(&row.id) <= request.stream_revision
                        && !self.order_terminal(&row.id)
                        // Bitget can list the half that stayed under its new id before it answers.
                        && self.row_now(cx.store, &row.id) == row.id
                    {
                        let mut row = row.clone();
                        row.last_update = cx.now;
                        // The new size is stored only once Bitget lists it.
                        if confirm_size {
                            row.amount = source.amount;
                        }
                        if let Some(client) = &request.call.payload.new_client_oid {
                            row.client_order_id = Some(client.clone());
                        }
                        cx.store.upsert_order(row);
                    }
                }
                let native_id = request
                    .call
                    .payload
                    .order_id
                    .clone()
                    .expect("amend order id");
                if confirm_size {
                    job.calls.push_front(Planned {
                        path: paths::UTA_STRATEGIES,
                        payload: Payload::default(),
                        effect: Effect::ConfirmStopSize {
                            id: native_id.clone(),
                            updated: updated.clone(),
                        },
                    });
                }
                if request.call.trims_copied_leg() {
                    let mut placed = self.trading.whole_placed.values_mut();
                    if let Some(placed) = placed.find(|placed| placed.id == native_id) {
                        for leg in [OrderType::StopLoss, OrderType::TakeProfit] {
                            if request.call.payload.drops_leg(leg) {
                                placed.payload.forget_leg(leg);
                            }
                        }
                    }
                } else {
                    self.forget_whole(&native_id);
                }
                // One leg taken off to be replaced is no result: the replacement is.
                if job.replaces_stop.is_none() && !job.ids.contains(&native_id) {
                    job.ids.push(native_id.clone());
                }
                answer = Answer::Accepted(vec![native_id]);
            }
            Effect::Cancel { orders, .. } if !confirming => {
                // A symbol-wide cancel names no orders, an account-wide one no symbol either.
                if orders.is_empty() {
                    let symbol = &request.call.payload.symbol;
                    self.trading
                        .whole_placed
                        .retain(|(placed, _), _| symbol.as_ref().is_some_and(|s| s != placed));
                }
                for order in orders {
                    self.forget_whole(&native_id(order));
                    job.settled_if_absent.insert(native_id(order));
                    job.kept_unnamed.remove(&native_id(order));
                    self.mark_canceled(cx, &order.id);
                    // A late row names a pair's halves differently than the one that was cancelled.
                    if request.call.path == paths::UTA_CANCEL_STRATEGY {
                        let id = native_id(order);
                        for row in [format!("{id}__stop_loss"), format!("{id}__take_profit"), id] {
                            self.mark_canceled(cx, &row);
                        }
                    }
                }
            }
            Effect::Amend {
                id,
                price,
                amount,
                client,
                presets,
                ..
            } => {
                job.edit_taken = parsed.as_ref().ok().and_then(|r| r.request_time.0);
                let next = parsed
                    .as_ref()
                    .ok()
                    .and_then(|reply| reply.data.as_ref())
                    .map(|d| d.order_id.text().into_owned())
                    .filter(|s| !s.is_empty() && s != id);
                if let Some(next) = next {
                    let before = self.before_edit(cx.store, &job, id);
                    self.commit_amend(
                        cx,
                        id,
                        &next,
                        (
                            *price,
                            *amount,
                            job.original.clone(),
                            request.stream_revision,
                        ),
                        client,
                    );
                    self.commit_amended_presets(cx, id, &next, presets, request.stream_revision);
                    answer = Answer::Accepted(vec![next.clone()]);
                    job.ids.push(next.clone());
                    self.check_edit(cx.store, &mut job, &next, presets, before);
                } else {
                    // Frame-fed too: this read is part of the amend's own sequence, as LOCAL.
                    job.calls.push_front(Planned {
                        path: paths::ORDER_DETAIL,
                        payload: Payload {
                            symbol: request.call.payload.symbol.clone(),
                            ..Payload::default()
                        },
                        effect: Effect::ResolveAmend {
                            id: id.clone(),
                            price: *price,
                            amount: *amount,
                            client: client.clone(),
                            presets: presets.clone(),
                        },
                    });
                }
            }
            Effect::ResolveAmend {
                id,
                price,
                amount,
                client,
                presets,
            } => {
                let next = parsed
                    .as_ref()
                    .ok()
                    .and_then(|reply| reply.data.as_ref())
                    .map(|d| d.order_id.text().into_owned())
                    .filter(|s| !s.is_empty() && s != id);
                let Some(next) = next else {
                    let error = VenueError::new(
                        "Bitget amendment identity is not available; refresh before further edits",
                    );
                    self.end(cx, job, current, error);
                    self.refresh_orders(cx, false);
                    return;
                };
                let newer_stream = self.order_revision(&next) > request.stream_revision;
                let before = self.before_edit(cx.store, &job, id);
                self.commit_amend(
                    cx,
                    id,
                    &next,
                    (
                        *price,
                        *amount,
                        job.original.clone(),
                        request.stream_revision,
                    ),
                    client,
                );
                if !self.order_terminal(&next)
                    && !newer_stream
                    && let Some(data) = parsed.as_ref().ok().and_then(|r| r.data.as_ref())
                {
                    let inverse = self.inverse();
                    cx.store.update_order(&next, |o| {
                        if !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled) {
                            if let Some(filled) = data.base_volume.0 {
                                o.filled = filled;
                                amend_remaining(o, inverse);
                            }
                            if let Some(status) = crate::account::order_status(&data.status) {
                                o.status = status;
                            }
                        }
                    });
                    if crate::account::order_status(&data.status)
                        .is_some_and(|s| matches!(s, OrderStatus::Closed | OrderStatus::Canceled))
                    {
                        self.mark_canceled(cx, &next);
                    }
                }
                self.commit_amended_presets(cx, id, &next, presets, request.stream_revision);
                job.ids.push(next.clone());
                self.check_edit(cx.store, &mut job, &next, presets, before);
            }
            effect @ (Effect::Leverage { .. } | Effect::Margin { .. } | Effect::Mode(_)) => {
                self.apply_setting(cx, effect)
            }
            _ => {}
        }
        if !request.call.read() {
            self.record_once(cx, &request, native, answer, "", &mut recorded);
        }
        if !write_noted && request.call.path != paths::ORDER_DETAIL {
            self.note_write(cx);
        }
        if request.call.path != paths::ORDER_DETAIL {
            job.effective = true;
        }
        if request.call.is_place() {
            job.position_stop_placed();
        }
        if request.call.is_place()
            && let Some(error) = job.error.as_mut()
        {
            error.protection = Some(safe_cex_engine::error::Protection::Restored);
            error.presents = true;
            error.message.push_str(if request.call.sized_put_back() {
                "; your stop is back at the size held now, so it no longer follows the position"
            } else {
                "; original protection restored"
            });
        }
        self.drive(cx, job, At::Data(&request.slot, &request.context));
    }

    /// Records a write's journal fact exactly once; reads keep none. Returns
    /// whether a coded answer proves a refusal, and its resend grant.
    #[inline(never)]
    fn record_once(
        &self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        native: Option<Native<'_>>,
        answer: Answer,
        message: &str,
        recorded: &mut bool,
    ) -> (bool, Option<ResendGrant>, bool) {
        if *recorded || request.call.read() {
            return (false, None, false);
        }
        *recorded = true;
        let context = &request.context;
        let message = message.to_owned();
        let fact = match answer {
            Answer::Accepted(order_ids) => WriteFact::Accepted { order_ids },
            Answer::Batch {
                expected,
                accepted,
                failures,
            } => {
                let mut items: Vec<_> = accepted
                    .iter()
                    .map(|id| BatchItem::Accepted(id.as_str()))
                    .collect();
                items.extend(failures.iter().map(|(code, message)| {
                    BatchItem::Native(Native {
                        code: code.map_or(NativeCode::None, NativeCode::Int),
                        message: message.as_str(),
                    })
                }));
                let result = cx.http_write_batch(context, &CODES, expected, &items, message, None);
                let unknown = match result {
                    Ok(WriteResult::PartialUnknown(_)) | Err(_) => true,
                    Ok(WriteResult::Failed(error)) => error.outcome == Some(Outcome::Unknown),
                    Ok(_) => false,
                };
                return (false, None, unknown);
            }
            Answer::Unproven => {
                let _ = cx.http_write_unproven(context, message);
                return (false, None, true);
            }
            Answer::Coded => match cx.classify_write(context, &CODES, native.as_ref(), message) {
                Ok(fact) => WriteFact::Failed {
                    fact,
                    known_effects: false,
                },
                Err(_) => return (false, None, true),
            },
        };
        let unknown = matches!(&fact, WriteFact::Failed { fact, .. } if matches!(fact.verdict(), Verdict::Unknown(_)));
        let refusal =
            matches!(&fact, WriteFact::Failed { fact, .. } if fact.verdict().is_refusal());
        let grant = cx.http_write_fact(context, fact, None).ok().flatten();
        (refusal, grant, unknown)
    }

    /// Remembers an accepted whole-position TP/SL until its row streams. Returns the edit that
    /// removes a copied leg when the row it came from turned out to be a separate order.
    fn whole_accepted(
        &mut self,
        cx: &Cx<'_, Pending>,
        request: &Request,
        ids: &[String],
        ended: &[String],
        answered: Option<f64>,
    ) -> Option<Planned> {
        let (sent, now) = (&request.call.payload, cx.now);
        let [id] = ids else { return None };
        if sent.tpsl_mode != Some("full") {
            return None;
        }
        if ended.contains(id) {
            self.forget_whole(id);
            return None;
        }
        // A leg cancelled moments ago may be this new one's row id.
        self.revive_strategy_rows(id);
        let mut payload = sent.clone();
        let copied = payload.copied_from.take().filter(|(from, _)| from != id);
        let trim = copied.map(|(_, leg)| {
            let mut edit = Payload {
                order_id: Some(id.clone()),
                ..Payload::default()
            };
            edit.copy_leg(
                sent,
                if leg == OrderType::StopLoss {
                    OrderType::TakeProfit
                } else {
                    OrderType::StopLoss
                },
            );
            edit.drop_leg(leg);
            payload.forget_leg(leg);
            Planned {
                path: paths::UTA_MODIFY_STRATEGY,
                payload: edit,
                effect: Effect::ProtectiveAmend {
                    sources: Vec::new(),
                    updated: Vec::new(),
                    cleared: Vec::new(),
                },
            }
        });
        self.trading
            .whole_placed
            .retain(|_, placed| now - placed.at < WHOLE_ROW_WAIT_MS);
        if let Some(slot) = whole_slot(&payload) {
            let mut placed = WholePlaced {
                id: id.clone(),
                payload,
                at: now,
                answered: answered.unwrap_or(f64::INFINITY),
                listed: false,
            };
            let rows = cx.store.orders().iter().filter(|row| {
                native_id(row) == *id && self.order_revision(&row.id) > request.stream_revision
            });
            let rows: Vec<_> = rows.cloned().collect();
            if rows.is_empty() || placed.follow(&rows) {
                self.trading.whole_placed.insert(slot, placed);
            } else {
                self.trading.whole_placed.remove(&slot);
            }
        }
        trim
    }

    /// A streamed strategy row: an edit or cancel made elsewhere counts at once.
    pub(crate) fn whole_listed(&mut self, rows: &[Order]) {
        let Some(row) = rows.first() else { return };
        let id = native_id(row);
        if matches!(row.status, OrderStatus::Closed | OrderStatus::Canceled) {
            self.forget_whole(&id);
            if let Some(job) = &mut self.trading.active {
                job.ended.push(id);
            }
            return;
        }
        let mut placed = self.trading.whole_placed.values_mut();
        if placed
            .find(|placed| placed.id == id)
            .is_some_and(|placed| !placed.follow(rows))
        {
            self.forget_whole(&id);
        }
    }

    /// Its legs were edited or cancelled, so the accepted ones no longer speak for it.
    fn forget_whole(&mut self, id: &str) {
        self.trading.whole_placed.retain(|_, placed| {
            placed.id != id && placed.payload.client_oid.as_deref() != Some(id)
        });
    }

    /// An order that triggered before it was listed keeps its cancel route, as it may rest on. A complete
    /// list asked for at `started` that shows no row of it ends that; `unproven` names the symbols the
    /// list does not speak for.
    pub(crate) fn retire_fired(
        &mut self,
        store: &safe_cex_engine::Store,
        started: f64,
        unproven: &[String],
    ) {
        let over: Vec<String> = (self.trading.acknowledged.iter())
            .filter(|(id, (symbol, _))| {
                self.fired_before(id, started)
                    && !unproven.iter().any(|own| own.is_empty() || own == symbol)
                    && !(store.orders().iter())
                        .any(|o| native_id(o) == **id || o.parent_id.as_ref() == Some(*id))
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in over {
            self.trading.acknowledged.remove(&id);
        }
    }

    /// A settled order's placement custody ends under its native and client ids alike.
    fn retire_acknowledged(&mut self, order: &Order) {
        self.trading.acknowledged.remove(&native_id(order));
        if let Some(client) = &order.client_order_id {
            self.trading.acknowledged.remove(client);
        }
    }

    /// Native placement custody: each acknowledged ID keeps its own cancel call
    /// until the stream observes it.
    fn acknowledge(
        &mut self,
        cx: &Cx<'_, Pending>,
        request: &Request,
        data: Option<&ReplyData<'_>>,
        ids: &[String],
    ) {
        let p = &request.call.payload;
        let symbol = p.symbol.clone().unwrap_or_default();
        for id in ids {
            if cx
                .store
                .orders()
                .iter()
                .any(|o| o.id == *id || o.parent_id.as_ref() == Some(id))
                || self.order_ended(id)
            {
                continue;
            }
            let strategy = matches!(
                request.call.path,
                paths::PLACE_TPSL | paths::PLACE_TRAILING | paths::UTA_STRATEGY
            );
            let mut payload = if self.account.uta {
                Payload {
                    category: (!strategy).then(|| self.product().to_uppercase()),
                    order_id: Some(id.clone()),
                    ..Payload::default()
                }
            } else {
                let mut payload = Payload {
                    symbol: Some(symbol.clone()),
                    product_type: p.product_type.clone(),
                    margin_coin: p.margin_coin.clone(),
                    ..Payload::default()
                };
                payload.order_id_list = Some(vec![CancelId {
                    order_id: id.clone(),
                }]);
                if strategy {
                    payload.plan_type = p.plan_type.clone();
                }
                payload
            };
            if p.client_oid.as_deref() == Some(id)
                && data.is_some_and(|d| d.order_id.text().is_empty())
            {
                // Native identity was not returned: only UTA accepts a client-id cancel here.
                if self.account.uta {
                    payload.order_id = None;
                    payload.client_oid = Some(id.clone());
                }
            }
            let kind = if strategy {
                if request.call.path == paths::PLACE_TRAILING {
                    OrderType::TrailingStopLoss
                } else if p.plan_type.as_deref().is_some_and(|t| t.contains("profit")) {
                    OrderType::TakeProfit
                } else {
                    OrderType::StopLoss
                }
            } else {
                OrderType::Limit
            };
            let order = Order {
                id: id.clone(),
                symbol: symbol.clone(),
                kind,
                parent_id: None,
                status: OrderStatus::Open,
                side: OrderSide::Buy,
                price: 0.0,
                amount: 0.0,
                filled: 0.0,
                remaining: 0.0,
                reduce_only: false,
                close: None,
                client_order_id: p.client_oid.clone(),
                time_in_force: None,
                last_update: cx.now,
                trigger_type: None,
                take_profit: None,
                stop_loss: None,
                extra: None,
            };
            let unresolved = !self.account.uta
                && p.client_oid.as_deref() == Some(id)
                && data.is_some_and(|d| d.order_id.text().is_empty());
            self.trading.acknowledged.insert(
                id.clone(),
                (
                    symbol.clone(),
                    Planned {
                        path: if unresolved {
                            ""
                        } else if self.account.uta {
                            if strategy {
                                paths::UTA_CANCEL_STRATEGY
                            } else {
                                paths::UTA_CANCEL
                            }
                        } else if strategy {
                            paths::CANCEL_PLAN
                        } else {
                            paths::BATCH_CANCEL
                        },
                        payload,
                        effect: Effect::Cancel {
                            orders: vec![order],
                            idempotent_missing: true,
                        },
                    },
                ),
            );
        }
    }

    fn retain_trailing(&mut self, request: &Request, ids: &[String]) {
        let p = &request.call.payload;
        let trailing = p
            .callback_ratio
            .as_ref()
            .or(p.new_callback_ratio.as_ref())
            .and_then(|v| v.parse().ok())
            .map(|v| ("ratio".to_owned(), v))
            .or_else(|| {
                p.trailing_stop_params
                    .as_ref()
                    .and_then(|rows| rows.first())
                    .and_then(|v| {
                        v.trail_variance
                            .parse()
                            .ok()
                            .map(|variance| (v.trail_type.to_owned(), variance))
                    })
            });
        if let Some(trailing) = trailing {
            for id in ids {
                if self.order_revision(id) <= request.stream_revision {
                    self.account.trailing.insert(id.clone(), trailing.clone());
                }
            }
        }
    }

    /// A confirmed setting write, through one Store closure per table.
    fn apply_setting(&mut self, cx: &mut Cx<'_, Pending>, effect: &Effect) {
        self.account.config_at = Some(cx.now);
        self.account.settings_version += 1;
        // Frame-fed: keep this write's value until the source's frames agree.
        match effect {
            Effect::Mode(_) => cx.hold_setting(SettingKey::Hedged),
            Effect::Leverage { symbol, .. } => {
                cx.hold_setting(SettingKey::Leverage(symbol.clone()))
            }
            Effect::Margin { symbol, .. } => {
                cx.hold_setting(SettingKey::MarginType(symbol.clone()))
            }
            _ => {}
        }
        match effect {
            Effect::Mode(hedged) => cx.store.set_hedged(*hedged),
            Effect::Leverage { symbol, .. } | Effect::Margin { symbol, .. } => {
                cx.store.update_setting(symbol, |s| match effect {
                    Effect::Leverage { leverage, side, .. } => {
                        let leverage = *leverage;
                        if *side != Some(PositionSide::Short) {
                            s.leverage = leverage;
                            s.buy_leverage = Some(leverage);
                        }
                        if *side != Some(PositionSide::Long) {
                            s.sell_leverage = Some(leverage);
                        }
                    }
                    Effect::Margin { margin, .. } => s.margin_type = Some(*margin),
                    _ => {}
                })
            }
            _ => {}
        }
        cx.store.update_positions(|p| match effect {
            Effect::Leverage {
                symbol,
                leverage,
                side,
            } if &p.symbol == symbol && side.is_none_or(|side| p.side == side) => {
                p.leverage = *leverage
            }
            Effect::Margin { symbol, margin } if &p.symbol == symbol => {
                p.margin_type = Some(*margin)
            }
            Effect::Mode(hedged) => {
                p.position_mode = Some(if *hedged {
                    PositionMode::Hedged
                } else {
                    PositionMode::Oneway
                })
            }
            _ => {}
        });
    }

    pub(crate) fn apply_symbol_config(
        &self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        row: &SymbolConfig,
    ) {
        cx.store.set_hedged(is_hedged(&row.pos_mode));
        let kind = margin(&row.margin_mode);
        let leverage = if kind == MarginType::Cross {
            row.crossed_margin_leverage.or(1.0)
        } else {
            first(&[row.isolated_long_lever, row.isolated_short_lever]).unwrap_or(1.0)
        };
        cx.store.update_setting(symbol, |s| {
            s.leverage = leverage;
            s.margin_type = Some(kind);
            if kind == MarginType::Isolated && is_hedged(&row.pos_mode) {
                if let Some(long) = row.isolated_long_lever.0 {
                    s.buy_leverage = Some(long);
                }
                if let Some(short) = row.isolated_short_lever.0 {
                    s.sell_leverage = Some(short);
                }
                // Legacy scalar settings represent the long rail.
                s.leverage = s.buy_leverage.unwrap_or(leverage);
            } else {
                s.buy_leverage = Some(leverage);
                s.sell_leverage = Some(leverage);
            }
        });
    }

    pub(crate) fn trade_http_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
    ) {
        // Every managed write failure here passes through engine HttpFailed,
        // including the collector's integrity refusal for malformed bodies.
        if !request.call.read()
            && let Some(job) = self.trading.active.as_mut()
            && job.id == request.command
        {
            job.engine_unknown_event = true;
        }
        self.trade_call_failed(cx, request, error, true);
    }

    /// A call that failed before or after release. A released read may retry
    /// natively (250·n ms, three times) on the Plan's own timer.
    #[inline(never)]
    pub(crate) fn trade_call_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        mut error: VenueError,
        released: bool,
    ) {
        let Some(mut job) = self.trading.active.take() else {
            return;
        };
        if job.id != request.command || job.plan.is_none() {
            self.trading.active = Some(job);
            return;
        }
        let plan = job.plan.clone().expect("live Plan");
        if request.call.read() {
            let once = matches!(
                &request.call.effect,
                Effect::PresetRead(_) | Effect::EditCheck { .. }
            );
            if released && !once && request.read_retries < 3 {
                let delay = 250 * (u32::from(request.read_retries) + 1);
                if cx
                    .continue_serial_plan_after(
                        &plan,
                        &request.slot,
                        &request.context,
                        delay,
                        serial(Operation::Read),
                    )
                    .is_ok()
                {
                    job.retry = Some(Request {
                        read_retries: request.read_retries + 1,
                        ..request
                    });
                    self.trading.active = Some(job);
                    return;
                }
            }
            if let Effect::ConfirmPlanGone {
                order, unproven, ..
            } = &request.call.effect
            {
                let (order, unproven) = (order.clone(), unproven.clone());
                return self.plan_cancel_unproven(cx, job, None, &order, unproven);
            }
            if let Effect::PriceRead(symbol) = &request.call.effect {
                return self.end(cx, job, None, unread("Bitget", symbol));
            }
            // Bitget accepted the edit, but a Plan whose last call failed cannot succeed.
            if let Effect::ConfirmStopSize { updated, .. } = &request.call.effect {
                return self.stop_size_unconfirmed(cx, job, None, &updated[0].symbol);
            }
            if let Effect::HeldSize { refusal, .. } = &request.call.effect {
                self.end(cx, job, None, (**refusal).clone());
                self.refresh_orders(cx, false);
                return;
            }
            if matches!(request.call.effect, Effect::ExecutionRead(_)) {
                return self.end(cx, job, None, execution_unavailable());
            }
            // Planning keeps what depends on it. Another order of the same cancel does not.
            if let Effect::PresetRead(_) = request.call.effect {
                return self.drive(cx, job, At::Data(&request.slot, &request.context));
            }
            let resolve = request.call.is_resolve();
            let error = if resolve {
                error.outcome(Outcome::Unknown)
            } else if self.account.uta {
                not_sent("Bitget UTA metadata could not be resolved")
            } else {
                not_sent("Bitget position mode or margin type could not be resolved")
            };
            self.end(cx, job, None, error);
            if resolve {
                self.refresh_orders(cx, false);
            }
            return;
        }
        restore_canceling(cx, &request.call);
        if released || request.signature_retry {
            // A released write, or a resend after the first attempt reached the venue.
            error.outcome = Some(Outcome::Unknown);
            error.message.push_str(
                ". This change wasn’t confirmed. Check your open orders before trying again.",
            );
        }
        if released && request.call.is_place() {
            self.account.orders_version = self.account.orders_version.wrapping_add(1);
        }
        if error.outcome == Some(Outcome::Unknown)
            && job.is_plain_cancel()
            && let Effect::Cancel { orders, .. } = &request.call.effect
        {
            self.check_unknown_cancels(cx, orders);
        }
        if job.past_entries && request.call.is_place() {
            error = request.call.named_failure(&job.intent, error);
            if !job.calls.is_empty() {
                self.keep_failure(cx, &mut job, error);
                return self.drive(cx, job, At::Data(&request.slot, &request.context));
            }
        }
        let _ = cx.finish_plan_failed_call(&plan, &request.slot, &request.context);
        self.end(cx, job, None, error);
        if released {
            self.refresh_orders(cx, false);
        }
    }

    #[inline(never)]
    fn retry_read(&mut self, cx: &mut Cx<'_, Pending>, mut job: Job, request: Request) {
        let plan = job.plan.clone().expect("live Plan");
        let delay = 250 * (u32::from(request.read_retries) + 1);
        match cx.continue_serial_plan_after(
            &plan,
            &request.slot,
            &request.context,
            delay,
            serial(Operation::Read),
        ) {
            Ok(()) => {
                job.retry = Some(Request {
                    read_retries: request.read_retries + 1,
                    ..request
                });
                self.trading.active = Some(job);
            }
            Err(reason) => {
                let current = Some((&request.slot, &request.context));
                let error = VenueError::new(reason.venue_error().message).outcome(Outcome::Unknown);
                self.end(cx, job, current, error);
                self.refresh_orders(cx, false);
            }
        }
    }

    /// Bitget no longer has these, which does not say how they ended: the engine settles
    /// each before the cancel succeeds. One this command already cancelled is settled.
    fn note_gone(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &Job,
        request: &Request,
        orders: &[Order],
    ) {
        let book = match request.call.path {
            paths::CANCEL_PLAN => {
                let plan = request.call.payload.plan_type.as_deref();
                plan.and_then(pending_plan_type).map(Book::Plan)
            }
            paths::UTA_CANCEL_STRATEGY => Some(Book::Strategy),
            _ => Some(Book::Regular),
        };
        for order in orders {
            let native = native_id(order);
            if job.settled_if_absent.contains(&native) && !job.kept_unnamed.contains(&native) {
                continue;
            }
            // A preset leg its caller never named says nothing about the entry's cancel.
            if book == Some(Book::Regular)
                && order.id != native
                && !cx.cancel_asked_for(request.command, &order.id)
            {
                continue;
            }
            let target = book.map(|book| Target {
                by_client: order.client_order_id.as_ref() == Some(&native),
                symbol: order.symbol.clone(),
                native,
                book,
            });
            self.cancel_found_gone(cx, request.command, &order.id, target);
        }
    }

    /// A fresh, complete pending-plan read no longer lists the plan: it is gone,
    /// canceled or triggered, so the row leaves the Store without a Canceled claim.
    fn plan_cancel_proven_gone(&mut self, cx: &mut Cx<'_, Pending>, order: &Order, endpoint: &str) {
        let id = native_id(order);
        self.trading.acknowledged.remove(&id);
        self.forget_order(cx, &order.id);
        cx.event(
            safe_cex_engine::Level::Info,
            "bitget.cancel.confirmed",
            "A pending-plan read answered an empty cancel acknowledgement",
            vec![
                ("orderId", id.into()),
                ("result", "absent".into()),
                ("accountMode", "classic".into()),
                ("endpoint", format!("orders-plan-pending:{endpoint}").into()),
            ],
        );
    }

    /// The plan may still be live: the cancel stays Unknown, as before the read.
    fn plan_cancel_unproven(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: Job,
        current: Option<(&Slot, &Context)>,
        order: &Order,
        unproven: String,
    ) {
        restore_status(cx, order);
        self.check_unknown_cancels(cx, std::slice::from_ref(order));
        // The cancel's fact is Accepted (Bitget answered it); the plan's fate is not.
        if let Some(plan) = &job.plan {
            let inherited = cx.inherit_plan_uncertainty(plan);
            debug_assert!(inherited.is_ok(), "{inherited:?}");
        }
        let error = VenueError::new(unproven_cancel_text(unproven)).outcome(Outcome::Unknown);
        self.end(cx, job, current, error);
        self.refresh_orders(cx, false);
    }

    /// Bitget accepted an edit of price and size, and nothing proves which size it kept.
    fn stop_size_unconfirmed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: Job,
        current: Option<(&Slot, &Context)>,
        symbol: &str,
    ) {
        // The edit's fact is Accepted, which alone would project a failure as known.
        if let Some(plan) = &job.plan {
            let inherited = cx.inherit_plan_uncertainty(plan);
            debug_assert!(inherited.is_ok(), "{inherited:?}");
        }
        let mut error = VenueError::new(format!(
            "Bitget accepted your {symbol} stop or take profit change, but its size couldn’t be confirmed. Check your open orders before trying again."
        ))
        .outcome(Outcome::Unknown);
        error.presents = true;
        self.end(cx, job, current, error);
        self.refresh_orders(cx, false);
    }

    /// Issues a read retry on the slot the Plan's timer handed back.
    #[inline(never)]
    fn reissue(&mut self, cx: &mut Cx<'_, Pending>, job: Job, slot: Slot, retry: Request) {
        let plan = job.plan.clone().expect("live Plan");
        match cx.plan_leg_context(&plan, &slot) {
            Ok(context) => {
                let request = Request {
                    slot,
                    context,
                    ..retry
                };
                self.send_call(cx, job, request);
            }
            Err(reason) => {
                let error = VenueError::new(reason.venue_error().message);
                self.end(cx, job, None, error);
            }
        }
    }

    fn commit_amended_presets(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        old: &str,
        next: &str,
        sources: &[Order],
        stream_revision: u64,
    ) {
        if old == next || self.order_terminal(next) {
            return;
        }
        let Some(parent) = cx
            .store
            .order(next)
            .filter(|o| o.status == OrderStatus::Open)
            .cloned()
        else {
            return;
        };
        for source in sources.iter().filter(|o| is_preset_child(o)) {
            let price = if source.kind == OrderType::StopLoss {
                parent.stop_loss
            } else {
                parent.take_profit
            };
            if price != Some(source.price) {
                continue;
            }
            let suffix = if source.kind == OrderType::StopLoss {
                "__stop_loss"
            } else {
                "__take_profit"
            };
            let id = format!("{next}{suffix}");
            if self.order_terminal(&id) {
                continue;
            }
            if let Some(existing) = cx.store.order(&id) {
                if existing.status != OrderStatus::Open
                    || existing.parent_id.as_deref() != Some(next)
                    || existing.kind != source.kind
                    || existing.price != source.price
                {
                    continue;
                }
                // Detail can advance an early replacement push, but not a later one.
                // Omitted selectors do not erase the unchanged preset's observed reference.
                let reconcile_amount = self.order_revision(&id) <= stream_revision;
                cx.store.update_order(&id, |child| {
                    if reconcile_amount {
                        child.amount = parent.amount;
                        child.filled = parent.filled;
                        child.remaining = parent.remaining;
                        child
                            .extra
                            .get_or_insert_with(OrderExtra::default)
                            .remaining_native =
                            parent.extra.as_ref().and_then(|e| e.remaining_native);
                    }
                    if let Some(source_extra) = source.extra.as_ref() {
                        let extra = child.extra.get_or_insert_with(OrderExtra::default);
                        extra.sl_trigger_type =
                            extra.sl_trigger_type.or(source_extra.sl_trigger_type);
                        extra.tp_trigger_type =
                            extra.tp_trigger_type.or(source_extra.tp_trigger_type);
                    }
                });
                continue;
            }
            let mut child = source.clone();
            child.id = id.clone();
            child.parent_id = Some(next.into());
            child.amount = parent.amount;
            child.filled = parent.filled;
            child.remaining = parent.remaining;
            child.client_order_id = parent.client_order_id.clone();
            if let Some(extra) = child.extra.as_mut() {
                extra.remaining_native = parent.extra.as_ref().and_then(|e| e.remaining_native);
            }
            child.last_update = cx.now;
            self.mark_opened(cx.now, &id);
            cx.store.upsert_order(child);
        }
    }

    fn commit_amend(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        old: &str,
        next: &str,
        values: (f64, f64, Option<Order>, u64),
        client: &str,
    ) {
        let (price, amount, fallback, stream_revision) = values;
        let original = cx.store.order(old).cloned().or(fallback);
        let newer_stream = self.order_revision(old) > stream_revision;
        if old != next {
            self.mark_canceled(cx, old);
        }
        if self.order_terminal(next)
            || (old == next
                && original.as_ref().is_some_and(|o| {
                    matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
                }))
        {
            return;
        }
        // An entry that had neither has neither after its edit.
        if original.as_ref().is_some_and(|order| {
            order.kind == OrderType::Limit
                && order.stop_loss.is_none()
                && order.take_profit.is_none()
        }) && !self.presets_unread(old)
        {
            self.presets_none(cx.store, cx.now, next);
        }
        if let Some(mut order) = original {
            if old != next && cx.store.order(next).is_some() {
                return;
            }
            // Old-ID events describe the canceled order, not its replacement.
            if old != next || !newer_stream {
                order.price = price;
                order.amount = amount;
                amend_remaining(&mut order, self.inverse());
            }
            order.id = next.to_owned();
            order.client_order_id = Some(client.to_owned());
            order.status = OrderStatus::Open;
            self.mark_opened(cx.now, next);
            cx.store.upsert_order(order);
        }
    }
}

fn command_id(command: &Command) -> Option<u32> {
    match command {
        Command::PlaceOrders { command, .. }
        | Command::CancelOrders { command, .. }
        | Command::CancelOrdersWithSymbols { command, .. }
        | Command::CancelSymbolOrders { command, .. }
        | Command::AmendOrder { command, .. }
        | Command::SetLeverage { command, .. }
        | Command::SetMarginType { command, .. }
        | Command::SetPositionMode { command, .. }
        | Command::Venue {
            command,
            action: safe_cex_engine::VenueAction::CancelAccountOrders,
        } => Some(*command),
        _ => None,
    }
}
fn symbols(cx: &Cx<'_, Pending>, command: &Command) -> Vec<String> {
    let mut result = match command {
        Command::PlaceOrders { orders, .. } => orders.iter().map(|o| o.symbol.clone()).collect(),
        Command::AmendOrder { id, .. } => cx
            .store
            .order(id)
            .map(|o| vec![o.symbol.clone()])
            .unwrap_or_default(),
        Command::SetLeverage { symbol, .. } | Command::SetMarginType { symbol, .. } => {
            vec![symbol.clone()]
        }
        _ => vec![],
    };
    let mut seen = HashSet::new();
    result.retain(|s| seen.insert(s.clone()));
    result
}
fn needs_position_read(cx: &Cx<'_, Pending>, command: &Command, uta: bool) -> bool {
    if let Command::PlaceOrders { orders, .. } = command {
        orders.iter().any(|o| {
            is_algo(o.kind)
                && o.kind != OrderType::TrailingStopLoss
                && (o.amount > 0.0 || uta)
                && !cx.store.positions().iter().any(|p| {
                    p.symbol == o.symbol
                        && p.side == protected_position(o.side)
                        && p.contracts > 0.0
                })
        })
    } else if uta && let Command::AmendOrder { id, .. } = command {
        cx.store.order(id).is_some_and(|o| {
            is_algo(o.kind)
                && o.kind != OrderType::TrailingStopLoss
                && !cx.store.positions().iter().any(|p| {
                    p.symbol == o.symbol
                        && p.side == protected_position(o.side)
                        && p.contracts > 0.0
                })
        })
    } else {
        false
    }
}
fn mint(cx: &Cx<'_, Pending>) -> Result<String, String> {
    safe_cex_crypto::uuid::uuid_with_entropy(|bytes| cx.fill_entropy(bytes))
}
/// How long an accepted whole-position TP/SL stands in for its unstreamed row.
const WHOLE_ROW_WAIT_MS: f64 = 10_000.0;
/// Bitget's rows never say whether a TP/SL is whole-position, so its client ID does.
/// Minted by `bitgetClientOrderIdRule` in clientOrderId.ts.
const WHOLE_TAG: &str = "tsfullpos";
pub(crate) fn is_whole_tag(client: &str) -> bool {
    client.starts_with(WHOLE_TAG)
}
fn whole_slot(payload: &Payload) -> Option<(String, &'static str)> {
    Some((payload.symbol.clone()?, payload.pos_side?))
}
fn below_lot_refusal(m: &Market, amount: f64) -> VenueError {
    VenueError::new(format!(
        "Order size {} {base} is below Bitget's smallest order step of {} {base}.",
        num::format(amount),
        num::format(m.precision.amount),
        base = m.base,
    ))
    .kind(ErrorKind::InvalidInput)
    .outcome(Outcome::NotSent)
}
/// A typed stop size that rounds to 0, which Bitget would read as the whole position.
fn stop_below_lot(m: &Market, amount: f64) -> Option<VenueError> {
    (amount != 0.0 && num::adjust(amount, m.precision.amount) == 0.0)
        .then(|| below_lot_refusal(m, amount))
}
/// Only the caller's mark asks for one. Without it, or under Auto SL's own ID, an amount of 0
/// keeps the size held now: an unmarked stop may be Auto SL's, which must stay a separate order.
fn whole_position(o: &PlaceOrderOpts) -> bool {
    matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit)
        && o.amount == 0.0
        && o.client_order_id.as_deref().is_some_and(is_whole_tag)
}
fn side_text(side: OrderSide) -> &'static str {
    if side == OrderSide::Buy {
        "buy"
    } else {
        "sell"
    }
}
fn opening_side(side: OrderSide) -> &'static str {
    if side == OrderSide::Buy {
        "long"
    } else {
        "short"
    }
}
fn protected_side(side: OrderSide) -> &'static str {
    if side == OrderSide::Buy {
        "short"
    } else {
        "long"
    }
}
fn protected_position(side: OrderSide) -> PositionSide {
    if side == OrderSide::Buy {
        PositionSide::Short
    } else {
        PositionSide::Long
    }
}
fn margin_text(margin: MarginType) -> &'static str {
    if margin == MarginType::Cross {
        "crossed"
    } else {
        "isolated"
    }
}
fn tif(value: Option<TimeInForce>) -> &'static str {
    match value.unwrap_or(TimeInForce::GoodTillCancel) {
        TimeInForce::GoodTillCancel => "gtc",
        TimeInForce::ImmediateOrCancel => "ioc",
        TimeInForce::FillOrKill => "fok",
        TimeInForce::PostOnly => "post_only",
    }
}
fn trigger(value: Option<StopTriggerType>) -> &'static str {
    if value == Some(StopTriggerType::LastPrice) {
        "fill_price"
    } else {
        "mark_price"
    }
}
fn uta_trigger(value: Option<StopTriggerType>) -> &'static str {
    if value == Some(StopTriggerType::LastPrice) {
        "market"
    } else {
        "mark"
    }
}
/// A cancel-and-replace order is new, so it carries only what is left of the total.
/// A full-position stop's amount of 0 stays 0.
fn replacement_size(total: f64, filled: f64, market: &Market) -> Result<f64, String> {
    if filled <= 0.0 {
        return Ok(total);
    }
    if total <= filled {
        return Err(format!(
            "Bitget amendment size must exceed the {filled} already filled"
        ));
    }
    Ok(num::adjust(total - filled, market.precision.amount))
}
fn amend_remaining(order: &mut Order, inverse: bool) {
    let native = clean((order.amount - order.filled).max(0.0));
    order.remaining = if inverse && order.price > 0.0 {
        (native / order.price * 100_000_000.0).round() / 100_000_000.0
    } else {
        native
    };
    if inverse {
        order
            .extra
            .get_or_insert_with(OrderExtra::default)
            .remaining_native = Some(native);
    }
}
fn number(v: f64, step: f64) -> String {
    num::format(num::adjust(v, step))
}
fn floor_lot(v: f64, step: f64) -> f64 {
    if step > 0.0 {
        clean(((v / step) + 1e-10).floor() * step)
    } else {
        v
    }
}
/// Why a cancel of `id` with no row, acknowledgement or kept copy is refused unsent.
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
impl BitgetFutures {
    /// A Classic edit in progress here: Bitget ends the old order and opens a new id, and the old
    /// one's row can arrive before the reply that names the new one.
    pub(crate) fn replaced_by_edit(&self, id: &str) -> bool {
        !self.account.uta
            && self.trading.active.as_ref().is_some_and(|job| {
                job.planned
                    && matches!(job.intent, Command::AmendOrder { .. })
                    && job.original.as_ref().is_some_and(|o| native_id(o) == id)
            })
    }
}
pub(crate) fn native_id(order: &Order) -> String {
    order.parent_id.clone().unwrap_or_else(|| order.id.clone())
}
/// One result for each order the cancel names, in its order; none when the call lacks one.
fn batch_cancel_rows(
    intent: &Command,
    orders: &[Order],
    accepted: &HashSet<String>,
    failures: &[Failure],
) -> Vec<ElementResult> {
    let named: Vec<&str> = match intent {
        Command::CancelOrders { ids, .. } => ids.iter().map(String::as_str).collect(),
        Command::CancelOrdersWithSymbols { orders, .. } => {
            orders.iter().map(|named| named.id.as_str()).collect()
        }
        _ => return Vec::new(),
    };
    let row = |id: &str| {
        let order = orders.iter().find(|o| o.id == id || native_id(o) == id)?;
        let native = native_id(order);
        if accepted.contains(&native) {
            return Some(ElementResult::Applied {
                effect: AppliedEffect::Cancel,
                target_order_id: Some(id.to_owned()),
                position_key: None,
            });
        }
        let refusal = failures.iter().find(|row| {
            row.order(orders)
                .is_some_and(|own| native_id(own) == native)
        });
        let Some(refusal) = refusal else {
            let error = VenueError::new("Bitget didn’t confirm this cancellation");
            return Some(ElementResult::Unknown {
                error: Box::new(error.outcome(Outcome::Unknown)),
            });
        };
        let code = refusal.error_code.0.map(|code| code as i64);
        let native = Native {
            code: code.map_or(NativeCode::None, NativeCode::Int),
            message: &refusal.error_msg,
        };
        let verdict = CODES.verdict(&native, Intent::Cancel);
        let mut error = VenueError::new(refusal.error_msg.clone());
        error.kind = verdict.kind();
        if let Some(code) = code {
            error = error.venue_code(code.to_string());
        }
        Some(if verdict.is_refusal() {
            ElementResult::NotSent {
                error: Some(Box::new(error.outcome(Outcome::Rejected))),
            }
        } else {
            ElementResult::Unknown {
                error: Box::new(error.outcome(Outcome::Unknown)),
            }
        })
    };
    named
        .iter()
        .map(|id| row(id))
        .collect::<Option<_>>()
        .unwrap_or_default()
}
fn related(orders: &[Order], order: &Order) -> Vec<Order> {
    let id = native_id(order);
    orders
        .iter()
        .filter(|o| native_id(o) == id)
        .cloned()
        .collect()
}
/// Every plan type `plan_type` maps, plus untyped triggers.
const NUKE_PLAN_TYPES: [&str; 7] = [
    "normal_plan",
    "profit_plan",
    "loss_plan",
    "pos_profit",
    "pos_loss",
    "track_plan",
    "moving_plan",
];
fn fallback_plan(order: &Order) -> &'static str {
    match (order.kind, order.amount > 0.0) {
        (OrderType::TakeProfit, true) => "profit_plan",
        (OrderType::TakeProfit, false) => "pos_profit",
        (OrderType::TrailingStopLoss, _) => "track_plan",
        (_, true) => "loss_plan",
        _ => "pos_loss",
    }
}
fn place_opts(order: &Order) -> PlaceOrderOpts {
    PlaceOrderOpts {
        symbol: order.symbol.clone(),
        kind: order.kind,
        side: order.side,
        amount: order.amount,
        price: Some(order.price),
        trigger_price: None,
        stop_loss: order.stop_loss,
        take_profit: order.take_profit,
        reduce_only: Some(order.reduce_only),
        time_in_force: order.time_in_force,
        trigger_type: order.trigger_type,
        tp_trigger_type: order.trigger_type,
        sl_trigger_type: order.trigger_type,
        client_order_id: None,
        close: order.close,
        stp_mode: None,
        max_slippage_pct: None,
        bybit_bbo: None,
        bybit_slippage_tolerance_ticks: None,
        implied_volatility: None,
        attached_stop_scope: None,
        replaces_order_id: None,
    }
}

impl Planned {
    /// The leg that stays where this edit takes the other one off a TP/SL pair.
    fn kept_leg(&self) -> Option<&Order> {
        match &self.effect {
            Effect::ProtectiveAmend {
                sources, cleared, ..
            } if !cleared.is_empty() => sources.first(),
            _ => None,
        }
    }

    fn at_held_size(&self, size: f64) -> Self {
        let mut call = self.clone();
        call.payload.qty = Some(num::format(size));
        if let Effect::ProtectiveAmend {
            sources, updated, ..
        } = &mut call.effect
        {
            *updated = sources.clone();
            for row in updated {
                row.amount = size;
                row.remaining = size;
            }
        }
        call
    }

    /// This stop as a new order of `size`. Its ID is fresh but keeps the caller's namespace.
    fn at_smaller_size(&self, size: f64, minted: String) -> Self {
        let mut call = self.clone();
        let payload = &mut call.payload;
        let is_take_profit = payload.cover.is_some_and(|cover| cover.is_take_profit);
        let id = safe_cex_engine::client_order_id::inherit_prefix(
            self.payload.client_oid.as_deref(),
            minted,
            8,
            is_take_profit,
        );
        if let Some(cover) = &mut payload.cover {
            cover.retried = true;
        }
        if let Some(close) = &mut payload.close_diagnostic {
            close.submitted = size;
            close.client.clone_from(&id);
        }
        payload.client_oid = Some(id);
        payload.set_stop_size(size);
        call
    }

    fn is_stop_place(&self) -> bool {
        self.is_place()
            && matches!(
                self.path,
                paths::PLACE_TPSL | paths::PLACE_TRAILING | paths::UTA_STRATEGY
            )
    }

    /// The orders this places, as a user would name them.
    fn leg_names(&self) -> Vec<String> {
        let payload = &self.payload;
        let symbol = payload.symbol.as_deref().unwrap_or_default();
        let at =
            |price: Option<&String>| price.map_or_else(String::new, |price| format!(" at {price}"));
        if self.is_stop_place() {
            let plan = payload.plan_type.as_deref().unwrap_or_default();
            let kind = if payload.trailing_stop_params.is_some() || plan == "track_plan" {
                "trailing stop"
            } else if payload.take_profit.is_some() || matches!(plan, "profit_plan" | "pos_profit")
            {
                "take profit"
            } else {
                "stop loss"
            };
            let price = (payload.trigger_price.as_ref())
                .or(payload.take_profit.as_ref())
                .or(payload.stop_loss.as_ref());
            return vec![format!("{symbol} {kind}{}", at(price))];
        }
        let rows = payload.order_list.as_deref();
        rows.unwrap_or(std::slice::from_ref(payload))
            .iter()
            .map(|row| {
                let side = row.side.unwrap_or_default();
                let kind = row.order_type.unwrap_or_default();
                format!("{symbol} {side} {kind} order{}", at(row.price.as_ref()))
            })
            .collect()
    }

    /// Names the failed leg when the command placed more than this one order.
    fn named_failure(&self, intent: &Command, mut error: VenueError) -> VenueError {
        if matches!(intent, Command::PlaceOrders { orders, .. } if orders.len() > 1) {
            let result = if error.outcome == Some(Outcome::Unknown) {
                "sent but not confirmed"
            } else {
                "not placed"
            };
            let legs = self.leg_names().join_with(", ");
            error.message = format!("{legs} {result}: {}", error.message);
            error.presents = true;
        }
        error
    }

    /// Takes orders Bitget refused out of the size of a stop still to be sent with them.
    fn without(&mut self, refused_call: &Self, refused: &[Payload], hedged: bool) {
        let Some(cover) = &mut self.payload.cover else {
            return;
        };
        if self.payload.symbol != refused_call.payload.symbol {
            return;
        }
        for part in refused.iter().filter_map(|row| row.part) {
            if part.closes(cover.side, hedged) {
                cover.held += part.amount;
            } else if part.opens(cover.side) {
                cover.entries -= part.amount;
            }
        }
        if let Some(size) = cover.full() {
            self.payload.set_stop_size(size);
        }
    }

    fn identities(&self) -> Vec<OrderIdentityReceipt> {
        let mut receipts = Vec::new();
        match self.effect {
            Effect::Place { .. } => self.payload.placement_identities(None, &mut receipts),
            Effect::Amend { .. } => {
                if let (Some(symbol), Some(identity)) =
                    (&self.payload.symbol, &self.payload.new_client_oid)
                {
                    receipts.push(OrderIdentityReceipt {
                        symbol: symbol.clone(),
                        kind: OrderIdentityKind::ClientOrderId,
                        identity: identity.clone(),
                    });
                }
            }
            _ => {}
        }
        receipts
    }
}
impl Payload {
    fn set_stop_size(&mut self, size: f64) {
        let size = Some(num::format(size));
        if self.qty.is_some() {
            self.qty = size;
        } else {
            self.size = size;
        }
    }
    fn copy_leg(&mut self, from: &Payload, leg: OrderType) {
        if leg == OrderType::StopLoss {
            self.stop_loss.clone_from(&from.stop_loss);
            self.sl_trigger_by = from.sl_trigger_by;
            self.sl_order_type = from.sl_order_type;
            self.sl_limit_price.clone_from(&from.sl_limit_price);
        } else {
            self.take_profit.clone_from(&from.take_profit);
            self.tp_trigger_by = from.tp_trigger_by;
            self.tp_order_type = from.tp_order_type;
            self.tp_limit_price.clone_from(&from.tp_limit_price);
        }
    }
    fn forget_leg(&mut self, leg: OrderType) {
        self.copy_leg(&Payload::default(), leg);
    }
    fn drops_leg(&self, leg: OrderType) -> bool {
        let sent = if leg == OrderType::StopLoss {
            &self.stop_loss
        } else {
            &self.take_profit
        };
        sent.as_deref() == Some("0")
    }
    fn legs(&self) -> [Option<&str>; 8] {
        [
            self.stop_loss.as_deref(),
            self.sl_trigger_by,
            self.sl_order_type,
            self.sl_limit_price.as_deref(),
            self.take_profit.as_deref(),
            self.tp_trigger_by,
            self.tp_order_type,
            self.tp_limit_price.as_deref(),
        ]
    }
    /// Bitget removes a leg sent as "0"; an empty one is ignored (live, 2026-12-24).
    fn drop_leg(&mut self, leg: OrderType) {
        if leg == OrderType::StopLoss {
            self.stop_loss = Some("0".into());
        } else {
            self.take_profit = Some("0".into());
        }
    }

    fn placement_identities(
        &self,
        outer_symbol: Option<&str>,
        receipts: &mut Vec<OrderIdentityReceipt>,
    ) {
        let symbol = self.symbol.as_deref().or(outer_symbol);
        if let (Some(symbol), Some(identity)) = (symbol, &self.client_oid) {
            receipts.push(OrderIdentityReceipt {
                symbol: symbol.into(),
                kind: OrderIdentityKind::ClientOrderId,
                identity: identity.clone(),
            });
        }
        if let Some(orders) = &self.order_list {
            for order in orders {
                order.placement_identities(symbol, receipts);
            }
        }
    }
}

fn leverage_limit(value: f64, fallback: f64) -> f64 {
    if value == 0.0 { fallback } else { value }
}

/// Only 40922 ("Only work order modifications are allowed": not a `live` limit) says nothing
/// against a fresh placement; any other refusal would refuse the replacement too, means the
/// order is gone, or is unknown, so the order stays untouched (TEAL-31, README).
fn modify_refusal_allows_replacement(code: f64) -> bool {
    code == 40922.0
}

/// Refused before any request was sent.
fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}

fn serial(operation: Operation) -> SerialCall {
    SerialCall {
        auth: Default::default(),
        operation,
        timeout_ms: CALL_MS,
        // Mutations carry the one native 40009 resend; reads never resend.
        attempts: if matches!(operation, Operation::Mutation) {
            2
        } else {
            1
        },
        pacing: None,
    }
}

/// The engine's leg narrowing: an amend's replacement Place or Setting, and a
/// placement's Cancel or Setting. Every other leg keeps the command's intent.
fn narrowable(command: &Command, intent: Intent) -> bool {
    matches!(
        (command, intent),
        (Command::AmendOrder { .. }, Intent::Place | Intent::Setting)
            | (
                Command::PlaceOrders { .. },
                Intent::Cancel | Intent::Setting
            )
    )
}

/// The reply's native code as classifier evidence; Bitget codes are integers.
/// Native classifies 401, 403 and 429 by status, so those carry none.
fn native_code<'a>(reply: Option<&'a Reply<'a>>, status: u16) -> Option<Native<'a>> {
    if matches!(status, 401 | 403 | 429) {
        return None;
    }
    let reply = reply?;
    let code = reply.code.0.filter(|code| code.fract() == 0.0)?;
    Some(Native {
        code: NativeCode::Int(code as i64),
        message: &reply.msg,
    })
}

/// Without a seen position Bitget's plan becomes a whole-position one, which only runs at market.
fn stop_limit_size_unknown() -> String {
    "Bitget’s position for this stop hasn’t loaded, so its size can’t be checked. Try again shortly."
        .into()
}

fn resized(sources: &[Order], updated: &[Order]) -> bool {
    sources
        .iter()
        .zip(updated)
        .any(|(before, after)| before.amount != after.amount)
}
fn same_prices(sources: &[Order], updated: &[Order]) -> bool {
    sources
        .iter()
        .zip(updated)
        .all(|(before, after)| before.price == after.price)
}

/// What Bitget lists open of the position `stop` closes, in the unit of its own size: the larger one where
/// both margin modes hold some, since a stop's row does not say which it belongs to.
fn listed_position_size(body: &str, stop: &Order) -> Option<f64> {
    #[derive(Deserialize)]
    struct Wrapped<'a> {
        #[serde(borrow)]
        list: Option<Vec<PositionRow<'a>>>,
    }
    let rows = match serde_json::from_str::<Envelope<Vec<PositionRow<'_>>>>(body) {
        Ok(reply) => reply.checked().ok()?,
        Err(_) => {
            let reply = serde_json::from_str::<Envelope<Wrapped<'_>>>(body).ok()?;
            reply.checked().ok()?.list?
        }
    };
    let short = protected_position(stop.side) == PositionSide::Short;
    rows.iter()
        .filter(|row| row.symbol == stop.symbol)
        .filter(|row| {
            [&row.hold_side, &row.pos_side, &row.side]
                .into_iter()
                .find(|side| !side.is_empty())
                .is_some_and(|side| matches!(&**side, "short" | "sell") == short)
        })
        .filter_map(|row| row.total.0)
        .reduce(f64::max)
}

/// The size Bitget lists for the stop `id` once its row has every edited price;
/// `None` when the reply proves nothing about the edit.
fn listed_stop_size(body: &str, id: &str, updated: &[Order]) -> Option<f64> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row<'a> {
        #[serde(default, borrow)]
        order_id: Identifier<'a>,
        #[serde(default)]
        qty: Number,
        #[serde(default)]
        stop_loss: Number,
        #[serde(default)]
        take_profit: Number,
    }
    /// The census reads these shapes for this endpoint too.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Wrapped<'a> {
        #[serde(borrow)]
        entrusted_list: Option<Vec<Row<'a>>>,
        #[serde(borrow)]
        list: Option<Vec<Row<'a>>>,
    }
    let rows = match serde_json::from_str::<Envelope<Vec<Row<'_>>>>(body) {
        Ok(reply) => reply.checked().ok()?,
        Err(_) => {
            let reply = serde_json::from_str::<Envelope<Wrapped<'_>>>(body).ok()?;
            let data = reply.checked().ok()?;
            data.entrusted_list.or(data.list)?
        }
    };
    let mut matching = rows.iter().filter(|row| row.order_id.text() == id);
    let row = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    let moved = updated.iter().all(|order| {
        let listed = if order.kind == OrderType::TakeProfit {
            row.take_profit.0
        } else {
            row.stop_loss.0
        };
        listed == Some(order.price)
    });
    row.qty.0.filter(|qty| moved && *qty > 0.0)
}

/// `kept`: the size still on the stop when its price did move.
fn stop_size_kept(symbol: &str, kept: Option<f64>) -> VenueError {
    let what = match kept {
        Some(size) => format!(
            "Bitget moved your {symbol} stop or take profit but kept its size at {}",
            num::format(size)
        ),
        None => format!("Bitget left your {symbol} stop or take profit unchanged"),
    };
    let mut error = VenueError::new(format!(
        "{what}. One that covers the whole position can’t be given a size. Cancel it and place a new one with the size you want"
    ))
    .kind(ErrorKind::Rejected)
    .outcome(Outcome::Rejected);
    error.presents = true;
    error
}

fn strategy_leg(payload: &mut Payload, order: &Order) -> Result<(), String> {
    let execution = order
        .extra
        .as_ref()
        .and_then(|extra| extra.conditional_order_price)
        .filter(|price| price.is_finite() && *price >= 0.0)
        .ok_or("Bitget execution price is unavailable; refresh before editing")?;
    let kind = if execution == 0.0 { "market" } else { "limit" };
    let limit = (execution > 0.0).then(|| num::format(execution));
    match order.kind {
        OrderType::StopLoss => {
            payload.stop_loss = Some(num::format(order.price));
            payload.sl_trigger_by = Some(uta_trigger(order.trigger_type));
            payload.sl_order_type = Some(kind);
            payload.sl_limit_price = limit;
        }
        OrderType::TakeProfit => {
            payload.take_profit = Some(num::format(order.price));
            payload.tp_trigger_by = Some(uta_trigger(order.trigger_type));
            payload.tp_order_type = Some(kind);
            payload.tp_limit_price = limit;
        }
        _ => return Err("Bitget strategy execution is unavailable; refresh before editing".into()),
    }
    Ok(())
}

/// The failed rows' messages, as the error text has always read.
fn failure_text(failures: &[(Option<i64>, String)]) -> String {
    failures
        .iter()
        .map(|(_, message)| message.as_str())
        .collect::<Vec<_>>()
        .join_with("; ")
}

/// Each failed row's message and integer code, when Bitget sends one.
fn failure_messages<'f>(
    failures: impl IntoIterator<Item = &'f Failure>,
) -> Vec<(Option<i64>, String)> {
    failures
        .into_iter()
        .map(|e| {
            let code = e.error_code.0.filter(|code| code.fract() == 0.0);
            (code.map(|code| code as i64), e.error_msg.clone())
        })
        .collect()
}

/// A UTA strategy cancel for an order that already ended, by any means.
const STRATEGY_NOT_FOUND: &str =
    "Failed to stop the strategy because the corresponding strategy ID could not be found";

/// The orders-plan-pending planType that lists a cancel-plan-order planType:
/// `profit_loss` covers profit_plan, loss_plan, moving_plan, pos_profit and pos_loss.
fn pending_plan_type(cancel: &str) -> Option<&'static str> {
    match cancel {
        "profit_plan" | "loss_plan" | "moving_plan" | "pos_profit" | "pos_loss" => {
            Some("profit_loss")
        }
        "normal_plan" => Some("normal_plan"),
        "track_plan" => Some("track_plan"),
        _ => None,
    }
}

/// A JSON object only: derive(Deserialize) also takes a sequence for a struct,
/// which no Bitget evidence is. Derived fields still refuse duplicate keys.
struct ObjectOnly<T>(T);
impl<'de, T: Deserialize<'de>> Deserialize<'de> for ObjectOnly<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Object<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Object<T> {
            type Value = T;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }
        d.deserialize_map(Object(std::marker::PhantomData))
            .map(ObjectOnly)
    }
}

/// Proof envelopes: the literal success code, never a number that parses to 0.
#[derive(Deserialize)]
struct ProofEnvelope<T> {
    code: String,
    data: ObjectOnly<T>,
}
fn proof<'de, T: Deserialize<'de>>(body: &'de str) -> Option<T> {
    serde_json::from_str::<ObjectOnly<ProofEnvelope<T>>>(body)
        .ok()
        .filter(|e| e.0.code == "00000")
        .map(|e| e.0.data.0)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingPlanPage<'a> {
    /// Outer `None`: the field is missing; inner `None`: Bitget's null empty list.
    #[serde(default, borrow, deserialize_with = "present")]
    entrusted_list: Option<Option<Vec<ObjectOnly<PendingPlanRow<'a>>>>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingPlanRow<'a> {
    #[serde(default, borrow)]
    order_id: Identifier<'a>,
}
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// `{"code":"00000","data":{"successList":[],"failureList":[]}}` and nothing
/// else in `data`; duplicate keys refuse.
fn empty_plan_ack(body: &str) -> bool {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Lists {
        success_list: Vec<serde::de::IgnoredAny>,
        failure_list: Vec<serde::de::IgnoredAny>,
    }
    proof::<Lists>(body).is_some_and(|l| l.success_list.is_empty() && l.failure_list.is_empty())
}

fn execution_unavailable() -> VenueError {
    safe_cex_engine::protective_amend::refused(Some(
        "Bitget execution price is unavailable; stop not changed; check Open Orders and re-place it"
            .into(),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecutionPlanPage<'a> {
    #[serde(default, borrow)]
    entrusted_list: Option<Vec<crate::wire::OrderRow<'a>>>,
}

/// The execution price of the one listed Classic plan row with this native id.
fn listed_execution_price(body: &str, id: &str) -> Option<f64> {
    let rows = proof::<ExecutionPlanPage>(body)?.entrusted_list?;
    let mut matching = rows.iter().filter(|row| row.order_id.text() == id);
    let row = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    crate::account::execution_price(row, true)
}

/// Whether a pending-plan page lists `id`: `None` unless the page is a clean,
/// complete answer (code "00000", an entrustedList of objects, every row
/// identified, under the limit).
fn pending_plan_listed(body: &str, id: &str) -> Option<bool> {
    const PAGE_LIMIT: usize = 100;
    let page = proof::<PendingPlanPage>(body)?;
    let rows = page.entrusted_list?.unwrap_or_default();
    if rows.len() >= PAGE_LIMIT {
        return None;
    }
    let mut listed = false;
    for ObjectOnly(row) in &rows {
        let row_id = row.order_id.text();
        if row_id.is_empty() {
            return None;
        }
        listed |= row_id == id;
    }
    Some(listed)
}

fn restore_canceling(cx: &mut Cx<'_, Pending>, call: &Planned) {
    let orders = match &call.effect {
        Effect::Cancel { orders, .. } => orders.as_slice(),
        Effect::ConfirmPlanGone { order, .. } => std::slice::from_ref(order.as_ref()),
        _ => &[],
    };
    for order in orders {
        restore_status(cx, order);
    }
}

/// Puts a listed row back from Canceling. A dropped row's kept copy was never
/// marked and needs no restoration; only venue evidence should change its copy.
fn restore_status(cx: &mut Cx<'_, Pending>, order: &Order) {
    if cx.store.order(&order.id).is_none() {
        return;
    }
    cx.store.update_order(&order.id, |current| {
        if current.status == OrderStatus::Canceling {
            current.status = order.status;
        }
    });
}

/// A failed protection rollback keeps the original refusal and returns the
/// native '; protection rollback failed: …' suffix as a projection note; a lost
/// or unproven rollback makes the result Unknown, with its kind.
fn with_rollback(original: Option<VenueError>, error: VenueError) -> (VenueError, Option<String>) {
    match original {
        None => (error, None),
        Some(original) => (
            VenueError {
                kind: if error.outcome == Some(Outcome::Unknown) {
                    error.kind
                } else {
                    original.kind
                },
                outcome: error.outcome.filter(|o| *o == Outcome::Unknown),
                protection: None,
                presents: true,
                ..original
            },
            Some(format!("protection rollback failed: {}", error.message)),
        ),
    }
}

/// Bounded correlation for a released write: its endpoint. Bitget has no late
/// reconcile codec; the order snapshot reconciles.
pub(crate) fn trade_reconciliation(
    request: &Request,
) -> Result<ReconciliationData, safe_cex_engine::request_context::Error> {
    ReconciliationData::new(request.path.clone())
}

impl Job {
    /// Every kept failure, then `last`, as one error. One unknown leg makes the result unknown.
    fn take_failures(&mut self, last: Option<VenueError>) -> Option<VenueError> {
        let mut failures = std::mem::take(&mut self.failures).into_iter().chain(last);
        let mut all = failures.next()?;
        for error in failures {
            all.message = safe_cex_engine::error::join_note(&all.message, &error.message);
            all.presents = true;
            if error.outcome == Some(Outcome::Unknown) {
                all.outcome = error.outcome;
                all.kind = error.kind;
            }
        }
        Some(all)
    }

    /// Names the orders of a batch with a stop that this job ends without sending.
    fn unsent_legs(&self) -> Option<String> {
        if self.plan.is_none()
            || !matches!(self.intent, Command::PlaceOrders { .. })
            || !(self.past_entries || self.calls.iter().any(Planned::is_stop_place))
        {
            return None;
        }
        let legs: Vec<_> = (self.calls.iter())
            .filter(|call| call.is_place())
            .flat_map(Planned::leg_names)
            .collect();
        (!legs.is_empty()).then(|| format!("not sent: {}", legs.join_with(", ")))
    }

    /// Legs that cannot go alone hold back nothing else; with nothing else, it refuses.
    fn keep_legs(&mut self, stayed: Vec<String>) -> Result<(), String> {
        if self.calls.is_empty() && !stayed.is_empty() {
            return Err(stayed.join_with(" "));
        }
        self.stayed = stayed;
        Ok(())
    }

    /// Keeps a definite refusal of one of a named cancel's calls, naming what stayed.
    fn keep_refused(&mut self, call: &Planned, error: &VenueError) -> bool {
        if error.outcome == Some(Outcome::Unknown)
            || !matches!(
                self.intent,
                Command::CancelOrders { .. } | Command::CancelOrdersWithSymbols { .. }
            )
        {
            return false;
        }
        let mut ids: Vec<String> = Vec::new();
        match &call.effect {
            Effect::Cancel { orders, .. } => {
                for id in orders.iter().map(native_id) {
                    if !self.settled_if_absent.contains(&id) && !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
            Effect::ProtectiveAmend { cleared, .. } => ids.clone_from(cleared),
            _ => return false,
        }
        let (order, was) = if ids.len() == 1 {
            ("Order", "wasn’t")
        } else {
            ("Orders", "weren’t")
        };
        self.stayed.push(format!(
            "{order} {} {was} cancelled: {}.",
            ids.join_with(", "),
            error.message.trim_end_matches('.')
        ));
        self.cancel_refused = true;
        true
    }

    fn is_plain_cancel(&self) -> bool {
        self.replaces_stop.is_none()
            && self.replaces_order.is_none()
            && matches!(
                &self.intent,
                Command::CancelOrders { .. }
                    | Command::CancelSymbolOrders { .. }
                    | Command::Venue {
                        action: safe_cex_engine::VenueAction::CancelAccountOrders,
                        ..
                    }
            )
    }

    /// The operation the job issues next once a condition wait releases.
    fn next_operation(&self) -> Operation {
        if !self.metadata.is_empty() || self.calls.front().is_some_and(Planned::read) {
            Operation::Read
        } else {
            Operation::Mutation
        }
    }
}

impl Planned {
    fn is_place(&self) -> bool {
        matches!(self.effect, Effect::Place { .. })
    }

    /// The edit that removes a leg copied onto a new whole-position TP/SL.
    fn trims_copied_leg(&self) -> bool {
        matches!(&self.effect, Effect::ProtectiveAmend { sources, .. } if sources.is_empty())
    }

    /// A whole-position order that had to go out with a size.
    fn sized_put_back(&self) -> bool {
        self.payload.whole.is_some() && self.payload.tpsl_mode != Some("full")
    }

    fn is_cancel(&self) -> bool {
        matches!(self.effect, Effect::Cancel { .. })
    }

    fn is_amend(&self) -> bool {
        matches!(self.effect, Effect::Amend { .. })
    }

    fn is_resolve(&self) -> bool {
        matches!(self.effect, Effect::ResolveAmend { .. })
    }

    fn read(&self) -> bool {
        matches!(
            self.effect,
            Effect::Metadata(_)
                | Effect::ProtectiveQuote(_)
                | Effect::PriceRead(_)
                | Effect::ExecutionRead(_)
                | Effect::PresetRead(_)
                | Effect::EditCheck { .. }
                | Effect::HeldSize { .. }
                | Effect::ConfirmStopSize { .. }
                | Effect::ResolveAmend { .. }
                | Effect::ConfirmPlanGone { .. }
        )
    }

    fn operation(&self) -> Operation {
        if self.read() {
            Operation::Read
        } else {
            Operation::Mutation
        }
    }

    fn intent(&self) -> Intent {
        match self.effect {
            Effect::Metadata(_)
            | Effect::ProtectiveQuote(_)
            | Effect::PriceRead(_)
            | Effect::ExecutionRead(_)
            | Effect::PresetRead(_)
            | Effect::EditCheck { .. }
            | Effect::HeldSize { .. }
            | Effect::ConfirmStopSize { .. }
            | Effect::ResolveAmend { .. }
            | Effect::ConfirmPlanGone { .. } => Intent::Read,
            Effect::Place { .. } => Intent::Place,
            Effect::Cancel { .. } => Intent::Cancel,
            Effect::Amend { .. } | Effect::ProtectiveAmend { .. } => Intent::Amend,
            Effect::Leverage { .. } | Effect::Margin { .. } | Effect::Mode(_) => Intent::Setting,
        }
    }
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[cfg(test)]
mod code_table_tests {
    use super::*;

    /// assert_table covers the status rows (never Satisfied or RefusedResend);
    /// Bitget pins 40009 as its one documented re-sign and every row unscoped.
    #[test]
    fn the_bitget_table_satisfies_the_engine_invariants() {
        safe_cex_engine::classify::assert_table(&CODES);
        for row in CODES.rows {
            assert_eq!(row.only, None, "{row:?}");
            if matches!(row.verdict, Verdict::RefusedResend(_)) {
                assert_eq!(row.key, Key::Int(40009), "{row:?}");
            }
            assert!(!matches!(row.verdict, Verdict::Satisfied(_)), "{row:?}");
        }
    }

    /// The position refusal's code is fixed from the venue's text when the rows are
    /// read, so a message reworded after that (the close-locked wording) still classifies.
    #[test]
    fn a_code_less_position_refusal_keeps_its_kind_after_rewording() {
        let rows: Vec<Failure> = serde_json::from_str(
            r#"[{"errorMsg":"Not enough position is available"},{"errorMsg":"Not enough position is available","errorCode":"40999"}]"#,
        )
        .unwrap();
        for (code, _) in failure_messages(&rows) {
            let reworded = "only 0.4 of the 1 BTCUSDT long is free to close; 0.6 is held by open close orders, cancel them first (Not enough position is available)";
            let native = Native {
                code: code.map_or(NativeCode::None, NativeCode::Int),
                message: reworded,
            };
            assert_eq!(
                CODES.verdict(&native, Intent::Place),
                Verdict::Refused(ErrorKind::InvalidInput)
            );
        }
    }
}

#[cfg(test)]
mod code_tests {
    use super::*;

    #[test]
    fn a_system_busy_or_timeout_answer_is_not_a_refusal() {
        for code in [40015, 40200, 40604, 50008] {
            let answer = Native {
                code: NativeCode::Int(code),
                message: "",
            };
            assert!(
                matches!(CODES.verdict(&answer, Intent::Place), Verdict::Unknown(_)),
                "{code}"
            );
        }
    }

    /// A demo-trading key used on live refuses every write before it reaches the book.
    #[test]
    fn a_wrong_environment_key_refuses_the_write() {
        let answer = Native {
            code: NativeCode::Int(40099),
            message: "exchange environment is incorrect",
        };
        assert_eq!(
            CODES.verdict(&answer, Intent::Place),
            Verdict::Refused(ErrorKind::AuthInvalid)
        );
    }
}

/// Keeps diagnostic metadata off the serialized/native request.
fn diagnostic_payload(order: &PlaceOrderOpts, mut payload: Payload) -> Payload {
    if order.reduce_only.unwrap_or(false) || is_algo(order.kind) {
        payload.close_diagnostic = Some(crate::telemetry::CloseRequest {
            symbol: order.symbol.clone(),
            side: protected_position(order.side),
            requested: payload
                .size
                .as_deref()
                .or(payload.qty.as_deref())
                .and_then(|s| s.parse().ok())
                .unwrap_or(order.amount),
            submitted: payload
                .size
                .as_deref()
                .or(payload.qty.as_deref())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0.0),
            client: payload.client_oid.clone().unwrap_or_default(),
        });
    }
    payload
}
impl Planned {
    fn close_requests(&self, cx: &Cx<'_, Pending>) -> Vec<crate::telemetry::CloseRequest> {
        if let Some(rows) = &self.payload.order_list {
            return rows
                .iter()
                .filter_map(|row| row.close_diagnostic.clone())
                .collect();
        }
        if let Some(close) = &self.payload.close_diagnostic {
            return vec![close.clone()];
        }
        if let Effect::Amend { id, amount, .. } = &self.effect
            && let Some(order) = cx.store.order(id)
            && (order.reduce_only || order.close == Some(true) || is_algo(order.kind))
        {
            return vec![crate::telemetry::CloseRequest {
                symbol: order.symbol.clone(),
                side: protected_position(order.side),
                requested: *amount,
                submitted: *amount,
                client: order.client_order_id.clone().unwrap_or_default(),
            }];
        }
        vec![]
    }
}

// Rule 5 (#3726): retain each cancel identity and its existing guidance exactly once.
#[cfg(test)]
mod cancel_display_tests {
    use super::*;
    #[test]
    fn guided_cancel_is_not_decorated_again() {
        for message in [
            "Bitget didn’t confirm cancellation of BTCUSDT target. Check your open orders before trying again.",
            "Cancellation is unknown. Check Open Orders",
        ] {
            assert_eq!(unproven_cancel_text(message.into()), message);
        }
    }
    #[test]
    fn unguided_cancel_receives_one_action() {
        let text = unproven_cancel_text("BTCUSDT target (confirmed [kept])".into());
        assert!(text.contains("target (confirmed [kept])"));
        assert_eq!(text.matches("Check your open orders").count(), 1);
    }
}

#[cfg(test)]
mod typed_refusal_tests {
    use super::*;
    #[test]
    fn typed_refusals_keep_unknown_statuses_and_codes_untyped() {
        use safe_cex_engine::classify::{self, Intent, Native, NativeCode, Released};
        for (code, cause) in [
            (22002, "REDUCE_ONLY_NO_POSITION"),
            (25227, "REDUCE_ONLY_NO_POSITION"),
            (31008, "REDUCE_ONLY_NO_POSITION"),
            (25601, "REDUCE_ONLY_NO_POSITION"),
        ] {
            let native = Native {
                code: NativeCode::Int(code),
                message: "localized native text",
            };
            for status in [200, 400, 408, 429, 500, 503] {
                let response = safe_cex_engine::Response {
                    status,
                    headers: "",
                    body: "",
                };
                let fact = classify::fact(
                    &CODES,
                    Intent::Place,
                    Released::Response(&response),
                    Some(&native),
                    "unchanged text",
                );
                let wire = serde_json::to_value(fact.error()).unwrap();
                if matches!(status, 200 | 400) {
                    assert_eq!(wire["causeCode"], cause, "code {code}");
                    assert_eq!(wire["kind"], "rejected");
                    assert_eq!(wire["outcome"], "rejected");
                } else {
                    assert!(wire.get("causeCode").is_none());
                    assert_eq!(wire["outcome"], "unknown");
                }
                assert_eq!(wire["message"], "unchanged text");
            }
        }
        let native = Native {
            code: NativeCode::Int(99999999),
            message: "No position Post Only",
        };
        let response = safe_cex_engine::Response {
            status: 200,
            headers: "",
            body: "",
        };
        assert!(
            classify::fact(
                &CODES,
                Intent::Place,
                Released::Response(&response),
                Some(&native),
                "native"
            )
            .error()
            .cause_code
            .is_none()
        );
    }
}
