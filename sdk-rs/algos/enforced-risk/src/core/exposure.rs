//! TS: enforcedRisk.ts, from `WORKING_ENTRY` through `modelTrade`: the working-order sets, small
//! helpers, the side position, exposure split, pending closes, tie orders and the model wrapper.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use safe_cex_num::{js_number_string, math_max, math_min};

use super::walk_trade::walk_trade;
use super::{
    BeyondCause, EPSILON, Lot, MAX_TIE_GROUP, ModelOptions, SidePosition, StopOverride, TradeModel,
    WalkItem, WalkRole, js_comparator_order,
};
use crate::attached_legs::{follows_its_entry, is_waiting_entry_leg};
use crate::currency::{
    RiskCurrencyContext, is_quanto, native_position_size, quote_to_risk_currency,
};
use crate::settings::{EnforcedPolicy, MaxLoss};
use crate::types::{
    self, Book, Candidate, ClassifyOptions, Exposure, Leg, Market, Order, OrderHook, OrderSide,
    OrderStatus, OrderType, Position, PositionMode, PositionSide, PtrKey, StopSize, StopState,
    UnknownBracketEntry,
};
use crate::walk::{
    LossWalkOrder, LossWalkStart, LossWalkStep, LossWalkStepKind, walk_loss_direction,
};

/// Statuses a working entry may hold; a cancel in flight can still fill.
pub(crate) const WORKING_ENTRY: [OrderStatus; 4] = [
    OrderStatus::Open,
    OrderStatus::Creating,
    OrderStatus::Updating,
    OrderStatus::Canceling,
];
/// Statuses a working stop may hold; a stop being cancelled protects nothing.
pub(crate) const WORKING_STOP: [OrderStatus; 3] = [
    OrderStatus::Open,
    OrderStatus::Creating,
    OrderStatus::Updating,
];
/// Exits that trigger only on an adverse move: past the market they fire at once (TEAL-495).
pub(crate) const LOSS_SIDE_STOP: [OrderType; 2] =
    [OrderType::StopLoss, OrderType::TrailingStopLoss];

/// TS: closesOtherLeg. The row targets the other hedge leg than its side opens.
pub(crate) fn closes_other_leg(
    order: &Rc<Order>,
    leg_of: Option<&OrderHook<Option<PositionSide>>>,
) -> bool {
    let leg = leg_of.and_then(|leg_of| leg_of(order));
    leg.is_some_and(|leg| leg != side_of_order(order.side))
}

/// TS: isWorkingOpeningOrder. Pass the book's `legOf` so hedge closers are not counted.
pub fn is_working_opening_order(
    order: &Rc<Order>,
    side: OrderSide,
    leg_of: Option<&OrderHook<Option<PositionSide>>>,
) -> bool {
    order.side == side
        && !order.reduce_only
        && order.close != Some(true)
        && WORKING_ENTRY.contains(&order.status)
        && !closes_other_leg(order, leg_of)
}

/// TS: walkToFlat. The shared walk, ended at the first stop that leaves the trade flat within float noise.
pub(crate) fn walk_to_flat<T: LossWalkOrder + Clone>(
    start: LossWalkStart,
    orders: &[T],
    size_of: &dyn Fn(&T) -> f64,
) -> Vec<LossWalkStep<T>> {
    let mut steps = walk_loss_direction(start, orders, Some(size_of));
    let flat = steps
        .iter()
        .position(|step| step.kind != LossWalkStepKind::Entry && step.size_after <= EPSILON);
    if let Some(flat) = flat {
        steps.truncate(flat + 1);
        steps[flat].size_after = 0.0;
    }
    steps
}

/// TS: remembered. `price` memoized by its arguments; a zero argument is never remembered (-0 stays
/// apart from 0). Keys compare as JS `Map` keys do (SameValueZero).
pub(crate) fn remembered(price: Box<dyn Fn(f64, f64) -> f64>) -> Box<dyn Fn(f64, f64) -> f64> {
    let rows: RefCell<HashMap<(u64, u64), f64>> = RefCell::new(HashMap::new());
    Box::new(move |a: f64, b: f64| {
        if a == 0.0 || b == 0.0 {
            return price(a, b);
        }
        let key = (same_value_zero_bits(a), same_value_zero_bits(b));
        if let Some(value) = rows.borrow().get(&key) {
            return *value;
        }
        let value = price(a, b);
        rows.borrow_mut().insert(key, value);
        value
    })
}

