//! TS: enforcedRiskAutoStop.ts, the Auto SL maintainer's policy. One round of `runPasses` +
//! `applySide` per side is a [`SidePass`]: it plans from the store snapshot it is handed, asks
//! for one venue write at a time ([`Action`]) and is told its outcome, as TS awaits each send.
//! Toasts, locks, leases, telemetry and timers are the host's; they arrive as [`Event`]s.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use safe_cex_num::{
    js_to_precision, math_max, math_max_of, math_min, math_min_of, number_from_string,
};

use super::client_order_id::is_auto_stop_client_order_id;
use super::messages;
use super::messages::{Param, RuntimeMessage};
use super::opening::AutoStopRefusalReason;
use super::state::{
    AutoStopState, AutoStopTradeState, HostPosition, is_full_slot_stop, is_full_stop,
    is_loss_stop_for, keeps_full_stop_on, shares_order_with_take_profit, stop_guards_side,
    stop_trigger_of,
};
use super::telemetry::{
    AutoStopDecision, AutoStopRecord, AutoStopTelemetry, AutoStopWhere, DecisionInput,
    FailureFields, LifecycleEvent, UnprotectedReason, WindowEnd, WriteAction, WriteAnswer,
    WriteDetails, WriteError,
};
use crate::attached_legs::is_working_opening_row;
use crate::currency::{native_position_size, risk_currency_of};
use crate::settings::{AccountPolicy, resolve_enforced_risk_account};
use crate::types::{
    AutoStopAt, AutoStopNoneReason, AutoStopOpening, AutoStopOpeningOptions, AutoStopOptions,
    AutoStopOrRefused, Book, Budget, Leg, Market, Order, OrderSide, OrderStatus, OrderType,
    PositionSide, is_positive_finite,
};
use crate::venues::{
    AutoStopKind, AutoStopVenueSupport, auto_stop_places_before_cancel, auto_stop_venue_support,
};
use crate::{auto_stop_opening, auto_stop_price, read_enforced_risk_budget};

/// TS: LOOSEN_HOLD_MS.
pub const LOOSEN_HOLD_MS: f64 = 15_000.0;
/// TS: OWN_WRITE_MS.
pub const OWN_WRITE_MS: f64 = 30_000.0;
/// TS: WHOLE_PENDING_MS.
pub const WHOLE_PENDING_MS: f64 = 10_000.0;
/// TS: FIRST_STOP_MAX_BACKOFF_MS.
pub const FIRST_STOP_MAX_BACKOFF_MS: f64 = 180_000.0;
/// TS: CONSOLIDATE_RETRY_MS.
pub const CONSOLIDATE_RETRY_MS: f64 = 10_000.0;
/// TS: CONSOLIDATE_SETTLE_MS.
pub const CONSOLIDATE_SETTLE_MS: f64 = 3_000.0;
/// TS: PUT_BACK_MS. How long a side waits, once its stop is gone, for the venue's engine to place
/// it again.
pub const PUT_BACK_MS: f64 = 5_000.0;
/// TS: PUT_BACK_LIMIT_MS. The whole wait, with the time that stop still shows as being cancelled.
pub const PUT_BACK_LIMIT_MS: f64 = 20_000.0;

/// TS: FIRST_STOP_READ_WAIT_MS. How long an empty side waits for an orders read before its first
/// stop is placed without one: two stops are recoverable, none is not.
pub const FIRST_STOP_READ_WAIT_MS: f64 = 3_000.0;
/// TS: FIRST_STOP_LOOK_MS. How soon a side held on an orders read is looked at again.
pub const FIRST_STOP_LOOK_MS: f64 = 500.0;
/// TS: FIRST_STOP_GAP_MS. Passes further apart leave the side unwatched: it is read again.
pub const FIRST_STOP_GAP_MS: f64 = 2_000.0;
/// TS: FIRST_STOP_REASK_MS. How soon an uncovered read is asked again, twice as long each time.
pub const FIRST_STOP_REASK_MS: f64 = 1_000.0;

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
    /// `store.loaded?.positionsComplete === true`.
    pub positions_complete: bool,
    /// `store.loaded?.orders !== false`.
    pub orders_loaded: bool,
    /// A retained order view cannot prove that a venue's stop slot cleared.
    pub orders_stale: bool,
    /// Earliest send in the current complete account order read, in wall-clock milliseconds.
    pub account_orders_read_at: Option<f64>,
    /// `store.marketsBySymbol[symbol]`.
    pub market: Option<&'a Market>,
    /// `readEnforcedRiskBookForEngine(account, symbol, exchange)?.book`.
    pub live_book: Option<&'a Book>,
    /// Where the orders read of this number stands; it may not have been asked for yet.
    pub orders_read: &'a dyn Fn(u64) -> OrdersRead,
    /// `order.extra?.remainingNative`, which the crate's `Order` does not carry.
    pub remaining_native: &'a dyn Fn(&Order) -> Option<f64>,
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
    /// TS recheckAfter: run the account's maintenance `delay_ms + 100` later; replaces any earlier
    /// recheck of `k`.
    RecheckAfter { k: String, delay_ms: f64 },
    /// The recheck of `k` is no longer wanted (TS clearFirstStopRefusal).
    CancelRecheck { k: String },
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
    },
    /// TS cancelOrders, `initiator: 'autoStop'`.
    Cancel { orders: Vec<Rc<Order>> },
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
    pub stops: Vec<Rc<Order>>,
    pub whole: Option<Rc<Order>>,
    pub reference: Option<f64>,
    pub book: Book,
    pub options: AutoStopOptions,
    pub risk: Option<PlanRisk>,
    /// The plan as telemetry records it (TEAL-631).
    pub decision: AutoStopDecision,
}

/// What the side risks at its stops as they rest, set only for a liquidation clamp.
#[derive(Clone, Debug, PartialEq)]
pub struct PlanRisk {
    pub committed_loss: f64,
    pub currency: String,
}

