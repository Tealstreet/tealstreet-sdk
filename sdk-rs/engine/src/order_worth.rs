//! An opening order worth less than its exchange takes (`OrderMinimum::value`), judged so that only
//! one the exchange would surely refuse is refused here (TEAL-1400).
use crate::model::{
    Market, OrderSide, OrderType, PlaceOrderOpts, PositionSide, StopTriggerType, Ticker,
};
use crate::order_minimum::{OrderMinimum, SizeRules, worth};
use crate::protective_amend::fresh_reference;
use crate::store::Store;

/// Spot exchanges may value a market order at an average of the last minutes.
const SPOT_AVERAGE: f64 = 1.05;
/// Limit prices are rounded before they are sent.
const PRICE_ROUNDING: f64 = 1.0001;

pub struct TooLittle {
    /// What the order is worth, in quote currency, at the highest price it may be valued at.
    pub worth: f64,
    /// A size that is enough at every price it may be valued at, in order-amount units.
    pub smallest: f64,
}

/// `Some` when `amount`, as sent, is worth less than `minimum` at every price the exchange may
/// value `order` at. Left to the exchange: an order that could close a position, every sell on
/// Spot, and one whose worth depends on a market price that is unknown or not fresh.
#[inline(never)]
pub fn too_little(
    store: &Store,
    order: &PlaceOrderOpts,
    amount: f64,
    minimum: OrderMinimum,
) -> Option<TooLittle> {
    let market = store.market(&order.symbol)?;
    #[cfg(any(test, feature = "product-semantics"))]
    if store.is_option_market(&order.symbol) {
        return None;
    }
    if order.reduce_only == Some(true)
        || order.close == Some(true)
        || !(minimum.value_refuses && minimum.value > 0.0 && amount > 0.0)
        || may_close(store, market, order)
    {
        return None;
    }
    let prices = value_prices(store, market, order)?;
    let (highest, rounding) = prices.highest?;
    if amount >= minimum.amount_at(market, highest * rounding) * (1.0 - 1e-9) {
        return None;
    }
    Some(TooLittle {
        worth: crate::num::significant15(
            minimum.value * amount / minimum.amount_at(market, highest),
        ),
        smallest: enough(store, order, minimum),
    })
}

/// A size of `order` that is enough at every known price the exchange may value it at, in
/// order-amount units. Orders of one market are resent together, so a refusal names the largest.
pub fn enough(store: &Store, order: &PlaceOrderOpts, minimum: OrderMinimum) -> f64 {
    let prices = store.market(&order.symbol).and_then(|market| {
        let prices = value_prices(store, market, order)?;
        Some((market, prices.lowest))
    });
    prices.map_or(0.0, |(market, lowest)| {
        round_up(minimum.required(market, lowest, false, 1), minimum.step)
    })
}

impl TooLittle {
    /// The refusal of an ordinary order.
    #[inline(never)]
    pub(crate) fn refusal(&self, market: &Market, value: f64, rules: &SizeRules<'_>) -> String {
        let whose = rules
            .venue
            .map_or_else(|| "the market's".to_owned(), |name| format!("{name}'s"));
        let dollars = market.quote.starts_with("USD");
        let least = crate::num::format(value);
        let (worth, least) = if dollars {
            let cents = (self.worth * 100.0).floor() / 100.0;
            (format!("${cents:.2}"), format!("${least}"))
        } else {
            let quote = &market.quote;
            let worth = crate::num::format(crate::num::floor_to_step(self.worth, 1e-8));
            (format!("{worth} {quote}"), format!("{least} {quote}"))
        };
        format!(
            "This order is worth {worth}, and {whose} minimum is {least}. The smallest size that works here is {}.",
            self.smallest_size(market)
        )
    }

    /// The smallest size that works, in coins, or in dollars on an inverse market.
    pub fn smallest_size(&self, market: &Market) -> String {
        let currency = if market.is_inverse == Some(true) {
            &market.quote
        } else {
            &market.base
        };
        let size = crate::num::format(worth(market, self.smallest));
        format!("{size} {currency}")
    }
}

/// Whether `order` could close a position, seen or not: exchanges let a small close through. On
/// Spot that is every sell.
fn may_close(store: &Store, market: &Market, order: &PlaceOrderOpts) -> bool {
    let closed = match order.side {
        OrderSide::Buy => PositionSide::Short,
        OrderSide::Sell => PositionSide::Long,
    };
    if market.is_spot == Some(true) {
        order.side == OrderSide::Sell
    } else {
        !store.positions_complete_for(&order.symbol)
            || store.loaded().positions_stale
            || store.positions().iter().any(|position| {
                position.symbol == order.symbol
                    && position.side == closed
                    && position.contracts != 0.0
            })
    }
}