/// TS: mergeSorted. `sorted` with `more` placed as a stable sort of the two by `order` would place them.
pub(crate) fn merge_sorted<T: Clone>(
    sorted: &[T],
    more: Vec<T>,
    order: &dyn Fn(&T, &T) -> f64,
) -> Vec<T> {
    if more.is_empty() {
        return sorted.to_vec();
    }
    let mut more = more;
    more.sort_by(|a, b| js_comparator_order(order(a, b)));
    let mut merged = Vec::with_capacity(sorted.len() + more.len());
    let (mut i, mut j) = (0, 0);
    while i < sorted.len() && j < more.len() {
        if order(&more[j], &sorted[i]) < 0.0 {
            merged.push(more[j].clone());
            j += 1;
        } else {
            merged.push(sorted[i].clone());
            i += 1;
        }
    }
    merged.extend_from_slice(&sorted[i..]);
    merged.extend_from_slice(&more[j..]);
    merged
}

/// TS: sideOfOrder.
pub(crate) fn side_of_order(side: OrderSide) -> PositionSide {
    match side {
        OrderSide::Buy => PositionSide::Long,
        OrderSide::Sell => PositionSide::Short,
    }
}

/// TS: fartherOf. The stop farther from the market on the loss side; undefined ignored.
pub(crate) fn farther_of(side: PositionSide, a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (None, b) => b,
        (a, None) => a,
        (Some(a), Some(b)) => Some(if side == PositionSide::Long {
            math_min(a, b)
        } else {
            math_max(a, b)
        }),
    }
}

/// TS: waitingEntryStops. The stop rows of entries still waiting on the book: each says where its own entry's stop rests.
pub(crate) fn waiting_entry_stops(book: &Book) -> Vec<Rc<Order>> {
    book.orders
        .iter()
        .filter(|order| {
            order.order_type == OrderType::StopLoss
                && WORKING_STOP.contains(&order.status)
                && valid_price(Some(order.price))
                && is_waiting_entry_leg(order, &book.orders)
        })
        .cloned()
        .collect()
}

/// TS: listedStopOf. The farthest of `stops` that is `entry`'s own, at its limit where that exits worse; one being
/// edited counts at both its prices.
pub(crate) fn listed_stop_of(
    side: PositionSide,
    entry: &Rc<Order>,
    stops: &[Rc<Order>],
    edited: Option<&StopOverride>,
) -> Option<f64> {
    stops
        .iter()
        .filter(|stop| is_waiting_entry_leg(stop, std::slice::from_ref(entry)))
        .fold(None, |far, stop| {
            let to = edited
                .filter(|edited| edited.order_id == stop.id)
                .and_then(|edited| valid_or_undefined(Some(edited.price)));
            let limit = stop
                .extra
                .as_ref()
                .and_then(|extra| extra.conditional_order_price);
            let exit = farther_of(side, Some(stop.price), valid_or_undefined(limit));
            farther_of(side, far, farther_of(side, exit, to))
        })
}

/// TS: entryOfStop. The working entry `stop` is attached to.
pub(crate) fn entry_of_stop<'a>(
    book: &'a Book,
    entry_side: OrderSide,
    stop: &Rc<Order>,
) -> Option<&'a Rc<Order>> {
    book.orders.iter().find(|row| {
        is_working_opening_order(row, entry_side, book.leg_of.as_ref())
            && is_waiting_entry_leg(stop, std::slice::from_ref(*row))
    })
}

/// TS: listedSizeOf. The size `entry`'s own `stops` close, each its own; everything for a whole one and for one that is
/// part of the entry. `None` where none is listed.
pub(crate) fn listed_size_of(
    book: &Book,
    entry: &Rc<Order>,
    stops: &[Rc<Order>],
    edited: Option<&StopOverride>,
) -> Option<f64> {
    stops
        .iter()
        .filter(|stop| is_waiting_entry_leg(stop, std::slice::from_ref(entry)))
        .fold(None, |total, stop| {
            let to = edited
                .filter(|edited| edited.order_id == stop.id)
                .and_then(|edited| edited.native_size);
            let size = match to {
                _ if follows_its_entry(stop, entry) => f64::INFINITY,
                Some(StopSize::Whole) => f64::INFINITY,
                Some(StopSize::Native(size)) => size,
                None if stop.close == Some(true) || stop.amount == 0.0 => f64::INFINITY,
                None => (book.native_remaining)(stop),
            };
            Some(total.unwrap_or(0.0) + size)
        })
}

