//! Which filled lots of the account's orders its positions already hold (TEAL-1150). A host that reads its
//! book from the store alone reserves the resting rows anew each pass, so it cannot tell whether what a row
//! shows filled is in the position yet, and counted those lots beside it until the order was done.
//!
//! Rows, fills and position frames arrive in any order, so a lot is credited only on proof:
//! - the leg's position moved since a known start as the fills seen on it would move it, never by more; or
//! - a complete positions read was asked for after the lot showed.
//!
//! **Safety direction: while it is unclear, a lot counts beside the position.** Counted twice, the stop sits too
//! near; left out, it sits past the max loss. The move proves how much landed, not which order's: orders that left
//! are credited first, then the resting ones that lose least, so what still counts is the worst it could be.
//! As in the reservation ledger, an order whose row and fills have not been heard can hide a like move: while one
//! may, `count_may_be_low` keeps the side's stop from moving farther. Time alone never ends that.
//!
//! **An out-of-date positions list settles nothing (TEAL-1099)**, however long it lasts and though it still reads
//! complete: a move on it may be a missed fill's. No count goes down and `count_may_be_low` holds every side until the
//! first current list, which proves what showed before it was asked for. An order gone from the rows until then may
//! have filled unheard, so its unfilled part counts on its last terms (`unlisted`). A row that reads cancelled is no
//! exception: a venue's answer to a cancel can mark it so without saying what filled.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use safe_cex_algos::AlgoStore;
use safe_cex_engine::Fill;
use safe_cex_engine::store::positions_cover;

use crate::attached_legs::fold_attached_legs;
use crate::cli_gate::{FillEventUnits, fill_event_units};
use crate::core::exposure::WORKING_ENTRY;
use crate::currency::native_position_size;
use crate::host::closed_trade::SidePosition;
use crate::port::{market_of, native_remaining_of, order_of, position_of};
use crate::reservations::{ReservationLeg, noise, signed_move, valid_price, worse_price};
use crate::types::{Market, Order, OrderSide, OrderStatus, PositionMode, PositionSide};

/// A move or a fill still unmatched this long after the leg last changed is matched to nothing later. This only ever
/// drops credit for a resting order's lots: they count until a read proves them.
const UNMATCHED_MS: f64 = 15_000.0;

/// TS: READ_BACKOFF_MS. The waits before the exchange is asked what it holds, and asked again.
const ASK_AFTER_MS: [f64; 6] = [1_500.0, 3_000.0, 6_000.0, 15_000.0, 30_000.0, 60_000.0];

/// A fill heard of an order whose row no longer shows it, not yet in the position.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeardLot {
    pub side: OrderSide,
    pub price: f64,
    pub native_size: f64,
}

#[derive(Clone, Debug)]
struct Seen {
    side: OrderSide,
    /// The worst price it is known to fill at.
    price: f64,
    /// Native size its row shows filled, and what its fill events add up to: either may be ahead.
    shown: f64,
    heard: f64,
    /// Each larger filled size and when it was first seen, so a read proves only what it can hold.
    since: Vec<(f64, f64)>,
    /// How much of it is no longer matched against moves, proven or not.
    matched: f64,
    /// How much of it the position is proven to hold.
    landed: f64,
    /// Credited against the move so far; proven, but reckoned anew on every change.
    credit: f64,
    resting: bool,
    /// Some of `heard` was sized by a stand-in price: a read settles it, and its row's own count replaces it.
    guessed: bool,
    /// When a row or a fill last named it: a row that drops out for a moment is still the same order.
    named_at: f64,
}

impl Seen {
    fn new(side: OrderSide, price: f64) -> Self {
        Seen {
            side,
            price,
            shown: 0.0,
            heard: 0.0,
            since: Vec::new(),
            matched: 0.0,
            landed: 0.0,
            credit: 0.0,
            resting: false,
            guessed: false,
            named_at: f64::NEG_INFINITY,
        }
    }

    fn filled(&self) -> f64 {
        self.shown.max(self.heard)
    }

    fn waiting(&self) -> f64 {
        (self.filled() - self.matched).max(0.0)
    }

    /// How much of it no longer counts beside the position: a resting row counts all but what is proven, and an
    /// order that left counts only what still waits for a move.
    fn settled(&self) -> f64 {
        let past = if self.resting {
            self.landed
        } else {
            self.matched
        };
        past + self.credit
    }

    fn note(&mut self, now: f64) {
        let filled = self.filled();
        if self.since.last().is_none_or(|(size, _)| filled > *size) {
            self.since.push((filled, now));
        }
    }
}

