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

/// Decides once, for the check below and for the wire, which stops of `orders` close the whole
/// position: they lose their size, which is how Hyperliquid is told. A market entry counts as
/// filled, whether or not its fill was seen; an entry that may rest does not count.
pub(super) fn mark_whole(store: &Store, orders: &mut [PlaceOrderOpts]) {
    for index in 0..orders.len() {
        let order = &orders[index];
        let Some(market) = store.market(&order.symbol) else {
            continue;
        };
        if !matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
            || order.reduce_only != Some(true)
            || order.amount <= 0.
        {
            continue;
        }
        let step = market.precision.amount;
        let held = closable(store, &[], &order.symbol, order.side, step);
        // With no position seen, only a trusted list says that the entry is all of it.
        if held <= 0. && !is_known(store) {
            continue;
        }
        let whole = closable_after(store, orders, &order.symbol, order.side, step, |kind| {
            kind == OrderType::Market
        });
        if whole > 0. && num::adjust(order.amount, step) >= whole * (1. - 1e-9) {
            orders[index].amount = 0.;
        }
    }
}

fn is_known(store: &Store) -> bool {
    store.positions_complete() && !store.loaded().positions_stale
}

fn is_auto_stop(order: &PlaceOrderOpts) -> bool {
    (order.client_order_id.as_deref()).is_some_and(|id| id.starts_with(AUTO_STOP_PREFIX))
}

/// A stop about to be moved that Hyperliquid would refuse when it fires. While the position list
/// is out of date any sized one under the minimum counts, since keeping the old stop costs nothing.
pub(super) fn small_move(store: &Store, order: &PlaceOrderOpts) -> Option<SmallStop> {
    if is_known(store) {
        return small_stop(store, std::slice::from_ref(order));
    }
    let step = store.market(&order.symbol)?.precision.amount;
    let price: f64 = price_wire(order.price?, step, false).ok()?.parse().ok()?;
    let worth = num::adjust(order.amount, step) * price;
    (worth > 0. && worth < MIN_ORDER_VALUE).then_some(SmallStop {
        kind: order.kind,
        worth,
        is_part: false,
    })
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
            let price: f64 = price_wire(price?, step, false).ok()?.parse().ok()?;
            let worth = size * price;
            let is_part = size < closable(store, orders, &order.symbol, side, step) * (1. - 1e-9);
            (worth > 0. && worth < MIN_ORDER_VALUE && is_part).then_some(SmallStop {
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

/// What an order on `side` could close once the plain orders of `orders` have filled.
fn closable(
    store: &Store,
    orders: &[PlaceOrderOpts],
    symbol: &str,
    side: OrderSide,
    step: f64,
) -> f64 {
    closable_after(store, orders, symbol, side, step, |kind| {
        matches!(kind, OrderType::Limit | OrderType::Market)
    })
}

/// As `closable`, once only the orders of the kinds `fills` names have filled.
fn closable_after(
    store: &Store,
    orders: &[PlaceOrderOpts],
    symbol: &str,
    side: OrderSide,
    step: f64,
    fills: fn(OrderType) -> bool,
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
        .filter(|order| order.symbol == symbol && fills(order.kind))
        .map(|order| {
            let size = num::adjust(order.amount, step);
            if order.side == side { -size } else { size }
        })
        .sum();
    open + sent
}
