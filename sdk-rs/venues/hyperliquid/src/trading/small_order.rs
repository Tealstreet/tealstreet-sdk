//! Hyperliquid refuses a new order worth under $10. Rounding to the size step alone can put one
//! there: $10 of BTC at 48,500 is 0.00020619, sent as 0.0002, worth $9.70.
use super::*;

/// Why none of `orders` can be placed, if every one is an entry worth too little. As with the
/// size minimum, a batch with one order Hyperliquid may take is left to Hyperliquid.
pub(super) fn refusal(cx: &Cx<'_, Pending>, orders: &[PlaceOrderOpts]) -> Option<String> {
    let mut reasons = orders.iter().map(|order| entry_refusal(cx, order));
    let first = reasons.next()??;
    reasons.all(|reason| reason.is_some()).then_some(first)
}

fn entry_refusal(cx: &Cx<'_, Pending>, order: &PlaceOrderOpts) -> Option<String> {
    let market = cx.store.market(&order.symbol)?;
    if market.is_spot == Some(true)
        || order.reduce_only == Some(true)
        || !matches!(order.kind, OrderType::Limit | OrderType::Market)
        || may_close(cx.store, order)
    {
        return None;
    }
    let step = market.precision.amount;
    let price = match order.kind {
        OrderType::Limit => price_wire(order.price?, step, false).ok()?.parse().ok()?,
        _ => market_value_price(cx.store.ticker(&order.symbol)?)?,
    };
    let amount = num::adjust(order.amount, step);
    let worth = amount * price;
    if worth >= MIN_ORDER_VALUE || amount <= 0. {
        return None;
    }
    let mut smallest = num::adjust(MIN_ORDER_VALUE / price, step);
    if smallest * price < MIN_ORDER_VALUE {
        smallest = num::adjust(smallest + step, step);
    }
    Some(format!(
        "This order is worth ${:.2}, and Hyperliquid's minimum is ${MIN_ORDER_VALUE}. The smallest size at this price is {} {}.",
        (worth * 100.).floor() / 100.,
        num::format(smallest),
        market.base
    ))
}

/// Hyperliquid lets an order under $10 close a whole position, so one that may is left to it.
fn may_close(store: &safe_cex_engine::Store, order: &PlaceOrderOpts) -> bool {
    !store.positions_complete_for(&order.symbol)
        || store.loaded().positions_stale
        || store.positions().iter().any(|position| {
            position.symbol == order.symbol
                && position.contracts > 0.
                && (position.side == PositionSide::Long) == (order.side == OrderSide::Sell)
        })
}

/// Hyperliquid values a market order near the market price, not at the 5% cap it is sent with
/// (live 2026-12-28). Which price it reads is not published, so the highest one decides.
fn market_value_price(ticker: &Ticker) -> Option<f64> {
    [ticker.mark, ticker.last, ticker.mid_price.unwrap_or(0.)]
        .into_iter()
        .filter(|price| price.is_finite() && *price > 0.)
        .reduce(f64::max)
}