/// One growth of an order's filled size, and where the position stood when it showed (TS: HeardFill).
#[derive(Clone, Debug)]
struct Lot {
    order: String,
    /// Which way it moves the leg.
    sign: f64,
    /// It only takes from the position, so nothing it hides can leave a stop too far.
    closes: bool,
    from: f64,
    to: f64,
    at: f64,
    position: Option<f64>,
}

#[derive(Clone, Debug, Default)]
struct Leg {
    /// The position every matched lot is in; `None` until one is known.
    start: Option<f64>,
    position: Option<f64>,
    orders: BTreeMap<String, Seen>,
    /// When the position or a filled size last changed.
    changed_at: f64,
    /// In the order they showed, while any may still tell whether the count is low.
    lots: Vec<Lot>,
    /// Which way the count may be low, as the position's sign.
    low: Option<f64>,
    /// The leg showed a position while the count was low, so a flat one is a close.
    open: bool,
    /// The positions list went out of date since `start`, so the way from there to the next list proves nothing.
    /// It ends once a current list says what this leg holds: a row does, a missing one only on a list that
    /// covers its market (`AlgoStore::positions_complete_for`).
    gap: bool,
    /// The last list said what this leg holds.
    listed: bool,
    /// When a fill was last heard whose size its price would have told, and that had none (TEAL-1448). What the leg
    /// holds counts as unread until a positions read asked for after it.
    unsized_at: Option<f64>,
    /// Nothing sized one of them, so the exchange was asked at once.
    asked_at_once: bool,
    /// When the exchange's own answer about this leg was asked for: `observe` takes it in with the rows it brought.
    answered: Option<f64>,
}

impl Leg {
    fn scale(&self) -> f64 {
        let waiting: f64 = self.orders.values().map(Seen::waiting).sum();
        self.start.unwrap_or(0.0).abs() + self.position.unwrap_or(0.0).abs() + waiting
    }

    /// How much of a lot no longer counts beside the position.
    fn settled_of(&self, lot: &Lot) -> f64 {
        self.orders
            .get(&lot.order)
            .map_or(0.0, |seen| (seen.settled().min(lot.to) - lot.from).max(0.0))
    }

    /// How much stopped counting since any one lot showed that the position has not moved by since.
    fn unshown(&self, sign: f64, position: f64, tolerance: f64) -> f64 {
        let (mut settled, mut own, mut unshown) = (0.0, false, 0.0_f64);
        for lot in self.lots.iter().rev() {
            let size = self.settled_of(lot);
            if size <= tolerance {
                continue;
            }
            settled += size * lot.sign * sign;
            own |= lot.sign == sign && !lot.closes;
            if own {
                let moved = lot.position.map_or(0.0, |start| (position - start) * sign);
                unshown = unshown.max(settled - moved);
            }
        }
        if unshown > tolerance { unshown } else { 0.0 }
    }

    /// TS: judgeHeardTrade. Lots that stopped counting while the position did not move by them were matched to an
    /// earlier move, which may be an order's whose own fill is still to come.
    fn judge(&mut self) {
        // an unread position says nothing: what was known stays
        let Some(position) = self.position else {
            return;
        };
        let tolerance = noise(self.scale() + self.lots.iter().map(|lot| lot.to).sum::<f64>());
        let was_low = self.low.take().is_some();
        self.open |= position != 0.0;
        if position == 0.0 && self.open && was_low {
            self.drop_settled(tolerance);
        }
        for sign in [1.0, -1.0] {
            let unshown = self.unshown(sign, position, tolerance);
            if unshown == 0.0 {
                continue;
            }
            let last = self
                .lots
                .iter()
                .rposition(|lot| {
                    lot.sign == sign && !lot.closes && self.settled_of(lot) > tolerance
                })
                .unwrap_or(0);
            let shown_since: f64 = self.lots[last..]
                .iter()
                .filter(|lot| lot.sign == sign)
                .map(|lot| lot.to - lot.from - self.settled_of(lot))
                .sum();
            if shown_since >= unshown - tolerance {
                // the earlier move was that order's: its lots count in place of these
                self.drop_settled(tolerance);
            } else {
                self.low = Some(sign);
            }
        }
        if self.low.is_none() {
            self.open = false;
            if self
                .lots
                .iter()
                .all(|lot| lot.to - lot.from - self.settled_of(lot) <= tolerance)
            {
                self.lots.clear();
            }
        }
    }

    fn drop_settled(&mut self, tolerance: f64) {
        let mut lots = std::mem::take(&mut self.lots);
        lots.retain(|lot| lot.to - lot.from - self.settled_of(lot) > tolerance);
        self.lots = lots;
    }