struct ValuePrices {
    /// The lowest known price the exchange may value the order at.
    lowest: f64,
    /// The highest one, and how much higher still the exchange's own reading may be. `None` when
    /// that is a market price and the one here is not fresh.
    highest: Option<(f64, f64)>,
}

/// The prices the exchange may value `order` at. Some value a limit order at its own price, others
/// at the market when it crosses the book (Hyperliquid, live 2026-12-28), so both count.
fn value_prices(store: &Store, market: &Market, order: &PlaceOrderOpts) -> Option<ValuePrices> {
    let ticker = store.ticker(&order.symbol).and_then(market_prices);
    let is_fresh = [StopTriggerType::MarkPrice, StopTriggerType::LastPrice]
        .into_iter()
        .any(|price| fresh_reference(store, &order.symbol, price, store.clock()).is_some());
    let fresh = ticker.filter(|_| is_fresh);
    if order.kind == OrderType::Market && order.trigger_price.is_none() {
        let average = if market.is_spot == Some(true) {
            SPOT_AVERAGE
        } else {
            1.0
        };
        return ticker.map(|(lowest, _)| ValuePrices {
            lowest,
            highest: fresh.map(|(_, highest)| (highest, average)),
        });
    }
    let known = |price: &f64| price.is_finite() && *price > 0.0;
    let own = [order.price, order.trigger_price]
        .into_iter()
        .flatten()
        .filter(known);
    let (lowest, highest) = own.fold(None, widen)?;
    let or_market = ticker.map_or(lowest, |(market, _)| lowest.min(market));
    let (lowest, highest) = match (order.kind, order.trigger_price, order.side) {
        (OrderType::StopLoss | OrderType::TakeProfit, ..) => (lowest, Some(highest)),
        (OrderType::Limit, None, OrderSide::Buy) => (or_market, Some(highest)),
        _ => (or_market, fresh.map(|(_, market)| highest.max(market))),
    };
    let tick = Some(market.precision.price).filter(known).unwrap_or(0.0);
    Some(ValuePrices {
        lowest,
        highest: highest.map(|highest| (highest, PRICE_ROUNDING + tick / highest)),
    })
}

/// Which market price an exchange reads is not always published, so all of them count.
fn market_prices(ticker: &Ticker) -> Option<(f64, f64)> {
    let mid = ticker.mid_price.unwrap_or(0.0);
    [ticker.mark, ticker.last, mid, ticker.index]
        .into_iter()
        .filter(|price| price.is_finite() && *price > 0.0)
        .fold(None, widen)
}

fn widen(range: Option<(f64, f64)>, price: f64) -> Option<(f64, f64)> {
    Some(range.map_or((price, price), |(low, high)| {
        (low.min(price), high.max(price))
    }))
}

