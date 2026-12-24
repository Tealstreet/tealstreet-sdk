//! The engine store projected into the copy algos read: one [`project`] per
//! engine read, then [`apply`] to the account's [`AlgoStore`]. Every host (the
//! native server, the LOCAL worker's wasm engine) projects the same way.
use std::collections::HashMap;

use safe_cex_engine::engine::Fill;
use safe_cex_engine::model::{
    Balance, CoinBalance, InstrumentClassification, Loaded, Market, Order, Position, Ticker,
};

use safe_cex_engine::model::OrderType;
use safe_cex_engine::order_minimum::{OrderMinimum, OrderMinimums};

use crate::{AlgoStore, Change};

/// One read of the engine store, taken between engine turns.
pub struct Snapshot {
    pub orders: Vec<Order>,
    #[cfg(not(target_arch = "wasm32"))]
    pub filled_stop_groups:
        Option<std::sync::Arc<std::collections::VecDeque<safe_cex_engine::model::FilledStopGroup>>>,
    pub positions: Vec<Position>,
    #[cfg(not(target_arch = "wasm32"))]
    pub positions_requested_at: Option<f64>,
    #[cfg(not(target_arch = "wasm32"))]
    pub positions_undated: u64,
    pub tickers: Vec<Ticker>,
    pub markets: Vec<Market>,
    pub balance: Balance,
    pub loaded: Loaded,
    pub account_orders_read_at: Option<f64>,
    pub classifications: Option<Vec<InstrumentClassification>>,
    pub coins: Option<Vec<CoinBalance>>,
    #[cfg(not(target_arch = "wasm32"))]
    pub currency_balances: Option<Vec<safe_cex_engine::model::CurrencyBalance>>,
    /// The venue's minimum per market, as the engine refuses commands below it.
    pub order_minimums: Vec<OrderMinimums>,
    /// The option markets' symbols, read from the engine's derivative products.
    #[cfg(feature = "product-semantics")]
    pub option_symbols: Vec<String>,
}

/// `minimum` is the venue's `order_minimum`, which can read venue state the
/// Store does not hold, so the host passes it from the engine.
pub fn project(
    store: &safe_cex_engine::Store,
    minimum: &dyn Fn(&Market, OrderType) -> OrderMinimum,
) -> Snapshot {
    Snapshot {
        order_minimums: OrderMinimums::of_store(store, minimum),
        orders: store.orders().to_vec(),
        #[cfg(not(target_arch = "wasm32"))]
        filled_stop_groups: store.filled_stop_groups(),
        positions: store.public_positions(),
        #[cfg(not(target_arch = "wasm32"))]
        positions_requested_at: store.positions_requested_at(),
        #[cfg(not(target_arch = "wasm32"))]
        positions_undated: store.positions_undated(),
        tickers: store.tickers().to_vec(),
        markets: store.markets().to_vec(),
        balance: store.balance().clone(),
        loaded: store.loaded(),
        account_orders_read_at: store.account_read_cover(),
        #[cfg(feature = "product-semantics")]
        classifications: store.instrument_classifications().map(<[_]>::to_vec),
        #[cfg(not(feature = "product-semantics"))]
        classifications: None,
        coins: store.coin_balances().map(<[_]>::to_vec),
        #[cfg(not(target_arch = "wasm32"))]
        currency_balances: store.currency_balances().map(<[_]>::to_vec),
        #[cfg(feature = "product-semantics")]
        option_symbols: option_symbols(store),
    }
}

/// One pass over the products, not `is_option_market` per market: an option
/// venue lists thousands of markets and this runs on every engine read.
#[cfg(feature = "product-semantics")]
fn option_symbols(store: &safe_cex_engine::Store) -> Vec<String> {
    use safe_cex_engine::model::ProductKind;
    let markets = store.markets();
    store
        .derivative_products()
        .unwrap_or_default()
        .iter()
        .filter(|product| matches!(product.kind, ProductKind::Call | ProductKind::Put))
        .filter_map(|product| markets.get(product.market as usize))
        .map(|market| market.symbol.clone())
        .collect()
}