/// TS: isPartlyStopped. Whether an entry lists stops of its own that close less than all of `native_size`.
pub(crate) fn is_partly_stopped(listed_size: Option<f64>, native_size: f64) -> bool {
    listed_size.is_some_and(|size| size.is_nan() || size < native_size - EPSILON)
}

/// TS: pricesEntryStop. Whether an edit of `stop`, one of a waiting entry's `stops`, is priced through that entry, so
/// it is counted once. Not moved farther past its own limit, where it would never fill.
pub(crate) fn prices_entry_stop(
    book: &Book,
    entry_side: OrderSide,
    stops: &[Rc<Order>],
    stop: &Rc<Order>,
    to: &StopOverride,
) -> bool {
    if !stops.iter().any(|row| Rc::ptr_eq(row, stop)) {
        return false;
    }
    let past = |a: f64, b: f64| {
        if entry_side == OrderSide::Buy {
            a < b
        } else {
            a > b
        }
    };
    let limit = stop
        .extra
        .as_ref()
        .and_then(|extra| extra.conditional_order_price)
        .filter(|limit| valid_price(Some(*limit)));
    if past(to.price, stop.price) && limit.is_some_and(|limit| past(to.price, limit)) {
        return false;
    }
    entry_of_stop(book, entry_side, stop).is_some()
}

/// TS: entrySideOf.
pub(crate) fn entry_side_of(side: PositionSide) -> OrderSide {
    match side {
        PositionSide::Long => OrderSide::Buy,
        PositionSide::Short => OrderSide::Sell,
    }
}

/// TS: sumSizes.
pub(crate) fn sum_sizes(legs: &[Leg]) -> f64 {
    legs.iter().fold(0.0, |total, leg| total + leg.native_size)
}

/// TS: isHedged.
pub(crate) fn is_hedged(positions: &[Position]) -> bool {
    positions
        .iter()
        .any(|position| position.position_mode == Some(PositionMode::Hedged))
}

/// TS: isPositiveFinite (`number | null | undefined`).
pub(crate) fn is_positive_finite(value: Option<f64>) -> bool {
    value.is_some_and(types::is_positive_finite)
}

/// TS: validPrice (an alias of `isPositiveFinite`).
pub(crate) fn valid_price(value: Option<f64>) -> bool {
    is_positive_finite(value)
}

/// TS: validSize (an alias of `isPositiveFinite`).
pub(crate) fn valid_size(value: Option<f64>) -> bool {
    is_positive_finite(value)
}

/// TS: validOrUndefined.
pub(crate) fn valid_or_undefined(value: Option<f64>) -> Option<f64> {
    value.filter(|value| types::is_positive_finite(*value))
}

/// TS: conversionReady. Quanto PnL divides by the BTC price; without one every loss reads as zero.
pub(crate) fn conversion_ready(ctx: &RiskCurrencyContext) -> bool {
    !is_quanto(&ctx.market) || valid_price(ctx.btc_price)
}

/// TS: takerFeeOf (`market.takerFee ?? ENFORCED_RISK_FALLBACK_TAKER_FEE`).
pub(crate) fn taker_fee_of(ctx: &RiskCurrencyContext) -> f64 {
    ctx.market
        .taker_fee
        .unwrap_or(super::ENFORCED_RISK_FALLBACK_TAKER_FEE)
}

/// TS: validRate.
pub(crate) fn valid_rate(rate: f64) -> bool {
    rate.is_finite() && rate >= 0.0
}

/// TS: costsReady (`policy` is only read for `bufferBps`).
pub(crate) fn costs_ready(ctx: &RiskCurrencyContext, policy: &EnforcedPolicy) -> bool {
    valid_rate(taker_fee_of(ctx)) && valid_rate(policy.buffer_bps)
}

/// TS: sidePosition. Every open row on the side, one lot each; `None` when a row's size or entry is unknown.
pub(crate) fn side_position(book: &Book, side: PositionSide) -> Option<SidePosition> {
    let mut lots = Vec::new();
    for position in &book.positions {
        if position.side != side {
            continue;
        }
        let native_size = native_position_size(position, &book.ctx.market)?;
        if !native_size.is_finite() {
            return None;
        }
        if native_size <= 0.0 {
            continue;
        }
        // an entry of 0 would price the lot as profit
        if !valid_price(Some(position.entry_price)) {
            return None;
        }
        lots.push(Lot {
            size: native_size,
            price: position.entry_price,
        });
    }
    Some(SidePosition {
        native_size: lots.iter().fold(0.0, |total, lot| total + lot.size),
        lots,
    })
}

