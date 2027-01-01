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
use safe_cex_engine::store::ReadMark;

use crate::{AlgoStore, Change};

/// One read of the engine store, taken between engine turns. The market tables
/// are large and rarely change, so a read carries only what differs from `since`.
pub struct Snapshot {
    pub orders: Vec<Order>,
    #[cfg(not(target_arch = "wasm32"))]
    pub filled_stop_groups:
        Option<std::sync::Arc<std::collections::VecDeque<safe_cex_engine::model::FilledStopGroup>>>,
    pub positions: Vec<Position>,
    pub unified_account: bool,
    pub second_positions: Vec<safe_cex_engine::model::SecondPosition>,
    #[cfg(not(target_arch = "wasm32"))]
    pub positions_requested_at: Option<f64>,
    #[cfg(not(target_arch = "wasm32"))]
    pub positions_undated: u64,
    #[cfg(not(target_arch = "wasm32"))]
    pub positions_except: Vec<Box<str>>,
    /// The rows changed or added since the last read; the others stand, unless
    /// `all_tickers` says these are the whole table.
    pub tickers: Vec<Ticker>,
    /// `Store::quoted_at` of each of `tickers`, in their order.
    #[cfg(not(target_arch = "wasm32"))]
    pub quoted_at: Vec<f64>,
    pub all_tickers: bool,
    /// `None` when unchanged since the last read.
    pub catalogue: Option<Catalogue>,
    pub balance: Balance,
    pub loaded: Loaded,
    #[cfg(not(target_arch = "wasm32"))]
    pub orders_stale_symbols: Vec<Box<str>>,
    pub account_orders_read_at: Option<f64>,
    #[cfg(not(target_arch = "wasm32"))]
    pub exchange_time: safe_cex_engine::model::ExchangeTime,
    #[cfg(not(target_arch = "wasm32"))]
    pub orders_read_covers: Vec<safe_cex_engine::model::OrdersReadCover>,
    pub coins: Option<Vec<CoinBalance>>,
    #[cfg(not(target_arch = "wasm32"))]
    pub currency_balances: Option<Vec<safe_cex_engine::model::CurrencyBalance>>,
    /// The engine's whole `stale_tickers` on every read, which the host adds: a price grows
    /// old without a write, so no `mark` tells.
    #[cfg(feature = "ticker-interest")]
    pub stale_tickers: Vec<String>,
    pub mark: ReadMark,
}

/// How far an algo store has read the engine's, opaque to the algos.
#[derive(Clone, Copy, Debug)]
pub struct EngineRead {
    mark: ReadMark,
    /// Held tickers with a NaN, which never compare equal.
    unequal_tickers: usize,
}

/// The markets and what is derived from them.
pub struct Catalogue {
    pub markets: Vec<Market>,
    pub classifications: Option<Vec<InstrumentClassification>>,
    /// The venue's minimum per market, as the engine refuses commands below it.
    pub order_minimums: Vec<OrderMinimums>,
    /// The option markets' symbols, read from the engine's derivative products.
    #[cfg(feature = "product-semantics")]
    pub option_symbols: Vec<String>,
}

