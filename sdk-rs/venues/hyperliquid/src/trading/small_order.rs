//! Hyperliquid refuses a new order worth under $10. Rounding to the size step alone can put one
//! there: $10 of BTC at 49,196 is 0.00020327, sent as 0.0002, worth $9.83.
use super::*;
use safe_cex_engine::Store;
use safe_cex_engine::order_minimum::OrderMinimum;

/// Why none of `orders` can be placed, if every one is an entry worth too little. As with the
/// size minimum, a batch with one order Hyperliquid may take is left to Hyperliquid.
pub(super) fn refusal(
    store: &Store,
    orders: &[PlaceOrderOpts],
    minimum: impl Fn(&Market, OrderType) -> OrderMinimum,
) -> Option<String> {
    let mut small = orders.iter().map(|order| worth_too_little(store, order));
    let first = small.next()??;
    if !small.all(|small| small.is_some()) {
        return None;
    }
    let order = &orders[0];
    let market = store.market(&order.symbol)?;
    let smallest = minimum(market, order.kind).required(market, first.lowest_price, false, 1);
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
        "This {what} is worth ${:.2}{at}, and Hyperliquid's minimum is ${MIN_ORDER_VALUE}. The smallest size that works here is {} {}.{batch}",
        (first.worth * 100.).floor() / 100.,
        num::format(round_up(smallest, market.precision.amount)),
        market.base
    ))
}

pub(super) struct SmallOrder {
    worth: f64,
    /// The lowest price Hyperliquid may value it at: a size that is enough there always is.
    lowest_price: f64,
}

/// An entry worth under $10 at every price Hyperliquid may value it at.
pub(super) fn worth_too_little(store: &Store, order: &PlaceOrderOpts) -> Option<SmallOrder> {
    let market = store.market(&order.symbol)?;
    let step = market.precision.amount;
    let amount = num::adjust(order.amount, step);
    if market.is_spot == Some(true)
        || order.reduce_only == Some(true)
        || order.close == Some(true)
        || amount <= 0.
        || small_stop::may_close(store, order, step)
    {
        return None;
    }
    let (lowest_price, highest) = value_prices(store, order, step)?;
    let worth = amount * highest;
    (worth < MIN_ORDER_VALUE).then_some(SmallOrder {
        worth,
        lowest_price,
    })
}

/// The lowest and highest price Hyperliquid may value `order` at. One that crosses the book is
/// valued at the market, not at its limit (live 2026-12-28), so a sell never counts for less than
/// the market. A buy priced above it may be let through, for Hyperliquid to refuse.
fn value_prices(store: &Store, order: &PlaceOrderOpts, step: f64) -> Option<(f64, f64)> {
    let market = store.ticker(&order.symbol).and_then(market_prices);
    if order.kind == OrderType::Market {
        return market;
    }
    let own: f64 = price_wire(order.price?, step, false).ok()?.parse().ok()?;
    match (order.kind, order.side) {
        (OrderType::StopLoss | OrderType::TakeProfit, _) => Some((own, own)),
        (OrderType::Limit, OrderSide::Sell) => {
            market.map(|(lowest, highest)| (own.max(lowest), own.max(highest)))
        }
        (OrderType::Limit, OrderSide::Buy) => {
            Some((market.map_or(own, |(lowest, _)| own.min(lowest)), own))
        }
        _ => None,
    }
}

/// Which market price Hyperliquid reads is not published, so all of them count.
fn market_prices(ticker: &Ticker) -> Option<(f64, f64)> {
    [
        ticker.mark,
        ticker.last,
        ticker.mid_price.unwrap_or(0.),
        ticker.index,
    ]
    .into_iter()
    .filter(|price| price.is_finite() && *price > 0.)
    .map(|price| (price, price))
    .reduce(|(lowest, highest), (price, _)| (lowest.min(price), highest.max(price)))
}

pub(super) fn round_up(size: f64, step: f64) -> f64 {
    let nearest = num::adjust(size, step);
    if nearest >= size * (1. - 1e-9) {
        nearest
    } else {
        num::adjust(nearest + step, step)
    }
}