/// TS: holdsPositionOn.
pub(crate) fn holds_position_on(book: &Book, side: PositionSide) -> bool {
    side_position(book, side).map_or(0.0, |position| position.native_size) > 0.0
}

/// TS: classifyExposure. Split an order into what it closes and what it opens (§5.4).
#[allow(clippy::neg_cmp_op_on_partial_ord)]
pub fn classify_exposure(
    candidate: &Candidate,
    positions: &[Position],
    market: &Market,
    options: &ClassifyOptions,
) -> Exposure {
    let pending_closes = options.pending_closes.unwrap_or(0.0);
    let reduce_only_market = options.reduce_only_market.unwrap_or(false);
    let total = sum_sizes(&candidate.legs);
    let opening_side = side_of_order(candidate.side);
    let split = |reducing_size: f64, opening_size: f64, unknown: bool| Exposure {
        reducing_size,
        opening_size,
        opening_side,
        unknown,
    };
    if candidate.reduce_only == Some(true) || candidate.closes_position == Some(true) {
        return split(total, 0.0, false);
    }
    if is_hedged(positions) {
        let closes_leg = candidate
            .position_side
            .is_some_and(|leg| leg != opening_side);
        return if closes_leg {
            split(total, 0.0, false)
        } else {
            split(0.0, total, false)
        };
    }
    let mut opposite = 0.0;
    for position in positions {
        if position.side == opening_side {
            continue;
        }
        match native_position_size(position, market) {
            None => return split(0.0, total, true),
            Some(native_size) => opposite += native_size,
        }
    }
    let at_once = candidate
        .legs
        .iter()
        .all(|leg| leg.market_filled && leg.trigger.is_none());
    if !at_once || !reduce_only_market || opposite <= 0.0 {
        return split(0.0, total, false);
    }
    // NaN is unreadable; Infinity is an unsized close in flight, which may take the whole position
    if !(pending_closes >= 0.0) {
        return split(0.0, total, true);
    }
    let credit = math_min(total, math_max(0.0, opposite - pending_closes));
    // float noise in either part is no order: a 1e-17 opening would read as a flip
    let noise = 1e-9 * total;
    let reducing_size = if credit <= noise {
        0.0
    } else if total - credit <= noise {
        total
    } else {
        credit
    };
    split(reducing_size, total - reducing_size, false)
}

/// TS: pendingCloseSize. One-way: what orders on `side` may close of the opposite position first.
pub(crate) fn pending_close_size(book: &Book, side: OrderSide) -> f64 {
    let mut total = 0.0;
    for order in &book.orders {
        if !is_working_opening_order(order, side, None) {
            continue;
        }
        let remaining = (book.native_remaining)(order);
        total += if remaining.is_finite() && remaining >= 0.0 {
            remaining
        } else {
            f64::NAN
        };
    }
    for entry in book.extra_entries.iter().flatten() {
        if entry.side != side {
            continue;
        }
        let size = entry.native_size;
        total += if size.is_finite() && size >= 0.0 {
            size
        } else if entry.close_only && size == f64::INFINITY {
            f64::INFINITY
        } else {
            f64::NAN
        };
    }
    total
}

/// TS: ordersAtTie. `own_brackets` maps an entry item (by `PtrKey`) to its own bracket stop item;
/// `stops` and the result's items are the caller's `Rc`s. `None` past `MAX_TIE_GROUP` or `limit`.
pub(crate) fn orders_at_tie(
    entries: &[Rc<WalkItem>],
    stops: &[Rc<WalkItem>],
    own_brackets: &BTreeMap<PtrKey, Rc<WalkItem>>,
    exit_of: &dyn Fn(&WalkItem) -> f64,
    limit: usize,
) -> Option<Vec<Vec<Rc<WalkItem>>>> {
    if entries.len() + stops.len() > MAX_TIE_GROUP {
        return None;
    }
    let mut tie = Tie {
        stops,
        own_brackets,
        exit_of,
        limit,
        keys: HashMap::new(),
        orders: Vec::new(),
        index: HashMap::new(),
    };
    if tie.permute(entries, &[]) {
        Some(tie.orders.into_iter().map(|(_, order)| order).collect())
    } else {
        None
    }
}