    /// Everything seen so far is as proven as it will get by a move: match later moves from here.
    fn restart(&mut self) {
        self.judge();
        if self.low.is_none() {
            // what still counts may stop when its order leaves: only a move from here on would show it
            self.drop_settled(noise(self.scale()));
            for lot in &mut self.lots {
                lot.position = self.position;
            }
        }
        for seen in self.orders.values_mut() {
            seen.landed += seen.credit;
            seen.credit = 0.0;
            seen.matched = seen.filled();
        }
        self.start = self.position;
    }

    /// Credits the leg's move to the fills waiting on it. Fills the other way may not have landed, so they
    /// never add to what a move proves.
    fn credit(&mut self, leg: ReservationLeg) {
        for seen in self.orders.values_mut() {
            seen.credit = 0.0;
        }
        let (Some(start), Some(position)) = (self.start, self.position) else {
            return;
        };
        let moved = position - start;
        let tolerance = noise(self.scale());
        let side = if signed_move(leg, OrderSide::Buy, 1.0) * moved > 0.0 {
            OrderSide::Buy
        } else {
            OrderSide::Sell
        };
        let mut left = moved.abs();
        let mut waiting: Vec<&mut Seen> = self
            .orders
            .values_mut()
            .filter(|seen| seen.side == side && seen.waiting() > 0.0)
            .collect();
        waiting.sort_by(|a, b| {
            a.resting.cmp(&b.resting).then(match side {
                OrderSide::Buy => a.price.total_cmp(&b.price),
                OrderSide::Sell => b.price.total_cmp(&a.price),
            })
        });
        for seen in waiting {
            let size = seen.waiting();
            seen.credit = if size <= left + tolerance { size } else { left };
            left = (left - seen.credit).max(0.0);
        }
        // the whole move and every fill explain each other: start over from here
        if left <= tolerance
            && self
                .orders
                .values()
                .all(|seen| seen.waiting() - seen.credit <= tolerance)
        {
            self.restart();
        }
    }

    /// A complete positions read asked for at `asked` holds every lot seen by then. A credit is dropped first: it
    /// proves an amount, not an order, and could stand beside the same lots read under another.
    fn read(&mut self, asked: f64) {
        self.unsized_at = self.unsized_at.filter(|at| *at > asked);
        self.asked_at_once &= self.unsized_at.is_some();
        for seen in self.orders.values_mut() {
            let held = seen
                .since
                .iter()
                .filter(|(_, at)| *at <= asked)
                .fold(0.0, |most: f64, (size, _)| most.max(*size));
            seen.credit = 0.0;
            seen.landed = seen.landed.max(held);
            seen.matched = seen.matched.max(held);
            if self.unsized_at.is_none() && std::mem::take(&mut seen.guessed) && seen.shown > 0.0 {
                seen.heard = seen.heard.min(seen.shown);
                seen.landed = seen.landed.min(seen.shown);
                seen.matched = seen.matched.min(seen.shown);
                seen.since.retain(|(size, _)| *size <= seen.shown);
            }
        }
        self.lots.retain(|lot| lot.at > asked);
        self.start = self.position;
    }
}

/// An opening order as its row last showed it resting, its whole size in native units: not a number where the row's
/// remaining could not be read.
#[derive(Clone, Debug)]
struct Rested {
    order: Rc<Order>,
    native_size: f64,
    /// The most of it known filled: kept here, since its leg forgets an order once the position holds its fills.
    filled: f64,
}

/// The account's filled lots and the positions they land in. Feed it every store change.
#[derive(Clone, Debug, Default)]
pub struct LandedFills {
    legs: BTreeMap<(String, LegKey), Leg>,
    /// The opening rows resting now, and those that left since the positions list went out of date, by symbol and id.
    resting: BTreeMap<(String, String), Rested>,
    unlisted: BTreeMap<(String, String), Rested>,
    /// The last positions seen were current, and complete but for `except`: a leg they cover was flat if absent.
    complete: bool,
    except: Vec<Box<str>>,
    out_of_date: bool,
    /// Since when the lists have been current; None while they are not.
    current_since: Option<f64>,
    asked: Option<f64>,
    /// When to ask the exchange what it holds, and how often it was asked, while a count may be low.
    ask: Option<(f64, usize)>,
}

/// `ReservationLeg`, ordered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum LegKey {
    Net,
    Long,
    Short,
}

impl LegKey {
    fn leg(self) -> ReservationLeg {
        match self {
            LegKey::Net => ReservationLeg::Net,
            LegKey::Long => ReservationLeg::Long,
            LegKey::Short => ReservationLeg::Short,
        }
    }

    /// The leg an order on `side` moves.
    fn of(hedged: bool, side: OrderSide, closes: bool) -> Self {
        match (hedged, (side == OrderSide::Buy) != closes) {
            (false, _) => LegKey::Net,
            (true, true) => LegKey::Long,
            (true, false) => LegKey::Short,
        }
    }
}