/// `minimum` is the venue's `order_minimum`, which can read venue state the
/// Store does not hold, so the host passes it from the engine; that state must
/// change only with the markets. `since` is the reading store's `engine_read`.
pub fn project(
    store: &safe_cex_engine::Store,
    minimum: &dyn Fn(&Market, OrderType) -> OrderMinimum,
    since: Option<EngineRead>,
) -> Snapshot {
    let (all_tickers, tickers) = store.tickers_since(since.map(|read| read.mark));
    Snapshot {
        orders: store.orders().to_vec(),
        #[cfg(not(target_arch = "wasm32"))]
        filled_stop_groups: store.filled_stop_groups(),
        positions: store.public_positions(),
        unified_account: store.unified_account(),
        second_positions: store.second_positions().to_vec(),
        #[cfg(not(target_arch = "wasm32"))]
        positions_requested_at: store.positions_requested_at(),
        #[cfg(not(target_arch = "wasm32"))]
        positions_undated: store.positions_undated(),
        #[cfg(not(target_arch = "wasm32"))]
        positions_except: store.positions_complete_except().to_vec(),
        #[cfg(not(target_arch = "wasm32"))]
        quoted_at: (tickers.iter())
            .map(|ticker| store.quoted_at(&ticker.symbol).unwrap_or(f64::NEG_INFINITY))
            .collect(),
        tickers,
        all_tickers,
        catalogue: since
            .is_none_or(|read| store.catalogue_changed_since(read.mark))
            .then(|| Catalogue {
                markets: store.markets().to_vec(),
                #[cfg(feature = "product-semantics")]
                classifications: store.instrument_classifications().map(<[_]>::to_vec),
                #[cfg(not(feature = "product-semantics"))]
                classifications: None,
                order_minimums: OrderMinimums::of_store(store, minimum),
                #[cfg(feature = "product-semantics")]
                option_symbols: option_symbols(store),
            }),
        balance: store.balance().clone(),
        loaded: store.loaded(),
        #[cfg(not(target_arch = "wasm32"))]
        orders_stale_symbols: store.orders_stale_symbols().to_vec(),
        #[cfg(not(target_arch = "wasm32"))]
        account_orders_read_at: store
            .account_read_cover()
            .or_else(|| store.account_orders_listed_at()),
        #[cfg(not(target_arch = "wasm32"))]
        exchange_time: store.exchange_time,
        #[cfg(target_arch = "wasm32")]
        account_orders_read_at: store.account_read_cover(),
        #[cfg(not(target_arch = "wasm32"))]
        orders_read_covers: store.orders_read_covers(),
        coins: store.coin_balances().map(<[_]>::to_vec),
        #[cfg(not(target_arch = "wasm32"))]
        currency_balances: store.currency_balances().map(<[_]>::to_vec),
        #[cfg(feature = "ticker-interest")]
        stale_tickers: Vec::new(),
        mark: store.read_mark(),
    }
}

/// One pass over the products, not `is_option_market` per market: an option
/// venue lists thousands of markets.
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
    #[cfg(not(target_arch = "wasm32"))]
    let orders_read = orders_read || store.orders_read_covers != snapshot.orders_read_covers;
    let positions = store.positions != snapshot.positions;
    #[cfg(not(target_arch = "wasm32"))]
    let balance = balance_changed(store, &snapshot);
    #[cfg(not(target_arch = "wasm32"))]
    note_quotes(store, &snapshot);
    let mut unequal_tickers = store.engine_read.map_or(0, |read| read.unequal_tickers);
    #[cfg_attr(not(feature = "ticker-interest"), allow(unused_mut))]
    let mut tickers = apply_tickers(
        store,
        snapshot.tickers,
        snapshot.all_tickers,
        &mut unequal_tickers,
    );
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
        store.positions_except = snapshot.positions_except;
        store.currency_balances = snapshot.currency_balances;
    }
    store.account_orders_read_at = snapshot.account_orders_read_at;
    #[cfg(not(target_arch = "wasm32"))]
    {
        store.orders_read_covers = snapshot.orders_read_covers;
        store.exchange_time = snapshot.exchange_time;
    }
    store.positions = snapshot.positions;
    store.unified_account = snapshot.unified_account;
    store.second_positions = snapshot.second_positions;
    if let Some(catalogue) = snapshot.catalogue {
        apply_catalogue(store, catalogue);
    }
    #[cfg(feature = "ticker-interest")]
    {
        let stale = snapshot.stale_tickers.into_iter().collect();
        // A price seen again is news even when it did not move; one growing old is not.
        tickers |= !store.stale_tickers.is_subset(&stale);
        store.stale_tickers = stale;
    }
    store.coins = snapshot.coins;
    store.engine_read = Some(EngineRead {
        mark: snapshot.mark,
        unequal_tickers,
    });
    store.loaded = Some(snapshot.loaded);
    #[cfg(not(target_arch = "wasm32"))]
    {
        store.orders_stale_symbols = snapshot.orders_stale_symbols;
    }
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
        tickers,
        #[cfg(not(target_arch = "wasm32"))]
        balance,
        fills,
        // Set by the port on a feed rejoin (fe7lgm).
        resync: rejoined,
    }
}