/// `ordersAtTie`'s recursion state. `orders` keeps a JS `Map`'s insertion order; a key set again
/// keeps its place and takes the newer order.
struct Tie<'a> {
    stops: &'a [Rc<WalkItem>],
    own_brackets: &'a BTreeMap<PtrKey, Rc<WalkItem>>,
    exit_of: &'a dyn Fn(&WalkItem) -> f64,
    limit: usize,
    keys: HashMap<PtrKey, String>,
    orders: Vec<(String, Vec<Rc<WalkItem>>)>,
    index: HashMap<String, usize>,
}

impl Tie<'_> {
    fn key_of(&mut self, item: &Rc<WalkItem>) -> String {
        if let Some(key) = self.keys.get(&PtrKey::of(item)) {
            return key.clone();
        }
        let key = match &item.role {
            WalkRole::Entry(entry) => format!(
                "e{}:{}:{}:{}",
                js_number_string(entry.fill_price),
                js_number_string(item.remaining),
                entry.bracket.map(js_number_string).unwrap_or_default(),
                entry.candidate
            ),
            WalkRole::Stop(stop) => format!(
                "s{}:{}:{}",
                js_number_string((self.exit_of)(item)),
                js_number_string(item.remaining),
                stop.position
            ),
        };
        self.keys.insert(PtrKey::of(item), key.clone());
        key
    }

    /// With the entries in `sequence`, each stop's gap: 0 before every entry, k after the k-th.
    fn place(&mut self, sequence: &[Rc<WalkItem>]) -> bool {
        let earliest: Vec<usize> = self
            .stops
            .iter()
            .map(|stop| {
                sequence
                    .iter()
                    .position(|entry| {
                        self.own_brackets
                            .get(&PtrKey::of(entry))
                            .is_some_and(|bracket| Rc::ptr_eq(bracket, stop))
                    })
                    .map_or(0, |at| at + 1)
            })
            .collect();
        let mut gaps = vec![0; self.stops.len()];
        self.assign(0, sequence, &earliest, &mut gaps)
    }

    fn assign(
        &mut self,
        i: usize,
        sequence: &[Rc<WalkItem>],
        earliest: &[usize],
        gaps: &mut [usize],
    ) -> bool {
        if i == self.stops.len() {
            let stops = self.stops;
            let gap = |k: usize| {
                stops
                    .iter()
                    .zip(gaps.iter())
                    .filter(move |(_, gap)| **gap == k)
                    .map(|(stop, _)| stop.clone())
            };
            let mut order: Vec<Rc<WalkItem>> = gap(0).collect();
            for (k, entry) in sequence.iter().enumerate() {
                order.push(entry.clone());
                order.extend(gap(k + 1));
            }
            let key = order
                .iter()
                .map(|item| self.key_of(item))
                .collect::<Vec<_>>()
                .join("|");
            match self.index.get(&key) {
                Some(&at) => self.orders[at].1 = order,
                None => {
                    self.index.insert(key.clone(), self.orders.len());
                    self.orders.push((key, order));
                }
            }
            return self.orders.len() <= self.limit;
        }
        gaps[i] = earliest[i];
        while gaps[i] <= sequence.len() {
            if !self.assign(i + 1, sequence, earliest, gaps) {
                return false;
            }
            gaps[i] += 1;
        }
        true
    }

    fn permute(&mut self, left: &[Rc<WalkItem>], sequence: &[Rc<WalkItem>]) -> bool {
        if left.is_empty() {
            return self.place(sequence);
        }
        let mut tried: Vec<String> = Vec::new();
        for (i, entry) in left.iter().enumerate() {
            let key = self.key_of(entry);
            if tried.contains(&key) {
                continue;
            }
            tried.push(key);
            let rest: Vec<Rc<WalkItem>> = left[..i].iter().chain(&left[i + 1..]).cloned().collect();
            let mut next = sequence.to_vec();
            next.push(entry.clone());
            if !self.permute(&rest, &next) {
                return false;
            }
        }
        true
    }
}

/// A JS object key set: in place where present, else appended.
fn set_view(
    views: &mut Vec<(String, Vec<Rc<BeyondCause>>)>,
    view: String,
    causes: Vec<Rc<BeyondCause>>,
) {
    match views.iter_mut().find(|(key, _)| *key == view) {
        Some(row) => row.1 = causes,
        None => views.push((view, causes)),
    }
}

/// A `Map` key as JS compares it (SameValueZero; zero is never a key here).
fn same_value_zero_bits(value: f64) -> u64 {
    if value.is_nan() {
        f64::NAN.to_bits()
    } else {
        value.to_bits()
    }
}

