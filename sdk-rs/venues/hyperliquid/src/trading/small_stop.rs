//! TEAL-1298: Hyperliquid accepts a stop or take profit worth under $10 and refuses it only when
//! it fires, unless it closes the whole position (live 2026-12-27).
use super::*;
use safe_cex_engine::Store;

/// The client ID namespace of Auto SL's own stops: `AUTO_STOP_CLOID_PREFIX` in enforced-risk.
const AUTO_STOP_PREFIX: &str = "0x74736173";

pub(super) struct SmallStop {
    kind: OrderType,
    worth: f64,
    /// False when the position list is unknown or out of date.
    is_part: bool,
}

impl SmallStop {
    pub(super) fn refusal(&self, after: &str) -> String {
        if !self.is_part {
            return format!(
                "Your position list is out of date, and this {} is worth ${:.2}. Hyperliquid refuses one under ${MIN_ORDER_VALUE} unless it closes the whole position, so {after}. Try again in a moment.",
                stop_word(self.kind),
                (self.worth * 100.).floor() / 100.
            );
        }
        format!(
            "Hyperliquid needs a {} that closes part of a position to be worth at least ${MIN_ORDER_VALUE} at its trigger price. This one is worth ${:.2}, so {after}. Make it larger, or have it close the whole position.",
            stop_word(self.kind),
            (self.worth * 100.).floor() / 100.
        )
    }
}

/// What a fired trigger was: one that is not reduce-only opens a position.
pub(crate) fn trigger_word(kind: OrderType, reduce_only: bool) -> &'static str {
    match (kind, reduce_only) {
        (OrderType::TakeProfit, false) => "take profit entry",
        (_, false) => "stop entry",
        _ => stop_word(kind),
    }
}

/// Hyperliquid's documented reasons for refusing an order as it fires, in plain words.
pub(crate) fn refusal_words(status: &str) -> &'static str {
    match status {
        "perpMarginRejected" => "there was not enough margin",
        "insufficientSpotBalanceRejected" => "there was not enough balance",
        "perpMaxPositionRejected" => "it would pass your maximum position",
        "oracleRejected" => "its price was too far from the oracle price",
        "tickRejected" => "its price does not fit the market’s price step",
        "badTriggerPxRejected" => "its trigger price was not valid",
        "iocCancelRejected" | "marketOrderNoLiquidityRejected" => {
            "nobody was offering a price it could take"
        }
        "positionIncreaseAtOpenInterestCapRejected"
        | "positionFlipAtOpenInterestCapRejected"
        | "tooAggressiveAtOpenInterestCapRejected"
        | "openInterestIncreaseRejected" => "the market is at its open interest limit",
        _ => "it gave no reason",
    }
}

pub(crate) fn stop_word(kind: OrderType) -> &'static str {
    if kind == OrderType::TakeProfit {
        "take profit"
    } else {
        "stop loss"
    }
}

/// Why a stop or take profit whose size rounds to nothing is not sent. Hyperliquid takes a size
/// of 0 as the whole position (live 2026-12-30), which only an order without a size asks for.
pub(super) fn no_size(store: &Store, order: &PlaceOrderOpts) -> Option<String> {
    let step = store.market(&order.symbol)?.precision.amount;
    (matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
        && order.amount != 0.
        && num::adjust(order.amount, step) == 0.)
        .then(|| {
            format!(
                "The size of this {} is too small for {}: the smallest step is {}. Nothing was sent.",
                stop_word(order.kind),
                order.symbol,
                num::format(step)
            )
        })
}

/// Takes the size away from the stops of `orders` that close the whole position, which is how
/// Hyperliquid is told. Decided once, when the command arrives.
pub(super) fn mark_whole(store: &Store, orders: &mut [PlaceOrderOpts]) {
    for index in 0..orders.len() {
        let order = &orders[index];
        let Some(market) = store.market(&order.symbol) else {
            continue;
        };
        if market.is_spot == Some(true)
            || !matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
            || order.reduce_only != Some(true)
            || order.amount <= 0.
        {
            continue;
        }
        let step = market.precision.amount;
        // With no position seen, only a trusted list says that the entry is all of it.
        if !holds_closable(store, order, step) && !is_known(store) {
            continue;
        }
        let whole = closable(store, orders, &order.symbol, order.side, step);
        if closes_whole(order, num::adjust(order.amount, step), whole) {
            orders[index].amount = 0.;
        }
    }
}

/// The one test of "whole", for the check and for the wire. A stop scoped to its order keeps its
/// size, so it is never whole; an entry's own legs keep theirs whatever its scope.
fn closes_whole(order: &PlaceOrderOpts, size: f64, closable: f64) -> bool {
    let is_scoped = matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
        && order.attached_stop_scope == Some(AttachedStopScope::Order);
    !is_scoped && closable > 0. && size >= closable * (1. - 1e-9)
}

fn is_known(store: &Store) -> bool {
    store.positions_complete() && !store.loaded().positions_stale
}

fn holds_closable(store: &Store, order: &PlaceOrderOpts, step: f64) -> bool {
    closable(store, &[], &order.symbol, order.side, step) > 0.
}