/// By bits: a NaN equals itself here, or a balance that holds one would change on every read.
#[cfg(not(target_arch = "wasm32"))]
fn balance_changed(store: &AlgoStore, snapshot: &Snapshot) -> bool {
    let bits = |b: &Balance| [b.used, b.free, b.total, b.upnl].map(f64::to_bits);
    let same_rows = match (&store.currency_balances, &snapshot.currency_balances) {
        (Some(held), Some(read)) => {
            held.len() == read.len()
                && held.iter().zip(read).all(|(held, read)| {
                    held.currency == read.currency && bits(&held.balance) == bits(&read.balance)
                })
        }
        (held, read) => held.is_none() && read.is_none(),
    };
    let loaded = snapshot.loaded.balance;
    !same_rows
        || store.loaded.is_some_and(|held| held.balance) != loaded
        || (loaded && store.balance.as_ref().map(bits) != Some(bits(&snapshot.balance)))
}

#[cfg(not(target_arch = "wasm32"))]
fn note_quotes(store: &mut AlgoStore, snapshot: &Snapshot) {
    if snapshot.all_tickers {
        store.quoted_at.clear();
    }
    for (ticker, at) in snapshot.tickers.iter().zip(&snapshot.quoted_at) {
        match store.quoted_at.get_mut(&ticker.symbol) {
            Some(held) => *held = *at,
            None => {
                store.quoted_at.insert(ticker.symbol.clone(), *at);
            }
        }
    }
}

/// Whether any ticker differs from the last read. `all`: `rows` are the whole table.
fn apply_tickers(
    store: &mut AlgoStore,
    rows: Vec<Ticker>,
    all: bool,
    unequal_tickers: &mut usize,
) -> bool {
    // A row holding NaN equals nothing, itself included, so it counts as a
    // change on every read, as comparing the whole tables would find.
    let unequal = |ticker: &Ticker| usize::from(PartialEq::ne(ticker, ticker));
    let mut replaced = HashMap::new();
    if all {
        replaced = std::mem::take(&mut store.tickers);
        *unequal_tickers = 0;
    }
    let mut changed = false;
    for row in rows {
        *unequal_tickers += unequal(&row);
        let held = if all {
            replaced.remove(&row.symbol)
        } else {
            let held = store.tickers.remove(&row.symbol);
            *unequal_tickers -= held.as_ref().map_or(0, unequal);
            held
        };
        changed |= held.as_ref() != Some(&row);
        store.tickers.insert(row.symbol.clone(), row);
    }
    changed || !replaced.is_empty() || *unequal_tickers > 0
}

fn apply_catalogue(store: &mut AlgoStore, catalogue: Catalogue) {
    store.instrument_classifications = catalogue.classifications.map(|labels| {
        labels
            .into_iter()
            .filter_map(|label| {
                let market = catalogue.markets.get(label.market as usize)?;
                Some((market.symbol.clone(), label))
            })
            .collect()
    });
    store.markets = catalogue
        .markets
        .into_iter()
        .map(|market| (market.symbol.clone(), market))
        .collect();
    #[cfg(feature = "product-semantics")]
    {
        store.option_symbols = catalogue.option_symbols.into_iter().collect();
    }
    store.order_minimums = catalogue
        .order_minimums
        .into_iter()
        .map(|minimums| (minimums.symbol.clone(), minimums))
        .collect();
}

#[cfg(test)]
mod tests {
    use super::*;
    use safe_cex_engine::Store;
    use safe_cex_engine::model::{Limits, MinMax, Precision};