/// The leg an opening order on `side` fills into; None while the symbol has none.
fn own_leg<'a>(
    legs: &'a BTreeMap<(String, LegKey), Leg>,
    symbol: &str,
    side: OrderSide,
) -> Option<&'a Leg> {
    [true, false]
        .into_iter()
        .find_map(|hedged| legs.get(&(symbol.to_owned(), LegKey::of(hedged, side, false))))
}

struct Row {
    order: Rc<Order>,
    native_filled: Option<f64>,
}

/// TS: FillNativeSize.
#[derive(Clone, Copy, Debug, PartialEq)]
enum FillSize {
    Exact(f64),
    /// By a stand-in for the price the fill does not state.
    Guess(f64),
    /// It filled, and nothing says how much.
    Unknown,
}

/// TS: fillNativeSize. `None` where the venue's event is unverified. A fill in coins on an inverse market takes a
/// price to size: its own, else the first of `known`, which prices nothing else.
fn fill_native_size(
    venue: &str,
    market: &Market,
    fill: &Fill,
    known: &[Option<f64>],
) -> Option<FillSize> {
    let units = fill_event_units(venue)?;
    if !(fill.amount.is_finite() && fill.amount > 0.0) {
        return None;
    }
    let contract = market
        .contract_size
        .filter(|size| *size > 0.0)
        .unwrap_or(1.0);
    let own = valid_price(Some(fill.price)).then_some(fill.price);
    Some(match units {
        FillEventUnits::Native => FillSize::Exact(fill.amount),
        FillEventUnits::Base if market.is_inverse != Some(true) => {
            FillSize::Exact(fill.amount / contract)
        }
        FillEventUnits::Base => {
            let size = |price: f64| fill.amount * price / contract;
            let stand_in = known.iter().flatten().find(|p| valid_price(Some(**p)));
            match (own, stand_in) {
                (Some(price), _) => FillSize::Exact(size(price)),
                (None, Some(price)) => FillSize::Guess(size(*price)),
                (None, None) => FillSize::Unknown,
            }
        }
    })
}

impl LandedFills {
    /// Takes in the store as it is now and the fills heard since the last call. True when what is proven changed.
    pub fn observe(&mut self, store: &AlgoStore, fills: &[Fill], now: f64) -> bool {
        let before = self.proven();
        let loaded = store.loaded.unwrap_or_default();
        let stale = loaded.positions_stale;
        let covered =
            |symbol: &str| loaded.positions && !stale && store.positions_complete_for(symbol);
        #[cfg(not(target_arch = "wasm32"))]
        let requested_at = store.positions_requested_at;
        // the wasm hosts' projected store dates no read: there the host hands in the exchange's answer (`note_read`)
        #[cfg(target_arch = "wasm32")]
        let requested_at: Option<f64> = None;
        let asked = requested_at.filter(|at| self.asked != Some(*at));
        let mut symbols: BTreeSet<&str> = store.positions.iter().map(|p| &*p.symbol).collect();
        symbols.extend(
            store
                .orders
                .iter()
                .filter(|o| o.filled > 0.0)
                .map(|o| &*o.symbol),
        );
        symbols.extend(fills.iter().map(|fill| &*fill.symbol));
        let tracked: Vec<String> = self.legs.keys().map(|(symbol, _)| symbol.clone()).collect();
        symbols.extend(tracked.iter().map(String::as_str));
        for leg in self.legs.values_mut() {
            leg.listed = false;
        }
        for symbol in symbols {
            if let Some(listed) = store.markets.get(symbol) {
                let market = market_of(listed, false);
                self.observe_symbol(store, symbol, &market, fills, now);
            }
        }
        self.note_unlisted(store, stale || !loaded.positions);
        for ((_, key), leg) in &mut self.legs {
            leg.gap |= stale;
            if stale || leg.position.is_none() || (leg.gap && !leg.listed) {
                continue;
            }
            if std::mem::take(&mut leg.gap) {
                leg.start = None;
                leg.changed_at = now;
                if let Some(asked) = asked {
                    leg.read(asked);
                }
            }
            if leg.start.is_none() {
                leg.restart();
            }
            leg.credit(key.leg());
            for asked in [asked, leg.answered.take()].into_iter().flatten() {
                leg.read(asked);
                leg.credit(key.leg());
            }
            if now - leg.changed_at > UNMATCHED_MS {
                leg.restart();
            }
            leg.judge();
            let Leg { orders, lots, .. } = leg;
            orders.retain(|id, seen| {
                seen.waiting() > 0.0
                    || now - seen.named_at <= UNMATCHED_MS
                    || lots.iter().any(|lot| lot.order == *id)
            });
        }
        let current = loaded.positions && !stale;
        if current {
            let legs = &self.legs;
            self.unlisted.retain(|(symbol, _), gone| {
                match own_leg(legs, symbol, gone.order.side) {
                    Some(leg) => leg.gap || leg.position.is_none(),
                    None => !covered(symbol),
                }
            });
            self.current_since.get_or_insert(now);
        } else {
            self.current_since = None;
        }
        // a leg with a fill of unknown size is asked for in any case; else
        // flat, there is no stop to hold and nothing worth asking for; a current list that leaves out what a gap hid
        // may never say more by itself
        let asks = |leg: &Leg| {
            leg.unsized_at.is_some()
                || (leg.low.is_some() || (current && leg.gap))
                    && leg.position.is_some_and(|at| at != 0.0)
        };
        if !self.legs.values().any(asks) && (!current || self.unlisted.is_empty()) {
            self.ask = None;
        } else if self.ask.is_none() {
            self.ask = Some((now + ASK_AFTER_MS[0], 0));
        }
        self.out_of_date = stale;
        self.legs.retain(|(symbol, _), leg| {
            !(covered(symbol)
                && leg.position == Some(0.0)
                && leg.start == Some(0.0)
                && leg.orders.is_empty()
                && leg.lots.is_empty()
                && leg.unsized_at.is_none())
        });
        if loaded.positions {
            self.complete = loaded.positions_complete && !stale;
            self.except.clear();
            if !stale {
                self.except.extend_from_slice(store.positions_except());
            }
        }
        if asked.is_some() && !stale {
            self.asked = asked;
        }
        before != self.proven()
    }