/// Whether `order` could close a position, seen or not: Hyperliquid lets one under $10 close a
/// whole one.
pub(super) fn may_close(store: &Store, order: &PlaceOrderOpts, step: f64) -> bool {
    !is_known(store) || holds_closable(store, order, step)
}

fn is_auto_stop(order: &PlaceOrderOpts) -> bool {
    (order.client_order_id.as_deref()).is_some_and(|id| id.starts_with(AUTO_STOP_PREFIX))
}

/// A stop about to be moved that Hyperliquid would refuse when it fires; `old` is its trigger price
/// and size now. While the position list is out of date any sized one under the minimum counts,
/// except Auto SL's own when it gets no looser and no smaller.
pub(super) fn small_move(
    store: &Store,
    order: &PlaceOrderOpts,
    old: (f64, f64),
) -> Option<SmallStop> {
    if is_known(store) {
        return small_stop(store, std::slice::from_ref(order));
    }
    if is_auto_stop(order) && keeps_cover(order, old) {
        return None;
    }
    let step = store.market(&order.symbol)?.precision.amount;
    worth_too_little(order.amount, order.price?, step).map(|worth| SmallStop {
        kind: order.kind,
        worth,
        is_part: false,
    })
}

/// What a sized stop is worth at its trigger price, both as sent, when that is under the minimum.
pub(super) fn worth_too_little(amount: f64, trigger: f64, step: f64) -> Option<f64> {
    let price: f64 = price_wire(trigger, step, false).ok()?.parse().ok()?;
    let worth = num::adjust(amount, step) * price;
    (worth > 0. && worth < MIN_ORDER_VALUE).then_some(worth)
}

fn keeps_cover(order: &PlaceOrderOpts, (old_price, old_size): (f64, f64)) -> bool {
    let is_no_looser = order.price.is_some_and(|price| {
        if order.side == OrderSide::Sell {
            price >= old_price
        } else {
            price <= old_price
        }
    });
    is_no_looser && order.amount >= old_size * (1. - 1e-9)
}

/// The first stop or take profit of `orders` Hyperliquid would refuse when it fires, counting the
/// entries sent with it. `None` while the position list is unknown or out of date, and for Auto
/// SL's own stops.
pub(super) fn small_stop(store: &Store, orders: &[PlaceOrderOpts]) -> Option<SmallStop> {
    if !is_known(store) {
        return None;
    }
    orders.iter().find_map(|order| {
        let market = store.market(&order.symbol)?;
        if market.is_spot == Some(true) {
            return None;
        }
        let step = market.precision.amount;
        let size = num::adjust(order.amount, step);
        let small = |kind: OrderType, side: OrderSide, price: Option<f64>| {
            let worth = worth_too_little(order.amount, price?, step)?;
            // A limit that closes may rest, so it never makes a stop whole; one that adds can make
            // it a part.
            let whole = closable(store, orders, &order.symbol, side, step)
                + resting_adds(orders, &order.symbol, side, step);
            let is_part = whole > 0. && !closes_whole(order, size, whole);
            is_part.then_some(SmallStop {
                kind,
                worth,
                is_part,
            })
        };
        match order.kind {
            OrderType::StopLoss | OrderType::TakeProfit if is_auto_stop(order) => None,
            OrderType::StopLoss | OrderType::TakeProfit => {
                small(order.kind, order.side, order.price)
            }
            OrderType::Limit | OrderType::Market => {
                let closing = if order.side == OrderSide::Buy {
                    OrderSide::Sell
                } else {
                    OrderSide::Buy
                };
                // Auto SL tags an entry whose stop it set: the trader never chose that one.
                let own_stop = order.stop_loss.filter(|_| !is_auto_stop(order));
                small(OrderType::StopLoss, closing, own_stop)
                    .or_else(|| small(OrderType::TakeProfit, closing, order.take_profit))
            }
            _ => None,
        }
    })
}

/// What an order on `side` could close once the market orders of `orders` have filled, whether or
/// not their fills were seen. A limit may rest, so it does not count.
fn closable(
    store: &Store,
    orders: &[PlaceOrderOpts],
    symbol: &str,
    side: OrderSide,
    step: f64,
) -> f64 {
    let open: f64 = store
        .positions()
        .iter()
        .filter(|position| position.symbol == symbol)
        .map(|position| {
            if (position.side == PositionSide::Long) == (side == OrderSide::Sell) {
                position.contracts
            } else {
                -position.contracts
            }
        })
        .sum();
    let sent: f64 = orders
        .iter()
        .filter(|order| order.symbol == symbol && order.kind == OrderType::Market)
        .map(|order| {
            let size = num::adjust(order.amount, step);
            if order.side == side { -size } else { size }
        })
        .sum();
    open + sent
}

/// How much the limits of `orders` would add to what an order on `side` closes.
fn resting_adds(orders: &[PlaceOrderOpts], symbol: &str, side: OrderSide, step: f64) -> f64 {
    orders
        .iter()
        .filter(|order| {
            order.symbol == symbol && order.kind == OrderType::Limit && order.side != side
        })
        .map(|order| num::adjust(order.amount, step))
        .sum()
}