    /// One incremental read, checked against a store that reads everything.
    pub(super) fn read(
        store: &mut AlgoStore,
        engine: &Store,
        minimum: &dyn Fn(&Market, OrderType) -> OrderMinimum,
    ) -> Change {
        let snapshot = project(engine, minimum, store.engine_read);
        let change = apply(store, snapshot, Vec::new(), false);
        let mut whole = AlgoStore::default();
        apply(
            &mut whole,
            project(engine, minimum, None),
            Vec::new(),
            false,
        );
        whole.update_ids = store.update_ids;
        let rows = |store: &AlgoStore| {
            let mut tickers: Vec<_> = store.tickers.values().map(|t| format!("{t:?}")).collect();
            tickers.sort();
            tickers
        };
        assert_eq!(rows(store), rows(&whole));
        assert_eq!(store.markets, whole.markets);
        assert_eq!(store.order_minimums, whole.order_minimums);
        assert_eq!(
            store.instrument_classifications,
            whole.instrument_classifications
        );
        #[cfg(feature = "product-semantics")]
        assert_eq!(store.option_symbols, whole.option_symbols);
        let unequal = |store: &AlgoStore| store.engine_read.unwrap().unequal_tickers;
        assert_eq!(unequal(store), unequal(&whole));
        change
    }

    pub(super) fn ticker(symbol: &str, last: f64) -> Ticker {
        Ticker {
            symbol: symbol.into(),
            last,
            ..Default::default()
        }
    }

    #[test]
    fn a_read_carries_only_what_changed_and_equals_a_whole_read() {
        let mut engine = Store::default();
        let mut store = AlgoStore::default();
        let minimum = |market: &Market, _| OrderMinimum::of_market(market);
        engine.set_markets(vec![
            market("BTCUSDT"),
            market("ETHUSDT"),
            market("SOLUSDT"),
        ]);
        // Live data recovers rows before the seed, without a table replacement.
        engine.update_ticker("BTCUSDT", |t| t.last = 1.);
        assert!(read(&mut store, &engine, &minimum).tickers);
        engine.update_ticker("ETHUSDT", |t| t.last = 2.);
        assert!(read(&mut store, &engine, &minimum).tickers);
        engine.ensure_ticker("SOLUSDT");
        assert!(read(&mut store, &engine, &minimum).tickers, "an added row");

        engine.update_ticker("BTCUSDT", |t| t.last = 3.);
        let snapshot = project(&engine, &minimum, store.engine_read);
        assert!(snapshot.catalogue.is_none());
        assert!(!snapshot.all_tickers && snapshot.tickers.len() == 1);
        assert!(read(&mut store, &engine, &minimum).tickers);
        assert!(!read(&mut store, &engine, &minimum).tickers, "a quiet read");

        engine.update_ticker("BTCUSDT", |t| t.last = 4.);
        engine.update_ticker("BTCUSDT", |t| t.last = 3.);
        assert!(
            !read(&mut store, &engine, &minimum).tickers,
            "moved and back"
        );

        // A replaced table drops rows; of duplicate symbols the last one stands.
        engine.set_tickers(vec![ticker("ETHUSDT", 5.), ticker("ETHUSDT", 6.)]);
        assert!(read(&mut store, &engine, &minimum).tickers);
        engine.update_ticker_at(0, |t| t.last = 7.);
        read(&mut store, &engine, &minimum);
        assert_eq!(store.tickers["ETHUSDT"].last, 6.);

        engine.update_markets(|market| market.taker_fee = Some(0.1));
        assert!(!read(&mut store, &engine, &minimum).tickers);
        assert_eq!(store.markets["BTCUSDT"].taker_fee, Some(0.1));
        engine.set_markets(vec![market("ETHUSDT")]);
        read(&mut store, &engine, &minimum);
        assert_eq!(store.markets.len(), 1);
        #[cfg(feature = "product-semantics")]
        {
            engine.set_instrument_classifications(vec![InstrumentClassification {
                market: 0,
                symbol_type: Some("stock".into()),
                market_region: None,
                underlying_ticker: None,
            }]);
            read(&mut store, &engine, &minimum);
            assert!(store.instrument_classifications.is_some());
        }
    }

