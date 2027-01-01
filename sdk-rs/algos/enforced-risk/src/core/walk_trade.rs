//! TS: enforcedRisk.ts `walkTrade`, the forward function (§4.1): price walks toward the stops,
//! filling every working entry and firing every stop on the way; what does the trade lose, fees
//! and buffer included? One TS function; its closures that share the walk's state are methods of
//! the private structs below (`Walk`, `Collect`, `Phases`, `Worlds`), in TS order.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use safe_cex_num::{js_number_string, math_max, math_max_of, math_min, math_min_of, math_round};

use super::entry_stop::{cancellable_entries, cancelled_with, may_rest, same_entry};
use super::exposure::{
    LOSS_SIDE_STOP, WORKING_STOP, entry_side_of, farther_of, is_partly_stopped,
    is_working_opening_order, listed_size_of, listed_stop_of, merge_sorted, orders_at_tie,
    prices_entry_stop, remembered, resolve_max_loss, taker_fee_of, valid_or_undefined, valid_price,
    valid_size, waiting_entry_stops, walk_to_flat,
};
use super::small_stop::{Part, SmallStops};
use super::{
    BeyondCause, EPSILON, EntrySet, EntrySource, Lot, MASS_GRAIN, MAX_FLOOR_BRACKETS,
    MAX_TERM_WORLDS, MAX_TIE_ORDERS, MAX_TIE_PRICES, MAX_TIE_WORK, ModelOptions, ModelUnknown,
    SidePosition, TradeModel, WalkEntry, WalkItem, WalkRole, WalkStop, WalkedLeg,
    js_comparator_order,
};
use crate::attached_legs::is_waiting_entry_leg;
use crate::currency::{RiskCurrencyContext, pnl_in_risk_currency, position_value_in_risk_currency};
use crate::settings::EnforcedPolicy;
use crate::types::{
    Book, Leg, OrderStopScope, OrderType, PositionSide, PtrKey, StopSize, StopSlice, StopState,
    UnknownBracketEntry,
};
use crate::walk::{LossWalkStart, LossWalkStep, LossWalkStepKind};

type Step = LossWalkStep<Rc<WalkItem>>;
/// A `walkToFlat` result, compared by identity (`phaseIds`, `allSteps`).
type FlatWalk = Rc<Vec<Step>>;
type WalkOrder<'a> = &'a dyn Fn(&Rc<WalkItem>, &Rc<WalkItem>) -> f64;
type Masses = Vec<Vec<f64>>;
/// A `remembered` price.
type Remembered = Box<dyn Fn(f64, f64) -> f64>;

/// A JS `Map`/`Set` key for a number (SameValueZero).
fn key_bits(value: f64) -> u64 {
    if value.is_nan() {
        f64::NAN.to_bits()
    } else if value == 0.0 {
        0
    } else {
        value.to_bits()
    }
}

/// `new Set(numbers)`: first occurrences, SameValueZero.
fn unique_numbers(values: impl IntoIterator<Item = f64>) -> Vec<f64> {
    let mut seen: Vec<u64> = Vec::new();
    let mut out = Vec::new();
    for value in values {
        let key = key_bits(value);
        if !seen.contains(&key) {
            seen.push(key);
            out.push(value);
        }
    }
    out
}

/// `new Set(rcs)`: first occurrences, by identity.
fn unique_rcs<T>(values: impl IntoIterator<Item = Rc<T>>) -> Vec<Rc<T>> {
    let mut out: Vec<Rc<T>> = Vec::new();
    for value in values {
        if !out.iter().any(|seen| Rc::ptr_eq(seen, &value)) {
            out.push(value);
        }
    }
    out
}

