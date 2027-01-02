//! TS: enforcedRiskAutoStop.ts, the Auto SL maintainer's policy. One round of `runPasses` +
//! `applySide` per side is a [`SidePass`]: it plans from the store snapshot it is handed, asks
//! for one venue write at a time ([`Action`]) and is told its outcome, as TS awaits each send.
//! Toasts, locks, leases, telemetry and timers are the host's; they arrive as [`Event`]s.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use safe_cex_num::{
    js_to_precision, math_max, math_max_of, math_min, math_min_of, number_from_string,
};
use serde::{Deserialize, Serialize};

use super::client_order_id::is_auto_stop_client_order_id;
use super::messages;
use super::messages::{Param, RuntimeMessage};
use super::opening::{AutoStopRefusalReason, judge_max_loss_alone};
use super::saved_max_loss::SavedMaxLoss;
use super::state::{
    AutoStopState, AutoStopTradeState, HostPosition, by_venue_id, gathers_own_stops,
    holds_one_whole_stop, is_full_slot_stop, is_full_stop, is_loss_stop_for, keeps_full_stop_on,
    may_be_placed_again, may_leave_stops_after_close, pairs_by_replacement, pairs_share_one_size,
    replaces_sized_stop, resizes_resting_stops, shares_size_with_target, splits_sized_stops,
    stop_guards_side, stop_row_id, stop_trigger_of, whole_stop_replaces_take_profit,
};
use super::telemetry::{
    AutoStopDecision, AutoStopRecord, AutoStopTelemetry, AutoStopWhere, DecisionInput,
    FailureFields, LifecycleEvent, UnprotectedReason, WindowEnd, WriteAction, WriteAnswer,
    WriteDetails, WriteError,
};
use crate::attached_legs::is_working_opening_row;
use crate::core::small_stop::is_small;
use crate::currency::{native_position_size, risk_currency_of};
use crate::port::same_native_amount;
use crate::settings::{AccountPolicy, MaxLoss, resolve_enforced_risk_account};
use crate::types::{
    AutoStopAt, AutoStopNone, AutoStopNoneReason, AutoStopOpening, AutoStopOpeningOptions,
    AutoStopOptions, AutoStopOrRefused, Book, Budget, Leg, Market, Order, OrderSide, OrderStatus,
    OrderType, PositionSide, is_positive_finite,
};
use crate::venues::{
    AutoStopKind, AutoStopRefusalInput, AutoStopVenueSupport, auto_stop_move_after_refusal,
    auto_stop_places_before_cancel, auto_stop_refused_for_distance, auto_stop_venue_support,
    cannot_amend_stops, is_coinbase_drb_perp, leaves_entry_stops, partial_stop_minimum,
};
use crate::{auto_stop_opening, auto_stop_price, read_enforced_risk_budget};

/// TS: LOOSEN_HOLD_MS.
pub const LOOSEN_HOLD_MS: f64 = 15_000.0;
/// TS: ORDERS_WAIT_MS. How long an out-of-date order list is waited for before it is all there is.
pub const ORDERS_WAIT_MS: f64 = 15_000.0;
/// TS: ORDERS_WAIT_STEADY_MS. A connection up this long before it drops starts that wait over.
const ORDERS_WAIT_STEADY_MS: f64 = 60_000.0;
/// TS: OWN_WRITE_MS.
pub const OWN_WRITE_MS: f64 = 30_000.0;
/// TS: WHOLE_PENDING_MS.
pub const WHOLE_PENDING_MS: f64 = safe_cex_engine::stop_move::SHOWN_WAIT_MS;
/// How long an own stop the list shows updating holds the side's next placement before the orders are read.
pub const MOVING_STOP_WAIT_MS: f64 = 5_000.0;
/// TS: FIRST_STOP_MAX_BACKOFF_MS.
pub const FIRST_STOP_MAX_BACKOFF_MS: f64 = 180_000.0;
/// TS: ROUNDING_TICKS and ROUNDING_SHARE. How much nearer an own stop may be and still go, whichever is larger.
const ROUNDING_TICKS: f64 = 3.0;
const ROUNDING_SHARE: f64 = 0.0005;
/// TS: CONSOLIDATE_RETRY_MS.
pub const CONSOLIDATE_RETRY_MS: f64 = 10_000.0;
/// How often a side whose stop waits for a current price is looked at again.
const OLD_PRICE_LOOK_MS: f64 = 1_000.0;
/// TS: CONSOLIDATE_SETTLE_MS.
pub const CONSOLIDATE_SETTLE_MS: f64 = 3_000.0;
/// TS: PUT_BACK_MS. How long a side waits, once its stop is gone, for the venue's engine to place
/// it again.
pub const PUT_BACK_MS: f64 = 5_000.0;
/// TS: PUT_BACK_LIMIT_MS. The whole wait, with the time that stop still shows as being cancelled.
pub const PUT_BACK_LIMIT_MS: f64 = 20_000.0;

/// TS: MOVE_RETRY_MS. The wait before a failed move is tried again, doubling per failure.
pub const MOVE_RETRY_MS: f64 = 2_000.0;
/// TS: MOVE_RETRY_MAX_MS.
pub const MOVE_RETRY_MAX_MS: f64 = 60_000.0;
/// TS: REPLACE_RETRY_MS. The wait after a refused replacement where no stop can be amended.
pub const REPLACE_RETRY_MS: f64 = 10_000.0;
/// TS: REPLACE_CANCEL_RETRY_MS. The wait before a refused cancel of a replaced stop is sent again.
pub const REPLACE_CANCEL_RETRY_MS: f64 = 1_000.0;

/// TS: UNSEEN_STOP_LOOK_MS. How soon a side growing by a part looks again for one sent before.
pub const PART_LOOK_MS: f64 = 1_000.0;

/// TS: GATHER_LOOK_MS. How soon a stop kept for an add in flight is looked at again (TEAL-1205).
const GATHER_LOOK_MS: f64 = 1_000.0;
/// TS: UNSEEN_STOP_READ_MS.
pub(super) const UNSEEN_STOP_READ_MS: f64 = 30_000.0;
/// TS: MOVE_DEADLINE_MS. How long an accepted move may take to show before the side is past its max loss.
pub const MOVE_DEADLINE_MS: f64 = 15_000.0;
/// TS: MAX_UNSEEN_REPLACEMENTS. One old stop's replacements unseen at once, each for another price or size.
pub const MAX_UNSEEN_REPLACEMENTS: usize = 3;

/// TS: `market.limits.amount`, in the order's amount unit; 0 is no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AmountLimits {
    pub min: f64,
    pub max: f64,
}

/// TS: FIRST_STOP_READ_WAIT_MS. How long an empty side waits for an orders read before its first
/// stop is placed without one: two stops are recoverable, none is not.
pub const FIRST_STOP_READ_WAIT_MS: f64 = 3_000.0;
/// TS: FIRST_STOP_LOOK_MS. How soon a side held on an orders read is looked at again.
pub const FIRST_STOP_LOOK_MS: f64 = 500.0;
/// TS: FIRST_STOP_GAP_MS. Passes further apart leave the side unwatched: it is read again.
pub const FIRST_STOP_GAP_MS: f64 = 2_000.0;
/// TS: FIRST_STOP_REASK_MS. How soon an uncovered read is asked again, twice as long each time.
pub const FIRST_STOP_REASK_MS: f64 = 1_000.0;

/// TS: ORDERS_WANTED_RETRY_MS and FIRST_STOP_ASKS. How soon, and how often at most, orders wanted at once are asked for.
const ORDERS_WANTED_RETRY_MS: f64 = 3_000.0;
const ORDERS_WANTED_ASKS: u32 = 3;

/// What a [`StoreView`] says of an orders read asked for by an [`Event::ReadOrders`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrdersRead {
    /// TS `store.hasOrdersReadCover`: the view's orders are at least as new as the venue was when
    /// the read was first asked for.
    Covers,
    /// Not covered: not answered yet, refused for now, or withdrawn by a row change.
    Pending,
    /// This host can never prove a read of the symbol, so none is waited for.
    Unprovable,
}

/// The account's store as the pass reads it (`exchange.store`), one snapshot per call.
#[derive(Clone, Copy)]
pub struct StoreView<'a> {
    pub exchange_name: &'a str,
    pub orders: &'a [Rc<Order>],
    pub positions: &'a [HostPosition],
    /// `store.loaded?.positions === true`.
    pub positions_loaded: bool,
    /// `store.loaded?.balance !== false`; one that is no finite number waits by `live_book`.
    pub balance_loaded: bool,
    /// TS `listCovers`: no row for a symbol means no position there, as the list is complete or names all it
    /// misses and not that market (TEAL-1258). Says nothing of the list's age.
    pub positions_cover: &'a dyn Fn(&str) -> bool,
    /// When the read that last proved the positions list complete was asked for, or earlier.
    pub positions_requested_at: Option<f64>,
    /// Complete lists no request dates, as a stream's, counted.
    pub positions_undated: u64,
    /// `store.socketHealth`'s private connection has initialized and is healthy.
    pub private_live: bool,
    /// `store.loaded?.orders !== false`.
    pub orders_loaded: bool,
    /// `store.loaded?.orders === true`: false too while that is not known.
    pub orders_list_read: bool,
    /// A retained order view cannot prove that a venue's stop slot cleared.
    pub orders_stale: bool,
    /// The positions list may miss what the private connection hid while it was down.
    pub positions_stale: bool,
    /// Earliest send in the current complete account order read, in wall-clock milliseconds.
    pub account_orders_read_at: Option<f64>,
    /// `store.marketsBySymbol[symbol]`.
    pub market: Option<&'a Market>,
    /// That market's order size limits, which the crate's `Market` does not carry.
    pub amount_limits: AmountLimits,
    /// `readEnforcedRiskBookForEngine(account, symbol, exchange)?.book`.
    pub live_book: Option<&'a Book>,
    /// Where the orders read of this number stands; it may not have been asked for yet.
    pub orders_read: &'a dyn Fn(u64) -> OrdersRead,
    /// `order.extra?.remainingNative`, which the crate's `Order` does not carry.
    pub remaining_native: &'a dyn Fn(&Order) -> Option<f64>,
    /// TS countMayBeLow: the live book may leave out an order the exchange holds on the side being judged.
    pub count_may_be_low: bool,
    /// The symbol's price is not current (TEAL-1577): a resting stop stays where it is, by whatever write the
    /// venue moves one, and only its size follows the position. Never true in the browser.
    pub price_is_old: bool,
}

impl StoreView<'_> {
    fn remaining_of(&self, order: &Order) -> f64 {
        (self.remaining_native)(order).unwrap_or(order.remaining)
    }
}

/// What the maintainer tells the host to do beside its venue writes.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// TS warnOnce: one persistent warning per side (`m`), shown only when its text changed.
    Warn { m: String, message: RuntimeMessage },
    /// TS clearWarning.
    ClearWarning { m: String },
    /// TS noticeNearLiquidation. The host formats `committed_loss` (`formatRiskAmount`) into
    /// `messages::auto_near_liquidation`.
    NearLiquidation {
        m: String,
        symbol: String,
        side: PositionSide,
        committed_loss: f64,
        currency: String,
    },
    /// TS recheckAfter: run the account's maintenance `delay_ms + 100` later. One recheck a side, at
    /// the earliest asked for: a later one never puts it off (TEAL-1086).
    RecheckAfter { k: String, delay_ms: f64 },
    /// The same for a failed move (TEAL-1049), on a timer of its own: a recheck of `k` may be 180 s
    /// away, and neither replaces nor holds back the other. Of several retries of `k` the earliest wins.
    RetryAfter { k: String, delay_ms: f64 },
    /// The retry of `k` is no longer wanted.
    CancelRetry { k: String },
    /// The same for a stop that rests past its max loss (TEAL-1080), on its own timer too.
    CheckPastLossAfter { k: String, delay_ms: f64 },
    /// That check of `k` is no longer wanted.
    CancelPastLossCheck { k: String },
    /// A stop should move and stays where it is for now (`StoreView::price_is_old`). Said on every pass.
    MoveWaitsForPrice { symbol: String, side: PositionSide },
    /// Plan the side again as soon as this pass ends (TS `rerun`).
    PassAgain { k: String },
    /// TS requestOrdersRead: ask the venue for `symbol`'s orders by a read sent after this, whose
    /// cover the host reports under `read` (`StoreView::orders_read`). Asked again under the same
    /// `read`, any later answer covers it, and the engine keeps one token for it.
    ReadOrders { symbol: String, read: u64 },
    /// The first stop on `m`'s side is placed though `read` never covered `symbol`'s orders.
    /// `waited`: a read was possible and the wait ran out, so another stop may rest unseen.
    FirstStopUnproven {
        m: String,
        symbol: String,
        read: u64,
        waited: bool,
    },
    /// A resident judged a side the turn-on left pending: past its max loss, so the trader's, or
    /// within it, so auto stop loss's (TEAL-1043).
    JudgedPending {
        symbol: String,
        side: PositionSide,
        past: bool,
    },
    /// TEAL-631: a telemetry record for the host's diagnostic path (`super::telemetry`).
    Record(Box<AutoStopRecord>),
}

/// A venue write the pass asks for. Every stop it places is reduce-only and minted with the
/// auto stop tag (`tag_auto_stop_client_order_id`).
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// TS submitOrderAmend: `{ price }` or `{ amount }`.
    Amend {
        order: Rc<Order>,
        price: Option<f64>,
        amount: Option<f64>,
    },
    /// TS createStopLossOrder, `reduceOnly: true`. `amount` 0 is a Full stop.
    PlaceStop {
        symbol: String,
        side: OrderSide,
        price: f64,
        amount: f64,
        /// TS `replacesOrderId`: the resting stop this one replaces, where none can be amended. The venue's
        /// engine counts the position's size once for the two.
        replaces: Option<String>,
    },
    /// TS cancelOrders, `initiator: 'autoStop'`.
    Cancel { orders: Vec<Rc<Order>> },
    /// No write: wait this long and answer `Done`.
    Pause { delay_ms: f64 },
    /// TS readOrdersAgain, no write either. `Done` only once the store holds a read of the symbol's
    /// orders sent after this ask; `Failed` where the engine can prove none.
    ReadOrders { symbol: String },
    /// TS readSidePosition, no write either. `Done` only where the exchange's own answer, asked for after
    /// this, shows the side flat; `Failed` where it is open or nothing proves it.
    ReadPosition { symbol: String, side: PositionSide },
}

/// How a write ended.
#[derive(Clone, Debug, PartialEq)]
pub enum SendResult {
    /// It landed; a placement's ids (none where the venue answered without one).
    Done { ids: Vec<String> },
    /// It failed. `may_have_taken_effect` is TS `mayHaveTakenEffect(error)`; `fields` are the
    /// venue error's typed fields, for telemetry only.
    Failed {
        message: String,
        may_have_taken_effect: bool,
        fields: FailureFields,
    },
    /// TS AccountBindingChangedError, or the owner's lifetime ended: the pass stops quietly.
    AccountChanged,
}

/// A pass's next step.
#[derive(Clone, Debug, PartialEq)]
pub enum PassStep {
    Send(Action),
    /// The round is over. The host reruns it when a request arrived meanwhile (TS `rerun`).
    Finished,
}

/// The core functions a plan calls. TS's maintainer tests mock exactly these; [`CorePricing`] is
/// the real core.
pub trait Pricing {
    fn auto_stop_price(
        &self,
        book: &Book,
        side: PositionSide,
        options: &AutoStopOptions,
    ) -> AutoStopOrRefused;
    fn auto_stop_opening(
        &self,
        book: &Book,
        side: PositionSide,
        legs: &[Leg],
        options: &AutoStopOpeningOptions,
    ) -> AutoStopOpening;
    fn read_budget(&self, book: &Book, side: PositionSide) -> Option<Budget>;
}

/// The core's `autoStopPrice`, `autoStopOpening` and `readEnforcedRiskBudget`.
#[derive(Clone, Copy, Debug, Default)]
pub struct CorePricing;

impl Pricing for CorePricing {
    fn auto_stop_price(
        &self,
        book: &Book,
        side: PositionSide,
        options: &AutoStopOptions,
    ) -> AutoStopOrRefused {
        auto_stop_price(book, side, options)
    }

    fn auto_stop_opening(
        &self,
        book: &Book,
        side: PositionSide,
        legs: &[Leg],
        options: &AutoStopOpeningOptions,
    ) -> AutoStopOpening {
        auto_stop_opening(book, side, legs, options)
    }

    fn read_budget(&self, book: &Book, side: PositionSide) -> Option<Budget> {
        read_enforced_risk_budget(book, side, None, None)
    }
}

/// TS: SidePlan.
#[derive(Clone, Debug)]
pub struct SidePlan {
    pub market: Market,
    pub result: AutoStopOrRefused,
    pub open: Option<bool>,
    /// The list shows a position there, though an out-of-date one leaves `open` unknown ([`side_shown`], TEAL-1099).
    pub shown: bool,
    pub stops: Vec<Rc<Order>>,
    pub whole: Option<Rc<Order>>,
    pub reference: Option<f64>,
    pub book: Book,
    pub options: AutoStopOptions,
    pub risk: Option<PlanRisk>,
    /// The plan as telemetry records it (TEAL-631).
    pub decision: AutoStopDecision,
    /// The price may be looser than the trade's max loss, whose saved number cannot be trusted (TEAL-1135), or
    /// comes from an out-of-date positions list (TEAL-1099): no stop is loosened.
    pub loosens_none: bool,
    /// Why the current max loss has no stop, where `result` is the saved one's alone.
    pub current_refusal: Option<AutoStopNone>,
}

/// What the side risks at its stops as they rest, set only for a liquidation clamp.
#[derive(Clone, Debug, PartialEq)]
pub struct PlanRisk {
    pub committed_loss: f64,
    pub currency: String,
}

impl SidePlan {
    pub(super) fn price(&self) -> Option<f64> {
        match &self.result {
            AutoStopOrRefused::Price(at) => Some(at.price),
            _ => None,
        }
    }
}

/// TS: Refusal. A refused write's backoff, with the warning said for it, shown while it lasts.
#[derive(Clone, Debug, PartialEq)]
struct Backoff {
    delay: f64,
    retry_at: f64,
    /// Refused with the private connection down, so it says nothing about the stop itself.
    offline: bool,
    said: Option<RuntimeMessage>,
}

/// TS: a `replaceRetry` entry (TEAL-1074).
#[derive(Clone, Debug, PartialEq)]
struct ReplaceRetry {
    delay: f64,
    retry_at: f64,
    /// The last pass still needed a replacement, so its warning stays.
    wanted: bool,
    /// It began with a refused resize, which says nothing about a nearer price (TEAL-1176).
    of_resize: bool,
    message: Param,
}

/// An account's private connection: whether it is up, and how often it closed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Connection {
    pub connected: bool,
    pub closes: u64,
}

/// TS: StaleOrders. The time an out-of-date order list has been waited for, with the private
/// connection up and down counted apart.
#[derive(Clone, Copy, Debug, PartialEq)]
struct StaleOrders {
    connection: Connection,
    /// When the connection last came back, or dropped.
    changed_at: f64,
    seen_at: f64,
    up: f64,
    down: f64,
    /// An outage started the counts over, and the connection has not been steady since.
    restarted: bool,
}

impl StaleOrders {
    fn waited(&self) -> f64 {
        if self.connection.connected {
            self.up
        } else {
            self.down
        }
    }
}

/// TS: an `unseenStops` entry. A side stop sent, perhaps taken by the venue, and not seen since.
#[derive(Clone, Debug, PartialEq)]
struct UnseenStop {
    ids: Vec<String>,
    sent_at: f64,
}

/// One replacement sent for an old stop: `ids` is what its answer named.
#[derive(Clone, Debug, PartialEq)]
struct ReplacementSend {
    price: f64,
    size: f64,
    ids: Vec<String>,
}

/// TS: UnseenReplacement. The replacements sent for one old stop that no order list has shown: an
/// accepted answer does not prove one rests (TEAL-1087).
#[derive(Clone, Debug, PartialEq)]
struct UnseenReplacement {
    sends: Vec<ReplacementSend>,
    /// The orders already listed before the first of them.
    before: BTreeSet<String>,
    /// The venue accepted one, so no more go out for the same price and size.
    accepted: bool,
    sent_at: f64,
    /// Not shown in time: looked for in one more pass before it counts as missing.
    looked_again: bool,
    /// Still not shown then: the old stop is kept, and holds nothing up.
    missed: bool,
}

/// TS: UnneededStop. A stop the side does not need, and how its cancel stands.
#[derive(Clone, Debug, Default, PartialEq)]
struct Unneeded {
    /// The last wait before the cancel is sent again, and when it ends.
    delay: f64,
    retry_at: f64,
    /// The side's stops and position at the last try: once they differ the wait is over.
    seen: Option<String>,
    /// The last try may have landed, so none follows before an order list asked for after this shows the stop.
    unread_since: Option<f64>,
    /// What is said once the venue did not take the cancel.
    said: Option<RuntimeMessage>,
    /// What replaced it was accepted and no list has shown that yet: until when it is waited for.
    unlisted_until: Option<f64>,
}

/// TS: nextRetryDelay.
fn next_retry_delay(last: Option<f64>) -> f64 {
    math_min(last.unwrap_or(MOVE_RETRY_MS / 2.0) * 2.0, MOVE_RETRY_MAX_MS)
}

/// TS: saysOrderGone. The venue has no such order any more, so the cancel did its job.
fn says_order_gone(message: &str) -> bool {
    let said = message.to_lowercase().replace('\u{2019}', "'");
    let after = |lead: &str, next: &[&str]| {
        said.match_indices(lead).any(|(at, _)| {
            let rest = &said[at + lead.len()..];
            next.iter().any(|next| rest.starts_with(next))
        })
    };
    let ended = ["cancel", "fill", "clos", "trigger"];
    said.contains("never placed")
        || after("already ", &ended)
        || after("already been ", &ended)
        || after("not ", &["found", "be found", "exist"])
        || said.contains("n't exist")
        || said.contains("unknown order")
        || said.contains("no such order")
}

/// TS: PastMaxLoss. A side whose stop rests past the max loss with no move left to answer for it
/// (TEAL-1080): where it rests, since when, and whether that was said.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PastMaxLoss {
    at: f64,
    since: f64,
    told: bool,
}

/// A move or resize the exchange refused, as it was asked (TEAL-1176).
#[derive(Clone, Debug)]
struct RefusedMove {
    /// The price asked for; `None` for a resize.
    price: Option<f64>,
    /// The side's position when it was asked, where it was read.
    position: Option<f64>,
    error: WriteFailure,
}

/// How long a refused move waits, doubling while that same move stays refused.
#[derive(Clone, Debug)]
struct MoveHold {
    delay: f64,
    retry_at: f64,
    refused: RefusedMove,
}

/// A stop's price moves and its resizes are held apart: a refusal of one says nothing of the other.
fn move_key(k: &str, id: &str, price: Option<f64>) -> String {
    let kind = if price.is_some() { "price" } else { "size" };
    format!("{}\u{0}{kind}", side_entry(k, id))
}

/// Which backoff the write a pass just had refused began.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefusedWrite {
    FirstStop,
    Part,
    Consolidation,
}

/// TS: ShownWarning, as far as a host needs it.
#[derive(Clone, Debug, PartialEq)]
struct ShownWarning {
    message: RuntimeMessage,
    /// About a failed move: it goes once the move lands, even beside a stop still refused.
    of_move: bool,
}

/// TS: RefusedPrice. A stop price the venue refused for its distance, held back until `until`.
#[derive(Clone, Debug, PartialEq)]
struct RefusedPrice {
    price: f64,
    reason: String,
    /// See [`WriteFailure::of_placement`]: the wait is told in the refusal's own words, so once.
    of_placement: bool,
    hold_ms: f64,
    until: f64,
}

/// TS: REFUSED_PRICES_KEPT.
const REFUSED_PRICES_KEPT: usize = 8;
/// TS: MAX_REPRICES_PER_PASS. Learning a band re-plans in the same pass at most this often.
pub const MAX_REPRICES_PER_PASS: u32 = 4;

#[derive(Clone, Copy, Debug)]
struct BlofinStopSlotHold {
    refused_at: f64,
    seen_occupied: bool,
}

/// The backoff of whole stops BloFin refused for its slot. It lasts until an own whole stop rests or the trade ends.
#[derive(Clone, Copy, Debug)]
struct BlofinStopSlotRetry {
    delay: f64,
    retry_at: f64,
    /// A stop sent before the backoff ended, because the slot looked free, was refused too.
    refuted: bool,
    refused_at: f64,
    /// The side's position when last seen: how a trade reopened between two views is told from this one.
    position: Option<SeenPosition>,
}

#[derive(Clone, Copy, Debug)]
struct SeenPosition {
    entry_price: f64,
    contracts: f64,
}

impl SeenPosition {
    fn has_grown_to(&self, seen: &SeenPosition) -> bool {
        seen.contracts > self.contracts * (1.0 + 1e-9)
    }

    /// The entry moved on a position that did not grow: closed and opened again between two views (TEAL-1063).
    fn reopened_as(&self, seen: &SeenPosition) -> bool {
        !self.has_grown_to(seen)
            && (seen.entry_price - self.entry_price).abs() > 1e-9 * self.entry_price.abs()
    }
}

/// TS: an `ordersWanted` entry (TEAL-1011). A side whose orders are asked for at once, whatever else reads them.
#[derive(Clone, Copy, Debug)]
struct WantedRead {
    read: u64,
    /// When BloFin refused a stop because one rests; `None` for a trade that began on an out-of-date list, where the
    /// stop shown may be the last trade's.
    refused_at: Option<f64>,
    asks: u32,
    asked_at: f64,
    /// Asked for the last time. Kept until a list read since shows, or an entry price that keeps moving would start over.
    over: bool,
}

fn seen_position(view: StoreView<'_>, symbol: &str, side: PositionSide) -> Option<SeenPosition> {
    view.positions
        .iter()
        .map(|row| &row.position)
        .find(|p| p.symbol == symbol && p.side == side && p.contracts != 0.0)
        .map(|p| SeenPosition {
            entry_price: p.entry_price,
            contracts: p.contracts.abs(),
        })
}

/// A side stop placed outside a pass (a tighten's): the stops resting before it, its price and
/// amount (0 is a Full stop).
#[derive(Clone, Debug, PartialEq)]
pub struct SentSideStop {
    pub before: BTreeSet<String>,
    pub price: f64,
    pub amount: f64,
    /// A whole-position TP/SL was listed when it was sent (BloFin's one slot per side).
    pub whole_tpsl_visible: bool,
    /// It covers the part of the position the side's other stops leave open.
    pub part: bool,
}

/// How a side stop's send ended ([`MaintainerState::side_stop_answered`]).
#[derive(Clone, Debug, PartialEq)]
pub enum SideStopAnswer {
    Placed,
    /// `may_rest`: the outcome is unknown, so it may be on the venue.
    Refused {
        reason: Param,
        may_rest: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
struct SentStop {
    before: BTreeSet<String>,
    price: f64,
    size: f64,
    /// TS requiredIds. Where the venue's engine may place the trader's whole stop again, only a
    /// stop the answer named is taken as the one sent (WOO, BloFin, TEAL-939).
    required_ids: Option<Vec<String>>,
    /// How many are on their way: this one, and those it was sent nearer than (TEAL-1441).
    sends: usize,
}

#[derive(Clone, Debug, PartialEq)]
struct OwnWrite {
    price: f64,
    until: f64,
}

/// TS: FirstStopRead. An empty side whose first stop waits on an orders read.
#[derive(Clone, Debug, PartialEq)]
struct FirstStopRead {
    /// When this emptiness was first held.
    since: f64,
    /// The read this watch asks for; its 3 s bound runs from `watch_from`.
    read: u64,
    watch_from: f64,
    asks: u32,
    ask_again_at: f64,
    /// The last pass that held on it.
    held_at: f64,
    /// Watched again after a break, so a second break places.
    rewatched: bool,
}

/// How old the proof of an orders read may be when a surplus stop is cancelled on it (TEAL-1525).
const SURPLUS_PROOF_MAX_AGE_MS: f64 = 5_000.0;

/// TS: SurplusRead. The orders read a surplus stop's cancel waits on.
#[derive(Clone, Debug)]
struct SurplusRead {
    /// What was to be cancelled, and beside which stops: another picture needs a read of its own.
    picture: String,
    read: u64,
    since: f64,
    ask_again_at: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SurplusReadStanding {
    Proven,
    Waiting,
    Failed,
}

/// What a part-filled entry showed when its stop's move was refused, and the venue's words.
#[derive(Clone, Debug, PartialEq)]
struct PartFilledRefusal {
    entry: Option<EntryStanding>,
    error: WriteFailure,
}

/// TS: entryStanding. An entry's status and filled size.
type EntryStanding = (OrderStatus, f64);

fn entry_standing(stop: &Order, orders: &[Rc<Order>]) -> Option<EntryStanding> {
    let entry = orders
        .iter()
        .find(|o| Some(&o.id) == stop.parent_id.as_ref())?;
    Some((entry.status, entry.filled))
}

/// TS: refusedAsPartFilled, on the venue's words.
fn says_part_filled(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message
        .split("partially")
        .skip(1)
        .any(|rest| rest.trim_start().starts_with("filled"))
}

/// TS: a `sharedStops` entry. Since when no stop works in the side's slot, and since when none
/// shows there.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct SharedStop {
    leaving_at: Option<f64>,
    gone_at: Option<f64>,
}

/// Since when this host maintains an account another writer it could not see may have maintained
/// ([`MaintainerState::take_over`]).
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug, Default)]
struct Takeover {
    at: f64,
    /// [`StoreView::positions_undated`] then.
    undated: u64,
    /// Whether the whole account, or only these symbols, was read again since.
    read_all: bool,
    read_symbols: BTreeSet<String>,
    /// The orders those reads showed.
    found: BTreeSet<String>,
    /// The orders read asked for, by symbol.
    asked: BTreeMap<String, TakeoverRead>,
    /// [`MaintainerState::late_takeover_read`] answered.
    late: bool,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug)]
struct TakeoverRead {
    read: u64,
    asks: u32,
    since: f64,
    again_at: f64,
}

/// The maintainer's page memory, keyed as TS keys it: venue key `k`
/// (`owner\0account\0symbol\0side`) or memory key `m` (`lifetime\0k`).
#[derive(Clone, Debug, Default)]
pub struct MaintainerState {
    no_loosen_until: BTreeMap<String, f64>,
    seen_trigger: BTreeMap<String, BTreeMap<String, f64>>,
    tighten_seen_at: BTreeMap<String, f64>,
    own_writes: BTreeMap<String, Vec<OwnWrite>>,
    sides_seen_open: BTreeSet<String>,
    /// Sides logged as a position with no stop on an out-of-date positions list, until it is current again.
    bare_on_stale_list: BTreeSet<String>,
    whole_pending_until: BTreeMap<String, f64>,
    /// The sides whose last stop sent was for an open position, so its close ends the wait for that stop (TEAL-1011).
    sent_for_position: BTreeSet<String>,
    replaced_pending_cancel: BTreeSet<String>,
    cancel_accepted: BTreeSet<String>,
    /// TS: unneeded, by `side_entry`. A replacement that showed late and protects less than the stop it was sent
    /// for: cancelled on a current list, never moved or counted (TEAL-1087).
    unneeded: Vec<(String, Unneeded)>,
    /// TS: unseenReplacements, by the old stop's `side_entry`.
    unseen_replacements: BTreeMap<String, UnseenReplacement>,
    own_replacements: BTreeMap<String, BTreeSet<String>>,
    /// TS: replacementIds. The ids a replacement rests under, by the old stop's `side_entry`.
    replacement_ids: BTreeMap<String, Vec<String>>,
    /// The ids each stop was replaced under, by the old stop's `side_entry`, for as long as it rests: a fill may be
    /// heard after `replacement_ids` let go of them. Only on a host whose stops arrive by id.
    replaced_by: BTreeMap<String, BTreeSet<String>>,
    /// Old stops whose replacement filled first, by `side_entry`, with their cancel's delay and when it may go out.
    outlived: BTreeMap<String, (f64, f64)>,
    /// TS: replaceRetry, where no stop can be amended.
    replace_retry: BTreeMap<String, ReplaceRetry>,
    /// TS: openOn. Sides this host read open: only their leftover stops are cancelled (D4).
    seen_open: BTreeSet<String>,
    /// TS: leftoverSeen. A flat side's leftover stops, and since when.
    leftover_seen: BTreeMap<String, (Vec<String>, f64)>,
    /// TS: leftoverRetry. A refused cancel's delay, and when it is sent again.
    leftover_retry: BTreeMap<String, (f64, f64)>,
    awaiting_frame: BTreeMap<String, BTreeSet<String>>,
    stop_awaiting_frame: BTreeMap<String, SentStop>,
    /// TS: unseenStops. No host here can ask for the orders read it looks with, so a new placement
    /// never waits on it; it only keeps `stop_awaiting_frame` past `WHOLE_PENDING_MS`.
    unseen_stops: BTreeMap<String, UnseenStop>,
    /// TS: sentWholeStops. Each side's last whole stop sent: its ids and when ([`Self::lost_stop_left`]). A host whose
    /// stops arrive by id keeps it on every exchange, any other on KuCoin only.
    sent_whole: BTreeMap<String, (Vec<String>, f64)>,
    /// Each account's private connection as last told ([`MaintainerState::note_connection`]).
    connections: BTreeMap<String, Connection>,
    /// Each side's own stops moved or waited for while the list shows them updating.
    moving_stops: BTreeMap<String, Vec<MovingStop>>,
    first_stop_refusals: BTreeMap<String, Backoff>,
    /// TS: partRefusals. A refused growth part backs off apart from the first stop, which a kept
    /// stop clears on every pass (WOO, TEAL-961).
    part_refusals: BTreeMap<String, Backoff>,
    /// TS: refusedGrowths. How often in a row the exchange clearly refused to make a stop larger, by
    /// `side_entry`. From the second time on the missing part gets a stop of its own (TEAL-1535).
    refused_growths: BTreeMap<String, u32>,
    blofin_stop_slot_holds: BTreeMap<String, BlofinStopSlotHold>,
    blofin_stop_slot_retries: BTreeMap<String, BlofinStopSlotRetry>,
    consolidate_cancelled: BTreeSet<String>,
    consolidate_retry: BTreeMap<String, Backoff>,
    consolidate_seen: BTreeMap<String, (String, f64)>,
    /// By `m`.
    surplus_reads: BTreeMap<String, SurplusRead>,
    near_liquidation_noticed: BTreeSet<String>,
    /// TS: failedStopMoves. Sides whose last move failed or got no answer, none confirmed since.
    failed_moves: BTreeSet<String>,
    /// TS: moveRetries. The wait after a side's failed moves, and whether the side was open then.
    /// The wait is `None` while only refused moves failed: each of those has its own.
    move_retries: BTreeMap<String, (Option<f64>, Option<bool>)>,
    /// Each refused move or resize and its own wait, by [`move_key`]. Every pass waits for it, not
    /// only the retry (TEAL-1176).
    move_holds: BTreeMap<String, MoveHold>,
    /// TS: pastMaxLoss.
    past_max_loss: BTreeMap<String, PastMaxLoss>,
    /// TS: partFilledRefusals, by the entry stop's `side_entry`. The venue refuses its move until the
    /// part-filled entry changes, so it is not sent again before (TEAL-1086).
    part_filled_refusals: BTreeMap<String, PartFilledRefusal>,
    warned: BTreeMap<String, ShownWarning>,
    /// Sides whose stop the venue's engine may place again (Bitunix, WOO, BloFin, TEAL-939).
    shared_stops: BTreeMap<String, SharedStop>,
    /// TS refusedPrices and lastSentPrice (TEAL-643): prices the venue refused for their distance,
    /// and the price this pass last wrote, which a refusal is read against.
    refused_prices: BTreeMap<String, Vec<RefusedPrice>>,
    last_sent_price: BTreeMap<String, f64>,
    /// Since when each account's order list has been seen out of date (TS `staleOrders`).
    stale_orders: BTreeMap<String, StaleOrders>,
    /// Per account, the symbols [`Self::set_unread_symbols`] was last told of.
    unread_symbols: BTreeMap<String, Vec<String>>,
    events: Vec<Event>,
    /// TEAL-631: what has been recorded of each side.
    telemetry: AutoStopTelemetry,
    /// A sent stop arrives only by an id its answer returned, never by its price: see
    /// [`MaintainerState::arriving_by_id`].
    arrivals_by_id: bool,
    /// [`MaintainerState::reading_before_first_stop`].
    reads_first: bool,
    /// First stops waiting on an orders read, by `m`.
    first_stop_reads: BTreeMap<String, FirstStopRead>,
    #[cfg(not(target_arch = "wasm32"))]
    takeover: Option<Takeover>,
    last_read: u64,
    /// Orders wanted at once, by `k`.
    wanted_reads: BTreeMap<String, WantedRead>,
    /// The position each side was last seen with, by `k`: what tells a new trade from more of the same.
    trades_seen: BTreeMap<String, SeenPosition>,
}

/// TEAL-1248: only the server takes an account over from a writer it could not see, so the page's
/// wasm carries none of it.
#[cfg(not(target_arch = "wasm32"))]
impl MaintainerState {
    fn takeover_reads(&self) -> impl Iterator<Item = u64> + '_ {
        let asked = self.takeover.iter().flat_map(|over| over.asked.values());
        asked.map(|asked| asked.read)
    }

    /// TEAL-1248: this host starts to maintain the account, and a writer it could not see may have
    /// until now. No extra stop is removed on a symbol until both of its lists were read again, and
    /// one found by that read stays while it is nearer than the stop kept.
    pub fn take_over(&mut self, now: f64, positions_undated: u64) {
        self.takeover = Some(Takeover {
            at: now,
            undated: positions_undated,
            ..Takeover::default()
        });
    }

    /// Whether `symbol`'s lists were read whole since the takeover, noting what they showed.
    fn read_since_takeover(&mut self, symbol: &str, view: &StoreView<'_>) -> bool {
        let Some(over) = &mut self.takeover else {
            return true;
        };
        if over.read_all || over.read_symbols.contains(symbol) {
            return true;
        }
        let since = |at: Option<f64>| at.is_some_and(|at| at > over.at);
        let current = both_lists_current(
            view.orders_loaded,
            view.orders_stale,
            view.positions_loaded,
            view.positions_stale,
        ) && (view.positions_cover)(symbol);
        if !current
            || !(since(view.positions_requested_at) || view.positions_undated > over.undated)
        {
            return false;
        }
        let all = since(view.account_orders_read_at);
        let covered = over
            .asked
            .get(symbol)
            .is_some_and(|asked| (view.orders_read)(asked.read) == OrdersRead::Covers);
        if !all && !covered {
            return false;
        }
        // the whole account only by a list that misses nothing: no other covers "", which is no market. One that
        // names what it misses counts for this symbol alone (TEAL-1258)
        let whole = all && (view.positions_cover)("");
        let shown = view.orders.iter().filter(|o| whole || o.symbol == symbol);
        over.found.extend(shown.map(|o| o.id.clone()));
        if whole {
            over.read_all = true;
            over.asked.clear();
        } else {
            over.read_symbols.insert(symbol.to_owned());
            over.asked.remove(symbol);
        }
        true
    }

    /// Asks for the orders read [`MaintainerState::read_since_takeover`] waits for.
    fn ask_takeover_read(&mut self, k: &str, symbol: &str, now: f64) {
        let Some(over) = &mut self.takeover else {
            return;
        };
        let next = self.last_read + 1;
        let asked = over.asked.entry(symbol.to_owned()).or_insert(TakeoverRead {
            read: next,
            asks: 0,
            since: now,
            again_at: now,
        });
        self.last_read = self.last_read.max(asked.read);
        if now >= asked.again_at {
            asked.again_at = now + FIRST_STOP_REASK_MS * f64::from(1u32 << asked.asks.min(8));
            asked.asks += 1;
            self.events.push(Event::ReadOrders {
                symbol: symbol.to_owned(),
                read: asked.read,
            });
        }
        let left = asked.again_at - now;
        self.recheck_after(k, left);
    }

    /// Once per takeover, whether a read it waits for has been asked for this long.
    pub fn late_takeover_read(&mut self, now: f64, after_ms: f64) -> bool {
        let Some(over) = self.takeover.as_mut().filter(|over| !over.late) else {
            return false;
        };
        over.late = over
            .asked
            .values()
            .any(|asked| now - asked.since >= after_ms);
        over.late
    }

    /// Whether the read after a takeover showed the stop: another writer may have placed it.
    fn found_at_takeover(&self, id: &str) -> bool {
        self.takeover
            .as_ref()
            .is_some_and(|over| over.found.contains(id))
    }
}

#[cfg(target_arch = "wasm32")]
impl MaintainerState {
    fn takeover_reads(&self) -> impl Iterator<Item = u64> + '_ {
        std::iter::empty()
    }

    fn read_since_takeover(&mut self, _: &str, _: &StoreView<'_>) -> bool {
        true
    }

    fn ask_takeover_read(&mut self, _: &str, _: &str, _: f64) {}

    fn found_at_takeover(&self, _: &str) -> bool {
        false
    }
}

fn entry_side(side: PositionSide) -> OrderSide {
    match side {
        PositionSide::Long => OrderSide::Buy,
        PositionSide::Short => OrderSide::Sell,
    }
}

fn stop_side(side: PositionSide) -> OrderSide {
    match side {
        PositionSide::Long => OrderSide::Sell,
        PositionSide::Short => OrderSide::Buy,
    }
}

/// TS: placesBeforeCancel. Hyperliquid's trigger amend mints a new cloid, so it replaces explicitly;
/// Coinbase refuses the amend.
pub fn places_before_cancel(exchange_name: &str) -> bool {
    auto_stop_places_before_cancel(exchange_name)
        || exchange_name == "hyperliquid"
        || cannot_amend_stops(exchange_name)
}

/// TS: tickOf.
fn tick_of(market: &Market) -> f64 {
    let step = market.precision.price;
    if step > 0.0 { step } else { 0.0 }
}

/// TS: samePrice. Within half a tick.
pub fn same_price(a: Option<f64>, b: f64, market: &Market) -> bool {
    a.is_some_and(|a| (a - b).abs() <= tick_of(market) / 2.0 + 1e-12)
}

/// TS: loosens. `price` sits farther from the market than `at` (more loss).
pub fn loosens(side: PositionSide, at: Option<f64>, price: f64) -> bool {
    at.is_some_and(|at| match side {
        PositionSide::Long => price < at,
        PositionSide::Short => price > at,
    })
}

/// TS: isWorkingEntryLeg. It says nothing of the position's stop. A leg that names its entry is the
/// position's once that entry stops working; one that names none is told by TEAL-1076.
fn is_working_entry_leg(
    state: &AutoStopState,
    stop: &Order,
    orders: &[Rc<Order>],
    account: &str,
) -> bool {
    if stop.is_attached() {
        orders
            .iter()
            .any(|o| Some(&o.id) == stop.parent_id.as_ref() && is_working(o))
    } else {
        state.is_resting_entry_stop(stop, orders, account)
    }
}

/// TS: firstHeldStop (TEAL-1071). The first stop of a trade that may be the next one is priced at the smaller of the
/// frozen and the current max loss. Where no stop fits the current one, the frozen price stays. Never
/// called while the current one needs an unread balance.
fn first_held_stop(
    pricing: &dyn Pricing,
    frozen: AutoStopOrRefused,
    book: &Book,
    side: PositionSide,
    options: &AutoStopOptions,
) -> AutoStopOrRefused {
    let AutoStopOrRefused::Price(at) = &frozen else {
        return frozen;
    };
    let book = Book {
        frozen_max_loss: None,
        ..book.clone()
    };
    match pricing.auto_stop_price(&book, side, options) {
        AutoStopOrRefused::Price(current) if loosens(side, Some(current.price), at.price) => {
            AutoStopOrRefused::Price(current)
        }
        _ => frozen,
    }
}

/// A nearby stop that already protects more than the target can stay in place.
const ADOPT_STANDING_STOP_BPS: f64 = 5.0;

fn keeps_standing_stop(side: PositionSide, at: Option<f64>, price: f64) -> bool {
    loosens(side, at, price)
        && at.is_some_and(|at| {
            (at - price).abs() <= price.abs() * ADOPT_STANDING_STOP_BPS / 10_000.0 + 1e-12
        })
}

fn is_working(order: &Order) -> bool {
    order.status == OrderStatus::Open
}

/// TS: traderStopPastWarning's `past`. Farther from the market than the auto price, or unpriced.
fn past_price(side: PositionSide, at: Option<f64>, price: f64, market: &Market) -> bool {
    at.is_none_or(|at| {
        !same_price(Some(at), price, market)
            && match side {
                PositionSide::Long => at < price,
                PositionSide::Short => at > price,
            }
    })
}

/// BloFin keeps one entire-position TP/SL per side, so a whole take profit fills it as well.
pub(crate) fn has_whole_position_tpsl(
    view: StoreView<'_>,
    symbol: &str,
    side: PositionSide,
) -> bool {
    view.orders.iter().any(|order| {
        !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
            && !order.is_attached()
            && is_full_stop(order)
            && (is_loss_stop_for(order, symbol, side)
                || (order.order_type == OrderType::TakeProfit
                    && order.symbol == symbol
                    && stop_guards_side(order) == side))
    })
}

/// Both lists are read and neither is out of date: only then does a missing row prove anything about an entry
/// that rested (TEAL-1099).
pub fn both_lists_current(
    orders_loaded: bool,
    orders_stale: bool,
    positions_loaded: bool,
    positions_stale: bool,
) -> bool {
    orders_loaded && !orders_stale && positions_loaded && !positions_stale
}

/// TS: sideOpen. Open, flat or unproven, from the store rows. An out-of-date list proves neither, so each
/// caller keeps what it knew until the next current one (TEAL-1099); [`side_shown`] is what it may still place for.
pub fn side_open(view: &StoreView<'_>, symbol: &str, side: PositionSide) -> Option<bool> {
    let (loaded, stale) = (view.positions_loaded, view.positions_stale);
    let covered = (view.positions_cover)(symbol);
    listed_open(view.positions, loaded, covered, stale, symbol, side)
}

fn listed_open(
    positions: &[HostPosition],
    loaded: bool,
    covered: bool,
    stale: bool,
    symbol: &str,
    side: PositionSide,
) -> Option<bool> {
    if !loaded {
        return None;
    }
    let rows: Vec<_> = positions
        .iter()
        .map(|row| &row.position)
        .filter(|p| p.symbol == symbol && p.side == side)
        .collect();
    if rows.is_empty() {
        return (covered && !stale).then_some(false);
    }
    if rows
        .iter()
        .any(|row| row.contracts.is_finite() && row.contracts != 0.0)
    {
        return (!stale).then_some(true);
    }
    let flat = rows
        .iter()
        .all(|row| row.contracts == 0.0 && row.notional == Some(0.0));
    (flat && !stale).then_some(false)
}

/// TS: sideShown. The list shows a position on the side, out of date or not: enough to place, tighten or grow its
/// stop, never to loosen, size down or cancel one (TEAL-1099).
pub fn side_shown(view: &StoreView<'_>, symbol: &str, side: PositionSide) -> bool {
    view.positions_loaded
        && view.positions.iter().map(|row| &row.position).any(|p| {
            p.symbol == symbol && p.side == side && p.contracts.is_finite() && p.contracts != 0.0
        })
}

/// A partial stop must still be worth the venue's minimum when it fires (TEAL-1424): whether `order` closes only part
/// of the position and is worth less.
fn fires_too_small(view: &StoreView<'_>, order: &Order) -> bool {
    let side = stop_guards_side(order);
    let minimum = partial_stop_minimum(view.exchange_name).and_then(|minimum| match side {
        PositionSide::Long => minimum.long,
        PositionSide::Short => minimum.short,
    });
    let (Some(minimum), Some(market)) = (minimum, view.market) else {
        return false;
    };
    if is_full_stop(order) || order.symbol != market.symbol {
        return false;
    }
    let held = view
        .positions
        .iter()
        .map(|row| &row.position)
        .find(|p| p.symbol == order.symbol && p.side == side)
        .and_then(|position| native_position_size(position, market));
    let size = view.remaining_of(order);
    held.is_some_and(|held| size < held * (1.0 - 1e-9))
        && stop_trigger_of(order).is_some_and(|at| is_small(market, minimum, size, at))
}

/// A standalone loss stop works on the side now: one on an entry that still rests protects no position.
fn has_live_stop(
    state: &AutoStopState,
    account: &str,
    view: &StoreView<'_>,
    symbol: &str,
    side: PositionSide,
) -> bool {
    view.orders.iter().any(|o| {
        !state.is_resting_entry_stop(o, view.orders, account)
            && is_working(o)
            && is_loss_stop_for(o, symbol, side)
            && !fires_too_small(view, o)
    })
}

/// What auto stop loss waits for on a shown position, for a host to say. No refusal is one: those warn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WaitReason {
    BalanceUnread,
    /// Open when auto stop loss was turned on, and not judged yet.
    TurnOnPending,
    ListOutOfDate,
    /// The price or another part of the side's data.
    DataUnread,
    /// A stop was sent and its outcome is still open: a second one is never invited.
    StopNotShown,
    Placing,
}

/// What the order list shows of a waiting side's stop. An out-of-date list proves neither way.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WaitStop {
    Resting,
    /// Shown by an out-of-date list only.
    Unproven,
    /// Not shown, but the list is out of date or the stop was just sent.
    NotSeen,
    None,
}

fn orders_current(view: &StoreView<'_>) -> bool {
    view.orders_loaded && !view.orders_stale
}

fn wait_stop(
    state: &AutoStopState,
    account: &str,
    view: &StoreView<'_>,
    symbol: &str,
    side: PositionSide,
) -> WaitStop {
    match (
        has_live_stop(state, account, view, symbol, side),
        orders_current(view),
    ) {
        (true, true) => WaitStop::Resting,
        (true, false) => WaitStop::Unproven,
        (false, true) => WaitStop::None,
        (false, false) => WaitStop::NotSeen,
    }
}

/// TS: waitsForBalance (TEAL-1035). The side's max loss is a share of a balance not read yet
/// (or read as no finite number), which prices as 0. Only the open trade's own frozen max loss needs
/// none; a flat side has nothing to price. TS `waitsForCoinRow` needs no counterpart: a host reads a coin
/// with no row as no number (`lacks_margin_row`), Binance COIN-M's too.
pub fn waits_for_balance(
    pricing: &dyn Pricing,
    state: &AutoStopState,
    account: &str,
    view: &StoreView<'_>,
    symbol: &str,
    side: PositionSide,
    now: f64,
) -> bool {
    // TEAL-1058: NaN or infinity is no reading, unlike a balance of 0 or below
    let finite = |book: &Book| book.adjusted_balance.is_finite();
    if view.balance_loaded && view.live_book.is_none_or(finite) {
        return false;
    }
    let AccountPolicy::Enforced(policy) = resolve_enforced_risk_account(&state.mode, account)
    else {
        return false;
    };
    if !matches!(policy.max_loss, MaxLoss::PercentOfAdjustedBalance { .. }) {
        return false;
    }
    let open = side_open(view, symbol, side);
    let orders = view.orders;
    if open == Some(false)
        && !orders.iter().any(|o| {
            o.symbol == symbol && is_working_opening_row(o, entry_side(side), orders, None)
        })
    {
        return false;
    }
    if !side_shown(view, symbol, side) {
        return true;
    }
    let frozen = match view.live_book {
        Some(live) => {
            let of = SavedMaxLoss {
                pricing,
                account,
                symbol,
                positions: view.positions,
                now,
            };
            let book = state.with_frozen_max_loss(live, of, false);
            book.frozen_max_loss.unwrap_or_default()
        }
        None => state.frozen_max_loss_of(account, symbol, &policy.max_loss, false, None),
    };
    let frozen = match side {
        PositionSide::Long => frozen.long,
        PositionSide::Short => frozen.short,
    };
    !frozen.is_some_and(is_positive_finite)
}

fn price_of_opening(opening: AutoStopOpening) -> AutoStopOrRefused {
    match opening {
        AutoStopOpening::Price(at) => AutoStopOrRefused::Price(AutoStopAt {
            price: at.price,
            clamped_by_liquidation: at.clamped_by_liquidation,
            clamped_by_venue_band: at.clamped_by_venue_band,
        }),
        AutoStopOpening::None(none) => AutoStopOrRefused::None(none),
        AutoStopOpening::Refused(refused) => AutoStopOrRefused::Refused(refused),
    }
}

/// TS: openingOnItsWay. An opening on the side the venue's list may not show yet, as the live book holds
/// it: a send with no row (an algo's rest too), or a page's optimistic row, which stands in for its send
/// once answered.
pub fn opening_on_its_way(book: &Book, symbol: &str, side: PositionSide) -> bool {
    let rows = &book.orders;
    rows.iter()
        .any(|o| o.symbol == symbol && is_working_opening_row(o, entry_side(side), rows, None))
        || book.extra_entries.iter().flatten().any(|entry| {
            entry.side == entry_side(side)
                && !entry.close_only
                && !entry.filled
                && entry.native_size != 0.0
        })
}

/// TS: addInFlight's reads of the plan's book. The orders opening a side whose own stop may be listed first
/// (TEAL-1205): sends, and rows that count until the exchange lists them (a page's optimistic one).
#[derive(Clone, Debug, Default, PartialEq)]
struct Adds {
    sent: bool,
    rows: Vec<String>,
}

impl Adds {
    /// An algo's rest, which has an id, never counts: a TWAP would hold it for as long as it runs.
    fn of(book: &Book, symbol: &str, side: PositionSide) -> Self {
        let rows = &book.orders;
        Adds {
            sent: book.extra_entries.iter().flatten().any(|entry| {
                entry.id.is_none()
                    && entry.side == entry_side(side)
                    && !entry.close_only
                    && !entry.filled
                    && entry.native_size != 0.0
            }),
            rows: rows
                .iter()
                .filter(|o| {
                    o.symbol == symbol && is_working_opening_row(o, entry_side(side), rows, None)
                })
                .map(|o| o.id.clone())
                .collect(),
        }
    }

    fn in_flight(&self, listed: &[Rc<Order>]) -> bool {
        self.sent
            || self
                .rows
                .iter()
                .any(|id| !listed.iter().any(|row| row.id == *id))
    }
}

/// TS: currentMaxLossOf. The side's max loss at the balance now, never the frozen one. A percentage needs
/// no walk, so a side with only entries still reads it when the walk cannot price them (an unread
/// bracket): left unfrozen it would move their stops with every balance tick (TEAL-633).
fn current_max_loss_of(
    pricing: &dyn Pricing,
    live: &Book,
    side: PositionSide,
    open: bool,
    max_loss: &MaxLoss,
) -> Option<f64> {
    let mut current = live.clone();
    current.frozen_max_loss = None;
    let read = |book: &Book| {
        pricing
            .read_budget(book, side)
            .map(|budget| budget.max_loss)
    };
    let resolved = read(&current);
    if resolved.is_some() || open || !matches!(max_loss, MaxLoss::PercentOfAdjustedBalance { .. }) {
        return resolved;
    }
    current.orders = Vec::new();
    current.extra_entries = None;
    read(&current)
}

/// TS: planSide. The side's auto stop as the core prices it, after freezing or forgetting the
/// trade's max loss. `candidate_legs` prices an opening order as the gate sends it.
#[allow(clippy::too_many_arguments)]
pub fn plan_side(
    pricing: &dyn Pricing,
    state: &mut AutoStopState,
    account: &str,
    view: &StoreView<'_>,
    symbol: &str,
    side: PositionSide,
    candidate_legs: Option<&[Leg]>,
    now: f64,
) -> Option<SidePlan> {
    state.follow_closed_trades_on(account, symbol, view, now);
    let live = view.live_book?;
    let market = view.market?;
    let AccountPolicy::Enforced(policy) = resolve_enforced_risk_account(&state.mode, account)
    else {
        return None;
    };
    // TEAL-1071: until an open trade is known to be over, a list without its row proves nothing
    let open = if state.closed_trade_unsettled(account, symbol, side) {
        None
    } else {
        side_open(view, symbol, side)
    };
    let shown = open.unwrap_or_else(|| side_shown(view, symbol, side));
    let orders = view.orders;
    // TEAL-633: while only entries rest their stops keep the first entry's max loss
    let entry_working = orders
        .iter()
        .any(|o| o.symbol == symbol && is_working_opening_row(o, entry_side(side), orders, None));
    let opening = candidate_legs.is_some() && !shown;
    // a sent entry holds the max loss it was placed at until its row shows
    let entering = entry_working || opening_on_its_way(live, symbol, side) || opening;
    // some accounts never prove a side flat (a Bybit position in an unlisted market), so their entries
    // freeze too; an unread or out-of-date list proves no entry gone or filled (TEAL-1099)
    let current = both_lists_current(
        view.orders_loaded,
        view.orders_stale,
        view.positions_loaded,
        view.positions_stale,
    );
    // a position only an out-of-date list shows freezes a side with no record, and replaces none (TEAL-1099)
    let recorded = || {
        let frozen = state.frozen_max_loss_of(account, symbol, &policy.max_loss, true, None);
        match side {
            PositionSide::Long => frozen.long,
            PositionSide::Short => frozen.short,
        }
        .is_some()
    };
    let trade = match open {
        Some(true) => Some(AutoStopTradeState::Open),
        None if shown => (!recorded()).then_some(AutoStopTradeState::Open),
        Some(false) if entering => Some(AutoStopTradeState::Resting),
        None if entering => Some(AutoStopTradeState::RestingUnproven),
        _ if !current => None,
        Some(false) => Some(AutoStopTradeState::Flat),
        None => Some(AutoStopTradeState::IdleUnproven),
    };
    // always the current max loss: a close must not hand the frozen value on to an add
    let resolved = if shown || entering {
        current_max_loss_of(pricing, live, side, shown, &policy.max_loss)
    } else {
        None
    };
    state.note_auto_stop_trade(
        account,
        symbol,
        side,
        trade,
        &policy.max_loss,
        resolved,
        opening,
        &risk_currency_of(&live.ctx),
    );
    let saved = SavedMaxLoss {
        pricing,
        account,
        symbol,
        positions: view.positions,
        now,
    };
    let book = state.with_frozen_max_loss(live, saved, candidate_legs.is_none());
    state.note_own_attached_legs(account, view.exchange_name, orders, now);
    state.adopt_own_legs_after_fill(account, view.exchange_name, orders, now);
    state.adopt_own_stops_placed_again(account, view.exchange_name, orders, now);
    state.adopt_legacy_auto_stops(account, view.exchange_name, orders, view.orders_loaded, now);
    if view.orders_loaded {
        state.follow_rebuilt_slot_stop(
            account,
            view.exchange_name,
            orders,
            symbol,
            side,
            open,
            !view.orders_stale,
            now,
        );
    }
    let working: Vec<Rc<Order>> = orders.iter().filter(|o| is_working(o)).cloned().collect();
    let stops: Vec<Rc<Order>> = working
        .iter()
        .filter(|o| {
            is_loss_stop_for(o, symbol, side) && state.owns_auto_stop(o, orders, account, now)
        })
        .cloned()
        .collect();
    state.keep_own_auto_stops_recorded(account, &stops, now);
    let whole = state.whole_stop_of(account, &working, orders, symbol, side, now);
    if shown {
        state.keep_own_slot_trigger_recorded(
            account,
            view.exchange_name,
            orders,
            symbol,
            side,
            whole.as_deref(),
            now,
        );
    }
    // TS passes `book.positions`, this symbol's rows: another symbol's liquidation price must
    // never bound this stop
    let positions: Vec<HostPosition> = view
        .positions
        .iter()
        .filter(|row| row.position.symbol == symbol)
        .cloned()
        .collect();
    let mut options = state.auto_stop_options_of(account, orders, &positions, symbol, side, now);
    options.stop_order_id = whole.as_ref().map(|o| o.id.clone());
    let priced = state.core_book_of(&book, account, symbol, side, None, now);
    // an unread balance prices the current max loss as 0, and NaN or infinity is no reading (TEAL-1058)
    let current_unread = matches!(policy.max_loss, MaxLoss::PercentOfAdjustedBalance { .. })
        && !(view.balance_loaded && live.adjusted_balance.is_finite());
    // TEAL-1071: with an own stop resting, `held_stop_price` holds the side to it
    let first_of_doubted = candidate_legs.is_none()
        && !current_unread
        && state.may_be_next_trade(account, symbol, side)
        && stops
            .iter()
            .all(|o| is_working_entry_leg(state, o, orders, account));
    let mut current_refusal = None;
    let result = match candidate_legs {
        Some(legs) => price_of_opening(pricing.auto_stop_opening(
            &priced,
            side,
            legs,
            &AutoStopOpeningOptions {
                stop_order_id: options.stop_order_id.clone(),
                candidate: options.candidate.clone(),
                liquidation_price: options.liquidation_price,
                liquidation_buffer_bps: options.liquidation_buffer_bps,
                owns_stop: options.owns_stop.clone(),
                owns_entry_bracket: options.owns_entry_bracket.clone(),
            },
        )),
        None => match pricing.auto_stop_price(&priced, side, &options) {
            AutoStopOrRefused::None(none) => {
                let at_saved = state
                    .saved_max_loss_book(live, account, symbol, side, true)
                    .map(|book| state.core_book_of(&book, account, symbol, side, None, now))
                    .map(|book| pricing.auto_stop_price(&book, side, &options));
                match at_saved {
                    Some(AutoStopOrRefused::Price(at)) => {
                        current_refusal = Some(none);
                        AutoStopOrRefused::Price(at)
                    }
                    _ => AutoStopOrRefused::None(none),
                }
            }
            planned if first_of_doubted => {
                first_held_stop(pricing, planned, &priced, side, &options)
            }
            planned => planned,
        },
    };
    let resting = stops
        .iter()
        // one another session moved may be the trader's by now
        .filter(|o| !state.moved_by_another(o, account))
        .filter(|o| !is_working_entry_leg(state, o, orders, account))
        .filter_map(|o| stop_trigger_of(o))
        .reduce(|near, at| {
            if loosens(side, Some(at), near) {
                at
            } else {
                near
            }
        });
    // while no written price may be loosened, a farther stop left alone does not replace the one noted
    let noted = current_refusal
        .as_ref()
        .and_then(|_| state.last_own_stop_price(account, symbol, side));
    if let Some(at) = resting.filter(|at| !loosens(side, noted, *at)) {
        state.note_own_stop_price(account, symbol, side, at);
    }
    let budget = pricing.read_budget(&book, side);
    let risk = match (&result, &budget) {
        (AutoStopOrRefused::Price(at), Some(budget)) if at.clamped_by_liquidation => {
            Some(PlanRisk {
                committed_loss: budget.committed_loss,
                currency: risk_currency_of(&book.ctx),
            })
        }
        _ => None,
    };
    let position = view
        .positions
        .iter()
        .map(|row| &row.position)
        .find(|p| p.symbol == symbol && p.side == side && p.contracts != 0.0);
    let decision = AutoStopDecision::of(
        &result,
        DecisionInput {
            open,
            position: position.map(|p| (p.contracts, p.entry_price)),
            budget: budget.as_ref(),
            buffer_bps: Some(policy.buffer_bps),
            stops: stops.len(),
            whole: whole.is_some(),
            reference_price: book.reference_price,
            liquidation_price: options.liquidation_price,
            candidate: candidate_legs.is_some(),
        },
    );
    Some(SidePlan {
        market: market.clone(),
        result,
        open,
        shown,
        stops,
        whole,
        reference: book.reference_price,
        book: priced,
        options,
        risk,
        decision,
        loosens_none: view.positions_stale
            || current_refusal.is_some()
            || state.saved_max_loss_unreadable(live, account, symbol, side),
        current_refusal,
    })
}

/// TS: NONE_WARNINGS. Never "the current stop is kept" where the side has none (TEAL-600).
fn none_warning(reason: AutoStopRefusalReason, has_stop: bool) -> Option<RuntimeMessage> {
    match reason {
        AutoStopRefusalReason::PastMaxLoss | AutoStopRefusalReason::NoFit => Some(if has_stop {
            messages::auto_no_stop()
        } else {
            messages::auto_no_stop_none()
        }),
        AutoStopRefusalReason::Liquidation => Some(if has_stop {
            messages::auto_past_liquidation()
        } else {
            messages::auto_past_liquidation_none()
        }),
        _ => None,
    }
}

/// The row of `id` while it may still rest.
fn live_row<'a>(view: &StoreView<'a>, id: &str) -> Option<&'a Rc<Order>> {
    view.orders
        .iter()
        .find(|o| o.id == id && (is_working(o) || o.status == OrderStatus::Canceling))
}

/// `{k}:{id}` keys of one side.
fn side_entry(k: &str, id: &str) -> String {
    format!("{k}:{id}")
}

fn has_side_entry<'a>(mut keys: impl Iterator<Item = &'a String>, k: &str) -> bool {
    let prefix = format!("{k}:");
    keys.any(|key| key.starts_with(&prefix))
}

impl MaintainerState {
    /// The events since the last drain, in TS order.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// TS warnOnce: compares the text, as TS compares the translated string.
    pub fn warn_once(&mut self, m: &str, message: RuntimeMessage, now: f64) {
        self.warn(m, message, false, now);
    }

    fn warn(&mut self, m: &str, message: RuntimeMessage, of_move: bool, now: f64) {
        if self.warned.get(m).map(|shown| &shown.message.text) == Some(&message.text) {
            return;
        }
        self.warned.insert(
            m.to_owned(),
            ShownWarning {
                message: message.clone(),
                of_move,
            },
        );
        let k = m.split_once('\u{0}').map_or(m, |(_, k)| k);
        if let Some(side) = self.telemetry.side_of(k).cloned() {
            self.telemetry.lifecycle(
                k,
                &side,
                LifecycleEvent::Warning,
                None,
                None,
                None,
                Some(&message.text),
                None,
                now,
                &mut self.events,
            );
        }
        self.events.push(Event::Warn {
            m: m.to_owned(),
            message,
        });
    }

    fn clear_warning(&mut self, m: &str) {
        if self.warned.remove(m).is_some() {
            self.events.push(Event::ClearWarning { m: m.to_owned() });
        }
    }

    /// [`Self::clear_warning`] where only the venue key is at hand.
    fn clear_warning_of_side(&mut self, k: &str) {
        let of_side = |m: &&String| m.split_once('\u{0}').is_some_and(|(_, key)| key == k);
        let said: Vec<String> = self.warned.keys().filter(of_side).cloned().collect();
        for m in said {
            self.clear_warning(&m);
        }
    }

    fn recheck_after(&mut self, k: &str, delay_ms: f64) {
        self.events.push(Event::RecheckAfter {
            k: k.to_owned(),
            delay_ms,
        });
    }

    /// TS rearmWaits (TEAL-1086). The waits still running that a pass may have returned on without
    /// asking for a look when they end: a nearer one may have used up the side's recheck.
    fn rearm_waits(&mut self, k: &str, m: &str, now: f64) {
        let refused = [
            &self.first_stop_refusals,
            &self.part_refusals,
            &self.consolidate_retry,
        ];
        let ends = refused
            .into_iter()
            .filter_map(|waits| waits.get(m).map(|wait| wait.retry_at))
            .chain(self.replace_retry.get(m).map(|wait| wait.retry_at))
            .chain(self.whole_pending_until.get(k).copied())
            .filter(|end| *end > now);
        let next = math_min_of(ends);
        if next.is_finite() {
            self.recheck_after(k, next - now);
        }
    }

    /// No order waits for a move and no frame need follow it (TEAL-1049): try again until it lands.
    fn retry_move(&mut self, k: &str, open: Option<bool>) {
        self.note_failed_side(k, open);
        let side = self.move_retries.entry(k.to_owned()).or_default();
        let delay_ms = next_retry_delay(side.0);
        side.0 = Some(delay_ms);
        self.events.push(Event::RetryAfter {
            k: k.to_owned(),
            delay_ms,
        });
    }

    /// Positions not read when it failed: the side is what it was, not a new trade.
    fn note_failed_side(&mut self, k: &str, open: Option<bool>) {
        let side = self.move_retries.entry(k.to_owned()).or_default();
        side.1 = open.or(side.1);
    }

    /// TS forgetMoveRetry. The next failure starts from the shortest wait, and no retry still set
    /// holds it back.
    fn forget_move_retry(&mut self, k: &str) {
        let of_side = format!("{k}:");
        self.move_holds.retain(|key, _| !key.starts_with(&of_side));
        if self.move_retries.remove(k).is_some() {
            self.events.push(Event::CancelRetry { k: k.to_owned() });
        }
    }

    fn forget_move_retries_of(&mut self, account: &str) {
        let retried: Vec<String> = self
            .move_retries
            .keys()
            .filter(|k| k.split('\u{0}').nth(1) == Some(account))
            .cloned()
            .collect();
        for k in retried {
            self.forget_move_retry(&k);
        }
    }

    /// TS: isReplacing. A replacement on its way or an old stop still to cancel; a missed one holds
    /// nothing up.
    fn is_replacing(&self, k: &str) -> bool {
        let unseen = self.unseen_replacements.iter();
        has_side_entry(self.replaced_pending_cancel.iter(), k)
            || has_side_entry(unseen.filter(|(_, u)| !u.missed).map(|(key, _)| key), k)
    }

    fn is_unneeded(&self, key: &str) -> bool {
        self.unneeded_of(key).is_some()
    }

    fn unneeded_of(&self, key: &str) -> Option<&Unneeded> {
        let found = self.unneeded.iter().find(|(other, _)| other == key);
        found.map(|(_, stop)| stop)
    }

    fn set_unneeded(&mut self, key: &str, stop: Unneeded) {
        match self.unneeded.iter_mut().find(|(other, _)| other == key) {
            Some((_, known)) => *known = stop,
            None => self.unneeded.push((key.to_owned(), stop)),
        }
    }

    /// What outranked or replaced it is gone: an ordinary stop again.
    fn needed_again(&mut self, key: &str) {
        self.unneeded.retain(|(other, _)| other != key);
        self.replacement_ids.remove(key);
    }

    /// TS: awaitsOrderList. Whether the last cancel of a stop the side does not need may have landed, and no order
    /// list asked for since shows it.
    fn awaits_order_list(&self, key: &str, view: &StoreView<'_>) -> bool {
        self.unneeded_of(key)
            .and_then(|stop| stop.unread_since)
            .is_some_and(|since| view.account_orders_read_at.is_none_or(|read| read <= since))
    }

    /// How long what replaced an unneeded stop, accepted and not shown yet, is still waited for: until then nothing
    /// says it is gone.
    fn replacement_due(&mut self, key: &str, view: &StoreView<'_>, now: f64) -> Option<f64> {
        let ids = self.replacement_ids.get(key);
        let listed = |o: &Order| ids.is_some_and(|ids| ids.contains(&o.id));
        let (_, stop) = self.unneeded.iter_mut().find(|(other, _)| other == key)?;
        if view.orders.iter().any(|o| listed(o)) {
            stop.unlisted_until = None;
        }
        let left = stop.unlisted_until? - now;
        (left > 0.0).then_some(left)
    }

    /// The host proved an orders read: what the side's rows show now is what the cancels left.
    fn orders_proven(&mut self, k: &str) {
        let prefix = format!("{k}:");
        for (key, stop) in &mut self.unneeded {
            if key.starts_with(&prefix) {
                stop.unread_since = None;
            }
        }
    }

    /// TS: unneededSaid.
    fn unneeded_said(&self, k: &str) -> Option<RuntimeMessage> {
        let prefix = format!("{k}:");
        let mut of_side = self
            .unneeded
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix));
        of_side.find_map(|(_, stop)| stop.said.clone())
    }

    /// TS: owedCancel. Whether a flat side's stop is one this host still owes a cancel: outranked, or replaced by one
    /// that is gone again. Its replacement, which fired, may have closed the trade (TEAL-1087).
    fn owed_cancel(&self, key: &str, view: &StoreView<'_>) -> bool {
        let replacement = self.replacement_ids.get(key);
        let shows = |o: &Order| is_working(o) && replacement.is_some_and(|ids| ids.contains(&o.id));
        self.is_unneeded(key)
            || (self.replaced_pending_cancel.contains(key) && !view.orders.iter().any(|o| shows(o)))
    }

    /// TS: missedReplacement.
    fn missed_replacement(&self, k: &str) -> bool {
        let unseen = self.unseen_replacements.iter();
        has_side_entry(unseen.filter(|(_, u)| u.missed).map(|(key, _)| key), k)
    }

    /// TS: forgetPastMaxLoss. Whether the trader was told.
    fn forget_past_max_loss(&mut self, k: &str) -> bool {
        self.past_max_loss.remove(k).is_some_and(|past| {
            self.events
                .push(Event::CancelPastLossCheck { k: k.to_owned() });
            past.told
        })
    }

    /// TS: pastTooLong. The side's stop rests past its max loss at `at`: whether it has for as long
    /// as a move may take. No frame need come, so the host looks again when that ends.
    fn past_too_long(&mut self, k: &str, at: f64, now: f64) -> bool {
        let past = self.past_max_loss.get(k).copied();
        if let Some(past) = past.filter(|past| past.at == at) {
            return now - past.since >= MOVE_DEADLINE_MS;
        }
        // a stop that moved, but not far enough, starts over; what was said is still up
        let told = self.forget_past_max_loss(k);
        let since = now;
        self.past_max_loss
            .insert(k.to_owned(), PastMaxLoss { at, since, told });
        self.events.push(Event::CheckPastLossAfter {
            k: k.to_owned(),
            delay_ms: MOVE_DEADLINE_MS,
        });
        false
    }

    /// TS followMoveRetrySettings. A host calls it as each settings change lands, so a turn-off no pass
    /// ran in still ends the wait; a host looks at the account itself once the setting is on again.
    pub fn follow_move_retry_settings(&mut self, state: &AutoStopState, account: &str) {
        if !state.auto_stop_setting_on(account) {
            self.forget_move_retries_of(account);
        }
    }

    /// TS refusalsOf. The side's refused writes still backing off, the one that leaves the most
    /// uncovered first: the warning said for it.
    fn refusal_said(&self, m: &str) -> Option<RuntimeMessage> {
        [
            &self.first_stop_refusals,
            &self.part_refusals,
            &self.consolidate_retry,
        ]
        .into_iter()
        .find_map(|refusals| refusals.get(m)?.said.clone())
    }

    /// Keeps `message` with the backoff `write` began, for as long as that lasts.
    fn note_refusal_said(&mut self, m: &str, write: RefusedWrite, message: &RuntimeMessage) {
        let refusals = match write {
            RefusedWrite::FirstStop => &mut self.first_stop_refusals,
            RefusedWrite::Part => &mut self.part_refusals,
            RefusedWrite::Consolidation => &mut self.consolidate_retry,
        };
        if let Some(refusal) = refusals.get_mut(m) {
            refusal.said = Some(message.clone());
        }
    }

    /// TS recordAutoStopPlan: the plan's decision, and with `observe` the side's working loss
    /// stops (stops taken over, stops gone).
    fn record_plan(
        &mut self,
        state: &AutoStopState,
        k: &str,
        view: &StoreView<'_>,
        plan: &SidePlan,
        observe: bool,
        now: f64,
    ) {
        let Some(side) = AutoStopWhere::of_key(k, view.exchange_name) else {
            return;
        };
        self.telemetry
            .decision(k, &side, plan.decision.clone(), now, &mut self.events);
        if observe {
            let stops: Vec<(String, bool, Option<f64>)> = plan
                .stops
                .iter()
                .map(|o| {
                    let own = is_auto_stop_client_order_id(o.client_order_id.as_deref())
                        || state.resident_knows_own(&side.account, o);
                    (o.id.clone(), own, stop_trigger_of(o))
                })
                .collect();
            for (id, ..) in &stops {
                if let Some(old) = state.rebuilt_original(&side.account, id) {
                    self.telemetry.stop_rebuilt(k, old, id);
                }
            }
            // a stop gone in the middle of a rebuild is told once it is known not to come back
            let rebuilding =
                state.rebuild_wait_left(&side.account, &side.symbol, side.side, PUT_BACK_MS, now)
                    > 0.0;
            let complete = view.orders_loaded && !view.orders_stale && !rebuilding;
            self.telemetry.observe_stops(
                k,
                &side,
                &stops,
                complete,
                plan.open,
                now,
                &mut self.events,
            );
        }
    }

    /// TS recordProtection: whether the open side has a live standalone loss stop now, and if
    /// not why. `reason` is the pass's own answer (a core refusal or a failed move).
    fn record_protection(
        &mut self,
        state: &AutoStopState,
        k: &str,
        m: &str,
        view: &StoreView<'_>,
        reason: Option<UnprotectedReason>,
        now: f64,
    ) {
        let Some(side) = AutoStopWhere::of_key(k, view.exchange_name) else {
            return;
        };
        let live = has_live_stop(state, &side.account, view, &side.symbol, side.side)
            || self.moving_stop_holds(k);
        match side_open(view, &side.symbol, side.side) {
            // unproven: neither starts nor ends a window. What an out-of-date list shows is only logged, once
            None => {
                if view.positions_stale
                    && !live
                    && side_shown(view, &side.symbol, side.side)
                    && self.bare_on_stale_list.insert(k.to_owned())
                {
                    self.log_positions_list(k, &side, LifecycleEvent::NoStopOnStaleList, now);
                }
            }
            Some(false) => self
                .telemetry
                .protected(k, WindowEnd::Flat, now, &mut self.events),
            Some(true) => {
                if live {
                    return self
                        .telemetry
                        .protected(k, WindowEnd::StopLive, now, &mut self.events);
                }
                // a list still loading, or out of date and still waited on, misses live stops (TEAL-1036)
                let settled = !view.orders_stale
                    || (self.stale_orders.contains_key(&side.account)
                        && self.stale_orders_wait_ends(&side.account, now).is_none());
                if !(view.orders_loaded && settled) {
                    return self.telemetry.protection_unread(k);
                }
                let reason = reason.unwrap_or(if self.first_stop_refusals.contains_key(m) {
                    UnprotectedReason::PlacementRejected
                } else if self.whole_pending(k, now) {
                    UnprotectedReason::AwaitingConfirmation
                } else {
                    UnprotectedReason::Placing
                });
                self.telemetry
                    .unprotected(k, &side, reason, now, &mut self.events);
            }
        }
    }

    /// Rust only (TEAL-1099): one log line, no notice and no window.
    fn log_positions_list(
        &mut self,
        k: &str,
        side: &AutoStopWhere,
        event: LifecycleEvent,
        now: f64,
    ) {
        self.telemetry.lifecycle(
            k,
            side,
            event,
            None,
            None,
            None,
            None,
            None,
            now,
            &mut self.events,
        );
    }

    /// Why the side's shown position waits, and what is known of its stop meanwhile. Reads only what the
    /// passes left and the store as it is now; it decides and records nothing. `sending`: a stop for the side is
    /// with the venue, unanswered.
    #[allow(clippy::too_many_arguments)]
    pub fn side_wait(
        &self,
        pricing: &dyn Pricing,
        state: &AutoStopState,
        account: &str,
        k: &str,
        view: &StoreView<'_>,
        symbol: &str,
        side: PositionSide,
        sending: bool,
        now: f64,
    ) -> Option<(WaitReason, WaitStop)> {
        if !side_shown(view, symbol, side)
            || !state.auto_stop_active(account, view.market, view.exchange_name)
            || state.is_auto_stop_excluded(account, symbol, side)
        {
            return None;
        }
        let stop = wait_stop(state, account, view, symbol, side);
        if stop != WaitStop::Resting && (sending || self.sent_stop_open(k, now)) {
            return Some((WaitReason::StopNotShown, WaitStop::NotSeen));
        }
        if waits_for_balance(pricing, state, account, view, symbol, side, now) {
            return Some((WaitReason::BalanceUnread, stop));
        }
        match stop {
            // the position may have outgrown the stop: only a current list of both ends a wait
            WaitStop::Resting if !view.positions_stale => return None,
            WaitStop::Resting | WaitStop::Unproven => {
                return Some((WaitReason::ListOutOfDate, stop));
            }
            WaitStop::NotSeen | WaitStop::None => {}
        }
        if state.is_auto_stop_exclusion_pending(account, symbol, side) {
            return Some((WaitReason::TurnOnPending, stop));
        }
        let stale = view.positions_stale || !orders_current(view);
        // whatever the send's answer: one that timed out leaves a refusal's window, and the stop may not exist
        if stale && self.sent_stops(k).next().is_some() {
            return Some((WaitReason::ListOutOfDate, stop));
        }
        match self.telemetry.open_window(k).map(|window| window.reason) {
            Some(
                UnprotectedReason::Unknown
                | UnprotectedReason::AwaitingConfirmation
                | UnprotectedReason::Placing
                | UnprotectedReason::BalanceUnread,
            )
            | None
                if stale =>
            {
                Some((WaitReason::ListOutOfDate, stop))
            }
            Some(UnprotectedReason::Unknown) => Some((WaitReason::DataUnread, stop)),
            Some(
                UnprotectedReason::AwaitingConfirmation
                | UnprotectedReason::Placing
                | UnprotectedReason::BalanceUnread,
            ) => Some((WaitReason::Placing, stop)),
            _ => None,
        }
    }

    /// A side already waiting that no whole, current position list shows or clears: its wait stands, and only what is
    /// known of its stop is read again.
    #[allow(clippy::too_many_arguments)]
    pub fn kept_wait(
        &self,
        state: &AutoStopState,
        account: &str,
        k: &str,
        view: &StoreView<'_>,
        symbol: &str,
        side: PositionSide,
        (reason, stop): (WaitReason, WaitStop),
        sending: bool,
        now: f64,
    ) -> Option<(WaitReason, WaitStop)> {
        let off = view.market.is_some()
            && !state.auto_stop_active(account, view.market, view.exchange_name);
        if off || state.is_auto_stop_excluded(account, symbol, side) {
            return None;
        }
        let shown = wait_stop(state, account, view, symbol, side);
        if shown != WaitStop::Resting && (sending || self.sent_stop_open(k, now)) {
            return Some((WaitReason::StopNotShown, WaitStop::NotSeen));
        }
        let reason = match reason {
            WaitReason::StopNotShown => WaitReason::ListOutOfDate, // that stop's outcome is no longer open
            other => other,
        };
        let stop = match (shown, stop) {
            (WaitStop::Resting | WaitStop::Unproven, _) => shown,
            (_, WaitStop::Resting) => WaitStop::Unproven,
            (WaitStop::NotSeen, WaitStop::None) => WaitStop::NotSeen,
            (_, known) => known,
        };
        Some((reason, stop))
    }

    /// When each stop sent for the side and not seen since went out.
    fn sent_stops(&self, k: &str) -> impl Iterator<Item = f64> {
        let prefix = side_entry(k, "");
        let replacements = self.unseen_replacements.iter();
        let replacements = replacements.filter(move |(key, _)| key.starts_with(&prefix));
        (self
            .unseen_stops
            .get(k)
            .map(|sent| sent.sent_at)
            .into_iter())
        .chain(replacements.map(|(_, sent)| sent.sent_at))
    }

    /// Whether a stop sent for the side may still show. Bounded whatever the lists' state: one that never landed
    /// must not hide for a whole outage that the side has no stop.
    fn sent_stop_open(&self, k: &str, now: f64) -> bool {
        self.whole_pending(k, now)
            || (self.sent_stops(k)).any(|sent_at| now - sent_at < UNSEEN_STOP_READ_MS)
    }

    fn record_window_end(&mut self, k: &str, end: WindowEnd, now: f64) {
        self.telemetry.protected(k, end, now, &mut self.events);
    }

    fn record_retry(&mut self, k: &str, action: WriteAction, delay: f64, now: f64) {
        if let Some(side) = self.telemetry.side_of(k).cloned() {
            self.telemetry
                .retry(k, &side, action, delay, now, &mut self.events);
        }
    }

    /// The venue answered the amend of stop `old` on side `k` with the orders in its place (`ids`):
    /// recorded as neither a stop gone nor one taken over (TEAL-1036). A stop `old` itself replaced, whose cancel is
    /// still owed, is from now on replaced by `ids`.
    pub fn note_stop_replaced(&mut self, k: &str, old: &str, ids: Vec<String>, now: f64) {
        let prefix = side_entry(k, "");
        for (key, replaced_by) in &mut self.replacement_ids {
            let Some(at) = replaced_by.iter().position(|id| id == old) else {
                continue;
            };
            if !key.starts_with(&prefix) {
                continue;
            }
            replaced_by.splice(at..=at, ids.iter().cloned());
            if let Some((_, owed)) = self.unneeded.iter_mut().find(|(other, _)| other == key) {
                owed.unlisted_until = Some(now + WHOLE_PENDING_MS);
            }
        }
        self.telemetry.stop_replaced(k, old, ids);
    }

    /// The new stops (`ids`) of an amend were accepted, but not the cancel of `old` (KuCoin, TEAL-1543): `old` is never
    /// moved, which would place one more, and is cancelled if a list still shows it after the wait every write has.
    pub fn note_old_stop_unconfirmed(&mut self, k: &str, old: &str, ids: Vec<String>, now: f64) {
        let key = side_entry(k, old);
        self.replacement_ids.insert(key.clone(), ids);
        let sent = Unneeded {
            delay: MOVE_RETRY_MS / 2.0,
            retry_at: now + WHOLE_PENDING_MS,
            unlisted_until: Some(now + WHOLE_PENDING_MS),
            ..Unneeded::default()
        };
        self.set_unneeded(&key, sent);
    }

    /// TEAL-631: records each unprotected window open `UNPROTECTED_REPORT_AFTER_MS` as overdue,
    /// once per window. The host calls it from its own timer ([`Self::next_unprotected_overdue`]).
    pub fn check_unprotected(&mut self, now: f64) {
        self.telemetry.overdue(now, &mut self.events);
    }

    /// When the next open window becomes overdue.
    pub fn next_unprotected_overdue(&self) -> Option<f64> {
        self.telemetry.next_overdue_at()
    }

    /// TS endAutoStopWindows: `account`'s open windows end, as when the host stops maintaining it
    /// (`Inactive`) or another writer takes it over (`HandedOver`).
    pub fn end_unprotected_windows(&mut self, account: &str, end: WindowEnd, now: f64) {
        // its moves start over when it maintains again
        self.forget_move_retries_of(account);
        let of_account = |k: &&String| k.split('\u{0}').nth(1) == Some(account);
        let past: Vec<String> = self
            .past_max_loss
            .keys()
            .filter(of_account)
            .cloned()
            .collect();
        for k in past {
            self.forget_past_max_loss(&k);
        }
        self.bare_on_stale_list.retain(|k| !of_account(&k));
        self.telemetry
            .end_windows(account, end, None, now, &mut self.events);
    }

    /// TS recordAutoStopGateRefusal: a refusal the host's gate made on an auto stop loss side,
    /// carrying the gate's `decision` (else the side's last), its open window and last venue error.
    pub fn record_gate_refusal(
        &mut self,
        k: &str,
        exchange: &str,
        message: &str,
        decision: Option<AutoStopDecision>,
        now: f64,
    ) {
        if let Some(side) = AutoStopWhere::of_key(k, exchange) {
            self.telemetry
                .gate_refusal(k, &side, message, decision, now, &mut self.events);
        }
    }

    /// TS: holdLoosening. An opening's tighten holds every pass's loosening for 15 s.
    pub fn hold_loosening(&mut self, k: &str, now: f64) {
        self.no_loosen_until
            .insert(k.to_owned(), now + LOOSEN_HOLD_MS);
    }

    /// TS: looseningHeld.
    pub fn loosening_held(&self, k: &str, now: f64) -> bool {
        self.no_loosen_until.get(k).copied().unwrap_or(0.0) > now
    }

    /// TS: forgetLearnedBand.
    fn forget_learned_band(
        &mut self,
        state: &mut AutoStopState,
        k: &str,
        account: &str,
        symbol: &str,
        side: PositionSide,
    ) {
        state.forget_learned_auto_stop_band(account, symbol, side);
        self.refused_prices.remove(k);
        self.last_sent_price.remove(k);
    }

    /// TS: heldRefusal. The refusal of `price` still holding it back, if any.
    fn held_refusal(&self, k: &str, price: f64, market: &Market, now: f64) -> Option<RefusedPrice> {
        self.refused_prices
            .get(k)?
            .iter()
            .find(|r| r.until > now && same_price(Some(r.price), price, market))
            .cloned()
    }

    /// TS learnBandFromRefusal's first half: hold the price this pass last sent back for its
    /// backoff, doubled per refusal, and look again when it ends. Returns that price.
    fn hold_refused_price(
        &mut self,
        k: &str,
        message: &str,
        of_placement: bool,
        market: &Market,
        now: f64,
    ) -> Option<f64> {
        let price = self.last_sent_price.get(k).copied()?;
        let kept = self.refused_prices.entry(k.to_owned()).or_default();
        let same = |r: &RefusedPrice| same_price(Some(r.price), price, market);
        let last = kept.iter().find(|r| same(r)).map(|r| r.hold_ms);
        let hold_ms = math_min(
            last.unwrap_or(WHOLE_PENDING_MS / 2.0) * 2.0,
            FIRST_STOP_MAX_BACKOFF_MS,
        );
        kept.retain(|r| !same(r));
        kept.push(RefusedPrice {
            price,
            reason: message.to_owned(),
            of_placement,
            hold_ms,
            until: now + hold_ms,
        });
        let excess = kept.len().saturating_sub(REFUSED_PRICES_KEPT);
        kept.drain(..excess);
        // an amend refusal arms no backoff of its own: look again when the hold ends, frame or not
        self.recheck_after(k, hold_ms);
        Some(price)
    }

    /// TS: noteOwnWrite. This session is about to write a loss stop at `price` on the side.
    pub fn note_own_write(&mut self, k: &str, price: f64, now: f64) {
        self.last_sent_price.insert(k.to_owned(), price);
        let writes = self.own_writes.entry(k.to_owned()).or_default();
        writes.retain(|w| w.until > now);
        writes.push(OwnWrite {
            price,
            until: now + OWN_WRITE_MS,
        });
    }

    /// TS: isOwnWrite.
    pub fn is_own_write(&self, k: &str, trigger: f64, now: f64) -> bool {
        self.own_writes.get(k).is_some_and(|writes| {
            writes
                .iter()
                .any(|w| w.until > now && (w.price - trigger).abs() <= w.price.abs() * 1e-9)
        })
    }

    /// TS: observeSideTrigger. A loss stop seen moving closer to the market, by whoever, holds
    /// loosening; a stop of ours another session moved is noted for a record read.
    #[allow(clippy::too_many_arguments)] // the TS function's own parameters
    pub fn observe_side_trigger(
        &mut self,
        state: &mut AutoStopState,
        k: &str,
        account: &str,
        side: PositionSide,
        stops: &[Rc<Order>],
        orders: &[Rc<Order>],
        exchange_name: &str,
        now: f64,
    ) {
        let mut seen = BTreeMap::new();
        let mut attached = BTreeSet::new();
        let before = self.seen_trigger.get(k);
        for stop in stops {
            let Some(trigger) = stop_trigger_of(stop) else {
                continue;
            };
            seen.insert(stop.id.clone(), trigger);
            if state.is_resting_entry_stop(stop, orders, account) {
                attached.insert(stop.id.clone());
            }
            let was = before.and_then(|before| before.get(&stop.id)).copied();
            if let Some(was) = was
                && (trigger - was).abs() > was.abs() * 1e-9
                && !self.is_own_write(k, trigger, now)
            {
                state.note_auto_stop_moved_by_other(stop, account, exchange_name, now);
            }
        }
        if seen.is_empty() {
            return;
        }
        let closer = |a: f64, b: f64| match side {
            PositionSide::Long => a > b,
            PositionSide::Short => a < b,
        };
        if let Some(before) = before.filter(|before| !before.is_empty()) {
            let farthest = match side {
                PositionSide::Long => math_min_of(before.values().copied()),
                PositionSide::Short => math_max_of(before.values().copied()),
            };
            let tightened = seen.iter().any(|(id, trigger)| {
                if self.is_own_write(k, *trigger, now) {
                    return false;
                }
                match before.get(id) {
                    None => !attached.contains(id) && closer(*trigger, farthest),
                    Some(was) => closer(*trigger, *was),
                }
            });
            if tightened {
                self.tighten_seen_at.insert(k.to_owned(), now);
            }
        } else if gathers_own_stops(exchange_name) {
            // two whole stops at a first look: the host before this one may have just placed the nearer (TEAL-1441)
            let whole: Vec<f64> = stops
                .iter()
                .filter(|o| is_full_stop(o) && !attached.contains(&o.id))
                .filter_map(|o| stop_trigger_of(o))
                .collect();
            if whole
                .iter()
                .any(|at| whole.iter().any(|other| closer(*at, *other)))
            {
                self.tighten_seen_at.insert(k.to_owned(), now);
            }
        }
        self.seen_trigger.insert(k.to_owned(), seen);
    }

    /// TS: forgetSideTrigger.
    pub fn forget_side_trigger(&mut self, k: &str) {
        self.seen_trigger.remove(k);
        self.tighten_seen_at.remove(k);
        self.own_writes.remove(k);
    }

    /// TS: tightenSeenHoldLeft. Ms a seen tighten still holds loosening.
    pub fn tighten_seen_hold_left(&self, k: &str, now: f64) -> f64 {
        math_max(
            0.0,
            self.tighten_seen_at.get(k).copied().unwrap_or(0.0) + LOOSEN_HOLD_MS - now,
        )
    }

    /// The side has a stop, or none to keep: its backoff ends, and any read it waited on.
    fn clear_first_stop(&mut self, m: &str) {
        self.first_stop_reads.remove(m);
        self.first_stop_refusals.remove(m);
    }

    pub fn has_blofin_stop_slot_hold(&self) -> bool {
        !self.blofin_stop_slot_holds.is_empty()
    }

    fn forget_blofin_stop_slot(&mut self, m: &str) {
        self.blofin_stop_slot_holds.remove(m);
        self.blofin_stop_slot_retries.remove(m);
    }

    /// TS: noteSlotPosition. A trade closed and reopened between two views is never seen flat, and must not wait out
    /// the last one's refusal (TEAL-1063). An entry that moved on a position that did not grow is a new trade, and
    /// forgets the slot 10 s after the refusal. One that grew may be an add, so its backoff only ends then. Never
    /// sooner: entries can move without end.
    fn note_blofin_position(
        &mut self,
        m: &str,
        view: StoreView<'_>,
        symbol: &str,
        side: PositionSide,
        now: f64,
    ) {
        let Some(retry) = self.blofin_stop_slot_retries.get_mut(m) else {
            return;
        };
        let Some(seen) = seen_position(view, symbol, side) else {
            return;
        };
        let last = retry.position.unwrap_or(seen);
        let grew = last.has_grown_to(&seen);
        let reopened = last.reopened_as(&seen);
        let release_at = retry.refused_at + WHOLE_PENDING_MS;
        // a later refusal for another reason keeps its own backoff
        let of_slot = self
            .first_stop_refusals
            .get(m)
            .is_some_and(|refusal| refusal.retry_at == retry.retry_at);
        if reopened && release_at <= now {
            self.forget_blofin_stop_slot(m);
            if of_slot {
                self.first_stop_refusals.remove(m);
            }
            return;
        }
        // the old position is kept until then, so that the pass at `release_at` still sees the reopened one
        retry.position = Some(if reopened { last } else { seen });
        if !(grew || reopened) || retry.retry_at <= release_at {
            return;
        }
        retry.retry_at = release_at;
        if of_slot && let Some(refusal) = self.first_stop_refusals.get_mut(m) {
            refusal.retry_at = release_at;
        }
    }

    /// TS: stopSlotRetryLeft. Ms before a slot whose freeing was refuted is tried again, however free it looks.
    fn blofin_slot_refuted_for(&self, m: &str, now: f64) -> f64 {
        self.blofin_stop_slot_retries
            .get(m)
            .filter(|retry| retry.refuted)
            .map_or(0.0, |retry| math_max(0.0, retry.retry_at - now))
    }

    fn wait_for_blofin_stop_slot(
        &mut self,
        m: &str,
        view: StoreView<'_>,
        symbol: &str,
        side: PositionSide,
        now: f64,
    ) -> bool {
        let Some(hold) = self.blofin_stop_slot_holds.get_mut(m) else {
            return false;
        };
        let occupied = has_whole_position_tpsl(view, symbol, side);
        hold.seen_occupied |= occupied;
        // a copy: the refuted backoff below is read from `self`
        let hold = *hold;
        // only a loaded, live view shows the slot free, a dated cancellation included
        if occupied || !view.orders_loaded || view.orders_stale {
            return true;
        }
        let canceled = view.orders.iter().any(|order| {
            order.status == OrderStatus::Canceled
                && order.order_type == OrderType::StopLoss
                && !order.is_attached()
                && is_full_stop(order)
                && is_loss_stop_for(order, symbol, side)
                && order.last_update > hold.refused_at
        });
        // once a stop sent on "seen taken, then free" was refused, a view that keeps dropping the order is not
        // believed: only a cancellation skips the backoff then (TEAL-995), or a reconnect that ended the
        // refusal's own (TS stopSlotHeld's `backingOff`, TEAL-1060)
        let backing_off = self
            .first_stop_refusals
            .get(m)
            .is_some_and(|refusal| refusal.retry_at > now);
        let refuted_left = if backing_off {
            self.blofin_slot_refuted_for(m, now)
        } else {
            0.0
        };
        if !canceled && refuted_left > 0.0 {
            return true;
        }
        // the slot was seen taken then free, or its stop cancelled: retry at once. The refusal stays until a stop
        // is placed, so its warning stays up and its backoff keeps growing
        if hold.seen_occupied || canceled {
            self.blofin_stop_slot_holds.remove(m);
            if let Some(refusal) = self.first_stop_refusals.get_mut(m) {
                refusal.retry_at = 0.0;
            }
            return false;
        }
        // a relist that lists no blocker explains nothing: it releases only once the backoff ran out (TEAL-995)
        let relisted = view
            .account_orders_read_at
            .is_some_and(|sent| sent > hold.refused_at);
        let backed_off = self
            .first_stop_refusals
            .get(m)
            .is_none_or(|refusal| refusal.retry_at <= now);
        if relisted && backed_off {
            self.blofin_stop_slot_holds.remove(m);
            return false;
        }
        true
    }

    fn replace_backoff(
        &mut self,
        k: &str,
        m: &str,
        first: f64,
        max: f64,
        message: Param,
        now: f64,
    ) {
        let last = self.replace_retry.get(m).map(|retry| retry.delay);
        let delay = math_min(last.unwrap_or(first / 2.0) * 2.0, max);
        self.replace_retry.insert(
            m.to_owned(),
            ReplaceRetry {
                delay,
                retry_at: now + delay,
                wanted: true,
                of_resize: false,
                message,
            },
        );
        self.recheck_after(k, delay);
    }

    /// TS: replacementHeld. Whether a replacement waits out its backoff; asked only where one is wanted.
    fn replacement_held(&mut self, k: &str, m: &str, now: f64) -> bool {
        let Some(retry) = self.replace_retry.get_mut(m) else {
            return false;
        };
        retry.wanted = true;
        let left = retry.retry_at - now;
        if left > 0.0 {
            self.recheck_after(k, left);
        }
        left > 0.0
    }

    fn back_off_leftovers(&mut self, k: &str, now: f64) {
        let delay = next_retry_delay(self.leftover_retry.get(k).map(|(delay, _)| *delay));
        self.leftover_retry
            .insert(k.to_owned(), (delay, now + delay));
        self.record_retry(k, WriteAction::Cancel, delay, now);
        self.recheck_after(k, delay);
    }

    fn forget_leftovers(&mut self, k: &str) {
        self.leftover_seen.remove(k);
        self.leftover_retry.remove(k);
    }

    fn forget_consolidation(&mut self, m: &str) {
        self.consolidate_retry.remove(m);
        self.consolidate_seen.remove(m);
        self.surplus_reads.remove(m);
    }

    /// TS: surplusRead. Whether a surplus stop may be cancelled on the order list as it stands. `Proven` too where the
    /// engine can prove no read of the symbol, or the host asks for none: there the pass's own checks decide. `Failed`:
    /// no read came, so nothing is cancelled and the caller waits longer each time.
    fn surplus_read(
        &mut self,
        k: &str,
        m: &str,
        symbol: &str,
        picture: &str,
        view: &StoreView<'_>,
        now: f64,
    ) -> SurplusReadStanding {
        if !self.reads_first {
            return SurplusReadStanding::Proven;
        }
        let held = self.surplus_reads.remove(m);
        let mut held = held
            .filter(|held| held.picture == picture)
            .unwrap_or_else(|| {
                self.last_read += 1;
                SurplusRead {
                    picture: picture.to_owned(),
                    read: self.last_read,
                    since: now,
                    ask_again_at: now,
                }
            });
        let age = now - held.since;
        match (view.orders_read)(held.read) {
            OrdersRead::Unprovable => return SurplusReadStanding::Proven,
            OrdersRead::Covers if (0.0..=SURPLUS_PROOF_MAX_AGE_MS).contains(&age) => {
                return SurplusReadStanding::Proven;
            }
            _ => {}
        }
        if !(0.0..FIRST_STOP_READ_WAIT_MS).contains(&age) {
            return SurplusReadStanding::Failed;
        }
        if now >= held.ask_again_at {
            held.ask_again_at = now + FIRST_STOP_REASK_MS;
            self.events.push(Event::ReadOrders {
                symbol: symbol.to_owned(),
                read: held.read,
            });
        }
        self.surplus_reads.insert(m.to_owned(), held);
        self.recheck_after(k, FIRST_STOP_LOOK_MS);
        SurplusReadStanding::Waiting
    }

    /// A refused consolidation write, or a read it needs that never came, waits twice as long each time.
    fn back_off_consolidation(&mut self, k: &str, m: &str, action: WriteAction, now: f64) {
        let last = self.consolidate_retry.get(m).map(|retry| retry.delay);
        let delay = math_min(
            last.unwrap_or(CONSOLIDATE_RETRY_MS / 2.0) * 2.0,
            FIRST_STOP_MAX_BACKOFF_MS,
        );
        let retry_at = now + delay;
        self.consolidate_retry.insert(
            m.to_owned(),
            Backoff {
                delay,
                retry_at,
                offline: false,
                said: None,
            },
        );
        self.recheck_after(k, delay);
        self.record_retry(k, action, delay, now);
    }

    /// TS: holdForFrame. `?` stands for a send the venue answered without an id.
    fn hold_for_frame(&mut self, k: &str, ids: &[String], now: f64) {
        self.whole_pending_until
            .insert(k.to_owned(), now + WHOLE_PENDING_MS);
        let awaiting = self.awaiting_frame.entry(k.to_owned()).or_default();
        if ids.is_empty() {
            awaiting.insert("?".to_owned());
        } else {
            awaiting.extend(ids.iter().cloned());
        }
        self.recheck_after(k, WHOLE_PENDING_MS);
    }

    /// A stop sent for an entry, or for an entry about to go, is waited for on a flat side too.
    fn note_sent_for_position(&mut self, k: &str, for_position: bool) {
        if for_position {
            self.sent_for_position.insert(k.to_owned());
        } else {
            self.sent_for_position.remove(k);
        }
    }

    /// TS: endClosedWaits (TEAL-1011). What a side waits for goes with the position it was sent for: once that is proven
    /// closed, the next one's first stop waits neither for a stop never listed nor for BloFin's refusal, as its slot
    /// went with the position.
    fn end_closed_waits(&mut self, account: &str, is_closed: &dyn Fn(&str, PositionSide) -> bool) {
        // `skip` 1 for a lifetime's key
        let closed = |key: &str, skip: usize| {
            let parts: Vec<&str> = key.split('\u{0}').skip(skip).collect();
            let side = match parts.get(3) {
                Some(&"short") => PositionSide::Short,
                _ => PositionSide::Long,
            };
            parts.get(1) == Some(&account)
                && parts.get(2).is_some_and(|symbol| is_closed(symbol, side))
        };
        let sent = self.sent_for_position.iter().filter(|k| closed(k, 0));
        for k in sent.cloned().collect::<Vec<_>>() {
            self.sent_for_position.remove(&k);
            self.whole_pending_until.remove(&k);
            self.unseen_stops.remove(&k);
            self.moving_stops.remove(&k);
            self.stop_awaiting_frame.remove(&k);
            self.awaiting_frame.remove(&k);
        }
        let refused = self.blofin_stop_slot_holds.keys().filter(|m| closed(m, 1));
        for m in refused.cloned().collect::<Vec<_>>() {
            self.forget_blofin_stop_slot(&m);
            self.clear_first_stop(&m);
        }
        // a sized stop ends the hold but not this backoff
        self.blofin_stop_slot_retries.retain(|m, _| !closed(m, 1));
        // whatever opens there next is a new trade, and no read is wanted for the last one
        self.trades_seen.retain(|k, _| !closed(k, 0));
        self.sent_whole.retain(|k, _| !closed(k, 0));
        self.wanted_reads.retain(|k, _| !closed(k, 0));
    }

    /// TS placeSideStop after its send, for a pass and for a tighten's first stop alike: a refusal backs off, an
    /// unknown outcome waits for a frame rather than sending a second, a placement is recorded as auto stop
    /// loss's and held until a frame shows it. `m` is the side's key (`keys`).
    #[allow(clippy::too_many_arguments)]
    pub fn side_stop_answered(
        &mut self,
        state: &mut AutoStopState,
        view: StoreView<'_>,
        (account, symbol, side): (&str, &str, PositionSide),
        m: &str,
        sent: SentSideStop,
        result: &SendResult,
        now: f64,
    ) -> SideStopAnswer {
        let k = m.split_once('\u{0}').map_or(m, |(_, k)| k);
        let venue = view.exchange_name;
        let beside = self
            .stop_awaiting_frame
            .get(k)
            .filter(|_| self.whole_pending(k, now));
        let sends = beside.map_or(0, |sent| sent.sends) + 1;
        let SentSideStop {
            before,
            price,
            amount,
            whole_tpsl_visible,
            part,
        } = sent;
        let SendResult::Failed {
            message,
            may_have_taken_effect,
            fields,
        } = result
        else {
            let ids: Vec<String> = match result {
                SendResult::Done { ids } => ids.iter().map(|id| stop_row_id(venue, id)).collect(),
                _ => Vec::new(),
            };
            if part {
                self.part_refusals.remove(m);
            } else {
                self.clear_first_stop(m);
                self.blofin_stop_slot_holds.remove(m);
            }
            // a sized stop leaves the slot as it was: only a whole one ends its backoff
            if amount == 0.0 {
                self.forget_blofin_stop_slot(m);
                if (self.arrivals_by_id || venue == "kucoin") && !ids.is_empty() {
                    self.sent_whole.insert(k.to_owned(), (ids.clone(), now));
                }
            }
            for id in &ids {
                state.remember_own_auto_stop_on(id, account, symbol, side, now);
            }
            self.hold_for_frame(k, &ids, now);
            self.note_unseen_stop(k, &ids, now);
            self.stop_awaiting_frame.insert(
                k.to_owned(),
                SentStop {
                    before,
                    price,
                    size: amount,
                    required_ids: pairs_by_replacement(venue).then_some(ids),
                    sends,
                },
            );
            return SideStopAnswer::Placed;
        };
        if *may_have_taken_effect {
            self.hold_for_frame(k, &[], now);
            self.note_unseen_stop(k, &[], now);
            self.stop_awaiting_frame.insert(
                k.to_owned(),
                SentStop {
                    before,
                    price,
                    size: amount,
                    required_ids: pairs_by_replacement(venue).then(Vec::new),
                    sends,
                },
            );
        } else {
            let offline = !self.connection(account).connected;
            // BloFin's 102114: the side's whole TP/SL slot is taken, so wait for it to free
            let of_slot = venue == "blofin"
                && amount == 0.0
                && fields.venue_code.as_deref() == Some("102114");
            let slot_retry = self
                .blofin_stop_slot_retries
                .get(m)
                .copied()
                .filter(|_| of_slot);
            let refusals = if part {
                &self.part_refusals
            } else {
                &self.first_stop_refusals
            };
            let last_delay = refusals
                .get(m)
                .map(|refusal| refusal.delay)
                .or(slot_retry.map(|retry| retry.delay))
                .unwrap_or(WHOLE_PENDING_MS / 2.0);
            let delay = math_min(last_delay * 2.0, FIRST_STOP_MAX_BACKOFF_MS);
            if of_slot {
                self.blofin_stop_slot_retries.insert(
                    m.to_owned(),
                    BlofinStopSlotRetry {
                        delay,
                        retry_at: now + delay,
                        refuted: slot_retry
                            .is_some_and(|retry| retry.refuted || retry.retry_at > now),
                        refused_at: now,
                        position: seen_position(view, symbol, side),
                    },
                );
                self.blofin_stop_slot_holds.insert(
                    m.to_owned(),
                    BlofinStopSlotHold {
                        refused_at: now,
                        seen_occupied: whole_tpsl_visible
                            || has_whole_position_tpsl(view, symbol, side),
                    },
                );
                self.want_orders(k, Some(now));
                self.ask_wanted_orders(k, symbol, &view, now);
            }
            let refusals = if part {
                &mut self.part_refusals
            } else {
                &mut self.first_stop_refusals
            };
            refusals.insert(
                m.to_owned(),
                Backoff {
                    delay,
                    retry_at: now + delay,
                    offline,
                    said: None,
                },
            );
            self.recheck_after(k, delay);
            self.record_retry(k, WriteAction::Place, delay, now);
        }
        SideStopAnswer::Refused {
            reason: Param::Text(message.clone()),
            may_rest: *may_have_taken_effect,
        }
    }

    fn whole_pending(&self, k: &str, now: f64) -> bool {
        self.whole_pending_until.get(k).copied().unwrap_or(0.0) > now
    }

    /// TS: lostStopLeft. How long the side still waits for a whole stop just placed that the order list showed and lost
    /// again, where no read can prove it gone (KuCoin, TEAL-1543). Not for one the list shows ended, nor one cancelled
    /// here. Only a host whose stops arrive by id is asked about the read: the others keep KuCoin's alone.
    fn lost_stop_left(&self, k: &str, view: &StoreView<'_>, now: f64) -> f64 {
        let Some((ids, sent_at)) = self.sent_whole.get(k) else {
            return 0.0;
        };
        let accounted_for = |id: &String| {
            view.orders.iter().any(|o| o.id == *id)
                || self.consolidate_cancelled.contains(&side_entry(k, id))
        };
        let since = now - sent_at;
        // a clock set back does not hold it longer
        if !(0.0..WHOLE_PENDING_MS).contains(&since)
            || ids.iter().any(accounted_for)
            || (self.arrivals_by_id && (view.orders_read)(self.last_read) != OrdersRead::Unprovable)
        {
            return 0.0;
        }
        WHOLE_PENDING_MS - since
    }

    fn moving_stop_holds(&self, k: &str) -> bool {
        let moving = self.moving_stops.get(k);
        moving.is_some_and(|moving| moving.iter().any(|moving| moving.holds))
    }

    /// A host that may share a side with a trader who places stops of their own (the DELEGATED
    /// resident): a stop the store shows at the sent price is not taken as the one it sent. TS
    /// adopts it by price; here a sent stop arrives only by an id its answer returned, so a
    /// trader's stop at that price is never owned and moved.
    pub fn arriving_by_id() -> Self {
        MaintainerState {
            arrivals_by_id: true,
            ..MaintainerState::default()
        }
    }

    /// TS: noteConnection and retryOfflineRefusals. What was refused while `account`'s private
    /// connection was down is tried again at the next pass, with no delay built up, once it is back
    /// and the order list was read since. True when the host should run one. A host calls it whenever
    /// it looks at the account: the wait on an out-of-date list only knows the changes it is told of.
    pub fn note_connection(
        &mut self,
        account: &str,
        connection: Connection,
        orders_loaded: bool,
        orders_stale: bool,
        now: f64,
    ) -> bool {
        self.connections.insert(account.to_owned(), connection);
        self.stale_orders_waited(account, orders_stale, now);
        if !connection.connected || !orders_loaded || orders_stale {
            return false;
        }
        let mut retry = false;
        for (m, refusal) in self
            .first_stop_refusals
            .iter_mut()
            .chain(&mut self.part_refusals)
        {
            if refusal.offline && m.split('\u{0}').nth(2) == Some(account) {
                *refusal = Backoff {
                    delay: WHOLE_PENDING_MS / 2.0,
                    retry_at: 0.0,
                    offline: false,
                    said: refusal.said.take(),
                };
                retry = true;
            }
        }
        retry
    }

    /// Where the venue's acceptance of the new stop is enough to cancel the old one: on Coinbase a
    /// second stop may open a position (TEAL-1074). Never on a host that shares its side with others.
    fn cancels_once_accepted(&self, exchange_name: &str) -> bool {
        cannot_amend_stops(exchange_name) && !self.arrivals_by_id
    }

    /// TS replaceStop's `noteSent`.
    fn note_replacement_sent(
        &mut self,
        pending_key: String,
        sent: ReplacementSend,
        before: BTreeSet<String>,
        accepted: bool,
        now: f64,
    ) {
        let unseen = self
            .unseen_replacements
            .entry(pending_key)
            .or_insert(UnseenReplacement {
                sends: Vec::new(),
                before,
                accepted: false,
                sent_at: now,
                looked_again: false,
                missed: false,
            });
        unseen.sends.push(sent);
        unseen.accepted |= accepted;
        unseen.sent_at = now;
        (unseen.looked_again, unseen.missed) = (false, false);
    }

    /// The order `id` on venue key `k` filled. True where it replaced a stop that still rests: nothing it
    /// protected is left for that one, which would open a position where reduce-only is not enforced, so the
    /// next pass cancels it before anything else.
    pub fn note_replacement_filled(&mut self, k: &str, id: &str) -> bool {
        let prefix = format!("{k}:");
        let outlived = self
            .replaced_by
            .iter()
            .filter(|(key, ids)| key.starts_with(&prefix) && ids.contains(id));
        let outlived: Vec<String> = outlived.map(|(key, _)| key.clone()).collect();
        for key in &outlived {
            let first = (MOVE_RETRY_MS / 2.0, 0.0);
            self.outlived.entry(key.clone()).or_insert(first);
        }
        // it will not be listed, so what the side holds now does not wait for it to be
        if let Some(awaiting) = self.awaiting_frame.get_mut(k)
            && awaiting.remove(id)
            && awaiting.is_empty()
        {
            self.whole_pending_until.remove(k);
        }
        !outlived.is_empty()
    }

    /// TS `rerun.add(k)`: the side is planned again once this pass ends.
    fn pass_again(&mut self, k: &str) {
        self.events.push(Event::PassAgain { k: k.to_owned() });
    }

    /// TS placeSideStop's `unseenStops.set`. A host whose stops arrive by id has its own hold.
    fn note_unseen_stop(&mut self, k: &str, ids: &[String], now: f64) {
        if !self.arrivals_by_id {
            let (ids, sent_at) = (ids.to_vec(), now);
            self.unseen_stops
                .insert(k.to_owned(), UnseenStop { ids, sent_at });
        }
    }

    /// TEAL-1002: a first stop waits, at most a bounded time, for a causal read of the venue's
    /// orders asked for after the side was seen empty. A store can show another device's cancel
    /// before the stop that replaced it, which reads as no stop.
    pub fn reading_before_first_stop(self) -> Self {
        MaintainerState {
            reads_first: true,
            ..self
        }
    }

    /// Whether a side waits on an orders read or wants one, so a cover landing should run its pass.
    pub fn awaits_orders_read(&self) -> bool {
        !self.first_stop_reads.is_empty()
            || !self.surplus_reads.is_empty()
            || self.takeover_reads().next().is_some()
            || self.wanted_reads.values().any(|wanted| !wanted.over)
    }

    /// Whether the side of `m` still waits on an orders read.
    pub fn first_stop_waits(&self, m: &str) -> bool {
        self.first_stop_reads.contains_key(m)
    }

    /// Whether a side still waits on this read or wants it.
    pub fn awaits_read(&self, read: u64) -> bool {
        self.first_stop_reads.values().any(|held| held.read == read)
            || self.surplus_reads.values().any(|held| held.read == read)
            || self.takeover_reads().any(|asked| asked == read)
            || self
                .wanted_reads
                .values()
                .any(|wanted| wanted.read == read && !wanted.over)
    }

    /// TS: noteActingChanged. Another writer may have placed a stop this store has not shown, so
    /// no read asked for before now proves a side empty.
    pub fn forget_orders_reads(&mut self) {
        self.first_stop_reads.clear();
        self.surplus_reads.clear();
    }

    /// TS: wantOrders, on a host that reads orders for this maintainer.
    fn want_orders(&mut self, k: &str, refused_at: Option<f64>) {
        if self.reads_first {
            self.last_read += 1;
            let wanted = WantedRead {
                read: self.last_read,
                refused_at,
                asks: 0,
                asked_at: f64::NEG_INFINITY,
                over: false,
            };
            self.wanted_reads.insert(k.to_owned(), wanted);
        }
    }

    /// TS: askWantedOrders, for one side. Asked again until a list read since shows; after the last ask the engine's own
    /// reads bring it.
    fn ask_wanted_orders(&mut self, k: &str, symbol: &str, view: &StoreView<'_>, now: f64) {
        let Some(wanted) = self.wanted_reads.get_mut(k) else {
            return;
        };
        let listed = match wanted.refused_at {
            Some(at) => view.account_orders_read_at.is_some_and(|read| read > at),
            None => !view.orders_stale,
        };
        if listed {
            self.wanted_reads.remove(k);
            return;
        }
        // a clock set back asks again rather than waiting it out
        let since = now - wanted.asked_at;
        let due = !(0.0..ORDERS_WANTED_RETRY_MS).contains(&since);
        wanted.over |= (view.orders_read)(wanted.read) != OrdersRead::Pending
            || (due && wanted.asks >= ORDERS_WANTED_ASKS);
        if wanted.over {
            return;
        }
        let mut left = ORDERS_WANTED_RETRY_MS - since;
        if due {
            left = ORDERS_WANTED_RETRY_MS;
            wanted.asks += 1;
            wanted.asked_at = now;
            self.events.push(Event::ReadOrders {
                symbol: symbol.to_owned(),
                read: wanted.read,
            });
        }
        self.recheck_after(k, left);
    }

    /// TS: noteNewTrades, for one side; a close is noted by the round ([`Self::end_closed_waits`]). Whether the
    /// position closed and opened again since the last look.
    fn note_new_trade(
        &mut self,
        k: &str,
        symbol: &str,
        side: PositionSide,
        view: &StoreView<'_>,
    ) -> bool {
        if !view.positions_loaded {
            return false;
        }
        let Some(seen) = seen_position(*view, symbol, side) else {
            return false;
        };
        let last = self.trades_seen.insert(k.to_owned(), seen);
        let reopened = last.is_some_and(|last| last.reopened_as(&seen));
        // an entry can move on every view (TEAL-1063): only a proven close starts the asks over
        if view.orders_stale
            && last.is_none_or(|last| last.reopened_as(&seen))
            && !self.wanted_reads.contains_key(k)
        {
            self.want_orders(k, None);
        }
        reopened
    }

    fn watch_first_stop(&mut self, since: f64, rewatched: bool, now: f64) -> FirstStopRead {
        self.last_read += 1;
        FirstStopRead {
            since,
            read: self.last_read,
            watch_from: now,
            asks: 0,
            ask_again_at: now,
            held_at: now,
            rewatched,
        }
    }

    /// TS: awaitOrdersRead. True while the side's first stop waits on a read. The rows and covers
    /// of one `view` are one store, and a later row change withdraws the cover (any symbol's, where
    /// the venue reads the whole account), so a cover standing here speaks for this pass's rows.
    fn awaits_first_stop_read(
        &mut self,
        k: &str,
        m: &str,
        symbol: &str,
        view: &StoreView<'_>,
        now: f64,
    ) -> bool {
        if !self.reads_first {
            return false;
        }
        // a clock set back counts as a break, so it cannot stretch the wait
        let past = |at: f64, ms: f64| now < at || now - at >= ms;
        let mut held = match self.first_stop_reads.remove(m) {
            None => self.watch_first_stop(now, false, now),
            Some(held) if now >= held.held_at && now - held.held_at <= FIRST_STOP_GAP_MS => held,
            Some(held) if held.rewatched && past(held.since, FIRST_STOP_READ_WAIT_MS) => {
                return self.place_unproven(m, symbol, held.read, true);
            }
            // unwatched in between: a stop may have been placed since that read
            Some(held) => self.watch_first_stop(held.since, true, now),
        };
        match (view.orders_read)(held.read) {
            OrdersRead::Covers => {
                return false;
            }
            OrdersRead::Unprovable => {
                return self.place_unproven(m, symbol, held.read, false);
            }
            OrdersRead::Pending => {}
        }
        if past(held.watch_from, FIRST_STOP_READ_WAIT_MS) {
            return self.place_unproven(m, symbol, held.read, true);
        }
        if now >= held.ask_again_at {
            held.ask_again_at = now + FIRST_STOP_REASK_MS * f64::from(1u32 << held.asks.min(8));
            held.asks += 1;
            self.events.push(Event::ReadOrders {
                symbol: symbol.to_owned(),
                read: held.read,
            });
        }
        held.held_at = now;
        // the recheck adds 100 ms, so the last look lands just past the bound
        let left = held.watch_from + FIRST_STOP_READ_WAIT_MS - now;
        self.first_stop_reads.insert(m.to_owned(), held);
        self.recheck_after(k, math_min(FIRST_STOP_LOOK_MS, left));
        true
    }

    /// The wait on a read is over with no cover: the first stop is placed all the same.
    fn place_unproven(&mut self, m: &str, symbol: &str, read: u64, waited: bool) -> bool {
        self.events.push(Event::FirstStopUnproven {
            m: m.to_owned(),
            symbol: symbol.to_owned(),
            read,
            waited,
        });
        false
    }

    /// TS: settleFrameWaits. Drops the waits the store already answers; true while a side stop is
    /// still on its way to a frame.
    #[allow(clippy::too_many_arguments)]
    pub fn settle_frame_waits(
        &mut self,
        state: &mut AutoStopState,
        account: &str,
        k: &str,
        symbol: &str,
        side: PositionSide,
        market: &Market,
        view: &StoreView<'_>,
        full_only: bool,
        now: f64,
    ) -> bool {
        let mut in_store: BTreeSet<&str> = view.orders.iter().map(|o| o.id.as_str()).collect();
        if self.arrivals_by_id {
            // Hyperliquid answers a whole stop with its client id, never its row's id (TEAL-1124)
            let client_ids = view.orders.iter().map(|o| o.client_order_id.as_deref());
            in_store.extend(client_ids.flatten().filter(|id| !id.is_empty()));
        }
        let mut own_shown = false;
        if let Some(awaiting) = self.awaiting_frame.get_mut(k) {
            awaiting.retain(|id| {
                let shown = in_store.contains(id.as_str());
                own_shown |= shown;
                !shown
            });
        }
        if self.arrivals_by_id {
            // its ids were remembered as own when its answer returned them
            if own_shown
                && self.stop_awaiting_frame.remove(k).is_some()
                && !has_side_entry(self.unseen_replacements.keys(), k)
                && let Some(awaiting) = self.awaiting_frame.get_mut(k)
            {
                awaiting.remove("?");
            }
            if !self.whole_pending(k, now) {
                self.stop_awaiting_frame.remove(k);
            }
            return self.stop_awaiting_frame.contains_key(k);
        }
        let arrived = self.stop_awaiting_frame.get(k).and_then(|sent| {
            view.orders
                .iter()
                .find(|o| {
                    !state.is_resting_entry_stop(o, view.orders, account)
                        && is_loss_stop_for(o, symbol, side)
                        && is_working(o)
                        && sent
                            .required_ids
                            .as_ref()
                            .is_none_or(|ids| ids.contains(&o.id))
                        && same_price(stop_trigger_of(o), sent.price, market)
                        && !sent.before.contains(&o.id)
                        && if sent.size == 0.0 {
                            !full_only || is_full_stop(o)
                        } else {
                            (view.remaining_of(o) - sent.size).abs()
                                <= 1e-9 * math_max(1.0, sent.size)
                        }
                })
                .cloned()
        });
        if self.unseen_stops.get(k).is_some_and(|unseen| {
            arrived.is_some()
                || unseen.ids.iter().any(|id| in_store.contains(id.as_str()))
                || now - unseen.sent_at >= UNSEEN_STOP_READ_MS
        }) {
            self.unseen_stops.remove(k);
        }
        if let Some(arrived) = arrived {
            state.remember_own_auto_stop(&arrived.id, account, now);
            self.stop_awaiting_frame.remove(k);
            if !has_side_entry(self.unseen_replacements.keys(), k)
                && let Some(awaiting) = self.awaiting_frame.get_mut(k)
            {
                awaiting.remove("?");
            }
        }
        let pending = self.whole_pending(k, now);
        // kept while still looked for: a row with no id and no tag is known as ours by this alone
        if !pending && !self.unseen_stops.contains_key(k) {
            self.stop_awaiting_frame.remove(k);
        }
        pending && self.stop_awaiting_frame.contains_key(k)
    }

    /// TS: consolidationExtras. Once the side's one stop covers the position, every other own
    /// standalone loss stop at its price or farther. A nearer one stays, except beside a kept Full
    /// stop at the auto price (`price`) or nearer on a `full_slot` venue (TEAL-692). Elsewhere a sized one goes too when
    /// it is nearer only from rounding, and only where a read can prove that the kept stop rests.
    #[allow(clippy::too_many_arguments)] // the TS signature
    fn consolidation_extras(
        &self,
        state: &AutoStopState,
        account: &str,
        view: &StoreView<'_>,
        k: &str,
        side: PositionSide,
        kept: &Order,
        plan: &SidePlan,
        price: f64,
        sized: f64,
        full_slot: bool,
        group: Option<&PartGroup>,
    ) -> Vec<Rc<Order>> {
        let Some(at) = stop_trigger_of(kept) else {
            return Vec::new();
        };
        let covered = group.map_or_else(|| view.remaining_of(kept), |group| group.covered);
        if !is_full_stop(kept) && !(sized > 0.0 && covered >= sized - 1e-9 * sized) {
            return Vec::new();
        }
        let half = tick_of(&plan.market) / 2.0 + 1e-12;
        let nearer = |trigger: f64| match side {
            PositionSide::Long => trigger > at + half,
            PositionSide::Short => trigger < at - half,
        };
        // never past the max loss: a Full stop still farther than the auto price keeps every nearer stop
        let within_max_loss = match side {
            PositionSide::Long => at >= price - half,
            PositionSide::Short => at <= price + half,
        };
        let nearer_goes = full_slot && is_full_stop(kept) && within_max_loss;
        // no order read can be proven on this host or symbol: `surplus_read` would let the cancel go without one
        let proves_read =
            self.reads_first && (view.orders_read)(self.last_read) != OrdersRead::Unprovable;
        let rounding =
            math_max(ROUNDING_TICKS * tick_of(&plan.market), ROUNDING_SHARE * at) * (1.0 + 1e-9);
        let nearer_from_rounding = |o: &Order, trigger: f64| {
            proves_read
                && !full_slot
                && within_max_loss
                && !is_full_stop(o)
                && (trigger - at).abs() <= rounding
        };
        plan.stops
            .iter()
            .filter(|o| {
                o.id != kept.id
                    && !group.is_some_and(|group| group.parts.iter().any(|part| part.id == o.id))
                    && !state.is_resting_entry_stop(o, view.orders, account)
                    && is_working(o)
                    && stop_trigger_of(o).is_some_and(|trigger| {
                        !nearer(trigger)
                            || (nearer_goes || nearer_from_rounding(o, trigger))
                                && !self.found_at_takeover(&o.id)
                    })
                    && !self.consolidate_cancelled.contains(&side_entry(k, &o.id))
            })
            .cloned()
            .collect()
    }

    /// TS: the account round `scheduleAutoStopMaintenance` runs before its passes: the symbols to
    /// visit (both sides each, in order), and the memory of sides no symbol holds any more forgotten.
    /// Symbols of [`Self::set_unread_symbols`] count as holding an order, so nothing of theirs is forgotten.
    /// Keys must be TS-shaped: `k` is `owner\0account\0symbol\0side`, `m` is `lifetime\0k`.
    /// `orders_loaded` is `store.loaded.orders === true`; `on_its_way` is [`opening_on_its_way`] on a
    /// symbol's live book.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_account_round(
        &mut self,
        state: &mut AutoStopState,
        account: &str,
        exchange_name: &str,
        orders: &[Rc<Order>],
        positions: &[HostPosition],
        positions_loaded: bool,
        positions_cover: &dyn Fn(&str) -> bool,
        orders_loaded: bool,
        orders_stale: bool,
        positions_stale: bool,
        on_its_way: &dyn Fn(&str, PositionSide) -> bool,
        now: f64,
    ) -> Vec<String> {
        let mut symbols: Vec<String> = Vec::new();
        let mut add = |symbol: &str| {
            if !symbols.iter().any(|held| held == symbol) {
                symbols.push(symbol.to_owned());
            }
        };
        for row in positions.iter().filter(|row| row.position.contracts != 0.0) {
            add(&row.position.symbol);
        }
        for order in orders.iter().filter(|o| is_working(o)) {
            add(&order.symbol);
        }
        for symbol in state.auto_stop_excluded_symbols(account) {
            add(&symbol);
        }
        for symbol in self.unread_symbols.get(account).into_iter().flatten() {
            add(symbol);
        }
        let held = |symbol: &str| symbols.iter().any(|held| held == symbol);
        let parts = |key: &str| key.split('\u{0}').map(str::to_owned).collect::<Vec<_>>();
        let gone = |key: &str, at: usize| {
            let parts = parts(key);
            parts.get(at).map(String::as_str) == Some(account)
                && parts.get(at + 1).is_some_and(|symbol| !held(symbol))
        };
        // an out-of-date list can miss an order on the symbol; past the wait it is all there is
        let orders_read = self.stale_orders_settled(account, orders_stale, now) && orders_loaded;
        let positions_current = positions_loaded && !positions_stale;
        // no position and no order there, and the list would show one
        let empty = |symbol: &str| !held(symbol) && positions_current && positions_cover(symbol);
        let ended = |key: &str, at: usize| {
            let parts = parts(key);
            parts.get(at).map(String::as_str) == Some(account)
                && parts.get(at + 1).is_some_and(|symbol| empty(symbol))
        };
        if positions_current {
            let sides = std::mem::take(&mut self.bare_on_stale_list);
            let (ours, others): (BTreeSet<String>, BTreeSet<String>) = sides
                .into_iter()
                .partition(|k| k.split('\u{0}').nth(1) == Some(account));
            self.bare_on_stale_list = others;
            for (k, side) in ours
                .iter()
                .filter_map(|k| Some((k, AutoStopWhere::of_key(k, exchange_name)?)))
            {
                self.log_positions_list(k, &side, LifecycleEvent::PositionsCurrent, now);
            }
        }
        // whatever the wait: only current lists prove a resting entry gone (TEAL-1099)
        if both_lists_current(
            orders_loaded,
            orders_stale,
            positions_loaded,
            positions_stale,
        ) {
            let live: BTreeSet<String> = symbols.iter().cloned().collect();
            state.forget_frozen_max_loss_beyond(account, &live, on_its_way);
        }
        // whatever the order list shows, and even an incomplete list: without the memory a side only stands aside
        if positions_loaded && !positions_stale {
            state.forget_ended_slot_stops(account, &|symbol, side| {
                positions
                    .iter()
                    .map(|row| &row.position)
                    .any(|p| p.symbol == symbol && p.side == side && p.contracts != 0.0)
            });
        }
        if orders_read {
            self.replaced_by.retain(|key, _| !gone(key, 1));
            self.outlived.retain(|key, _| !gone(key, 1));
        }
        // whatever the order list shows
        self.end_closed_waits(account, &|symbol, side| {
            listed_open(
                positions,
                positions_loaded,
                positions_cover(symbol),
                positions_stale,
                symbol,
                side,
            ) == Some(false)
        });
        if orders_read {
            self.blofin_stop_slot_retries.retain(|m, _| !ended(m, 2));
            self.unseen_stops.retain(|k, _| !ended(k, 1));
            self.moving_stops.retain(|k, _| !ended(k, 1));
            // a side seen open whose symbol now holds nothing: its trade ended
            let closed: Vec<String> = self
                .sides_seen_open
                .iter()
                .filter(|k| ended(k, 1))
                .cloned()
                .collect();
            for k in closed {
                self.sides_seen_open.remove(&k);
                let parts = parts(&k);
                let side = match parts.get(3).map(String::as_str) {
                    Some("short") => PositionSide::Short,
                    _ => PositionSide::Long,
                };
                state.forget_own_auto_stop_legs(account, exchange_name, &parts[2], side, now);
            }
        }
        // TEAL-971: a filled stop takes its position along, so no pass sees the side flat. Its trade's
        // band and refused prices are no part of the next one; a list still out of date proves nothing
        if orders_loaded && !orders_stale {
            state.forget_learned_bands_beyond(account, &|symbol| !empty(symbol));
            self.refused_prices.retain(|k, _| !ended(k, 1));
            self.last_sent_price.retain(|k, _| !ended(k, 1));
        }
        self.first_stop_reads.retain(|m, _| !gone(m, 2));
        self.first_stop_refusals.retain(|m, _| !gone(m, 2));
        self.part_refusals.retain(|m, _| !gone(m, 2));
        let consolidating: Vec<String> = self
            .consolidate_retry
            .keys()
            .chain(self.consolidate_seen.keys())
            .filter(|m| gone(m, 2))
            .cloned()
            .collect();
        for m in consolidating {
            self.forget_consolidation(&m);
        }
        self.near_liquidation_noticed.retain(|m| !gone(m, 2));
        let retried: Vec<String> = self
            .move_retries
            .keys()
            .filter(|k| gone(k, 1))
            .cloned()
            .collect();
        for k in retried {
            self.forget_move_retry(&k);
        }
        let past: Vec<String> = self
            .past_max_loss
            .keys()
            .filter(|k| gone(k, 1))
            .cloned()
            .collect();
        for k in past {
            if self.forget_past_max_loss(&k) {
                self.clear_warning_of_side(&k);
            }
        }
        self.part_filled_refusals.retain(|key, _| !gone(key, 1));
        let triggers: Vec<String> = self
            .seen_trigger
            .keys()
            .filter(|k| gone(k, 1))
            .cloned()
            .collect();
        for k in triggers {
            self.forget_side_trigger(&k);
        }
        // TEAL-631: a side no pass visits (nothing on its symbol) ends its window, once the store
        // can say so
        if orders_loaded {
            let kept = |symbol: &str| !empty(symbol);
            self.telemetry.end_windows(
                account,
                WindowEnd::Flat,
                Some(&kept),
                now,
                &mut self.events,
            );
            self.telemetry.forget_sides_beyond(
                account,
                &kept,
                orders_loaded && !orders_stale,
                now,
                &mut self.events,
            );
        }
        symbols
    }

    /// As last told; one never told of is up, as the web reads absent socket health.
    fn connection(&self, account: &str) -> Connection {
        let up = Connection {
            connected: true,
            closes: 0,
        };
        self.connections.get(account).copied().unwrap_or(up)
    }

    /// TS: staleOrdersWaited. `None` when the list is not out of date. An outage is counted apart
    /// from the time after it: the list asked for on the reconnect gets its own wait.
    fn stale_orders_waited(&mut self, account: &str, stale: bool, now: f64) -> Option<f64> {
        if !stale {
            self.stale_orders.remove(account);
            return None;
        }
        let connection = self.connection(account);
        let wait = self
            .stale_orders
            .entry(account.to_owned())
            .or_insert(StaleOrders {
                connection,
                changed_at: now,
                seen_at: now,
                up: 0.0,
                down: 0.0,
                restarted: false,
            });
        let (was, is) = (wait.connection.connected, connection.connected);
        let passed = now - wait.seen_at;
        // dropped and back between two looks: that time was an outage, not a wait for the new list
        let blinked = was && is && connection.closes != wait.connection.closes;
        let dropped = blinked || (was && !is);
        let returned = !was && is;
        if !was || blinked {
            wait.down += passed;
        } else {
            wait.up += passed;
        }
        wait.seen_at = now;
        // A steady connection, or one outage as long as the wait, starts the counts over. Only one:
        // outages that kept coming would hold a first stop back for ever.
        let steady = dropped && now - wait.changed_at >= ORDERS_WAIT_STEADY_MS;
        let out_for = if blinked {
            passed
        } else if returned {
            now - wait.changed_at
        } else {
            0.0
        };
        let outage = out_for >= ORDERS_WAIT_MS;
        if steady || (outage && !wait.restarted) {
            (wait.up, wait.down) = (0.0, 0.0);
            wait.restarted = outage;
        }
        if dropped || returned {
            wait.changed_at = now;
        }
        wait.connection = connection;
        Some(wait.waited())
    }

    fn stale_orders_settled(&mut self, account: &str, stale: bool, now: f64) -> bool {
        self.stale_orders_waited(account, stale, now)
            .is_none_or(|waited| waited >= ORDERS_WAIT_MS)
    }

    /// The symbols whose own orders cannot be read while the rest of `account`'s list is current
    /// (TEAL-992). An empty list ends them. A host whose whole list is out of date passes none.
    pub fn set_unread_symbols(&mut self, account: &str, symbols: Vec<String>) {
        self.unread_symbols.insert(account.to_owned(), symbols);
    }

    /// When the wait on `account`'s out-of-date order list ends, while it still runs. The web runs a
    /// round on every frame; a host that wakes only on rows runs one more round then.
    pub fn stale_orders_wait_ends(&self, account: &str, now: f64) -> Option<f64> {
        let wait = self.stale_orders.get(account)?;
        let ends = wait.seen_at + ORDERS_WAIT_MS - wait.waited();
        (ends > now).then_some(ends)
    }

    /// TS: noteSharedStops. Keeps `shared_stops` (Bitunix, WOO, BloFin) from the list as it is now, on
    /// `owner`'s keys. Passes call it; a host also calls it on every orders change, maintaining or
    /// not, as the web does on every frame: a side handed over mid-put-back must still wait.
    pub fn note_shared_stops(
        &mut self,
        owner: &str,
        account: &str,
        view: &StoreView<'_>,
        now: f64,
    ) {
        if !view.orders_loaded {
            return;
        }
        let key = |symbol: &str, side: PositionSide| {
            let side = match side {
                PositionSide::Long => "long",
                PositionSide::Short => "short",
            };
            format!("{owner}\u{0}{account}\u{0}{symbol}\u{0}{side}")
        };
        for o in view.orders {
            if is_working(o) && may_be_placed_again(o, view.exchange_name) {
                self.shared_stops
                    .insert(key(&o.symbol, stop_guards_side(o)), SharedStop::default());
            }
        }
        let mut forgotten = Vec::new();
        for (k, shared) in &mut self.shared_stops {
            let parts: Vec<&str> = k.split('\u{0}').collect();
            let (Some(&symbol), Some(&side)) = (parts.get(2), parts.get(3)) else {
                continue;
            };
            let side = if side == "short" {
                PositionSide::Short
            } else {
                PositionSide::Long
            };
            if parts.get(1) != Some(&account) || key(symbol, side) != *k {
                continue;
            }
            if side_open(view, symbol, side) == Some(false) {
                forgotten.push(k.clone());
                continue;
            }
            let slot: Vec<&Rc<Order>> = view
                .orders
                .iter()
                .filter(|o| {
                    o.status != OrderStatus::Canceled
                        && o.status != OrderStatus::Closed
                        && is_loss_stop_for(o, symbol, side)
                        && is_full_slot_stop(o, view.exchange_name)
                })
                .collect();
            let working: Vec<&&Rc<Order>> = slot.iter().filter(|o| is_working(o)).collect();
            if !working.is_empty() {
                if !working
                    .iter()
                    .any(|o| may_be_placed_again(o, view.exchange_name))
                {
                    forgotten.push(k.clone());
                }
                continue;
            }
            shared.leaving_at.get_or_insert(now);
            if slot.is_empty() {
                shared.gone_at.get_or_insert(now);
            }
        }
        for k in forgotten {
            self.shared_stops.remove(&k);
        }
    }

    /// TS: stopPutBackLeft. Ms left in which the side's stop may come back, after its take profit
    /// was cancelled or one joined it. One of ours sent into that gap would take the one slot, or be
    /// replaced in it. Bounded: cancelling the stop leaves the same empty side.
    fn stop_put_back_left(
        &mut self,
        k: &str,
        account: &str,
        view: &StoreView<'_>,
        now: f64,
    ) -> f64 {
        let owner = k.split('\u{0}').next().unwrap_or_default();
        self.note_shared_stops(owner, account, view, now);
        let Some(SharedStop {
            leaving_at: Some(leaving_at),
            gone_at,
        }) = self.shared_stops.get(k).copied()
        else {
            return 0.0;
        };
        math_max(
            0.0,
            math_min(
                gone_at.unwrap_or(now) + PUT_BACK_MS,
                leaving_at + PUT_BACK_LIMIT_MS,
            ) - now,
        )
    }

    /// TS: forgetAutoStopState with a user change: what `m` told the user goes with its lifetime.
    pub fn forget_memory(&mut self, m: &str) {
        self.clear_first_stop(m);
        self.part_refusals.remove(m);
        self.replace_retry.remove(m);
        self.forget_blofin_stop_slot(m);
        self.consolidate_retry.remove(m);
        self.consolidate_seen.remove(m);
        self.surplus_reads.remove(m);
        self.near_liquidation_noticed.remove(m);
        if let Some((_, k)) = m.split_once('\u{0}') {
            self.failed_moves.remove(k);
            self.forget_move_retry(k);
            self.forget_past_max_loss(k);
            self.refused_prices.remove(k);
            self.last_sent_price.remove(k);
            self.sent_whole.remove(k);
            let of_side = format!("{k}:");
            self.part_filled_refusals
                .retain(|key, _| !key.starts_with(&of_side));
        }
        self.clear_warning(m);
    }
}

/// TS: sideLateOwnershipRead.
fn side_late_ownership_read(
    state: &mut AutoStopState,
    account: &str,
    view: &StoreView<'_>,
    symbol: &str,
    side: PositionSide,
    now: f64,
) -> Option<f64> {
    let mut wait: Option<f64> = None;
    for o in view.orders {
        if !is_working(o) || !is_loss_stop_for(o, symbol, side) {
            continue;
        }
        if let Some(late) = state.auto_stop_late_ownership_read(o, account, view.exchange_name, now)
        {
            wait = Some(math_min(wait.unwrap_or(late), late));
        }
    }
    wait
}

/// TS: sideOwnershipPending. Ms until the side's undetermined stops are worth a look again.
pub fn side_ownership_pending(
    state: &mut AutoStopState,
    account: &str,
    view: &StoreView<'_>,
    symbol: &str,
    side: PositionSide,
    now: f64,
) -> Option<f64> {
    let mut wait: Option<f64> = None;
    for o in view.orders {
        if !is_working(o) || !is_loss_stop_for(o, symbol, side) {
            continue;
        }
        if let Some(pending) =
            state.auto_stop_ownership_pending(o, account, view.exchange_name, now)
        {
            wait = Some(math_min(wait.unwrap_or(pending), pending));
        }
    }
    wait
}

/// TS: orderNativeFilled. An order's fills in the unit an amend's amount is in. Beside native leaves
/// `filled` is native only where the two add up to `amount`; else it is coins, and unknown (TEAL-1161).
fn filled_native_of(view: &StoreView<'_>, order: &Order) -> Option<f64> {
    let known = order
        .extra
        .as_ref()
        .and_then(|extra| extra.filled_in_placement_units);
    let filled = known.unwrap_or(order.filled);
    if !filled.is_finite() || filled < 0.0 {
        return None;
    }
    match (view.remaining_native)(order) {
        Some(remaining) if known.is_none() && filled != 0.0 => {
            same_native_amount(filled + remaining, order.amount).then_some(filled)
        }
        _ => Some(filled),
    }
}

/// How often a larger size may be refused before the missing part gets a stop of its own (TEAL-1535).
const GROWTH_TRIES: u32 = 2;

/// TS: sharesSize. A new size for this stop would be the trader's take profit's too, so it keeps the one it
/// has and is never cancelled while the position is open (TEAL-1535, TEAL-1571).
fn shares_size(view: &StoreView<'_>, stop: &Order) -> bool {
    pairs_share_one_size(view.exchange_name) && shares_size_with_target(stop, view.orders)
}

/// TS: countsParts. Whether the side's own sized stops cover it together: the kept one follows no position,
/// or one of them shares its size with a take profit, so the missing part gets a stop of its own.
fn counts_parts(view: &StoreView<'_>, plan: &SidePlan) -> bool {
    let shared = |o: &Rc<Order>| !is_full_stop(o) && shares_size(view, o);
    rests_sized(plan, view.exchange_name) || plan.stops.iter().any(shared)
}

/// TS: restsSized. The side's stop has a size of its own where a whole one was expected, so it follows
/// no position (TEAL-1535).
fn rests_sized(plan: &SidePlan, exchange_name: &str) -> bool {
    plan.whole
        .as_ref()
        .is_some_and(|whole| !is_full_stop(whole) && resizes_resting_stops(exchange_name))
}

/// TS: placementAmountOf. The amend amount that leaves `native_size` working: on every venue the
/// order's new native total, fills included, never a share of its base `remaining` (TEAL-866).
/// `None` where the fills are unknown.
pub fn placement_amount_of(view: &StoreView<'_>, order: &Order, native_size: f64) -> Option<f64> {
    if !native_size.is_finite() || native_size < 0.0 {
        return None;
    }
    let filled = filled_native_of(view, order)?;
    if filled == 0.0 {
        return Some(native_size);
    }
    let total = native_size + filled;
    total.is_finite().then(|| {
        number_from_string(&js_to_precision(total, 12.0).expect("precision is in 1..=100"))
    })
}

/// A side's own sized stops counted as one, oldest first, and what they cover (WOO, TEAL-961).
#[derive(Clone, Debug)]
struct PartGroup {
    parts: Vec<Rc<Order>>,
    covered: f64,
}

/// What the parts of a split stop still need, once they cover the position.
#[derive(Clone, Debug, Default)]
struct PartsPlan {
    surplus: Vec<Rc<Order>>,
    /// The part to size down, and to what amount.
    shrink: Option<(Rc<Order>, f64)>,
}

/// Whole lots, rounded so the parts never cover less than the position nor leave WOO's limits.
#[derive(Clone, Copy, Debug)]
struct Lots {
    step: f64,
    min: f64,
    max: f64,
}

impl Lots {
    fn of(view: &StoreView<'_>, market: &Market) -> Self {
        let mut lots = Lots {
            step: market.precision.amount,
            min: 0.0,
            max: 0.0,
        };
        let limits = view.amount_limits;
        // TS: nativeMinimumOf. BloFin lists its minimum in coins, its step, maximum and order sizes in contracts
        let min = match (view.exchange_name, market.contract_size) {
            ("blofin", Some(size)) if size > 0.0 => limits.min / size,
            ("blofin", _) => 0.0,
            _ => limits.min,
        };
        lots.min = lots.up(math_max(min, lots.step));
        lots.max = if lots.step > 0.0 {
            (limits.max / lots.step + 1e-9).floor() * lots.step
        } else {
            limits.max
        };
        lots
    }

    fn up(&self, size: f64) -> f64 {
        if self.step > 0.0 {
            (size / self.step - 1e-9).ceil() * self.step
        } else {
            size
        }
    }

    fn within_max(&self, amount: f64) -> bool {
        self.max <= 0.0 || amount <= self.max * (1.0 + 1e-9)
    }
}

fn size_of(view: &StoreView<'_>, rows: &[Rc<Order>]) -> f64 {
    rows.iter().fold(0.0, |sum, o| sum + view.remaining_of(o))
}

/// TS: engineSplitsStop. Whether the venue's engine makes several stops of one of `size`: over the max lot on
/// Bitrue (TEAL-1087).
fn engine_splits_stop(view: &StoreView<'_>, size: f64) -> bool {
    let max = view.amount_limits.max;
    auto_stop_places_before_cancel(view.exchange_name) && max > 0.0 && size > max
}

/// Whether the order list is current enough to say what rests, and what does not.
fn lists_current(view: &StoreView<'_>) -> bool {
    view.orders_loaded && !view.orders_stale
}

/// Whether `stop` rests at the price of `than`, or nearer the market.
fn rests_as_near(stop: &Order, than: &Order, side: PositionSide, market: &Market) -> bool {
    let at = stop_trigger_of(stop);
    stop_trigger_of(than)
        .is_some_and(|than| same_price(at, than, market) || loosens(side, at, than))
}

/// The newest parts the position no longer needs, never `kept`. One goes only while others at least as near the
/// market cover the position without it.
fn surplus_parts(
    view: &StoreView<'_>,
    market: &Market,
    group: &PartGroup,
    kept: &Order,
    side: PositionSide,
    sized: f64,
) -> Vec<Rc<Order>> {
    let mut left = group.parts.clone();
    let mut surplus = Vec::new();
    for o in group.parts.iter().rev() {
        let covered = left
            .iter()
            .filter(|other| other.id != o.id && rests_as_near(other, o, side, market))
            .fold(0.0, |sum, other| sum + view.remaining_of(other));
        if o.id == kept.id || shares_size(view, o) || covered < sized - 1e-9 * sized {
            continue;
        }
        left.retain(|other| other.id != o.id);
        surplus.push(Rc::clone(o));
    }
    surplus
}

/// TS applySide where the parts cover more than the position: the newest it no longer needs go;
/// with none whole, the newest of the farthest that stays at least one lot is sized down.
fn shrink_parts(
    view: &StoreView<'_>,
    market: &Market,
    group: &PartGroup,
    kept: &Order,
    side: PositionSide,
    sized: f64,
) -> Result<PartsPlan, PassError> {
    let tolerance = 1e-9 * sized;
    let surplus = surplus_parts(view, market, group, kept, side, sized);
    if !surplus.is_empty() {
        return Ok(PartsPlan {
            surplus,
            shrink: None,
        });
    }
    let lots = Lots::of(view, market);
    let is_farthest = |o: &Order| {
        let mut parts = group.parts.iter();
        parts.all(|other| rests_as_near(other, o, side, market))
    };
    let shrunk = group.parts.iter().rev().find_map(|o| {
        if !is_farthest(o) {
            return None;
        }
        let rests = view.remaining_of(o);
        let to = lots.up(rests - (group.covered - sized));
        (!shares_size(view, o) && to >= lots.min - tolerance && to < rests - tolerance)
            .then_some((o, to))
    });
    let shrink = match shrunk {
        Some((o, to)) => Some((
            Rc::clone(o),
            placement_amount_of(view, o, to)
                .ok_or_else(|| PassError::Move(messages::auto_size_conversion().into()))?,
        )),
        None => None,
    };
    Ok(PartsPlan { surplus, shrink })
}

/// TS applySide where no stop can be amended and the parts cover more than the position: largest
/// first, those it no longer needs go, each only while stops at the auto price or at least as near as
/// it still cover the side; with none, the smallest that can shrink is replaced.
fn shrink_by_replacing(
    view: &StoreView<'_>,
    market: &Market,
    group: &PartGroup,
    side: PositionSide,
    price: f64,
    sized: f64,
) -> PartsPlan {
    let tolerance = 1e-9 * sized;
    let rests = |o: &Order| view.remaining_of(o);
    let mut by_size = group.parts.clone();
    by_size.sort_by(|a, b| rests(b).total_cmp(&rests(a)));
    if view.price_is_old {
        // the farthest gets smaller first
        by_size.sort_by(|a, b| {
            let (a, b) = (stop_trigger_of(a), stop_trigger_of(b));
            let far = |at: Option<f64>| match side {
                PositionSide::Long => -at.unwrap_or(f64::NEG_INFINITY),
                PositionSide::Short => at.unwrap_or(f64::INFINITY),
            };
            far(a).total_cmp(&far(b))
        });
    }
    let near_enough = |o: &Order, than: &Order| {
        let (at, own) = (stop_trigger_of(o), stop_trigger_of(than));
        own.is_some_and(|own| {
            [price, own]
                .into_iter()
                .any(|price| same_price(at, price, market) || loosens(side, at, price))
        })
    };
    let mut left = group.parts.clone();
    let mut surplus = Vec::new();
    for o in &by_size {
        let still_covered = left
            .iter()
            .filter(|other| other.id != o.id && near_enough(other, o))
            .fold(0.0, |sum, other| sum + rests(other));
        if still_covered < sized - tolerance {
            continue;
        }
        left.retain(|other| other.id != o.id);
        surplus.push(Rc::clone(o));
    }
    let lots = Lots::of(view, market);
    let shrunk_to = |o: &Order| lots.up(rests(o) - (group.covered - sized));
    let shrink = surplus
        .is_empty()
        .then(|| {
            by_size
                .iter()
                .rev()
                .find(|o| shrunk_to(o) >= lots.min - tolerance)
        })
        .flatten()
        .filter(|o| shrunk_to(o) < rests(o) - tolerance)
        .map(|o| (Rc::clone(o), shrunk_to(o)));
    PartsPlan { surplus, shrink }
}

/// An own stop whose row still reads updating: OKX accepts a move before its list shows it.
#[derive(Clone, Debug, PartialEq)]
struct MovingStop {
    id: String,
    /// Where an accepted move put it, until an orders read has the last word.
    moved_to: Option<f64>,
    since: f64,
    /// The one read asked for is spent.
    read: bool,
    /// That read showed it still there: it stands until its row changes, with no other wait or read.
    proven: bool,
    /// It covers the side, so no other stop is placed.
    holds: bool,
}

impl MovingStop {
    fn new(id: &str, moved_to: Option<f64>, since: f64) -> Self {
        MovingStop {
            id: id.to_owned(),
            moved_to,
            since,
            read: false,
            proven: false,
            holds: false,
        }
    }
}

/// What the side's updating stop asks of a pass about to place one.
enum MovingStopStep {
    Place,
    Wait(f64),
    Read,
    /// It stands: nothing is placed, and only a change of its row brings another look.
    Leave,
}

/// A failed write as its warning reads it: the reason, and what the error says beside it (TEAL-626).
#[derive(Clone, Debug, PartialEq)]
struct WriteFailure {
    /// A venue's text or a runtime message.
    reason: Param,
    /// TS mayHaveTakenEffect: the stop may rest all the same.
    unknown: bool,
    /// TS hasUnprotectedFact: the side's stop is gone.
    unprotected: bool,
    /// TS entryStopErrors: only a resting entry's own stop would not move, so the side's is as it was.
    of_entry: bool,
    /// A new stop the venue refused or did not answer for, never a move.
    of_placement: bool,
    /// A refused larger size: this much of the position, of that size, has no stop (TEAL-1535).
    uncovered: Option<(f64, f64)>,
}

impl WriteFailure {
    fn sent(message: String, unknown: bool, fields: &FailureFields) -> Self {
        WriteFailure {
            unknown,
            unprotected: fields.unprotected,
            ..WriteFailure::from(Param::Text(message))
        }
    }
}

impl From<Param> for WriteFailure {
    fn from(reason: Param) -> Self {
        WriteFailure {
            reason,
            unknown: false,
            unprotected: false,
            of_entry: false,
            of_placement: false,
            uncovered: None,
        }
    }
}

impl From<RuntimeMessage> for WriteFailure {
    fn from(message: RuntimeMessage) -> Self {
        Param::from(message).into()
    }
}

/// TS: isProtectionLossText. The SDK's wordings for a stop that is gone, read with `take profit` as `stop`.
pub(super) fn says_stop_gone(text: &str) -> bool {
    const SAID: [&str; 16] = [
        "re-place protection",
        "re-place your protection",
        "protection is not in place",
        "protection must be re-placed",
        "protection could not be restored",
        "the old stop was cancelled",
        "the previous stop was cancelled",
        "position has no stop",
        "please re-place it",
        "stop was removed: its replacement",
        "stop was removed and its replacement",
        "protection was removed: its replacement",
        "protection was removed and its replacement",
        "putting it back failed too",
        "before adding protection",
        "unprotected",
    ];
    const ENDED: [&str; 2] = [
        "stop was cancelled",
        "stop was already closed (filled or cancelled)",
    ];
    let text = text
        .to_lowercase()
        .replace("canceled", "cancelled")
        .replace("take profit", "stop");
    let ends = |ended: &&str| {
        text.split(*ended).skip(1).any(|rest| {
            let rest = rest.strip_prefix(',').or(rest.strip_prefix(" and"));
            rest.is_some_and(|rest| {
                rest.starts_with(" its replacement") || rest.starts_with(" but its replacement")
            })
        })
    };
    SAID.iter().any(|said| text.contains(said)) || ENDED.iter().any(ends)
}

/// Why a pass stopped with a warning (TS's thrown errors).
#[derive(Clone, Debug, PartialEq)]
enum PassError {
    /// TS Error: a failed move or placement, worded by [`SidePass::write_failed_message`].
    Move(WriteFailure),
    /// TS OldStopKeptError, worded `autoCancelFailed`.
    OldStopKept(Param),
    /// TS ExtraStopsKeptError, worded `autoExtraStopsKept`: the extras beside the one stop kept rest still.
    ExtraStopsKept(Param),
    /// TS StopsTooLargeError: the side's stops still cover more than the position (TEAL-1074).
    StopsTooLarge(Param),
    /// TS PartUncoveredError: `uncovered` of `size` has no stop.
    PartUncovered {
        reason: Param,
        uncovered: f64,
        size: f64,
    },
    Retired,
}

#[derive(Clone, Debug, PartialEq)]
enum After {
    Stop(usize),
    /// The unneeded stops still to look at, by `side_entry`.
    Unneeded(Vec<String>),
    Done,
}

#[derive(Clone, Debug, PartialEq)]
enum Stage {
    Start,
    Stops(usize),
    /// TS applySide after its loop: the `unneeded` stops still to cancel.
    Unneeded(Vec<String>),
    Final,
    AwaitAmend(After),
    /// The amend of a resting entry's stop: a refusal waits until the side's own stop is done.
    AwaitEntryStopAmend {
        stop: Rc<Order>,
        /// What its entry showed as the move was sent.
        entry: Option<EntryStanding>,
        /// That entry's id, where it was Auto SL's own: a venue may answer the move with a new entry.
        own_entry: Option<String>,
        after: After,
    },
    AwaitReplacement {
        stop: Rc<Order>,
        price: f64,
        size: f64,
        before: BTreeSet<String>,
        adds: Adds,
        after: After,
    },
    ReplaceCancel {
        stop: Rc<Order>,
        /// As the pass planned, before the placement: `stop` can only be the stop of one of these.
        adds: Adds,
        after: After,
    },
    AwaitReplaceCancel {
        stop: Rc<Order>,
        /// The other stops in the same cancel (TEAL-1205).
        together: Vec<Rc<Order>>,
        after: After,
    },
    /// TS cancelAgainOrTakeBack, one send at a time: the wait, the second cancel, the orders read,
    /// then the new stop's cancel. `error` is what the old stop's cancel was refused with.
    AwaitCancelPause {
        stop: Rc<Order>,
        after: After,
        error: Param,
    },
    AwaitCancelAgain {
        stop: Rc<Order>,
        after: After,
    },
    AwaitTakeBackRead {
        stop: Rc<Order>,
        after: After,
        error: Param,
    },
    AwaitTakeBack {
        stop: Rc<Order>,
        added: Vec<Rc<Order>>,
        error: Param,
    },
    /// An unneeded stop's cancel, and those still to look at.
    AwaitUnneeded(Rc<Order>, Vec<String>),
    /// The orders read asked for after a cancel that may have landed; `None` where the side is flat.
    AwaitUnneededRead(Option<After>),
    /// TS clearLeftoverStops: the cancel of a flat side's own stops.
    AwaitLeftovers(Vec<Rc<Order>>),
    /// A flat side's stops, until the exchange says whether the side is flat.
    AwaitFlatProof(Vec<Rc<Order>>),
    /// The cancel of old stops whose replacement filled first.
    AwaitOutlived(Vec<Rc<Order>>),
    AwaitExtras(Vec<Rc<Order>>),
    AwaitSideStop {
        before: BTreeSet<String>,
        price: f64,
        amount: f64,
        whole_tpsl_visible: bool,
        /// A growth part beside the kept stop: its refusal backs off under `part_refusals`.
        part: bool,
    },
    /// The resize of a split stop's part to what the position still needs.
    AwaitShrink,
    /// The orders read asked for once an own stop has read updating too long.
    AwaitMovingRead,
    /// applySide returned with nothing to say.
    Finish,
    Done,
}

/// What one pass step needs: the stores and the snapshot to plan from.
pub struct PassContext<'a, 'v> {
    pub pricing: &'a dyn Pricing,
    pub maintainer: &'a mut MaintainerState,
    pub state: &'a mut AutoStopState,
    pub view: StoreView<'v>,
    /// TS ensureCriticalSettingsCurrent (TEAL-647): false sends nothing more.
    pub settings_current: bool,
    pub now: f64,
}

/// How a tighten's `applySide` ended (TS tightenAutoStop's catch).
#[derive(Clone, Debug, PartialEq)]
pub enum TightenResult {
    Done,
    /// The opening is refused with `messages::auto_tighten_failed` of this venue reason.
    Failed(Param),
    Retired,
}

/// One round of `runPasses` for one side, `applySide` included.
#[derive(Clone, Debug)]
pub struct SidePass {
    tighten: Option<Option<TightenResult>>,
    account: String,
    symbol: String,
    side: PositionSide,
    k: String,
    m: String,
    initial: Option<SidePlan>,
    candidate_legs: Option<Vec<Leg>>,
    stop_ids: Vec<String>,
    /// In applySide's loop over the side's stops: a throw there is a failed move.
    moving: bool,
    /// TS landed. Every stop the loop saw is known to rest where it should, or nearer.
    landed: bool,
    /// The price the stop now being replaced moves to, for what is said of it.
    replacing_at: f64,
    replaced: BTreeSet<String>,
    claimed: BTreeSet<String>,
    /// TS EntryStopFailure. What a resting entry's stop refused its move with, said only once the
    /// side's own stop is placed or moved (TEAL-1076).
    entry_stop_failure: Option<WriteFailure>,
    /// Which of `refused_moves` that is, where it waits as one.
    entry_stop_refusal: Option<usize>,
    pending_before_pass: bool,
    /// The replacement asked for sizes a stop down: a refusal leaves the side's stops too large.
    shrinking: bool,
    /// No stop was placed: only one farther than the last one written could rest (TEAL-1162).
    none_goes_farther: bool,
    /// What a growth part was sent for: the size without a stop, and the position's.
    uncovered: Option<(f64, f64)>,
    /// The stop a larger size is out for (TEAL-1535), with the same two sizes.
    growing: Option<(String, (f64, f64))>,
    /// The backoff this pass's last refused write began, whose warning `finish` keeps with it.
    refused: Option<RefusedWrite>,
    /// TS runPasses' `repriced`: bands learned this round (TEAL-643).
    repriced: u32,
    /// The stop whose move or resize is out, by `side_entry`, the price asked for and the position then.
    asking: Option<(String, Option<f64>, Option<f64>)>,
    /// The moves this pass had refused. `finish` holds them until the side's retry (TEAL-1176).
    refused_moves: Vec<(String, RefusedMove)>,
    /// What the first move this pass held back was refused with.
    held_error: Option<WriteFailure>,
    /// A stop of the side itself waits to be moved: nothing beside it is cancelled or made smaller.
    own_move_held: bool,
    /// A stop of the side should move, and its price is old (`StoreView::price_is_old`).
    waits_for_price: bool,
    stage: Stage,
    /// The write `next` asked for, as telemetry records it, until `resolve` hears its answer;
    /// with the moved stop's trigger before the write.
    writing: Option<(WriteAction, WriteDetails, Option<f64>)>,
}

impl SidePass {
    pub fn side(&self) -> PositionSide {
        self.side
    }

    /// A round on `account`'s `symbol` `side`, under venue key `k` and memory key `m`.
    pub fn new(account: &str, symbol: &str, side: PositionSide, k: &str, m: &str) -> Self {
        SidePass {
            tighten: None,
            account: account.to_owned(),
            symbol: symbol.to_owned(),
            side,
            k: k.to_owned(),
            m: m.to_owned(),
            initial: None,
            candidate_legs: None,
            stop_ids: Vec::new(),
            moving: true,
            landed: true,
            replacing_at: 0.0,
            replaced: BTreeSet::new(),
            claimed: BTreeSet::new(),
            entry_stop_failure: None,
            entry_stop_refusal: None,
            pending_before_pass: false,
            shrinking: false,
            none_goes_farther: false,
            uncovered: None,
            growing: None,
            refused: None,
            repriced: 0,
            asking: None,
            refused_moves: Vec::new(),
            held_error: None,
            own_move_held: false,
            waits_for_price: false,
            stage: Stage::Done,
            writing: None,
        }
    }

    /// TS tightenAutoStop's `applySide` on a place-before-cancel venue: the side's stops moved to
    /// `plan`'s price, re-planned with the opening's `legs` before each send.
    pub fn tighten(
        account: &str,
        symbol: &str,
        side: PositionSide,
        k: &str,
        m: &str,
        plan: SidePlan,
        legs: Vec<Leg>,
    ) -> Self {
        let mut pass = SidePass::new(account, symbol, side, k, m);
        pass.tighten = Some(None);
        pass.stop_ids = plan.stops.iter().map(|o| o.id.clone()).collect();
        pass.initial = Some(plan);
        pass.candidate_legs = Some(legs);
        pass.stage = Stage::Start;
        pass
    }

    /// A tighten's result, once finished.
    pub fn tighten_result(&self) -> Option<&TightenResult> {
        self.tighten.as_ref().and_then(Option::as_ref)
    }

    /// TS: the pass before applySide (runPasses' round). Finishes here unless the side has stops
    /// to keep.
    pub fn begin(&mut self, ctx: &mut PassContext<'_, '_>) -> PassStep {
        match self.plan(ctx) {
            Some(step) => step,
            None => self.next(ctx),
        }
    }

    /// [`Self::begin`] up to applySide: `None` where the side has stops to keep, and [`Self::next`]
    /// goes on. TS applySide first awaits its lazy imports, so every side of a round plans before
    /// any applies; a host replaying that order plans them all first.
    pub fn plan(&mut self, ctx: &mut PassContext<'_, '_>) -> Option<PassStep> {
        let step = self.plan_step(ctx);
        if let Some(step) = &step {
            self.rearm_once_ended(ctx, step);
        }
        step
    }

    fn plan_step(&mut self, ctx: &mut PassContext<'_, '_>) -> Option<PassStep> {
        let (k, m) = (self.k.clone(), self.m.clone());
        let (account, symbol, side) = (self.account.clone(), self.symbol.clone(), self.side);
        let now = ctx.now;
        let view = ctx.view;
        if !ctx.settings_current {
            return Some(PassStep::Finished);
        }
        if !ctx
            .state
            .auto_stop_active(&account, view.market, view.exchange_name)
        {
            ctx.maintainer
                .record_window_end(&k, WindowEnd::Inactive, now);
            ctx.maintainer.seen_open.remove(&k);
            ctx.maintainer.forget_move_retry(&k);
            ctx.maintainer.failed_moves.remove(&k);
            ctx.maintainer.clear_first_stop(&m);
            ctx.maintainer.part_refusals.remove(&m);
            ctx.maintainer.forget_consolidation(&m);
            ctx.maintainer
                .forget_learned_band(ctx.state, &k, &account, &symbol, side);
            return Some(PassStep::Finished);
        }
        self.judge_pending(ctx);
        // TEAL-600: an excluded side is the trader's until it is seen flat
        if ctx.state.is_auto_stop_excluded(&account, &symbol, side) {
            if side_open(&view, &symbol, side) != Some(false) {
                if let Some(at) = AutoStopWhere::of_key(&k, view.exchange_name) {
                    let maintainer = &mut *ctx.maintainer;
                    maintainer.telemetry.decision(
                        &k,
                        &at,
                        AutoStopDecision::excluded(),
                        now,
                        &mut maintainer.events,
                    );
                }
                ctx.maintainer
                    .record_window_end(&k, WindowEnd::Excluded, now);
                ctx.maintainer.clear_first_stop(&m);
                ctx.maintainer.part_refusals.remove(&m);
                ctx.maintainer.forget_consolidation(&m);
                ctx.maintainer.clear_warning(&m);
                return Some(PassStep::Finished);
            }
            ctx.state
                .forget_auto_stop_exclusion(&account, &symbol, side);
        }
        let owner = k.split('\u{0}').next().unwrap_or_default();
        ctx.maintainer
            .note_shared_stops(owner, &account, &view, now);
        // every pass sees the slot, even one that keeps its stop and never reaches the placement wait
        if let Some(hold) = ctx.maintainer.blofin_stop_slot_holds.get_mut(&m) {
            hold.seen_occupied |= has_whole_position_tpsl(view, &symbol, side);
        }
        ctx.maintainer
            .note_blofin_position(&m, view, &symbol, side, now);
        if ctx.maintainer.note_new_trade(&k, &symbol, side, &view) {
            ctx.state.forget_slot_stop(&account, &symbol, side);
        }
        ctx.maintainer.ask_wanted_orders(&k, &symbol, &view, now);
        // TEAL-1039: nothing is priced, frozen or written while the balance is unread, or on a side
        // not judged yet; the host rounds again once the balance or the price arrives
        let waits = waits_for_balance(ctx.pricing, ctx.state, &account, &view, &symbol, side, now);
        if waits
            || ctx
                .state
                .is_auto_stop_exclusion_pending(&account, &symbol, side)
        {
            let reason = if waits {
                UnprotectedReason::BalanceUnread
            } else {
                UnprotectedReason::Unknown
            };
            ctx.maintainer
                .record_protection(ctx.state, &k, &m, &view, Some(reason), now);
            return Some(PassStep::Finished);
        }
        let plan = plan_side(
            ctx.pricing,
            ctx.state,
            &account,
            &view,
            &symbol,
            side,
            None,
            now,
        );
        if let Some(plan) = &plan {
            ctx.maintainer
                .record_plan(ctx.state, &k, &view, plan, true, now);
            ctx.maintainer.observe_side_trigger(
                ctx.state,
                &k,
                &account,
                side,
                &plan.stops,
                view.orders,
                view.exchange_name,
                now,
            );
        }
        // a stop on the side ends its emptiness, even one the core then refuses to price; one the side
        // does not need is none, as in `final_step`, or its wait would start over each pass; nor are parts too small to
        // fire, which a whole stop is placed beside
        let is_part_too_small = plan
            .as_ref()
            .is_some_and(|plan| self.small_parts_leave_some(ctx, plan));
        if plan.as_ref().is_some_and(|plan| {
            plan.whole.as_ref().is_some_and(|whole| {
                !ctx.maintainer.is_unneeded(&side_entry(&k, &whole.id))
                    && (is_full_stop(whole)
                        || (!is_part_too_small && !replaces_sized_stop(view.exchange_name)))
            })
        }) {
            ctx.maintainer.first_stop_reads.remove(&m);
        }
        // nothing on the side: its next trade starts with no memory of this one's stop
        if let Some(SidePlan {
            result: AutoStopOrRefused::None(none),
            ..
        }) = &plan
            && none.reason == AutoStopNoneReason::Flat
            && !view.positions_stale
        {
            ctx.maintainer.forget_side_trigger(&k);
            ctx.maintainer.failed_moves.remove(&k);
            if ctx.maintainer.sides_seen_open.remove(&k) {
                ctx.state.forget_own_auto_stop_legs(
                    &account,
                    view.exchange_name,
                    &symbol,
                    side,
                    now,
                );
            }
        }
        if plan.as_ref().is_some_and(|plan| plan.open == Some(true)) {
            ctx.maintainer.sides_seen_open.insert(k.clone());
        }
        // the trade the moves failed in is over, or its entry just filled: the next stop never waits
        // out that backoff
        if let Some(plan) = &plan
            && plan.open.is_some()
            && ctx
                .maintainer
                .move_retries
                .get(&k)
                .is_some_and(|(_, open)| *open != plan.open)
        {
            ctx.maintainer.forget_move_retry(&k);
        }
        let Some(plan) = plan else {
            ctx.maintainer.clear_first_stop(&m);
            ctx.maintainer.part_refusals.remove(&m);
            ctx.maintainer.forget_consolidation(&m);
            ctx.maintainer
                .forget_learned_band(ctx.state, &k, &account, &symbol, side);
            return Some(PassStep::Finished);
        };
        if plan.open == Some(false) {
            let of_side = side_entry(&k, "");
            ctx.maintainer
                .refused_growths
                .retain(|key, _| !key.starts_with(&of_side));
            ctx.maintainer.near_liquidation_noticed.remove(&m);
            ctx.maintainer.unseen_stops.remove(&k);
            ctx.maintainer.clear_first_stop(&m);
            ctx.maintainer.part_refusals.remove(&m);
            ctx.maintainer.forget_blofin_stop_slot(&m);
            ctx.maintainer.forget_consolidation(&m);
            ctx.maintainer
                .forget_learned_band(ctx.state, &k, &account, &symbol, side);
        }
        if cannot_amend_stops(view.exchange_name) {
            if !view.positions_loaded {
                ctx.maintainer.seen_open.remove(&k);
            } else if plan.open == Some(true) {
                ctx.maintainer.seen_open.insert(k.clone());
            }
            if plan.open == Some(false) {
                ctx.maintainer.replace_retry.remove(&m);
            }
        }
        if let Some(step) = self.cancel_outlived(ctx, &plan) {
            return Some(step);
        }
        let leaves = may_leave_stops_after_close(view.exchange_name);
        if plan.open != Some(false) {
            ctx.maintainer.forget_leftovers(&k);
        } else if (leaves || places_before_cancel(view.exchange_name))
            && let Some(step) = self.clear_leftovers(ctx, &plan)
        {
            return Some(step);
        }
        match &plan.result {
            AutoStopOrRefused::None(none) => {
                let reason = self.warn_none(ctx, none.reason);
                ctx.maintainer.record_protection(
                    ctx.state,
                    &k,
                    &m,
                    &view,
                    Some(reason.into()),
                    now,
                );
                Some(PassStep::Finished)
            }
            // only an opening order is refused, and a pass prices none
            AutoStopOrRefused::Refused(_) => Some(PassStep::Finished),
            AutoStopOrRefused::Price(at) => {
                // TEAL-643: a price the venue refused on this side waits out its backoff, warned
                let price = at.price;
                if let Some(refusal) = ctx.maintainer.held_refusal(&k, price, &plan.market, now) {
                    let refused = WriteFailure {
                        of_placement: refusal.of_placement,
                        ..WriteFailure::from(Param::Text(refusal.reason))
                    };
                    let message = self.stop_refused_message(ctx, &plan, price, refused);
                    ctx.maintainer.warn_once(&m, message, now);
                    let rejected = Some(UnprotectedReason::PlacementRejected);
                    ctx.maintainer
                        .record_protection(ctx.state, &k, &m, &view, rejected, now);
                    ctx.maintainer.recheck_after(&k, refusal.until - now);
                    return Some(PassStep::Finished);
                }
                ctx.maintainer.last_sent_price.remove(&k);
                self.stop_ids = plan.stops.iter().map(|o| o.id.clone()).collect();
                self.initial = Some(plan);
                self.stage = Stage::Start;
                None
            }
        }
    }

    /// Cancels the old stops whose replacement filled first ([`MaintainerState::note_replacement_filled`]), whatever
    /// the side now holds: a position there is the rest of the trade, or the next one, and gets a stop of its own.
    /// Nothing else is done on the side until they are gone. `None` where none rests.
    fn cancel_outlived(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        plan: &SidePlan,
    ) -> Option<PassStep> {
        let (k, now, view) = (self.k.clone(), ctx.now, ctx.view);
        let maintainer = &mut *ctx.maintainer;
        let prefix = format!("{k}:");
        let gone = |key: &String| {
            let id = key.strip_prefix(&prefix);
            lists_current(&view) && id.is_some_and(|id| live_row(&view, id).is_none())
        };
        maintainer.replaced_by.retain(|key, _| !gone(key));
        maintainer.outlived.retain(|key, _| !gone(key));
        let due = |o: &Order| maintainer.outlived.get(&side_entry(&k, &o.id)).copied();
        let left: Vec<Rc<Order>> = plan
            .stops
            .iter()
            .filter(|o| due(o).is_some())
            .cloned()
            .collect();
        if left.is_empty() {
            return None;
        }
        let wait = left
            .iter()
            .filter_map(|o| due(o))
            .fold(0.0, |wait, (_, at)| math_max(wait, at - now));
        if wait > 0.0 {
            maintainer.recheck_after(&k, wait);
            return Some(PassStep::Finished);
        }
        self.stage = Stage::AwaitOutlived(left.clone());
        let action = Action::Cancel { orders: left };
        self.record_sent(ctx, &action);
        Some(PassStep::Send(action))
    }

    /// The answer to [`Self::cancel_outlived`]'s cancel. One still listed later is cancelled again.
    fn outlived_answered(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        left: &[Rc<Order>],
        result: SendResult,
    ) -> PassStep {
        let (k, m, now) = (self.k.clone(), self.m.clone(), ctx.now);
        let refused = match result {
            SendResult::Failed { message, .. } => Some(message),
            _ => None,
        };
        let maintainer = &mut *ctx.maintainer;
        let mut wait = WHOLE_PENDING_MS;
        for o in left {
            if let Some((delay, at)) = maintainer.outlived.get_mut(&side_entry(&k, &o.id)) {
                if refused.is_some() {
                    *delay = math_min(*delay * 2.0, MOVE_RETRY_MAX_MS);
                    wait = *delay;
                }
                *at = now + wait;
            }
        }
        maintainer.recheck_after(&k, wait);
        match refused {
            Some(message) => {
                let reason = Param::reason(Param::Text(message));
                let flat = side_open(&ctx.view, &self.symbol, self.side) == Some(false);
                let message = if flat {
                    messages::auto_leftover_stop(&self.symbol, self.side, left[0].price, reason)
                } else {
                    messages::auto_stop_too_large(&self.symbol, self.side, reason)
                };
                maintainer.warn_once(&m, message, now);
            }
            None => {
                maintainer.clear_warning(&m);
                maintainer.pass_again(&k);
            }
        }
        PassStep::Finished
    }

    /// TS: judgePendingExclusion. A side open at the turn-on with its balance unread: gone once flat,
    /// and judged by a resident as the turn-on would have, once the balance, price and position are
    /// all known. What is not known yet is no verdict (TEAL-1043).
    fn judge_pending(&self, ctx: &mut PassContext<'_, '_>) {
        let (account, symbol, side) = (self.account.as_str(), self.symbol.as_str(), self.side);
        if !ctx
            .state
            .is_auto_stop_exclusion_pending(account, symbol, side)
        {
            return;
        }
        let view = ctx.view;
        match side_open(&view, symbol, side) {
            Some(false) => ctx.state.forget_auto_stop_exclusion(account, symbol, side),
            Some(true)
                if ctx.state.judges_pending()
                    && !waits_for_balance(
                        ctx.pricing,
                        ctx.state,
                        account,
                        &view,
                        symbol,
                        side,
                        ctx.now,
                    ) =>
            {
                let past = view.live_book.and_then(|live| {
                    let of = SavedMaxLoss {
                        pricing: ctx.pricing,
                        account,
                        symbol,
                        positions: view.positions,
                        now: ctx.now,
                    };
                    let book = ctx.state.with_frozen_max_loss(live, of, false);
                    judge_max_loss_alone(ctx.pricing, &book, side)
                });
                if let Some(past) = past {
                    ctx.state
                        .settle_pending_exclusion(account, symbol, side, past);
                    ctx.maintainer.events.push(Event::JudgedPending {
                        symbol: symbol.to_owned(),
                        side,
                        past,
                    });
                }
            }
            _ => {}
        }
    }

    /// TS: clearLeftoverStops. Auto stop loss's own standalone stops on a flat side, where one could
    /// open a position; elsewhere only those [`MaintainerState::owed_cancel`], and where the exchange may leave them
    /// resting after a close, any once it proved the side flat: one would close the next position at the old price
    /// (TEAL-1571). `None` once none rests; else the pass says and does nothing more.
    fn clear_leftovers(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        plan: &SidePlan,
    ) -> Option<PassStep> {
        let (k, m, now) = (self.k.clone(), self.m.clone(), ctx.now);
        let view = ctx.view;
        let may_open = cannot_amend_stops(view.exchange_name);
        let may_stay = may_leave_stops_after_close(view.exchange_name);
        let maintainer = &mut *ctx.maintainer;
        let left: Vec<Rc<Order>> = plan
            .stops
            .iter()
            .filter(|o| {
                let key = side_entry(&k, &o.id);
                !ctx.state
                    .is_resting_entry_stop(o, view.orders, &self.account)
                    && !maintainer.consolidate_cancelled.contains(&key)
                    && (may_open || maintainer.owed_cancel(&key, &view) || may_stay)
            })
            .cloned()
            .collect();
        let Some(first) = left.first() else {
            maintainer.forget_leftovers(&k);
            return None;
        };
        if !(view.positions_cover)(&plan.market.symbol) || !view.orders_loaded || view.orders_stale
        {
            return Some(PassStep::Finished);
        }
        // a send this host's book holds may open the side before a frame shows it
        let opening = view.live_book.is_some_and(|book| {
            book.extra_entries
                .iter()
                .flatten()
                .any(|entry| entry.side == entry_side(self.side) && !entry.close_only)
        });
        let mut ids: Vec<String> = left.iter().map(|o| o.id.clone()).collect();
        ids.sort();
        let since = match maintainer.leftover_seen.get(&k) {
            Some((seen, since)) if *seen == ids && !opening => *since,
            _ => {
                maintainer.leftover_seen.insert(k.clone(), (ids, now));
                maintainer.recheck_after(&k, CONSOLIDATE_SETTLE_MS);
                return Some(PassStep::Finished);
            }
        };
        let retry_at = maintainer
            .leftover_retry
            .get(&k)
            .map_or(0.0, |(_, retry_at)| *retry_at);
        let wait = math_max(since + CONSOLIDATE_SETTLE_MS, retry_at) - now;
        if wait > 0.0 {
            maintainer.recheck_after(&k, wait);
            return Some(PassStep::Finished);
        }
        // TS: a cancel that may have landed is not repeated before an orders read
        if left
            .iter()
            .any(|o| maintainer.awaits_order_list(&side_entry(&k, &o.id), &view))
        {
            maintainer.back_off_leftovers(&k, now);
            return Some(self.read_orders(None));
        }
        if may_open && !maintainer.seen_open.contains(&k) {
            if !is_coinbase_drb_perp(view.exchange_name, &plan.market.symbol) {
                let message = self.leftover_manual_message(first, left.len());
                maintainer.warn_once(&m, message, now);
            }
            return Some(PassStep::Finished);
        }
        if may_stay {
            // the list may not show a position that just opened: only the exchange's own answer will do
            self.stage = Stage::AwaitFlatProof(left);
            return Some(PassStep::Send(Action::ReadPosition {
                symbol: self.symbol.clone(),
                side: self.side,
            }));
        }
        Some(self.cancel_leftovers(ctx, left))
    }

    fn cancel_leftovers(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        left: Vec<Rc<Order>>,
    ) -> PassStep {
        self.stage = Stage::AwaitLeftovers(left.clone());
        let action = Action::Cancel { orders: left };
        self.record_sent(ctx, &action);
        PassStep::Send(action)
    }

    /// The answer to [`Self::clear_leftovers`]'s read: cancels what still rests where it proved the side flat.
    fn flat_answered(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        left: Vec<Rc<Order>>,
        proven: bool,
    ) -> PassStep {
        let (k, view) = (self.k.clone(), ctx.view);
        if !proven {
            ctx.maintainer.back_off_leftovers(&k, ctx.now);
            return PassStep::Finished;
        }
        let rests = |o: &Rc<Order>| {
            let listed = view.orders.iter().find(|row| row.id == o.id);
            listed.is_some_and(|row| is_working(row))
        };
        let left: Vec<Rc<Order>> = left.into_iter().filter(rests).collect();
        if left.is_empty()
            || view.orders_stale
            || side_open(&view, &self.symbol, self.side) != Some(false)
        {
            ctx.maintainer.pass_again(&k);
            return PassStep::Finished;
        }
        self.cancel_leftovers(ctx, left)
    }

    /// The answer to [`Self::clear_leftovers`]'s cancel.
    fn leftovers_answered(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        left: &[Rc<Order>],
        result: SendResult,
    ) -> PassStep {
        let (k, m, now) = (self.k.clone(), self.m.clone(), ctx.now);
        let maintainer = &mut *ctx.maintainer;
        let SendResult::Failed {
            message,
            may_have_taken_effect,
            ..
        } = result
        else {
            for o in left {
                maintainer
                    .consolidate_cancelled
                    .insert(side_entry(&k, &o.id));
            }
            maintainer.forget_leftovers(&k);
            maintainer.clear_warning(&m);
            return PassStep::Finished;
        };
        maintainer.back_off_leftovers(&k, now);
        let gone = says_order_gone(&message);
        let unread = !cannot_amend_stops(ctx.view.exchange_name) && (gone || may_have_taken_effect);
        if unread {
            for o in left {
                let wait = Unneeded {
                    delay: MOVE_RETRY_MS / 2.0,
                    unread_since: Some(now),
                    ..Unneeded::default()
                };
                maintainer.set_unneeded(&side_entry(&k, &o.id), wait);
            }
        }
        // nothing was refused where it is gone
        if !(unread && gone) {
            let reason = Param::reason(Param::Text(message));
            // reduce-only is enforced on Coinbase's perps: one left there opens nothing
            let symbol = ctx.view.market.map_or("", |market| &market.symbol);
            let opens = cannot_amend_stops(ctx.view.exchange_name)
                && !is_coinbase_drb_perp(ctx.view.exchange_name, symbol);
            let message = if opens {
                self.leftover_message(&left[0], left.len(), reason)
            } else {
                messages::auto_unneeded_stop(&self.symbol, self.side, left[0].price, reason)
            };
            maintainer.warn_once(&m, message, now);
        }
        if unread {
            return self.read_orders(None);
        }
        PassStep::Finished
    }

    /// One orders read after a cancel that may have landed, then `after`.
    fn read_orders(&mut self, after: Option<After>) -> PassStep {
        self.stage = Stage::AwaitUnneededRead(after);
        PassStep::Send(Action::ReadOrders {
            symbol: self.symbol.clone(),
        })
    }

    /// TS: sideNow. The side's own stops and position, without a status: a refused cancel puts that back by itself.
    fn side_now(&self, ctx: &PassContext<'_, '_>, market: &Market) -> String {
        let view = &ctx.view;
        let mut own: Vec<String> = view
            .orders
            .iter()
            .filter(|o| is_loss_stop_for(o, &self.symbol, self.side))
            .filter(|o| {
                ctx.state
                    .owns_auto_stop(o, view.orders, &self.account, ctx.now)
            })
            .map(|o| format!("{}@{:?}x{}", o.id, stop_trigger_of(o), view.remaining_of(o)))
            .collect();
        own.sort();
        format!("{:?} {}", self.position_size(view, market), own.join(" "))
    }

    /// TS: cancelNotTaken. The cancel of `stop`, which the side does not need, was not taken. Says `said` unless the
    /// stop is gone. Whether an orders read must come before the next try.
    fn cancel_not_taken(
        &self,
        ctx: &mut PassContext<'_, '_>,
        stop: &Order,
        said: RuntimeMessage,
        gone: bool,
        may_have_taken_effect: bool,
    ) -> bool {
        let (k, now) = (self.k.clone(), ctx.now);
        let key = side_entry(&k, &stop.id);
        let market = &self
            .initial
            .as_ref()
            .expect("a pass applies only a priced plan")
            .market;
        let seen = Some(self.side_now(ctx, market));
        let maintainer = &mut *ctx.maintainer;
        let last = maintainer.unneeded_of(&key);
        let delay = next_retry_delay(last.filter(|last| last.seen == seen).map(|last| last.delay));
        let unread = gone || may_have_taken_effect;
        let next = Unneeded {
            delay,
            retry_at: now + delay,
            seen,
            unread_since: unread.then_some(now),
            said: (!gone).then_some(said),
            unlisted_until: last.and_then(|last| last.unlisted_until),
        };
        maintainer.set_unneeded(&key, next);
        maintainer.record_retry(&k, WriteAction::Cancel, delay, now);
        maintainer.recheck_after(&k, delay);
        unread
    }

    /// Several are counted, not named: the trader told of one could miss the rest (TEAL-1074).
    fn leftover_message(&self, first: &Order, stops: usize, reason: Param) -> RuntimeMessage {
        let (symbol, side) = (self.symbol.as_str(), self.side);
        if stops > 1 {
            messages::auto_leftover_stops(symbol, side, stops, reason)
        } else {
            messages::auto_leftover_stop(symbol, side, first.price, reason)
        }
    }

    /// The same for the trader to cancel.
    fn leftover_manual_message(&self, first: &Order, stops: usize) -> RuntimeMessage {
        let (symbol, side) = (self.symbol.as_str(), self.side);
        if stops > 1 {
            messages::auto_leftover_stops_manual(symbol, side, stops)
        } else {
            messages::auto_leftover_stop_manual(symbol, side, first.price)
        }
    }

    /// TS: the `none` arm of runPasses: say why no stop is kept, naming an own stop-limit.
    /// Returns the reason it gave.
    fn warn_none(
        &self,
        ctx: &mut PassContext<'_, '_>,
        reason: AutoStopNoneReason,
    ) -> AutoStopRefusalReason {
        let (symbol, side) = (self.symbol.as_str(), self.side);
        let orders = ctx.view.orders;
        let now = ctx.now;
        let refusal = AutoStopRefusalReason::from(reason);
        // a trader's stop is kept too: auto stop loss never touches it (TEAL-645)
        let has_stop = orders
            .iter()
            .any(|o| is_working(o) && is_loss_stop_for(o, symbol, side));
        let message = if reason == AutoStopNoneReason::StopLimit {
            Some(messages::auto_stop_limit_cancel(symbol, side))
        } else {
            none_warning(refusal, has_stop)
                .map(|message| messages::side_message(symbol, side, message))
        };
        match message {
            Some(message) => ctx.maintainer.warn_once(&self.m, message, now),
            None if reason == AutoStopNoneReason::Flat => ctx.maintainer.clear_warning(&self.m),
            None => {}
        }
        refusal
    }

    /// TS applySide's `fresh`: the plan as it is now, while auto stop loss still runs there.
    fn fresh(&self, ctx: &mut PassContext<'_, '_>) -> Option<(SidePlan, f64)> {
        let view = ctx.view;
        if !ctx
            .state
            .auto_stop_active(&self.account, view.market, view.exchange_name)
            // stricter than TS, which refuses only an excluded side here: a pending one is nobody's
            || ctx
                .state
                .exclusion_mark(&self.account, &self.symbol, self.side)
                .is_some()
            || (self.candidate_legs.is_none()
                && waits_for_balance(
                    ctx.pricing,
                    ctx.state,
                    &self.account,
                    &view,
                    &self.symbol,
                    self.side,
                    ctx.now,
                ))
        {
            return None;
        }
        let plan = plan_side(
            ctx.pricing,
            ctx.state,
            &self.account,
            &view,
            &self.symbol,
            self.side,
            self.candidate_legs.as_deref(),
            ctx.now,
        )?;
        ctx.maintainer.record_plan(
            ctx.state,
            &self.k,
            &view,
            &plan,
            self.candidate_legs.is_none(),
            ctx.now,
        );
        ctx.maintainer.observe_side_trigger(
            ctx.state,
            &self.k,
            &self.account,
            self.side,
            &plan.stops,
            view.orders,
            view.exchange_name,
            ctx.now,
        );
        let mut plan = plan;
        let price = plan.price()?;
        let held = self.held_stop_price(ctx, &plan, price);
        self.keep_one_whole(ctx, &mut plan, held);
        Some((plan, price))
    }

    /// TS: withKeptWhole (TEAL-1441). Of several whole stops of auto stop loss's own, the one the side keeps: the
    /// farthest of those at `price` or nearer, else the nearest, and never one about to go. The others are extras.
    fn keep_one_whole(&self, ctx: &PassContext<'_, '_>, plan: &mut SidePlan, price: f64) {
        if !gathers_own_stops(ctx.view.exchange_name) {
            return;
        }
        let maintainer = &*ctx.maintainer;
        let going = |id: &str| {
            let key = side_entry(&self.k, id);
            maintainer.replaced_pending_cancel.contains(&key) || maintainer.is_unneeded(&key)
        };
        let mut nearest_first: Vec<(f64, Rc<Order>)> = self
            .own_stops_now(ctx, plan)
            .into_iter()
            .filter(|o| is_full_stop(o) && !going(&o.id))
            .filter_map(|o| Some((stop_trigger_of(&o)?, o)))
            .collect();
        if nearest_first.is_empty() {
            return;
        }
        nearest_first.sort_by(|(at, a), (other, b)| {
            match self.side {
                PositionSide::Long => other.total_cmp(at),
                PositionSide::Short => at.total_cmp(other),
            }
            .then_with(|| by_venue_id(a, b))
        });
        let kept_at = nearest_first
            .iter()
            .rev()
            .map(|(at, _)| *at)
            .find(|at| !past_price(self.side, Some(*at), price, &plan.market))
            .unwrap_or(nearest_first[0].0);
        plan.whole = nearest_first
            .into_iter()
            .find(|(at, _)| *at == kept_at)
            .map(|(_, o)| o);
    }

    /// TS: onlyFartherOnTheWay (TEAL-1441). Whether whole stops are on their way to a list and all of them rest farther
    /// than `price`: a nearer one then goes out beside them, and they are cancelled as extras once it is listed.
    fn only_farther_on_the_way(
        &self,
        ctx: &PassContext<'_, '_>,
        market: &Market,
        price: f64,
    ) -> bool {
        if !gathers_own_stops(ctx.view.exchange_name) {
            return false;
        }
        let maintainer = &*ctx.maintainer;
        let first = maintainer
            .stop_awaiting_frame
            .get(&self.k)
            .filter(|_| maintainer.whole_pending(&self.k, ctx.now));
        let prefix = format!("{}:", self.k);
        let mut prices: Vec<f64> = maintainer
            .unseen_replacements
            .iter()
            .filter(|(key, unseen)| key.starts_with(&prefix) && !unseen.missed)
            .flat_map(|(_, unseen)| unseen.sends.iter().map(|sent| sent.price))
            .collect();
        let count = first.map_or(0, |sent| sent.sends) + prices.len();
        prices.extend(first.map(|sent| sent.price));
        (1..MAX_UNSEEN_REPLACEMENTS).contains(&count)
            && prices
                .iter()
                .all(|at| past_price(self.side, Some(*at), price, market))
    }

    /// Whether `stop`'s nearer replacement goes out beside the farther ones on their way: not while its refusal waits.
    fn goes_beside_farther(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        stop: &Order,
        market: &Market,
        price: f64,
    ) -> bool {
        self.only_farther_on_the_way(ctx, market, price)
            && !self.move_held(ctx, &stop.id, Some(price))
    }

    /// The next write, planned on the snapshot in `ctx`.
    pub fn next(&mut self, ctx: &mut PassContext<'_, '_>) -> PassStep {
        let step = self.next_step(ctx);
        self.rearm_once_ended(ctx, &step);
        step
    }

    /// TS maintainSide's `finally`. A tighten before an opening is no maintenance pass there either.
    fn rearm_once_ended(&self, ctx: &mut PassContext<'_, '_>, step: &PassStep) {
        if matches!(step, PassStep::Finished) && self.tighten.is_none() {
            ctx.maintainer.rearm_waits(&self.k, &self.m, ctx.now);
        }
    }

    fn next_step(&mut self, ctx: &mut PassContext<'_, '_>) -> PassStep {
        if !ctx.view.orders_loaded {
            return PassStep::Finished;
        }
        let step = self.advance(ctx);
        if let PassStep::Send(action) = &step {
            self.record_sent(ctx, action);
        }
        step
    }

    /// The outcome of the write `next` asked for; then the following step.
    pub fn resolve(&mut self, ctx: &mut PassContext<'_, '_>, result: SendResult) -> PassStep {
        self.record_answer(ctx, &result);
        let step = self.settle(ctx, result);
        self.rearm_once_ended(ctx, &step);
        step
    }

    /// TEAL-631: the write as sent. A replacement is the placement of a stop's replacement.
    fn record_sent(&mut self, ctx: &mut PassContext<'_, '_>, action: &Action) {
        let (write, from) = match action {
            Action::Amend {
                order,
                price,
                amount,
            } => (
                (
                    if price.is_some() {
                        WriteAction::Amend
                    } else {
                        WriteAction::Resize
                    },
                    WriteDetails {
                        price: *price,
                        size: *amount,
                        order_id: Some(order.id.clone()),
                        ..WriteDetails::default()
                    },
                ),
                stop_trigger_of(order),
            ),
            Action::PlaceStop { price, amount, .. } => {
                let replacing = match &self.stage {
                    Stage::AwaitReplacement { stop, .. } => Some(stop),
                    _ => None,
                };
                (
                    (
                        if replacing.is_some() {
                            WriteAction::Replace
                        } else {
                            WriteAction::Place
                        },
                        WriteDetails {
                            price: Some(*price),
                            size: Some(*amount),
                            order_id: replacing.map(|stop| stop.id.clone()),
                            ..WriteDetails::default()
                        },
                    ),
                    replacing.and_then(|stop| stop_trigger_of(stop)),
                )
            }
            Action::Cancel { orders } => (
                (
                    WriteAction::Cancel,
                    WriteDetails {
                        order_ids: Some(orders.iter().map(|o| o.id.clone()).collect()),
                        ..WriteDetails::default()
                    },
                ),
                None,
            ),
            Action::Pause { .. } | Action::ReadOrders { .. } | Action::ReadPosition { .. } => {
                return;
            }
        };
        let (kind, details) = write;
        if let Some(side) = AutoStopWhere::of_key(&self.k, ctx.view.exchange_name) {
            let maintainer = &mut *ctx.maintainer;
            maintainer.telemetry.write_sent(
                &self.k,
                &side,
                kind,
                details.clone(),
                ctx.now,
                &mut maintainer.events,
            );
        }
        self.writing = Some((kind, details, from));
    }

    /// TEAL-631: the write's answer, and what an acked move did to the side's stop.
    fn record_answer(&mut self, ctx: &mut PassContext<'_, '_>, result: &SendResult) {
        let Some((kind, details, from)) = self.writing.take() else {
            return;
        };
        let Some(side) = AutoStopWhere::of_key(&self.k, ctx.view.exchange_name) else {
            return;
        };
        let answer = match result {
            SendResult::Done { ids } => WriteAnswer::Acked { ids: ids.clone() },
            SendResult::Failed {
                message,
                may_have_taken_effect,
                fields,
            } => WriteAnswer::Failed {
                error: WriteError::of(fields, message),
                may_have_taken_effect: *may_have_taken_effect,
            },
            SendResult::AccountChanged => WriteAnswer::AccountChanged,
        };
        let acked = matches!(answer, WriteAnswer::Acked { .. });
        let (order_id, to) = (details.order_id.clone(), details.price);
        let maintainer = &mut *ctx.maintainer;
        let now = ctx.now;
        maintainer.telemetry.write_settled(
            &self.k,
            &side,
            kind,
            details,
            answer,
            now,
            &mut maintainer.events,
        );
        if !acked {
            return;
        }
        let of_entry = matches!(self.stage, Stage::AwaitEntryStopAmend { .. });
        if let Some(price) = to.filter(|_| !of_entry) {
            ctx.state
                .note_own_stop_price(&self.account, &self.symbol, self.side, price);
            if let (WriteAction::Amend, Some(id)) = (kind, &order_id) {
                let moving = maintainer.moving_stops.entry(self.k.clone()).or_default();
                moving.retain(|moving| moving.id != *id);
                moving.push(MovingStop::new(id, Some(price), now));
            }
        }
        // a replacement at the stop's own trigger only resized it (a sized stop following an add)
        let same_trigger = from
            .zip(to)
            .is_some_and(|(from, to)| (to - from).abs() <= from.abs() * 1e-9);
        let event = match (kind, to) {
            (WriteAction::Resize, _) => LifecycleEvent::Resized,
            (WriteAction::Replace, _) if same_trigger => LifecycleEvent::Resized,
            (WriteAction::Amend | WriteAction::Replace, Some(to)) => {
                let tighter = from.is_none_or(|from| match self.side {
                    PositionSide::Long => to > from,
                    PositionSide::Short => to < from,
                });
                if tighter {
                    LifecycleEvent::Tightened
                } else {
                    LifecycleEvent::Loosened
                }
            }
            _ => return,
        };
        let to = (event != LifecycleEvent::Resized).then_some(to).flatten();
        maintainer.telemetry.lifecycle(
            &self.k,
            &side,
            event,
            order_id,
            from.filter(|_| to.is_some()),
            to,
            None,
            None,
            now,
            &mut maintainer.events,
        );
    }

    fn advance(&mut self, ctx: &mut PassContext<'_, '_>) -> PassStep {
        loop {
            let step = match std::mem::replace(&mut self.stage, Stage::Done) {
                Stage::Start => {
                    self.prelude(ctx);
                    self.stage = Stage::Stops(0);
                    continue;
                }
                Stage::Stops(index) => self.stop_step(ctx, index),
                Stage::Unneeded(keys) => self.unneeded_step(ctx, keys),
                Stage::Final => self.final_step(ctx),
                Stage::ReplaceCancel { stop, adds, after } => {
                    self.replace_cancel(ctx, stop, &adds, None, after)
                }
                Stage::Finish => {
                    self.finish(ctx, Ok(()));
                    return PassStep::Finished;
                }
                Stage::Done => return PassStep::Finished,
                waiting => {
                    // a send is outstanding: only `resolve` resumes the pass
                    debug_assert!(false, "next called while a send is outstanding");
                    self.stage = waiting;
                    return PassStep::Finished;
                }
            };
            match step {
                Ok(None) => continue,
                Ok(Some(action)) => return PassStep::Send(action),
                Err(error) if self.reprices(ctx, &error) => match self.plan_step(ctx) {
                    Some(step) => return step,
                    None => continue,
                },
                Err(error) => {
                    self.finish(ctx, Err(error));
                    return PassStep::Finished;
                }
            }
        }
    }

    fn settle(&mut self, ctx: &mut PassContext<'_, '_>, result: SendResult) -> PassStep {
        if result == SendResult::AccountChanged {
            if self.tighten.is_some() {
                self.tighten = Some(Some(TightenResult::Retired));
            }
            self.stage = Stage::Done;
            return PassStep::Finished;
        }
        let (k, m, now) = (self.k.clone(), self.m.clone(), ctx.now);
        self.note_move_answer(ctx, &result);
        let outcome = match std::mem::replace(&mut self.stage, Stage::Done) {
            Stage::AwaitAmend(after) => match (result, self.growing.take()) {
                // an answer that leaves the outcome open is read again first: a part beside it could be one
                // too many
                (
                    SendResult::Failed {
                        message,
                        may_have_taken_effect: false,
                        ..
                    },
                    Some((id, uncovered)),
                ) => self.growth_refused(ctx, &id, Param::Text(message), uncovered, after),
                (
                    SendResult::Failed {
                        message,
                        may_have_taken_effect,
                        fields,
                    },
                    _,
                ) => Err(PassError::Move(WriteFailure::sent(
                    message,
                    may_have_taken_effect,
                    &fields,
                ))),
                (_, grown) => {
                    if let Some((id, _)) = grown {
                        ctx.maintainer.refused_growths.remove(&side_entry(&k, &id));
                    }
                    Ok(after)
                }
            },
            Stage::AwaitEntryStopAmend {
                stop,
                entry,
                own_entry,
                after,
            } => {
                // TS submitOrderAmend: without this the new entry's stop reads as the trader's
                if let (SendResult::Done { ids }, Some(old)) = (&result, own_entry) {
                    let mut entries = ids.clone();
                    entries.retain(|id| *id != old && *id != stop.id);
                    if !entries.is_empty() {
                        ctx.state
                            .remember_own_auto_stop_entries(&entries, &self.account, now);
                    }
                }
                if let SendResult::Failed {
                    message,
                    may_have_taken_effect,
                    fields,
                } = result
                {
                    ctx.maintainer.failed_moves.insert(k.clone());
                    self.landed = false;
                    let part_filled = !may_have_taken_effect && says_part_filled(&message);
                    let error = WriteFailure::sent(message, may_have_taken_effect, &fields);
                    if part_filled {
                        let refusal = PartFilledRefusal {
                            entry,
                            error: error.clone(),
                        };
                        ctx.maintainer
                            .part_filled_refusals
                            .insert(side_entry(&k, &stop.id), refusal);
                    }
                    if self.entry_stop_failure.is_none() {
                        self.entry_stop_failure = Some(error);
                        // a part-filled entry's refusal waits on the entry, not as a move
                        let nth = self.refused_moves.len().checked_sub(1);
                        self.entry_stop_refusal = nth.filter(|_| !part_filled);
                    }
                }
                Ok(after)
            }
            Stage::AwaitReplacement {
                stop,
                price,
                size,
                before,
                adds,
                after,
            } => {
                let pending_key = side_entry(&k, &stop.id);
                match result {
                    // the new stop may rest: amending the old one too would leave two
                    SendResult::Failed {
                        may_have_taken_effect: true,
                        ..
                    } => {
                        ctx.maintainer.hold_for_frame(&k, &[], now);
                        let sent = ReplacementSend {
                            price,
                            size,
                            ids: Vec::new(),
                        };
                        ctx.maintainer
                            .note_replacement_sent(pending_key, sent, before, false, now);
                        self.replaced.insert(stop.id.clone());
                        ctx.maintainer.failed_moves.insert(k.clone());
                        self.landed = false;
                        Ok(after)
                    }
                    SendResult::Failed {
                        message, fields, ..
                    } => {
                        let failure = WriteFailure::sent(message, false, &fields);
                        if cannot_amend_stops(ctx.view.exchange_name) {
                            self.back_off_replacement(ctx, failure.reason.clone());
                            let resize = self.refused_moves.last();
                            let resize = resize.is_some_and(|(_, refused)| refused.price.is_none());
                            if let Some(retry) = ctx.maintainer.replace_retry.get_mut(&m) {
                                retry.of_resize = resize;
                            }
                        }
                        Err(PassError::Move(failure))
                    }
                    SendResult::Done { ids } => {
                        for id in &ids {
                            ctx.state.remember_own_auto_stop_on(
                                id,
                                &self.account,
                                &self.symbol,
                                self.side,
                                now,
                            );
                        }
                        ctx.maintainer.hold_for_frame(&k, &ids, now);
                        ctx.maintainer
                            .own_replacements
                            .entry(k.clone())
                            .or_default()
                            .extend(ids.iter().cloned());
                        if ctx.maintainer.arrivals_by_id {
                            ctx.maintainer
                                .replaced_by
                                .entry(pending_key.clone())
                                .or_default()
                                .extend(ids.iter().cloned());
                        }
                        if ctx.maintainer.cancels_once_accepted(ctx.view.exchange_name) {
                            ctx.maintainer
                                .replacement_ids
                                .insert(pending_key.clone(), ids);
                            ctx.maintainer.replaced_pending_cancel.insert(pending_key);
                            self.stage = Stage::ReplaceCancel { stop, adds, after };
                            return self.next_step(ctx);
                        }
                        let sent = ReplacementSend { price, size, ids };
                        ctx.maintainer.note_replacement_sent(
                            pending_key.clone(),
                            sent,
                            before,
                            true,
                            now,
                        );
                        self.replaced.insert(stop.id.clone());
                        let plan = self.fresh(ctx).map(|(plan, _)| plan);
                        if plan.is_some_and(|plan| self.settle_shown(ctx, &stop, &plan, price)) {
                            if ctx
                                .maintainer
                                .replaced_pending_cancel
                                .contains(&pending_key)
                            {
                                self.stage = Stage::ReplaceCancel { stop, adds, after };
                                return self.next_step(ctx);
                            }
                            ctx.maintainer.pass_again(&k);
                        }
                        self.landed = false;
                        Ok(after)
                    }
                    SendResult::AccountChanged => Err(PassError::Retired),
                }
            }
            Stage::AwaitReplaceCancel {
                stop,
                together,
                after,
            } => {
                if matches!(result, SendResult::Done { .. }) {
                    for o in &together {
                        ctx.maintainer
                            .consolidate_cancelled
                            .insert(side_entry(&k, &o.id));
                    }
                }
                let refused = match result {
                    // a cancel refused because the order is already gone has done its job; an
                    // unloaded list proves nothing gone
                    SendResult::Failed {
                        message,
                        may_have_taken_effect,
                        ..
                    } => (!ctx.view.orders_loaded || live_row(&ctx.view, &stop.id).is_some()).then(
                        || {
                            let gone = says_order_gone(&message);
                            (Param::Text(message), gone, may_have_taken_effect)
                        },
                    ),
                    _ => None,
                };
                if let Some((error, gone, unknown)) = refused.clone()
                    && !cannot_amend_stops(ctx.view.exchange_name)
                {
                    // both rest, so the side is covered: the old one is only a stop it does not need, and holds nothing up
                    let key = side_entry(&k, &stop.id);
                    ctx.maintainer.replaced_pending_cancel.remove(&key);
                    let (at, reason) = (self.replacing_at, Param::reason(error));
                    let said = messages::auto_cancel_failed(&self.symbol, self.side, at, reason);
                    if self.cancel_not_taken(ctx, &stop, said, gone, unknown) {
                        return self.read_orders(Some(after));
                    }
                    return self.after(ctx, Ok(after));
                }
                match refused.map(|(error, ..)| error) {
                    // reduce-only is enforced there: two stops open nothing
                    Some(error) if self.drb_perp(ctx.view.exchange_name) => {
                        Err(self.both_rest(ctx, error))
                    }
                    Some(error) => {
                        self.stage = Stage::AwaitCancelPause { stop, after, error };
                        return PassStep::Send(Action::Pause {
                            delay_ms: REPLACE_CANCEL_RETRY_MS,
                        });
                    }
                    None => Ok(self.old_stop_cancelled(ctx, &stop, after)),
                }
            }
            Stage::AwaitCancelPause { stop, after, error } => {
                if live_row(&ctx.view, &stop.id).is_none() {
                    Ok(self.old_stop_cancelled(ctx, &stop, after))
                } else if !ctx.settings_current {
                    Err(self.both_rest(ctx, error))
                } else {
                    let orders = vec![Rc::clone(&stop)];
                    self.stage = Stage::AwaitCancelAgain { stop, after };
                    let action = Action::Cancel { orders };
                    self.record_sent(ctx, &action);
                    return PassStep::Send(action);
                }
            }
            Stage::AwaitCancelAgain { stop, after } => match result {
                SendResult::Failed { message, .. } => {
                    self.stage = Stage::AwaitTakeBackRead {
                        stop,
                        after,
                        error: Param::Text(message),
                    };
                    return PassStep::Send(Action::ReadOrders {
                        symbol: self.symbol.clone(),
                    });
                }
                _ => Ok(self.old_stop_cancelled(ctx, &stop, after)),
            },
            Stage::AwaitTakeBackRead { stop, after, error } => {
                let proven = matches!(result, SendResult::Done { .. });
                match live_row(&ctx.view, &stop.id).cloned() {
                    None => Ok(self.old_stop_cancelled(ctx, &stop, after)),
                    Some(old) => {
                        let added = self.replacements_of(ctx, &stop);
                        if !proven
                            || !ctx.settings_current
                            || !is_working(&old)
                            || !added
                                .iter()
                                .all(|new| self.covers_as_tightly(ctx, &old, new))
                        {
                            Err(self.both_rest(ctx, error))
                        } else if added.is_empty() {
                            Err(self.taken_back(ctx, &stop, &added, error))
                        } else {
                            let action = Action::Cancel {
                                orders: added.clone(),
                            };
                            self.stage = Stage::AwaitTakeBack { stop, added, error };
                            self.record_sent(ctx, &action);
                            return PassStep::Send(action);
                        }
                    }
                }
            }
            Stage::AwaitTakeBack { stop, added, error } => Err(match result {
                SendResult::Failed { message, .. } => self.both_rest(ctx, Param::Text(message)),
                _ => self.taken_back(ctx, &stop, &added, error),
            }),
            Stage::AwaitUnneeded(stop, keys) => {
                let key = side_entry(&k, &stop.id);
                let after = After::Unneeded(keys);
                match result {
                    SendResult::Failed {
                        message,
                        may_have_taken_effect,
                        ..
                    } => {
                        if live_row(&ctx.view, &stop.id).is_some() {
                            let gone = says_order_gone(&message);
                            let reason = Param::reason(Param::Text(message));
                            let (symbol, side) = (self.symbol.clone(), self.side);
                            let replaced = ctx.maintainer.replacement_ids.contains_key(&key);
                            let said = if replaced {
                                messages::auto_cancel_failed(
                                    &symbol,
                                    side,
                                    self.replacing_at,
                                    reason,
                                )
                            } else {
                                let at = stop_trigger_of(&stop).unwrap_or(stop.price);
                                messages::auto_unneeded_stop(&symbol, side, at, reason)
                            };
                            if self.cancel_not_taken(ctx, &stop, said, gone, may_have_taken_effect)
                            {
                                return self.read_orders(Some(after));
                            }
                        }
                    }
                    _ => {
                        // taken: sent again only if a list still shows it after the wait every write has
                        if ctx.maintainer.is_unneeded(&key) {
                            let taken = Unneeded {
                                delay: MOVE_RETRY_MS / 2.0,
                                retry_at: now + WHOLE_PENDING_MS,
                                ..Unneeded::default()
                            };
                            ctx.maintainer.set_unneeded(&key, taken);
                        }
                        ctx.maintainer.recheck_after(&k, WHOLE_PENDING_MS);
                    }
                }
                Ok(after)
            }
            Stage::AwaitLeftovers(left) => return self.leftovers_answered(ctx, &left, result),
            Stage::AwaitFlatProof(left) => {
                let proven = matches!(result, SendResult::Done { .. });
                return self.flat_answered(ctx, left, proven);
            }
            Stage::AwaitOutlived(left) => return self.outlived_answered(ctx, &left, result),
            Stage::AwaitUnneededRead(after) => {
                if matches!(result, SendResult::Done { .. }) {
                    ctx.maintainer.orders_proven(&k);
                }
                // every check again, on whatever the read left
                ctx.maintainer.pass_again(&k);
                match after {
                    Some(after) => Ok(after),
                    None => return PassStep::Finished,
                }
            }
            Stage::AwaitMovingRead => {
                if matches!(result, SendResult::Done { .. }) {
                    // the list is as the exchange has it now: only the price it shows counts
                    for moving in ctx.maintainer.moving_stops.entry(k.clone()).or_default() {
                        (moving.moved_to, moving.proven) = (None, moving.read);
                        moving.holds = false;
                    }
                    // a stop it shows open again is judged like any other
                    ctx.maintainer.pass_again(&k);
                }
                Ok(After::Unneeded(Vec::new()))
            }
            Stage::AwaitExtras(extras) => match result {
                SendResult::Failed { message, .. } => {
                    // the extras still rest beside the one stop: over-covered, never uncovered
                    ctx.maintainer
                        .back_off_consolidation(&k, &m, WriteAction::Cancel, now);
                    self.refused = Some(RefusedWrite::Consolidation);
                    let message = Param::Text(message);
                    let venue = ctx.view.exchange_name;
                    let may_open = cannot_amend_stops(venue) && !self.drb_perp(venue);
                    Err(if may_open {
                        PassError::StopsTooLarge(message)
                    } else {
                        PassError::ExtraStopsKept(message)
                    })
                }
                _ => {
                    ctx.maintainer.forget_consolidation(&m);
                    for o in &extras {
                        ctx.maintainer
                            .consolidate_cancelled
                            .insert(side_entry(&k, &o.id));
                    }
                    Ok(After::Done)
                }
            },
            Stage::AwaitShrink => match result {
                SendResult::Failed {
                    message,
                    may_have_taken_effect,
                    fields,
                } => {
                    // the part keeps its size: over-covered, never uncovered
                    ctx.maintainer
                        .back_off_consolidation(&k, &m, WriteAction::Resize, now);
                    self.refused = Some(RefusedWrite::Consolidation);
                    Err(PassError::Move(WriteFailure::sent(
                        message,
                        may_have_taken_effect,
                        &fields,
                    )))
                }
                _ => {
                    ctx.maintainer.forget_consolidation(&m);
                    Ok(After::Done)
                }
            },
            Stage::AwaitSideStop {
                before,
                price,
                amount,
                whole_tpsl_visible,
                part,
            } => {
                let sent = SentSideStop {
                    before,
                    price,
                    amount,
                    whole_tpsl_visible,
                    part,
                };
                let answered = ctx.maintainer.side_stop_answered(
                    ctx.state,
                    ctx.view,
                    (&self.account, &self.symbol, self.side),
                    &m,
                    sent,
                    &result,
                    now,
                );
                let unprotected =
                    matches!(&result, SendResult::Failed { fields, .. } if fields.unprotected);
                let failure = |reason, unknown| WriteFailure {
                    unknown,
                    unprotected,
                    ..WriteFailure::from(reason)
                };
                match answered {
                    SideStopAnswer::Placed => Ok(After::Done),
                    // it is waited for: nothing says yet that the part has no stop
                    SideStopAnswer::Refused {
                        reason,
                        may_rest: true,
                    } => Err(PassError::Move(WriteFailure {
                        of_placement: true,
                        ..failure(reason, true)
                    })),
                    SideStopAnswer::Refused { reason, .. } => {
                        self.refused = Some(if part {
                            RefusedWrite::Part
                        } else {
                            RefusedWrite::FirstStop
                        });
                        Err(match self.uncovered {
                            Some((uncovered, size)) => PassError::PartUncovered {
                                reason,
                                uncovered,
                                size,
                            },
                            None => PassError::Move(WriteFailure {
                                of_placement: true,
                                ..failure(reason, false)
                            }),
                        })
                    }
                }
            }
            other => {
                self.stage = other;
                return PassStep::Finished;
            }
        };
        self.after(ctx, outcome)
    }

    fn after(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        outcome: Result<After, PassError>,
    ) -> PassStep {
        // Keep the acknowledgement's evidence, then wait for current rows before planning.
        if !ctx.view.orders_loaded {
            return PassStep::Finished;
        }
        match outcome {
            Ok(After::Stop(index)) => {
                self.stage = Stage::Stops(index);
                self.next_step(ctx)
            }
            Ok(After::Unneeded(keys)) => {
                self.stage = Stage::Unneeded(keys);
                self.next(ctx)
            }
            Ok(After::Done) => {
                self.finish(ctx, Ok(()));
                PassStep::Finished
            }
            Err(error) if self.reprices(ctx, &error) => match self.plan_step(ctx) {
                Some(step) => step,
                None => self.next_step(ctx),
            },
            Err(error) => {
                self.finish(ctx, Err(error));
                PassStep::Finished
            }
        }
    }

    /// TS learnBandFromRefusal (TEAL-643). Holds back a price the venue refused for its distance.
    /// True where the refusal taught a nearer band, at most [`MAX_REPRICES_PER_PASS`] times a round:
    /// the round then starts over inside it. An opening's tighten never re-prices.
    fn reprices(&mut self, ctx: &mut PassContext<'_, '_>, error: &PassError) -> bool {
        let (PassError::Move(WriteFailure { reason, .. })
        | PassError::OldStopKept(reason)
        | PassError::ExtraStopsKept(reason)
        | PassError::StopsTooLarge(reason)
        | PassError::PartUncovered { reason, .. }) = error
        else {
            return false;
        };
        let (Param::Text(message), Some(plan), None) = (reason, &self.initial, &self.tighten)
        else {
            return false;
        };
        let Some(reference) = plan.reference else {
            return false;
        };
        if !auto_stop_refused_for_distance(message) {
            return false;
        }
        let (k, m, now) = (&self.k, &self.m, ctx.now);
        let of_placement = match error {
            PassError::Move(failure) => failure.of_placement,
            other => matches!(other, PassError::PartUncovered { .. }),
        };
        let rejected_price =
            ctx.maintainer
                .hold_refused_price(k, message, of_placement, &plan.market, now);
        if self.repriced >= MAX_REPRICES_PER_PASS {
            return false;
        }
        let Some(learned) = auto_stop_move_after_refusal(&AutoStopRefusalInput {
            is_long: self.side == PositionSide::Long,
            reference,
            message: message.clone(),
            rejected_price,
            max_adverse_move_bps: ctx.state.learned_auto_stop_band(
                &self.account,
                &self.symbol,
                self.side,
            ),
        }) else {
            return false;
        };
        ctx.state
            .learn_auto_stop_band(&self.account, &self.symbol, self.side, learned);
        let maintainer = &mut *ctx.maintainer;
        maintainer.clear_first_stop(m);
        maintainer.part_refusals.remove(m); // a growth part re-prices at once too
        // TS applySide's catch: the move failed until a later one lands
        if self.moving {
            maintainer.failed_moves.insert(k.clone());
        }
        if let Some(at) = AutoStopWhere::of_key(k, ctx.view.exchange_name) {
            maintainer.telemetry.repriced_to_band(
                k,
                &at,
                rejected_price,
                learned,
                message,
                now,
                &mut maintainer.events,
            );
        }
        let repriced = self.repriced + 1;
        *self = SidePass::new(&self.account, &self.symbol, self.side, &self.k, &self.m);
        self.repriced = repriced;
        true
    }

    /// TS applySide before its loop: drop records of stops gone, settle frame waits.
    fn prelude(&mut self, ctx: &mut PassContext<'_, '_>) {
        let k = self.k.clone();
        let now = ctx.now;
        let view = ctx.view;
        let maintainer = &mut *ctx.maintainer;
        let in_store: BTreeSet<&str> = view.orders.iter().map(|o| o.id.as_str()).collect();
        let live: BTreeSet<&str> = view
            .orders
            .iter()
            .filter(|o| is_working(o) || o.status == OrderStatus::Canceling)
            .map(|o| o.id.as_str())
            .collect();
        let prefix = format!("{k}:");
        let gone = |key: &String| {
            key.strip_prefix(&prefix)
                .is_some_and(|id| !live.contains(id))
        };
        maintainer.unseen_replacements.retain(|key, _| !gone(key));
        if let Some(moving) = maintainer.moving_stops.get_mut(&k) {
            let row = |id: &str| view.orders.iter().find(|o| o.id == id);
            moving.retain(|moving| match row(&moving.id) {
                Some(row) => row.status == OrderStatus::Updating,
                None => moving.holds, // one that vanished while it was waited for is looked for first
            });
        }
        let dropped: Vec<String> = maintainer
            .replaced_pending_cancel
            .iter()
            .filter(|key| gone(key))
            .cloned()
            .collect();
        for key in dropped {
            maintainer.replaced_pending_cancel.remove(&key);
            maintainer.cancel_accepted.remove(&key);
            maintainer.replacement_ids.remove(&key);
        }
        let dropped = maintainer.unneeded.iter().map(|(key, _)| key);
        let dropped: Vec<String> = dropped.filter(|key| gone(key)).cloned().collect();
        for key in dropped {
            maintainer.needed_again(&key);
        }
        maintainer.consolidate_cancelled.retain(|key| !gone(key));
        let market = self
            .initial
            .as_ref()
            .map(|plan| plan.market.clone())
            .expect("a pass applies only a priced plan");
        maintainer.settle_frame_waits(
            ctx.state,
            &self.account,
            &k,
            &self.symbol,
            self.side,
            &market,
            &view,
            keeps_full_stop_on(view.exchange_name),
            now,
        );
        let maintainer = &mut *ctx.maintainer;
        let awaiting = maintainer
            .awaiting_frame
            .get(&k)
            .cloned()
            .unwrap_or_default();
        if let Some(own) = maintainer.own_replacements.get_mut(&k) {
            own.retain(|id| in_store.contains(id.as_str()) || awaiting.contains(id));
        }
        let holding = maintainer.whole_pending(&k, now);
        if !holding && let Some(awaiting) = maintainer.awaiting_frame.get_mut(&k) {
            awaiting.clear(); // the wait is over: what never showed is not waited for again
        }
        self.pending_before_pass = holding
            && maintainer
                .awaiting_frame
                .get(&k)
                .is_some_and(|awaiting| !awaiting.is_empty());
        if let Some(retry) = maintainer.replace_retry.get_mut(&self.m) {
            retry.wanted = false;
        }
        // an uncovered part comes before any price move there: a refused move ends the pass, which
        // left it uncovered (TEAL-1074)
        let refused_for = maintainer
            .part_refusals
            .get(&self.m)
            .or(maintainer.first_stop_refusals.get(&self.m))
            .map_or(0.0, |refusal| refusal.retry_at - now);
        let covers_first = cannot_amend_stops(view.exchange_name)
            && self.tighten.is_none()
            && refused_for <= 0.0
            && self
                .initial
                .as_ref()
                .is_some_and(|plan| plan.shown && self.coverage_of(ctx, plan) == Ordering::Less);
        if covers_first {
            self.landed = false;
            self.stop_ids.clear();
        }
    }

    fn drb_perp(&self, exchange_name: &str) -> bool {
        self.initial
            .as_ref()
            .is_some_and(|plan| is_coinbase_drb_perp(exchange_name, &plan.market.symbol))
    }

    /// TS sizeToCover. The native size the side's sized stop covers: 0 where it keeps a whole one,
    /// `None` while the position is unread.
    fn size_to_cover(
        &self,
        view: &StoreView<'_>,
        plan: &SidePlan,
        keeps_sized: bool,
    ) -> Option<f64> {
        let position = view
            .positions
            .iter()
            .map(|row| &row.position)
            .find(|p| p.symbol == self.symbol && p.side == self.side);
        match (auto_stop_venue_support(view.exchange_name), position) {
            (AutoStopVenueSupport::Supported { stop, .. }, Some(position))
                if stop == AutoStopKind::Sized || keeps_sized =>
            {
                native_position_size(position, &plan.market)
            }
            _ => Some(0.0),
        }
    }

    /// TS coverageOf. How the side's own stops compare with the position.
    fn coverage_of(&self, ctx: &PassContext<'_, '_>, plan: &SidePlan) -> Ordering {
        let size = self
            .size_to_cover(&ctx.view, plan, self.keeps_sized(ctx, plan))
            .unwrap_or(0.0);
        let covered = self.own_parts(ctx, plan).covered;
        if (covered - size).abs() <= 1e-9 * size {
            Ordering::Equal
        } else if covered < size {
            Ordering::Less
        } else {
            Ordering::Greater
        }
    }

    /// The side's own resting stops cover its whole position, also where the venue wants one stop.
    fn held_where_it_rests(&self, ctx: &PassContext<'_, '_>, plan: &SidePlan) -> bool {
        let positions = ctx.view.positions.iter().map(|row| &row.position);
        let size = positions
            .filter(|p| p.symbol == self.symbol && p.side == self.side)
            .find_map(|position| native_position_size(position, &plan.market));
        size.is_some_and(|size| self.own_parts(ctx, plan).covered >= size * (1.0 - 1e-9))
    }

    /// TS backOffReplacement.
    fn back_off_replacement(&self, ctx: &mut PassContext<'_, '_>, message: Param) {
        ctx.maintainer.replace_backoff(
            &self.k,
            &self.m,
            REPLACE_RETRY_MS,
            FIRST_STOP_MAX_BACKOFF_MS,
            message,
            ctx.now,
        );
    }

    /// TS stillBoth.
    fn still_both(&self, exchange_name: &str, reason: Param) -> PassError {
        if self.drb_perp(exchange_name) {
            PassError::OldStopKept(reason)
        } else {
            PassError::StopsTooLarge(reason)
        }
    }

    /// TS bothRest. Looked at again far sooner than a refused replacement.
    fn both_rest(&self, ctx: &mut PassContext<'_, '_>, reason: Param) -> PassError {
        ctx.maintainer.replace_backoff(
            &self.k,
            &self.m,
            MOVE_RETRY_MS,
            MOVE_RETRY_MAX_MS,
            reason.clone(),
            ctx.now,
        );
        self.still_both(ctx.view.exchange_name, reason)
    }

    /// The old stop's cancel landed, or it is gone. The record stays until a frame drops the row.
    fn old_stop_cancelled(
        &self,
        ctx: &mut PassContext<'_, '_>,
        stop: &Order,
        after: After,
    ) -> After {
        ctx.maintainer.replace_retry.remove(&self.m);
        ctx.maintainer
            .cancel_accepted
            .insert(side_entry(&self.k, &stop.id));
        after
    }

    /// The rows still shown of what `stop` was replaced with.
    fn replacements_of(&self, ctx: &PassContext<'_, '_>, stop: &Order) -> Vec<Rc<Order>> {
        ctx.maintainer
            .replacement_ids
            .get(&side_entry(&self.k, &stop.id))
            .into_iter()
            .flatten()
            .filter_map(|id| live_row(&ctx.view, id).cloned())
            .collect()
    }

    /// Whether `old` rests at least as near as `new`, and for at least its size.
    fn covers_as_tightly(&self, ctx: &PassContext<'_, '_>, old: &Order, new: &Order) -> bool {
        let at = stop_trigger_of(old);
        let market = ctx.view.market;
        stop_trigger_of(new).is_some_and(|trigger| {
            market.is_some_and(|market| same_price(at, trigger, market))
                || loosens(self.side, at, trigger)
        }) && ctx.view.remaining_of(old) >= ctx.view.remaining_of(new)
    }

    /// TS cancelAgainOrTakeBack's end: the new stop is gone again and the old one stays the side's.
    fn taken_back(
        &self,
        ctx: &mut PassContext<'_, '_>,
        stop: &Order,
        added: &[Rc<Order>],
        error: Param,
    ) -> PassError {
        let pending_key = side_entry(&self.k, &stop.id);
        let maintainer = &mut *ctx.maintainer;
        for o in added {
            maintainer
                .consolidate_cancelled
                .insert(side_entry(&self.k, &o.id));
        }
        let ids = maintainer
            .replacement_ids
            .remove(&pending_key)
            .unwrap_or_default();
        if let Some(own) = maintainer.own_replacements.get_mut(&self.k) {
            own.retain(|id| !ids.contains(id));
        }
        maintainer.replaced_pending_cancel.remove(&pending_key);
        self.back_off_replacement(ctx, error.clone());
        PassError::Move(error.into())
    }

    /// TS: heldStopPrice (TEAL-1071). The price a pass moves or places the side's stop at. While the trade there may
    /// be the next one, a planned price farther than auto stop loss's own nearest stop is the closed trade's. The
    /// same where the price may be looser than the trade's max loss (`loosens_none`, TEAL-1135).
    fn held_stop_price(&self, ctx: &PassContext<'_, '_>, plan: &SidePlan, planned: f64) -> f64 {
        let (account, symbol) = (&self.account, &self.symbol);
        if !plan.loosens_none
            && !ctx.state.may_be_next_trade(account, symbol, self.side)
            && !ctx.view.count_may_be_low
        {
            return planned;
        }
        plan.stops
            .iter()
            .filter(|o| !is_working_entry_leg(ctx.state, o, ctx.view.orders, &self.account))
            .filter_map(|o| stop_trigger_of(o))
            .fold(planned, |price, at| {
                if loosens(self.side, Some(at), price) {
                    at
                } else {
                    price
                }
            })
    }

    /// TS: placedStopPrice (TEAL-1162). The price a new stop is placed at. Where only a saved max loss with
    /// no currency has a price, none is placed farther than the last one written, though that one is gone.
    fn placed_stop_price(&self, ctx: &PassContext<'_, '_>, plan: &SidePlan, planned: f64) -> f64 {
        let held = self.held_stop_price(ctx, plan, planned);
        plan.current_refusal
            .as_ref()
            .and_then(|_| {
                ctx.state
                    .last_own_stop_price(&self.account, &self.symbol, self.side)
            })
            .filter(|last| loosens(self.side, Some(*last), held))
            .unwrap_or(held)
    }

    /// Keeps what a move or resize was refused with, or ends its hold once the exchange took it.
    fn note_move_answer(&mut self, ctx: &mut PassContext<'_, '_>, result: &SendResult) {
        let Some((key, price, position)) = self.asking.take() else {
            return;
        };
        let SendResult::Failed {
            message,
            may_have_taken_effect,
            fields,
        } = result
        else {
            ctx.maintainer.move_holds.remove(&key);
            return;
        };
        // these wait on something else: the new stop's row, or the part-filled entry (TEAL-1086)
        let waits_elsewhere = match self.stage {
            Stage::AwaitReplacement { .. } => *may_have_taken_effect,
            Stage::AwaitEntryStopAmend { .. } => {
                !may_have_taken_effect && says_part_filled(message)
            }
            _ => false,
        };
        if waits_elsewhere {
            ctx.maintainer.move_holds.remove(&key);
            return;
        }
        let refused = RefusedMove {
            price,
            position,
            error: WriteFailure::sent(message.clone(), *may_have_taken_effect, fields),
        };
        self.refused_moves.push((key, refused));
    }

    fn note_asking(&mut self, ctx: &PassContext<'_, '_>, id: &str, price: Option<f64>) {
        let key = move_key(&self.k, id, price);
        self.asking = Some((key, price, self.position_now(ctx)));
    }

    fn position_now(&self, ctx: &PassContext<'_, '_>) -> Option<f64> {
        self.position_size(&ctx.view, &self.initial.as_ref()?.market)
    }

    /// The position grew since the move held under `key` was asked.
    fn grew_since(&self, ctx: &PassContext<'_, '_>, key: &str) -> bool {
        let held = ctx.maintainer.move_holds.get(key);
        matches!(
            (held.and_then(|held| held.refused.position), self.position_now(ctx)),
            (Some(then), Some(now)) if now > then * (1.0 + 1e-9)
        )
    }

    /// The position grew since stop `id`'s move was refused, and `price` is tighter than the one
    /// refused. A resize (`None`) needs only the growth.
    fn outgrew_refusal(&self, ctx: &PassContext<'_, '_>, id: &str, price: Option<f64>) -> bool {
        let key = move_key(&self.k, id, price);
        let held = ctx.maintainer.move_holds.get(&key);
        let was = held.and_then(|held| held.refused.price);
        let tighter = price
            .zip(was)
            .is_none_or(|(price, was)| loosens(self.side, Some(price), was));
        tighter && self.grew_since(ctx, &key)
    }

    /// Whether a refused move or resize still waits (TEAL-1176). A held one keeps the side's warning
    /// and its growing wait. An opening's tighten is not held: its answer decides that opening.
    fn move_held(&mut self, ctx: &mut PassContext<'_, '_>, id: &str, price: Option<f64>) -> bool {
        if self.tighten.is_some() || self.outgrew_refusal(ctx, id, price) {
            return false;
        }
        let key = move_key(&self.k, id, price);
        let Some(held) = ctx.maintainer.move_holds.get(&key) else {
            return false;
        };
        let left = held.retry_at - ctx.now;
        if left <= 0.0 {
            return false;
        }
        let error = &held.refused.error;
        self.held_error.get_or_insert_with(|| error.clone());
        // an earlier wait may have used up the retry this one needs
        ctx.maintainer.events.push(Event::RetryAfter {
            k: self.k.clone(),
            delay_ms: left,
        });
        // only a stop left at the wrong price makes openings count on the stops where they rest
        if price.is_some() {
            self.landed = false;
            ctx.maintainer.failed_moves.insert(self.k.clone());
        }
        true
    }

    /// No failed move: the host says why the stop waits, once it has for a while.
    fn wait_for_price(&mut self, ctx: &mut PassContext<'_, '_>) {
        self.landed = false;
        self.waits_for_price = true;
        ctx.maintainer.recheck_after(&self.k, OLD_PRICE_LOOK_MS);
        ctx.maintainer.events.push(Event::MoveWaitsForPrice {
            symbol: self.symbol.clone(),
            side: self.side,
        });
    }

    /// Each move just refused is held for its own growing wait, so an entry's stop never stretches the
    /// wait of the position's own. A pass that failed at anything else waits as the side does.
    fn hold_refused_moves(&mut self, ctx: &mut PassContext<'_, '_>, open: Option<bool>) {
        if self.refused_moves.is_empty() {
            return ctx.maintainer.retry_move(&self.k, open);
        }
        ctx.maintainer.note_failed_side(&self.k, open);
        for (key, refused) in self.refused_moves.drain(..) {
            let last = ctx.maintainer.move_holds.get(&key).map(|held| held.delay);
            let delay = next_retry_delay(last);
            let held = MoveHold {
                delay,
                retry_at: ctx.now + delay,
                refused,
            };
            ctx.maintainer.move_holds.insert(key, held);
            ctx.maintainer.events.push(Event::RetryAfter {
                k: self.k.clone(),
                delay_ms: delay,
            });
        }
    }

    /// TS applySide's loop over the stops the pass started with.
    fn stop_step(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        index: usize,
    ) -> Result<Option<Action>, PassError> {
        let Some(id) = self.stop_ids.get(index).cloned() else {
            // last, so that a cancel of one the side does not need never holds up a move
            let prefix = format!("{}:", self.k);
            let late = ctx.maintainer.unneeded.iter().map(|(key, _)| key);
            let late = late.filter(|key| key.starts_with(&prefix)).cloned();
            self.stage = Stage::Unneeded(late.collect());
            return Ok(None);
        };
        let Some((plan, planned)) = self.fresh(ctx) else {
            return self.done(ctx);
        };
        if !ctx.settings_current {
            return self.done(ctx);
        }
        self.stage = Stage::Stops(index + 1);
        let Some(stop) = plan.stops.iter().find(|o| o.id == id).cloned() else {
            return Ok(None);
        };
        let of_entry = ctx
            .state
            .is_resting_entry_stop(&stop, ctx.view.orders, &self.account);
        if of_entry && leaves_entry_stops(ctx.view.exchange_name) {
            return Ok(None);
        }
        let price = if is_working_entry_leg(ctx.state, &stop, ctx.view.orders, &self.account) {
            planned
        } else {
            self.held_stop_price(ctx, &plan, planned)
        };
        let pending_key = side_entry(&self.k, &stop.id);
        if self.replaced.contains(&stop.id) || ctx.maintainer.is_unneeded(&pending_key) {
            return Ok(None);
        }
        // TEAL-692: beside the side's Full stop a standalone stop of its own size is consolidated, never moved
        let gathers = gathers_own_stops(ctx.view.exchange_name);
        let full_kept = plan.whole.as_ref().is_some_and(|whole| is_full_stop(whole))
            && (gathers || keeps_full_stop_on(ctx.view.exchange_name));
        if full_kept
            && plan.whole.as_ref().is_some_and(|whole| whole.id != stop.id)
            && !of_entry
            && (gathers || !is_full_stop(&stop))
        {
            // but the one a whole stop was placed for goes on to its cancel, unless that one never showed (TEAL-1205)
            let maintainer = &*ctx.maintainer;
            let unseen = maintainer.unseen_replacements.get(&pending_key);
            let going_on = unseen.is_some_and(|unseen| {
                !unseen.missed
                    || is_full_stop(&stop)
                        && self
                            .shown_replacement(ctx, &stop, unseen, &plan, price)
                            .is_some()
            }) || maintainer.replaced_pending_cancel.contains(&pending_key);
            if !gathers || !going_on {
                return Ok(None);
            }
        }
        let (k, now) = (self.k.clone(), ctx.now);
        // moved by another session: it may be the trader's now; not moved until a read shows
        if let Some(wait) = ctx.state.auto_stop_move_recheck(&stop, &self.account, now) {
            ctx.maintainer.recheck_after(&k, wait);
            self.landed = false;
            return Ok(None);
        }
        // what replaced it went again before its cancel landed: the old stop may be the only one left (TEAL-1087)
        if ctx
            .maintainer
            .replaced_pending_cancel
            .contains(&pending_key)
            && !cannot_amend_stops(ctx.view.exchange_name)
            && !self.others_stand_in_for(ctx, &stop, &plan, price, price)
        {
            let landed = std::mem::replace(&mut self.landed, false);
            let maintainer = &mut *ctx.maintainer;
            let accepted = maintainer.cancel_accepted.contains(&pending_key);
            // a closed position needs none: `clear_leftovers` cancels it
            if (accepted && maintainer.whole_pending(&k, now)) || (!plan.shown && !of_entry) {
                self.replaced.insert(stop.id.clone());
                return Ok(None);
            }
            maintainer.replaced_pending_cancel.remove(&pending_key);
            maintainer.replacement_ids.remove(&pending_key);
            maintainer.cancel_accepted.remove(&pending_key);
            // else judged here as any stop
            if accepted {
                // that cancel may have landed and the list be behind: one more pass before the stop is judged
                maintainer.pass_again(&k);
                self.replaced.insert(stop.id.clone());
                return Ok(None);
            }
            self.landed = landed;
        }
        let at = stop_trigger_of(&stop);
        // an entry's leg too, which `held_stop_price` leaves alone: it may already protect what filled (TEAL-1099).
        // Before the pending replacements: one of them placed again at this price would loosen the stop as an amend does.
        // No recheck for the count: what proves it wakes the resident (TEAL-1150)
        if (plan.loosens_none || ctx.view.count_may_be_low) && loosens(self.side, at, price) {
            return Ok(None);
        }
        // one that never showed is only looked for: the stop is judged as it rests
        let unseen = ctx.maintainer.unseen_replacements.get(&pending_key);
        if ctx
            .maintainer
            .replaced_pending_cancel
            .contains(&pending_key)
            || unseen.is_some_and(|unseen| {
                !unseen.missed
                    || self
                        .shown_replacement(ctx, &stop, unseen, &plan, price)
                        .is_some()
            })
        {
            return self.replace(ctx, stop, price, &plan, None, After::Stop(index + 1));
        }
        let clamped = matches!(&plan.result, AutoStopOrRefused::Price(at)
            if at.clamped_by_liquidation || at.clamped_by_venue_band);
        if same_price(at, price, &plan.market) {
            return Ok(None);
        }
        // one whole stop is already on its way for all of them (TEAL-1205)
        if gathers && !is_full_stop(&stop) && self.gathering_for(ctx, &stop, &plan, price) {
            self.landed = false;
            return Ok(None);
        }
        if self.candidate_legs.is_none() && !clamped && keeps_standing_stop(self.side, at, planned)
        {
            return Ok(None);
        }
        let hold_left = ctx.maintainer.tighten_seen_hold_left(&k, now);
        if loosens(self.side, at, price)
            && (ctx.maintainer.loosening_held(&k, now) || hold_left > 0.0)
        {
            let until = ctx
                .maintainer
                .no_loosen_until
                .get(&k)
                .copied()
                .unwrap_or(now);
            ctx.maintainer
                .recheck_after(&k, math_max(until - now, hold_left));
            return Ok(None);
        }
        if ctx.view.price_is_old {
            self.wait_for_price(ctx);
            return Ok(None);
        }
        if cannot_amend_stops(ctx.view.exchange_name) {
            // the shrink in `final_step` replaces a stop once, at its new price and size (TEAL-1074)
            if self.tighten.is_none()
                && loosens(self.side, at, price)
                && self.coverage_of(ctx, &plan) == Ordering::Greater
            {
                return Ok(None);
            }
            let of_resize = ctx.maintainer.replace_retry.get(&self.m);
            let of_resize = of_resize.is_some_and(|retry| retry.of_resize);
            let tighter = at.is_some_and(|at| loosens(self.side, Some(price), at));
            if ctx.maintainer.replacement_held(&k, &self.m, now)
                && !(of_resize && tighter)
                && !self.outgrew_refusal(ctx, &stop.id, Some(price))
            {
                self.landed = false;
                return Ok(None);
            }
        } else if self.move_held(ctx, &stop.id, Some(price)) {
            self.own_move_held |= !of_entry;
            return Ok(None);
        }
        if places_before_cancel(ctx.view.exchange_name) {
            return self.replace(ctx, stop, price, &plan, None, After::Stop(index + 1));
        }
        let smaller = if of_entry {
            None
        } else {
            self.sized_down(&ctx.view, &plan, &stop)
        };
        // it stays as it is, and a stop of its own at this price goes beside it below (TEAL-1535)
        if smaller.is_some() && shares_size(&ctx.view, &stop) {
            return Ok(None);
        }
        let entry = entry_standing(&stop, ctx.view.orders);
        // refused while its entry is part-filled: not sent again until that entry changes (TEAL-1086)
        if let Some(refused) = ctx.maintainer.part_filled_refusals.get(&pending_key)
            && of_entry
            && refused.entry == entry
        {
            self.entry_stop_failure
                .get_or_insert_with(|| refused.error.clone());
            ctx.maintainer.failed_moves.insert(k);
            self.landed = false;
            return Ok(None);
        }
        ctx.maintainer.part_filled_refusals.remove(&pending_key);
        ctx.maintainer.note_own_write(&k, price, now);
        self.note_asking(ctx, &stop.id, Some(price));
        let after = After::Stop(index + 1);
        self.stage = if of_entry {
            let parent = ctx
                .view
                .orders
                .iter()
                .find(|o| Some(&o.id) == stop.parent_id.as_ref());
            let own_entry = parent
                .filter(|o| ctx.state.is_own_entry(o, &self.account))
                .map(|o| o.id.clone());
            Stage::AwaitEntryStopAmend {
                stop: Rc::clone(&stop),
                entry,
                own_entry,
                after,
            }
        } else {
            Stage::AwaitAmend(after)
        };
        Ok(Some(Action::Amend {
            order: stop,
            price: Some(price),
            amount: smaller,
        }))
    }

    /// TS applySide's cancel of a stop the side does not need, the first of `keys`. It goes only on a current list and
    /// while others cover the position without it; else it is an ordinary stop again.
    fn unneeded_step(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        mut keys: Vec<String>,
    ) -> Result<Option<Action>, PassError> {
        if keys.is_empty() {
            self.moving = false;
            if self.landed {
                ctx.maintainer.failed_moves.remove(&self.k);
            }
            self.stage = Stage::Final;
            return Ok(None);
        }
        let key = keys.remove(0);
        let Some((plan, price)) = self.fresh(ctx) else {
            return self.done(ctx);
        };
        if !ctx.settings_current {
            return self.done(ctx);
        }
        let price = self.held_stop_price(ctx, &plan, price);
        let (k, now) = (self.k.clone(), ctx.now);
        self.stage = Stage::Unneeded(keys.clone());
        let stop = plan.stops.iter().find(|o| side_entry(&k, &o.id) == key);
        // unread; or closed, and then `clear_leftovers` cancels it
        let Some(stop) = stop.filter(|_| plan.shown).cloned() else {
            return Ok(None);
        };
        if let Some(left) = ctx.maintainer.replacement_due(&key, &ctx.view, now) {
            ctx.maintainer.recheck_after(&k, left);
            return Ok(None);
        }
        // of the others, only those at least as near as it count
        let at = stop_trigger_of(&stop).unwrap_or(f64::NAN);
        // what replaced it may rest farther, at a price that is old by now
        let price = if ctx.view.price_is_old { at } else { price };
        if !self.others_stand_in_for(ctx, &stop, &plan, price, at) {
            // one as near that covers less grows below, and this one rests until then
            let own = self.own_stops_now(ctx, &plan);
            if !self.stand_in_for(ctx, &own, &stop, &plan, at, Some(0.0)) {
                ctx.maintainer.needed_again(&key);
                ctx.maintainer.pass_again(&k);
            }
            return Ok(None);
        }
        // an out-of-date positions list cancels nothing; the next current one looks again (TEAL-1099)
        if plan.open != Some(true) {
            return Ok(None);
        }
        if ctx
            .state
            .auto_stop_move_recheck(&stop, &self.account, now)
            .is_some()
        {
            return Ok(None);
        }
        let Some(last) = ctx.maintainer.unneeded_of(&key).cloned() else {
            return Ok(None);
        };
        if ctx.maintainer.awaits_order_list(&key, &ctx.view) {
            // no list since proves it still rests: ask again as the wait grows, and send nothing
            let asks = last.retry_at <= now;
            let delay = if asks {
                next_retry_delay(Some(last.delay))
            } else {
                last.delay
            };
            let retry_at = if asks { now + delay } else { last.retry_at };
            let wait = Unneeded {
                delay,
                retry_at,
                ..last
            };
            ctx.maintainer.set_unneeded(&key, wait);
            ctx.maintainer.recheck_after(&k, retry_at - now);
            if asks {
                self.stage = Stage::AwaitUnneededRead(Some(After::Unneeded(keys)));
                return Ok(Some(Action::ReadOrders {
                    symbol: self.symbol.clone(),
                }));
            }
            return Ok(None);
        }
        let side_now = self.side_now(ctx, &plan.market);
        let changed = last.seen.as_ref().is_some_and(|seen| *seen != side_now);
        // an out-of-date list may still show a stop that is gone, and this one would be the last (TEAL-933)
        let wait = if !lists_current(&ctx.view) {
            WHOLE_PENDING_MS
        } else if changed {
            0.0
        } else {
            last.retry_at - now
        };
        if wait > 0.0 {
            ctx.maintainer.recheck_after(&k, wait);
            return Ok(None);
        }
        self.replacing_at = price;
        self.stage = Stage::AwaitUnneeded(Rc::clone(&stop), keys);
        Ok(Some(Action::Cancel { orders: vec![stop] }))
    }

    /// TS replaceStop, up to its first send: the new stop first, then the old one cancelled.
    /// `size` is TS's explicit size argument.
    fn replace(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        stop: Rc<Order>,
        price: f64,
        plan: &SidePlan,
        size: Option<f64>,
        after: After,
    ) -> Result<Option<Action>, PassError> {
        self.replacing_at = price;
        let k = self.k.clone();
        let pending_key = side_entry(&k, &stop.id);
        let view = ctx.view;
        let resize = size.is_some();
        let size = size.unwrap_or_else(|| self.replacement_size_of(ctx, &stop, plan));
        let whole = is_full_stop(&stop) || gathers_own_stops(view.exchange_name);
        if !size.is_finite() || size < 0.0 || (size == 0.0 && !whole) {
            return Err(PassError::Move(messages::auto_stop_size_unknown().into()));
        }
        if !ctx
            .maintainer
            .replaced_pending_cancel
            .contains(&pending_key)
            && ctx
                .maintainer
                .unseen_replacements
                .contains_key(&pending_key)
        {
            let shown = self.settle_shown(ctx, &stop, plan, price);
            let pending = ctx
                .maintainer
                .replaced_pending_cancel
                .contains(&pending_key);
            if (shown && !pending)
                || (!shown
                    && !self.goes_beside_farther(ctx, &stop, &plan.market, price)
                    && self.waits_unseen(ctx, &pending_key, price, size, plan))
            {
                if shown {
                    // it protects less than the old one: both are ordinary stops now
                    ctx.maintainer.pass_again(&k);
                }
                self.landed = false;
                self.replaced.insert(stop.id.clone());
                return self.continue_after(after);
            }
        }
        let adds = Adds::of(&plan.book, &self.symbol, self.side);
        if !ctx
            .maintainer
            .replaced_pending_cancel
            .contains(&pending_key)
        {
            // a replacement that never showed is not sent again at an old price either
            if view.price_is_old && !resize {
                self.wait_for_price(ctx);
                self.replaced.insert(stop.id.clone());
                return self.continue_after(after);
            }
            // a replacement may already be on its way to a frame: wait for it
            if self.pending_before_pass
                && !self.goes_beside_farther(ctx, &stop, &plan.market, price)
            {
                self.landed = false;
                self.replaced.insert(stop.id.clone());
                return self.continue_after(after);
            }
            // `is_attached` only, as in `place_side_stop`
            let before: BTreeSet<String> = view
                .orders
                .iter()
                .filter(|o| !o.is_attached())
                .map(|o| o.id.clone())
                .collect();
            ctx.maintainer.note_own_write(&k, price, ctx.now);
            let of_position = side_open(&view, &self.symbol, self.side) == Some(true)
                && self.candidate_legs.is_none()
                && !ctx
                    .state
                    .is_resting_entry_stop(&stop, view.orders, &self.account);
            ctx.maintainer.note_sent_for_position(&k, of_position);
            let action = Action::PlaceStop {
                symbol: self.symbol.clone(),
                side: stop.side,
                price,
                amount: size,
                replaces: cannot_amend_stops(view.exchange_name).then(|| stop.id.clone()),
            };
            self.note_asking(ctx, &stop.id, (!resize).then_some(price));
            self.stage = Stage::AwaitReplacement {
                stop,
                price,
                size,
                before,
                adds,
                after,
            };
            return Ok(Some(action));
        }
        self.replace_cancel(ctx, stop, &adds, Some((plan, price)), after)
    }

    /// TS: replacementSizeOf. What a replacement for `stop` is sized to; 0 for a whole one.
    fn replacement_size_of(&self, ctx: &PassContext<'_, '_>, stop: &Order, plan: &SidePlan) -> f64 {
        let key = side_entry(&self.k, &stop.id);
        let unseen = ctx.maintainer.unseen_replacements.get(&key);
        match unseen {
            Some(unseen) if !unseen.missed => unseen.sends.last().map_or(0.0, |sent| sent.size),
            _ if is_full_stop(stop) || gathers_own_stops(ctx.view.exchange_name) => 0.0,
            // the position may have changed while the replacement was looked for
            Some(_) if plan.whole.as_ref().is_some_and(|whole| whole.id == stop.id) => {
                let rests = ctx.view.remaining_of(stop);
                match self.position_size(&ctx.view, &plan.market) {
                    Some(size) if plan.open == Some(true) => size,
                    // only an out-of-date list shows that size: it may grow the stop, never shrink it (TEAL-1099)
                    Some(size) => math_max(size, rests),
                    None => rests,
                }
            }
            _ => ctx.view.remaining_of(stop),
        }
    }

    /// TS: sizedDown. A stop the position shrank under is not moved there at its old size, so its move
    /// brings the new one (TEAL-1535). Never for a resting entry's stop, whose size is that entry's.
    fn sized_down(&self, view: &StoreView<'_>, plan: &SidePlan, stop: &Order) -> Option<f64> {
        if !rests_sized(plan, view.exchange_name) || plan.open != Some(true) || is_full_stop(stop) {
            return None;
        }
        let size = self.position_size(view, &plan.market)?;
        (view.remaining_of(stop) > size * (1.0 + 1e-9))
            .then(|| placement_amount_of(view, stop, size))
            .flatten()
    }

    /// TS: isLeftBehind. One that is larger than the position can neither be moved nor cancelled without the
    /// take profit. While it rests farther than `price` it does not count as the side's stop, so another is
    /// placed beside it (TEAL-1535).
    fn is_left_behind(
        &self,
        view: &StoreView<'_>,
        plan: &SidePlan,
        stop: &Order,
        price: f64,
    ) -> bool {
        let at = stop_trigger_of(stop);
        // at an old price it counts where it rests
        !view.price_is_old
            && shares_size(view, stop)
            && self.sized_down(view, plan, stop).is_some()
            && at.is_some()
            && past_price(self.side, at, price, &plan.market)
    }

    /// The exchange clearly refused a larger size: told once and tried again, then the missing part gets a
    /// stop of its own (TEAL-1535).
    fn growth_refused(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        id: &str,
        reason: Param,
        (uncovered, size): (f64, f64),
        after: After,
    ) -> Result<After, PassError> {
        let refusals = ctx
            .maintainer
            .refused_growths
            .entry(side_entry(&self.k, id))
            .or_default();
        *refusals += 1;
        let asked = move_key(&self.k, id, None);
        if *refusals < GROWTH_TRIES {
            // held with it, so the wait keeps saying which part has no stop
            for (_, held) in self
                .refused_moves
                .iter_mut()
                .filter(|(key, _)| *key == asked)
            {
                held.error.uncovered = Some((uncovered, size));
            }
            return Err(PassError::PartUncovered {
                reason,
                uncovered,
                size,
            });
        }
        self.refused_moves.retain(|(key, _)| *key != asked);
        ctx.maintainer.move_holds.remove(&asked);
        ctx.maintainer.pass_again(&self.k);
        Ok(after)
    }

    /// TS: positionSizeOf. The side's native size, where it is read and not 0.
    fn position_size(&self, view: &StoreView<'_>, market: &Market) -> Option<f64> {
        view.positions
            .iter()
            .map(|row| &row.position)
            .find(|p| p.symbol == self.symbol && p.side == self.side)
            .and_then(|position| native_position_size(position, market))
            .filter(|size| *size != 0.0)
    }

    /// TS: shownReplacement. The rows of a replacement sent for `stop`: by id or client id, or by price
    /// and size where the venue named none it lists. Several where the engine split it over the max lot
    /// (Bitrue), and none until all of them show. Of several sends that show, the one that may take the old
    /// stop's place, else the newest. A host whose stops arrive by id takes only rows already known as its own
    /// by price.
    fn shown_replacement(
        &self,
        ctx: &PassContext<'_, '_>,
        stop: &Order,
        unseen: &UnseenReplacement,
        plan: &SidePlan,
        target: f64,
    ) -> Option<(Vec<Rc<Order>>, ReplacementSend)> {
        let (view, account) = (&ctx.view, self.account.as_str());
        let own = ctx.maintainer.own_replacements.get(&self.k);
        let by_id = ctx.maintainer.arrivals_by_id;
        let free: Vec<&Rc<Order>> = view
            .orders
            .iter()
            .filter(|o| {
                o.id != stop.id
                    && is_working(o)
                    && is_loss_stop_for(o, &self.symbol, self.side)
                    && !ctx.state.is_resting_entry_stop(o, view.orders, account)
                    && !self.claimed.contains(&o.id)
                    && !ctx.maintainer.is_unneeded(&side_entry(&self.k, &o.id))
            })
            .collect();
        let rows_of = |sent: &ReplacementSend| -> Vec<Rc<Order>> {
            let is_size = |sum: f64| (sum - sent.size).abs() <= 1e-9 * math_max(1.0, sent.size);
            let named: Vec<Rc<Order>> = free
                .iter()
                .filter(|o| {
                    safe_cex_engine::stop_move::names(
                        &sent.ids,
                        &o.id,
                        o.client_order_id.as_deref(),
                    )
                })
                .map(|o| Rc::clone(o))
                .collect();
            if !named.is_empty() {
                let all = named.len() >= sent.ids.len() || is_size(size_of(view, &named));
                return if all { named } else { Vec::new() };
            }
            let unnamed =
                (unseen.accepted && sent.ids.is_empty()) || cannot_amend_stops(view.exchange_name);
            let alike: Vec<Rc<Order>> = free
                .iter()
                .filter(|o| {
                    !unseen.before.contains(&o.id)
                        && !own.is_some_and(|own| own.contains(&o.id))
                        && ((unnamed && !by_id)
                            || ctx.state.owns_auto_stop(o, view.orders, account, ctx.now))
                        && same_price(stop_trigger_of(o), sent.price, &plan.market)
                })
                .map(|o| Rc::clone(o))
                .collect();
            let one = alike
                .iter()
                .find(|o| (sent.size == 0.0 && is_full_stop(o)) || is_size(view.remaining_of(o)));
            if let Some(one) = one {
                return vec![Rc::clone(one)];
            }
            // only the engine's own split may be known by its sum: elsewhere stops that add up may be the trader's
            if engine_splits_stop(view, sent.size) && is_size(size_of(view, &alike)) {
                alike
            } else {
                Vec::new()
            }
        };
        let mut shown: Vec<(Vec<Rc<Order>>, ReplacementSend)> = unseen
            .sends
            .iter()
            .rev()
            .map(|sent| (rows_of(sent), sent.clone()))
            .filter(|(rows, _)| !rows.is_empty())
            .collect();
        let best = shown
            .iter()
            .position(|(rows, _)| self.stand_in_for(ctx, rows, stop, plan, target, None));
        (!shown.is_empty()).then(|| shown.swap_remove(best.unwrap_or(0)))
    }

    /// TS: settleShown. Takes a replacement that shows: the old stop may be cancelled, unless the new
    /// one protects less than it.
    fn settle_shown(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        stop: &Rc<Order>,
        plan: &SidePlan,
        price: f64,
    ) -> bool {
        let pending_key = side_entry(&self.k, &stop.id);
        let Some(((shown, sent), accepted)) = ctx
            .maintainer
            .unseen_replacements
            .get(&pending_key)
            .and_then(|unseen| {
                let shown = self.shown_replacement(ctx, stop, unseen, plan, price)?;
                Some((shown, unseen.accepted))
            })
        else {
            return false;
        };
        let stands_in = cannot_amend_stops(ctx.view.exchange_name)
            || self.stand_in_for(ctx, &shown, stop, plan, price, None);
        // right by price and still not enough, so it rests too small (Bitrue's rounded parts can), and would again: the
        // send counts as missed, which keeps the old stop, says so, and never sends without end
        if !stands_in
            && shown
                .iter()
                .any(|o| self.near_enough(o, stop, price, &plan.market))
        {
            if let Some(unseen) = ctx.maintainer.unseen_replacements.get_mut(&pending_key) {
                unseen.missed = true;
            }
            return false;
        }
        let old = std::slice::from_ref(stop);
        let outranked: Vec<String> = shown
            .iter()
            .filter(|late| !stands_in && self.stand_in_for(ctx, old, late, plan, price, None))
            .map(|late| side_entry(&self.k, &late.id))
            .collect();
        let ids: Vec<String> = shown.iter().map(|o| o.id.clone()).collect();
        self.claimed.extend(ids.iter().cloned());
        if accepted {
            for id in &ids {
                ctx.state.remember_own_auto_stop_on(
                    id,
                    &self.account,
                    &self.symbol,
                    self.side,
                    ctx.now,
                );
            }
        }
        let maintainer = &mut *ctx.maintainer;
        maintainer
            .own_replacements
            .entry(self.k.clone())
            .or_default()
            .extend(ids.iter().cloned());
        let gathers = gathers_own_stops(ctx.view.exchange_name);
        let is_nearer = |other: &ReplacementSend| {
            gathers && past_price(self.side, Some(sent.price), other.price, &plan.market)
        };
        // one that does not take the old stop's place settles only its own send: the others still count. Nor does one
        // that shows before a nearer one still on its way, which from now on is to replace it (TEAL-1441)
        let mut settled = vec![sent.clone()];
        if let Some(mut unseen) = maintainer.unseen_replacements.remove(&pending_key) {
            if stands_in {
                let (nearer, others) = unseen.sends.into_iter().partition(is_nearer);
                (unseen.sends, settled) = (nearer, others);
                if !unseen.sends.is_empty() {
                    let key = side_entry(&self.k, &ids[0]);
                    maintainer.unseen_replacements.insert(key, unseen);
                }
            } else {
                unseen.sends.retain(|other| *other != settled[0]);
                if !unseen.sends.is_empty() {
                    maintainer
                        .unseen_replacements
                        .insert(pending_key.clone(), unseen);
                }
            }
        }
        let unresolved = has_side_entry(maintainer.unseen_replacements.keys(), &self.k);
        if let Some(awaiting) = maintainer.awaiting_frame.get_mut(&self.k) {
            for id in settled.iter().flat_map(|sent| &sent.ids) {
                awaiting.remove(id);
            }
            if !unresolved {
                awaiting.remove("?");
            }
        }
        if stands_in {
            maintainer.replacement_ids.insert(pending_key.clone(), ids);
            maintainer.replaced_pending_cancel.insert(pending_key);
        } else {
            // moving it would send a stop the side does not need: it goes while the old one, or a better one, rests
            for key in outranked {
                let first = Unneeded {
                    delay: MOVE_RETRY_MS / 2.0,
                    ..Unneeded::default()
                };
                maintainer.set_unneeded(&key, first);
            }
            self.replaced.extend(ids);
        }
        true
    }

    /// Whether `stop` still waits for a replacement no list shows: nothing more is sent for it now.
    /// The list must be current to say one is missing, where TS asks for one more orders read.
    fn waits_unseen(
        &self,
        ctx: &mut PassContext<'_, '_>,
        pending_key: &str,
        price: f64,
        size: f64,
        plan: &SidePlan,
    ) -> bool {
        let (listed, now) = (ctx.view.orders_loaded && !ctx.view.orders_stale, ctx.now);
        let maintainer = &mut *ctx.maintainer;
        let Some(unseen) = maintainer.unseen_replacements.get_mut(pending_key) else {
            return false;
        };
        if !unseen.accepted && !unseen.missed {
            // its outcome was never known: waited for, then taken as not landed
            if !self.pending_before_pass {
                maintainer.unseen_replacements.remove(pending_key);
            }
            return self.pending_before_pass;
        }
        if !unseen.missed {
            let left = unseen.sent_at + WHOLE_PENDING_MS - now;
            if left > 0.0 {
                return true;
            }
            if !listed {
                maintainer.recheck_after(&self.k, WHOLE_PENDING_MS);
                return true;
            }
            if !std::mem::replace(&mut unseen.looked_again, true) {
                maintainer.pass_again(&self.k);
                return true;
            }
            unseen.missed = true;
        }
        let asked = unseen.sends.iter().any(|sent| {
            same_price(Some(sent.price), price, &plan.market)
                && (sent.size - size).abs() <= 1e-9 * math_max(1.0, size)
        });
        if asked || unseen.sends.len() >= MAX_UNSEEN_REPLACEMENTS {
            maintainer.failed_moves.insert(self.k.clone());
            return true;
        }
        false
    }

    /// TS replaceStop after its placement: cancel the old stop, once. `planned` is the plan and price the pass
    /// judged it by, `None` right after a placement: that plan has no new stop to gather the others into.
    fn replace_cancel(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        stop: Rc<Order>,
        adds: &Adds,
        planned: Option<(&SidePlan, f64)>,
        after: After,
    ) -> Result<Option<Action>, PassError> {
        let pending_key = side_entry(&self.k, &stop.id);
        self.replaced.insert(stop.id.clone());
        if ctx.maintainer.cancel_accepted.contains(&pending_key) {
            if ctx.maintainer.whole_pending(&self.k, ctx.now) {
                return self.continue_after(after);
            }
            ctx.maintainer.cancel_accepted.remove(&pending_key); // still shown after the wait
        }
        if cannot_amend_stops(ctx.view.exchange_name) {
            let since = ctx.maintainer.replace_retry.get(&self.m);
            let reason = since.map_or(Param::Text(String::new()), |retry| retry.message.clone());
            if ctx.maintainer.replacement_held(&self.k, &self.m, ctx.now) {
                return Err(self.still_both(ctx.view.exchange_name, reason));
            }
        }
        // an out-of-date list may show a new stop that is gone, and the old one would be the last (TEAL-933)
        if ctx.view.orders_stale
            && !ctx.maintainer.arrivals_by_id
            && !cannot_amend_stops(ctx.view.exchange_name)
        {
            self.landed = false;
            ctx.maintainer.recheck_after(&self.k, WHOLE_PENDING_MS);
            return self.continue_after(after);
        }
        // nor is a stop cancelled for a smaller one because an out-of-date positions list shows less (TEAL-1099)
        if ctx.view.positions_stale
            && !cannot_amend_stops(ctx.view.exchange_name)
            && !self.covers_size_of(ctx, &stop)
        {
            self.landed = false;
            ctx.maintainer.recheck_after(&self.k, WHOLE_PENDING_MS);
            return self.continue_after(after);
        }
        // a cancel: a refusal of it says nothing about the replacement's price
        ctx.maintainer.last_sent_price.remove(&self.k);
        if ctx.maintainer.arrivals_by_id
            && !self.fresh(ctx).is_some_and(|(plan, planned)| {
                // never let go of a nearer stop for the closed trade's price (TEAL-1071), or for an old one
                let price = if ctx.view.price_is_old {
                    stop_trigger_of(&stop).unwrap_or(f64::NAN)
                } else {
                    self.held_stop_price(ctx, &plan, planned)
                };
                self.replacement_covers(ctx, &stop, &plan, price)
            })
        {
            return self.keep_until_covered(ctx, &stop, after);
        }
        let mut together = Vec::new();
        if gathers_own_stops(ctx.view.exchange_name) {
            // an add not filled yet keeps its own stop, which `stop` may be (TEAL-1205)
            if !is_full_stop(&stop) && adds.in_flight(ctx.view.orders) {
                self.landed = false;
                ctx.maintainer.recheck_after(&self.k, GATHER_LOOK_MS);
                return self.continue_after(after);
            }
            if let Some((plan, price)) = planned {
                together = self.gathered_with(ctx, &stop, plan, price);
                together = self.none_nearer_lost(ctx, plan, together, Some(&stop));
            }
        }
        let mut orders = vec![Rc::clone(&stop)];
        orders.extend(together.iter().cloned());
        self.stage = Stage::AwaitReplaceCancel {
            stop,
            together,
            after,
        };
        Ok(Some(Action::Cancel { orders }))
    }

    /// TS: mayGather. Whether one of the side's own stops may go now that the whole stop at `at` is listed: never
    /// an add's before it has filled, and a nearer one only once the side may be loosened (TEAL-1205).
    fn may_gather(
        &self,
        ctx: &mut PassContext<'_, '_>,
        o: &Order,
        plan: &SidePlan,
        at: f64,
    ) -> bool {
        if !is_full_stop(o)
            && Adds::of(&plan.book, &self.symbol, self.side).in_flight(ctx.view.orders)
        {
            return false;
        }
        if !loosens(self.side, stop_trigger_of(o), at) {
            return true;
        }
        // each ends with a frame, a settings read or the count's own proof, which wakes the side
        if plan.loosens_none
            || ctx.view.count_may_be_low
            || ctx
                .state
                .may_be_next_trade(&self.account, &self.symbol, self.side)
        {
            return false;
        }
        let maintainer = &mut *ctx.maintainer;
        let until = maintainer.no_loosen_until.get(&self.k).copied();
        let left = math_max(
            until.unwrap_or(ctx.now) - ctx.now,
            maintainer.tighten_seen_hold_left(&self.k, ctx.now),
        );
        if left > 0.0 {
            maintainer.recheck_after(&self.k, left);
        }
        left <= 0.0
    }

    /// TS: gatheringFor. Whether another stop's whole replacement stands for `stop` too: one on its way, or one no
    /// list showed whose own stop still has the same move to make. Each stop sending its own would leave several.
    fn gathering_for(
        &self,
        ctx: &PassContext<'_, '_>,
        stop: &Order,
        plan: &SidePlan,
        price: f64,
    ) -> bool {
        let maintainer = &*ctx.maintainer;
        let loosens_it = |o: &Order| loosens(self.side, stop_trigger_of(o), price);
        maintainer.is_replacing(&self.k)
            || plan.stops.iter().any(|o| {
                o.id != stop.id
                    && maintainer
                        .unseen_replacements
                        .contains_key(&side_entry(&self.k, &o.id))
                    && !same_price(stop_trigger_of(o), price, &plan.market)
                    && (!loosens_it(o) || loosens_it(stop))
            })
    }

    /// TS: gatheredWith. The other sized stops that the whole stop placed for `stop` stands in for, cancelled with it.
    /// None while the positions list is out of date: `final_step` cancels them once it is current (TEAL-1099).
    fn gathered_with(
        &self,
        ctx: &mut PassContext<'_, '_>,
        stop: &Order,
        plan: &SidePlan,
        price: f64,
    ) -> Vec<Rc<Order>> {
        if plan.open != Some(true) {
            return Vec::new();
        }
        let own = self.own_stops_now(ctx, plan);
        let ids = ctx
            .maintainer
            .replacement_ids
            .get(&side_entry(&self.k, &stop.id));
        let whole = own
            .iter()
            .find(|o| is_full_stop(o) && ids.is_some_and(|ids| ids.contains(&o.id)));
        let Some((whole, at)) = whole.and_then(|whole| Some((whole, stop_trigger_of(whole)?)))
        else {
            return Vec::new();
        };
        let mut together = Vec::new();
        for o in &own {
            let key = side_entry(&self.k, &o.id);
            let maintainer = &*ctx.maintainer;
            let going = maintainer.replaced_pending_cancel.contains(&key)
                || maintainer.is_unneeded(&key)
                || maintainer.consolidate_cancelled.contains(&key);
            if o.id != stop.id
                && !is_full_stop(o)
                && is_working(o)
                && !going
                && self.stand_in_for(ctx, std::slice::from_ref(whole), o, plan, price, None)
                && self.may_gather(ctx, o, plan, at)
            {
                together.push(Rc::clone(o));
            }
        }
        together
    }

    /// Whether what replaced `stop` rests for at least its size.
    fn covers_size_of(&self, ctx: &PassContext<'_, '_>, stop: &Order) -> bool {
        let new = self.replacements_of(ctx, stop);
        new.iter().any(|o| is_full_stop(o))
            || (!is_full_stop(stop)
                && !new.is_empty()
                && size_of(&ctx.view, &new) >= ctx.view.remaining_of(stop) * (1.0 - 1e-9))
    }

    /// Whether `o` rests at `price`, where `stop` is being moved to, or nearer, or at least as near
    /// as `stop`.
    fn near_enough(&self, o: &Order, stop: &Order, price: f64, market: &Market) -> bool {
        let at = stop_trigger_of(o);
        is_working(o)
            && [Some(price), stop_trigger_of(stop)]
                .into_iter()
                .flatten()
                .any(|than| same_price(at, than, market) || loosens(self.side, at, than))
    }

    /// TS: standInFor. Whether `rows` together protect the side at least as well as `stop`, so `stop` may be
    /// cancelled for them: for `least`, or the smaller of its own size and the position's.
    fn stand_in_for(
        &self,
        ctx: &PassContext<'_, '_>,
        rows: &[Rc<Order>],
        stop: &Order,
        plan: &SidePlan,
        price: f64,
        least: Option<f64>,
    ) -> bool {
        let maintainer = &*ctx.maintainer;
        let going = |key: &String| {
            maintainer.replaced_pending_cancel.contains(key)
                || maintainer.consolidate_cancelled.contains(key)
                || maintainer.is_unneeded(key)
        };
        let near: Vec<Rc<Order>> = rows
            .iter()
            .filter(|o| {
                o.id != stop.id
                    && !o.is_attached()
                    && !going(&side_entry(&self.k, &o.id))
                    && self.near_enough(o, stop, price, &plan.market)
                    && !fires_too_small(&ctx.view, o)
            })
            .cloned()
            .collect();
        if near.iter().any(|o| is_full_stop(o)) {
            return true;
        }
        let least = least.unwrap_or_else(|| {
            let position = self.position_size(&ctx.view, &plan.market);
            let held = (!is_full_stop(stop)).then(|| ctx.view.remaining_of(stop));
            math_min(
                held.unwrap_or(f64::INFINITY),
                position.unwrap_or(f64::INFINITY),
            )
        });
        !near.is_empty() && least.is_finite() && size_of(&ctx.view, &near) >= least * (1.0 - 1e-9)
    }

    /// TS: ownStopsNow. The side's own stops, a resting entry's aside.
    fn own_stops_now(&self, ctx: &PassContext<'_, '_>, plan: &SidePlan) -> Vec<Rc<Order>> {
        let (state, orders) = (&*ctx.state, ctx.view.orders);
        let of_entry = |o: &Order| state.is_resting_entry_stop(o, orders, &self.account);
        plan.stops
            .iter()
            .filter(|o| !of_entry(o))
            .cloned()
            .collect()
    }

    /// Whether some of the side's own stops are parts too small to fire, and the others do not close the whole position.
    fn small_parts_leave_some(&self, ctx: &PassContext<'_, '_>, plan: &SidePlan) -> bool {
        let (small, others): (Vec<_>, Vec<_>) = self
            .own_stops_now(ctx, plan)
            .into_iter()
            .partition(|o| fires_too_small(&ctx.view, o));
        let held = self.position_size(&ctx.view, &plan.market);
        !small.is_empty()
            && held.is_some_and(|held| size_of(&ctx.view, &others) < held * (1.0 - 1e-9))
    }

    /// Of `orders`, those that may go while the price is old: an old price never costs the side a nearer stop. One goes
    /// only where own stops that stay and rest as near hold the whole position without it. One whose trigger cannot be
    /// read is not judged, so it stays and holds nothing.
    fn none_nearer_lost(
        &self,
        ctx: &PassContext<'_, '_>,
        plan: &SidePlan,
        mut orders: Vec<Rc<Order>>,
        going: Option<&Order>,
    ) -> Vec<Rc<Order>> {
        let view = &ctx.view;
        if !view.price_is_old {
            return orders;
        }
        let (gone, going_too) = (
            &ctx.maintainer.consolidate_cancelled,
            &ctx.maintainer.replaced_pending_cancel,
        );
        let mut left = self.own_stops_now(ctx, plan);
        left.retain(|o| {
            let key = side_entry(&self.k, &o.id);
            going.is_none_or(|going| o.id != going.id)
                && is_working(o)
                && !fires_too_small(view, o)
                && !gone.contains(&key)
                && !going_too.contains(&key)
        });
        let position = self.position_size(view, &plan.market);
        // the farthest first, so that the nearest are what is left
        orders.sort_by(|a, b| self.nearest_first(b, a));
        orders.retain(|o| {
            let as_near: Vec<Rc<Order>> = (left.iter())
                .filter(|other| {
                    other.id != o.id && rests_as_near(other, o, self.side, &plan.market)
                })
                .cloned()
                .collect();
            let held = as_near.iter().any(|other| is_full_stop(other))
                || position.is_some_and(|size| size_of(view, &as_near) >= size * (1.0 - 1e-9));
            if held {
                left.retain(|other| other.id != o.id);
            }
            held
        });
        orders
    }

    /// By trigger, the nearest to the market first; a stop without one last, and the lowest id between equal ones.
    fn nearest_first(&self, a: &Order, b: &Order) -> Ordering {
        let far = |o: &Order| match (stop_trigger_of(o), self.side) {
            (Some(at), PositionSide::Long) => -at,
            (Some(at), PositionSide::Short) => at,
            (None, _) => f64::INFINITY,
        };
        far(a).total_cmp(&far(b)).then_with(|| by_venue_id(a, b))
    }

    /// TS: othersStandInFor. Whether the side's other stops stand in for `stop`: what replaced it does for its size,
    /// any other only where they cover the position without it, at `near` or nearer, since another part of a split
    /// stop covers its own.
    fn others_stand_in_for(
        &self,
        ctx: &PassContext<'_, '_>,
        stop: &Order,
        plan: &SidePlan,
        price: f64,
        near: f64,
    ) -> bool {
        let others = self.own_stops_now(ctx, plan);
        let key = side_entry(&self.k, &stop.id);
        let ids = ctx.maintainer.replacement_ids.get(&key);
        let replaced_by: Vec<Rc<Order>> = others
            .iter()
            .filter(|o| ids.is_some_and(|ids| ids.contains(&o.id)))
            .cloned()
            .collect();
        let position = self.position_size(&ctx.view, &plan.market);
        self.stand_in_for(ctx, &replaced_by, stop, plan, price, None)
            || self.stand_in_for(
                ctx,
                &others,
                stop,
                plan,
                near,
                Some(position.unwrap_or(f64::INFINITY)),
            )
    }

    /// Whether a current order list shows `stop`'s replacement resting, and the side as covered
    /// without `stop`: by a whole stop, or for its size or the whole position, by own stops at the
    /// auto price or at least as near as `stop`.
    fn replacement_covers(
        &self,
        ctx: &PassContext<'_, '_>,
        stop: &Order,
        plan: &SidePlan,
        price: f64,
    ) -> bool {
        let view = &ctx.view;
        let added = self.replacements_of(ctx, stop);
        if !view.orders_loaded
            || view.orders_stale
            || added.is_empty()
            || !added
                .iter()
                .all(|new| self.near_enough(new, stop, price, &plan.market))
        {
            return false;
        }
        let size_of = |rows: &[Rc<Order>]| {
            rows.iter()
                .filter(|o| o.id != stop.id && self.near_enough(o, stop, price, &plan.market))
                .filter(|o| !fires_too_small(view, o))
                .fold(0.0, |sum, o| sum + view.remaining_of(o))
        };
        let tolerance = 1.0 - 1e-9;
        let position = self
            .position_size(view, &plan.market)
            .filter(|size| *size > 0.0);
        added.iter().any(|new| is_full_stop(new))
            || (!is_full_stop(stop) && size_of(&added) >= view.remaining_of(stop) * tolerance)
            || position
                .is_some_and(|size| size_of(&self.own_parts(ctx, plan).parts) >= size * tolerance)
    }

    /// A host that shares its side with others ([`MaintainerState::arriving_by_id`]) cancels no stop
    /// before its order list shows the replacement. One gone again by then is replaced anew.
    fn keep_until_covered(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        stop: &Order,
        after: After,
    ) -> Result<Option<Action>, PassError> {
        self.landed = false;
        if ctx.view.orders_loaded
            && !ctx.view.orders_stale
            && self.replacements_of(ctx, stop).is_empty()
        {
            let pending_key = side_entry(&self.k, &stop.id);
            ctx.maintainer.replaced_pending_cancel.remove(&pending_key);
            ctx.maintainer.replacement_ids.remove(&pending_key);
        }
        ctx.maintainer.recheck_after(&self.k, PART_LOOK_MS);
        self.continue_after(after)
    }

    fn continue_after(&mut self, after: After) -> Result<Option<Action>, PassError> {
        match after {
            After::Stop(index) => {
                self.stage = Stage::Stops(index);
                Ok(None)
            }
            After::Unneeded(keys) => {
                self.stage = Stage::Unneeded(keys);
                Ok(None)
            }
            After::Done => {
                self.stage = Stage::Finish;
                Ok(None)
            }
        }
    }

    fn done(&mut self, ctx: &mut PassContext<'_, '_>) -> Result<Option<Action>, PassError> {
        self.stage = Stage::Done;
        self.finish(ctx, Ok(()));
        Ok(None)
    }

    /// TS: keepsSizedBesideTakeProfit, keepsSizedBesideTraderStop. The side keeps, or gets, a sized
    /// stop: a whole one would cancel the trader's take profit, or BloFin refuses it beside theirs.
    fn keeps_sized(&self, ctx: &PassContext<'_, '_>, plan: &SidePlan) -> bool {
        let view = &ctx.view;
        let own_sized = plan.whole.as_ref().map(|whole| !is_full_stop(whole));
        let beside_take_profit = own_sized != Some(false)
            && whole_stop_replaces_take_profit(
                view.orders,
                &self.symbol,
                self.side,
                view.exchange_name,
            );
        // TS: keepsSizedWhileSlotRefused
        let slot_refused = own_sized == Some(true)
            && ctx.maintainer.blofin_slot_refuted_for(&self.m, ctx.now) > 0.0;
        beside_take_profit
            || slot_refused
            || rests_sized(plan, view.exchange_name)
            || (view.exchange_name == "blofin"
                && own_sized == Some(true)
                && ctx
                    .state
                    .trader_full_slot_stop(
                        &self.account,
                        view.orders,
                        &self.symbol,
                        self.side,
                        view.exchange_name,
                        ctx.now,
                    )
                    .is_some())
    }

    /// The side's own stops that count as one with `kept` (WOO, TEAL-961).
    fn part_group(
        &self,
        ctx: &PassContext<'_, '_>,
        plan: &SidePlan,
        kept: &Order,
        price: f64,
        sized: f64,
    ) -> Option<PartGroup> {
        let venue = ctx.view.exchange_name;
        let one_stop =
            splits_sized_stops(venue) || cannot_amend_stops(venue) || counts_parts(&ctx.view, plan);
        if !(sized > 0.0 && !is_full_stop(kept) && one_stop) {
            return None;
        }
        let view = &ctx.view;
        let mut group = self.own_parts(ctx, plan);
        group
            .parts
            .retain(|o| !self.is_left_behind(view, plan, o, price));
        group.covered = size_of(view, &group.parts);
        Some(group)
    }

    /// TS applySide's `splitGroup`: the parts the venue's engine made of one stop over the max lot, once they
    /// cover the position.
    fn engine_split(
        &self,
        ctx: &PassContext<'_, '_>,
        plan: &SidePlan,
        kept: &Order,
        sized: f64,
    ) -> Option<PartGroup> {
        let view = &ctx.view;
        if is_full_stop(kept) || !engine_splits_stop(view, sized) {
            return None;
        }
        let at = stop_trigger_of(kept)?;
        let mut group = self.own_parts(ctx, plan);
        group.parts.retain(|o| {
            let trigger = stop_trigger_of(o);
            same_price(trigger, at, &plan.market) || loosens(self.side, trigger, at)
        });
        group.covered = size_of(view, &group.parts);
        (group.covered >= sized - 1e-9 * sized).then_some(group)
    }

    /// TS ownParts.
    fn own_parts(&self, ctx: &PassContext<'_, '_>, plan: &SidePlan) -> PartGroup {
        let view = &ctx.view;
        let mut parts: Vec<Rc<Order>> = plan
            .stops
            .iter()
            .filter(|o| {
                !ctx.state
                    .is_resting_entry_stop(o, view.orders, &self.account)
                    && !is_full_stop(o)
                    && o.reduce_only
                    && !ctx
                        .maintainer
                        .consolidate_cancelled
                        .contains(&side_entry(&self.k, &o.id))
            })
            .cloned()
            .collect();
        parts.sort_by(|a, b| by_venue_id(a, b));
        let covered = parts.iter().fold(0.0, |sum, o| sum + view.remaining_of(o));
        PartGroup { parts, covered }
    }

    /// TS applySide where the parts cover less than the position: the newest part with room grows,
    /// else one more is placed, after the waits a first stop has.
    fn grow_parts(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        plan: &SidePlan,
        group: &PartGroup,
        price: f64,
        sized: f64,
    ) -> Result<Option<Action>, PassError> {
        let (k, m, now) = (self.k.clone(), self.m.clone(), ctx.now);
        let view = ctx.view;
        // a part still on its way to a frame may be this growth
        if ctx.maintainer.stop_awaiting_frame.contains_key(&k) {
            ctx.maintainer.recheck_after(&k, PART_LOOK_MS);
            return self.done(ctx);
        }
        let lots = Lots::of(&view, &plan.market);
        let tolerance = 1e-9 * sized;
        let no_amend = cannot_amend_stops(view.exchange_name);
        let refused_growths = &ctx.maintainer.refused_growths;
        let growable = group.parts.iter().rev().filter(|o| {
            let refusals = refused_growths.get(&side_entry(&k, &o.id));
            !no_amend
                && !shares_size(&view, o)
                && refusals.is_none_or(|refusals| *refusals < GROWTH_TRIES)
        });
        let room = growable.into_iter().find_map(|o| {
            let rests = view.remaining_of(o);
            let grown = lots.up(sized - group.covered + rests);
            let amount = placement_amount_of(&view, o, grown)?;
            (grown > rests + tolerance && lots.within_max(amount)).then(|| (Rc::clone(o), amount))
        });
        if let Some((order, amount)) = room {
            if self.move_held(ctx, &order.id, None) {
                return self.done(ctx);
            }
            ctx.maintainer.last_sent_price.remove(&k); // a size change, as below
            self.note_asking(ctx, &order.id, None);
            self.growing = counts_parts(&view, plan)
                .then(|| (order.id.clone(), (sized - group.covered, sized)));
            self.stage = Stage::AwaitAmend(After::Done);
            return Ok(Some(Action::Amend {
                order,
                price: None,
                amount: Some(amount),
            }));
        }
        if self.pending_before_pass || ctx.maintainer.whole_pending(&k, now) {
            return self.done(ctx);
        }
        ctx.maintainer.unseen_stops.remove(&k); // TS: stopMayStillShow
        let refused_for = ctx
            .maintainer
            .part_refusals
            .get(&m)
            .map_or(0.0, |refusal| refusal.retry_at - now);
        if refused_for > 0.0 {
            ctx.maintainer.recheck_after(&k, refused_for);
            return self.done(ctx);
        }
        if let Some(wait) = side_ownership_pending(
            ctx.state,
            &self.account,
            &view,
            &self.symbol,
            self.side,
            now,
        ) {
            ctx.maintainer.recheck_after(&k, wait);
            return self.done(ctx);
        }
        let account = self.account.clone();
        let put_back_left = ctx.maintainer.stop_put_back_left(&k, &account, &view, now);
        if put_back_left > 0.0 {
            ctx.maintainer.recheck_after(&k, put_back_left);
            return self.done(ctx);
        }
        // one lot at least and one order at most
        let need = math_max(lots.up(sized - group.covered), lots.min);
        let amount = if lots.max > 0.0 {
            math_min(need, lots.max)
        } else {
            need
        };
        // a pair left behind still stops that part, only farther away
        let left_behind = || {
            let own = self.own_parts(ctx, plan).parts;
            own.iter()
                .any(|o| self.is_left_behind(&view, plan, o, price))
        };
        let says_part = no_amend || (counts_parts(&view, plan) && !left_behind());
        self.uncovered = says_part.then_some((sized - group.covered, sized));
        Ok(Some(self.place_side_stop(ctx, price, amount, true)))
    }

    /// TS placeSideStop, up to its send.
    fn place_side_stop(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        price: f64,
        amount: f64,
        part: bool,
    ) -> Action {
        let view = ctx.view;
        // `is_attached` only: a resting entry's stop that names no entry keeps its row once the entry
        // fills, so it is known as resting before this send, never taken for the stop placed here (TEAL-1076)
        let before = view
            .orders
            .iter()
            .filter(|o| !o.is_attached())
            .map(|o| o.id.clone())
            .collect();
        ctx.maintainer.note_own_write(&self.k, price, ctx.now);
        let open = side_open(&view, &self.symbol, self.side) == Some(true);
        ctx.maintainer
            .note_sent_for_position(&self.k, open && self.candidate_legs.is_none());
        self.stage = Stage::AwaitSideStop {
            before,
            price,
            amount,
            whole_tpsl_visible: view.exchange_name == "blofin"
                && amount == 0.0
                && has_whole_position_tpsl(view, &self.symbol, self.side),
            part,
        };
        Action::PlaceStop {
            symbol: self.symbol.clone(),
            side: stop_side(self.side),
            price,
            amount,
            replaces: None,
        }
    }

    /// TS: traderStopPastWarning. Said while the trader's whole stop holds the side past the max
    /// loss and auto stop loss's own stops do not cover the whole position (TEAL-645, TEAL-939).
    fn trader_stop_past_warning(
        &self,
        ctx: &mut PassContext<'_, '_>,
        price: f64,
        market: &Market,
    ) -> Option<RuntimeMessage> {
        let (account, symbol, side) = (self.account.as_str(), self.symbol.as_str(), self.side);
        let (view, now) = (ctx.view, ctx.now);
        let venue = view.exchange_name;
        if !holds_one_whole_stop(venue) || !side_shown(&view, symbol, side) {
            return None;
        }
        let theirs =
            ctx.state
                .trader_full_slot_stop(account, view.orders, symbol, side, venue, now)?;
        if ctx
            .state
            .auto_stop_ownership_pending(&theirs, account, venue, now)
            .is_some()
            || !past_price(side, stop_trigger_of(&theirs), price, market)
        {
            return None;
        }
        let own: Vec<&Rc<Order>> = view
            .orders
            .iter()
            .filter(|o| {
                is_working(o)
                    && !ctx.state.is_resting_entry_stop(o, view.orders, account)
                    && is_loss_stop_for(o, symbol, side)
                    && ctx.state.owns_auto_stop(o, view.orders, account, now)
                    && !past_price(side, stop_trigger_of(o), price, market)
            })
            .collect();
        if own.iter().any(|o| is_full_stop(o)) {
            return None;
        }
        if !keeps_full_stop_on(venue) {
            let size = view
                .positions
                .iter()
                .map(|row| &row.position)
                .find(|p| p.symbol == symbol && p.side == side)
                .and_then(|position| native_position_size(position, market));
            let covered = own.iter().fold(0.0, |sum, o| sum + view.remaining_of(o));
            if size.is_some_and(|size| covered >= size * (1.0 - 1e-9)) {
                return None;
            }
        }
        Some(messages::auto_trader_full_stop_past(price))
    }

    /// TS applySide after its loop: keep the side's one stop sized and alone, or place it.
    fn final_step(&mut self, ctx: &mut PassContext<'_, '_>) -> Result<Option<Action>, PassError> {
        let (k, m, now) = (self.k.clone(), self.m.clone(), ctx.now);
        let (account, symbol, side) = (self.account.clone(), self.symbol.clone(), self.side);
        let Some((plan, price)) = self.fresh(ctx) else {
            return self.done(ctx);
        };
        if !plan.shown || !ctx.settings_current {
            return self.done(ctx);
        }
        let price = self.placed_stop_price(ctx, &plan, price);
        let view = ctx.view;
        // one the side does not need is neither its stop nor an extra
        let mut plan = plan;
        let listed = plan.stops.len();
        plan.stops
            .retain(|o| !ctx.maintainer.is_unneeded(&side_entry(&k, &o.id)));
        if plan.stops.len() < listed {
            plan.whole =
                ctx.state
                    .whole_stop_of(&account, &plan.stops, view.orders, &symbol, side, now);
        }
        self.keep_one_whole(ctx, &mut plan, price);
        let keeps_sized = self.keeps_sized(ctx, &plan);
        // a sized stop needs no whole slot: the refusal of a whole one no longer holds the side. The slot's own backoff
        // stays, or a take profit that flickers in the list would draw a refused whole stop each time (TEAL-995)
        if keeps_sized && ctx.maintainer.blofin_stop_slot_holds.remove(&m).is_some() {
            ctx.maintainer.clear_first_stop(&m);
        }
        let Some(sized) = self.size_to_cover(&view, &plan, keeps_sized) else {
            return Err(PassError::Move(messages::position_unknown().into()));
        };
        // the whole stop just cancelled for its replacement can still be in the store
        if plan
            .whole
            .as_ref()
            .is_some_and(|whole| self.replaced.contains(&whole.id))
        {
            return self.done(ctx);
        }
        let gathers = gathers_own_stops(view.exchange_name);
        let keeps_full = gathers || keeps_full_stop_on(view.exchange_name);
        // TEAL-644: where a Full stop replaces a sized one, a Partial is not the side's stop
        let kept = plan.whole.clone().filter(|whole| {
            is_full_stop(whole) || !replaces_sized_stop(view.exchange_name) || keeps_sized
        });
        // While the price is old no stop moves. Its size still follows the position, so whatever is resized, joins
        // or goes is judged by where the side's nearest stop rests.
        let nearest = |full: Option<bool>| {
            let own = self.own_stops_now(ctx, &plan).into_iter();
            own.filter(|o| is_working(o) && !self.replaced.contains(&o.id))
                .filter(|o| full.is_none_or(|full| is_full_stop(o) == full))
                .min_by(|a, b| self.nearest_first(a, b))
        };
        let (kept, price) = if view.price_is_old {
            let kept = kept.map(|kept| nearest(Some(is_full_stop(&kept))).unwrap_or(kept));
            let rests = kept.clone().or_else(|| nearest(None));
            let rests = rests.and_then(|o| stop_trigger_of(&o));
            (kept, rests.unwrap_or(price))
        } else {
            (kept, price)
        };
        // a whole stop has no minimum: it is placed first, and only then are the small parts cancelled
        let is_part_too_small = kept.as_ref().is_some_and(|kept| !is_full_stop(kept))
            && self.small_parts_leave_some(ctx, &plan);
        if is_part_too_small
            && (self.pending_before_pass
                || ctx.maintainer.is_replacing(&k)
                || ctx.maintainer.stop_awaiting_frame.contains_key(&k))
        {
            // no update may come to wake the side, as for a growth part
            if ctx.maintainer.stop_awaiting_frame.contains_key(&k) {
                ctx.maintainer.recheck_after(&k, PART_LOOK_MS);
            }
            return self.done(ctx);
        }
        let Some(kept) = kept.filter(|_| !is_part_too_small) else {
            // the market passed the last stop: only one farther could rest, and none goes there (TEAL-1162)
            let passed = |last: f64| !loosens(side, plan.reference, last);
            if plan.current_refusal.is_some() && passed(price) {
                self.none_goes_farther = true;
                // no frame need follow the market back
                ctx.maintainer.recheck_after(&k, CONSOLIDATE_RETRY_MS);
                return self.done(ctx);
            }
            // one stop for stops that hold the whole position only moves them
            if view.price_is_old && self.held_where_it_rests(ctx, &plan) {
                self.wait_for_price(ctx);
                return self.done(ctx);
            }
            let beside_farther = self.only_farther_on_the_way(ctx, &plan.market, price);
            return self.place_or_leave(ctx, price, sized, beside_farther);
        };
        for moving in ctx.maintainer.moving_stops.entry(k.clone()).or_default() {
            moving.holds = false;
        }
        let group = self.part_group(ctx, &plan, &kept, price, sized);
        let tolerance = 1e-9 * sized;
        let growing = group
            .as_ref()
            .is_some_and(|group| group.covered < sized - tolerance);
        ctx.maintainer.clear_first_stop(&m);
        if is_full_stop(&kept) {
            ctx.maintainer.forget_blofin_stop_slot(&m);
        }
        // the whole stop is tried again when its backoff ends, frame or not
        let slot_refused_for = ctx.maintainer.blofin_slot_refuted_for(&m, now);
        if slot_refused_for > 0.0 {
            ctx.maintainer.recheck_after(&k, slot_refused_for);
        }
        if !growing {
            ctx.maintainer.part_refusals.remove(&m);
        }
        if let Some(late) = side_late_ownership_read(ctx.state, &account, &view, &symbol, side, now)
        {
            ctx.maintainer.recheck_after(&k, late);
        }
        // nothing is cancelled while a stop another session moved may have changed hands
        let moved: Vec<f64> = plan
            .stops
            .iter()
            .filter_map(|o| ctx.state.auto_stop_move_recheck(o, &account, now))
            .collect();
        if !moved.is_empty() {
            ctx.maintainer.recheck_after(&k, math_min_of(moved));
            return self.done(ctx);
        }
        let maintainer = &mut *ctx.maintainer;
        let replacing = maintainer.is_replacing(&k);
        if !maintainer.stop_awaiting_frame.contains_key(&k) && !replacing {
            maintainer.whole_pending_until.remove(&k);
        }
        let mut parts_plan = PartsPlan::default();
        if let Some(group) = &group {
            if growing {
                return self.grow_parts(ctx, &plan, group, price, sized);
            }
            if group.covered > sized + tolerance {
                if cannot_amend_stops(view.exchange_name) {
                    parts_plan =
                        shrink_by_replacing(&view, &plan.market, group, side, price, sized);
                    if parts_plan.shrink.is_some() && ctx.maintainer.replacement_held(&k, &m, now) {
                        return self.done(ctx);
                    }
                } else {
                    parts_plan = shrink_parts(&view, &plan.market, group, &kept, side, sized)?;
                }
            }
        }
        // over Bitrue's max lot its engine splits the stop, so the parts at the kept price or nearer are that one stop
        let split = match &group {
            None => self.engine_split(ctx, &plan, &kept, sized),
            Some(_) => None,
        };
        if let Some(split) = &split {
            parts_plan.surplus = surplus_parts(&view, &plan.market, split, &kept, side, sized);
        }
        let group = group.or(split);
        // a sized whole stop follows the position: grown first on an add, shrunk after
        if group.is_none() && sized > 0.0 && !is_full_stop(&kept) {
            let current = view.remaining_of(&kept);
            // sized down only for a position a current list shows (TEAL-1099)
            if current > sized && plan.open != Some(true) {
                return self.done(ctx);
            }
            if (current - sized).abs() > 1e-12 {
                let Some(amount) = placement_amount_of(&view, &kept, sized) else {
                    return Err(PassError::Move(messages::auto_size_conversion().into()));
                };
                // a replacement would ask for the refused price again, so it waits for that too
                let price_key = move_key(&k, &kept.id, Some(price));
                let price_waits = places_before_cancel(view.exchange_name)
                    && self.own_move_held
                    && ctx.maintainer.move_holds.contains_key(&price_key)
                    && !self.grew_since(ctx, &price_key);
                if price_waits || self.move_held(ctx, &kept.id, None) {
                    return self.done(ctx);
                }
                if places_before_cancel(view.exchange_name) {
                    return self.replace(ctx, kept, price, &plan, Some(sized), After::Done);
                }
                // a size change: a refusal of it says nothing about the stop's price
                ctx.maintainer.last_sent_price.remove(&k);
                self.note_asking(ctx, &kept.id, None);
                self.stage = Stage::AwaitAmend(After::Done);
                return Ok(Some(Action::Amend {
                    order: kept,
                    price: None,
                    amount: Some(amount),
                }));
            }
        }
        // a replacement still settling owns its old stop's cancel
        if self.own_move_held
            || replacing
            || self.pending_before_pass
            || ctx.maintainer.stop_awaiting_frame.contains_key(&k)
        {
            return self.done(ctx);
        }
        // an out-of-date list places a stop, never cancels one: the stop kept may be gone (TEAL-933)
        if !lists_current(&view) {
            return self.done(ctx);
        }
        // nor is anything cancelled or sized down for a position only an out-of-date list shows (TEAL-1099)
        if plan.open != Some(true) {
            return self.done(ctx);
        }
        let read_since = ctx.maintainer.read_since_takeover(&self.symbol, &view);
        let extras: Vec<Rc<Order>> = ctx
            .maintainer
            .consolidation_extras(
                ctx.state,
                &account,
                &view,
                &k,
                side,
                &kept,
                &plan,
                price,
                sized,
                keeps_full,
                group.as_ref(),
            )
            .into_iter()
            .chain(parts_plan.surplus)
            .filter(|o| !self.replaced.contains(&o.id) && !shares_size(&view, o))
            .collect();
        let at = stop_trigger_of(&kept).unwrap_or(f64::NAN);
        let extras: Vec<Rc<Order>> = extras
            .into_iter()
            .filter(|o| !gathers || self.may_gather(ctx, o, &plan, at))
            .collect();
        let extras = self.none_nearer_lost(ctx, &plan, extras, None);
        let shrink = parts_plan.shrink;
        if extras.is_empty() && shrink.is_none() {
            ctx.maintainer.forget_consolidation(&m);
            return self.done(ctx);
        }
        if !read_since {
            ctx.maintainer.ask_takeover_read(&k, &self.symbol, now);
            return self.done(ctx);
        }
        if ctx
            .maintainer
            .consolidate_retry
            .get(&m)
            .is_some_and(|retry| retry.retry_at > now)
        {
            return self.done(ctx);
        }
        let mut extra_ids: Vec<String> = extras.iter().map(|o| o.id.clone()).collect();
        extra_ids.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        let covered = group
            .as_ref()
            .map_or_else(|| view.remaining_of(&kept), |group| group.covered);
        let resized = shrink.as_ref().map(|(order, amount)| (&order.id, amount));
        let picture = serde_json::json!([sized, kept.id, covered, extra_ids, resized]).to_string();
        let since = match ctx.maintainer.consolidate_seen.get(&m) {
            Some((seen, since)) if *seen == picture => *since,
            _ => {
                ctx.maintainer.surplus_reads.remove(&m);
                ctx.maintainer
                    .consolidate_seen
                    .insert(m.clone(), (picture, now));
                ctx.maintainer.recheck_after(&k, CONSOLIDATE_SETTLE_MS);
                return self.done(ctx);
            }
        };
        let settling = since + CONSOLIDATE_SETTLE_MS - now;
        if settling > 0.0 {
            ctx.maintainer.recheck_after(&k, settling);
            return self.done(ctx);
        }
        // a connection that died unseen leaves the list as it was: the exchange says what rests (TEAL-1525)
        let read = ctx
            .maintainer
            .surplus_read(&k, &m, &self.symbol, &picture, &view, now);
        if read == SurplusReadStanding::Failed {
            ctx.maintainer
                .back_off_consolidation(&k, &m, WriteAction::Cancel, now);
        }
        if read != SurplusReadStanding::Proven {
            return self.done(ctx);
        }
        if extras.is_empty()
            && let Some((order, amount)) = shrink
        {
            if cannot_amend_stops(view.exchange_name) {
                self.shrinking = true;
                let rests = stop_trigger_of(&order).filter(|_| view.price_is_old);
                let price = rests.unwrap_or(price);
                return self.replace(ctx, order, price, &plan, Some(amount), After::Done);
            }
            ctx.maintainer.last_sent_price.remove(&k); // a size change, as above
            self.stage = Stage::AwaitShrink;
            return Ok(Some(Action::Amend {
                order,
                price: None,
                amount: Some(amount),
            }));
        }
        self.stage = Stage::AwaitExtras(extras.clone());
        Ok(Some(Action::Cancel { orders: extras }))
    }

    /// An accepted move leaves OKX's row updating until its own frame. Such a stop still protects the side: none is
    /// placed beside it while it covers the whole position at `price` or nearer: where its accepted move put it, else as listed.
    fn moving_stop_step(
        &self,
        ctx: &mut PassContext<'_, '_>,
        price: f64,
        sized: f64,
    ) -> MovingStopStep {
        let (view, state, now) = (ctx.view, &*ctx.state, ctx.now);
        let maintainer = &mut *ctx.maintainer;
        let Some(market) = view.market else {
            return MovingStopStep::Place;
        };
        let mut known = maintainer.moving_stops.remove(&self.k).unwrap_or_default();
        let covering = view.orders.iter().find(|o| {
            let moved_to = known.iter().find(|moving| moving.id == o.id);
            let moved_to = moved_to.and_then(|moving| moving.moved_to);
            let at = moved_to.or_else(|| stop_trigger_of(o));
            o.status == OrderStatus::Updating
                && is_loss_stop_for(o, &self.symbol, self.side)
                && !state.is_resting_entry_stop(o, view.orders, &self.account)
                && state.owns_auto_stop(o, view.orders, &self.account, now)
                && !self.replaced.contains(&o.id)
                && !maintainer.is_unneeded(&side_entry(&self.k, &o.id))
                && (is_full_stop(o)
                    || (sized > 0.0
                        && o.reduce_only
                        && view.remaining_of(o) >= sized * (1.0 - 1e-9)))
                && at.is_some()
                && !past_price(self.side, at, price, market)
        });
        // a row that vanished was filled, cancelled or dropped by the list: the exchange says which
        let listed = |id: &str| view.orders.iter().any(|o| o.id == id);
        let vanished = known.iter().position(|moving| {
            moving.holds && !(moving.read && !moving.proven) && !listed(&moving.id)
        });
        for moving in &mut known {
            moving.holds = false;
        }
        let step = if let Some(covering) = covering {
            let index = known.iter().position(|moving| moving.id == covering.id);
            let index = index.unwrap_or_else(|| {
                known.push(MovingStop::new(&covering.id, None, now));
                known.len() - 1
            });
            let moving = &mut known[index];
            moving.since = math_min(moving.since, now); // a clock set back never stretches the wait
            let left = moving.since + MOVING_STOP_WAIT_MS - now;
            moving.holds = left > 0.0 || !moving.read || moving.proven;
            if moving.proven {
                MovingStopStep::Leave
            } else if left > 0.0 {
                MovingStopStep::Wait(left)
            } else if std::mem::replace(&mut moving.read, true) {
                MovingStopStep::Place
            } else {
                MovingStopStep::Read
            }
        } else if let Some(index) = vanished {
            (known[index].read, known[index].proven) = (true, false);
            MovingStopStep::Read
        } else {
            MovingStopStep::Place
        };
        maintainer.moving_stops.insert(self.k.clone(), known);
        step
    }

    /// TS applySide's tail: no stop of its own is kept, so place one unless something holds it.
    fn place_or_leave(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        price: f64,
        sized: f64,
        beside_farther: bool,
    ) -> Result<Option<Action>, PassError> {
        let (k, m, now) = (self.k.clone(), self.m.clone(), ctx.now);
        let (account, symbol, side) = (self.account.clone(), self.symbol.clone(), self.side);
        let view = ctx.view;
        // growth parts belong to a kept stop: none is wanted here
        ctx.maintainer.part_refusals.remove(&m);
        match self.moving_stop_step(ctx, price, sized) {
            MovingStopStep::Place => {}
            MovingStopStep::Wait(left) => {
                ctx.maintainer.recheck_after(&k, left);
                return self.done(ctx);
            }
            MovingStopStep::Leave => return self.done(ctx),
            MovingStopStep::Read => {
                self.stage = Stage::AwaitMovingRead;
                return Ok(Some(Action::ReadOrders { symbol }));
            }
        }
        if ctx
            .maintainer
            .wait_for_blofin_stop_slot(&m, view, &symbol, side, now)
        {
            // no view may come to wake it
            let refusal = ctx.maintainer.first_stop_refusals.get(&m);
            let left = refusal.map_or(0.0, |refusal| refusal.retry_at - now);
            if left > 0.0 {
                ctx.maintainer.recheck_after(&k, left);
            }
            return self.done(ctx);
        }
        // one on its way that rests farther than this one is not waited for (TEAL-1441)
        if !beside_farther && ctx.maintainer.whole_pending(&k, now) {
            return self.done(ctx);
        }
        let lost_left = ctx.maintainer.lost_stop_left(&k, &view, now);
        if !beside_farther && lost_left > 0.0 {
            ctx.maintainer.recheck_after(&k, lost_left);
            return self.done(ctx);
        }
        ctx.maintainer.unseen_stops.remove(&k); // TS: stopMayStillShow
        if ctx
            .maintainer
            .first_stop_refusals
            .get(&m)
            .is_some_and(|refusal| refusal.retry_at > now)
        {
            return self.done(ctx);
        }
        let put_back_left = ctx.maintainer.stop_put_back_left(&k, &account, &view, now);
        if put_back_left > 0.0 {
            ctx.maintainer.recheck_after(&k, put_back_left);
            return self.done(ctx);
        }
        // Orderly cancels a pair before it places it again: a stop sent in between would race the rebuild and the
        // trader's new take profit (TEAL-1005). A tighten's stop never waits, as below
        let rebuild_left = ctx
            .state
            .rebuild_wait_left(&account, &symbol, side, PUT_BACK_MS, now);
        if rebuild_left > 0.0 && self.candidate_legs.is_none() {
            ctx.maintainer.recheck_after(&k, rebuild_left);
            return self.done(ctx);
        }
        // a stop another session may have placed and not yet recorded: none is placed beside it
        if let Some(wait) = side_ownership_pending(ctx.state, &account, &view, &symbol, side, now) {
            ctx.maintainer.first_stop_reads.remove(&m);
            ctx.maintainer.recheck_after(&k, wait);
            return self.done(ctx);
        }
        // the trader holds the side's one whole stop: auto stop loss leaves the side to it, and
        // `trader_stop_past_warning` says so where it risks more than the max loss
        if holds_one_whole_stop(view.exchange_name)
            && ctx
                .state
                .trader_full_slot_stop(
                    &account,
                    view.orders,
                    &symbol,
                    side,
                    view.exchange_name,
                    now,
                )
                .is_some()
        {
            ctx.maintainer.first_stop_reads.remove(&m);
            return self.done(ctx);
        }
        // the last wait; a tighten's stop is for the order about to be sent and never waits on a read, nor does one beside
        // a farther stop, which waited for it
        if self.candidate_legs.is_none()
            && !beside_farther
            && ctx
                .maintainer
                .awaits_first_stop_read(&k, &m, &symbol, &view, now)
        {
            return self.done(ctx);
        }
        Ok(Some(self.place_side_stop(ctx, price, sized, false)))
    }

    /// TS runPasses after applySide: the warning it threw or the trader's stop calls for, else
    /// clear and notice.
    fn finish(&mut self, ctx: &mut PassContext<'_, '_>, outcome: Result<(), PassError>) {
        self.stage = Stage::Done;
        let outcome = match (outcome, self.entry_stop_failure.take()) {
            (Ok(()), Some(mut failure)) => {
                failure.of_entry = true;
                let waits = self.entry_stop_refusal.take();
                if let Some((_, refused)) = waits.and_then(|nth| self.refused_moves.get_mut(nth)) {
                    refused.error.of_entry = true;
                }
                Err(PassError::Move(failure))
            }
            (outcome, _) => outcome,
        };
        let outcome = match outcome {
            Err(PassError::Move(failure)) if self.shrinking => {
                Err(PassError::StopsTooLarge(failure.reason))
            }
            outcome => outcome,
        };
        let m = self.m.clone();
        if self.shrinking && outcome.is_ok() {
            ctx.maintainer.forget_consolidation(&m);
        }
        let side = self.side;
        let Some(initial) = self.initial.clone() else {
            return;
        };
        let price = initial.price().unwrap_or(f64::NAN);
        let now = ctx.now;
        if self.tighten.is_some() {
            let result = match outcome {
                Err(PassError::Retired) => TightenResult::Retired,
                Err(
                    PassError::Move(WriteFailure {
                        reason: message, ..
                    })
                    | PassError::OldStopKept(message)
                    | PassError::ExtraStopsKept(message)
                    | PassError::StopsTooLarge(message)
                    | PassError::PartUncovered {
                        reason: message, ..
                    },
                ) => {
                    ctx.maintainer.warn_once(
                        &m,
                        messages::auto_tighten_kept(&self.symbol, side, price),
                        now,
                    );
                    // TS tightenAutoStop's caller: the gate refuses the opening with this
                    ctx.maintainer.record_gate_refusal(
                        &self.k,
                        ctx.view.exchange_name,
                        &messages::auto_tighten_failed(message.clone()).text,
                        None,
                        now,
                    );
                    TightenResult::Failed(message)
                }
                Ok(_) => TightenResult::Done,
            };
            self.tighten = Some(Some(result));
            return;
        }
        let placement_refused = ctx.maintainer.first_stop_refusals.contains_key(&m)
            || ctx.maintainer.part_refusals.contains_key(&m);
        if outcome.is_ok()
            && !placement_refused
            && let Some(error) = self.held_error.take()
        {
            let of_move = ctx.maintainer.failed_moves.contains(&self.k);
            // worded as the pass that was refused worded it, so the wait never says a lost stop is kept
            let message = match error.uncovered {
                Some((uncovered, size)) => messages::auto_part_uncovered(
                    &self.symbol,
                    side,
                    uncovered,
                    size,
                    &initial.market,
                    Param::reason(error.reason),
                ),
                None => self.write_failed_message(ctx, &initial, price, error),
            };
            return ctx.maintainer.warn(&m, message, of_move, now);
        }
        match &outcome {
            Err(PassError::Move(_) | PassError::StopsTooLarge(_)) if self.moving => {
                ctx.maintainer.failed_moves.insert(self.k.clone());
            }
            // where the stop rests is not judged by an old price either
            Ok(()) if self.waits_for_price => return,
            // a replacement still unanswered, or a pass that could not act: the side keeps its warning
            Ok(()) if ctx.maintainer.failed_moves.contains(&self.k) => {
                if !ctx.maintainer.warned.contains_key(&m) {
                    let is_past = ctx.maintainer.missed_replacement(&self.k)
                        && self.rests_past(ctx, price, &initial.market).is_some();
                    let message = if is_past {
                        messages::auto_stop_past(&self.symbol, side, price)
                    } else {
                        let reason = Param::reason(messages::auto_move_unanswered().into());
                        messages::auto_move_failed(&self.symbol, side, price, reason)
                    };
                    ctx.maintainer.warn(&m, message, true, now);
                }
                return;
            }
            Ok(()) => {
                // the venue accepted the move and the stop does not show there: right only once it does (TEAL-1080)
                if let Some(at) = self.rests_past(ctx, price, &initial.market) {
                    return self.stop_still_past(ctx, at, price, initial.open);
                }
                ctx.maintainer.forget_past_max_loss(&self.k);
                ctx.maintainer.forget_move_retry(&self.k);
            }
            Err(_) => {}
        }
        // TS observeProtection: a refused first stop is a placement refusal, any other throw a failed move
        let view = ctx.view;
        let warning = outcome
            .is_ok()
            .then(|| self.trader_stop_past_warning(ctx, price, &initial.market))
            .flatten();
        match &outcome {
            Err(PassError::Retired) => {}
            Err(_) => {
                let reason = if ctx.maintainer.first_stop_refusals.contains_key(&m)
                    || ctx.maintainer.part_refusals.contains_key(&m)
                {
                    UnprotectedReason::PlacementRejected
                } else {
                    UnprotectedReason::MoveFailed
                };
                ctx.maintainer
                    .record_protection(ctx.state, &self.k, &m, &view, Some(reason), now);
            }
            Ok(_) => {
                let none = initial.current_refusal.as_ref();
                let reason = none
                    .filter(|_| self.none_goes_farther)
                    .map(|none| AutoStopRefusalReason::from(none.reason).into());
                ctx.maintainer
                    .record_protection(ctx.state, &self.k, &m, &view, reason, now);
            }
        }
        match outcome {
            Err(PassError::Retired) => {}
            Err(error @ (PassError::OldStopKept(_) | PassError::ExtraStopsKept(_))) => {
                let message = match error {
                    PassError::ExtraStopsKept(reason) => {
                        messages::auto_extra_stops_kept(&self.symbol, side, Param::reason(reason))
                    }
                    PassError::OldStopKept(reason) => {
                        let reason = Param::reason(reason);
                        messages::auto_cancel_failed(&self.symbol, side, price, reason)
                    }
                    _ => return,
                };
                if let Some(write) = self.refused {
                    ctx.maintainer.note_refusal_said(&m, write, &message);
                }
                ctx.maintainer.warn_once(&m, message, now);
                if !self.refused_moves.is_empty() {
                    self.hold_refused_moves(ctx, initial.open);
                }
            }
            Err(error) => {
                let message = match error {
                    PassError::PartUncovered {
                        reason,
                        uncovered,
                        size,
                    } => {
                        let reason = Param::reason(reason);
                        messages::auto_part_uncovered(
                            &self.symbol,
                            side,
                            uncovered,
                            size,
                            &initial.market,
                            reason,
                        )
                    }
                    PassError::StopsTooLarge(reason) if !self.drb_perp(ctx.view.exchange_name) => {
                        messages::auto_stop_too_large(&self.symbol, side, Param::reason(reason))
                    }
                    PassError::Move(failure) => {
                        self.write_failed_message(ctx, &initial, price, failure)
                    }
                    PassError::StopsTooLarge(reason) => {
                        self.stop_refused_message(ctx, &initial, price, reason.into())
                    }
                    PassError::OldStopKept(_)
                    | PassError::ExtraStopsKept(_)
                    | PassError::Retired => return,
                };
                if let Some(write) = self.refused {
                    ctx.maintainer.note_refusal_said(&m, write, &message);
                }
                let of_move =
                    self.refused.is_none() && ctx.maintainer.failed_moves.contains(&self.k);
                ctx.maintainer.warn(&m, message, of_move, now);
                self.hold_refused_moves(ctx, initial.open);
            }
            Ok(()) => {
                if let Some(warning) = warning {
                    let message = messages::side_message(&self.symbol, side, warning);
                    return ctx.maintainer.warn_once(&m, message, now);
                }
                // a backed-off side returned early with no stop: keep its refusal warning up
                if ctx.maintainer.first_stop_refusals.contains_key(&m)
                    || ctx.maintainer.part_refusals.contains_key(&m)
                    || ctx.maintainer.first_stop_reads.contains_key(&m)
                    || ctx.maintainer.blofin_stop_slot_holds.contains_key(&m)
                    || ctx.maintainer.consolidate_retry.contains_key(&m)
                {
                    let of_move = ctx.maintainer.warned.get(&m).is_some_and(|w| w.of_move);
                    match ctx.maintainer.refusal_said(&m) {
                        Some(refused) => ctx.maintainer.warn_once(&m, refused, now),
                        None if of_move => ctx.maintainer.clear_warning(&m),
                        None => {}
                    }
                    return;
                }
                if let Some(retry) = ctx.maintainer.replace_retry.remove(&m)
                    && retry.wanted
                {
                    ctx.maintainer.replace_retry.insert(m, retry);
                    return;
                }
                // the position's own stop is right, a resting entry's is not and cannot be (TEAL-1076)
                if self.held_entry_stop_past(ctx, price, &initial.market) {
                    let reason = Param::reason(messages::auto_attached_move_unsupported().into());
                    let message = messages::auto_move_failed(&self.symbol, side, price, reason);
                    return ctx.maintainer.warn_once(&m, message, now);
                }
                if let Some(said) = ctx.maintainer.unneeded_said(&self.k) {
                    return ctx.maintainer.warn_once(&m, said, now);
                }
                // the stop is the saved max loss's alone: the current one has none, and the trader is still told
                if let Some(none) = &initial.current_refusal {
                    let has_stop = !initial.stops.is_empty()
                        || ctx.maintainer.stop_awaiting_frame.contains_key(&self.k)
                        || ctx.maintainer.whole_pending(&self.k, now)
                        || ctx.maintainer.moving_stop_holds(&self.k);
                    if let Some(message) = none_warning(none.reason.into(), has_stop) {
                        let message = messages::side_message(&self.symbol, side, message);
                        return ctx.maintainer.warn_once(&m, message, now);
                    }
                }
                ctx.maintainer.clear_warning(&m);
                if matches!(&initial.result, AutoStopOrRefused::Price(at) if at.clamped_by_liquidation)
                {
                    self.notice_near_liquidation(ctx, &initial, price);
                }
            }
        }
    }

    /// TS: stopRefusedMessage. "The current stop is kept" is said only where one is, or may be: an open position with
    /// no loss stop listed has none, and neither has one whose only stop went before its replacement was refused.
    fn stop_refused_message(
        &self,
        ctx: &PassContext<'_, '_>,
        plan: &SidePlan,
        price: f64,
        failure: WriteFailure,
    ) -> RuntimeMessage {
        let (view, symbol, side) = (&ctx.view, self.symbol.as_str(), self.side);
        let unprotected = failure.unprotected || says_stop_gone(&failure.reason.text());
        let reason = Param::reason(failure.reason);
        let open = plan.open == Some(true);
        // a refused amend may still show as updating
        let listed: Vec<&Rc<Order>> = view
            .orders
            .iter()
            .filter(|o| is_working(o) || o.status == OrderStatus::Updating)
            .filter(|o| is_loss_stop_for(o, symbol, side))
            .collect();
        let size = self
            .position_size(view, &plan.market)
            .filter(|size| open && *size > 0.0);
        if let Some(size) = size {
            // the list may still show the one just cancelled
            let gone = unprotected
                && listed.iter().any(|o| {
                    ctx.state
                        .owns_auto_stop(o, view.orders, &self.account, ctx.now)
                });
            if listed.len() == usize::from(gone) {
                return if unprotected || !failure.unknown {
                    messages::auto_part_uncovered(symbol, side, size, size, &plan.market, reason)
                } else {
                    let unconfirmed = messages::auto_place_unconfirmed(price, reason);
                    messages::side_message(symbol, side, unconfirmed)
                };
            }
        }
        if failure.of_placement && !listed.is_empty() {
            return if failure.unknown {
                let unconfirmed = messages::auto_place_unconfirmed(price, reason);
                messages::side_message(symbol, side, unconfirmed)
            } else {
                messages::auto_place_refused(symbol, side, price, reason)
            };
        }
        messages::auto_move_failed(symbol, side, price, reason)
    }

    /// TS: writeFailedMessage. An entry's own stop that would not move leaves the side's stop as it was.
    fn write_failed_message(
        &self,
        ctx: &PassContext<'_, '_>,
        plan: &SidePlan,
        price: f64,
        failure: WriteFailure,
    ) -> RuntimeMessage {
        if failure.of_entry {
            let reason = Param::reason(failure.reason);
            return messages::auto_move_failed(&self.symbol, self.side, price, reason);
        }
        self.stop_refused_message(ctx, plan, price, failure)
    }

    /// The stop still rests past `price` after a pass with nothing left to send.
    fn stop_still_past(
        &self,
        ctx: &mut PassContext<'_, '_>,
        at: f64,
        price: f64,
        open: Option<bool>,
    ) {
        let (view, now) = (ctx.view, ctx.now);
        let maintainer = &mut *ctx.maintainer;
        if maintainer.past_too_long(&self.k, at, now) {
            maintainer.failed_moves.insert(self.k.clone());
            let reason = Some(UnprotectedReason::MoveFailed);
            maintainer.record_protection(ctx.state, &self.k, &self.m, &view, reason, now);
            if let Some(past) = maintainer.past_max_loss.get_mut(&self.k) {
                past.told = true;
            }
            let message = messages::auto_stop_past(&self.symbol, self.side, price);
            maintainer.warn_once(&self.m, message, now);
            maintainer.retry_move(&self.k, open);
        } else if !maintainer
            .past_max_loss
            .get(&self.k)
            .is_some_and(|past| past.told)
        {
            maintainer.forget_move_retry(&self.k);
        }
    }

    /// TS: restsPast. Where the side's own stop rests when that is farther than `price`, so the trade
    /// can lose more than its max loss. One beside a stop that already closes the whole position is
    /// only waiting to be consolidated.
    fn rests_past(&self, ctx: &PassContext<'_, '_>, price: f64, market: &Market) -> Option<f64> {
        let (view, account) = (&ctx.view, self.account.as_str());
        let of_entry = |o: &Order| ctx.state.is_resting_entry_stop(o, view.orders, account);
        let short = |o: &Order| {
            stop_trigger_of(o).is_some_and(|at| past_price(self.side, Some(at), price, market))
        };
        let held = leaves_entry_stops(view.exchange_name);
        let (short, near): (Vec<&Rc<Order>>, Vec<&Rc<Order>>) = view
            .orders
            .iter()
            .filter(|o| is_working(o) && is_loss_stop_for(o, &self.symbol, self.side))
            // an entry's stop no pass can move is `held_entry_stop_past`'s to report (TEAL-1076)
            .filter(|o| !(held && of_entry(o)))
            .partition(|o| short(o));
        let past: Vec<&Rc<Order>> = short
            .into_iter()
            .filter(|o| ctx.state.owns_auto_stop(o, view.orders, account, ctx.now))
            .collect();
        let near: Vec<&Rc<Order>> = near.into_iter().filter(|o| !of_entry(o)).collect();
        let covered = near.iter().any(|o| is_full_stop(o))
            || self
                .position_size(view, market)
                .filter(|size| *size > 0.0)
                .is_some_and(|size| {
                    let sum = near.iter().fold(0.0, |sum, o| sum + view.remaining_of(o));
                    sum >= size * (1.0 - 1e-9)
                });
        if covered && !past.iter().any(|o| of_entry(o)) {
            return None;
        }
        let farthest = match self.side {
            PositionSide::Long => math_min,
            PositionSide::Short => math_max,
        };
        past.into_iter()
            .filter_map(|o| stop_trigger_of(o))
            .reduce(farthest)
    }

    /// TS: heldEntryStopPast. A resting entry's stop no pass moves sits past the auto price, so its
    /// fill can pass the max loss.
    fn held_entry_stop_past(&self, ctx: &PassContext<'_, '_>, price: f64, market: &Market) -> bool {
        let (view, account) = (&ctx.view, self.account.as_str());
        leaves_entry_stops(view.exchange_name)
            && view.orders.iter().any(|o| {
                let at = stop_trigger_of(o);
                is_working(o)
                    && is_loss_stop_for(o, &self.symbol, self.side)
                    && at.is_some()
                    && past_price(self.side, at, price, market)
                    && ctx.state.owns_auto_stop(o, view.orders, account, ctx.now)
                    && ctx.state.is_resting_entry_stop(o, view.orders, account)
            })
    }

    /// TS: noticeNearLiquidation. Once per position, after every standalone stop rests there.
    fn notice_near_liquidation(&self, ctx: &mut PassContext<'_, '_>, plan: &SidePlan, price: f64) {
        let Some(risk) = &plan.risk else { return };
        if ctx.maintainer.near_liquidation_noticed.contains(&self.m) {
            return;
        }
        let standalone: Vec<&Rc<Order>> = plan
            .stops
            .iter()
            .filter(|o| {
                !ctx.state
                    .is_resting_entry_stop(o, ctx.view.orders, &self.account)
            })
            .collect();
        if standalone.is_empty()
            || !standalone
                .iter()
                .all(|o| same_price(Some(o.price), price, &plan.market))
            || !risk.committed_loss.is_finite()
        {
            return;
        }
        ctx.maintainer
            .near_liquidation_noticed
            .insert(self.m.clone());
        ctx.maintainer.events.push(Event::NearLiquidation {
            m: self.m.clone(),
            symbol: self.symbol.clone(),
            side: self.side,
            committed_loss: risk.committed_loss,
            currency: risk.currency.clone(),
        });
    }
}

/// TS tightenAutoStop's `looser`: a stop farther from the market than `price`, or unpriced.
pub fn tighten_looser(side: PositionSide, price: f64, order: &Order) -> bool {
    match stop_trigger_of(order) {
        None => true,
        Some(at) => match side {
            PositionSide::Long => at < price,
            PositionSide::Short => at > price,
        },
    }
}

/// TS tightenAutoStop's `toMove`: only ever tightens, and only auto stop loss's own stops.
pub fn tighten_targets(plan: &SidePlan, price: f64, side: PositionSide) -> Vec<Rc<Order>> {
    plan.stops
        .iter()
        .filter(|o| {
            tighten_looser(side, price, o) && !same_price(stop_trigger_of(o), price, &plan.market)
        })
        .cloned()
        .collect()
}

/// TS tightenAutoStop's `lacksFull`: an open side without its own Full stop.
pub fn tighten_lacks_full(plan: Option<&SidePlan>) -> bool {
    plan.is_some_and(|plan| {
        plan.open == Some(true) && !plan.whole.as_ref().is_some_and(|whole| is_full_stop(whole))
    })
}

/// TS tightenAutoStop's wait: the moved stops rest no looser, and a stop of the side holds the
/// price (`replacements` are the side's stops as planned now).
pub fn tighten_settled(
    orders: &[Rc<Order>],
    moved_ids: &BTreeSet<String>,
    replacements: &[Rc<Order>],
    price: f64,
    side: PositionSide,
) -> bool {
    orders
        .iter()
        .filter(|o| moved_ids.contains(&o.id))
        .all(|o| !is_working(o) || !tighten_looser(side, price, o))
        && replacements.iter().any(|o| !tighten_looser(side, price, o))
}

#[cfg(test)]
#[path = "maintainer_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "maintainer_band_tests.rs"]
mod band_tests;