    /// Keeps what left the rows while the positions are out of date. A row under the same client id is the same order,
    /// amended: it speaks for itself.
    fn note_unlisted(&mut self, store: &AlgoStore, out_of_date: bool) {
        let mut rows: BTreeMap<&str, Vec<&safe_cex_engine::model::Order>> = BTreeMap::new();
        for row in &store.orders {
            rows.entry(&row.symbol).or_default().push(row);
        }
        let mut resting = BTreeMap::new();
        for (symbol, rows) in rows {
            let remaining = native_remaining_of(&rows);
            let rows: Vec<_> = rows.iter().map(|row| Rc::new(order_of(row))).collect();
            for order in fold_attached_legs(&rows) {
                // a row still being created has no id of the exchange's yet
                let opens = WORKING_ENTRY.contains(&order.status)
                    && order.status != OrderStatus::Creating
                    && !order.reduce_only
                    && order.close != Some(true);
                let left = remaining(&order);
                if !opens || left == 0.0 {
                    continue;
                }
                let key = (symbol.to_owned(), order.id.clone());
                if !(left.is_finite() && left > 0.0) {
                    let row = Rested {
                        order,
                        native_size: f64::NAN,
                        filled: 0.0,
                    };
                    resting.insert(key, row);
                    continue;
                }
                let filled = if order.remaining > 0.0 && order.filled > 0.0 {
                    left * order.filled / order.remaining
                } else {
                    0.0
                };
                let native_size = left + if filled.is_finite() { filled } else { 0.0 };
                let filled = native_size - left;
                resting.insert(
                    key,
                    Rested {
                        order,
                        native_size,
                        filled,
                    },
                );
            }
        }
        let before = std::mem::replace(&mut self.resting, resting);
        if out_of_date {
            self.unlisted.extend(before);
        }
        let resting = &self.resting;
        self.unlisted.retain(|key, gone| {
            !resting.contains_key(key)
                && !resting.iter().any(|((symbol, _), row)| {
                    *symbol == key.0
                        && gone.order.client_order_id.is_some()
                        && row.order.client_order_id == gone.order.client_order_id
                })
        });
        for ((symbol, id), gone) in &mut self.unlisted {
            for ((of, _), leg) in &self.legs {
                if let Some(seen) = leg.orders.get(id).filter(|_| of == symbol) {
                    gone.filled = gone.filled.max(seen.filled());
                }
            }
        }
    }

    /// The opening orders that left the rows while the positions are out of date, as rows of what is not known to have
    /// filled: any of it may have, unheard. What did fill counts through `heard_lots`. One whose size could not be read
    /// has a remaining that is not a number, and refuses what its row did (TEAL-1304).
    pub(crate) fn unlisted(&self, symbol: &str) -> Vec<Rc<Order>> {
        self.unlisted
            .iter()
            .filter(|((of, _), _)| of == symbol)
            .filter_map(|(_, gone)| {
                let left = gone.native_size - gone.filled;
                (left.is_nan() || left > noise(gone.native_size)).then(|| {
                    Rc::new(Order {
                        status: OrderStatus::Open,
                        amount: left,
                        filled: 0.0,
                        remaining: left,
                        ..(*gone.order).clone()
                    })
                })
            })
            .collect()
    }