/// `size` in whole steps, never fewer than it needs.
pub fn round_up(size: f64, step: f64) -> f64 {
    let nearest = crate::num::adjust(size, step);
    if nearest >= size * (1.0 - 1e-9) {
        nearest
    } else {
        crate::num::adjust(nearest + step, step)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 100 at the last trade and up to 104 elsewhere, in steps of 0.01.
    fn store(spot: bool, quote: &str) -> Store {
        let market = serde_json::from_value(serde_json::json!({
            "id": "A", "symbol": "A", "base": "A", "quote": quote, "active": true, "isSpot": spot,
            "precision": {"amount": 0.01, "price": 0.01},
            "limits": {"amount": {"min": 0.01, "max": 1e9}, "leverage": {"min": 1.0, "max": 1.0}},
        }))
        .unwrap();
        let mut store = Store::default();
        store.set_markets(vec![market]);
        store.set_positions(Vec::new());
        store.reconcile_positions(true);
        store.set_tickers(vec![ticker()]);
        store
    }

    fn ticker() -> Ticker {
        Ticker {
            id: "A".into(),
            symbol: "A".into(),
            bid: 0.0,
            ask: 0.0,
            last: 100.0,
            mark: 102.0,
            index: 104.0,
            mid_price: None,
            percentage: 0.0,
            open_interest: 0.0,
            funding_rate: 0.0,
            funding_time: 0.0,
            volume: 0.0,
            quote_volume: 0.0,
        }
    }

    fn order(kind: &str, side: &str, price: f64, amount: f64) -> PlaceOrderOpts {
        serde_json::from_value(serde_json::json!({
            "symbol": "A", "type": kind, "side": side, "amount": amount, "price": price,
        }))
        .unwrap()
    }

    fn ten(store: &Store) -> OrderMinimum {
        OrderMinimum {
            value: 10.0,
            ..OrderMinimum::of_market(store.market("A").unwrap())
        }
    }

    fn small(store: &Store, kind: &str, side: &str, price: f64, amount: f64) -> bool {
        too_little(store, &order(kind, side, price, amount), amount, ten(store)).is_some()
    }

    #[test]
    fn the_highest_price_the_exchange_may_use_decides() {
        let perp = store(false, "USDT");
        for (kind, side, price, amount, wanted) in [
            // A buy counts at its limit, a sell at the market when that is higher.
            ("limit", "buy", 50.0, 0.19, true),
            ("limit", "buy", 50.0, 0.2, false),
            ("limit", "sell", 50.0, 0.09, true),
            ("limit", "sell", 50.0, 0.1, false),
            ("limit", "sell", 200.0, 0.05, false),
            ("market", "buy", 50.0, 0.09, true),
            ("market", "sell", 50.0, 0.09, true),
            ("market", "sell", 50.0, 0.1, false),
        ] {
            let found = small(&perp, kind, side, price, amount);
            assert_eq!(found, wanted, "{kind} {side} {amount} at {price}");
        }
        // 0.092 is worth 9.57 at 104, and 10.05 at an average that is 5% higher.
        assert!(small(&perp, "market", "buy", 0.0, 0.092));
        let spot = store(true, "USDT");
        assert!(!small(&spot, "market", "buy", 0.0, 0.092));
        assert!(small(&spot, "market", "buy", 0.0, 0.09));
        for kind in ["market", "limit"] {
            assert!(!small(&spot, kind, "sell", 50.0, 0.01), "{kind}");
        }
    }

    #[test]
    fn only_a_fresh_market_price_counts() {
        let mut store = store(false, "USDT");
        let cases = [("market", "buy"), ("market", "sell"), ("limit", "sell")];
        for (seconds, wanted) in [(5.0, true), (5.1, false)] {
            store.set_clock(seconds * 1_000.0);
            for (kind, side) in cases {
                let found = small(&store, kind, side, 50.0, 0.09);
                assert_eq!(found, wanted, "{kind} {side} after {seconds} s");
            }
            // A buy limit never counts for more than its own price.
            assert!(small(&store, "limit", "buy", 50.0, 0.19));
        }
        store.observe_ticker_fields("A", 1 << 2);
        assert!(small(&store, "market", "sell", 50.0, 0.09), "seen again");
    }

    #[test]
    fn the_size_named_is_enough_at_the_lowest_price() {
        let store = store(false, "USDT");
        for (kind, side, price, wanted) in [
            ("limit", "buy", 80.0, 0.13),
            ("limit", "sell", 80.0, 0.13),
            ("limit", "sell", 200.0, 0.1),
            ("market", "sell", 0.0, 0.1),
        ] {
            let order = order(kind, side, price, 0.01);
            assert_eq!(enough(&store, &order, ten(&store)), wanted, "{kind} {side}");
        }
    }

    #[test]
    fn an_order_of_unknown_worth_is_left_to_the_exchange() {
        let mut store = store(false, "USDT");
        store.set_tickers(Vec::new());
        assert!(!small(&store, "market", "buy", 0.0, 0.01), "no price");
        assert!(small(&store, "limit", "buy", 50.0, 0.01), "its own price");
        store.invalidate_positions();
        assert!(!small(&store, "limit", "buy", 50.0, 0.01), "it may close");
    }

    #[test]
    fn another_currency_is_named() {
        let store = store(true, "BTC");
        let market = store.market("A").unwrap();
        let small = TooLittle {
            worth: 0.000_05,
            smallest: 0.2,
        };
        let rules = SizeRules {
            rounds_down: true,
            sizeless_close: false,
            close_stops_ignore_size: false,
            in_coins: &[],
            venue: Some("Binance"),
        };
        assert_eq!(
            small.refusal(market, 0.0001, &rules),
            "This order is worth 0.00005 BTC, and Binance's minimum is 0.0001 BTC. The smallest size that works here is 0.2 A."
        );
    }
}