/// Applies one engine read to the algo store; returns what changed.
/// `rejoined`: fills sent while the feed was dropped are gone, so algos
/// re-read orders and positions and reconcile before acting.
pub fn apply(
    store: &mut AlgoStore,
    snapshot: Snapshot,
    fills: Vec<Fill>,
    rejoined: bool,
) -> Change {
    let orders = store.orders != snapshot.orders;
    let orders_read = store.account_orders_read_at != snapshot.account_orders_read_at;
    let positions = store.positions != snapshot.positions;
    let tickers: HashMap<String, Ticker> = snapshot
        .tickers
        .into_iter()
        .map(|ticker| (ticker.symbol.clone(), ticker))
        .collect();
    let tickers_changed = store.tickers != tickers;
    if orders {
        store.update_ids.orders += 1;
    }
    if positions {
        store.update_ids.positions += 1;
    }
    store.orders = snapshot.orders;
    #[cfg(not(target_arch = "wasm32"))]
    {
        store.filled_stop_groups = snapshot.filled_stop_groups;
        store.positions_requested_at = snapshot.positions_requested_at;
        store.positions_undated = snapshot.positions_undated;
    }
    store.account_orders_read_at = snapshot.account_orders_read_at;
    store.positions = snapshot.positions;
    store.tickers = tickers;
    store.instrument_classifications = snapshot.classifications.map(|labels| {
        labels
            .into_iter()
            .filter_map(|label| {
                let market = snapshot.markets.get(label.market as usize)?;
                Some((market.symbol.clone(), label))
            })
            .collect()
    });
    store.markets = snapshot
        .markets
        .into_iter()
        .map(|market| (market.symbol.clone(), market))
        .collect();
    store.coins = snapshot.coins;
    #[cfg(not(target_arch = "wasm32"))]
    {
        store.currency_balances = snapshot.currency_balances;
    }
    #[cfg(feature = "product-semantics")]
    {
        store.option_symbols = snapshot.option_symbols.into_iter().collect();
    }
    store.order_minimums = snapshot
        .order_minimums
        .into_iter()
        .map(|minimums| (minimums.symbol.clone(), minimums))
        .collect();
    store.loaded = Some(snapshot.loaded);
    if snapshot.loaded.balance {
        store.balance = Some(snapshot.balance);
    }
    // The engine exposes no private-socket health: report it as unknown
    // (uninitialized), never as healthy.
    store.private_socket = Default::default();
    Change {
        orders: orders || rejoined,
        orders_read,
        positions: positions || rejoined,
        tickers: tickers_changed,
        fills,
        // Set by the port on a feed rejoin (fe7lgm).
        resync: rejoined,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use safe_cex_engine::model::{Limits, MinMax, Precision};

    pub(super) fn market(symbol: &str) -> Market {
        Market {
            id: symbol.into(),
            symbol: symbol.into(),
            pretty_symbol: None,
            base: "BTC".into(),
            quote: "USDT".into(),
            active: true,
            precision: Precision {
                amount: 0.001,
                price: 0.1,
            },
            limits: Limits {
                amount: MinMax {
                    min: 0.001,
                    max: 1000.,
                },
                leverage: MinMax { min: 1., max: 100. },
                price: None,
            },
            contract_size: None,
            is_expiring: None,
            is_inverse: None,
            is_spot: None,
            is_perpetual: Some(true),
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: false,
            taker_fee: None,
            maker_fee: None,
        }
    }

    fn snapshot(classified: bool, balance_loaded: bool) -> Snapshot {
        Snapshot {
            orders: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            filled_stop_groups: Default::default(),
            positions: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            positions_requested_at: None,
            #[cfg(not(target_arch = "wasm32"))]
            positions_undated: 0,
            tickers: Vec::new(),
            markets: vec![market("BTCUSDT"), market("ETHUSDT")],
            balance: Balance::default(),
            loaded: Loaded {
                balance: balance_loaded,
                orders: true,
                markets: true,
                tickers: true,
                positions: true,
                positions_complete: true,
                orders_stale: false,
            },
            coins: None,
            #[cfg(not(target_arch = "wasm32"))]
            currency_balances: None,
            order_minimums: Vec::new(),
            account_orders_read_at: None,
            #[cfg(feature = "product-semantics")]
            option_symbols: if classified {
                vec!["ETHUSDT".into()]
            } else {
                Vec::new()
            },
            classifications: classified.then(|| {
                vec![InstrumentClassification {
                    market: 1,
                    symbol_type: Some("stock".into()),
                    market_region: None,
                    underlying_ticker: None,
                }]
            }),
        }
    }

    #[test]
    fn classifications_map_market_index_to_symbol_and_stay_none_until_sent() {
        let mut store = AlgoStore::default();
        apply(&mut store, snapshot(false, false), Vec::new(), false);
        assert!(store.instrument_classifications.is_none());
        assert!(store.coins.is_none(), "absent coins stay absent");
        assert!(store.loaded.is_some_and(|loaded| loaded.orders));
        assert!(
            store.balance.is_none(),
            "no balance before its section loads"
        );
        apply(&mut store, snapshot(true, true), Vec::new(), false);
        let labels = store.instrument_classifications.as_ref().unwrap();
        assert_eq!(labels.len(), 1);
        assert_eq!(labels["ETHUSDT"].symbol_type.as_deref(), Some("stock"));
        assert!(store.balance.is_some());
        assert!(
            !store.private_socket.initialized && !store.private_socket.healthy,
            "unknown, never claimed healthy"
        );
        assert_eq!(store.markets.len(), 2);
        #[cfg(feature = "product-semantics")]
        assert!(store.is_option("ETHUSDT") && !store.is_option("BTCUSDT"));
    }

    #[test]
    fn unchanged_reads_report_no_change() {
        let mut store = AlgoStore::default();
        apply(&mut store, snapshot(true, true), Vec::new(), false);
        let fill = Fill {
            id: None,
            order_id: "o1".into(),
            symbol: "BTCUSDT".into(),
            side: safe_cex_engine::model::OrderSide::Buy,
            price: 1.,
            amount: 2.,
        };
        let change = apply(&mut store, snapshot(true, true), vec![fill.clone()], false);
        assert_eq!(
            change.fills,
            vec![fill],
            "a frame's fills reach subscribers"
        );
        assert!(!change.orders && !change.positions && !change.tickers);
        assert_eq!(store.update_ids.orders, 0);
    }

    #[test]
    fn a_complete_order_relist_notifies_algos_even_when_empty_rows_are_unchanged() {
        use safe_cex_engine::order_read_cover::{OrderReadMark, OrderReadScope};

        let mut engine = safe_cex_engine::Store::default();
        let mut store = AlgoStore::default();
        let scope = OrderReadScope::Account {
            key: "orders",
            account: &["orders"],
        };
        let minimum = |market: &Market, _| OrderMinimum::of_market(market);
        let unmapped = [String::new()];
        for (sent, unproven, expected, advanced) in [
            (1., unmapped.as_slice(), None, false),
            (2., &[], Some(2.), true),
            (3., unmapped.as_slice(), Some(2.), false),
            (4., &[], Some(4.), true),
        ] {
            let mark = OrderReadMark {
                sent,
                seq: engine.order_read_sequence(),
                epoch: 0,
            };
            assert_eq!(
                engine.commit_orders_read(mark, scope, |_| true, Vec::new(), unproven),
                Some(Vec::new())
            );
            let change = apply(&mut store, project(&engine, &minimum), Vec::new(), false);
            assert_eq!(store.account_orders_read_at, expected);
            assert_eq!(change.orders_read, advanced);
            assert!(!change.orders);
        }
    }
}

#[cfg(test)]
mod review_b {
    use super::*;

    #[test]
    fn a_flat_inverse_leg_without_a_ticker_is_not_a_change_on_every_read() {
        use safe_cex_engine::model::{Limits, MinMax, PositionSide, Precision};
        let mut engine = safe_cex_engine::Store::default();
        engine.set_markets(vec![Market {
            id: "BTCUSD_PERP".into(),
            symbol: "BTCUSD_PERP".into(),
            pretty_symbol: None,
            base: "BTC".into(),
            quote: "USD".into(),
            active: true,
            precision: Precision {
                amount: 1.,
                price: 0.1,
            },
            limits: Limits {
                amount: MinMax { min: 1., max: 1e6 },
                leverage: MinMax { min: 1., max: 125. },
                price: None,
            },
            contract_size: Some(100.),
            is_expiring: Some(false),
            is_inverse: Some(true),
            is_spot: Some(false),
            is_perpetual: Some(true),
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: false,
            taker_fee: None,
            maker_fee: None,
        }]);
        // Binance COIN-M positionRisk keeps flat legs; no ticker has arrived yet.
        engine.set_positions(vec![Position {
            id: "BTCUSD_PERP-long".into(),
            symbol: "BTCUSD_PERP".into(),
            side: PositionSide::Long,
            entry_price: 0.,
            notional: 0.,
            leverage: 20.,
            margin_type: None,
            position_mode: None,
            unrealized_pnl: 0.,
            realized_pnl: None,
            contracts: 0.,
            liquidation_price: 0.,
            margin_size: Some(0.),
            last_update: None,
        }]);
        let mut store = AlgoStore::default();
        let raw = |market: &Market, _| OrderMinimum::of_market(market);
        apply(&mut store, project(&engine, &raw), Vec::new(), false);
        let change = apply(&mut store, project(&engine, &raw), Vec::new(), false);
        assert!(
            !change.positions,
            "an unchanged read woke every algo subscriber"
        );
        assert_eq!(store.update_ids.positions, 1);
    }

    #[cfg(feature = "product-semantics")]
    #[test]
    fn calls_and_puts_reach_the_algo_store_as_options_and_futures_do_not() {
        use safe_cex_engine::model::{DerivativeProduct, ProductKind};
        let mut engine = safe_cex_engine::Store::default();
        engine.set_markets(
            [
                "BTCUSDT",
                "BTC-27DEC26-100000-C",
                "BTC-27DEC26-90000-P",
                "BTC-27DEC26",
            ]
            .map(super::tests::market)
            .to_vec(),
        );
        let product = |market, kind| DerivativeProduct {
            market,
            kind,
            underlying: "BTC".into(),
            expiry: None,
            strike: None,
            settlement_asset: None,
            premium_asset: None,
            style: None,
            settlement: None,
            chain: None,
            index: None,
            settlement_price: None,
        };
        engine.set_derivative_products(vec![
            product(1, ProductKind::Call),
            product(2, ProductKind::Put),
            product(3, ProductKind::Future),
        ]);
        let mut store = AlgoStore::default();
        let raw = |market: &Market, _| OrderMinimum::of_market(market);
        apply(&mut store, project(&engine, &raw), Vec::new(), false);
        assert!(store.is_option("BTC-27DEC26-100000-C"));
        assert!(store.is_option("BTC-27DEC26-90000-P"));
        assert!(!store.is_option("BTC-27DEC26") && !store.is_option("BTCUSDT"));
    }

    #[test]
    fn currency_balances_reach_the_algo_store_and_a_reset_clears_them() {
        use safe_cex_engine::model::CurrencyBalance;
        let mut engine = safe_cex_engine::Store::default();
        let mut store = AlgoStore::default();
        let raw = |market: &Market, _| OrderMinimum::of_market(market);
        apply(&mut store, project(&engine, &raw), Vec::new(), false);
        assert_eq!(store.currency_balances, None, "never reported");
        let usdc = vec![CurrencyBalance {
            currency: "USDC".into(),
            balance: Balance {
                total: 5.,
                ..Balance::default()
            },
        }];
        engine.set_currency_balances(usdc.clone());
        apply(&mut store, project(&engine, &raw), Vec::new(), false);
        assert_eq!(store.currency_balances, Some(usdc));
        engine.set_currency_balances(vec![]);
        apply(&mut store, project(&engine, &raw), Vec::new(), false);
        assert_eq!(store.currency_balances, Some(vec![]));
        engine.reset_account();
        apply(&mut store, project(&engine, &raw), Vec::new(), false);
        assert_eq!(store.currency_balances, None, "a reset forgets them");
    }

    #[test]
    fn the_venues_minimum_for_each_kind_reaches_the_algo_store() {
        let mut engine = safe_cex_engine::Store::default();
        engine.set_markets(vec![super::tests::market("BTCUSDT")]);
        let venue = |market: &Market, kind| OrderMinimum {
            amount: if kind == OrderType::Market {
                0.01
            } else {
                0.002
            },
            ..OrderMinimum::of_market(market)
        };
        let mut store = AlgoStore::default();
        apply(&mut store, project(&engine, &venue), Vec::new(), false);
        let minimums = &store.order_minimums["BTCUSDT"];
        assert_eq!(minimums.of_kind(OrderType::Market).amount, 0.01);
        assert_eq!(minimums.of_kind(OrderType::Limit).amount, 0.002);
        assert_eq!(minimums.of_kind(OrderType::StopLoss).amount, 0.002);
    }
}
