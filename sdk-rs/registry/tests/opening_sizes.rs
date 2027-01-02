//! TEAL-1400: no exchange is sent an opening order larger than the entered size, whatever its
//! contract size or step, linear or inverse. Each exchange states its own step in order units.
//! A size of which nothing is left is refused by the engine before any exchange sees it.
use safe_cex_engine::command::decode_command;
use safe_cex_engine::model::{
    Limits, Market, MinMax, OrderSide, OrderType, PlaceOrderOpts, Precision,
};
use safe_cex_engine::order_minimum::round_openings_down;
use safe_cex_engine::store::Store;
use safe_cex_engine::{Action, Command, Engine, Event, Notice, Outcome, Venue};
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
        // a venue that turns this off must also leave `takes_sized_orders` in hosts/server/src/http.rs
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

/// The refusal of `command`, which must leave nothing to send.
fn refused_unsent<V: Venue>(engine: &mut Engine<V>, command: Command, of: &str) -> String {
    engine.handle(1000.0, Event::Command(command));
    let actions = safe_cex_engine::test_support::prepared_actions(engine, 1000.0);
    let mut reason = None;
    for action in &actions {
        match action {
            Action::Notice(Notice::CommandFailed { error, .. }) => {
                assert_eq!(error.outcome, Some(Outcome::NotSent), "{of}");
                reason = Some(error.message.to_string());
            }
            Action::Notice(_) => {}
            other => panic!("{of}: {other:?}"),
        }
    }
    reason.unwrap_or_else(|| panic!("{of}: not refused: {actions:?}"))
}

struct Nothing<'a>(&'a str);
impl Visit for Nothing<'_> {
    type Output = usize;
    fn visit<V: Venue + 'static>(self, mut engine: Engine<V>) -> usize {
        let name = self.0;
        engine
            .store_mut()
            .set_markets(vec![market(Some(1.0), false, 0.01)]);
        let _ = engine.drain_actions().count();
        let mut command = 0;
        for kind in ["limit", "market", "stop_market", "take_profit_market"] {
            for close in [false, true] {
                for reduce_only in [false, true] {
                    let of = format!("{name} {kind} close {close} reduceOnly {reduce_only}");
                    let mut tiny = order(kind, 1.0, reduce_only);
                    tiny.side = OrderSide::Sell;
                    tiny.close = Some(close);
                    let step = engine
                        .venue()
                        .order_minimum(engine.store().market("BTCUSDT").unwrap(), tiny.kind)
                        .step;
                    tiny.amount = step * 0.3;
                    // Attached legs must not take over a size of which nothing is left. On an order
                    // that only reduces, or where a market has none, they are refused in their own words.
                    if matches!(kind, "limit" | "market") {
                        let mut legs = tiny.clone();
                        (legs.stop_loss, legs.take_profit) = (Some(110.0), Some(90.0));
                        command += 1;
                        let orders = vec![legs];
                        let place = Command::PlaceOrders { command, orders };
                        let reason = refused_unsent(&mut engine, place, &of);
                        let size = reason.starts_with("Order size ");
                        let untied = reason.contains("attach a stop-loss or take-profit");
                        assert!(close || reduce_only || untied || size, "{of}: {reason}");
                    }
                    let mut whole = tiny.clone();
                    whole.amount = step * 1000.0;
                    for orders in [vec![tiny.clone()], vec![whole, tiny]] {
                        command += 1;
                        let place = Command::PlaceOrders { command, orders };
                        let reason = refused_unsent(&mut engine, place, &of);
                        // There the size of a close stop counts for nothing, and only the missing
                        // key stops it.
                        let ignored = close
                            && matches!(kind, "stop_market" | "take_profit_market")
                            && ["binance", "binanceinverse", "bingx"].contains(&name);
                        assert_ne!(reason.starts_with("Order size "), ignored, "{of}: {reason}");
                    }
                }
            }
        }
        command as usize
    }
}