impl SidePlan {
    fn price(&self) -> Option<f64> {
        match &self.result {
            AutoStopOrRefused::Price(at) => Some(at.price),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Backoff {
    delay: f64,
    retry_at: f64,
}

#[derive(Clone, Copy, Debug)]
struct BlofinStopSlotHold {
    refused_at: f64,
    seen_occupied: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct SentStop {
    before: BTreeSet<String>,
    price: f64,
    size: f64,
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

/// TS: a `sharedStops` entry. Since when no stop works in the side's slot, and since when none
/// shows there.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct SharedStop {
    leaving_at: Option<f64>,
    gone_at: Option<f64>,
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
    whole_pending_until: BTreeMap<String, f64>,
    replaced_pending_cancel: BTreeSet<String>,
    cancel_accepted: BTreeSet<String>,
    uncertain_replacement: BTreeMap<String, SentStop>,
    own_replacements: BTreeMap<String, BTreeSet<String>>,
    awaiting_frame: BTreeMap<String, BTreeSet<String>>,
    stop_awaiting_frame: BTreeMap<String, SentStop>,
    first_stop_refusals: BTreeMap<String, Backoff>,
    blofin_stop_slot_holds: BTreeMap<String, BlofinStopSlotHold>,
    consolidate_cancelled: BTreeSet<String>,
    consolidate_retry: BTreeMap<String, Backoff>,
    consolidate_seen: BTreeMap<String, (String, f64)>,
    near_liquidation_noticed: BTreeSet<String>,
    warned: BTreeMap<String, String>,
    /// Sides whose stop last shared its order with a take profit (Bitunix, TEAL-939).
    shared_stops: BTreeMap<String, SharedStop>,
    events: Vec<Event>,
    /// TEAL-631: what has been recorded of each side.
    telemetry: AutoStopTelemetry,
    /// A sent stop arrives only by an id its answer returned, never by its price: see
    /// [`MaintainerState::arriving_by_id`].
    arrivals_by_id: bool,
    /// [`MaintainerState::cancelling_first`].
    cancels_first: bool,
    /// Stops whose cancel for a replacement was answered, by `side_entry`, until the store drops
    /// them: nothing is placed on their side while one still shows.
    cancelled_first: BTreeSet<String>,
    /// [`MaintainerState::reading_before_first_stop`].
    reads_first: bool,
    /// First stops waiting on an orders read, by `m`.
    first_stop_reads: BTreeMap<String, FirstStopRead>,
    last_read: u64,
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

/// TS: placesBeforeCancel. Hyperliquid's trigger amend mints a new cloid, so it replaces explicitly.
pub fn places_before_cancel(exchange_name: &str) -> bool {
    auto_stop_places_before_cancel(exchange_name) || exchange_name == "hyperliquid"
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

/// BloFin keeps one entire-position TP/SL per side, so a whole take profit fills it as well.
fn has_whole_position_tpsl(view: StoreView<'_>, symbol: &str, side: PositionSide) -> bool {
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

/// TS: sideOpen. Open, flat or unproven, from the store rows.
pub fn side_open(view: &StoreView<'_>, symbol: &str, side: PositionSide) -> Option<bool> {
    if !view.positions_loaded {
        return None;
    }
    let rows: Vec<_> = view
        .positions
        .iter()
        .map(|row| &row.position)
        .filter(|p| p.symbol == symbol && p.side == side)
        .collect();
    if rows.is_empty() {
        return view.positions_complete.then_some(false);
    }
    if rows
        .iter()
        .any(|row| row.contracts.is_finite() && row.contracts != 0.0)
    {
        return Some(true);
    }
    rows.iter()
        .all(|row| row.contracts == 0.0 && row.notional == Some(0.0))
        .then_some(false)
}

/// TS: isOwnedStopLimit. Any own exit-side trigger order that closes, on the loss side of
/// `reference`, carrying a limit.
// ports JS `!(a > b)`, which NaN satisfies; the arguments are the TS closure's captures
#[allow(clippy::neg_cmp_op_on_partial_ord, clippy::too_many_arguments)]
fn is_owned_stop_limit(
    state: &AutoStopState,
    order: &Order,
    orders: &[Rc<Order>],
    account: &str,
    symbol: &str,
    side: PositionSide,
    reference: Option<f64>,
    now: f64,
) -> bool {
    let limit = order
        .extra
        .as_ref()
        .and_then(|extra| extra.conditional_order_price);
    order.symbol == symbol
        && state.owns_auto_stop(order, orders, account, now)
        && order.side == stop_side(side)
        && order.order_type != OrderType::Limit
        && order.order_type != OrderType::Market
        && (order.reduce_only || order.close == Some(true) || order.amount == 0.0)
        && limit.is_some_and(is_positive_finite)
        && (!(order.price > 0.0)
            || reference.is_none_or(|reference| match side {
                PositionSide::Long => order.price < reference,
                PositionSide::Short => order.price > reference,
            }))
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
    let live = view.live_book?;
    let market = view.market?;
    let AccountPolicy::Enforced(policy) = resolve_enforced_risk_account(&state.mode, account)
    else {
        return None;
    };
    let open = side_open(view, symbol, side);
    let orders = view.orders;
    // TEAL-633: while only entries rest their stops keep the first entry's max loss
    let entry_working = orders
        .iter()
        .any(|o| o.symbol == symbol && is_working_opening_row(o, entry_side(side), orders, None));
    let opening = candidate_legs.is_some() && open == Some(false);
    let trade = match open {
        Some(true) => Some(AutoStopTradeState::Open),
        Some(false) if entry_working || opening => Some(AutoStopTradeState::Resting),
        Some(false) => Some(AutoStopTradeState::Flat),
        None => None,
    };
    // always the current max loss: a close must not hand the frozen value on to an add
    let resolved = match trade {
        Some(AutoStopTradeState::Open | AutoStopTradeState::Resting) => {
            let mut current = live.clone();
            current.frozen_max_loss = None;
            pricing
                .read_budget(&current, side)
                .map(|budget| budget.max_loss)
        }
        _ => None,
    };
    state.note_auto_stop_trade(
        account,
        symbol,
        side,
        trade,
        &policy.max_loss,
        resolved,
        opening,
    );
    let book = state.with_frozen_max_loss(live, account, symbol, candidate_legs.is_none());
    state.note_own_attached_legs(account, view.exchange_name, orders, now);
    state.adopt_own_legs_after_fill(account, view.exchange_name, orders, now);
    state.adopt_legacy_auto_stops(account, view.exchange_name, orders, view.orders_loaded, now);
    let working: Vec<Rc<Order>> = orders.iter().filter(|o| is_working(o)).cloned().collect();
    let stops: Vec<Rc<Order>> = working
        .iter()
        .filter(|o| {
            is_loss_stop_for(o, symbol, side) && state.owns_auto_stop(o, orders, account, now)
        })
        .cloned()
        .collect();
    state.keep_own_auto_stops_recorded(account, &stops, now);
    let whole = state.whole_stop_of(account, &working, symbol, side, now);
    if trade == Some(AutoStopTradeState::Open) {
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
        None => pricing.auto_stop_price(&priced, side, &options),
    };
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
        stops,
        whole,
        reference: book.reference_price,
        book: priced,
        options,
        risk,
        decision,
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
    fn warn_once(&mut self, m: &str, message: RuntimeMessage, now: f64) {
        if self.warned.get(m) == Some(&message.text) {
            return;
        }
        self.warned.insert(m.to_owned(), message.text.clone());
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

    fn recheck_after(&mut self, k: &str, delay_ms: f64) {
        self.events.push(Event::RecheckAfter {
            k: k.to_owned(),
            delay_ms,
        });
    }

    /// TS recordAutoStopPlan: the plan's decision, and with `observe` the side's working loss
    /// stops (stops taken over, stops gone).
    fn record_plan(
        &mut self,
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
                    let tagged = is_auto_stop_client_order_id(o.client_order_id.as_deref());
                    (o.id.clone(), tagged, stop_trigger_of(o))
                })
                .collect();
            let complete = view.orders_loaded && !view.orders_stale;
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
        k: &str,
        m: &str,
        view: &StoreView<'_>,
        reason: Option<UnprotectedReason>,
        now: f64,
    ) {
        let Some(side) = AutoStopWhere::of_key(k, view.exchange_name) else {
            return;
        };
        match side_open(view, &side.symbol, side.side) {
            None => {} // unproven: neither starts nor ends a window
            Some(false) => self
                .telemetry
                .protected(k, WindowEnd::Flat, now, &mut self.events),
            Some(true) => {
                let live = view.orders.iter().any(|o| {
                    !o.is_attached()
                        && is_working(o)
                        && is_loss_stop_for(o, &side.symbol, side.side)
                });
                if live {
                    return self
                        .telemetry
                        .protected(k, WindowEnd::StopLive, now, &mut self.events);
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

    fn record_window_end(&mut self, k: &str, end: WindowEnd, now: f64) {
        self.telemetry.protected(k, end, now, &mut self.events);
    }

    fn record_retry(&mut self, k: &str, action: WriteAction, delay: f64, now: f64) {
        if let Some(side) = self.telemetry.side_of(k).cloned() {
            self.telemetry
                .retry(k, &side, action, delay, now, &mut self.events);
        }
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

    /// TS: noteOwnWrite. This session is about to write a loss stop at `price` on the side.
    pub fn note_own_write(&mut self, k: &str, price: f64, now: f64) {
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
            if stop.is_attached() {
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
    fn clear_first_stop_refusal(&mut self, k: &str, m: &str) {
        self.first_stop_reads.remove(m);
        if self.first_stop_refusals.remove(m).is_some() {
            self.events.push(Event::CancelRecheck { k: k.to_owned() });
        }
    }

    pub fn has_blofin_stop_slot_hold(&self) -> bool {
        !self.blofin_stop_slot_holds.is_empty()
    }

    fn wait_for_blofin_stop_slot(
        &mut self,
        m: &str,
        view: StoreView<'_>,
        symbol: &str,
        side: PositionSide,
    ) -> bool {
        let Some(hold) = self.blofin_stop_slot_holds.get_mut(m) else {
            return false;
        };
        let occupied = has_whole_position_tpsl(view, symbol, side);
        hold.seen_occupied |= occupied;
        let relisted = view
            .account_orders_read_at
            .is_some_and(|sent| sent > hold.refused_at);
        let canceled = view.orders.iter().any(|order| {
            order.status == OrderStatus::Canceled
                && order.order_type == OrderType::StopLoss
                && !order.is_attached()
                && is_full_stop(order)
                && is_loss_stop_for(order, symbol, side)
                && order.last_update > hold.refused_at
        });
        if !occupied
            && (canceled
                || (view.orders_loaded && !view.orders_stale && (hold.seen_occupied || relisted)))
        {
            self.blofin_stop_slot_holds.remove(m);
            return false;
        }
        true
    }

    fn forget_consolidation(&mut self, m: &str) {
        self.consolidate_retry.remove(m);
        self.consolidate_seen.remove(m);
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

    fn whole_pending(&self, k: &str, now: f64) -> bool {
        self.whole_pending_until.get(k).copied().unwrap_or(0.0) > now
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

    /// TEAL-898: on a venue that replaces a stop by placing first (Hyperliquid, Bitrue), cancel
    /// the old stop first and place the new one only once that cancel is answered and the store
    /// no longer shows the old stop, so two stops are never live at once.
    pub fn cancelling_first(self) -> Self {
        MaintainerState {
            cancels_first: true,
            ..self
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

    /// Whether a side waits on an orders read, so a cover landing should run its pass.
    pub fn awaits_orders_read(&self) -> bool {
        !self.first_stop_reads.is_empty()
    }

    /// Whether the side of `m` still waits on an orders read.
    pub fn first_stop_waits(&self, m: &str) -> bool {
        self.first_stop_reads.contains_key(m)
    }

    /// Whether a side still waits on this read.
    pub fn awaits_read(&self, read: u64) -> bool {
        self.first_stop_reads.values().any(|held| held.read == read)
    }

    /// TS: noteActingChanged. Another writer may have placed a stop this store has not shown, so
    /// no read asked for before now proves a side empty.
    pub fn forget_orders_reads(&mut self) {
        self.first_stop_reads.clear();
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
                return self.place_unproven(k, m, symbol, held.read, true);
            }
            // unwatched in between: a stop may have been placed since that read
            Some(held) => self.watch_first_stop(held.since, true, now),
        };
        match (view.orders_read)(held.read) {
            OrdersRead::Covers => {
                self.events.push(Event::CancelRecheck { k: k.to_owned() });
                return false;
            }
            OrdersRead::Unprovable => {
                return self.place_unproven(k, m, symbol, held.read, false);
            }
            OrdersRead::Pending => {}
        }
        if past(held.watch_from, FIRST_STOP_READ_WAIT_MS) {
            return self.place_unproven(k, m, symbol, held.read, true);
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
    fn place_unproven(&mut self, k: &str, m: &str, symbol: &str, read: u64, waited: bool) -> bool {
        self.events.push(Event::CancelRecheck { k: k.to_owned() });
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
        let in_store: BTreeSet<&str> = view.orders.iter().map(|o| o.id.as_str()).collect();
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
                && !has_side_entry(self.uncertain_replacement.keys(), k)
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
                    !o.is_attached()
                        && is_loss_stop_for(o, symbol, side)
                        && is_working(o)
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
        if let Some(arrived) = arrived {
            state.remember_own_auto_stop(&arrived.id, account, now);
            self.stop_awaiting_frame.remove(k);
            if !has_side_entry(self.uncertain_replacement.keys(), k)
                && let Some(awaiting) = self.awaiting_frame.get_mut(k)
            {
                awaiting.remove("?");
            }
        }
        if !self.whole_pending(k, now) {
            self.stop_awaiting_frame.remove(k);
        }
        self.stop_awaiting_frame.contains_key(k)
    }

    /// TS: consolidationExtras. Once the side's one stop covers the position, every other own
    /// standalone loss stop at its price or farther. A nearer one stays, except beside a kept Full
    /// stop at the auto price (`price`) or nearer on a `full_slot` venue (TEAL-692).
    #[allow(clippy::too_many_arguments)] // the TS signature
    fn consolidation_extras(
        &self,
        view: &StoreView<'_>,
        k: &str,
        side: PositionSide,
        kept: &Order,
        plan: &SidePlan,
        price: f64,
        sized: f64,
        full_slot: bool,
    ) -> Vec<Rc<Order>> {
        let Some(at) = stop_trigger_of(kept) else {
            return Vec::new();
        };
        if !is_full_stop(kept) && !(sized > 0.0 && view.remaining_of(kept) >= sized - 1e-9 * sized)
        {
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
        plan.stops
            .iter()
            .filter(|o| {
                o.id != kept.id
                    && !o.is_attached()
                    && is_working(o)
                    && stop_trigger_of(o).is_some_and(|trigger| nearer_goes || !nearer(trigger))
                    && !self.consolidate_cancelled.contains(&side_entry(k, &o.id))
            })
            .cloned()
            .collect()
    }

    /// TS: the account round `scheduleAutoStopMaintenance` runs before its passes: the symbols to
    /// visit (both sides each, in order), and the memory of sides no symbol holds any more forgotten.
    /// Keys must be TS-shaped: `k` is `owner\0account\0symbol\0side`, `m` is `lifetime\0k`.
    /// `orders_loaded` is `store.loaded.orders === true`.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_account_round(
        &mut self,
        state: &mut AutoStopState,
        account: &str,
        exchange_name: &str,
        orders: &[Rc<Order>],
        positions: &[HostPosition],
        positions_loaded: bool,
        positions_complete: bool,
        orders_loaded: bool,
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
        let held = |symbol: &str| symbols.iter().any(|held| held == symbol);
        let parts = |key: &str| key.split('\u{0}').map(str::to_owned).collect::<Vec<_>>();
        let gone = |key: &str, at: usize| {
            let parts = parts(key);
            parts.get(at).map(String::as_str) == Some(account)
                && parts.get(at + 1).is_some_and(|symbol| !held(symbol))
        };
        if positions_loaded && positions_complete && orders_loaded {
            self.blofin_stop_slot_holds.retain(|m, _| !gone(m, 2));
            let live: BTreeSet<String> = symbols.iter().cloned().collect();
            state.forget_frozen_max_loss_beyond(account, &live);
            // a side seen open whose symbol now holds nothing: its trade ended
            let ended: Vec<String> = self
                .sides_seen_open
                .iter()
                .filter(|k| gone(k, 1))
                .cloned()
                .collect();
            for k in ended {
                self.sides_seen_open.remove(&k);
                let parts = parts(&k);
                let side = match parts.get(3).map(String::as_str) {
                    Some("short") => PositionSide::Short,
                    _ => PositionSide::Long,
                };
                state.forget_own_auto_stop_legs(account, exchange_name, &parts[2], side, now);
            }
        }
        self.first_stop_reads.retain(|m, _| !gone(m, 2));
        let refused: Vec<String> = self
            .first_stop_refusals
            .keys()
            .filter(|m| gone(m, 2))
            .cloned()
            .collect();
        for m in refused {
            let k = m.split_once('\u{0}').map_or("", |(_, k)| k).to_owned();
            self.clear_first_stop_refusal(&k, &m);
        }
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
        if positions_loaded && positions_complete && orders_loaded {
            let kept: BTreeSet<String> = symbols.iter().cloned().collect();
            self.telemetry.end_windows(
                account,
                WindowEnd::Flat,
                Some(&kept),
                now,
                &mut self.events,
            );
            self.telemetry.forget_sides_beyond(account, &kept);
        }
        symbols
    }

    /// TS: noteSharedStops. Keeps `shared_stops` (Bitunix only) from the list as it is now, on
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
            if is_working(o) && shares_order_with_take_profit(o, view.exchange_name) {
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
                    .any(|o| shares_order_with_take_profit(o, view.exchange_name))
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

    /// TS: stopPutBackLeft. Ms left in which the side's stop may come back, after only its take
    /// profit was cancelled. One of ours sent into that gap would take the one slot, or be
    /// replaced in it. Bounded: cancelling both leaves the same empty side.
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
        self.first_stop_refusals.remove(m);
        self.blofin_stop_slot_holds.remove(m);
        self.consolidate_retry.remove(m);
        self.consolidate_seen.remove(m);
        self.near_liquidation_noticed.remove(m);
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

/// TS: kucoinFilledContracts. Converted as KuCoin's own replacement converts them.
fn kucoin_filled_contracts(view: &StoreView<'_>, order: &Order) -> Option<f64> {
    if order.filled == 0.0 {
        return Some(0.0);
    }
    let multiplier = view.market?.contract_size?;
    if !multiplier.is_finite() || multiplier <= 0.0 {
        return None;
    }
    let filled = order.filled / multiplier;
    (filled.is_finite() && filled >= 0.0).then_some(filled)
}

/// TS: placementAmountOf. `nativeSize` in the order's own amount unit.
// ports JS `!(a > b)`, which NaN satisfies
#[allow(clippy::neg_cmp_op_on_partial_ord)]
pub fn placement_amount_of(view: &StoreView<'_>, order: &Order, native_size: f64) -> Option<f64> {
    if !native_size.is_finite() || native_size < 0.0 {
        return None;
    }
    if view.exchange_name == "kucoin" {
        // KuCoin Futures stores base amounts but its replacement takes a total in contracts (TEAL-866).
        let total = native_size + kucoin_filled_contracts(view, order)?;
        return total.is_finite().then_some(total);
    }
    let current_native = (view.remaining_native)(order).unwrap_or(order.remaining);
    if !(current_native > 0.0) || !(order.remaining > 0.0) {
        return None;
    }
    if current_native == order.remaining {
        return Some(native_size);
    }
    Some(number_from_string(
        &js_to_precision(native_size * order.remaining / current_native, 12.0)
            .expect("precision is in 1..=100"),
    ))
}

/// Why a pass stopped with a warning (TS's thrown errors).
#[derive(Clone, Debug, PartialEq)]
enum PassError {
    /// TS Error: a failed move, worded `autoMoveFailed`; a venue's text or a runtime message.
    Move(Param),
    /// TS OldStopKeptError, worded `autoCancelFailed`.
    OldStopKept(Param),
    Retired,
}

#[derive(Clone, Debug, PartialEq)]
enum After {
    Stop(usize),
    Done,
}

#[derive(Clone, Debug, PartialEq)]
enum Stage {
    Start,
    Stops(usize),
    Final,
    AwaitAmend(After),
    AwaitReplacement {
        stop: Rc<Order>,
        price: f64,
        size: f64,
        before: BTreeSet<String>,
        after: After,
    },
    ReplaceCancel {
        stop: Rc<Order>,
        after: After,
    },
    /// [`MaintainerState::cancelling_first`]: the old stop's cancel, before any replacement.
    AwaitCancelFirst {
        stop: Rc<Order>,
        after: After,
    },
    AwaitReplaceCancel {
        stop: Rc<Order>,
        after: After,
    },
    AwaitExtras(Vec<Rc<Order>>),
    AwaitSideStop {
        before: BTreeSet<String>,
        price: f64,
        amount: f64,
        whole_tpsl_visible: bool,
    },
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
    replaced: BTreeSet<String>,
    claimed: BTreeSet<String>,
    pending_before_pass: bool,
    stage: Stage,
    /// The write `next` asked for, as telemetry records it, until `resolve` hears its answer;
    /// with the moved stop's trigger before the write.
    writing: Option<(WriteAction, WriteDetails, Option<f64>)>,
}

impl SidePass {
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
            replaced: BTreeSet::new(),
            claimed: BTreeSet::new(),
            pending_before_pass: false,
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
            ctx.maintainer.clear_first_stop_refusal(&k, &m);
            ctx.maintainer.forget_consolidation(&m);
            return Some(PassStep::Finished);
        }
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
                ctx.maintainer.clear_first_stop_refusal(&k, &m);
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
            ctx.maintainer.record_plan(&k, &view, plan, true, now);
            ctx.maintainer.observe_side_trigger(
                ctx.state,
                &k,
                &account,
                side,
                &plan.stops,
                view.exchange_name,
                now,
            );
        }
        // a stop on the side ends its emptiness, even one the core then refuses to price
        if plan.as_ref().is_some_and(|plan| {
            plan.whole
                .as_ref()
                .is_some_and(|whole| is_full_stop(whole) || !keeps_full_stop_on(view.exchange_name))
        }) {
            ctx.maintainer.first_stop_reads.remove(&m);
        }
        // nothing on the side: its next trade starts with no memory of this one's stop
        if let Some(SidePlan {
            result: AutoStopOrRefused::None(none),
            ..
        }) = &plan
            && none.reason == AutoStopNoneReason::Flat
        {
            ctx.maintainer.forget_side_trigger(&k);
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
        let Some(plan) = plan else {
            ctx.maintainer.clear_first_stop_refusal(&k, &m);
            ctx.maintainer.forget_consolidation(&m);
            return Some(PassStep::Finished);
        };
        if plan.open == Some(false) {
            ctx.maintainer.near_liquidation_noticed.remove(&m);
            ctx.maintainer.clear_first_stop_refusal(&k, &m);
            ctx.maintainer.blofin_stop_slot_holds.remove(&m);
            ctx.maintainer.forget_consolidation(&m);
        }
        match &plan.result {
            AutoStopOrRefused::None(none) => {
                let reason = self.warn_none(ctx, &plan, none.reason);
                ctx.maintainer
                    .record_protection(&k, &m, &view, Some(reason.into()), now);
                Some(PassStep::Finished)
            }
            // only an opening order is refused, and a pass prices none
            AutoStopOrRefused::Refused(_) => Some(PassStep::Finished),
            AutoStopOrRefused::Price(_) => {
                self.stop_ids = plan.stops.iter().map(|o| o.id.clone()).collect();
                self.initial = Some(plan);
                self.stage = Stage::Start;
                None
            }
        }
    }

    /// TS: the `none` arm of runPasses: say why no stop is kept, naming an own stop-limit.
    /// Returns the reason it gave.
    fn warn_none(
        &self,
        ctx: &mut PassContext<'_, '_>,
        plan: &SidePlan,
        reason: AutoStopNoneReason,
    ) -> AutoStopRefusalReason {
        let (account, symbol, side) = (self.account.as_str(), self.symbol.as_str(), self.side);
        let orders = ctx.view.orders;
        let state = &*ctx.state;
        let now = ctx.now;
        let owned_stop_limit = |o: &Order| {
            is_owned_stop_limit(state, o, orders, account, symbol, side, plan.reference, now)
        };
        // a core from before SDK TEAL-614 answers `unknown`: priced without the stop-limit, a price
        // means cancelling it helps
        let effective = if reason == AutoStopNoneReason::Unknown
            && plan.book.orders.iter().any(|o| owned_stop_limit(o))
        {
            let mut book = plan.book.clone();
            book.orders.retain(|o| !owned_stop_limit(o));
            ctx.pricing.auto_stop_price(&book, side, &plan.options)
        } else {
            plan.result.clone()
        };
        let effective_reason = match &effective {
            AutoStopOrRefused::None(none) => AutoStopRefusalReason::from(none.reason),
            _ => AutoStopRefusalReason::StopLimit,
        };
        let stop_limit = effective_reason == AutoStopRefusalReason::StopLimit;
        // a trader's stop is kept too: auto stop loss never touches it (TEAL-645)
        let has_stop = orders
            .iter()
            .any(|o| is_working(o) && is_loss_stop_for(o, symbol, side));
        let message = if stop_limit {
            Some(messages::auto_stop_limit_cancel(symbol, side))
        } else {
            none_warning(effective_reason, has_stop)
                .map(|message| messages::side_message(symbol, side, message))
        };
        match message {
            Some(message) => ctx.maintainer.warn_once(&self.m, message, now),
            None if reason == AutoStopNoneReason::Flat => ctx.maintainer.clear_warning(&self.m),
            None => {}
        }
        effective_reason
    }

    /// TS applySide's `fresh`: the plan as it is now, while auto stop loss still runs there.
    fn fresh(&self, ctx: &mut PassContext<'_, '_>) -> Option<(SidePlan, f64)> {
        let view = ctx.view;
        if !ctx
            .state
            .auto_stop_active(&self.account, view.market, view.exchange_name)
            || ctx
                .state
                .is_auto_stop_excluded(&self.account, &self.symbol, self.side)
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
            view.exchange_name,
            ctx.now,
        );
        let price = plan.price()?;
        Some((plan, price))
    }

    /// The next write, planned on the snapshot in `ctx`.
    pub fn next(&mut self, ctx: &mut PassContext<'_, '_>) -> PassStep {
        let step = self.advance(ctx);
        if let PassStep::Send(action) = &step {
            self.record_sent(ctx, action);
        }
        step
    }

    /// The outcome of the write `next` asked for; then the following step.
    pub fn resolve(&mut self, ctx: &mut PassContext<'_, '_>, result: SendResult) -> PassStep {
        self.record_answer(ctx, &result);
        self.settle(ctx, result)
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
                Stage::Final => self.final_step(ctx),
                Stage::ReplaceCancel { stop, after } => self.replace_cancel(ctx, stop, after),
                Stage::Finish => {
                    self.finish(ctx, Ok(None));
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
        let outcome = match std::mem::replace(&mut self.stage, Stage::Done) {
            Stage::AwaitAmend(after) => match result {
                SendResult::Failed { message, .. } => Err(PassError::Move(Param::Text(message))),
                _ => Ok(after),
            },
            Stage::AwaitReplacement {
                stop,
                price,
                size,
                before,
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
                        ctx.maintainer.uncertain_replacement.insert(
                            pending_key,
                            SentStop {
                                before,
                                price,
                                size,
                            },
                        );
                        self.replaced.insert(stop.id.clone());
                        Ok(after)
                    }
                    SendResult::Failed { message, .. } => {
                        Err(PassError::Move(Param::Text(message)))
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
                            .extend(ids);
                        ctx.maintainer.replaced_pending_cancel.insert(pending_key);
                        self.stage = Stage::ReplaceCancel { stop, after };
                        return self.next(ctx);
                    }
                    SendResult::AccountChanged => Err(PassError::Retired),
                }
            }
            Stage::AwaitReplaceCancel { stop, after } => {
                let refused = match &result {
                    SendResult::Failed { message, .. } => {
                        // a cancel refused because the order is already gone has done its job
                        let still = ctx.view.orders.iter().any(|o| {
                            o.id == stop.id && (is_working(o) || o.status == OrderStatus::Canceling)
                        });
                        still.then(|| Param::Text(message.clone()))
                    }
                    _ => None,
                };
                match refused {
                    Some(message) => Err(PassError::OldStopKept(message)),
                    None => {
                        ctx.maintainer
                            .cancel_accepted
                            .insert(side_entry(&k, &stop.id));
                        Ok(after)
                    }
                }
            }
            Stage::AwaitCancelFirst { stop, after } => {
                // a cancel refused because the order is already gone has done its job
                let refused = match &result {
                    SendResult::Failed { message, .. } => ctx
                        .view
                        .orders
                        .iter()
                        .any(|o| {
                            o.id == stop.id && (is_working(o) || o.status == OrderStatus::Canceling)
                        })
                        .then(|| Param::Text(message.clone())),
                    _ => None,
                };
                match refused {
                    Some(message) => Err(PassError::Move(message)),
                    None => {
                        ctx.maintainer
                            .cancelled_first
                            .insert(side_entry(&k, &stop.id));
                        ctx.maintainer.recheck_after(&k, WHOLE_PENDING_MS);
                        Ok(after)
                    }
                }
            }
            Stage::AwaitExtras(extras) => match result {
                SendResult::Failed { message, .. } => {
                    // the extras still rest beside the one stop: over-covered, never uncovered
                    let delay = math_min(
                        ctx.maintainer
                            .consolidate_retry
                            .get(&m)
                            .map_or(CONSOLIDATE_RETRY_MS / 2.0, |retry| retry.delay)
                            * 2.0,
                        FIRST_STOP_MAX_BACKOFF_MS,
                    );
                    ctx.maintainer.consolidate_retry.insert(
                        m.clone(),
                        Backoff {
                            delay,
                            retry_at: now + delay,
                        },
                    );
                    ctx.maintainer.recheck_after(&k, delay);
                    ctx.maintainer
                        .record_retry(&k, WriteAction::Cancel, delay, now);
                    Err(PassError::OldStopKept(Param::Text(message)))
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
            Stage::AwaitSideStop {
                before,
                price,
                amount,
                whole_tpsl_visible,
            } => match result {
                SendResult::Failed {
                    message,
                    may_have_taken_effect,
                    fields,
                } => {
                    if may_have_taken_effect {
                        ctx.maintainer.hold_for_frame(&k, &[], now);
                        ctx.maintainer.stop_awaiting_frame.insert(
                            k.clone(),
                            SentStop {
                                before,
                                price,
                                size: amount,
                            },
                        );
                    } else if ctx.view.exchange_name == "blofin"
                        && amount == 0.0
                        && fields.venue_code.as_deref() == Some("102114")
                    {
                        ctx.maintainer.clear_first_stop_refusal(&k, &m);
                        ctx.maintainer.blofin_stop_slot_holds.insert(
                            m.clone(),
                            BlofinStopSlotHold {
                                refused_at: now,
                                seen_occupied: whole_tpsl_visible
                                    || has_whole_position_tpsl(ctx.view, &self.symbol, self.side),
                            },
                        );
                    } else {
                        let delay = math_min(
                            ctx.maintainer
                                .first_stop_refusals
                                .get(&m)
                                .map_or(WHOLE_PENDING_MS / 2.0, |refusal| refusal.delay)
                                * 2.0,
                            FIRST_STOP_MAX_BACKOFF_MS,
                        );
                        ctx.maintainer.first_stop_refusals.insert(
                            m.clone(),
                            Backoff {
                                delay,
                                retry_at: now + delay,
                            },
                        );
                        ctx.maintainer.recheck_after(&k, delay);
                        ctx.maintainer
                            .record_retry(&k, WriteAction::Place, delay, now);
                    }
                    Err(PassError::Move(Param::Text(message)))
                }
                _ => {
                    let ids = match result {
                        SendResult::Done { ids } => ids,
                        _ => Vec::new(),
                    };
                    ctx.maintainer.clear_first_stop_refusal(&k, &m);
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
                    ctx.maintainer.stop_awaiting_frame.insert(
                        k.clone(),
                        SentStop {
                            before,
                            price,
                            size: amount,
                        },
                    );
                    Ok(After::Done)
                }
            },
            other => {
                self.stage = other;
                return PassStep::Finished;
            }
        };
        match outcome {
            Ok(After::Stop(index)) => {
                self.stage = Stage::Stops(index);
                self.next(ctx)
            }
            Ok(After::Done) => {
                self.finish(ctx, Ok(None));
                PassStep::Finished
            }
            Err(error) => {
                self.finish(ctx, Err(error));
                PassStep::Finished
            }
        }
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
        maintainer.uncertain_replacement.retain(|key, _| !gone(key));
        let dropped: Vec<String> = maintainer
            .replaced_pending_cancel
            .iter()
            .filter(|key| gone(key))
            .cloned()
            .collect();
        for key in dropped {
            maintainer.replaced_pending_cancel.remove(&key);
            maintainer.cancel_accepted.remove(&key);
        }
        maintainer.consolidate_cancelled.retain(|key| !gone(key));
        maintainer.cancelled_first.retain(|key| !gone(key));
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
    }

    /// TS applySide's loop over the stops the pass started with.
    fn stop_step(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        index: usize,
    ) -> Result<Option<Action>, PassError> {
        let Some(id) = self.stop_ids.get(index).cloned() else {
            self.stage = Stage::Final;
            return Ok(None);
        };
        let Some((plan, price)) = self.fresh(ctx) else {
            return self.done(ctx);
        };
        if !ctx.settings_current {
            return self.done(ctx);
        }
        self.stage = Stage::Stops(index + 1);
        let Some(stop) = plan.stops.iter().find(|o| o.id == id).cloned() else {
            return Ok(None);
        };
        // TEAL-692: beside the side's Full stop a standalone stop of its own size is consolidated, never moved
        let full_kept = plan.whole.as_ref().is_some_and(|whole| is_full_stop(whole))
            && keeps_full_stop_on(ctx.view.exchange_name);
        if full_kept
            && plan.whole.as_ref().is_some_and(|whole| whole.id != stop.id)
            && !stop.is_attached()
            && !is_full_stop(&stop)
        {
            return Ok(None);
        }
        let (k, now) = (self.k.clone(), ctx.now);
        // moved by another session: it may be the trader's now; not moved until a read shows
        if let Some(wait) = ctx.state.auto_stop_move_recheck(&stop, &self.account, now) {
            ctx.maintainer.recheck_after(&k, wait);
            return Ok(None);
        }
        let pending_key = side_entry(&k, &stop.id);
        if ctx
            .maintainer
            .replaced_pending_cancel
            .contains(&pending_key)
            || ctx
                .maintainer
                .uncertain_replacement
                .contains_key(&pending_key)
        {
            return self.replace(ctx, stop, price, &plan, None, After::Stop(index + 1));
        }
        let at = stop_trigger_of(&stop);
        let clamped = matches!(&plan.result, AutoStopOrRefused::Price(at)
            if at.clamped_by_liquidation || at.clamped_by_venue_band);
        if same_price(at, price, &plan.market)
            || (self.candidate_legs.is_none()
                && !clamped
                && keeps_standing_stop(self.side, at, price))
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
        if places_before_cancel(ctx.view.exchange_name) {
            if stop.is_attached() {
                return Err(PassError::Move(
                    messages::auto_attached_move_unsupported().into(),
                ));
            }
            return self.replace(ctx, stop, price, &plan, None, After::Stop(index + 1));
        }
        ctx.maintainer.note_own_write(&k, price, now);
        self.stage = Stage::AwaitAmend(After::Stop(index + 1));
        Ok(Some(Action::Amend {
            order: stop,
            price: Some(price),
            amount: None,
        }))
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
        let k = self.k.clone();
        let pending_key = side_entry(&k, &stop.id);
        let view = ctx.view;
        let size = size
            .or_else(|| {
                ctx.maintainer
                    .uncertain_replacement
                    .get(&pending_key)
                    .map(|sent| sent.size)
            })
            .unwrap_or_else(|| {
                if is_full_stop(&stop) {
                    0.0
                } else {
                    view.remaining_of(&stop)
                }
            });
        if !size.is_finite() || size < 0.0 || (size == 0.0 && !is_full_stop(&stop)) {
            return Err(PassError::Move(messages::auto_stop_size_unknown().into()));
        }
        if ctx.maintainer.cancels_first {
            return self.cancel_first(ctx, stop, after);
        }
        let maintainer = &mut *ctx.maintainer;
        if let Some(uncertain) = maintainer.uncertain_replacement.get(&pending_key).cloned()
            && !maintainer.replaced_pending_cancel.contains(&pending_key)
        {
            // an unknown outcome: a whole stop at its price that did not rest when it was sent
            let own = maintainer.own_replacements.get(&k);
            let landed = plan
                .stops
                .iter()
                .find(|o| {
                    !o.is_attached()
                        && !uncertain.before.contains(&o.id)
                        && !own.is_some_and(|own| own.contains(&o.id))
                        && !self.claimed.contains(&o.id)
                        && same_price(stop_trigger_of(o), uncertain.price, &plan.market)
                        && (view.remaining_of(o) - uncertain.size).abs()
                            <= 1e-9 * math_max(1.0, uncertain.size)
                })
                .cloned();
            if let Some(landed) = landed {
                self.claimed.insert(landed.id.clone());
                maintainer
                    .own_replacements
                    .entry(k.clone())
                    .or_default()
                    .insert(landed.id.clone());
                maintainer.uncertain_replacement.remove(&pending_key);
                if !has_side_entry(maintainer.uncertain_replacement.keys(), &k)
                    && let Some(awaiting) = maintainer.awaiting_frame.get_mut(&k)
                {
                    awaiting.remove("?");
                }
                maintainer
                    .replaced_pending_cancel
                    .insert(pending_key.clone());
            } else if self.pending_before_pass {
                self.replaced.insert(stop.id.clone());
                return self.continue_after(after);
            } else {
                maintainer.uncertain_replacement.remove(&pending_key);
            }
        }
        if !ctx
            .maintainer
            .replaced_pending_cancel
            .contains(&pending_key)
        {
            // a replacement may already be on its way to a frame: wait for it
            if self.pending_before_pass {
                self.replaced.insert(stop.id.clone());
                return self.continue_after(after);
            }
            let before: BTreeSet<String> = view
                .orders
                .iter()
                .filter(|o| !o.is_attached())
                .map(|o| o.id.clone())
                .collect();
            ctx.maintainer.note_own_write(&k, price, ctx.now);
            let action = Action::PlaceStop {
                symbol: self.symbol.clone(),
                side: stop.side,
                price,
                amount: size,
            };
            self.stage = Stage::AwaitReplacement {
                stop,
                price,
                size,
                before,
                after,
            };
            return Ok(Some(action));
        }
        self.replace_cancel(ctx, stop, after)
    }

    /// [`MaintainerState::cancelling_first`]'s replaceStop: cancel the old stop, once. The final
    /// step places its replacement once the store no longer shows it.
    fn cancel_first(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        stop: Rc<Order>,
        after: After,
    ) -> Result<Option<Action>, PassError> {
        self.replaced.insert(stop.id.clone());
        if ctx
            .maintainer
            .cancelled_first
            .contains(&side_entry(&self.k, &stop.id))
        {
            ctx.maintainer.recheck_after(&self.k, WHOLE_PENDING_MS);
            return self.continue_after(after);
        }
        self.stage = Stage::AwaitCancelFirst {
            stop: Rc::clone(&stop),
            after,
        };
        Ok(Some(Action::Cancel { orders: vec![stop] }))
    }

    /// TS replaceStop after its placement: cancel the old stop, once.
    fn replace_cancel(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        stop: Rc<Order>,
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
        self.stage = Stage::AwaitReplaceCancel {
            stop: Rc::clone(&stop),
            after,
        };
        Ok(Some(Action::Cancel { orders: vec![stop] }))
    }

    fn continue_after(&mut self, after: After) -> Result<Option<Action>, PassError> {
        match after {
            After::Stop(index) => {
                self.stage = Stage::Stops(index);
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
        self.finish(ctx, Ok(None));
        Ok(None)
    }

    fn done_with(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        warning: RuntimeMessage,
    ) -> Result<Option<Action>, PassError> {
        self.stage = Stage::Done;
        self.finish(ctx, Ok(Some(warning)));
        Ok(None)
    }

    /// TS applySide after its loop: keep the side's one stop sized and alone, or place it.
    fn final_step(&mut self, ctx: &mut PassContext<'_, '_>) -> Result<Option<Action>, PassError> {
        let (k, m, now) = (self.k.clone(), self.m.clone(), ctx.now);
        let (account, symbol, side) = (self.account.clone(), self.symbol.clone(), self.side);
        let Some((plan, price)) = self.fresh(ctx) else {
            return self.done(ctx);
        };
        if plan.open != Some(true) || !ctx.settings_current {
            return self.done(ctx);
        }
        // a stop cancelled for its replacement still shows: nothing is placed beside it
        if plan.stops.iter().any(|o| {
            ctx.maintainer
                .cancelled_first
                .contains(&side_entry(&k, &o.id))
        }) {
            ctx.maintainer.recheck_after(&k, WHOLE_PENDING_MS);
            return self.done(ctx);
        }
        let view = ctx.view;
        let position = view
            .positions
            .iter()
            .map(|row| &row.position)
            .find(|p| p.symbol == symbol && p.side == side);
        let sized = match (auto_stop_venue_support(view.exchange_name), position) {
            (
                AutoStopVenueSupport::Supported {
                    stop: AutoStopKind::Sized,
                    ..
                },
                Some(position),
            ) => match native_position_size(position, &plan.market) {
                Some(size) => size,
                None => return Err(PassError::Move(messages::position_unknown().into())),
            },
            _ => 0.0,
        };
        // the whole stop just cancelled for its replacement can still be in the store
        if plan
            .whole
            .as_ref()
            .is_some_and(|whole| self.replaced.contains(&whole.id))
        {
            return self.done(ctx);
        }
        let keeps_full = keeps_full_stop_on(view.exchange_name);
        // TEAL-644: where the venue keeps a Full stop, a Partial is not the side's stop
        let kept = plan
            .whole
            .clone()
            .filter(|whole| is_full_stop(whole) || !keeps_full);
        let Some(kept) = kept else {
            return self.place_or_leave(ctx, &plan, price, sized);
        };
        ctx.maintainer.clear_first_stop_refusal(&k, &m);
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
        let replacing = has_side_entry(
            maintainer
                .uncertain_replacement
                .keys()
                .chain(maintainer.replaced_pending_cancel.iter()),
            &k,
        );
        if !maintainer.stop_awaiting_frame.contains_key(&k) && !replacing {
            maintainer.whole_pending_until.remove(&k);
        }
        // a sized whole stop follows the position: grown first on an add, shrunk after
        if sized > 0.0 && !is_full_stop(&kept) {
            let current = view.remaining_of(&kept);
            if (current - sized).abs() > 1e-12 {
                let Some(amount) = placement_amount_of(&view, &kept, sized) else {
                    return Err(PassError::Move(messages::auto_size_conversion().into()));
                };
                if places_before_cancel(view.exchange_name) {
                    return self.replace(ctx, kept, price, &plan, Some(sized), After::Done);
                }
                self.stage = Stage::AwaitAmend(After::Done);
                return Ok(Some(Action::Amend {
                    order: kept,
                    price: None,
                    amount: Some(amount),
                }));
            }
        }
        // a replacement still settling owns its old stop's cancel
        if replacing
            || self.pending_before_pass
            || ctx.maintainer.stop_awaiting_frame.contains_key(&k)
        {
            return self.done(ctx);
        }
        let extras: Vec<Rc<Order>> = ctx
            .maintainer
            .consolidation_extras(&view, &k, side, &kept, &plan, price, sized, keeps_full)
            .into_iter()
            .filter(|o| !self.replaced.contains(&o.id))
            .collect();
        if extras.is_empty() {
            ctx.maintainer.forget_consolidation(&m);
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
        let picture =
            serde_json::json!([sized, kept.id, view.remaining_of(&kept), extra_ids]).to_string();
        let since = match ctx.maintainer.consolidate_seen.get(&m) {
            Some((seen, since)) if *seen == picture => *since,
            _ => {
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
        self.stage = Stage::AwaitExtras(extras.clone());
        Ok(Some(Action::Cancel { orders: extras }))
    }

    /// TS applySide's tail: no stop of its own is kept, so place one unless something holds it.
    fn place_or_leave(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        plan: &SidePlan,
        price: f64,
        sized: f64,
    ) -> Result<Option<Action>, PassError> {
        let (k, m, now) = (self.k.clone(), self.m.clone(), ctx.now);
        let (account, symbol, side) = (self.account.clone(), self.symbol.clone(), self.side);
        let view = ctx.view;
        if ctx
            .maintainer
            .wait_for_blofin_stop_slot(&m, view, &symbol, side)
            || ctx.maintainer.whole_pending(&k, now)
            || ctx
                .maintainer
                .first_stop_refusals
                .get(&m)
                .is_some_and(|refusal| refusal.retry_at > now)
        {
            return self.done(ctx);
        }
        // after the waits above: a recheck replaces any earlier one of the side, and this one would end theirs
        let put_back_left = ctx.maintainer.stop_put_back_left(&k, &account, &view, now);
        if put_back_left > 0.0 {
            ctx.maintainer.recheck_after(&k, put_back_left);
            return self.done(ctx);
        }
        // a stop another session may have placed and not yet recorded: none is placed beside it
        if let Some(wait) = side_ownership_pending(ctx.state, &account, &view, &symbol, side, now) {
            ctx.maintainer.first_stop_reads.remove(&m);
            ctx.maintainer.recheck_after(&k, wait);
            return self.done(ctx);
        }
        // the trader holds the side's one Full slot: auto stop loss leaves the side to it
        if keeps_full_stop_on(view.exchange_name)
            && let Some(slot) = ctx.state.trader_full_slot_stop(
                &account,
                view.orders,
                &symbol,
                side,
                view.exchange_name,
                now,
            )
        {
            ctx.maintainer.first_stop_reads.remove(&m);
            let at = stop_trigger_of(&slot);
            let past = match at {
                None => true,
                Some(at) => {
                    !same_price(Some(at), price, &plan.market)
                        && match side {
                            PositionSide::Long => at < price,
                            PositionSide::Short => at > price,
                        }
                }
            };
            return if past {
                self.done_with(ctx, messages::auto_trader_full_stop_past(price))
            } else {
                self.done(ctx)
            };
        }
        // the last wait; a tighten's stop is for the order about to be sent and never waits on a read
        if self.candidate_legs.is_none()
            && ctx
                .maintainer
                .awaits_first_stop_read(&k, &m, &symbol, &view, now)
        {
            return self.done(ctx);
        }
        let before: BTreeSet<String> = view
            .orders
            .iter()
            .filter(|o| !o.is_attached())
            .map(|o| o.id.clone())
            .collect();
        ctx.maintainer.note_own_write(&k, price, now);
        self.stage = Stage::AwaitSideStop {
            before,
            price,
            amount: sized,
            whole_tpsl_visible: view.exchange_name == "blofin"
                && sized == 0.0
                && has_whole_position_tpsl(view, &symbol, side),
        };
        Ok(Some(Action::PlaceStop {
            symbol,
            side: stop_side(side),
            price,
            amount: sized,
        }))
    }

    /// TS runPasses after applySide: the warning it returned or threw, else clear and notice.
    fn finish(
        &mut self,
        ctx: &mut PassContext<'_, '_>,
        outcome: Result<Option<RuntimeMessage>, PassError>,
    ) {
        self.stage = Stage::Done;
        let m = self.m.clone();
        let side = self.side;
        let Some(initial) = self.initial.clone() else {
            return;
        };
        let price = initial.price().unwrap_or(f64::NAN);
        let now = ctx.now;
        if self.tighten.is_some() {
            let result = match outcome {
                Err(PassError::Retired) => TightenResult::Retired,
                Err(PassError::Move(message) | PassError::OldStopKept(message)) => {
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
        // TS observeProtection: a refused first stop is a placement refusal, any other throw a failed move
        let view = ctx.view;
        match &outcome {
            Err(PassError::Retired) => {}
            Err(_) => {
                let reason = if ctx.maintainer.first_stop_refusals.contains_key(&m) {
                    UnprotectedReason::PlacementRejected
                } else {
                    UnprotectedReason::MoveFailed
                };
                ctx.maintainer
                    .record_protection(&self.k, &m, &view, Some(reason), now);
            }
            Ok(_) => ctx
                .maintainer
                .record_protection(&self.k, &m, &view, None, now),
        }
        match outcome {
            Err(PassError::Retired) => {}
            Err(PassError::OldStopKept(message)) => ctx.maintainer.warn_once(
                &m,
                messages::auto_cancel_failed(&self.symbol, side, price, Param::reason(message)),
                now,
            ),
            Err(PassError::Move(message)) => ctx.maintainer.warn_once(
                &m,
                messages::auto_move_failed(&self.symbol, side, price, Param::reason(message)),
                now,
            ),
            Ok(Some(warning)) => ctx.maintainer.warn_once(
                &m,
                messages::side_message(&self.symbol, side, warning),
                now,
            ),
            Ok(None) => {
                // a backed-off side returned early with no stop: keep its refusal warning up
                if ctx.maintainer.first_stop_refusals.contains_key(&m)
                    || ctx.maintainer.first_stop_reads.contains_key(&m)
                    || ctx.maintainer.blofin_stop_slot_holds.contains_key(&m)
                    || ctx.maintainer.consolidate_retry.contains_key(&m)
                {
                    return;
                }
                ctx.maintainer.clear_warning(&m);
                if matches!(&initial.result, AutoStopOrRefused::Price(at) if at.clamped_by_liquidation)
                {
                    self.notice_near_liquidation(ctx, &initial, price);
                }
            }
        }
    }

    /// TS: noticeNearLiquidation. Once per position, after every standalone stop rests there.
    fn notice_near_liquidation(&self, ctx: &mut PassContext<'_, '_>, plan: &SidePlan, price: f64) {
        let Some(risk) = &plan.risk else { return };
        if ctx.maintainer.near_liquidation_noticed.contains(&self.m) {
            return;
        }
        let standalone: Vec<&Rc<Order>> = plan.stops.iter().filter(|o| !o.is_attached()).collect();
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