/// TS: resolveMaxLoss. A frozen side max loss wins; percent of the adjusted balance, or the amount.
pub(crate) fn resolve_max_loss(
    book: &Book,
    side: PositionSide,
    max_loss: &MaxLoss,
    conversion_price: f64,
) -> f64 {
    let frozen = book.frozen_max_loss.and_then(|frozen| match side {
        PositionSide::Long => frozen.long,
        PositionSide::Short => frozen.short,
    });
    if let Some(frozen) = frozen.filter(|frozen| types::is_positive_finite(*frozen)) {
        return frozen;
    }
    match max_loss {
        MaxLoss::PercentOfAdjustedBalance { value } => {
            if book.adjusted_balance.is_finite() && book.adjusted_balance > 0.0 {
                (value / 100.0) * book.adjusted_balance
            } else {
                0.0
            }
        }
        MaxLoss::Amount { value } => quote_to_risk_currency(&book.ctx, *value, conversion_price),
    }
}

/// TS: coversEveryEntry. The walk priced the trade, and nothing fills after the stops have closed it.
pub(crate) fn covers_every_entry(model: &TradeModel) -> bool {
    model.unknown.is_none()
        && model.entries_beyond_last_stop == 0
        && !model.candidate_beyond_last_stop
}

/// TS: modelTrade. The forward function, fail-closed over cancels (TEAL-485). `options` default `{}`.
pub(crate) fn model_trade(
    book: &Book,
    side: PositionSide,
    policy: &EnforcedPolicy,
    position: &SidePosition,
    options: &ModelOptions,
) -> TradeModel {
    let mut model = walk_trade(book, side, policy, position, options);
    if !model.mixed_brackets {
        return model;
    }
    let candidate_legs = options.candidate_legs.as_deref().unwrap_or(&[]);
    let resting_candidate = candidate_legs
        .iter()
        .any(|leg| !(leg.market_filled && leg.trigger.is_none()));
    // flat with no venue or planned stop, an at-once candidate's own stop may close only its own lot
    let own_lot_only = position.native_size <= 0.0 && model.stop_state == StopState::None;
    let mut bare_options = options.clone();
    bare_options.unbracketed_only = true;
    if (resting_candidate || own_lot_only)
        && (valid_price(options.attached_stop) || options.carry_bracket)
    {
        bare_options.candidate_legs = None;
        bare_options.attached_stop = None;
        bare_options.carry_bracket = false;
    }
    let bare = walk_trade(book, side, policy, position, &bare_options);
    let mut beyond_by_view = model.beyond_by_view.take().unwrap_or_default();
    for (view, causes) in bare.beyond_by_view.iter().flatten() {
        set_view(&mut beyond_by_view, format!("bare.{view}"), causes.clone());
    }
    // the bare walk is the world with every entry carrying a stop cancelled; a candidate it drops is no such world
    model.venue_floor = if candidate_legs.is_empty() {
        math_max(model.venue_floor, bare.venue_floor)
    } else {
        f64::NEG_INFINITY
    };
    // with no stop at all (flat, nothing planned), the bare walk is unbounded with nothing beyond: every entry it holds
    let open = covers_every_entry(&bare)
        && !bare.committed_loss.is_finite()
        && model.committed_loss.is_finite();
    if bare.unknown.is_some() || !covers_every_entry(&model) || (covers_every_entry(&bare) && !open)
    {
        model.beyond_by_view = Some(beyond_by_view);
        return model;
    }
    let causes = if open {
        bare.resting.clone().unwrap_or_default()
    } else {
        bare.beyond_causes.clone().unwrap_or_default()
    };
    let stranded: Vec<UnknownBracketEntry> = causes
        .iter()
        .map(|cause| cause.named.as_ref().clone())
        .collect();
    if open {
        set_view(&mut beyond_by_view, "bare.open".into(), causes.clone());
    }
    model.beyond_unknown_entries = None;
    model.beyond_by_view = Some(beyond_by_view);
    model.committed_loss = f64::INFINITY;
    model.entries_beyond_last_stop = if open {
        causes.len()
    } else {
        bare.entries_beyond_last_stop
    };
    model.candidate_beyond_last_stop = bare.candidate_beyond_last_stop;
    if !causes.is_empty() {
        model.beyond_causes = Some(causes);
    }
    if !stranded.is_empty() {
        model.beyond_unknown_entries = Some(stranded);
    }
    model
}
