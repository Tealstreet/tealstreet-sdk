//! TEAL-1400: no exchange is sent an opening order larger than the entered size, whatever its
//! contract size or step, linear or inverse. Each exchange states its own step in order units.
use safe_cex_engine::model::{Limits, Market, MinMax, OrderType, PlaceOrderOpts, Precision};
use safe_cex_engine::order_minimum::round_openings_down;
use safe_cex_engine::store::Store;
use safe_cex_engine::{Engine, Venue};
use safe_cex_venues::{EngineOptions, Visit, build, supported};

const VENUES: &[&str] = &[
    "apexomni",
    "asterdex",
    "backpack",
    "binance",
    "binanceinverse",
    "binanceoptions",
    "binancepm",
    "binancespot",
    "bingx",
    "bingxspot",
    "bitget",
    "bitgetinverse",
    "bitgetusdc",
    "bitunix",
    "blofin",
    "bybit",
    "bybitinverse",
    "bybitspot",
    "coinbase",
    "coinbasespot",
    "cryptocom",
    "derive",
    "grvt",
    "hyperliquid",
    "hyperliquidspot",
    "kraken",
    "krakenspot",
    "kucoin",
    "kucoinspot",
    "lighter",
    "mexc",
    "okx",
    "okxspot",
    "orderly",
    "paradex",
    "phemex",
    "polymarket",
    "txflow",
    "weex",
    "woo",
];

fn market(contract: Option<f64>, inverse: bool, amount: f64) -> Market {
    Market {
        id: "BTC_USDT".into(),
        symbol: "BTCUSDT".into(),
        pretty_symbol: None,
        base: "BTC".into(),
        quote: "USDT".into(),
        active: true,
        precision: Precision {
            amount,
            price: 0.01,
        },
        limits: Limits {
            amount: MinMax {
                min: amount,
                max: 1e12,
            },
            leverage: MinMax {
                min: 1.0,
                max: 10.0,
            },
            price: None,
        },
        contract_size: contract,
        is_expiring: None,
        is_inverse: Some(inverse),
        is_spot: None,
        is_perpetual: None,
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }
}

fn order(kind: &str, amount: f64, reduce_only: bool) -> PlaceOrderOpts {
    serde_json::from_value(serde_json::json!({
        "symbol": "BTCUSDT", "type": kind, "side": "buy", "amount": amount, "price": 100,
        "reduceOnly": reduce_only,
    }))
    .unwrap()
}

struct Sizes<'a>(&'a str);
impl Visit for Sizes<'_> {
    type Output = usize;
    fn visit<V: Venue + 'static>(self, engine: Engine<V>) -> usize {
        let (name, venue) = (self.0, engine.venue());
        assert!(venue.rounds_openings_down(), "{name}");
        let mut checked = 0;
        for contract in [
            None,
            Some(0.0001),
            Some(0.01),
            Some(1.0),
            Some(100.0),
            Some(1000.0),
        ] {
            for inverse in [false, true] {
                for amount in [0.0001, 0.01, 0.1, 1.0, 10.0] {
                    // MEXC publishes its step in coins and takes contracts.
                    let published = match contract {
                        Some(size) if name == "mexc" => amount * size,
                        _ => amount,
                    };
                    let mut store = Store::default();
                    store.set_markets(vec![market(contract, inverse, published)]);
                    let minimum =
                        |market: &Market, kind: OrderType| venue.order_minimum(market, kind);
                    for kind in ["limit", "market", "conditional"] {
                        let step = venue
                            .order_minimum(
                                store.market("BTCUSDT").unwrap(),
                                order(kind, 1.0, false).kind,
                            )
                            .step;
                        for lots in [1.0, 1.5, 2.999, 3.0, 17.25, 1234.56] {
                            let entered = lots * step;
                            let of = format!("{name} {kind} {contract:?} {inverse} {entered}");
                            let mut rows = [order(kind, entered, false)];
                            round_openings_down(&store, &mut rows, minimum);
                            let sent = rows[0].amount;
                            assert!(sent <= entered * (1.0 + 1e-12), "{of}: sent {sent}");
                            assert!(sent > entered - step * (1.0 + 1e-9), "{of}: sent {sent}");
                            assert!(
                                round_openings_down(&store, &mut rows, minimum).is_empty(),
                                "{of}"
                            );
                            assert_eq!(rows[0].amount.to_bits(), sent.to_bits(), "{of}");

                            let mut closing = [order(kind, entered, true)];
                            assert!(round_openings_down(&store, &mut closing, minimum).is_empty());
                            assert_eq!(closing[0].amount.to_bits(), entered.to_bits(), "{of}");
                            checked += 1;
                        }
                    }
                }
            }
        }
        checked
    }
}

fn public(name: &str) -> EngineOptions {
    // TxFlow has no mainnet.
    serde_json::from_value(serde_json::json!({
        "publicDataOnly": true, "testnet": name == "txflow",
    }))
    .unwrap()
}

#[test]
fn no_exchange_is_sent_an_opening_order_larger_than_entered() {
    let mut built = 0;
    for name in VENUES.iter().copied().filter(|name| supported(name)) {
        let entropy = safe_cex_engine::test_support::seeded_entropy(1400);
        let checked = build(name, public(name), Some(entropy), Sizes(name))
            .unwrap_or_else(|error| panic!("{name}: {}", error.message));
        assert!(checked > 0, "{name}");
        built += 1;
    }
    assert!(built > 0);
}

/// Its step is in coins while its orders go out in contracts (TEAL-1113).
#[test]
#[cfg(feature = "bitrue")]
fn bitrue_is_the_only_exception() {
    struct Rounds;
    impl Visit for Rounds {
        type Output = bool;
        fn visit<V: Venue + 'static>(self, engine: Engine<V>) -> bool {
            engine.venue().rounds_openings_down()
        }
    }
    let entropy = safe_cex_engine::test_support::seeded_entropy(1400);
    assert!(!build("bitrue", public("bitrue"), Some(entropy), Rounds).unwrap());
}