    /// The exchange's own answer to a positions read sent at `asked_at` (`take_ask`): a side it shows flat is proven so
    /// where the list leaves it out. One sent before the lists were current again may be older than what they hid.
    /// Call `observe` after it.
    pub fn note_read(
        &mut self,
        asked_at: f64,
        answer: &dyn Fn(&str, PositionSide) -> SidePosition,
    ) {
        if self.current_since.is_none_or(|since| asked_at < since) {
            return;
        }
        let flat = |symbol: &str, sides: &[PositionSide]| {
            sides
                .iter()
                .all(|side| answer(symbol, *side) == SidePosition::Flat)
        };
        let both = [PositionSide::Long, PositionSide::Short];
        for ((symbol, key), leg) in &mut self.legs {
            let sides = match key {
                LegKey::Net => &both[..],
                LegKey::Long => &both[..1],
                LegKey::Short => &both[1..],
            };
            let listed = |side: &PositionSide| answer(symbol, *side) != SidePosition::Unlisted;
            if leg.unsized_at.is_some_and(|at| at <= asked_at) && sides.iter().all(listed) {
                leg.answered = Some(asked_at);
            }
            if leg.gap && flat(symbol, sides) {
                leg.gap = false;
                leg.position = Some(0.0);
                leg.changed_at = asked_at;
                leg.read(asked_at);
            }
        }
        let legs = &self.legs;
        self.unlisted.retain(|(symbol, _), gone| {
            own_leg(legs, symbol, gone.order.side).is_some() || !flat(symbol, &both)
        });
    }

    /// Whether the positions list last seen was out of date. A gap no `observe` saw is taken for a move
    /// ([`Self::list_moved`]).
    pub fn out_of_date(&self) -> bool {
        self.out_of_date
    }

    /// Whether what the positions list proves differs from the last look: it went out of date or came back, or covers
    /// other markets. That can happen with no row changed: call `observe` then too.
    pub fn list_moved(&self, store: &AlgoStore) -> bool {
        let loaded = store.loaded.unwrap_or_default();
        let current = loaded.positions && !loaded.positions_stale;
        loaded.positions_stale != self.out_of_date
            || current
                && (loaded.positions_complete != self.complete
                    || store.positions_except() != self.except)
    }

    /// The private feed was down: fills may have been missed, so moves prove nothing about what shows now.
    pub fn missed_fills(&mut self) {
        for leg in self.legs.values_mut() {
            leg.start = None;
        }
        self.complete = false;
        self.except.clear();
    }

