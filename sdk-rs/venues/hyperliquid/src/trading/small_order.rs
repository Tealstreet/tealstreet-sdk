//! Hyperliquid refuses a new order worth under $10. Rounding to the size step alone can put one
//! there: $10 of BTC at 49,196 is 0.00020327, sent as 0.0002, worth $9.83. The engine refuses limit
//! and market orders before they get here (`order_worth`); this is for stop entries and edits.
use super::*;
use safe_cex_engine::Store;
use safe_cex_engine::order_minimum::OrderMinimum;
use safe_cex_engine::order_worth::{TooLittle, too_little};

/// Why none of `orders` can be placed, if every one is an entry worth too little. A batch with one
/// order Hyperliquid may take is left to Hyperliquid.
pub(super) fn refusal(store: &Store, orders: &[PlaceOrderOpts]) -> Option<String> {
    let small: Option<Vec<_>> = (orders.iter())
        .map(|order| worth_too_little(store, order))
        .collect();
    let mut small = small?.into_iter();
    let (order, mut first) = (orders.first()?, small.next()?);
    // The size named has to do for every order of its market.
    for (other, needs) in orders[1..].iter().zip(small) {
        if other.symbol == order.symbol {
            first.smallest = first.smallest.max(needs.smallest);
        }
    }
    let (what, at) = match order.kind {
        OrderType::StopLoss | OrderType::TakeProfit => (
            small_stop::trigger_word(order.kind, false),
            " at its trigger price",
        ),
        _ => ("order", ""),
    };
    let batch = match orders.len() {
        1 => String::new(),
        count => format!(" All {count} orders are too small, so none were sent."),
    };
    Some(format!(
        "This {what} is worth ${:.2}{at}, and Hyperliquid's minimum is ${MIN_ORDER_VALUE}. The smallest size that works here is {}.{batch}",
        (first.worth * 100.).floor() / 100.,
        first.smallest_size(store.market(&order.symbol)?)
    ))
}

/// An entry worth under $10 at every price Hyperliquid may value it at.
pub(super) fn worth_too_little(store: &Store, order: &PlaceOrderOpts) -> Option<TooLittle> {
    let market = store.market(&order.symbol)?;
    if market.is_spot == Some(true) {
        return None;
    }
    let minimum = OrderMinimum {
        value: MIN_ORDER_VALUE,
        ..OrderMinimum::of_market(market)
    };
    let amount = num::adjust(order.amount, market.precision.amount);
    too_little(store, order, amount, minimum)
}
