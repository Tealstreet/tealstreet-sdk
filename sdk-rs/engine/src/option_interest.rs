//! Which option tickers stream (TEAL-429). A chain lists about 1,000 options per
//! underlying, so only interest streams: every option the account holds or has an
//! order on, always, plus the option symbols the host asked for with
//! `SetTickerSymbols` (the chain rows on screen). Every other option is fetched by
//! `FetchOptionChain`, never streamed. Non-option tickers are not this module's
//! business: a venue's perp ticker path ignores it.
use crate::Store;
use crate::model::OrderStatus;

/// The listed, active options that stream, sorted and unique: those held or with an
/// order, plus `requested`. `is_option` answers from the venue's own option terms, never the
/// symbol's spelling; a requested symbol that is not a listed, active option is ignored.
pub fn streamed_options<'a>(
    store: &Store,
    requested: impl IntoIterator<Item = &'a str>,
    is_option: impl Fn(&str) -> bool,
) -> Vec<String> {
    let held = store
        .positions()
        .iter()
        .filter(|position| position.contracts != 0.0)
        .map(|position| position.symbol.as_str());
    // A filled or cancelled row can linger in the store; only a live order works.
    let working = store
        .orders()
        .iter()
        .filter(|order| !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled))
        .map(|order| order.symbol.as_str());
    let streams = |symbol: &str| {
        is_option(symbol) && store.market(symbol).is_some_and(|market| market.active)
    };
    let mut streamed: Vec<String> = held
        .chain(working)
        .filter(|symbol| streams(symbol))
        .map(str::to_owned)
        .chain(
            requested
                .into_iter()
                .filter(|symbol| streams(symbol))
                .map(str::to_owned),
        )
        .collect();
    streamed.sort_unstable();
    streamed.dedup();
    streamed
}

#[cfg(test)]
mod tests {
    use super::streamed_options;
    use crate::Store;
    use crate::model::{
        Limits, Market, MinMax, Order, OrderSide, OrderStatus, OrderType, Position, PositionSide,
        Precision,
    };

    fn market(symbol: &str, active: bool) -> Market {
        Market {
            id: symbol.into(),
            symbol: symbol.into(),
            pretty_symbol: None,
            base: "BTC".into(),
            quote: "USDT".into(),
            active,
            reduce_only_market: false,
            precision: Precision {
                amount: 0.01,
                price: 0.1,
            },
            limits: Limits {
                amount: MinMax {
                    min: 0.01,
                    max: 1000.,
                },
                leverage: MinMax { min: 1., max: 1. },
                price: None,
            },
            contract_size: None,
            is_expiring: None,
            is_inverse: None,
            is_spot: None,
            is_perpetual: None,
            is_read_only: None,
            isolated_only: None,
            taker_fee: None,
            maker_fee: None,
        }
    }

    fn position(symbol: &str, contracts: f64) -> Position {
        Position {
            id: format!("{symbol}:long"),
            symbol: symbol.into(),
            side: PositionSide::Long,
            entry_price: 10.,
            notional: 10.,
            leverage: 1.,
            margin_type: None,
            position_mode: None,
            unrealized_pnl: 0.,
            realized_pnl: None,
            contracts,
            liquidation_price: 0.,
            margin_size: None,
            last_update: None,
        }
    }

    fn order(symbol: &str) -> Order {
        Order {
            id: format!("{symbol}:order"),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: symbol.into(),
            kind: OrderType::Limit,
            side: OrderSide::Buy,
            price: 1.,
            amount: 1.,
            filled: 0.,
            remaining: 1.,
            reduce_only: false,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        }
    }

    const HELD: &str = "BTC-27MAR26-100000-C";
    const WORKING: &str = "BTC-27MAR26-100000-P";
    const VIEWED: &str = "BTC-27MAR26-110000-C";
    const IDLE: &str = "BTC-27MAR26-120000-C";
    const FLAT: &str = "BTC-27MAR26-130000-C";
    const EXPIRED: &str = "BTC-20MAR26-100000-C";
    const DATED: &str = "BTCUSDT-27MAR26";

    fn store() -> Store {
        let mut store = Store::default();
        store.set_markets(vec![
            market("BTCUSDT", true),
            market(DATED, true),
            market(HELD, true),
            market(WORKING, true),
            market(VIEWED, true),
            market(IDLE, true),
            market(FLAT, true),
            market(EXPIRED, false),
        ]);
        store.set_positions(vec![
            position(HELD, 1.),
            position(FLAT, 0.),
            position(EXPIRED, 2.),
            position("BTCUSDT", 1.),
        ]);
        let cancelled = Order {
            status: OrderStatus::Canceled,
            ..order(IDLE)
        };
        store.set_orders(vec![order(WORKING), order(DATED), cancelled]);
        store
    }

    /// The venue's option terms: every listed call or put, never the dated future.
    fn is_option(symbol: &str) -> bool {
        [HELD, WORKING, VIEWED, IDLE, FLAT, EXPIRED].contains(&symbol)
    }

    #[test]
    fn held_and_working_options_stream_without_any_view() {
        let store = store();
        assert_eq!(
            streamed_options(&store, [], is_option),
            [HELD, WORKING],
            "a flat position, a cancelled order, an expired option, a perp and a dated future never stream here"
        );
    }

    #[test]
    fn requested_options_join_and_everything_else_is_ignored() {
        let store = store();
        let requested = [VIEWED, "BTCUSDT", DATED, EXPIRED, "UNLISTED-C", HELD];
        assert_eq!(
            streamed_options(&store, requested, is_option),
            [HELD, WORKING, VIEWED],
            "a requested perp, future, expired or unlisted symbol is not an option to stream"
        );
        assert!(!streamed_options(&store, requested, is_option).contains(&IDLE.to_owned()));
    }

    #[test]
    fn a_symbol_the_venue_does_not_call_an_option_never_streams_here() {
        let store = store();
        assert!(streamed_options(&store, [HELD, VIEWED], |_| false).is_empty());
    }
}