    #[test]
    fn a_ticker_holding_nan_counts_as_changed_on_every_read() {
        let mut engine = Store::default();
        let mut store = AlgoStore::default();
        let minimum = |market: &Market, _| OrderMinimum::of_market(market);
        engine.set_tickers(vec![ticker("BTCUSDT", 1.), ticker("ETHUSDT", 2.)]);
        read(&mut store, &engine, &minimum);
        engine.update_ticker("ETHUSDT", |t| t.funding_time = f64::NAN);
        assert!(read(&mut store, &engine, &minimum).tickers);
        assert!(read(&mut store, &engine, &minimum).tickers);
        engine.update_ticker("ETHUSDT", |t| t.funding_time = 1.);
        assert!(read(&mut store, &engine, &minimum).tickers);
        assert!(!read(&mut store, &engine, &minimum).tickers);
    }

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
            unified_account: false,
            second_positions: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            positions_requested_at: None,
            #[cfg(not(target_arch = "wasm32"))]
            positions_undated: 0,
            #[cfg(not(target_arch = "wasm32"))]
            positions_except: Vec::new(),
            tickers: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            quoted_at: Vec::new(),
            all_tickers: true,
            balance: Balance::default(),
            loaded: Loaded {
                balance: balance_loaded,
                orders: true,
                markets: true,
                tickers: true,
                positions: true,
                positions_complete: true,
                orders_stale: false,
                positions_stale: false,
            },
            #[cfg(not(target_arch = "wasm32"))]
            orders_stale_symbols: Vec::new(),
            coins: None,
            #[cfg(not(target_arch = "wasm32"))]
            currency_balances: None,
            account_orders_read_at: None,
            #[cfg(not(target_arch = "wasm32"))]
            exchange_time: Default::default(),
            #[cfg(not(target_arch = "wasm32"))]
            orders_read_covers: Vec::new(),
            #[cfg(feature = "ticker-interest")]
            stale_tickers: Vec::new(),
            mark: Store::default().read_mark(),
            catalogue: Some(Catalogue {
                markets: vec![market("BTCUSDT"), market("ETHUSDT")],
                order_minimums: Vec::new(),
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

    /// TEAL-1258: a list that names what it misses covers every other listed market.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_list_that_names_what_it_misses_covers_the_other_listed_markets() {
        let covers = |complete, loaded, names: &[&str]| {
            let mut read = Snapshot {
                positions_except: names.iter().map(|name| (*name).into()).collect(),
                ..snapshot(false, false)
            };
            (read.loaded.positions, read.loaded.positions_complete) = (loaded, complete);
            let mut store = AlgoStore::default();
            assert!(!store.positions_complete_for("BTCUSDT"), "nothing read");
            apply(&mut store, read, Vec::new(), false);
            ["BTCUSDT", "ETHUSDT", "NEWUSDT"].map(|symbol| store.positions_complete_for(symbol))
        };
        assert_eq!(covers(true, true, &[]), [true, true, true]);
        assert_eq!(covers(false, true, &["NEWUSDT"]), [true, true, false]);
        assert_eq!(covers(false, true, &["ETHUSDT"]), [true, false, false]);
        assert_eq!(covers(false, true, &[]), [false; 3], "misses it can't name");
        assert_eq!(covers(true, false, &[]), [false; 3], "not loaded");
    }

    /// TEAL-1577: judged by the engine's own time and by the connection, never by when it was read.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_price_is_current_only_from_the_connection_that_is_up() {
        use crate::PriceState::{Down, Up};
        use std::sync::{Arc, Mutex};
        let state = Arc::new(Mutex::new(Down));
        let link = state.clone();
        let mut store = AlgoStore {
            price_link: crate::PriceLink::new(move || *link.lock().unwrap()),
            ..AlgoStore::default()
        };
        let now = crate::executor::now_ms();
        let row = |symbol: &str| Ticker {
            symbol: symbol.into(),
            last: 1.0,
            ..Ticker::default()
        };
        let read = Snapshot {
            tickers: vec![row("MOVES"), row("QUIET"), row("EMPTY")],
            quoted_at: vec![now, now - 60_000.0, f64::NEG_INFINITY],
            ..snapshot(false, false)
        };
        apply(&mut store, read, Vec::new(), false);
        let since = |since| Up { since };
        for (link, old) in [
            (Down, ["QUIET", "EMPTY", "UNKNOWN"].as_slice()),
            (since(f64::NEG_INFINITY), &["EMPTY", "UNKNOWN"]),
            // Back after a drop: a symbol waits for its own price, not for any message.
            (since(now - 1_000.0), &["QUIET", "EMPTY", "UNKNOWN"]),
        ] {
            *state.lock().unwrap() = link;
            for symbol in ["MOVES", "QUIET", "EMPTY", "UNKNOWN"] {
                assert_eq!(
                    store.price_is_old(symbol),
                    old.contains(&symbol),
                    "{symbol} {link:?}"
                );
            }
        }
    }