/// `a === b` for `number | undefined`.
fn strict_eq(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn sort_items(items: &mut [Rc<WalkItem>], order: WalkOrder<'_>) {
    items.sort_by(|a, b| js_comparator_order(order(a, b)));
}

fn sum_lots(lots: &[Lot]) -> f64 {
    lots.iter().fold(0.0, |total, lot| total + lot.size)
}

fn is_stop(item: &WalkItem) -> bool {
    matches!(item.role, WalkRole::Stop(_))
}

fn is_position_stop(item: &WalkItem) -> bool {
    matches!(&item.role, WalkRole::Stop(stop) if stop.position)
}

fn entry_of(item: &WalkItem) -> Option<&WalkEntry> {
    match &item.role {
        WalkRole::Entry(entry) => Some(entry),
        WalkRole::Stop(_) => None,
    }
}

fn walked_leg(leg: &Leg) -> WalkedLeg {
    WalkedLeg {
        price: leg.price,
        native_size: leg.native_size,
        market_filled: leg.market_filled,
        trigger: leg.trigger,
        worst_fill: None,
        latest_rest: None,
        filled: false,
        alternate_terms: false,
        known_stops: None,
    }
}

/// TS: walkEntry. `resting` is spread in by the callers that have one.
fn walk_entry(
    leg: &WalkedLeg,
    candidate: bool,
    price: f64,
    fill_price: f64,
    bracket: Option<f64>,
    resting: Option<Rc<BeyondCause>>,
) -> WalkItem {
    WalkItem {
        order_type: OrderType::Limit,
        price,
        amount: leg.native_size,
        filled: 0.0,
        remaining: leg.native_size,
        reduce_only: false,
        role: WalkRole::Entry(WalkEntry {
            candidate,
            fill_price,
            bracket,
            resting,
        }),
    }
}

/// The remembered fee and loss of one walk (`fee`, `lossAt`).
struct Pricer {
    ctx: Rc<RiskCurrencyContext>,
    is_long: bool,
    fee: Remembered,
    loss_at: RefCell<HashMap<u64, Remembered>>,
}

impl Pricer {
    fn new(ctx: &RiskCurrencyContext, is_long: bool, fee_rate: f64) -> Self {
        let ctx = Rc::new(ctx.clone());
        let fee_ctx = ctx.clone();
        let fee = remembered(Box::new(move |size, price| {
            position_value_in_risk_currency(&fee_ctx, size, price).abs() * fee_rate
        }));
        Pricer {
            ctx,
            is_long,
            fee,
            loss_at: RefCell::new(HashMap::new()),
        }
    }

    fn fee(&self, size: f64, price: f64) -> f64 {
        (self.fee)(size, price)
    }

    /// Keyed by `size` as a `Map` keys it: a -0 after a 0 prices with the 0 it was first made for.
    fn loss(&self, size: f64, entry: f64, exit: f64) -> f64 {
        let mut loss_at = self.loss_at.borrow_mut();
        let at = loss_at.entry(key_bits(size)).or_insert_with(|| {
            let ctx = self.ctx.clone();
            let is_long = self.is_long;
            remembered(Box::new(move |from, to| {
                -pnl_in_risk_currency(&ctx, size, from, to, is_long)
            }))
        });
        at(entry, exit)
    }
}

/// `placeOwnTerms`'s answer.
#[derive(Clone, Copy)]
struct Own {
    fill_price: f64,
    walk_at: Option<f64>,
}

/// `placeEntry`'s answer.
#[derive(Clone)]
struct Placed {
    fill_price: f64,
    walk_at: Option<f64>,
    places: Vec<Option<f64>>,
}

/// The walk's fixed context and the closures over it.
struct Walk {
    is_long: bool,
    reference: f64,
    buffer: f64,
    pricer: Pricer,
    unknown: Cell<Option<ModelUnknown>>,
}

impl Walk {
    /// `unknown ??= value`.
    fn note(&self, value: ModelUnknown) {
        if self.unknown.get().is_none() {
            self.unknown.set(Some(value));
        }
    }

    fn entry_fill(&self, price: f64, market: bool) -> f64 {
        if !market {
            return price;
        }
        price
            * if self.is_long {
                1.0 + self.buffer
            } else {
                1.0 - self.buffer
            }
    }

    fn exit_fill(&self, price: f64, market: bool) -> f64 {
        if !market {
            return price;
        }
        price
            * if self.is_long {
                1.0 - self.buffer
            } else {
                1.0 + self.buffer
            }
    }

    fn on_loss_side(&self, price: f64) -> bool {
        if self.is_long {
            price < self.reference
        } else {
            price > self.reference
        }
    }

    fn worse_entry(&self, a: f64, b: f64) -> f64 {
        if self.is_long {
            math_max(a, b)
        } else {
            math_min(a, b)
        }
    }

    fn worse_exit(&self, a: f64, b: f64) -> f64 {
        if self.is_long {
            math_min(a, b)
        } else {
            math_max(a, b)
        }
    }

    /// `a` is reached after `b` as price walks toward the stops.
    fn reached_after(&self, a: f64, b: f64) -> bool {
        if self.is_long { a < b } else { a > b }
    }

    /// `fartherOf(side, a, b) as number` with both defined.
    fn farther(&self, a: f64, b: f64) -> f64 {
        if self.is_long {
            math_min(a, b)
        } else {
            math_max(a, b)
        }
    }

    fn fee(&self, size: f64, price: f64) -> f64 {
        self.pricer.fee(size, price)
    }

    fn loss(&self, size: f64, entry: f64, exit: f64) -> f64 {
        self.pricer.loss(size, entry, exit)
    }

    /// TS: placeOwnTerms.
    fn place_own_terms(&self, leg: &WalkedLeg) -> Result<Own, ModelUnknown> {
        if !valid_size(Some(leg.native_size)) {
            return Err(ModelUnknown::UnknownSize);
        }
        if let Some(trigger) = leg.trigger {
            if !valid_price(Some(trigger)) || !(leg.market_filled || valid_price(Some(leg.price))) {
                return Err(ModelUnknown::NoPrice);
            }
            if self.on_loss_side(trigger) {
                // inactive until price reaches the trigger; a limit beyond it then rests until price reaches that
                let walk_at = if leg.market_filled {
                    trigger
                } else if self.is_long {
                    math_min(trigger, leg.price)
                } else {
                    math_max(trigger, leg.price)
                };
                let at = if leg.market_filled {
                    trigger
                } else {
                    leg.price
                };
                return Ok(Own {
                    walk_at: Some(walk_at),
                    fill_price: self.entry_fill(at, leg.market_filled),
                });
            }
        }
        let mut leg_price = leg.price;
        if !valid_price(Some(leg_price)) {
            // a market row fills at the market; a resting row with no price could rest anywhere
            if !leg.market_filled {
                return Err(ModelUnknown::NoPrice);
            }
            leg_price = self.reference;
        }
        let fill_price = self.entry_fill(leg_price, leg.market_filled);
        Ok(Own {
            fill_price,
            walk_at: (!leg.market_filled && self.on_loss_side(leg_price)).then_some(fill_price),
        })
    }

    /// TS: placeEntry. Every place an entry may stand (TEAL-504); `walk_at` is the latest on the walk.
    fn place_entry(&self, leg: &WalkedLeg) -> Result<Placed, ModelUnknown> {
        let placed = self.place_own_terms(leg)?;
        let mut fill_price = placed.fill_price;
        let mut places: Vec<Option<f64>> = vec![placed.walk_at];
        if let Some(worst_fill) = &leg.worst_fill {
            if !valid_price(Some(worst_fill.price)) {
                return Err(ModelUnknown::NoPrice);
            }
            let worst = self.entry_fill(worst_fill.price, worst_fill.market_filled);
            fill_price = self.worse_entry(fill_price, worst);
            places.push(None);
        }
        if let Some(latest_rest) = leg.latest_rest {
            // either infinity is older terms that fill at once: held from the start
            if latest_rest.is_nan() || (latest_rest.is_finite() && latest_rest <= 0.0) {
                return Err(ModelUnknown::NoPrice);
            }
            places.push(
                (latest_rest.is_finite() && self.on_loss_side(latest_rest)).then_some(latest_rest),
            );
            // older terms rest no earlier than the worst fill among them
            if let Some(worst_fill) = &leg.worst_fill
                && !worst_fill.market_filled
                && self.on_loss_side(worst_fill.price)
            {
                places.push(Some(worst_fill.price));
            }
        }
        let walk_at = places
            .iter()
            .fold(None, |latest: Option<f64>, at| match at {
                None => latest,
                Some(at) => {
                    if latest.is_some_and(|latest| !self.reached_after(*at, latest)) {
                        latest
                    } else {
                        Some(*at)
                    }
                }
            });
        if walk_at.is_none() {
            return Ok(Placed {
                fill_price,
                walk_at: None,
                places: vec![None],
            });
        }
        let mut ordered = vec![walk_at];
        for (i, at) in places.iter().enumerate() {
            let first = places.iter().position(|other| strict_eq(*other, *at));
            if !strict_eq(*at, walk_at) && first == Some(i) {
                ordered.push(*at);
            }
        }
        Ok(Placed {
            fill_price,
            walk_at,
            places: ordered,
        })
    }

    /// TS: exitOf.
    fn exit_of(&self, item: &WalkItem) -> f64 {
        match &item.role {
            WalkRole::Stop(stop) => self.exit_fill(stop.exit_price, stop.market_exit),
            WalkRole::Entry(_) => f64::NAN,
        }
    }

    /// TS: worstExitFirst.
    fn worst_exit_first(&self, a: &WalkItem, b: &WalkItem) -> f64 {
        if self.is_long {
            self.exit_of(a) - self.exit_of(b)
        } else {
            self.exit_of(b) - self.exit_of(a)
        }
    }

    /// TS: ordering(entryFirstAt), for the constant `entryFirstAt` both callers pass.
    fn order(&self, entry_first: bool, a: &WalkItem, b: &WalkItem) -> f64 {
        if a.price != b.price {
            return if self.is_long {
                b.price - a.price
            } else {
                a.price - b.price
            };
        }
        let rank = |item: &WalkItem| -> f64 {
            match &item.role {
                WalkRole::Entry(_) => {
                    if entry_first {
                        0.0
                    } else {
                        1.0
                    }
                }
                WalkRole::Stop(stop) => {
                    if stop.at_own_fill {
                        2.0
                    } else if entry_first {
                        1.0
                    } else {
                        0.0
                    }
                }
            }
        };
        let by_rank = rank(a) - rank(b);
        if by_rank != 0.0 || !is_stop(a) || !is_stop(b) {
            return by_rank;
        }
        self.worst_exit_first(a, b)
    }

    /// TS: bracketStop. A stop of `size` at `price`, or at `from` where that is past it.
    fn bracket_stop(&self, price: f64, size: f64, from: f64, at_own_fill: bool) -> WalkItem {
        let at = self.farther(price, from);
        WalkItem {
            order_type: OrderType::StopLoss,
            price: at,
            amount: size,
            filled: 0.0,
            remaining: size,
            reduce_only: true,
            role: WalkRole::Stop(WalkStop {
                position: false,
                order_id: None,
                exit_price: at,
                market_exit: true,
                at_own_fill: at_own_fill && at == from,
            }),
        }
    }

    /// TS: ownBracketsOf. Each entry's own bracket as a stop of its size, never before its fill.
    fn own_brackets_of(&self, items: &[Rc<WalkItem>]) -> OwnBrackets {
        let mut brackets = OwnBrackets::default();
        for item in items {
            if let Some(WalkEntry {
                bracket: Some(bracket),
                ..
            }) = entry_of(item)
            {
                let stop = Rc::new(self.bracket_stop(*bracket, item.remaining, item.price, true));
                brackets.by.insert(PtrKey::of(item), stop.clone());
                brackets.pairs.push((item.clone(), stop));
            }
        }
        brackets
    }

    /// TS: priceSteps. What the walked steps lose, lot by lot.
    fn price_steps(
        &self,
        walked: &[Step],
        start_lots: &[Lot],
        start_loss: f64,
        bounding: bool,
    ) -> PricedSteps {
        let mut held: Vec<Lot> = start_lots.to_vec();
        let mut total = start_loss;
        let mut slices = Vec::new();
        let mut last_stop_exit = None;
        for step in walked {
            let item = &step.order;
            let stop = match &item.role {
                WalkRole::Entry(entry) => {
                    let added = step.size_after - step.size_before;
                    held.push(Lot {
                        size: added,
                        price: entry.fill_price,
                    });
                    total += self.fee(added, entry.fill_price);
                    continue;
                }
                WalkRole::Stop(stop) => stop,
            };
            let own = self.exit_fill(stop.exit_price, stop.market_exit);
            let exit = if bounding {
                self.worse_exit(
                    self.worse_exit(own, self.exit_fill(item.price, true)),
                    self.reference,
                )
            } else {
                own
            };
            last_stop_exit = Some(own);
            let mut to_close = step.realized;
            let mut slice_loss = self.fee(to_close, exit);
            while to_close > EPSILON && !held.is_empty() {
                let take = math_min(held[0].size, to_close);
                slice_loss += self.loss(take, held[0].price, exit);
                held[0].size -= take;
                to_close -= take;
                if held[0].size <= EPSILON {
                    held.remove(0);
                }
            }
            total += slice_loss;
            slices.push(StopSlice {
                order_id: stop.order_id.clone(),
                price: item.price,
                closed_size: step.realized,
                loss: slice_loss,
            });
        }
        PricedSteps {
            total,
            slices,
            last_stop_exit,
        }
    }
}

struct PricedSteps {
    total: f64,
    slices: Vec<StopSlice>,
    last_stop_exit: Option<f64>,
}

/// `Map<WalkItem, WalkStop>`: `pairs` in insertion order, `by` for lookup.
#[derive(Clone, Default)]
struct OwnBrackets {
    pairs: Vec<(Rc<WalkItem>, Rc<WalkItem>)>,
    by: BTreeMap<PtrKey, Rc<WalkItem>>,
}

impl OwnBrackets {
    fn get(&self, item: &Rc<WalkItem>) -> Option<&Rc<WalkItem>> {
        self.by.get(&PtrKey::of(item))
    }
}

/// A working entry as the walk holds it: the leg it walks and the cause it names.
struct Resting {
    leg: WalkedLeg,
    stop: Option<Option<f64>>,
    bracket_unread: bool,
    cause: Rc<BeyondCause>,
}

impl Resting {
    fn stop_value(&self) -> Option<f64> {
        self.stop.flatten()
    }
    fn stop_is_null(&self) -> bool {
        self.stop == Some(None)
    }
    fn valid_stop(&self) -> Option<f64> {
        valid_or_undefined(self.stop_value())
    }
    /// TS: ownsStop. A stop an amend may have removed (`stop: null`) is not one of its own.
    fn owns_stop(&self) -> bool {
        !self.stop_is_null()
            && (self.valid_stop().is_some()
                || self
                    .leg
                    .known_stops
                    .iter()
                    .flatten()
                    .any(|stop| valid_price(Some(*stop))))
    }
    /// TS: isBracketUnknown.
    fn bracket_unknown(&self) -> bool {
        self.leg.native_size != 0.0
            && (self.bracket_unread || (!self.stop_is_null() && self.valid_stop().is_none()))
    }
}

/// An entry with more than one place (`variants`).
struct Variant {
    leg: WalkedLeg,
    candidate: bool,
    bracket: Option<f64>,
    resting: Option<Rc<BeyondCause>>,
    fill_price: f64,
    places: Vec<Option<f64>>,
}

/// TS: FloorBrackets.
type FloorBrackets = Vec<Option<f64>>;

/// The venue floor's world (`floor`).
struct Floor {
    entries: Vec<(Rc<WalkItem>, FloorBrackets)>,
    lots: Vec<Lot>,
    committed: f64,
    at_once: Vec<(f64, FloorBrackets)>,
}

/// What `addEntry` collects.
struct Collect {
    lots: Vec<Lot>,
    committed: f64,
    walk_items: Vec<Rc<WalkItem>>,
    variants: Vec<Variant>,
    entry_fills: Vec<(f64, f64)>,
    heard_size: f64,
    floor: Floor,
}

impl Collect {
    /// TS: addEntry.
    fn add_entry(
        &mut self,
        walk: &Walk,
        leg: &WalkedLeg,
        candidate: bool,
        bracket: Option<f64>,
        resting: Option<&Rc<BeyondCause>>,
    ) {
        if leg.native_size == 0.0 {
            return;
        }
        let placed = match walk.place_entry(leg) {
            Ok(placed) => placed,
            Err(unknown) => {
                walk.note(unknown);
                return;
            }
        };
        // known wherever `placed` is: placeEntry starts from it
        let Ok(own) = walk.place_own_terms(leg) else {
            return;
        };
        if !candidate && placed.walk_at.is_some() {
            // every place on the walk it may fill at, from the market where its own terms fill at once
            let fills: Vec<f64> = placed
                .places
                .iter()
                .flatten()
                .copied()
                .chain(own.walk_at.is_none().then_some(walk.reference))
                .collect();
            self.entry_fills
                .push((math_min_of(fills.iter().copied()), math_max_of(fills)));
        }
        let brackets: FloorBrackets = match bracket {
            None => vec![None],
            Some(bracket) => unique_numbers(
                std::iter::once(bracket).chain(
                    leg.known_stops
                        .iter()
                        .flatten()
                        .copied()
                        .filter(|stop| valid_price(Some(*stop))),
                ),
            )
            .into_iter()
            .map(Some)
            .collect(),
        };
        // the venue floor's world holds an order with an unanswered amend at the terms the book's other entry for it shows
        if !leg.alternate_terms {
            if let Some(own_walk_at) = own.walk_at {
                // a limit marketable once its trigger activates it pays no more than the market there
                let market = walk.entry_fill(own_walk_at, leg.market_filled);
                let own_fill = if walk.is_long {
                    math_min(own.fill_price, market)
                } else {
                    math_max(own.fill_price, market)
                };
                let entry = walk_entry(leg, candidate, own_walk_at, own_fill, None, None);
                self.floor.entries.push((Rc::new(entry), brackets));
            } else {
                self.floor.lots.push(Lot {
                    size: leg.native_size,
                    price: own.fill_price,
                });
                self.floor.committed += walk.fee(leg.native_size, own.fill_price);
                self.floor.at_once.push((leg.native_size, brackets));
            }
        }
        if placed.places.len() > 1 {
            self.variants.push(Variant {
                leg: leg.clone(),
                candidate,
                bracket,
                resting: resting.cloned(),
                fill_price: placed.fill_price,
                places: placed.places,
            });
            return;
        }
        if let Some(walk_at) = placed.walk_at {
            self.walk_items.push(Rc::new(walk_entry(
                leg,
                candidate,
                walk_at,
                placed.fill_price,
                bracket,
                resting.cloned(),
            )));
            return;
        }
        // Profit-side and market entries fill before price turns toward the stops: the worst case.
        self.lots.push(Lot {
            size: leg.native_size,
            price: placed.fill_price,
        });
        self.committed += walk.fee(leg.native_size, placed.fill_price);
        if leg.filled {
            self.heard_size += leg.native_size;
        }
    }
}

/// `walkPhases`' answer, shared by identity where its phases are the same.
struct PhaseWalk {
    first_phase: FlatWalk,
    steps: Rc<Vec<Step>>,
    later_phase: FlatWalk,
    remaining: f64,
    phases: Vec<FlatWalk>,
}

/// TS: WalkedPrefix, as an arena node. `next` keeps each item alive, so its address keys it safely.
#[derive(Default)]
struct Prefix {
    next: HashMap<PtrKey, (Rc<WalkItem>, usize)>,
    ended: Option<FlatWalk>,
    whole: Option<FlatWalk>,
}

/// `walkOnce` and `walkPhases` with their caches.
struct Phases {
    reference: f64,
    nodes: RefCell<Vec<Prefix>>,
    roots: RefCell<HashMap<u64, usize>>,
    phase_ids: RefCell<HashMap<PtrKey, (FlatWalk, usize)>>,
    by_phases: RefCell<HashMap<String, Rc<PhaseWalk>>>,
}

impl Phases {
    fn new(reference: f64) -> Self {
        Phases {
            reference,
            nodes: RefCell::new(Vec::new()),
            roots: RefCell::new(HashMap::new()),
            phase_ids: RefCell::new(HashMap::new()),
            by_phases: RefCell::new(HashMap::new()),
        }
    }

    fn flat_walk(&self, size: f64, list: &[Rc<WalkItem>]) -> Vec<Step> {
        walk_to_flat(
            LossWalkStart {
                size,
                entry_price: self.reference,
            },
            list,
            &|item: &Rc<WalkItem>| item.remaining,
        )
    }

    /// TS: walkOnce. `walkToFlat` from `size`, once per prefix.
    fn walk_once(&self, size: f64, list: &[Rc<WalkItem>]) -> FlatWalk {
        if size == 0.0 && size.is_sign_negative() {
            return Rc::new(self.flat_walk(size, list));
        }
        let mut nodes = self.nodes.borrow_mut();
        let root = *self
            .roots
            .borrow_mut()
            .entry(key_bits(size))
            .or_insert_with(|| {
                nodes.push(Prefix::default());
                nodes.len() - 1
            });
        let mut node = Some(root);
        let mut i = 0;
        while let Some(at) = node {
            if let Some(ended) = &nodes[at].ended {
                return ended.clone();
            }
            if i == list.len() {
                if let Some(whole) = &nodes[at].whole {
                    return whole.clone();
                }
                break;
            }
            node = nodes[at]
                .next
                .get(&PtrKey::of(&list[i]))
                .map(|(_, next)| *next);
            i += 1;
        }
        let walked = Rc::new(self.flat_walk(size, list));
        // a walk takes its list's orders in turn, one step each
        let mut at = root;
        for item in list.iter().take(walked.len()) {
            let key = PtrKey::of(item);
            at = match nodes[at].next.get(&key) {
                Some((_, next)) => *next,
                None => {
                    nodes.push(Prefix::default());
                    let next = nodes.len() - 1;
                    nodes[at].next.insert(key, (item.clone(), next));
                    next
                }
            };
        }
        if walked.len() < list.len() {
            nodes[at].ended = Some(walked.clone());
        } else {
            nodes[at].whole = Some(walked.clone());
        }
        walked
    }

    /// TS: walkPhases. The same phases make the same walk, so it is one object.
    fn walk_phases(
        &self,
        sorted: &[Rc<WalkItem>],
        start: f64,
        order: WalkOrder<'_>,
        brackets: Option<&OwnBrackets>,
    ) -> Rc<PhaseWalk> {
        let walk = self.walk_phases_once(sorted, start, order, brackets);
        let mut key = vec![js_number_string(start)];
        {
            let mut phase_ids = self.phase_ids.borrow_mut();
            for phase in &walk.phases {
                let next = phase_ids.len();
                let (_, id) = phase_ids
                    .entry(PtrKey::of(phase))
                    .or_insert_with(|| (phase.clone(), next));
                key.push(id.to_string());
            }
        }
        let key = key.join(",");
        let mut by_phases = self.by_phases.borrow_mut();
        if let Some(known) = by_phases.get(&key) {
            return known.clone();
        }
        let walk = Rc::new(walk);
        by_phases.insert(key, walk.clone());
        walk
    }

    /// TS: walkPhasesOnce.
    fn walk_phases_once(
        &self,
        sorted: &[Rc<WalkItem>],
        start: f64,
        order: WalkOrder<'_>,
        brackets: Option<&OwnBrackets>,
    ) -> PhaseWalk {
        let live: Vec<Rc<WalkItem>> = if start <= EPSILON {
            sorted
                .iter()
                .filter(|item| !is_position_stop(item))
                .cloned()
                .collect()
        } else {
            sorted.to_vec()
        };
        let first_phase = self.walk_once(start, &live);
        let mut phases = vec![first_phase.clone()];
        let mut steps: Vec<Step> = first_phase.to_vec();
        let mut later_phase: FlatWalk = Rc::new(Vec::new());
        let mut pending = live;
        let mut bracketed = brackets.is_none();
        let mut phase = first_phase.clone();
        while let Some(last) = phase.last()
            && last.size_after <= EPSILON
        {
            let past = pending
                .iter()
                .position(|item| Rc::ptr_eq(item, &last.order))
                .map_or(0, |at| at + 1);
            pending = pending[past..]
                .iter()
                .filter(|item| !is_position_stop(item))
                .cloned()
                .collect();
            // flat, a stop closes nothing until the next entry fills
            let Some(next_entry) = pending.iter().position(|item| !is_stop(item)) else {
                break;
            };
            pending.drain(..next_entry);
            // an entry filling once the trade is flat opens a new one, which its own bracket closes
            if !bracketed {
                let more: Vec<Rc<WalkItem>> = pending
                    .iter()
                    .filter_map(|item| brackets.and_then(|brackets| brackets.get(item)).cloned())
                    .collect();
                pending = merge_sorted(&pending, more, order);
                bracketed = true;
            }
            phase = self.walk_once(0.0, &pending);
            phases.push(phase.clone());
            steps.extend(phase.iter().cloned());
            later_phase = phase.clone();
        }
        let remaining = steps.last().map_or(start, |last| last.size_after);
        PhaseWalk {
            first_phase,
            steps: Rc::new(steps),
            later_phase,
            remaining,
            phases,
        }
    }
}

/// A world's portion of one entry's place (`'held'`, a walk entry, or nothing).
#[derive(Clone)]
enum Portion {
    None,
    Held,
    Entry(Rc<WalkItem>),
}

/// TS: World (`walkWorld`'s answer and `portions`).
#[derive(Clone)]
struct World {
    own_brackets: OwnBrackets,
    steps: Rc<Vec<Step>>,
    tie_walks: Option<Vec<Rc<PhaseWalk>>>,
    slices: Vec<StopSlice>,
    last_stop_exit: Option<f64>,
    worlds_unpriced: bool,
    trade_stop_state: StopState,
    loss: f64,
    beyond_count: usize,
    candidate_beyond: bool,
    causes: Vec<Rc<BeyondCause>>,
    view: Vec<Rc<BeyondCause>>,
    portions: Vec<Vec<Portion>>,
}

struct TieBlock {
    start: usize,
    orders: Vec<Vec<Rc<WalkItem>>>,
    ranked: bool,
}

/// What every world walks beside its own placements.
struct Worlds<'a> {
    walk: &'a Walk,
    phases: &'a Phases,
    per_order_items: &'a [Rc<WalkItem>],
    walk_items: &'a [Rc<WalkItem>],
    variants: &'a [Variant],
    lots: &'a [Lot],
    committed: f64,
    attached_loss: f64,
    stop_state: StopState,
}