#[test]
fn no_exchange_is_sent_an_order_of_which_nothing_is_left() {
    let mut built = 0;
    for name in VENUES
        .iter()
        .copied()
        .chain(["bitrue"])
        .filter(|name| supported(name))
    {
        let entropy = safe_cex_engine::test_support::seeded_entropy(1400);
        let checked = build(name, public(name), Some(entropy), Nothing(name))
            .unwrap_or_else(|error| panic!("{name}: {}", error.message));
        assert_eq!(checked, 40, "{name}");
        built += 1;
    }
    assert!(built > 0);
}

struct Sized<'a>(&'a str);
impl Visit for Sized<'_> {
    type Output = usize;
    fn visit<V: Venue + 'static>(self, engine: Engine<V>) -> usize {
        let (name, venue) = (self.0, engine.venue());
        let rules = safe_cex_engine::order_size::Rules {
            minimum: &|market: &Market, kind: OrderType| venue.order_minimum(market, kind),
            sizes: venue.size_rules(),
            quantity_units: venue.capabilities().quantity_units as u32,
        };
        let mut checked = 0;
        for contract in [None, Some(0.0001), Some(0.01), Some(1.0), Some(100.0)] {
            for inverse in [false, true] {
                for amount in [0.0001, 0.01, 0.1, 1.0, 10.0] {
                    let published = match contract {
                        Some(size) if name == "mexc" => amount * size,
                        _ => amount,
                    };
                    let mut store = Store::default();
                    let mut listed = market(contract, inverse, published);
                    // Some exchanges list the minimum in coins: keep it below every size here.
                    listed.limits.amount.min = 1e-12;
                    store.set_markets(vec![listed]);
                    for kind in ["limit", "market"] {
                        let listed = store.market("BTCUSDT").unwrap();
                        let step = venue
                            .order_minimum(listed, order(kind, 1.0, false).kind)
                            .step;
                        for lots in [1000.0, 1000.5, 2999.999, 17000.25] {
                            // What a form does today: the coins or dollars, over the contract size.
                            let value = lots * step * contract.unwrap_or(1.0);
                            let of = format!("{name} {kind} {contract:?} {inverse} {value}");
                            let mut old = [order(kind, value / contract.unwrap_or(1.0), false)];
                            round_openings_down(&store, &mut old, |market, kind| {
                                venue.order_minimum(market, kind)
                            });
                            let unit = if inverse { "quote" } else { "base" };
                            let json = serde_json::json!({
                                "symbol": "BTCUSDT", "type": kind, "side": "buy", "price": 100,
                                "size": {"unit": unit, "value": value},
                            });
                            let json = serde_json::json!({
                                "op": "placeOrders", "command": 1, "orders": [json],
                            });
                            let command = decode_command(&json.to_string()).unwrap();
                            let Command::PlaceSizedOrders { orders, .. } = command else {
                                panic!("{of}: not sized")
                            };
                            let (new, told) = rules.resolve(&store, orders).expect(&of);
                            let gap = (new[0].amount - old[0].amount).abs();
                            assert!(gap <= old[0].amount * 1e-12, "{of}: {new:?} {old:?}");
                            let mut again = [new[0].clone()];
                            assert!(
                                round_openings_down(&store, &mut again, |market, kind| {
                                    venue.order_minimum(market, kind)
                                })
                                .is_empty(),
                                "{of}: the size is final"
                            );
                            assert!(told[0].sent <= value * (1.0 + 1e-12), "{of}: {told:?}");
                            checked += 1;
                        }
                    }
                }
            }
        }
        checked
    }
}

/// The new input and the old one give the same order, so the same request, on every exchange.
#[test]
fn a_size_in_coins_or_dollars_is_the_amount_a_form_works_out_today() {
    for name in VENUES.iter().copied().filter(|name| supported(name)) {
        let entropy = safe_cex_engine::test_support::seeded_entropy(1400);
        let checked = build(name, public(name), Some(entropy), Sized(name))
            .unwrap_or_else(|error| panic!("{name}: {}", error.message));
        assert_eq!(checked, 400, "{name}");
    }
}

