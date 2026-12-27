//! TEAL-1298: Hyperliquid accepts a stop or take profit worth under $10 and refuses it only when
//! it fires, unless it closes the whole position (live 2026-12-27).
use super::*;
use safe_cex_engine::Store;

/// The client ID namespace of Auto SL's own stops: `AUTO_STOP_CLOID_PREFIX` in enforced-risk.
const AUTO_STOP_PREFIX: &str = "0x74736173";

pub(super) struct SmallStop {
    kind: OrderType,
    worth: f64,
}

impl SmallStop {
    pub(super) fn refusal(&self, after: &str) -> String {
        format!(
            "Hyperliquid needs a {} that closes part of a position to be worth at least ${MIN_ORDER_VALUE} at its trigger price. This one is worth ${:.2}, so {after}. Make it larger, or have it close the whole position.",
            stop_word(self.kind),
            (self.worth * 100.).floor() / 100.
        )
    }
}

pub(crate) fn stop_word(kind: OrderType) -> &'static str {
    if kind == OrderType::TakeProfit {
        "take profit"
    } else {
        "stop loss"
    }
}

/// The first stop or take profit of `orders` Hyperliquid would refuse when it fires, counting the
/// entries sent with it. `None` while the position list is unknown or out of date, and for Auto
/// SL's own stops.
pub(super) fn small_stop(store: &Store, orders: &[PlaceOrderOpts]) -> Option<SmallStop> {
    if !store.positions_complete() || store.loaded().positions_stale {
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
            (worth > 0. && worth < MIN_ORDER_VALUE && is_part).then_some(SmallStop { kind, worth })
        };
        match order.kind {
            OrderType::StopLoss | OrderType::TakeProfit => {
                let is_auto_stop = order
                    .client_order_id
                    .as_deref()
                    .is_some_and(|id| id.starts_with(AUTO_STOP_PREFIX));
                if is_auto_stop {
                    return None;
                }
                small(order.kind, order.side, order.price)
            }
            OrderType::Limit | OrderType::Market => {
                let closing = if order.side == OrderSide::Buy {
                    OrderSide::Sell
                } else {
                    OrderSide::Buy
                };
                small(OrderType::StopLoss, closing, order.stop_loss)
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
        .filter(|order| {
            order.symbol == symbol && matches!(order.kind, OrderType::Limit | OrderType::Market)
        })
        .map(|order| {
            let size = num::adjust(order.amount, step);
            if order.side == side { -size } else { size }
        })
        .sum();
    open + sent
}