    /// TEAL-1002: a first stop waits on this change, and most reads bring in no new row.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_causal_cover_notifies_algos_when_it_lands_and_when_it_is_withdrawn() {
        use safe_cex_engine::model::OrdersReadCover;
        let mut store = AlgoStore::default();
        let covered = |covers: &[OrdersReadCover]| Snapshot {
            orders_read_covers: covers.to_vec(),
            ..snapshot(false, false)
        };
        let btc = OrdersReadCover {
            token: "read-1".into(),
            symbols: Some(vec!["BTCUSDT".into()]),
        };
        apply(&mut store, covered(&[]), Vec::new(), false);
        for (covers, changed) in [
            (std::slice::from_ref(&btc), true),
            (std::slice::from_ref(&btc), false),
            (&[], true),
        ] {
            let change = apply(&mut store, covered(covers), Vec::new(), false);
            assert_eq!(change.orders_read, changed);
            assert!(!change.orders);
            assert_eq!(store.orders_read_covers, covers);
        }
    }

    /// The same price seen again is news to an algo that was waiting for it.
    #[cfg(feature = "ticker-interest")]
    #[test]
    fn a_ticker_that_is_no_longer_stale_notifies_algos_at_an_unchanged_price() {
        let mut store = AlgoStore::default();
        for (stale, notified) in [(true, false), (false, true), (false, false)] {
            let mut read = snapshot(true, true);
            read.stale_tickers = stale.then(|| "BTCUSDT".into()).into_iter().collect();
            let change = apply(&mut store, read, Vec::new(), false);
            assert_eq!(change.tickers, notified, "stale {stale}");
        }
    }

    /// An incremental read that carries no row says nothing about the price's age.
    #[cfg(feature = "ticker-interest")]
    #[test]
    fn a_price_that_grows_old_without_a_write_is_stale_on_an_unchanged_read() {
        let mut engine = Store::default();
        engine.set_markets(vec![market("BTCUSDT")]);
        engine.set_tickers(vec![Ticker {
            id: "BTCUSDT".into(),
            symbol: "BTCUSDT".into(),
            last: 100.,
            ..Ticker::default()
        }]);
        let minimum = |market: &Market, _| OrderMinimum::of_market(market);
        let mut store = AlgoStore::default();
        read(&mut store, &engine, &minimum);
        for (stale, notified) in [(true, false), (true, false), (false, true), (true, false)] {
            let mut unchanged = project(&engine, &minimum, store.engine_read);
            assert!(unchanged.tickers.is_empty() && !unchanged.all_tickers);
            assert!(unchanged.catalogue.is_none());
            unchanged.stale_tickers = stale.then(|| "BTCUSDT".into()).into_iter().collect();
            let change = apply(&mut store, unchanged, Vec::new(), false);
            assert_eq!(store.is_stale("BTCUSDT"), stale);
            assert_eq!(change.tickers, notified, "stale {stale}");
            assert_eq!(store.tickers["BTCUSDT"].last, 100.);
        }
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
            let change = read(&mut store, &engine, &minimum);
            assert_eq!(store.account_orders_read_at, expected);
            assert_eq!(change.orders_read, advanced);
            assert!(!change.orders);
        }
    }
}