/// On Spot no sized order asks for more than was entered, and one with nothing left is refused.
#[test]
fn a_sized_spot_exit_never_asks_for_more_than_entered() {
    struct SpotExit<'a>(&'a str);
    impl Visit for SpotExit<'_> {
        type Output = ();
        fn visit<V: Venue + 'static>(self, engine: Engine<V>) {
            let (name, venue) = (self.0, engine.venue());
            let rules = safe_cex_engine::order_size::Rules {
                minimum: &|market: &Market, kind: OrderType| venue.order_minimum(market, kind),
                sizes: venue.size_rules(),
                quantity_units: venue.capabilities().quantity_units as u32,
            };
            let mut listed = market(None, false, 0.01);
            listed.is_spot = Some(true);
            let mut store = Store::default();
            store.set_markets(vec![listed]);
            for kind in ["stop_market", "take_profit_market", "trailing_stop_market"] {
                let listed = store.market("BTCUSDT").unwrap();
                let step = venue
                    .order_minimum(listed, order(kind, 1.0, false).kind)
                    .step;
                for (steps, sent) in [
                    (0.6, None),
                    (0.99, None),
                    (1.6, Some(1.0)),
                    (5.6, Some(5.0)),
                ] {
                    let json = serde_json::json!({
                        "op": "placeOrders", "command": 1, "orders": [{
                            "symbol": "BTCUSDT", "type": kind, "side": "sell", "price": 90,
                            "size": {"unit": "base", "value": steps * step},
                        }],
                    });
                    let command = decode_command(&json.to_string()).unwrap();
                    let Command::PlaceSizedOrders { orders, .. } = command else {
                        panic!("{name}: not sized")
                    };
                    let resolved = rules.resolve(&store, orders);
                    let of = format!("{name} {kind} {steps}: {resolved:?}");
                    match (resolved, sent) {
                        (Ok((orders, _)), Some(sent)) => {
                            assert!((orders[0].amount / step - sent).abs() < 1e-9, "{of}");
                        }
                        (Err(error), None) => {
                            assert_eq!(error.outcome, Some(Outcome::NotSent), "{of}");
                        }
                        _ => panic!("{of}"),
                    }
                }
            }
        }
    }
    for name in VENUES.iter().copied().filter(|name| supported(name)) {
        let entropy = safe_cex_engine::test_support::seeded_entropy(1400);
        build(name, public(name), Some(entropy), SpotExit(name))
            .unwrap_or_else(|error| panic!("{name}: {}", error.message));
    }
}

/// Every exchange reads the new input through its engine, and refuses it unsent.
#[test]
fn a_sized_order_or_amend_of_which_nothing_is_left_is_refused_everywhere() {
    struct Tiny<'a>(&'a str);
    impl Visit for Tiny<'_> {
        type Output = ();
        fn visit<V: Venue + 'static>(self, mut engine: Engine<V>) {
            let name = self.0;
            let mut listed = market(Some(1.0), false, 0.01);
            listed.is_inverse = Some(false);
            engine.store_mut().set_markets(vec![listed]);
            let _ = engine.drain_actions().count();
            let size = r#""size":{"unit":"base","value":1e-9}"#;
            for json in [
                format!(
                    r#"{{"op":"placeOrders","command":1,"orders":[{{"symbol":"BTCUSDT","type":"stop_market","side":"sell","price":90,{size}}}]}}"#
                ),
                format!(
                    r#"{{"op":"amendOrderSize","command":2,"id":"1","symbol":"BTCUSDT",{size}}}"#
                ),
            ] {
                let command = decode_command(&json).unwrap();
                let reason = refused_unsent(&mut engine, command, name);
                let known = engine.venue().rounds_openings_down();
                let wanted = if known {
                    "Order size "
                } else {
                    "Orders sized in coins"
                };
                assert!(reason.starts_with(wanted), "{name}: {reason}");
            }
        }
    }
    for name in VENUES
        .iter()
        .copied()
        .chain(["bitrue"])
        .filter(|name| supported(name))
    {
        let entropy = safe_cex_engine::test_support::seeded_entropy(1400);
        build(name, public(name), Some(entropy), Tiny(name))
            .unwrap_or_else(|error| panic!("{name}: {}", error.message));
    }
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
