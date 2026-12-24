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
//! As in the reservation ledger, an order whose row and fills have not been heard can hide a like move.

use std::collections::{BTreeMap, BTreeSet};

use safe_cex_algos::AlgoStore;
use safe_cex_engine::Fill;

use crate::cli_gate::{FillEventUnits, fill_event_units};
use crate::core::exposure::WORKING_ENTRY;
use crate::currency::native_position_size;
use crate::port::{market_of, native_remaining_of, order_of, position_of};
use crate::reservations::{ReservationLeg, noise, signed_move, valid_price, worse_price};
use crate::types::{Market, Order, OrderSide, PositionMode, PositionSide};

/// A move or a fill still unmatched this long after the leg last changed is matched to nothing later. This only ever
/// drops credit for a resting order's lots: they count until a read proves them.
const UNMATCHED_MS: f64 = 15_000.0;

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
            named_at: f64::NEG_INFINITY,
        }
    }

    fn filled(&self) -> f64 {
        self.shown.max(self.heard)
    }

    fn waiting(&self) -> f64 {
        (self.filled() - self.matched).max(0.0)
    }

    fn note(&mut self, now: f64) {
        let filled = self.filled();
        if self.since.last().is_none_or(|(size, _)| filled > *size) {
            self.since.push((filled, now));
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Leg {
    /// The position every matched lot is in; `None` until one is known.
    start: Option<f64>,
    position: Option<f64>,
    orders: BTreeMap<String, Seen>,
    /// When the position or a filled size last changed.
    changed_at: f64,
}

impl Leg {
    fn scale(&self) -> f64 {
        let waiting: f64 = self.orders.values().map(Seen::waiting).sum();
        self.start.unwrap_or(0.0).abs() + self.position.unwrap_or(0.0).abs() + waiting
    }

    /// Everything seen so far is as proven as it will get by a move: match later moves from here.
    fn restart(&mut self) {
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
        for seen in self.orders.values_mut() {
            let held = seen
                .since
                .iter()
                .filter(|(_, at)| *at <= asked)
                .fold(0.0, |most: f64, (size, _)| most.max(*size));
            seen.credit = 0.0;
            seen.landed = seen.landed.max(held);
            seen.matched = seen.matched.max(held);
        }
        self.start = self.position;
    }
}

/// The account's filled lots and the positions they land in. Feed it every store change.
#[derive(Clone, Debug, Default)]
pub struct LandedFills {
    legs: BTreeMap<(String, LegKey), Leg>,
    /// The last positions seen were complete: a leg absent from them was flat.
    complete: bool,
    asked: Option<f64>,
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

struct Row {
    order: std::rc::Rc<Order>,
    native_filled: Option<f64>,
}

/// TS: the CLI ledger's `noteCliFill`. A fill's native size; `None` where the venue's event is unverified.
fn native_fill(venue: &str, market: &Market, fill: &Fill) -> Option<f64> {
    let contract = market
        .contract_size
        .filter(|size| *size > 0.0)
        .unwrap_or(1.0);
    let size = match fill_event_units(venue)? {
        FillEventUnits::Native => fill.amount,
        FillEventUnits::Base if market.is_inverse == Some(true) => {
            fill.amount * fill.price / contract
        }
        FillEventUnits::Base => fill.amount / contract,
    };
    (size.is_finite() && size > 0.0).then_some(size)
}

impl LandedFills {
    /// Takes in the store as it is now and the fills heard since the last call. True when what is proven changed.
    pub fn observe(&mut self, store: &AlgoStore, fills: &[Fill], now: f64) -> bool {
        let before = self.proven();
        let loaded = store.loaded.unwrap_or_default();
        let complete = loaded.positions && loaded.positions_complete;
        let asked = store
            .positions_requested_at
            .filter(|at| self.asked != Some(*at));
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
        for symbol in symbols {
            if let Some(listed) = store.markets.get(symbol) {
                let market = market_of(listed, false);
                self.observe_symbol(store, symbol, &market, fills, now);
            }
        }
        for ((_, key), leg) in &mut self.legs {
            if leg.position.is_none() {
                continue;
            }
            if leg.start.is_none() {
                leg.restart();
            }
            leg.credit(key.leg());
            if let Some(asked) = asked {
                leg.read(asked);
                leg.credit(key.leg());
            }
            if now - leg.changed_at > UNMATCHED_MS {
                leg.restart();
            }
            leg.orders
                .retain(|_, seen| seen.waiting() > 0.0 || now - seen.named_at <= UNMATCHED_MS);
        }
        self.legs.retain(|_, leg| {
            !(complete
                && leg.position == Some(0.0)
                && leg.start == Some(0.0)
                && leg.orders.is_empty())
        });
        if loaded.positions {
            self.complete = complete;
        }
        if asked.is_some() {
            self.asked = asked;
        }
        before != self.proven()
    }

    /// The private feed was down: fills may have been missed, so moves prove nothing about what shows now.
    pub fn missed_fills(&mut self) {
        for leg in self.legs.values_mut() {
            leg.start = None;
        }
        self.complete = false;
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
            // a missing row is flat only on a complete list
            if rows.peek().is_none()
                && !loaded.positions_complete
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
            let was_flat = self.complete;
            let leg = self
                .legs
                .entry((symbol.to_owned(), *key))
                .or_insert_with(|| Leg {
                    start: was_flat.then_some(0.0),
                    changed_at: now,
                    ..Leg::default()
                });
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
                let order = std::rc::Rc::new(order_of(row));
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
                    seen.resting = rows.iter().any(|row| {
                        row.order.id == *id && WORKING_ENTRY.contains(&row.order.status)
                    });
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
            let Some(size) = native_fill(&store.venue, market, fill) else {
                continue;
            };
            let row = rows.iter().find(|row| row.order.id == fill.order_id);
            let side = match fill.side {
                safe_cex_engine::model::OrderSide::Buy => OrderSide::Buy,
                safe_cex_engine::model::OrderSide::Sell => OrderSide::Sell,
            };
            let closes =
                row.is_some_and(|row| row.order.reduce_only || row.order.close == Some(true));
            let key = LegKey::of(hedged, side, closes);
            self.see(symbol, key, &fill.order_id, side, fill.price, now, |seen| {
                seen.heard += size;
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
            seen.price = worse_price(side, seen.price, price);
        }
        seen.named_at = now;
        let filled = seen.filled();
        update(seen);
        if seen.filled() > filled {
            seen.note(now);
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
                        ..Leg::default()
                    });
                leg.orders.insert(id, seen);
            }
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

    fn proven(&self) -> Vec<(String, f64, f64)> {
        self.legs
            .values()
            .flat_map(|leg| &leg.orders)
            .map(|(id, seen)| (id.clone(), seen.landed + seen.credit, seen.waiting()))
            .collect()
    }
}

#[cfg(test)]
#[path = "landed_fills_tests.rs"]
mod tests;