impl Worlds<'_> {
    /// TS: walkWorld. The per-order walk of one world.
    fn walk_world(
        &self,
        entries: Vec<Rc<WalkItem>>,
        world_lots: &[Lot],
        world_committed: f64,
        bounding: bool,
    ) -> World {
        let walk = self.walk;
        let walk_order = |a: &Rc<WalkItem>, b: &Rc<WalkItem>| walk.order(false, a, b);
        let mut items: Vec<Rc<WalkItem>> = self
            .per_order_items
            .iter()
            .cloned()
            .chain(entries)
            .collect();
        sort_items(&mut items, &walk_order);
        let own_brackets = walk.own_brackets_of(&items);
        let start_size = sum_lots(world_lots);
        let phases = |order: WalkOrder<'_>, sorted: Option<Vec<Rc<WalkItem>>>| {
            let sorted = sorted.unwrap_or_else(|| {
                let mut sorted = items.clone();
                sort_items(&mut sorted, order);
                sorted
            });
            self.phases
                .walk_phases(&sorted, start_size, order, Some(&own_brackets))
        };
        let base = phases(&walk_order, None);
        let priced = walk.price_steps(&base.steps, world_lots, world_committed, bounding);
        // the prices where an entry ties with a stop or another entry's bracket, and the orders of the events at each;
        // past `MAX_TIE_PRICES` such prices or `MAX_TIE_ORDERS` orders in all they are not walked (fail closed)
        let tie_stops: Vec<Rc<WalkItem>> = items
            .iter()
            .chain(own_brackets.pairs.iter().map(|(_, stop)| stop))
            .filter(|item| is_stop(item))
            .cloned()
            .collect();
        let mut tie_orders: Vec<Vec<Vec<Rc<WalkItem>>>> = Vec::new();
        let mut tie_prices: Vec<f64> = Vec::new();
        let mut ties_listed = true;
        // the most orders walked in all: each is a whole walk (round 6)
        let max_orders = MAX_TIE_ORDERS.min(MAX_TIE_WORK / items.len().max(1));
        let mut tie_count: usize = 1;
        let entry_prices = unique_numbers(
            items
                .iter()
                .filter(|item| !is_stop(item))
                .map(|item| item.price),
        );
        for price in entry_prices {
            let mut stops: Vec<Rc<WalkItem>> = tie_stops
                .iter()
                .filter(|stop| stop.price == price)
                .cloned()
                .collect();
            if stops.is_empty() {
                continue;
            }
            stops.sort_by(|a, b| js_comparator_order(walk.worst_exit_first(a, b)));
            let entries: Vec<Rc<WalkItem>> = items
                .iter()
                .filter(|item| !is_stop(item) && item.price == price)
                .cloned()
                .collect();
            let orders = orders_at_tie(
                &entries,
                &stops,
                &own_brackets.by,
                &|item: &WalkItem| walk.exit_of(item),
                max_orders / tie_count,
            );
            let orders = match orders {
                Some(orders) if !(orders.len() > 1 && tie_orders.len() >= MAX_TIE_PRICES) => orders,
                _ => {
                    ties_listed = false;
                    break;
                }
            };
            if orders.len() > 1 {
                tie_count = tie_count.saturating_mul(orders.len());
                tie_orders.push(orders);
                tie_prices.push(price);
            }
        }
        // a tie walk's order is the walk order with each tied price's events in its order there
        let tie_blocks: Vec<TieBlock> = tie_prices
            .iter()
            .enumerate()
            .map(|(k, price)| {
                let start = items
                    .iter()
                    .position(|item| item.price == *price)
                    .unwrap_or(0);
                let mut end = start;
                while end < items.len() && items[end].price == *price {
                    end += 1;
                }
                let block = &items[start..end];
                let orders: Vec<Vec<Rc<WalkItem>>> = tie_orders[k]
                    .iter()
                    .map(|order| {
                        order
                            .iter()
                            .filter(|item| block.iter().any(|held| Rc::ptr_eq(held, item)))
                            .cloned()
                            .collect()
                    })
                    .collect();
                let ranked = orders[0].len() == block.len();
                TieBlock {
                    start,
                    orders,
                    ranked,
                }
            })
            .collect();
        let tie_walks: Option<Vec<Rc<PhaseWalk>>> = if !ties_listed || tie_count > max_orders {
            None
        } else {
            let count = if tie_orders.is_empty() { 0 } else { tie_count };
            Some(
                (0..count)
                    .map(|index| {
                        let mut rank: HashMap<PtrKey, usize> = HashMap::new();
                        let mut sorted = items.clone();
                        let mut rest = index;
                        for (k, orders) in tie_orders.iter().enumerate() {
                            let chosen = rest % orders.len();
                            for (at, item) in orders[chosen].iter().enumerate() {
                                rank.insert(PtrKey::of(item), at);
                            }
                            for (at, item) in tie_blocks[k].orders[chosen].iter().enumerate() {
                                sorted[tie_blocks[k].start + at] = item.clone();
                            }
                            rest /= orders.len();
                        }
                        let order = |a: &Rc<WalkItem>, b: &Rc<WalkItem>| {
                            if a.price == b.price
                                && let Some(ra) = rank.get(&PtrKey::of(a))
                                && let Some(rb) = rank.get(&PtrKey::of(b))
                            {
                                return *ra as f64 - *rb as f64;
                            }
                            walk_order(a, b)
                        };
                        if tie_blocks.iter().all(|block| block.ranked) {
                            phases(&order, Some(sorted))
                        } else {
                            phases(&order, None)
                        }
                    })
                    .collect(),
            )
        };
        let remaining = base.remaining;
        // an order at a tie the walk does not price, or one that leaves the trade open: unbounded, naming no entry
        let ties_open = tie_walks
            .as_ref()
            .is_none_or(|walks| walks.iter().any(|walk| walk.remaining > EPSILON));
        let worlds_unpriced = remaining <= EPSILON && ties_open;
        let walked_loss = match &tie_walks {
            Some(walks) if !ties_open => math_max_of(std::iter::once(priced.total).chain(
                unique_rcs(walks.iter().cloned()).iter().map(|walk| {
                    walk.price_steps_total(self.walk, world_lots, world_committed, bounding)
                }),
            )),
            _ => f64::INFINITY,
        };

        // The stop state is the trade's own: what its stops do before it first goes flat.
        let first_phase = &base.first_phase;
        let visited =
            |item: &Rc<WalkItem>| first_phase.iter().any(|step| Rc::ptr_eq(&step.order, item));
        let first = first_phase.last();
        let first_remaining = first.map_or(start_size, |first| first.size_after);
        let full_stop_beyond = items
            .iter()
            .any(|item| is_stop(item) && item.remaining == 0.0 && !visited(item));
        let mut trade_stop_state = self.stop_state;
        if self.stop_state != StopState::None {
            trade_stop_state = if first
                .is_some_and(|first| first.kind == LossWalkStepKind::FullStop)
                || (first_remaining <= EPSILON && full_stop_beyond)
            {
                StopState::Fully
            } else if first_remaining <= EPSILON {
                StopState::SizedLadder
            } else {
                StopState::Partially
            };
        }
        // entries of a later phase that ends open fill past every stop that could close them
        let beyond: Vec<&Rc<WalkItem>> = if !base.later_phase.is_empty() && remaining > EPSILON {
            base.later_phase
                .iter()
                .filter(|step| !is_stop(&step.order))
                .map(|step| &step.order)
                .collect()
        } else {
            Vec::new()
        };
        let unbounded = remaining > EPSILON
            || (self.stop_state == StopState::None && (start_size > 0.0 || !items.is_empty()));
        let candidate = |item: &Rc<WalkItem>| entry_of(item).is_some_and(|entry| entry.candidate);
        let bracketless =
            |item: &&Rc<WalkItem>| entry_of(item).is_some_and(|entry| entry.bracket.is_none());
        let resting_of = |items: &[&Rc<WalkItem>]| -> Vec<Rc<BeyondCause>> {
            items
                .iter()
                .filter_map(|item| entry_of(item).and_then(|entry| entry.resting.clone()))
                .collect()
        };
        // the later phase ends open through an entry with no bracket of its own; a bracketed one closes what it opens
        let stranded_rows: Vec<&Rc<WalkItem>> = beyond
            .iter()
            .copied()
            .filter(|item| !candidate(item))
            .collect();
        let unbracketed: Vec<&Rc<WalkItem>> =
            stranded_rows.iter().copied().filter(bracketless).collect();
        let causes = resting_of(if unbracketed.is_empty() {
            &stranded_rows
        } else {
            &unbracketed
        });
        // never flat, the trade ends open: every entry it fills opens into a position nothing closes
        let open_rows: Vec<&Rc<WalkItem>> = if base.later_phase.is_empty() && remaining > EPSILON {
            base.steps
                .iter()
                .map(|step| &step.order)
                .filter(|item| !is_stop(item) && !candidate(item))
                .collect()
        } else {
            Vec::new()
        };
        let open_unbracketed: Vec<&Rc<WalkItem>> =
            open_rows.iter().copied().filter(bracketless).collect();
        let view = if open_rows.is_empty() {
            causes.clone()
        } else {
            resting_of(if open_unbracketed.is_empty() {
                &open_rows
            } else {
                &open_unbracketed
            })
        };
        World {
            steps: base.steps.clone(),
            tie_walks,
            slices: priced.slices,
            last_stop_exit: priced.last_stop_exit,
            worlds_unpriced,
            trade_stop_state,
            loss: if unbounded {
                f64::INFINITY
            } else {
                walked_loss + self.attached_loss
            },
            beyond_count: stranded_rows.len(),
            candidate_beyond: beyond.iter().any(|item| candidate(item)),
            causes,
            view,
            own_brackets,
            portions: Vec::new(),
        }
    }

    /// TS: worldOf. `bounding` prices the bound past `MAX_TERM_WORLDS`.
    #[allow(clippy::neg_cmp_op_on_partial_ord)]
    fn world_of(&self, masses: &Masses, bounding: bool) -> World {
        let walk = self.walk;
        let mut entries: Vec<Rc<WalkItem>> = Vec::new();
        let mut world_lots: Vec<Lot> = self.lots.to_vec();
        let mut world_committed = self.committed;
        let portions: Vec<Vec<Portion>> = self
            .variants
            .iter()
            .enumerate()
            .map(|(k, variant)| {
                variant
                    .places
                    .iter()
                    .enumerate()
                    .map(|(p, at)| {
                        let size = masses[k][p];
                        if !(size > 0.0) {
                            return Portion::None;
                        }
                        let Some(at) = at else {
                            let price = if bounding {
                                walk.worse_entry(variant.fill_price, walk.reference)
                            } else {
                                variant.fill_price
                            };
                            world_lots.push(Lot { size, price });
                            world_committed += walk.fee(size, price);
                            return Portion::Held;
                        };
                        let mut leg = variant.leg.clone();
                        leg.native_size = size;
                        let fill_price = if bounding {
                            walk.worse_entry(variant.fill_price, *at)
                        } else {
                            variant.fill_price
                        };
                        let item = Rc::new(walk_entry(
                            &leg,
                            variant.candidate,
                            *at,
                            fill_price,
                            variant.bracket,
                            variant.resting.clone(),
                        ));
                        entries.push(item.clone());
                        Portion::Entry(item)
                    })
                    .collect()
            })
            .collect();
        let mut world = self.walk_world(entries, &world_lots, world_committed, bounding);
        world.portions = portions;
        world
    }

    /// TS: splitsOf. Where moving `x` of an entry's size between two of its places changes the walk's shape.
    fn splits_of(&self, world: &World, k: usize, a: usize, b: usize, x: f64) -> Vec<f64> {
        let (at_a, at_b) = (&world.portions[k][a], &world.portions[k][b]);
        let bracket_of = |portion: &Portion| match portion {
            Portion::Entry(item) => world.own_brackets.get(item).cloned(),
            _ => None,
        };
        let (bracket_a, bracket_b) = (bracket_of(at_a), bracket_of(at_b));
        let is = |portion: &Portion, item: &Rc<WalkItem>| matches!(portion, Portion::Entry(entry) if Rc::ptr_eq(entry, item));
        let is_bracket = |bracket: &Option<Rc<WalkItem>>, item: &Rc<WalkItem>| {
            bracket
                .as_ref()
                .is_some_and(|bracket| Rc::ptr_eq(bracket, item))
        };
        let held = |portion: &Portion| {
            if matches!(portion, Portion::Held) {
                1.0
            } else {
                0.0
            }
        };
        let mut splits = Vec::new();
        let walks = std::iter::once(&world.steps)
            .chain(world.tie_walks.iter().flatten().map(|walk| &walk.steps));
        for walked in walks {
            // how the size moves with x: held from the start at `a`, or once its entry fills
            let mut rate = held(at_a) - held(at_b);
            for step in walked.iter() {
                let item = &step.order;
                if !is_stop(item) {
                    rate += if is(at_a, item) {
                        1.0
                    } else if is(at_b, item) {
                        -1.0
                    } else {
                        0.0
                    };
                    continue;
                }
                if item.remaining == 0.0 {
                    rate = 0.0;
                    continue;
                }
                // a portion's own bracket closes that portion's size
                let after = rate
                    - if is_bracket(&bracket_a, item) {
                        1.0
                    } else if is_bracket(&bracket_b, item) {
                        -1.0
                    } else {
                        0.0
                    };
                if after != 0.0 {
                    splits.push(x - (step.size_before - item.remaining) / after);
                }
                rate = if step.size_after <= EPSILON {
                    0.0
                } else {
                    after
                };
            }
        }
        splits
    }

    /// TS: searchWorlds. Every world the count walks (TEAL-504).
    #[allow(clippy::neg_cmp_op_on_partial_ord)]
    fn search_worlds(&self) -> Vec<Rc<World>> {
        let variants = self.variants;
        let base_masses: Masses = (0..variants.len()).map(|k| self.whole(k, 0)).collect();
        if variants.is_empty() {
            return vec![Rc::new(self.world_of(&base_masses, false))];
        }
        let mut search = Search {
            worlds: self,
            evaluated: Vec::new(),
            index: HashMap::new(),
            over: false,
            work: 0,
            per_world: 0,
        };
        search.evaluate(&base_masses);
        // every whole placement is a world of its own: past the budget, none is listed
        let placements = variants.iter().fold(1usize, |count, variant| {
            count.saturating_mul(variant.places.len())
        });
        if placements > MAX_TERM_WORLDS {
            search.over = true;
        }
        let mut frontier: Vec<Masses> = if search.over {
            Vec::new()
        } else {
            variants
                .iter()
                .enumerate()
                .fold(vec![base_masses.clone()], |worlds, (k, variant)| {
                    worlds
                        .iter()
                        .flat_map(|masses| {
                            (0..variant.places.len()).map(move |p| {
                                let mut masses = masses.clone();
                                masses[k] = self.whole(k, p);
                                masses
                            })
                        })
                        .collect()
                })
        };
        let mut marched: Vec<String> = Vec::new();
        while !search.over {
            let Some(masses) = frontier.pop() else {
                break;
            };
            if search.evaluate(&masses).is_none() {
                break;
            }
            for (k, variant) in variants.iter().enumerate() {
                for a in 0..variant.places.len() {
                    for b in a + 1..variant.places.len() {
                        let total = masses[k][a] + masses[k][b];
                        if !(total > EPSILON) {
                            continue;
                        }
                        let mut merged = masses.clone();
                        merged[k][a] = total;
                        merged[k][b] = 0.0;
                        let segment = format!("{k}:{a}:{b}:{}", self.key_of(&merged));
                        if marched.contains(&segment) {
                            continue;
                        }
                        marched.push(segment);
                        frontier.extend(search.march(&masses, k, a, b, total));
                    }
                }
            }
        }
        let over = search.over;
        let walked: Vec<Rc<World>> = search
            .evaluated
            .into_iter()
            .map(|(_, world)| world)
            .collect();
        if !over {
            return walked;
        }
        // Extra size can prevent a flat and retain position stops that a smaller world cancels.
        // Without every world, neither a finite loss nor a stopped-part bound is established.
        let mut walked = walked;
        if self.walk_items.iter().any(|item| is_position_stop(item)) {
            let mut unpriced = (*walked[0]).clone();
            unpriced.loss = f64::INFINITY;
            unpriced.worlds_unpriced = true;
            walked.push(Rc::new(unpriced));
            return walked;
        }
        let full: Masses = variants
            .iter()
            .map(|variant| {
                variant
                    .places
                    .iter()
                    .map(|_| variant.leg.native_size)
                    .collect()
            })
            .collect();
        walked.push(Rc::new(self.world_of(&full, true)));
        walked
    }

    fn whole(&self, k: usize, p: usize) -> Vec<f64> {
        let variant = &self.variants[k];
        (0..variant.places.len())
            .map(|q| if q == p { variant.leg.native_size } else { 0.0 })
            .collect()
    }

    /// Masses within float noise of one another are one world.
    fn key_of(&self, masses: &Masses) -> String {
        masses
            .iter()
            .enumerate()
            .map(|(k, row)| {
                let grain = self.variants[k].leg.native_size * MASS_GRAIN;
                row.iter()
                    .map(|m| js_number_string(math_round(m / grain)))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect::<Vec<_>>()
            .join("|")
    }
}

impl PhaseWalk {
    fn price_steps_total(&self, walk: &Walk, lots: &[Lot], committed: f64, bounding: bool) -> f64 {
        walk.price_steps(&self.steps, lots, committed, bounding)
            .total
    }
}

/// `searchWorlds`' state: `evaluated` keeps a `Map`'s insertion order.
struct Search<'s, 'a> {
    worlds: &'s Worlds<'a>,
    evaluated: Vec<(String, Rc<World>)>,
    index: HashMap<String, usize>,
    over: bool,
    work: usize,
    per_world: usize,
}

impl Search<'_, '_> {
    fn evaluate(&mut self, masses: &Masses) -> Option<Rc<World>> {
        let key = self.worlds.key_of(masses);
        if let Some(&at) = self.index.get(&key) {
            return Some(self.evaluated[at].1.clone());
        }
        if self.over {
            return None;
        }
        if self.evaluated.len() >= MAX_TERM_WORLDS || self.work + self.per_world > MAX_TIE_WORK {
            self.over = true;
            return None;
        }
        let world = Rc::new(self.worlds.world_of(masses, false));
        let walked = (self.worlds.walk_items.len() + self.worlds.variants.len())
            * (1 + world.tie_walks.as_ref().map_or(MAX_TIE_ORDERS, Vec::len));
        self.work += walked;
        if self.per_world == 0 {
            self.per_world = walked;
        }
        self.index.insert(key.clone(), self.evaluated.len());
        self.evaluated.push((key, world.clone()));
        Some(world)
    }

    /// TS: march. The splits of entry `k` between places `a` and `b`, found from just beside each.
    fn march(&mut self, masses: &Masses, k: usize, a: usize, b: usize, total: f64) -> Vec<Masses> {
        let at = |x: f64| -> Masses {
            let mut moved = masses.clone();
            moved[k][a] = x;
            moved[k][b] = total - x;
            moved
        };
        let delta = math_min(total / 4.0, math_max(total * 1e-6, 1e-8));
        let near = total * 1e-12;
        let mut seen: Vec<f64> = Vec::new();
        let mut ends: Vec<Masses> = Vec::new();
        let mut queue: Vec<(f64, bool)> = vec![(0.0, true), (total, true)];
        while !self.over {
            let Some((x, end)) = queue.pop() else {
                break;
            };
            if seen.iter().any(|s| (s - x).abs() <= near) {
                continue;
            }
            seen.push(x);
            let Some(world) = self.evaluate(&at(x)) else {
                break;
            };
            if end {
                ends.push(at(x));
                for beside in [x - delta, x + delta] {
                    if beside > 0.0 && beside < total {
                        queue.push((beside, false));
                    }
                }
                continue;
            }
            // just beside a split: the nearest splits on either side bound the piece this one lies in
            let splits: Vec<f64> = self
                .worlds
                .splits_of(&world, k, a, b, x)
                .into_iter()
                .filter(|s| *s > delta / 2.0 && *s < total - delta / 2.0)
                .collect();
            let below = splits
                .iter()
                .filter(|s| **s < x - near)
                .fold(f64::NEG_INFINITY, |nearest, s| math_max(nearest, *s));
            let above = splits
                .iter()
                .filter(|s| **s > x + near)
                .fold(f64::INFINITY, |nearest, s| math_min(nearest, *s));
            for split in [below, above] {
                if split.is_finite() {
                    queue.push((split, true));
                }
            }
        }
        ends
    }
}

/// `wholePosition`'s item, placed.
struct Wide {
    leg: WalkedLeg,
    resting: Option<Rc<BeyondCause>>,
    named: Option<UnknownBracketEntry>,
    candidate: bool,
    unreadable: bool,
    own: Option<f64>,
    known: Vec<f64>,
    fill_price: f64,
    walk_at: Option<f64>,
    places: Vec<Option<f64>>,
}

/// TS: Flatten. `item` indexes `placed`.
struct Flatten {
    item: Option<usize>,
    point: f64,
    tie_strands: bool,
}

/// `wholePosition`'s answer.
struct WholePosition {
    loss: f64,
    beyond_entries: usize,
    candidate_beyond: bool,
    exit: f64,
    beyond_unknown: Vec<UnknownBracketEntry>,
    causes: Vec<Rc<BeyondCause>>,
}

/// TS: walkTrade. `options` default `{}`.
pub(crate) fn walk_trade(
    book: &Book,
    side: PositionSide,
    policy: &EnforcedPolicy,
    position: &SidePosition,
    options: &ModelOptions,
) -> TradeModel {
    let ctx = &book.ctx;
    let reference = book.reference_price.unwrap_or(f64::NAN);
    // an order cancelled takes every layer of it
    let excluded: Option<EntrySet> = options
        .exclude_entries
        .as_ref()
        .map(|sources| cancelled_with(book.extra_entries.as_deref(), sources));
    let is_excluded =
        |source: EntrySource| excluded.as_ref().is_some_and(|set| set.contains(&source));
    let is_long = side == PositionSide::Long;
    let entry_side = entry_side_of(side);
    let buffer = policy.buffer_bps / 10_000.0;
    let fee_rate = taker_fee_of(ctx);
    let walk = Walk {
        is_long,
        reference,
        buffer,
        pricer: Pricer::new(ctx, is_long, fee_rate),
        unknown: Cell::new(None),
    };
    let flat = position.native_size <= 0.0;

    let mut collect = Collect {
        lots: position.lots.clone(),
        committed: 0.0,
        walk_items: Vec::new(),
        variants: Vec::new(),
        entry_fills: Vec::new(),
        heard_size: 0.0,
        floor: Floor {
            entries: Vec::new(),
            lots: position.lots.clone(),
            committed: 0.0,
            at_once: Vec::new(),
        },
    };

    let mut resting_entries: Vec<Resting> = Vec::new();
    let mut has_venue_stop = false;
    // a stop at or past the market: it fires at once, so the walk takes it at the reference (TEAL-495)
    let mut fires_at_once = false;
    let mut override_stop_priced = false;
    let mut override_stop_protects_nothing = false;
    // the host's record: the farthest an unread bracket may be
    let entry_stops = waiting_entry_stops(book);
    let recorded = if is_long {
        book.farthest_brackets.long
    } else {
        book.farthest_brackets.short
    };
    let brackets_at = |source: &EntrySource| match &options.entry_brackets_for {
        Some(owns) if !(owns.0)(source.row()) => None,
        _ => options.entry_brackets_at,
    };
    let unread_at = |source: &EntrySource| {
        let listed = options
            .unread_brackets_at
            .as_ref()
            .is_some_and(|set| set.contains(source));
        if listed && valid_price(recorded) {
            recorded
        } else {
            None
        }
    };
    for order in &book.orders {
        if order.side == entry_side {
            if options.without_working_entries
                || !is_working_opening_order(order, entry_side, book.leg_of.as_ref())
                || is_excluded(EntrySource::Order(order.clone()))
            {
                continue;
            }
            // a trigger order's `price` is its trigger; a stop-limit executes at its own limit once activated
            let triggered =
                order.order_type != OrderType::Limit && order.order_type != OrderType::Market;
            let limit = if triggered {
                order
                    .extra
                    .as_ref()
                    .and_then(|extra| extra.conditional_order_price)
            } else {
                None
            };
            // an amend may have moved or removed its stop: the farther of what the row and its reservation show, and
            // of every known bracket the reservation holds
            let reserved = book.bracket_stop_of.as_ref().and_then(|of| of(order));
            let row_stop = valid_or_undefined(order.stop_loss);
            let named = farther_of(side, row_stop, valid_or_undefined(reserved.flatten()));
            // a stop row of its own says it too, as Bybit's folded one does; a venue may show a move there first
            let shown = farther_of(
                side,
                named,
                listed_stop_of(side, order, &entry_stops, options.stop_override.as_ref()),
            );
            let native_size = (book.native_remaining)(order);
            // its own stop closes only its own size: the rest has none
            let partly = is_partly_stopped(
                listed_size_of(book, order, &entry_stops, options.stop_override.as_ref()),
                native_size,
            );
            let known_stops: Vec<f64> = row_stop
                .into_iter()
                .chain(
                    book.known_stops_of
                        .as_ref()
                        .and_then(|of| of(order))
                        .into_iter()
                        .flatten(),
                )
                .chain(shown.filter(|_| shown != named || partly))
                .filter(|known| valid_price(Some(*known)))
                .collect();
            let stop: Option<Option<f64>> = if reserved == Some(None) || partly {
                Some(None)
            } else {
                shown.map(|shown| {
                    Some(
                        known_stops
                            .iter()
                            .fold(shown, |far, known| walk.farther(*known, far)),
                    )
                })
            };
            let worst_fill = book.worst_fill_of.as_ref().and_then(|of| of(order));
            let source = EntrySource::Order(order.clone());
            let read_at = unread_at(&source);
            let (stop, known_stops, bracket_unread) = if let Some(at) = brackets_at(&source) {
                (Some(Some(at)), Some(vec![at]), false)
            } else if let Some(at) = read_at {
                let mut known = known_stops.clone();
                known.push(at);
                (Some(Some(at)), Some(known), false)
            } else {
                let kept = if stop == Some(None) || valid_price(stop.flatten()) {
                    stop
                } else {
                    None
                };
                let unread = book.bracket_unread_of.as_ref().is_some_and(|of| of(order));
                (
                    kept,
                    (!known_stops.is_empty()).then_some(known_stops),
                    unread,
                )
            };
            let named = UnknownBracketEntry {
                order_id: Some(order.id.clone()),
                side: order.side,
                price: order.price,
                native_size,
                filled: false,
                add_stop_at: None,
                pending: false,
                cancelling: false,
            };
            resting_entries.push(Resting {
                leg: WalkedLeg {
                    price: if valid_price(limit) {
                        limit.unwrap_or(order.price)
                    } else {
                        order.price
                    },
                    native_size,
                    market_filled: order.order_type != OrderType::Limit && !valid_price(limit),
                    trigger: triggered.then_some(order.price),
                    worst_fill,
                    latest_rest: None,
                    filled: false,
                    alternate_terms: false,
                    known_stops,
                },
                stop,
                bracket_unread,
                cause: Rc::new(BeyondCause {
                    stop,
                    filled: false,
                    bracket_unread,
                    source,
                    named: Rc::new(named),
                }),
            });
            continue;
        }
        if order.order_type == OrderType::Limit || order.order_type == OrderType::Market {
            continue;
        }
        // A trailing stop is full only by the same evidence as any stop: a sized one protects only its native size.
        let stop_override = options
            .stop_override
            .as_ref()
            .filter(|stop_override| stop_override.order_id == order.id);
        // it closes only what its entry fills, so it is that entry's, not the position's (TEAL-1404)
        let is_entry_leg = is_waiting_entry_leg(order, &book.orders);
        if is_entry_leg && stop_override.is_none() {
            continue;
        }
        let overridden_size = stop_override.and_then(|stop_override| stop_override.native_size);
        let full = match overridden_size {
            None => order.close == Some(true) || order.amount == 0.0,
            Some(size) => size == StopSize::Whole,
        };
        if !(order.reduce_only || full) || !WORKING_STOP.contains(&order.status) {
            continue;
        }
        let position_scoped = order.extra.as_ref().and_then(|extra| extra.stop_scope)
            == Some(OrderStopScope::Position);
        // The observed flat cancelled these stops before any candidate or reserved market fill.
        if flat && position_scoped {
            continue;
        }
        let overridden = stop_override.is_some();
        let own_trigger = stop_override.map_or(order.price, |stop_override| stop_override.price);
        // an unreadable stop is unknown, never dropped: dropping it can hand the side to a planned stop
        if !valid_price(Some(own_trigger)) {
            walk.note(ModelUnknown::NoPrice);
            continue;
        }
        if is_entry_leg {
            if stop_override
                .is_some_and(|to| prices_entry_stop(book, entry_side, &entry_stops, order, to))
            {
                override_stop_priced = true;
            }
            continue;
        }
        // At or past the market a stop fires at once: before anything on the walk, at the market (TEAL-495). Only a
        // stop by type fires on an adverse move: past the market any other trigger exit may be a take profit.
        let fires_now = !walk.on_loss_side(own_trigger);
        if fires_now && !LOSS_SIDE_STOP.contains(&order.order_type) {
            continue;
        }
        let trigger = if fires_now { reference } else { own_trigger };
        // a stop-limit exits at its limit where that is worse than a market exit at the trigger, buffer included
        let limit = order
            .extra
            .as_ref()
            .and_then(|extra| extra.conditional_order_price);
        // A limit on the wrong side of its trigger (or of the market, fired at once) never fills as protection.
        if let Some(limit) = limit.filter(|limit| valid_price(Some(*limit)))
            && (if is_long {
                limit > trigger
            } else {
                limit < trigger
            })
        {
            if overridden {
                override_stop_protects_nothing = true;
            }
            continue;
        }
        let buffered_exit = walk.exit_fill(trigger, true);
        // fired at once, a limit short of the market is marketable: it fills there, as a market stop does
        let limit_exit = limit.filter(|limit| {
            !fires_now
                && valid_price(Some(*limit))
                && (if is_long {
                    *limit < buffered_exit
                } else {
                    *limit > buffered_exit
                })
        });
        let size = if full {
            0.0
        } else if let Some(StopSize::Native(size)) = overridden_size {
            size
        } else {
            (book.native_remaining)(order)
        };
        // a sized stop with nothing left to close protects nothing; an edit to nothing was still priced
        if !full && size == 0.0 {
            if matches!(overridden_size, Some(StopSize::Native(_))) {
                override_stop_priced = true;
            }
            continue;
        }
        if !full && !valid_size(Some(size)) {
            walk.note(ModelUnknown::UnknownSize);
            continue;
        }
        if overridden {
            override_stop_priced = true;
        }
        has_venue_stop = true;
        // only one that closes size: a stop dropped above fires and leaves the position as it was
        if fires_now {
            fires_at_once = true;
        }
        collect.walk_items.push(Rc::new(WalkItem {
            // never TrailingStopLoss: the shared walk would treat it as full whatever its size
            order_type: OrderType::StopLoss,
            price: trigger,
            amount: size,
            filled: 0.0,
            remaining: size,
            reduce_only: true,
            role: WalkRole::Stop(WalkStop {
                position: position_scoped,
                order_id: Some(order.id.clone()),
                exit_price: limit_exit.unwrap_or(trigger),
                market_exit: limit_exit.is_none(),
                at_own_fill: false,
            }),
        }));
    }
    if !options.without_working_entries {
        for entry in book.extra_entries.iter().flatten() {
            let source = EntrySource::Entry(entry.clone());
            if entry.side != entry_side || entry.close_only || is_excluded(source.clone()) {
                continue;
            }
            let named = UnknownBracketEntry {
                order_id: entry.id.clone(),
                side: entry.side,
                price: entry.trigger.unwrap_or(entry.price),
                native_size: entry.native_size,
                filled: entry.filled,
                add_stop_at: None,
                pending: false,
                cancelling: false,
            };
            let read_at = unread_at(&source);
            let (stop, known_stops, bracket_unread) = if let Some(at) = brackets_at(&source) {
                (Some(Some(at)), Some(vec![at]), false)
            } else if let Some(at) = read_at {
                let mut known = entry.known_stops.clone().unwrap_or_default();
                known.push(at);
                (Some(Some(at)), Some(known), false)
            } else {
                (entry.stop, entry.known_stops.clone(), entry.bracket_unread)
            };
            resting_entries.push(Resting {
                leg: WalkedLeg {
                    price: entry.price,
                    native_size: entry.native_size,
                    market_filled: entry.market_filled,
                    trigger: entry.trigger,
                    worst_fill: entry.worst_fill.clone(),
                    latest_rest: entry.latest_rest,
                    filled: entry.filled,
                    alternate_terms: entry.alternate_terms,
                    known_stops,
                },
                stop,
                bracket_unread,
                cause: Rc::new(BeyondCause {
                    stop,
                    filled: entry.filled,
                    bracket_unread,
                    source,
                    named: Rc::new(named),
                }),
            });
        }
    }

    if options.unbracketed_only {
        resting_entries.retain(|leg| !leg.owns_stop());
    }
    let candidate_legs: Vec<WalkedLeg> = options
        .candidate_legs
        .iter()
        .flatten()
        .map(walked_leg)
        .collect();
    let mut attached_stop = valid_or_undefined(options.attached_stop);
    let part_of = |leg: &WalkedLeg, order_id: Option<String>| Part {
        order_id,
        at: leg.trigger.or((!leg.market_filled).then_some(leg.price)),
        size: leg.native_size,
    };
    let parts = resting_entries
        .iter()
        .map(|entry| part_of(&entry.leg, entry.cause.named.order_id.clone()))
        .chain(candidate_legs.iter().map(|leg| part_of(leg, None)))
        .collect();
    if let Some(mut small) = SmallStops::of(book, side, position.native_size, parts) {
        let stops: Vec<(f64, f64)> = collect
            .walk_items
            .iter()
            .map(|stop| (stop.price, stop.remaining))
            .collect();
        let dropped = small.dropped(&stops);
        let mut index = 0;
        collect.walk_items.retain(|item| {
            let kept = !dropped[index];
            index += 1;
            let is_edited = matches!(&item.role, WalkRole::Stop(stop) if options.stop_override.as_ref()
                .is_some_and(|edit| stop.order_id.as_ref() == Some(&edit.order_id)));
            if !kept && is_edited {
                override_stop_priced = false;
                override_stop_protects_nothing = true;
            }
            kept
        });
        has_venue_stop = !collect.walk_items.is_empty();
        fires_at_once = collect
            .walk_items
            .iter()
            .any(|stop| stop.price == reference);
        for (index, entry) in resting_entries.iter_mut().enumerate() {
            if entry
                .valid_stop()
                .is_some_and(|stop| small.drops_bracket(index, stop))
            {
                entry.stop = Some(None);
                entry.leg.known_stops = None;
                entry.bracket_unread = false;
                entry.cause = Rc::new(BeyondCause {
                    stop: Some(None),
                    bracket_unread: false,
                    ..(*entry.cause).clone()
                });
            }
        }
        if attached_stop.is_some_and(|stop| {
            (0..candidate_legs.len())
                .any(|leg| small.drops_bracket(resting_entries.len() + leg, stop))
        }) {
            attached_stop = None;
        }
    }
    let mixed_brackets = !options.unbracketed_only
        && resting_entries
            .iter()
            .any(|leg| leg.leg.native_size != 0.0 && !leg.owns_stop())
        && (resting_entries.iter().any(Resting::owns_stop)
            || attached_stop.is_some()
            || (options.carry_bracket && !candidate_legs.is_empty()));

    let planned = if is_long {
        book.planned_stops.and_then(|planned| planned.long)
    } else {
        book.planned_stops.and_then(|planned| planned.short)
    };
    let planned_stop =
        planned.filter(|planned| valid_price(Some(*planned)) && walk.on_loss_side(*planned));
    let own_bracket = attached_stop;
    let attached_exit = own_bracket.map(|bracket| walk.exit_fill(bracket, true));
    // an entry whose bracket cannot be read may carry any bracket no farther than the host's record, or none
    let bracket_unknown: Vec<&Resting> = resting_entries
        .iter()
        .filter(|leg| leg.bracket_unknown())
        .collect();
    let mut unknown_bracket_entries: Option<Vec<UnknownBracketEntry>> = None;
    let mut refuse_unknown_bracket = |walk: &Walk| {
        if walk.unknown.get().is_some() {
            return;
        }
        walk.unknown.set(Some(ModelUnknown::UnknownBracket));
        unknown_bracket_entries = Some(
            bracket_unknown
                .iter()
                .map(|leg| leg.cause.named.as_ref().clone())
                .collect(),
        );
    };
    let resting_causes = |resting: &[Resting]| -> Option<Vec<Rc<BeyondCause>>> {
        (!resting.is_empty()).then(|| resting.iter().map(|leg| leg.cause.clone()).collect())
    };

    if !has_venue_stop
        && flat
        && (planned_stop.is_some()
            || own_bracket.is_some()
            || resting_entries
                .iter()
                .any(|leg| leg.stop_is_null() || leg.valid_stop().is_some()))
    {
        // Flat, known brackets stay attached to their entries; a plan does not prove an unread entry was sent with one.
        // Each entry, the candidate's legs included, prices at the farthest bracket among the side's entries and
        // today's planned stop, and while any entry's bracket is unknown no nearer than the host's record.
        let counts = |leg: &WalkedLeg| leg.native_size != 0.0;
        if !bracket_unknown.is_empty() && !valid_price(recorded) {
            refuse_unknown_bracket(&walk);
        }
        // an amend's bracket counts even while the entry's own reads unknown or null: the venue may hold it
        let shared_stops = [planned_stop, own_bracket]
            .into_iter()
            .chain(resting_entries.iter().map(|leg| {
                if counts(&leg.leg) {
                    leg.valid_stop()
                } else {
                    None
                }
            }))
            .chain(resting_entries.iter().flat_map(|leg| {
                let known: Vec<Option<f64>> = if counts(&leg.leg) {
                    leg.leg
                        .known_stops
                        .iter()
                        .flatten()
                        .copied()
                        .filter(|stop| valid_price(Some(*stop)))
                        .map(Some)
                        .collect()
                } else {
                    Vec::new()
                };
                known
            }))
            .chain(std::iter::once(
                if !bracket_unknown.is_empty() && valid_price(recorded) {
                    recorded
                } else {
                    None
                },
            ));
        let shared = shared_stops.fold(None, |far, stop| farther_of(side, stop, far));
        let mut priced: Vec<(f64, f64)> = Vec::new();
        let mut beyond_entries = 0usize;
        let mut candidate_beyond = false;
        let mut candidate_unstopped = false;
        let mut beyond_causes: Vec<Rc<BeyondCause>> = Vec::new();
        let mut unread_beyond_causes: Vec<Rc<BeyondCause>> = Vec::new();
        // At the shared bracket; an entry that fills only once price is past `own_stop` has nothing to close it.
        let mut price_at = |leg: &WalkedLeg,
                            candidate: bool,
                            own_stop: f64,
                            beyond_entries: &mut usize,
                            candidate_beyond: &mut bool|
         -> bool {
            let Some(shared) = shared.filter(|_| counts(leg)) else {
                return false;
            };
            let placed = match walk.place_entry(leg) {
                Ok(placed) => placed,
                Err(unknown) => {
                    walk.note(unknown);
                    return false;
                }
            };
            if placed.walk_at.is_some_and(|at| {
                if is_long {
                    at < own_stop
                } else {
                    at > own_stop
                }
            }) {
                if candidate {
                    *candidate_beyond = true;
                } else {
                    *beyond_entries += 1;
                }
                return true;
            }
            // a stop already through the fill fires at once and exits where the market stood then, less the buffer
            let market_at = placed.walk_at.unwrap_or(if valid_price(Some(leg.price)) {
                leg.price
            } else {
                reference
            });
            let at_fill = walk.exit_fill(
                if is_long {
                    math_min(market_at, placed.fill_price)
                } else {
                    math_max(market_at, placed.fill_price)
                },
                true,
            );
            let exit = if is_long {
                math_min(walk.exit_fill(shared, true), at_fill)
            } else {
                math_max(walk.exit_fill(shared, true), at_fill)
            };
            let size = leg.native_size;
            priced.push((
                size,
                walk.loss(size, placed.fill_price, exit)
                    + walk.fee(size, placed.fill_price)
                    + walk.fee(size, exit),
            ));
            false
        };
        for leg in &resting_entries {
            let mut stranded = false;
            // A plan or price record never proves an unread resting entry has a stop (TEAL-540).
            // Heard fills retain the documented Clear override; they are not future resting fills.
            if leg.stop_is_null() || (!leg.leg.filled && leg.valid_stop().is_none()) {
                if counts(&leg.leg)
                    && let Err(unknown) = walk.place_entry(&leg.leg)
                {
                    walk.note(unknown);
                }
                stranded = counts(&leg.leg);
                if stranded {
                    beyond_entries += 1;
                    if !leg.leg.filled && leg.bracket_unknown() {
                        unread_beyond_causes.push(leg.cause.clone());
                    }
                }
            } else if let Some(stop) = leg.valid_stop() {
                let own_stop = farther_of(side, Some(stop), planned_stop).unwrap_or(stop);
                stranded = price_at(
                    &leg.leg,
                    false,
                    own_stop,
                    &mut beyond_entries,
                    &mut candidate_beyond,
                );
            } else if let Some(shared) = shared {
                stranded = price_at(
                    &leg.leg,
                    false,
                    shared,
                    &mut beyond_entries,
                    &mut candidate_beyond,
                );
            }
            if stranded {
                beyond_causes.push(leg.cause.clone());
            }
        }
        for leg in &candidate_legs {
            if let Some(own) = own_bracket {
                let own_stop = farther_of(side, Some(own), planned_stop).unwrap_or(own);
                price_at(
                    leg,
                    true,
                    own_stop,
                    &mut beyond_entries,
                    &mut candidate_beyond,
                );
            } else if let Some(planned) = planned_stop {
                price_at(
                    leg,
                    true,
                    planned,
                    &mut beyond_entries,
                    &mut candidate_beyond,
                );
            } else if counts(leg) {
                candidate_unstopped = true;
            }
        }
        let priced_total = priced.iter().fold(0.0, |total, (_, loss)| total + loss);
        let planned_slices: Vec<StopSlice> = match shared {
            Some(shared) if !priced.is_empty() => vec![StopSlice {
                order_id: None,
                price: shared,
                closed_size: priced.iter().fold(0.0, |total, (size, _)| total + size),
                loss: priced_total,
            }],
            _ => Vec::new(),
        };
        let unbounded = beyond_entries > 0 || candidate_beyond || candidate_unstopped;
        let cancellable = if unread_beyond_causes.is_empty() {
            Vec::new()
        } else {
            cancellable_entries(book, side)
        };
        let conversion_price = match shared {
            Some(shared) if !planned_slices.is_empty() => walk.exit_fill(shared, true),
            _ => attached_exit.unwrap_or_else(|| {
                planned_stop.map_or(reference, |planned| walk.exit_fill(planned, true))
            }),
        };
        let beyond_unknown_entries = (!unread_beyond_causes.is_empty()
            && unread_beyond_causes.len() == beyond_causes.len()
            && unread_beyond_causes.iter().all(|cause| {
                may_rest(book, cause)
                    && cancellable
                        .iter()
                        .any(|entry| same_entry(entry, &cause.named))
            })
            && !candidate_beyond
            && !candidate_unstopped)
            .then(|| {
                unread_beyond_causes
                    .iter()
                    .map(|cause| cause.named.as_ref().clone())
                    .collect()
            });
        let unknown = walk.unknown.get();
        return TradeModel {
            side,
            // with no planned stop an order must bring its own, as from flat with no stop (`noStop`)
            stop_state: if planned_stop.is_some() {
                StopState::Planned
            } else {
                StopState::None
            },
            committed_loss: if unbounded {
                f64::INFINITY
            } else {
                priced_total
            },
            max_loss: resolve_max_loss(book, side, &policy.max_loss, conversion_price),
            slices: planned_slices,
            entries_beyond_last_stop: beyond_entries,
            candidate_beyond_last_stop: candidate_beyond,
            unknown,
            unknown_bracket_entries: if unknown == Some(ModelUnknown::UnknownBracket) {
                unknown_bracket_entries
            } else {
                None
            },
            beyond_unknown_entries,
            beyond_causes: (!beyond_causes.is_empty()).then(|| beyond_causes.clone()),
            resting: resting_causes(&resting_entries),
            beyond_by_view: Some(vec![("flat".into(), beyond_causes)]),
            mixed_brackets,
            override_stop_priced,
            override_stop_protects_nothing,
            worlds_unpriced: false,
            flat_dropped_stops: false,
            riding_bracket: None,
            venue_floor: f64::NEG_INFINITY,
            entry_fills: None,
        };
    }

    // Open beside a venue stop, a resting part riding it is sent with the farthest stop it is priced at: the venue's
    // farthest and every bracket in play, an unread one at the record.
    let riding_bracket = if has_venue_stop {
        let venue = collect
            .walk_items
            .iter()
            .filter(|item| is_stop(item))
            .map(|item| item.price);
        let brackets = resting_entries
            .iter()
            .filter(|leg| leg.leg.native_size != 0.0)
            .flat_map(|leg| {
                leg.valid_stop()
                    .into_iter()
                    .chain(
                        leg.leg
                            .known_stops
                            .iter()
                            .flatten()
                            .copied()
                            .filter(|stop| valid_price(Some(*stop))),
                    )
                    .chain(if leg.bracket_unknown() && valid_price(recorded) {
                        recorded
                    } else {
                        None
                    })
                    .collect::<Vec<f64>>()
            });
        venue
            .chain(brackets)
            .fold(None, |far, stop| farther_of(side, Some(stop), far))
    } else {
        None
    };
    let carried_bracket = if options.carry_bracket && own_bracket.is_none() {
        riding_bracket
    } else {
        None
    };

    // Open, the candidate either brings its own stop, priced alone on its own size, or rides the book's stops.
    let mut attached_loss = 0.0;
    let mut riding_legs: Vec<WalkedLeg> = Vec::new();
    // a leg of this order that fills at once with its own stop: priced apart, but held at the start
    let mut attached_at_once = false;
    for leg in &candidate_legs {
        let Some(attached_exit) = attached_exit else {
            riding_legs.push(leg.clone());
            continue;
        };
        if leg.native_size > 0.0
            && walk
                .place_own_terms(leg)
                .is_ok_and(|own| own.walk_at.is_none())
        {
            attached_at_once = true;
        }
        let price = walk.entry_fill(leg.price, leg.market_filled);
        // a stop already through the fill fires at once and exits at the fill, less the buffer
        let at_fill = walk.exit_fill(leg.price, true);
        let exit = if is_long {
            math_min(attached_exit, at_fill)
        } else {
            math_max(attached_exit, at_fill)
        };
        attached_loss += walk.loss(leg.native_size, price, exit)
            + walk.fee(leg.native_size, price)
            + walk.fee(leg.native_size, exit);
    }

    // One-way mode: a resting or reserved entry earns no closing credit against the other side.
    for leg in &resting_entries {
        collect.add_entry(&walk, &leg.leg, false, leg.valid_stop(), Some(&leg.cause));
    }
    for leg in &riding_legs {
        collect.add_entry(&walk, leg, true, carried_bracket, None);
    }
    // What fills at once beside a stop that fires at once may fill before it or after it. The walk prices only the
    // first: fail closed (TEAL-495).
    if fires_at_once
        && (collect.lots.len() > position.lots.len()
            || attached_at_once
            || collect
                .variants
                .iter()
                .any(|variant| variant.places.contains(&None)))
    {
        walk.note(ModelUnknown::PastMarket);
    }
    let stop_state = if has_venue_stop {
        StopState::Fully
    } else {
        StopState::None
    };

    let walk_order = |a: &Rc<WalkItem>, b: &Rc<WalkItem>| walk.order(false, a, b);
    sort_items(&mut collect.walk_items, &walk_order);
    let Collect {
        lots,
        committed,
        walk_items,
        variants,
        entry_fills,
        heard_size,
        floor,
    } = collect;
    let phases = Phases::new(reference);
    // A flat cancels position-scoped stops, and any resting entry may be cancelled or fill in part: the trade may go
    // flat at the first stop that closes what is surely held (TEAL-575).
    let venue_stops: Vec<Rc<WalkItem>> = walk_items
        .iter()
        .filter(|item| is_stop(item))
        .cloned()
        .collect();
    let sure_walk = phases.flat_walk(position.native_size + heard_size, &venue_stops);
    let sure_flat = sure_walk
        .last()
        .filter(|last| last.size_after <= EPSILON)
        .map(|last| last.order.clone());
    // a stop fires on a touch, so an entry at its price fills after it
    let fills_at_or_past = |price: f64| {
        sure_flat
            .as_ref()
            .is_some_and(|sure_flat| !walk.reached_after(sure_flat.price, price))
    };
    let entry_past_flat = walk_items
        .iter()
        .any(|item| !is_stop(item) && fills_at_or_past(item.price))
        || variants.iter().any(|variant| {
            variant
                .places
                .iter()
                .any(|place| place.is_some_and(fills_at_or_past))
        });
    let per_order_items: Vec<Rc<WalkItem>> = match &sure_flat {
        Some(sure_flat) if entry_past_flat => walk_items
            .iter()
            .filter(|item| !is_position_stop(item) || walk_order(sure_flat, item) >= 0.0)
            .cloned()
            .collect(),
        _ => walk_items.clone(),
    };
    let flat_dropped_stops = per_order_items.len() < walk_items.len();
    let floor_start = sum_lots(&floor.lots);

    let worlds_ctx = Worlds {
        walk: &walk,
        phases: &phases,
        per_order_items: &per_order_items,
        walk_items: &walk_items,
        variants: &variants,
        lots: &lots,
        committed,
        attached_loss,
        stop_state,
    };
    let worlds = worlds_ctx.search_worlds();
    let base_world = worlds[0].clone();
    let worst_world = worlds.iter().fold(worlds[0].clone(), |worst, world| {
        if world.loss > worst.loss {
            world.clone()
        } else {
            worst
        }
    });
    let slices = base_world.slices.clone();
    let trade_stop_state = base_world.trade_stop_state;
    let last_stop_exit = worst_world.last_stop_exit;
    let per_order_loss = worst_world.loss;
    let worlds_unpriced = worlds.iter().any(|world| world.worlds_unpriced);
    let per_order_beyond = worlds
        .iter()
        .map(|world| world.beyond_count)
        .max()
        .unwrap_or(0);
    let per_order_candidate_beyond = worlds.iter().any(|world| world.candidate_beyond);
    let per_order_causes = unique_rcs(worlds.iter().flat_map(|world| world.causes.iter().cloned()));
    let per_order_view = unique_rcs(worlds.iter().flat_map(|world| world.view.iter().cloned()));
    // what every world holds from the start: the position and the entries with one place that fill at once
    let start_size = sum_lots(&lots);
    // every walk of every world, which the whole-position walk's sized flatten starts again from
    let all_steps: Vec<Rc<Vec<Step>>> = worlds
        .iter()
        .flat_map(|world| {
            std::iter::once(world.steps.clone()).chain(
                world
                    .tie_walks
                    .iter()
                    .flatten()
                    .map(|walk| walk.steps.clone()),
            )
        })
        .collect();

    // A floor under the venue's worst case (rounds 5 and 6): the venue's stops, every entry at its own terms with its
    // own bracket, closing its own size from its fill on; the least over each choice of bracket.
    let floor_loss = || -> f64 {
        let choices: Vec<&FloorBrackets> = floor
            .entries
            .iter()
            .map(|(_, brackets)| brackets)
            .chain(floor.at_once.iter().map(|(_, brackets)| brackets))
            .collect();
        let count = choices.iter().fold(1usize, |total, brackets| {
            total.saturating_mul(brackets.len())
        });
        if count > MAX_FLOOR_BRACKETS {
            return f64::NEG_INFINITY;
        }
        let mut least = f64::INFINITY;
        for index in 0..count {
            let mut rest = index;
            let chosen: Vec<Option<f64>> = choices
                .iter()
                .map(|brackets| {
                    let bracket = brackets[rest % brackets.len()];
                    rest /= brackets.len();
                    bracket
                })
                .collect();
            let entries: Vec<Rc<WalkItem>> = floor
                .entries
                .iter()
                .enumerate()
                .map(|(i, (entry, _))| match chosen[i] {
                    None => entry.clone(),
                    Some(bracket) => {
                        let mut copy = (**entry).clone();
                        if let WalkRole::Entry(role) = &mut copy.role {
                            role.bracket = Some(bracket);
                        }
                        Rc::new(copy)
                    }
                })
                .collect();
            let own_brackets = walk.own_brackets_of(&entries);
            let mut items: Vec<Rc<WalkItem>> = venue_stops
                .iter()
                .cloned()
                .chain(entries.iter().cloned())
                .chain(own_brackets.pairs.iter().map(|(_, stop)| stop.clone()))
                .chain(
                    floor
                        .at_once
                        .iter()
                        .enumerate()
                        .filter_map(|(i, (size, _))| {
                            chosen[floor.entries.len() + i].map(|bracket| {
                                Rc::new(walk.bracket_stop(bracket, *size, reference, false))
                            })
                        }),
                )
                .collect();
            sort_items(&mut items, &walk_order);
            let walked = phases.walk_phases(&items, floor_start, &walk_order, None);
            least = math_min(
                least,
                if walked.remaining > EPSILON {
                    f64::INFINITY
                } else {
                    walk.price_steps(&walked.steps, &floor.lots, floor.committed, false)
                        .total
                },
            );
        }
        least
    };
    // a candidate's own stop is no part of the floor's world
    let venue_floor = if candidate_legs.is_empty() {
        floor_loss()
    } else {
        f64::NEG_INFINITY
    };

    // Open, a venue may apply an attached stop to the whole position, replacing its stop: while any known bracket is
    // in play the whole position prices at the farthest of the position's stops and those brackets.
    let mut whole_position = || -> Option<WholePosition> {
        if !has_venue_stop {
            return None;
        }
        if !bracket_unknown.is_empty() && !valid_price(recorded) {
            refuse_unknown_bracket(&walk);
            return None;
        }
        let counts = |leg: &WalkedLeg| leg.native_size != 0.0;
        struct Item {
            leg: WalkedLeg,
            resting: Option<Rc<BeyondCause>>,
            named: Option<UnknownBracketEntry>,
            candidate: bool,
            unreadable: bool,
            own: Option<f64>,
            known: Vec<f64>,
        }
        let mut items: Vec<Item> = Vec::new();
        for leg in resting_entries.iter().filter(|leg| counts(&leg.leg)) {
            let unreadable = leg.bracket_unknown();
            let known: Vec<f64> = leg
                .valid_stop()
                .into_iter()
                .chain(leg.leg.known_stops.iter().flatten().copied())
                .chain(unreadable.then(|| recorded.unwrap_or(f64::NAN)))
                .filter(|stop| valid_price(Some(*stop)))
                .collect();
            items.push(Item {
                leg: leg.leg.clone(),
                resting: Some(leg.cause.clone()),
                named: Some(leg.cause.named.as_ref().clone()),
                candidate: false,
                unreadable,
                own: leg.valid_stop(),
                known,
            });
        }
        for leg in candidate_legs.iter().filter(|leg| counts(leg)) {
            // a resting rider is sent with the riding bracket attached: priced exactly as its reservation reads next
            let own = own_bracket.or(carried_bracket);
            items.push(Item {
                leg: leg.clone(),
                resting: None,
                named: None,
                candidate: true,
                unreadable: false,
                own,
                known: own.into_iter().collect(),
            });
        }
        if !items.iter().any(|item| !item.known.is_empty()) {
            return None;
        }
        let worse = |a: f64, b: f64| {
            if is_long {
                math_min(a, b)
            } else {
                math_max(a, b)
            }
        };
        let after = |a: f64, b: f64| walk.reached_after(a, b);
        let venue_far = venue_stops
            .iter()
            .fold(None, |far, stop| farther_of(side, Some(stop.price), far));
        let brackets: Vec<f64> = items
            .iter()
            .flat_map(|item| item.known.iter().copied())
            .collect();
        let farthest = brackets
            .iter()
            .fold(venue_far, |far, stop| farther_of(side, Some(*stop), far))
            .unwrap_or(f64::NAN);
        let worst_exit = venue_stops
            .iter()
            .map(|stop| walk.exit_of(stop))
            .chain(brackets.iter().map(|stop| walk.exit_fill(*stop, true)))
            .reduce(worse)
            .unwrap_or(f64::NAN);
        let placed: Vec<Wide> = items
            .into_iter()
            .filter_map(|item| match walk.place_entry(&item.leg) {
                Err(unknown) => {
                    walk.note(unknown);
                    None
                }
                Ok(at) => Some(Wide {
                    leg: item.leg,
                    resting: item.resting,
                    named: item.named,
                    candidate: item.candidate,
                    unreadable: item.unreadable,
                    own: item.own,
                    known: item.known,
                    fill_price: at.fill_price,
                    walk_at: at.walk_at,
                    places: at.places,
                }),
            })
            .collect();
        // where each entry's nearest possible bracket may flatten the trade, at every place it may fill (TEAL-504)
        let mut flattens: Vec<Flatten> = Vec::new();
        for (index, item) in placed.iter().enumerate() {
            let Some(nearest) = item
                .known
                .iter()
                .copied()
                .reduce(|near, stop| if after(near, stop) { stop } else { near })
            else {
                continue;
            };
            for place in &item.places {
                let fill = place.unwrap_or(reference);
                // venues refuse a stop at or through a limit entry's price, so an entry filling at the same price
                // fills first
                flattens.push(if item.unreadable {
                    Flatten {
                        item: Some(index),
                        point: fill,
                        tie_strands: false,
                    }
                } else {
                    Flatten {
                        item: Some(index),
                        point: if after(nearest, fill) { nearest } else { fill },
                        tie_strands: true,
                    }
                });
            }
        }
        // A Full bracket can appear even when every venue stop is sized; surviving sized stops may flatten it and
        // cancel it. Walk from the surely held size and every flat, allowing optional at-once and unheard fills.
        if !venue_stops.is_empty() {
            let has_full_stop = venue_stops.iter().any(|stop| stop.remaining == 0.0);
            let sure_size = position.native_size + heard_size;
            let held_at_start = sure_size > EPSILON
                || start_size > EPSILON
                || attached_at_once
                || placed
                    .iter()
                    .any(|item| item.places.len() > 1 && item.places.contains(&None));
            let sized_stops: Vec<Rc<WalkItem>> = walk_items
                .iter()
                .filter(|item| is_stop(item) && item.remaining > 0.0)
                .cloned()
                .collect();
            let minimum_fill = |item: &Wide| {
                if item.places.len() > 1 || !valid_price(book.lot_step) {
                    item.leg.native_size * 1e-6
                } else {
                    math_min(item.leg.native_size, book.lot_step.unwrap_or(f64::NAN))
                }
            };
            // A bracketed resting entry may fill only one lot, the rest cancelled; that part flattens soonest.
            let bracketed_fills: Vec<Rc<WalkItem>> = placed
                .iter()
                .filter(|item| !item.known.is_empty())
                .flat_map(|item| {
                    item.places
                        .iter()
                        .flatten()
                        .flat_map(|place| {
                            unique_numbers([item.leg.native_size, minimum_fill(item)])
                                .into_iter()
                                .map(|size| {
                                    let mut leg = item.leg.clone();
                                    leg.native_size = size;
                                    Rc::new(walk_entry(
                                        &leg,
                                        item.candidate,
                                        *place,
                                        item.fill_price,
                                        None,
                                        None,
                                    ))
                                })
                                .collect::<Vec<_>>()
                        })
                        .collect::<Vec<_>>()
                })
                .collect();
            // each flat once, and each shared walk once too
            let mut flats: Vec<Option<Rc<WalkItem>>> = vec![None];
            let has_flat = |flats: &[Option<Rc<WalkItem>>], stop: &Rc<WalkItem>| {
                flats
                    .iter()
                    .any(|flat| flat.as_ref().is_some_and(|flat| Rc::ptr_eq(flat, stop)))
            };
            for stop in venue_stops.iter().filter(|stop| stop.remaining == 0.0) {
                if !has_flat(&flats, stop) {
                    flats.push(Some(stop.clone()));
                }
            }
            for walked in unique_rcs(all_steps.iter().cloned()) {
                for step in walked.iter() {
                    if is_stop(&step.order)
                        && step.size_after <= EPSILON
                        && !has_flat(&flats, &step.order)
                    {
                        flats.push(Some(step.order.clone()));
                    }
                }
            }
            let mut points: Vec<f64> = Vec::new();
            let entry_first = |a: &Rc<WalkItem>, b: &Rc<WalkItem>| walk.order(true, a, b);
            let phase_orders: [WalkOrder<'_>; 2] = [&walk_order, &entry_first];
            let phase_stops: Vec<Vec<Rc<WalkItem>>> = phase_orders
                .iter()
                .map(|order| {
                    let mut stops = sized_stops.clone();
                    sort_items(&mut stops, *order);
                    stops
                })
                .collect();
            let mut i = 0;
            while i < flats.len() {
                let flat = flats[i].clone();
                i += 1;
                // a stop at the flat's own trigger may fire after it, once an entry there has filled
                let later = |item: &Rc<WalkItem>| match &flat {
                    None => true,
                    Some(flat) => {
                        (!Rc::ptr_eq(item, flat) && item.price == flat.price)
                            || walk_order(flat, item) < 0.0
                    }
                };
                let from_held = flat.is_none() && held_at_start;
                let later_stops: Vec<Vec<Rc<WalkItem>>> = phase_stops
                    .iter()
                    .map(|stops| stops.iter().filter(|stop| later(stop)).cloned().collect())
                    .collect();
                // Without a visible Full stop, a witness must include the fill that installs one, its size included.
                let starts: Vec<(f64, Option<Rc<WalkItem>>)> = if from_held {
                    if has_full_stop {
                        vec![(sure_size, None)]
                    } else {
                        bracketed_fills
                            .iter()
                            .map(|fill| (sure_size, Some(fill.clone())))
                            .chain(
                                placed
                                    .iter()
                                    .filter(|item| {
                                        !item.known.is_empty() && item.places.contains(&None)
                                    })
                                    .map(|item| {
                                        let added = if item.leg.filled {
                                            0.0
                                        } else {
                                            minimum_fill(item)
                                        };
                                        (sure_size + added, None)
                                    }),
                            )
                            .collect()
                    }
                } else {
                    bracketed_fills
                        .iter()
                        .filter(|fill| later(fill))
                        .map(|fill| (0.0, Some(fill.clone())))
                        .collect()
                };
                for (size, filled) in &starts {
                    for (order, stops) in phase_orders.iter().zip(&later_stops) {
                        let order = *order;
                        let walk_items_of: Vec<Rc<WalkItem>> = if from_held {
                            let mut items: Vec<Rc<WalkItem>> = stops
                                .iter()
                                .cloned()
                                .chain(filled.iter().cloned())
                                .collect();
                            sort_items(&mut items, order);
                            items
                        } else {
                            // a phase from a fill starts at it; a stop tied with the fill sorts before it
                            let Some(fill) = filled else { continue };
                            let from = stops.iter().position(|stop| order(stop, fill) > 0.0);
                            std::iter::once(fill.clone())
                                .chain(from.map_or(&[][..], |from| &stops[from..]).iter().cloned())
                                .collect()
                        };
                        let phase = phases.flat_walk(*size, &walk_items_of);
                        let Some(end) = phase.last() else { continue };
                        if end.size_after <= EPSILON && is_stop(&end.order) {
                            // A flat before the bracket's fill still starts a later phase that can install and lose it.
                            if !has_flat(&flats, &end.order) {
                                flats.push(Some(end.order.clone()));
                            }
                            let witnessed = filled.as_ref().is_none_or(|fill| {
                                phase.iter().any(|step| Rc::ptr_eq(&step.order, fill))
                            });
                            let point = end.order.price;
                            if witnessed
                                && !points.iter().any(|seen| key_bits(*seen) == key_bits(point))
                            {
                                points.push(point);
                                flattens.push(Flatten {
                                    item: None,
                                    point,
                                    tie_strands: true,
                                });
                            }
                        }
                    }
                }
            }
        }
        let mut total = 0.0;
        let mut beyond_entries = 0usize;
        let mut candidate_beyond = false;
        // entries beyond only through unread brackets, which cancelling them clears; anything else leaves it standing
        let mut unread_causes: Vec<usize> = Vec::new();
        let add_unread = |unread: &mut Vec<usize>, at: usize| {
            if !unread.contains(&at) {
                unread.push(at);
            }
        };
        let mut other_cause = false;
        let mut causes: Vec<Rc<BeyondCause>> = Vec::new();
        for lot in &position.lots {
            let exit = worse(worst_exit, walk.exit_fill(reference, true));
            total += walk.loss(lot.size, lot.price, exit) + walk.fee(lot.size, exit);
        }
        for (index, item) in placed.iter().enumerate() {
            let mut past = false;
            if let Some(walk_at) = item.walk_at {
                if after(walk_at, farthest) {
                    past = true;
                } else if let Some(own) = item.own {
                    past = after(
                        walk_at,
                        farther_of(side, Some(own), venue_far).unwrap_or(own),
                    );
                } else {
                    // with no bracket of its own, another entry's bracket may have closed everything before it fills
                    let found: Vec<&Flatten> = flattens
                        .iter()
                        .filter(|flat| {
                            flat.item != Some(index)
                                && (after(walk_at, flat.point)
                                    || (walk_at == flat.point && flat.tie_strands))
                        })
                        .collect();
                    past = !found.is_empty();
                    if past && !item.unreadable {
                        if found
                            .iter()
                            .all(|flat| flat.item.is_some_and(|at| placed[at].unreadable))
                        {
                            for flat in &found {
                                if let Some(at) = flat.item {
                                    add_unread(&mut unread_causes, at);
                                }
                            }
                        } else {
                            other_cause = true;
                        }
                    }
                }
                if past && item.unreadable {
                    add_unread(&mut unread_causes, index);
                } else if past && (item.own.is_some() || after(walk_at, farthest)) {
                    other_cause = true;
                }
            }
            if past {
                if item.candidate {
                    candidate_beyond = true;
                } else {
                    beyond_entries += 1;
                }
                if let Some(resting) = &item.resting {
                    causes.push(resting.clone());
                }
                continue;
            }
            // a stop already through the fill fires at once and exits where the market stood then, less the buffer:
            // at the worst of its places
            let exit = item.places.iter().fold(worst_exit, |worst, place| {
                let market_at = place.unwrap_or(if valid_price(Some(item.leg.price)) {
                    item.leg.price
                } else {
                    reference
                });
                let at = if is_long {
                    math_min(market_at, item.fill_price)
                } else {
                    math_max(market_at, item.fill_price)
                };
                worse(worst, walk.exit_fill(at, true))
            });
            let size = item.leg.native_size;
            total += walk.loss(size, item.fill_price, exit)
                + walk.fee(size, item.fill_price)
                + walk.fee(size, exit);
        }
        let beyond_unknown = if other_cause {
            Vec::new()
        } else {
            unread_causes
                .iter()
                .filter_map(|at| placed[*at].named.clone())
                .collect()
        };
        Some(WholePosition {
            loss: total,
            beyond_entries,
            candidate_beyond,
            exit: worst_exit,
            beyond_unknown,
            causes,
        })
    };
    let wide = whole_position();
    // With independently stopped held size and a known bracket on every resting fill, every scope closes the trade. An
    // opening with the trader's own stop is one more such fill, priced as it will read once it rests. Under Auto SL
    // openings stay as they were: a bare resting entry and one with its stop attached count the same (TEAL-1181).
    let own_stop_rests = options.own_stop
        && own_bracket.is_some_and(|stop| {
            // strictly past where it fills: a stop that would fire at once covers nothing
            let past = |fill: f64| if is_long { stop < fill } else { stop > fill };
            options.candidate_legs.iter().flatten().all(|leg| {
                let at_market = if leg.market_filled {
                    reference
                } else {
                    leg.price
                };
                past(leg.price) && past(leg.trigger.unwrap_or(at_market))
            })
        });
    let bracket_coverage = wide.as_ref().is_some_and(|wide| {
        wide.beyond_entries == 0
            && !wide.candidate_beyond
            && fee_rate <= 1.0
            && buffer < 1.0
            && !worlds_unpriced
            && variants.is_empty()
            && lots.len() == position.lots.len()
            && (candidate_legs.is_empty() || own_stop_rests)
            && !resting_entries.is_empty()
            && resting_entries.iter().all(|leg| {
                leg.valid_stop().is_some()
                    && !leg.bracket_unread
                    && !leg.leg.alternate_terms
                    && leg.leg.worst_fill.is_none()
                    && leg.leg.latest_rest.is_none()
                    && leg
                        .leg
                        .known_stops
                        .iter()
                        .flatten()
                        .all(|stop| Some(*stop) == leg.stop_value())
            })
            && {
                let stops = &venue_stops;
                let exits_at_trigger = stops.iter().all(|stop| match &stop.role {
                    WalkRole::Stop(own) => own.market_exit && own.exit_price == stop.price,
                    WalkRole::Entry(_) => true,
                });
                exits_at_trigger && {
                    let walked = phases.walk_once(position.native_size, stops);
                    walked
                        .last()
                        .map_or(position.native_size, |last| last.size_after)
                        <= EPSILON
                }
            }
    });
    let per_order_bound = match &wide {
        Some(wide) if bracket_coverage => wide.loss,
        _ => per_order_loss,
    };
    let wide_worse = wide.as_ref().is_some_and(|wide| {
        bracket_coverage
            || wide.beyond_entries > 0
            || wide.candidate_beyond
            || wide.loss > per_order_bound
    });
    let committed_loss = match &wide {
        None => per_order_bound,
        Some(wide) if wide.beyond_entries > 0 || wide.candidate_beyond => f64::INFINITY,
        Some(wide) => math_max(per_order_bound, wide.loss),
    };
    let beyond_causes = unique_rcs(
        per_order_causes
            .iter()
            .cloned()
            .chain(wide.iter().flat_map(|wide| wide.causes.iter().cloned())),
    );
    let conversion_price = match &wide {
        Some(wide) if wide_worse && committed_loss.is_finite() => wide.exit,
        _ => last_stop_exit.or(attached_exit).unwrap_or_else(|| {
            if valid_price(planned) {
                walk.exit_fill(planned.unwrap_or(f64::NAN), true)
            } else {
                reference
            }
        }),
    };
    let unknown = walk.unknown.get();
    let beyond_unknown_entries = wide
        .as_ref()
        .filter(|wide| {
            !wide.beyond_unknown.is_empty() && per_order_beyond == 0 && !per_order_candidate_beyond
        })
        .map(|wide| wide.beyond_unknown.clone());
    TradeModel {
        side,
        stop_state: if bracket_coverage && trade_stop_state == StopState::Partially {
            StopState::SizedLadder
        } else {
            trade_stop_state
        },
        committed_loss,
        max_loss: resolve_max_loss(book, side, &policy.max_loss, conversion_price),
        slices,
        entries_beyond_last_stop: per_order_beyond
            .max(wide.as_ref().map_or(0, |wide| wide.beyond_entries)),
        candidate_beyond_last_stop: per_order_candidate_beyond
            || wide.as_ref().is_some_and(|wide| wide.candidate_beyond),
        unknown,
        unknown_bracket_entries: if unknown == Some(ModelUnknown::UnknownBracket) {
            unknown_bracket_entries
        } else {
            None
        },
        beyond_unknown_entries,
        beyond_causes: (!beyond_causes.is_empty()).then_some(beyond_causes),
        resting: resting_causes(&resting_entries),
        beyond_by_view: Some(vec![
            ("perOrder".into(), per_order_view),
            (
                "wholePosition".into(),
                wide.map(|wide| wide.causes).unwrap_or_default(),
            ),
        ]),
        mixed_brackets,
        override_stop_priced,
        override_stop_protects_nothing,
        worlds_unpriced,
        flat_dropped_stops,
        riding_bracket,
        venue_floor,
        entry_fills: (!entry_fills.is_empty()).then_some(entry_fills),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::exposure::side_position;
    use crate::settings::{AccountPolicy, MaxLoss};
    use crate::types::{
        Market, Order, OrderSide, OrderStatus, PerSide, Position, Precision, WorkingEntry,
    };

    fn market() -> Market {
        Market {
            symbol: "BTC/USDT:USDT".into(),
            base: "BTC".into(),
            quote: "USDT".into(),
            precision: Precision {
                amount: 0.001,
                price: 0.01,
            },
            contract_size: None,
            is_inverse: None,
            is_spot: None,
            option: None,
            info: None,
            taker_fee: Some(0.0),
        }
    }

    fn policy() -> EnforcedPolicy {
        EnforcedPolicy {
            max_loss: MaxLoss::Amount { value: 1000.0 },
            buffer_bps: 0.0,
            min_stop_distance_percent: None,
        }
    }

    fn order(id: &str, order_type: OrderType, side: OrderSide, price: f64, amount: f64) -> Order {
        Order {
            id: id.into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: "BTC/USDT:USDT".into(),
            order_type,
            side,
            price,
            amount,
            filled: 0.0,
            remaining: amount,
            reduce_only: order_type != OrderType::Limit,
            close: None,
            client_order_id: None,
            last_update: 0.0,
            take_profit: None,
            stop_loss: None,
            extra: None,
        }
    }

    fn long_at(entry_price: f64, contracts: f64) -> Position {
        Position {
            symbol: "BTC/USDT:USDT".into(),
            side: PositionSide::Long,
            entry_price,
            notional: Some(entry_price * contracts),
            contracts,
            position_mode: None,
            extra: None,
        }
    }

    fn book(
        positions: Vec<Position>,
        orders: Vec<Order>,
        extra: Option<Vec<WorkingEntry>>,
    ) -> Book {
        Book {
            ctx: RiskCurrencyContext {
                market: market(),
                balance_in_quote: true,
                btc_price: None,
            },
            policy: AccountPolicy::Enforced(policy()),
            adjusted_balance: 10_000.0,
            positions,
            positions_loaded: true,
            orders: orders.into_iter().map(Rc::new).collect(),
            native_remaining: Rc::new(|order| order.remaining),
            reference_price: Some(100.0),
            lot_step: None,
            planned_stops: None,
            farthest_brackets: PerSide::default(),
            reduce_only_market: true,
            attached_stop_on_resting: true,
            entry_stop_refused: None,
            partial_stop_minimum: None,
            entry_stop_replacement_of: None,
            bracket_stop_of: None,
            known_stops_of: None,
            bracket_unread_of: None,
            leg_of: None,
            worst_fill_of: None,
            extra_entries: extra.map(|entries| entries.into_iter().map(Rc::new).collect()),
            reservation_of: None,
            frozen_max_loss: None,
            auto_stop_max_adverse_move_bps: None,
            auto_stop_loss: false,
        }
    }

    fn walked(book: &Book, options: &ModelOptions) -> TradeModel {
        let position = side_position(book, PositionSide::Long).expect("readable position");
        walk_trade(book, PositionSide::Long, &policy(), &position, options)
    }

    fn full_stop_at(price: f64) -> Order {
        Order {
            close: Some(true),
            ..order("stop", OrderType::StopLoss, OrderSide::Sell, price, 1.0)
        }
    }

    #[test]
    fn walk_to_flat_ends_at_a_flatten_within_float_noise() {
        let start = LossWalkStart {
            size: 0.1 + 0.2,
            entry_price: 100.0,
        };
        let stop = Rc::new(order("s", OrderType::StopLoss, OrderSide::Sell, 90.0, 0.3));
        let entry = Rc::new(order("e", OrderType::Limit, OrderSide::Buy, 80.0, 1.0));
        let items = [stop, entry];
        let remaining = |item: &Rc<Order>| item.remaining;
        // the shared walk alone walks on past the flatten into the entry
        assert_eq!(
            crate::walk::walk_loss_direction(start, &items, Some(&remaining)).len(),
            2
        );
        let steps = walk_to_flat(start, &items, &remaining);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].size_after, 0.0);
    }

    #[test]
    fn merge_sorted_places_ties_after_the_sorted_side() {
        let by_first = |a: &(i32, char), b: &(i32, char)| f64::from(a.0 - b.0);
        let merged = merge_sorted(
            &[(1, 'a'), (2, 'a')],
            vec![(2, 'b'), (1, 'b'), (0, 'b')],
            &by_first,
        );
        assert_eq!(
            merged,
            vec![(0, 'b'), (1, 'a'), (1, 'b'), (2, 'a'), (2, 'b')]
        );
    }

    #[test]
    fn remembered_keeps_negative_zero_apart() {
        let inverse = remembered(Box::new(|a: f64, _b: f64| 1.0 / a));
        assert_eq!(inverse(0.0, 1.0), f64::INFINITY);
        assert_eq!(inverse(-0.0, 1.0), f64::NEG_INFINITY);
        assert_eq!(inverse(2.0, 1.0), 0.5);
    }

    #[test]
    fn an_own_bracket_at_a_tie_never_fires_before_its_entry() {
        let stop = |price: f64, at_own_fill: bool| {
            Rc::new(WalkItem {
                order_type: OrderType::StopLoss,
                price,
                amount: 1.0,
                filled: 0.0,
                remaining: 1.0,
                reduce_only: true,
                role: WalkRole::Stop(WalkStop {
                    position: false,
                    order_id: None,
                    exit_price: price,
                    market_exit: true,
                    at_own_fill,
                }),
            })
        };
        let leg = walked_leg(&Leg {
            price: 90.0,
            native_size: 1.0,
            market_filled: false,
            trigger: None,
        });
        let entry = Rc::new(walk_entry(&leg, false, 90.0, 90.0, Some(90.0), None));
        let (venue, bracket) = (stop(90.0, false), stop(90.0, true));
        let brackets = BTreeMap::from([(PtrKey::of(&entry), bracket.clone())]);
        let exit = |item: &WalkItem| match &item.role {
            WalkRole::Stop(stop) => stop.exit_price,
            WalkRole::Entry(_) => f64::NAN,
        };
        let stops = [venue.clone(), bracket.clone()];
        let orders = orders_at_tie(std::slice::from_ref(&entry), &stops, &brackets, &exit, 16)
            .expect("listed");
        assert_eq!(orders.len(), 2);
        for order in &orders {
            let at = |item: &Rc<WalkItem>| order.iter().position(|o| Rc::ptr_eq(o, item));
            assert!(at(&entry) < at(&bracket));
        }
        assert!(orders_at_tie(&[entry], &stops, &brackets, &exit, 1).is_none());
    }

    #[test]
    fn flat_a_planned_stop_prices_an_at_once_candidate() {
        let mut flat = book(Vec::new(), Vec::new(), None);
        flat.planned_stops = Some(PerSide {
            long: Some(90.0),
            short: None,
        });
        let model = walked(
            &flat,
            &ModelOptions {
                candidate_legs: Some(vec![Leg {
                    price: 100.0,
                    native_size: 1.0,
                    market_filled: true,
                    trigger: None,
                }]),
                ..ModelOptions::default()
            },
        );
        assert_eq!(model.stop_state, StopState::Planned);
        assert_eq!(model.committed_loss, 10.0);
        assert_eq!(model.slices.len(), 1);
        assert_eq!(
            (model.slices[0].price, model.slices[0].closed_size),
            (90.0, 1.0)
        );
        assert_eq!(model.max_loss, 1000.0);
    }

    #[test]
    fn an_entry_filling_after_the_last_stop_is_beyond_it() {
        let open = book(
            vec![long_at(100.0, 1.0)],
            vec![
                full_stop_at(90.0),
                order("buy", OrderType::Limit, OrderSide::Buy, 80.0, 1.0),
            ],
            None,
        );
        let model = walked(&open, &ModelOptions::default());
        assert_eq!(model.entries_beyond_last_stop, 1);
        assert_eq!(model.committed_loss, f64::INFINITY);
        let causes = model.beyond_causes.expect("named");
        assert_eq!(causes[0].named.order_id.as_deref(), Some("buy"));
    }

    #[test]
    fn a_bracketed_entry_prices_the_whole_position_at_its_bracket() {
        let entry = Order {
            stop_loss: Some(70.0),
            ..order("buy", OrderType::Limit, OrderSide::Buy, 80.0, 1.0)
        };
        let open = book(
            vec![long_at(100.0, 1.0)],
            vec![full_stop_at(90.0), entry],
            None,
        );
        let model = walked(&open, &ModelOptions::default());
        // a venue may apply the bracket to every lot: the position prices at 70, not its stop at 90
        assert_eq!(model.committed_loss, 40.0);
        assert_eq!(model.entries_beyond_last_stop, 0);
        // the venue's own world: the stop closes the position, then the bracket closes the entry
        assert_eq!(model.venue_floor, 20.0);
        assert_eq!(model.riding_bracket, Some(70.0));
        assert_eq!(model.stop_state, StopState::Fully);
    }

    #[test]
    fn a_stop_fires_before_an_entry_at_its_own_price() {
        let open = book(
            vec![long_at(100.0, 1.0)],
            vec![
                order("stop", OrderType::StopLoss, OrderSide::Sell, 90.0, 1.0),
                order("buy", OrderType::Limit, OrderSide::Buy, 90.0, 1.0),
            ],
            None,
        );
        let model = walked(&open, &ModelOptions::default());
        assert_eq!(model.entries_beyond_last_stop, 1);
        assert_eq!(model.committed_loss, f64::INFINITY);
    }

    #[test]
    fn older_terms_still_resting_walk_every_place() {
        let layer = WorkingEntry {
            price: 95.0,
            native_size: 1.0,
            market_filled: false,
            trigger: None,
            side: OrderSide::Buy,
            id: Some("layer".into()),
            stop: Some(None),
            known_stops: None,
            bracket_unread: false,
            close_only: false,
            filled: false,
            worst_fill: None,
            latest_rest: Some(85.0),
            alternate_terms: false,
        };
        let open = book(
            vec![long_at(100.0, 1.0)],
            vec![full_stop_at(90.0)],
            Some(vec![layer]),
        );
        let model = walked(&open, &ModelOptions::default());
        // at 95 the stop closes what it opens; at 85 it fills after the stop has closed the trade
        assert_eq!(model.entry_fills, Some(vec![(85.0, 95.0)]));
        assert_eq!(model.entries_beyond_last_stop, 1);
        assert_eq!(model.committed_loss, f64::INFINITY);
        assert!(model.unknown.is_none());
    }

    // TEAL-1543: KuCoin lists a stop for the whole position with size 0
    #[test]
    fn a_whole_stop_without_a_size_covers_the_position_as_it_grows() {
        let whole = Order {
            close: Some(true),
            ..order("stop", OrderType::StopLoss, OrderSide::Sell, 90.0, 0.0)
        };
        for (contracts, loss) in [(1.0, 10.0), (2.0, 20.0)] {
            let open = book(vec![long_at(100.0, contracts)], vec![whole.clone()], None);
            let model = walked(&open, &ModelOptions::default());
            assert_eq!(model.stop_state, StopState::Fully);
            assert!((model.committed_loss - loss).abs() < 1e-9);
        }

        let sized = order("stop", OrderType::StopLoss, OrderSide::Sell, 90.0, 1.0);
        let grown = book(vec![long_at(100.0, 2.0)], vec![sized], None);
        let model = walked(&grown, &ModelOptions::default());
        assert_ne!(model.stop_state, StopState::Fully);
    }
}
