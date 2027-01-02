//! Stops and take profits that close the whole position (TEAL-1424, TEAL-1543). An exchange that is
//! told so, and not given a size, closes whatever is open when the stop fires. The size a trader typed
//! can be too small by then (Hyperliquid) or larger than what is left (KuCoin), and is refused.
use crate::Store;
use crate::model::{AttachedStopScope, OrderSide, OrderType, PlaceOrderOpts, PositionSide};
use crate::{num, order_minimum};

/// Takes the size away from the reduce-only stops and take profits of `orders` that close the whole
/// position, which is how an adapter is told. Decided once per command. `closes_anyway` names those
/// that do so at any size.
pub fn mark_whole(
    store: &Store,
    orders: &mut [PlaceOrderOpts],
    closes_anyway: &dyn Fn(&PlaceOrderOpts) -> bool,
) {
    for index in 0..orders.len() {
        let order = &orders[index];
        let Some(market) = store.market(&order.symbol) else {
            continue;
        };
        if market.is_spot == Some(true)
            || !is_stop(order)
            || order.reduce_only != Some(true)
            || order.amount <= 0.
        {
            continue;
        }
        let step = market.precision.amount;
        // With no position seen, only a trusted list says that the entry is all of it.
        if closable(store, &[], &order.symbol, order.side, step) <= 0. && !is_known(store) {
            continue;
        }
        let whole = closable(store, orders, &order.symbol, order.side, step);
        let is_whole = closes_whole(order, num::adjust(order.amount, step), whole)
            || (whole > 0. && !keeps_size(order) && closes_anyway(order));
        if is_whole {
            orders[index].amount = 0.;
        }
    }
}

/// The one test of "whole", for a check and for the wire. A stop scoped to its order keeps its size,
/// so it is never whole; an entry's own legs keep theirs whatever its scope.
pub fn closes_whole(order: &PlaceOrderOpts, size: f64, closable: f64) -> bool {
    !keeps_size(order) && closable > 0. && size >= closable * (1. - 1e-9)
}

fn is_stop(order: &PlaceOrderOpts) -> bool {
    matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
}

fn keeps_size(order: &PlaceOrderOpts) -> bool {
    is_stop(order) && order.attached_stop_scope == Some(AttachedStopScope::Order)
}

/// Whether the position list is whole and up to date.
pub fn is_known(store: &Store) -> bool {
    store.positions_complete() && !store.loaded().positions_stale
}

/// What an order on `side` could close once the market orders of `orders` have filled, whether or
/// not their fills were seen, in the unit orders are sized in. A limit may rest, so it does not count.
/// In hedge mode only the side that order closes does.
pub fn closable(
    store: &Store,
    orders: &[PlaceOrderOpts],
    symbol: &str,
    side: OrderSide,
    step: f64,
) -> f64 {
    let hedged = store.hedged();
    let open: f64 = store
        .positions()
        .iter()
        .filter(|position| position.symbol == symbol)
        .map(|position| {
            if (position.side == PositionSide::Long) == (side == OrderSide::Sell) {
                position.contracts
            } else if hedged {
                0.
            } else {
                -position.contracts
            }
        })
        .sum();
    let open = store
        .market(symbol)
        .map_or(open, |market| order_minimum::per_contract(market, open));
    let sent: f64 = orders
        .iter()
        .filter(|order| order.symbol == symbol && order.kind == OrderType::Market)
        // In hedge mode a close on the other side, or an entry on it, leaves this side as it is.
        .filter(|order| !hedged || (order.side == side) == (order.reduce_only == Some(true)))
        .map(|order| {
            let size = num::adjust(order.amount, step);
            if order.side == side { -size } else { size }
        })
        .sum();
    open + sent
}

#[cfg(test)]
#[path = "whole_stop_tests.rs"]
pub(crate) mod tests;