    fn observe_symbol(
        &mut self,
        store: &AlgoStore,
        symbol: &str,
        market: &Market,
        fills: &[Fill],
        now: f64,
    ) {
        let positions: Vec<_> = store
            .positions
            .iter()
            .filter(|p| p.symbol == symbol)
            .map(|p| position_of(p, None))
            .collect();
        let had_leg = |key| self.legs.contains_key(&(symbol.to_owned(), key));
        // a flat account's rows do not say its mode: keep the one its legs were last seen in
        let hedged = positions
            .iter()
            .any(|p| p.position_mode == Some(PositionMode::Hedged))
            || (positions.is_empty() && (had_leg(LegKey::Long) || had_leg(LegKey::Short)));
        self.follow_mode(symbol, hedged);

        let loaded = store.loaded.unwrap_or_default();
        let size_of = |side| {
            if !loaded.positions {
                return None;
            }
            let mut rows = positions.iter().filter(|p| p.side == side).peekable();
            // a missing row is flat only on a current list that covers the market
            if rows.peek().is_none()
                && (loaded.positions_stale || !store.positions_complete_for(symbol))
                && (hedged || positions.is_empty())
            {
                return None;
            }
            rows.try_fold(0.0, |sum, p| {
                if p.contracts == 0.0 {
                    return Some(sum);
                }
                native_position_size(p, market).map(|size| sum + size)
            })
        };
        let (long, short) = (size_of(PositionSide::Long), size_of(PositionSide::Short));
        let sizes: &[(LegKey, Option<f64>)] = if hedged {
            &[(LegKey::Long, long), (LegKey::Short, short)]
        } else {
            &[(
                LegKey::Net,
                long.zip(short).map(|(long, short)| long - short),
            )]
        };
        for (key, position) in sizes {
            let listed = store.markets.get(symbol);
            let was_flat = positions_cover(self.complete, &self.except, listed);
            let leg = self
                .legs
                .entry((symbol.to_owned(), *key))
                .or_insert_with(|| Leg {
                    start: was_flat.then_some(0.0),
                    changed_at: now,
                    ..Leg::default()
                });
            leg.listed = position.is_some();
            if position.is_some() && leg.position != *position {
                leg.position = *position;
                leg.changed_at = now;
            }
        }

        let engine_rows: Vec<_> = store.orders.iter().filter(|o| o.symbol == symbol).collect();
        let remaining = native_remaining_of(&engine_rows);
        let rows: Vec<Row> = engine_rows
            .iter()
            .map(|row| {
                let order = Rc::new(order_of(row));
                // native units scale with the row's own, as `reserve_resting_entries` converts them
                let native_filled = (order.remaining > 0.0 && order.filled > 0.0)
                    .then(|| remaining(&order) * order.filled / order.remaining)
                    .filter(|size| size.is_finite());
                Row {
                    order,
                    native_filled,
                }
            })
            .collect();
        for ((of, _), leg) in &mut self.legs {
            if of == symbol {
                for (id, seen) in &mut leg.orders {
                    let rests = rows.iter().any(|row| {
                        row.order.id == *id && WORKING_ENTRY.contains(&row.order.status)
                    });
                    if loaded.positions_stale && seen.resting && !rests {
                        // it leaves with what it filled still counting: only a current list may end that
                        seen.matched = seen.matched.min(seen.landed);
                    }
                    seen.resting = rests;
                }
            }
        }
        for row in rows.iter().filter(|row| row.native_filled.is_some()) {
            let order = &row.order;
            let closes = order.reduce_only || order.close == Some(true);
            let key = LegKey::of(hedged, order.side, closes);
            self.see(
                symbol,
                key,
                &order.id,
                order.side,
                order.price,
                now,
                |seen| {
                    seen.shown = seen.shown.max(row.native_filled.unwrap_or(0.0));
                    seen.resting = WORKING_ENTRY.contains(&order.status);
                },
            );
        }
        for fill in fills.iter().filter(|fill| fill.symbol == symbol) {
            let row = rows.iter().find(|row| row.order.id == fill.order_id);
            let left = (self.resting).get(&(symbol.to_owned(), fill.order_id.clone()));
            let ticker = store.tickers.get(symbol);
            let known = [
                row.map(|row| row.order.price),
                left.map(|left| left.order.price),
                ticker.map(|ticker| ticker.mark),
                ticker.map(|ticker| ticker.last),
            ];
            let Some(size) = fill_native_size(&store.venue, market, fill, &known) else {
                continue;
            };
            let side = match fill.side {
                safe_cex_engine::model::OrderSide::Buy => OrderSide::Buy,
                safe_cex_engine::model::OrderSide::Sell => OrderSide::Sell,
            };
            let closes =
                row.is_some_and(|row| row.order.reduce_only || row.order.close == Some(true));
            let key = LegKey::of(hedged, side, closes);
            let guessed = !matches!(size, FillSize::Exact(_));
            if guessed && let Some(leg) = self.legs.get_mut(&(symbol.to_owned(), key)) {
                leg.unsized_at = Some(now);
                if size == FillSize::Unknown && !std::mem::replace(&mut leg.asked_at_once, true) {
                    // nothing counts for it: asked at once whatever an earlier read waits for, but once for several
                    self.ask = Some((now, 0));
                }
            }
            let (FillSize::Exact(size) | FillSize::Guess(size)) = size else {
                continue;
            };
            self.see(symbol, key, &fill.order_id, side, fill.price, now, |seen| {
                seen.heard += size;
                seen.guessed |= guessed;
                seen.resting = row.is_some_and(|row| WORKING_ENTRY.contains(&row.order.status));
            });
        }
    }

    #[allow(clippy::too_many_arguments)] // one order's facts
    fn see(
        &mut self,
        symbol: &str,
        key: LegKey,
        id: &str,
        side: OrderSide,
        price: f64,
        now: f64,
        update: impl FnOnce(&mut Seen),
    ) {
        let Some(leg) = self.legs.get_mut(&(symbol.to_owned(), key)) else {
            return;
        };
        let seen = leg
            .orders
            .entry(id.to_owned())
            .or_insert_with(|| Seen::new(side, price));
        if valid_price(Some(price)) {
            // 0 is a fill whose price is not known, so any price replaces it.
            seen.price = match valid_price(Some(seen.price)) {
                true => worse_price(side, seen.price, price),
                false => price,
            };
        }
        seen.named_at = now;
        let filled = seen.filled();
        update(seen);
        if seen.filled() > filled {
            seen.note(now);
            let sign = signed_move(key.leg(), side, 1.0);
            let size = seen.filled() - filled;
            // no row need say so: a stop's is gone once it fires
            let closes = leg
                .start
                .is_some_and(|start| start * sign < 0.0 && size <= start.abs() + noise(start));
            leg.lots.push(Lot {
                order: id.to_owned(),
                sign,
                closes,
                from: filled,
                to: seen.filled(),
                at: now,
                position: leg.position,
            });
            leg.changed_at = now;
        }
    }