#[cfg(test)]
mod review_b {
    use super::tests::read;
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
        read(&mut store, &engine, &raw);
        let change = read(&mut store, &engine, &raw);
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
        read(&mut store, &engine, &raw);
        assert!(store.is_option("BTC-27DEC26-100000-C"));
        assert!(store.is_option("BTC-27DEC26-90000-P"));
        assert!(!store.is_option("BTC-27DEC26") && !store.is_option("BTCUSDT"));
    }

    /// TEAL-1091: tickers alone are no balance change, even beside a NaN, which equals nothing.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn only_a_changed_balance_is_a_balance_change() {
        use safe_cex_engine::model::CurrencyBalance;
        let mut engine = safe_cex_engine::Store::default();
        let mut store = AlgoStore::default();
        let raw = |market: &Market, _| OrderMinimum::of_market(market);
        let of = |total: f64| Balance {
            total,
            ..Balance::default()
        };
        let row = |total: f64| CurrencyBalance {
            currency: "USDC".into(),
            balance: of(total),
        };
        engine.set_tickers(vec![super::tests::ticker("BTCUSDT", 1.)]);
        assert!(!read(&mut store, &engine, &raw).balance, "none loaded");
        engine.set_balance(of(f64::NAN));
        assert!(read(&mut store, &engine, &raw).balance, "loaded");
        engine.set_currency_balances(vec![row(f64::NAN)]);
        assert!(read(&mut store, &engine, &raw).balance, "listed");
        engine.update_ticker("BTCUSDT", |t| t.last = 2.);
        let change = read(&mut store, &engine, &raw);
        assert!(change.tickers && !change.balance);
        engine.set_currency_balances(vec![row(5.)]);
        assert!(read(&mut store, &engine, &raw).balance, "a row");
        engine.set_balance(of(5.));
        assert!(read(&mut store, &engine, &raw).balance, "the total");
        engine.set_currency_balances(vec![]);
        assert!(read(&mut store, &engine, &raw).balance, "a dropped row");
        assert!(!read(&mut store, &engine, &raw).balance, "a quiet read");
    }

    #[test]
    fn currency_balances_reach_the_algo_store_and_a_reset_clears_them() {
        use safe_cex_engine::model::CurrencyBalance;
        let mut engine = safe_cex_engine::Store::default();
        let mut store = AlgoStore::default();
        let raw = |market: &Market, _| OrderMinimum::of_market(market);
        read(&mut store, &engine, &raw);
        assert_eq!(store.currency_balances, None, "never reported");
        let usdc = vec![CurrencyBalance {
            currency: "USDC".into(),
            balance: Balance {
                total: 5.,
                ..Balance::default()
            },
        }];
        engine.set_currency_balances(usdc.clone());
        read(&mut store, &engine, &raw);
        assert_eq!(store.currency_balances, Some(usdc));
        engine.set_currency_balances(vec![]);
        read(&mut store, &engine, &raw);
        assert_eq!(store.currency_balances, Some(vec![]));
        engine.reset_account();
        read(&mut store, &engine, &raw);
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
        read(&mut store, &engine, &venue);
        let minimums = &store.order_minimums["BTCUSDT"];
        assert_eq!(minimums.of_kind(OrderType::Market).amount, 0.01);
        assert_eq!(minimums.of_kind(OrderType::Limit).amount, 0.002);
        assert_eq!(minimums.of_kind(OrderType::StopLoss).amount, 0.002);
    }
}