    /// The first hedge row names the mode a flat account did not show: its orders move their own legs.
    fn follow_mode(&mut self, symbol: &str, hedged: bool) {
        let stale: &[LegKey] = if hedged {
            &[LegKey::Net]
        } else {
            &[LegKey::Long, LegKey::Short]
        };
        for key in stale {
            let Some(old) = self.legs.remove(&(symbol.to_owned(), *key)) else {
                continue;
            };
            // only a flat start carries over: nothing says which leg a held net position was
            let start = old.start.filter(|start| *start == 0.0);
            for (id, seen) in old.orders {
                let key = LegKey::of(hedged, seen.side, false);
                let leg = self
                    .legs
                    .entry((symbol.to_owned(), key))
                    .or_insert_with(|| Leg {
                        start,
                        changed_at: old.changed_at,
                        gap: old.gap,
                        unsized_at: old.unsized_at,
                        asked_at_once: old.asked_at_once,
                        ..Leg::default()
                    });
                leg.lots
                    .extend(old.lots.iter().filter(|lot| lot.order == id).cloned());
                leg.orders.insert(id, seen);
            }
        }
    }

    /// TS: countMayBeLow. The side's count may leave out an order the exchange holds: its stop may move nearer,
    /// never farther. So it is on every side while the positions list is out of date: an order gone from the rows may
    /// have filled unheard. A leg that heard a fill of unknown size is no better known until it is read.
    pub fn count_may_be_low(&self, symbol: &str, side: PositionSide) -> bool {
        let long = side == PositionSide::Long;
        self.legs.iter().any(|((of, key), leg)| {
            let unread = leg.gap || leg.unsized_at.is_some();
            of == symbol
                && match key {
                    LegKey::Net => unread || leg.low == Some(if long { 1.0 } else { -1.0 }),
                    LegKey::Long => long && (unread || leg.low == Some(1.0)),
                    LegKey::Short => !long && (unread || leg.low == Some(1.0)),
                }
        })
    }

    /// When the exchange is next to be asked what it holds; None while no count may be low.
    pub fn ask_due(&self) -> Option<f64> {
        self.ask.map(|(at, _)| at)
    }

    /// Whether to ask now. The answer comes back through `observe`, as the store's next dated read.
    pub fn take_ask(&mut self, now: f64) -> bool {
        match &mut self.ask {
            Some((at, asked)) if now >= *at => {
                *asked += 1;
                *at = now + ASK_AFTER_MS[(*asked).min(ASK_AFTER_MS.len() - 1)];
                true
            }
            _ => false,
        }
    }

    /// How much of an order's filled size, in native units, the position is proven to hold.
    pub fn landed(&self, order_id: &str) -> f64 {
        self.legs
            .values()
            .filter_map(|leg| leg.orders.get(order_id))
            .map(|seen| seen.landed + seen.credit)
            .sum()
    }

    /// Fills of orders no longer resting that a held position does not show yet, on the side they add to. Flat,
    /// there is nothing to protect until the position shows.
    pub fn heard_lots(&self, symbol: &str) -> Vec<HeardLot> {
        self.legs
            .iter()
            .filter(|((of, _), _)| of == symbol)
            .flat_map(|((_, key), leg)| {
                let held = leg.position.unwrap_or(0.0);
                let tolerance = noise(leg.scale());
                leg.orders.values().filter_map(move |seen| {
                    let size = seen.waiting() - seen.credit;
                    let adds = signed_move(key.leg(), seen.side, 1.0) * held > 0.0;
                    (!seen.resting && adds && size > tolerance).then_some(HeardLot {
                        side: seen.side,
                        price: seen.price,
                        native_size: size,
                    })
                })
            })
            .collect()
    }

    #[allow(clippy::type_complexity)] // compared, never read
    fn proven(&self) -> (usize, Vec<(bool, Option<f64>, Vec<(String, f64, f64)>)>) {
        let legs = self
            .legs
            .values()
            .map(|leg| {
                let orders = leg
                    .orders
                    .iter()
                    .map(|(id, seen)| (id.clone(), seen.landed + seen.credit, seen.waiting()));
                (
                    leg.gap || leg.unsized_at.is_some(),
                    leg.low,
                    orders.collect(),
                )
            })
            .collect();
        (self.unlisted.len(), legs)
    }
}

#[cfg(test)]
#[path = "landed_fills_tests.rs"]
mod tests;
