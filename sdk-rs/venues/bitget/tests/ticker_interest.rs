//! Tickers stream by interest once the host names one (TEAL-943); the other rows come from
//! the bulk read every 5 s, or every 2 s while a list of every market is open.
mod support;

use safe_cex_engine::model::StopTriggerType;
use safe_cex_engine::protective_amend::fresh_reference;
use safe_cex_engine::ticker_interest::TickerInterest;
use safe_cex_engine::{Command, Event, SocketId, VenueAction};
use safe_cex_venue_bitget::Product;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use support::{FixtureOptions as Options, Harness};

/// Catalogue order: socket `i % 3` carries the i-th while all stream, `1 + i % 2` by interest.
const BASES: [&str; 9] = [
    "BTC", "ETH", "SOL", "XRP", "ADA", "DOT", "LTC", "BCH", "BNB",
];
const PRODUCTS: [Product; 3] = [Product::Usdt, Product::Usdc, Product::Inverse];
const EMPTY: &str = r#"{"code":"00000","data":null}"#;

fn quote(product: Product) -> &'static str {
    match product {
        Product::Usdt => "USDT",
        Product::Usdc => "USDC",
        Product::Inverse => "USD",
    }
}

fn native(product: Product) -> &'static str {
    match product {
        Product::Usdt => "USDT-FUTURES",
        Product::Usdc => "USDC-FUTURES",
        Product::Inverse => "COIN-FUTURES",
    }
}

fn contracts(product: Product) -> String {
    let rows: Vec<_> = BASES
        .iter()
        .map(|base| {
            json!({"symbol":format!("{base}{}", quote(product)),"baseCoin":base,"quoteCoin":quote(product),
                "symbolStatus":"normal","minTradeUSDT":"5","pricePlace":"1","priceEndStep":"1",
                "sizeMultiplier":"0.001","minTradeNum":"0.001","maxOrderQty":"120","maxLever":"125"})
        })
        .collect();
    json!({"code":"00000","data":rows}).to_string()
}

fn row(product: Product, base: &str, last: &str) -> Value {
    json!({"symbol":format!("{base}{}", quote(product)),"lastPr":last,"markPrice":last,"indexPrice":last,
        "bidPr":last,"askPr":last,"change24h":"0.02","changeUtc24h":"0.01","fundingRate":"0.0001",
        "baseVolume":"1","quoteVolume":"1"})
}

fn tickers(product: Product, last: &str) -> String {
    let rows: Vec<_> = BASES.iter().map(|base| row(product, base, last)).collect();
    json!({"code":"00000","data":rows}).to_string()
}

fn only(list: &[&str]) -> TickerInterest {
    TickerInterest::Symbols(list.iter().map(|base| format!("{base}USDT")).collect())
}

fn all(visible: &[&str]) -> TickerInterest {
    TickerInterest::All(visible.iter().map(|base| format!("{base}USDT")).collect())
}

fn name(h: &mut Harness, interest: TickerInterest) {
    h.command(Command::SetTickerInterest { interest });
}

struct Setup {
    options: Options,
    interest: Option<TickerInterest>,
}

/// An engine with its catalogue, first bulk read and public sockets in. `interest` is named
/// before anything loads, as a host does at startup.
fn open(setup: Setup) -> Harness {
    let product = setup.options.product;
    let mut h = Harness::started(setup.options);
    if let Some(interest) = setup.interest {
        name(&mut h, interest);
    }
    h.respond("/contracts", 200, &contracts(product));
    h.respond("/market/tickers", 200, &tickers(product, "100"));
    for (socket, url) in h.sockets.clone() {
        if url.ends_with("/public") {
            h.event(Event::WsOpened { socket });
        }
    }
    h
}

fn signed_in() -> Options {
    Options {
        key: Some("key".into()),
        secret: Some("secret".into()),
        passphrase: Some("pass".into()),
        ..Options::default()
    }
}

/// A Classic account with nothing open.
fn account(interest: Option<TickerInterest>) -> Harness {
    let mut h = open(Setup {
        options: signed_in(),
        interest,
    });
    h.respond(
        "/account/settings",
        200,
        r#"{"code":"40084","msg":"Classic Account mode","data":null}"#,
    );
    h.respond("/all-position", 200, r#"{"code":"00000","data":[]}"#);
    h.respond("/account/accounts", 200, support::ACCOUNT);
    h.orders(r#"{"code":"00000","data":{"entrustedList":[],"endId":""}}"#);
    h.login();
    h
}

/// The live socket each base's ticker is subscribed on.
fn carriers(h: &Harness) -> BTreeMap<String, SocketId> {
    let mut live = BTreeMap::new();
    for (socket, text) in &h.sent {
        if h.closed.contains(socket) {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        for topic in message["args"].as_array().into_iter().flatten() {
            if topic["channel"] != "ticker" {
                continue;
            }
            let base = topic["instId"].as_str().unwrap()[..3].to_owned();
            match message["op"].as_str() {
                Some("subscribe") => {
                    assert!(
                        live.insert(base, *socket).is_none(),
                        "subscribed twice: {text}"
                    );
                }
                Some("unsubscribe") => assert_eq!(live.remove(&base), Some(*socket), "{text}"),
                _ => unreachable!(),
            }
        }
    }
    live
}

fn streaming(h: &Harness) -> BTreeSet<String> {
    carriers(h).into_keys().collect()
}

fn feed_sockets(h: &Harness) -> Vec<SocketId> {
    let public = h
        .socket_contexts
        .iter()
        .filter(|(_, url, _)| url.ends_with("/public"));
    public.map(|(socket, ..)| *socket).collect()
}

fn public_socket(h: &Harness, base: &str) -> SocketId {
    carriers(h)[base]
}

/// The newest socket of a feed.
fn feed(h: &Harness, role: &str) -> SocketId {
    let mut sockets = h.socket_contexts.iter().rev();
    sockets
        .find(|(_, _, context)| format!("{context:?}").contains(&format!("\"{role}\"")))
        .unwrap_or_else(|| panic!("no {role} in {:?}", h.socket_contexts))
        .0
}

fn set(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(|base| (*base).to_owned()).collect()
}

fn tick(h: &mut Harness, base: &str, last: &str) {
    let socket = public_socket(h, base);
    let mut data = row(Product::Usdt, base, last);
    let symbol = data.as_object_mut().unwrap().remove("symbol");
    data["instId"] = symbol.unwrap();
    data["nextFundingTime"] = json!("9999999999999");
    let text = json!({"action":"snapshot","arg":{"instType":"USDT-FUTURES","channel":"ticker",
        "instId":format!("{base}USDT")},"data":[data]});
    h.event(Event::WsMessage {
        socket,
        text: &text.to_string(),
    });
}

fn last(h: &Harness, base: &str) -> f64 {
    let ticker = h.engine.store().ticker(&format!("{base}USDT"));
    ticker.expect("ticker").last
}

/// Fires every timer due within `ms`, with the sockets answering pings.
fn advance(h: &mut Harness, ms: f64) {
    let until = h.now + ms;
    loop {
        let next = h.timers.iter().copied().filter(|(_, at)| *at <= until);
        let Some((timer, at)) = next.min_by(|a, b| a.1.total_cmp(&b.1)) else {
            break;
        };
        h.timers.retain(|(known, _)| *known != timer);
        h.now = h.now.max(at);
        h.event(Event::TimerFired { timer });
        for (socket, _) in h.sockets.clone() {
            if !h.closed.contains(&socket) {
                h.event(Event::WsMessage {
                    socket,
                    text: "pong",
                });
            }
        }
    }
    h.now = until;
}

fn bulk_reads(h: &Harness) -> usize {
    let reads = h.requests.iter();
    reads.filter(|r| r.url.contains("/market/tickers")).count()
}

#[test]
fn every_ticker_streams_until_a_host_names_an_interest() {
    for product in PRODUCTS {
        let mut h = open(Setup {
            options: Options {
                product,
                ..Options::default()
            },
            interest: None,
        });
        assert_eq!(streaming(&h), set(&BASES), "{product:?}");
        advance(&mut h, 60_000.0);
        assert_eq!(bulk_reads(&h), 0, "nothing is read again while all stream");
        assert!(h.engine.stale_tickers(h.now).is_empty());
    }
}

#[test]
fn a_set_named_at_startup_is_all_that_streams_for_every_product() {
    for product in PRODUCTS {
        let h = open(Setup {
            options: Options {
                product,
                ..Options::default()
            },
            interest: Some(TickerInterest::Symbols(vec![format!(
                "ETH{}",
                quote(product)
            )])),
        });
        assert_eq!(streaming(&h), set(&["ETH"]), "{product:?}");
        let subscribe = h.sent.iter().find(|(_, text)| text.contains("ticker"));
        assert!(subscribe.unwrap().1.contains(native(product)));
    }
}

#[test]
fn growth_streams_at_once_and_a_released_symbol_lingers_thirty_seconds() {
    let mut h = account(Some(only(&["BTC"])));
    name(&mut h, only(&["BTC", "SOL"]));
    assert_eq!(streaming(&h), set(&["BTC", "SOL"]));
    name(&mut h, only(&["BTC"]));
    advance(&mut h, 29_000.0);
    assert_eq!(streaming(&h), set(&["BTC", "SOL"]), "still lingering");
    advance(&mut h, 2_000.0);
    assert_eq!(streaming(&h), set(&["BTC"]));
}

#[test]
fn narrowing_a_running_engine_keeps_what_streamed_for_a_while() {
    let mut h = account(None);
    let sent = h.sent.len();
    name(&mut h, only(&["ETH"]));
    assert_eq!(h.sent.len(), sent, "nothing moves at once");
    advance(&mut h, 31_000.0);
    assert_eq!(streaming(&h), set(&["ETH"]));
}

#[test]
fn a_list_opened_and_closed_quickly_never_streams_every_market() {
    let mut h = account(Some(only(&["BTC"])));
    advance(&mut h, 5_000.0);
    h.respond("/market/tickers", 200, &tickers(Product::Usdt, "101"));
    let sent = h.sent.len();
    for _ in 0..5 {
        name(&mut h, all(&[]));
        name(&mut h, only(&["BTC"]));
    }
    assert_eq!(h.sent.len(), sent, "no topic moves");
    assert_eq!(
        bulk_reads(&h),
        0,
        "and no read goes out under 2 s after the last"
    );
}

#[test]
fn an_open_list_streams_only_the_rows_on_screen_and_reads_the_rest_every_two_seconds() {
    let mut h = account(Some(only(&["BTC"])));
    advance(&mut h, 5_000.0);
    h.respond("/market/tickers", 200, &tickers(Product::Usdt, "101"));
    name(&mut h, all(&["BTC", "XRP"]));
    advance(&mut h, 1_900.0);
    assert_eq!(streaming(&h), set(&["BTC", "XRP"]));
    assert_eq!(bulk_reads(&h), 0);
    for price in ["102", "103", "104"] {
        advance(&mut h, 2_000.0);
        assert_eq!(bulk_reads(&h), 1, "{price}");
        h.respond("/market/tickers", 200, &tickers(Product::Usdt, price));
        assert_eq!(last(&h, "DOT"), price.parse::<f64>().unwrap());
    }
    // Scrolling moves the visible rows.
    name(&mut h, all(&["BTC", "ADA"]));
    advance(&mut h, 3_000.0);
    h.respond("/market/tickers", 200, &tickers(Product::Usdt, "105"));
    assert_eq!(streaming(&h), set(&["BTC", "XRP", "ADA"]));
    name(&mut h, only(&["BTC"]));
    advance(&mut h, 31_000.0);
    assert_eq!(streaming(&h), set(&["BTC"]));
}

#[test]
fn topic_changes_close_together_go_out_together() {
    let mut h = account(Some(only(&[])));
    name(&mut h, only(&["BTC"]));
    let sent = h.sent.len();
    for list in [&["XRP"][..], &["XRP", "ETH"], &["XRP", "ETH", "SOL"]] {
        name(&mut h, only(list));
    }
    advance(&mut h, 2_900.0);
    assert_eq!(h.sent.len(), sent, "Bitget counts messages, not channels");
    advance(&mut h, 200.0);
    assert_eq!(h.sent.len(), sent + 2, "one message on each socket");
    assert_eq!(streaming(&h), set(&["BTC", "XRP", "ETH", "SOL"]));
}

#[test]
fn a_row_nobody_declared_is_read_every_five_seconds() {
    let mut h = account(Some(only(&["BTC"])));
    tick(&mut h, "BTC", "200");
    for price in ["101", "102"] {
        advance(&mut h, 5_000.0);
        assert_eq!(bulk_reads(&h), 1);
        h.respond("/market/tickers", 200, &tickers(Product::Usdt, price));
        assert_eq!(last(&h, "ETH"), price.parse::<f64>().unwrap());
        assert_eq!(last(&h, "BTC"), 200.0, "the stream owns its row");
    }
    let store = h.engine.store();
    let eth = store.ticker("ETHUSDT").unwrap();
    assert_eq!((eth.mark, eth.index), (102.0, 102.0));
    assert_eq!(eth.percentage, 2.0, "the stream's own 24 h change");
    let fresh = fresh_reference(store, "ETHUSDT", StopTriggerType::LastPrice, h.now);
    assert!(fresh.is_none(), "a bulk row is shown, never traded on");
}

#[test]
fn a_tick_during_a_bulk_read_beats_it() {
    let mut h = account(Some(only(&["BTC"])));
    advance(&mut h, 5_000.0);
    tick(&mut h, "BTC", "200");
    h.respond("/market/tickers", 200, &tickers(Product::Usdt, "101"));
    assert_eq!(last(&h, "BTC"), 200.0);
    assert_eq!(last(&h, "ETH"), 101.0);
}

#[test]
fn a_bulk_row_without_a_price_keeps_the_stored_one() {
    let mut h = account(Some(only(&["BTC"])));
    advance(&mut h, 5_000.0);
    let body = json!({"code":"00000","data":[row(Product::Usdt, "ETH", "0"), row(Product::Usdt, "SOL", "7"),
        {"symbol":"XRPUSDT","bidPr":"9"}, {"symbol":"NEWUSDT","lastPr":"3"}]});
    h.respond("/market/tickers", 200, &body.to_string());
    assert_eq!(last(&h, "ETH"), 100.0);
    assert_eq!(last(&h, "SOL"), 7.0);
    assert_eq!(last(&h, "XRP"), 100.0);
    assert_eq!(h.engine.store().tickers().len(), BASES.len());
}

#[test]
fn failed_bulk_reads_warn_once_space_out_and_recover() {
    let mut h = account(Some(only(&["BTC"])));
    let warned = |h: &Harness| {
        let logs = h.logs.iter();
        logs.filter(|log| log.contains("Failed to refresh Bitget tickers"))
            .count()
    };
    advance(&mut h, 5_000.0);
    h.respond(
        "/market/tickers",
        429,
        r#"{"code":"429","msg":"Too Many Requests"}"#,
    );
    advance(&mut h, 9_000.0);
    assert_eq!(bulk_reads(&h), 0, "10 s after one failure");
    advance(&mut h, 1_500.0);
    h.respond("/market/tickers", 500, "nope");
    assert_eq!(warned(&h), 1);
    assert!(h.startup_failures.is_empty());
    advance(&mut h, 20_500.0);
    h.respond("/market/tickers", 200, &tickers(Product::Usdt, "105"));
    assert_eq!(last(&h, "ETH"), 105.0);
    advance(&mut h, 5_000.0);
    assert_eq!(bulk_reads(&h), 1, "back to every 5 s");
}

#[test]
fn a_position_or_order_in_an_unwatched_symbol_streams_until_it_is_gone() {
    let mut h = account(Some(only(&["BTC"])));
    let order = |status: &str| {
        json!({"arg":{"channel":"orders"},"action":"snapshot","data":[{"orderId":"9","symbol":"SOLUSDT","size":"2",
            "baseVolume":"0","price":"90","side":"buy","orderType":"limit","status":status}]})
        .to_string()
    };
    h.private_message(&order("live"));
    assert_eq!(streaming(&h), set(&["BTC", "SOL"]));
    let position = |total: &str| {
        let data = json!([{"instId":"XRPUSDT","symbol":"XRPUSDT","holdSide":"long","total":total,"openPriceAvg":"90",
                "markPrice":"100","leverage":"20","unrealizedPL":"10","marginSize":"50","marginMode":"crossed",
                "posMode":"one_way_mode","uTime":if total == "0" {"300"} else {"200"}}]);
        json!({"arg":{"channel":"positions"},"action":"update","data":data}).to_string()
    };
    h.private_message(&position("1"));
    advance(&mut h, 3_000.0);
    assert_eq!(streaming(&h), set(&["BTC", "SOL", "XRP"]));
    h.private_message(&order("canceled"));
    h.private_message(&position("0"));
    advance(&mut h, 31_000.0);
    assert_eq!(streaming(&h), set(&["BTC"]));
}

#[test]
fn an_open_book_or_candle_feed_streams_its_ticker() {
    let mut h = account(Some(only(&[])));
    h.command(Command::SubscribeOrderBook {
        symbol: "ADAUSDT".into(),
    });
    let candles = |on: bool| {
        let (symbol, interval) = ("DOTUSDT".into(), safe_cex_engine::model::Interval::M1);
        if on {
            Command::SubscribeCandles { symbol, interval }
        } else {
            Command::UnsubscribeCandles { symbol, interval }
        }
    };
    h.command(candles(true));
    advance(&mut h, 3_000.0);
    assert_eq!(streaming(&h), set(&["ADA", "DOT"]));
    h.command(candles(false));
    advance(&mut h, 31_000.0);
    assert_eq!(streaming(&h), set(&["ADA"]));
}

#[test]
fn a_reconnect_subscribes_only_the_interest_and_stops_trusting_the_old_row() {
    let mut h = account(Some(only(&["BTC", "XRP", "ETH"])));
    for base in ["BTC", "XRP", "ETH"] {
        tick(&mut h, base, "200");
    }
    let socket = public_socket(&h, "BTC");
    h.closed.push(socket);
    h.event(Event::WsClosed { socket, code: 1006 });
    advance(&mut h, 6_000.0);
    h.respond("/market/tickers", 200, &tickers(Product::Usdt, "150"));
    assert_eq!(last(&h, "BTC"), 150.0, "a closed socket owns no row");
    assert_eq!(last(&h, "ETH"), 200.0, "another socket still does");
    let redialled = feed(&h, "secondary-1");
    assert_ne!(redialled, socket);
    name(&mut h, only(&["BTC", "ETH"]));
    h.event(Event::WsOpened { socket: redialled });
    assert_eq!(streaming(&h), set(&["BTC", "ETH", "XRP"]), "XRP lingers");
    assert_eq!(feed_sockets(&h).len(), 4);
}

#[test]
fn a_public_engine_that_names_nothing_streams_and_reads_nothing() {
    let mut h = open(Setup {
        options: Options {
            public_data_only: true,
            ..Options::default()
        },
        interest: Some(only(&[])),
    });
    advance(&mut h, 120_000.0);
    assert_eq!(streaming(&h), set(&[]));
    assert_eq!(bulk_reads(&h), 0);
    name(&mut h, only(&["BTC"]));
    assert_eq!(bulk_reads(&h), 1, "a named symbol means a reader");
}

#[test]
fn a_refused_ticker_topic_is_retried_while_wanted() {
    let mut h = account(Some(only(&["ETH"])));
    let refuse = r#"{"event":"error","code":30016,"msg":"param error","arg":{"instType":"USDT-FUTURES","channel":"ticker","instId":"ETHUSDT"}}"#;
    let socket = public_socket(&h, "ETH");
    h.event(Event::WsMessage {
        socket,
        text: refuse,
    });
    let sent = h.sent.len();
    advance(&mut h, 1_000.0);
    let retry = &h.sent[sent..];
    let retry: Vec<_> = retry
        .iter()
        .filter(|(_, text)| text.contains("ETHUSDT"))
        .collect();
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].0, socket);
}

#[test]
fn a_named_ticker_never_uses_the_socket_books_and_candles_need() {
    let h = account(Some(only(&BASES)));
    let primary = feed(&h, "primary");
    assert_eq!(streaming(&h), set(&BASES));
    assert!(!carriers(&h).values().any(|socket| *socket == primary));
    // One that streamed there before anything was named leaves when it is released.
    let mut h = account(None);
    let primary = feed(&h, "primary");
    name(&mut h, only(&["BTC"]));
    advance(&mut h, 31_000.0);
    assert_eq!(public_socket(&h, "BTC"), primary, "not moved for nothing");
    name(&mut h, only(&[]));
    advance(&mut h, 34_000.0);
    name(&mut h, only(&["BTC"]));
    advance(&mut h, 3_000.0);
    assert_ne!(public_socket(&h, "BTC"), primary);
}

#[test]
fn a_symbol_whose_socket_closed_moves_off_the_primary() {
    let mut h = account(None);
    name(&mut h, only(&["BTC"]));
    advance(&mut h, 31_000.0);
    let primary = feed(&h, "primary");
    h.closed.push(primary);
    h.event(Event::WsClosed {
        socket: primary,
        code: 1006,
    });
    advance(&mut h, 3_000.0);
    assert_eq!(public_socket(&h, "BTC"), feed(&h, "secondary-1"));
}

fn read(h: &mut Harness, command: u32, symbol: &str) {
    h.command(Command::Venue {
        command,
        action: VenueAction::ReadTicker {
            symbol: symbol.into(),
        },
    });
}

#[test]
fn an_algo_reads_a_stale_ticker_and_streams_it_for_a_while() {
    let mut h = account(Some(only(&["BTC"])));
    tick(&mut h, "BTC", "200");
    advance(&mut h, 5_100.0);
    assert!(
        h.engine
            .stale_tickers(h.now)
            .contains(&"ETHUSDT".to_owned())
    );
    assert!(
        !h.engine
            .stale_tickers(h.now)
            .contains(&"BTCUSDT".to_owned())
    );
    read(&mut h, 5, "BTCUSDT");
    assert_eq!(h.done.pop(), Some((5, Ok("null".into()))), "live: no read");
    read(&mut h, 6, "ETHUSDT");
    advance(&mut h, 250.0);
    assert_eq!(streaming(&h), set(&["BTC", "ETH"]));
    let request = h.take("/market/ticker?symbol=ETHUSDT&productType=usdt-futures");
    let body = json!({"code":"00000","data":[row(Product::Usdt, "ETH", "111")]}).to_string();
    h.reply(request.id, 200, &body);
    assert_eq!(h.done.pop(), Some((6, Ok("null".into()))));
    let fresh = fresh_reference(
        h.engine.store(),
        "ETHUSDT",
        StopTriggerType::LastPrice,
        h.now,
    );
    assert_eq!(fresh, Some(111.0));
    // The bulk read that was already out is older than this price.
    h.respond("/market/tickers", 200, &tickers(Product::Usdt, "101"));
    assert_eq!(last(&h, "ETH"), 111.0);
    advance(&mut h, 31_000.0);
    assert_eq!(streaming(&h), set(&["BTC"]));
}

#[test]
fn an_algo_read_without_an_answer_fails_and_stores_nothing() {
    for (status, body) in [
        (500, "nope".to_owned()),
        (200, EMPTY.to_owned()),
        (
            200,
            json!({"code":"00000","data":[row(Product::Usdt, "BTC", "9")]}).to_string(),
        ),
        (
            200,
            json!({"code":"00000","data":[row(Product::Usdt, "ETH", "0")]}).to_string(),
        ),
    ] {
        let mut h = account(Some(only(&["BTC"])));
        advance(&mut h, 5_100.0);
        read(&mut h, 6, "ETHUSDT");
        h.respond("/market/ticker?", status, &body);
        let (_, result) = h.done.pop().expect("answered");
        assert!(
            result
                .unwrap_err()
                .contains("Couldn't read the current ETHUSDT price from Bitget")
        );
        assert_eq!(last(&h, "ETH"), 100.0);
    }
}

fn trailing_order(h: &mut Harness, symbol: &str) {
    let order = json!({"symbol":symbol,"type":"trailing_stop_market","side":"sell","amount":0.01,"price":190.0});
    h.command(Command::PlaceOrders {
        command: 73,
        orders: vec![serde_json::from_value(order).unwrap()],
    });
}

fn trailing(h: &mut Harness, symbol: &str) {
    trailing_order(h, symbol);
    h.respond(
        &format!("/account/account?symbol={symbol}"),
        200,
        r#"{"code":"00000","data":{"marginMode":"crossed","posMode":"one_way_mode","crossedMarginLeverage":"10"}}"#,
    );
}

#[test]
fn a_trailing_stop_on_an_unstreamed_symbol_is_measured_from_a_fresh_price() {
    let mut h = account(Some(only(&["BTC"])));
    advance(&mut h, 5_100.0);
    trailing(&mut h, "ETHUSDT");
    let post = |h: &Harness| {
        h.requests
            .iter()
            .any(|r| r.url.contains("place-plan-order"))
    };
    assert!(!post(&h), "the store's 100 would trail the wrong distance");
    let body = json!({"code":"00000","data":[row(Product::Usdt, "ETH", "200")]}).to_string();
    h.respond("/market/ticker?symbol=ETHUSDT", 200, &body);
    let request = h.take("place-plan-order");
    let sent: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(sent["callbackRatio"], "5", "10 below 200");
}

#[test]
fn a_trailing_stop_whose_price_cannot_be_read_is_not_sent() {
    let mut h = account(Some(only(&["BTC"])));
    advance(&mut h, 5_100.0);
    trailing(&mut h, "ETHUSDT");
    h.respond("/market/ticker?symbol=ETHUSDT", 200, EMPTY);
    let (_, result) = h.done.pop().expect("answered");
    assert!(result.unwrap_err().contains("so the order wasn't sent"));
    assert_eq!(
        h.failures[0].outcome,
        Some(safe_cex_engine::Outcome::NotSent)
    );
    assert!(
        !h.requests
            .iter()
            .any(|r| r.url.contains("place-plan-order"))
    );
}

#[test]
fn a_trailing_stop_on_a_live_ticker_or_without_an_interest_reads_no_price() {
    for interest in [None, Some(only(&["ETH"]))] {
        let mut h = account(interest);
        tick(&mut h, "ETH", "200");
        advance(&mut h, 4_000.0);
        trailing(&mut h, "ETHUSDT");
        h.take("place-plan-order");
    }
}

#[test]
fn a_funding_time_the_stream_left_behind_stays_until_it_passes() {
    for (time, kept) in [("9999999999999", 9_999_999_999_999.0), ("1010000", 0.0)] {
        let mut h = account(Some(only(&["BTC", "ETH"])));
        let text = json!({"action":"snapshot","arg":{"instType":"USDT-FUTURES","channel":"ticker","instId":"ETHUSDT"},
            "data":[{"instId":"ETHUSDT","lastPr":"200","nextFundingTime":time}]});
        let socket = public_socket(&h, "ETH");
        h.event(Event::WsMessage {
            socket,
            text: &text.to_string(),
        });
        name(&mut h, only(&["BTC"]));
        for _ in 0..7 {
            advance(&mut h, 5_000.0);
            h.respond("/market/tickers", 200, &tickers(Product::Usdt, "101"));
        }
        let eth = h.engine.store().ticker("ETHUSDT").unwrap();
        assert_eq!((eth.last, eth.funding_time), (101.0, kept));
    }
}

#[test]
fn a_unified_account_trailing_stop_is_measured_from_a_fresh_price_too() {
    let mut h = open(Setup {
        options: signed_in(),
        interest: Some(only(&["BTC"])),
    });
    let settings = r#"{"code":"00000","data":{"holdMode":"one_way_mode"}}"#;
    let empty = r#"{"code":"00000","data":{"list":[]}}"#;
    h.respond("/account/settings", 200, settings);
    h.respond("/current-position", 200, empty);
    h.respond(
        "/account/assets",
        200,
        r#"{"code":"00000","data":{"accountEquity":"1000","effEquity":"1000","unrealisedPnl":"0"}}"#,
    );
    h.respond("/unfilled-orders", 200, empty);
    while h
        .requests
        .iter()
        .any(|r| r.url.contains("/unfilled-strategy-orders"))
    {
        h.respond(
            "/unfilled-strategy-orders",
            200,
            r#"{"code":"00000","data":[]}"#,
        );
    }
    h.login();
    assert_eq!(streaming(&h), set(&["BTC"]));
    advance(&mut h, 5_100.0);
    trailing_order(&mut h, "ETHUSDT");
    while h
        .requests
        .iter()
        .any(|r| r.url.contains("/account/settings"))
    {
        h.respond("/account/settings", 200, settings);
    }
    let body = json!({"code":"00000","data":[row(Product::Usdt, "ETH", "200")]}).to_string();
    h.respond("/market/ticker?symbol=ETHUSDT", 200, &body);
    let request = h.take("/place-strategy-order");
    let sent: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(sent["trailingStopParams"][0]["trailVariance"], "10");
}

#[test]
fn a_frame_fed_engine_named_an_interest_opens_and_reads_nothing_but_an_old_price() {
    let mut source = account(None);
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    let mut h =
        Harness::started_configure(signed_in(), false, |engine| engine.set_frame_fed().unwrap());
    h.respond("/contracts", 200, &contracts(Product::Usdt));
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    h.collect();
    name(&mut h, all(&["BTC"]));
    advance(&mut h, 20_000.0);
    assert!(h.sockets.is_empty() && bulk_reads(&h) == 0);
    // No frame named ETH's margin mode, so the order reads it too (TEAL-1489).
    trailing(&mut h, "ETHUSDT");
    let body = json!({"code":"00000","data":[row(Product::Usdt, "ETH", "200")]}).to_string();
    h.respond("/market/ticker?symbol=ETHUSDT", 200, &body);
    let request = h.take("place-plan-order");
    assert!(
        request
            .body
            .as_deref()
            .unwrap()
            .contains(r#""callbackRatio":"5""#)
    );
}

/// A page whose worker has read no coin's setting, and the worker's whole state, which a later
/// frame brings again.
fn page_without_settings() -> (Harness, Vec<u8>) {
    let mut source = account(None);
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    let mut h =
        Harness::started_configure(signed_in(), false, |engine| engine.set_frame_fed().unwrap());
    h.respond("/contracts", 200, &contracts(Product::Usdt));
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    h.collect();
    name(&mut h, all(&["BTC"]));
    advance(&mut h, 20_000.0);
    (h, frame)
}
const ISOLATED: &str = r#"{"code":"00000","data":{"marginMode":"isolated","posMode":"one_way_mode","isolatedLongLever":"7","isolatedShortLever":"7"}}"#;
fn margin_mode(h: &mut Harness, path: &str) -> Vec<Value> {
    let mut modes = vec![];
    while h.requests.iter().any(|r| r.url.contains(path)) {
        let sent: Value = serde_json::from_str(h.take(path).body.as_deref().unwrap()).unwrap();
        modes.push(sent["marginMode"].clone());
    }
    modes
}

#[test]
fn a_frame_that_does_not_know_a_coin_cannot_take_back_the_setting_the_page_read() {
    // A trailing order waits for a fresh price after the setting.
    let (mut h, frame) = page_without_settings();
    trailing_order(&mut h, "ETHUSDT");
    h.respond("/account/account?symbol=ETHUSDT", 200, ISOLATED);
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    h.collect();
    let body = json!({"code":"00000","data":[row(Product::Usdt, "ETH", "200")]}).to_string();
    h.respond("/market/ticker?symbol=ETHUSDT", 200, &body);
    assert_eq!(margin_mode(&mut h, "place-plan-order"), ["isolated"]);
    // The next order on the coin needs no second read.
    h.engine.apply_frame(h.now, &frame, true).unwrap();
    h.collect();
    let setting = h.engine.store().setting("ETHUSDT").unwrap();
    assert_eq!(setting.leverage, 7.0);
    assert!(
        h.engine
            .store()
            .setting("ETHUSDT")
            .unwrap()
            .margin_type
            .is_some()
    );

    // The first coin of a batch waits while the second one is read.
    let (mut h, frame) = page_without_settings();
    let orders = ["ETHUSDT", "SOLUSDT"].map(|symbol| {
        serde_json::from_value(
            json!({"symbol":symbol,"type":"limit","side":"buy","amount":1,"price":90}),
        )
        .unwrap()
    });
    h.command(Command::PlaceOrders {
        command: 74,
        orders: orders.into(),
    });
    for symbol in ["ETHUSDT", "SOLUSDT"] {
        h.respond(&format!("/account/account?symbol={symbol}"), 200, ISOLATED);
        if symbol == "ETHUSDT" {
            h.engine.apply_frame(h.now, &frame, true).unwrap();
            h.collect();
        }
    }
    assert_eq!(margin_mode(&mut h, "batch-place-order"), ["isolated"]);
}

#[test]
fn a_position_names_its_coins_margin_mode_so_a_close_reads_nothing() {
    let (mut h, _) = page_without_settings();
    let mut position = Harness::classic().engine.store().positions()[0].clone();
    position.symbol = "ETHUSDT".into();
    position.margin_type = Some(safe_cex_engine::model::MarginType::Isolated);
    h.engine.store_mut().set_positions(vec![position]);
    let close =
        json!({"symbol":"ETHUSDT","type":"market","side":"sell","amount":1,"reduceOnly":true});
    h.command(Command::PlaceOrders {
        command: 75,
        orders: vec![serde_json::from_value(close).unwrap()],
    });
    assert!(
        h.requests
            .iter()
            .all(|r| !r.url.contains("/account/account?"))
    );
    assert_eq!(margin_mode(&mut h, "batch-place-order"), ["isolated"]);
}

#[test]
fn an_hour_of_changes_stays_under_the_allowance_and_a_held_symbol_still_streams() {
    let mut h = account(Some(only(&["BTC"])));
    let socket = public_socket(&h, "BTC");
    let messages = |h: &Harness| {
        h.sent
            .iter()
            .filter(|(to, text)| *to == socket && text != "ping")
            .count()
    };
    // BTC, SOL and ADA share a socket. Each is named for 3 s in every 36 s, so it is dropped and
    // subscribed again every time: some 600 messages an hour.
    let mut sent = vec![messages(&h)];
    for step in 0..2_400 {
        name(
            &mut h,
            match step % 12 {
                0 => only(&["BTC"]),
                4 => only(&["SOL"]),
                8 => only(&["ADA"]),
                _ => only(&[]),
            },
        );
        advance(&mut h, 3_000.0);
        sent.push(messages(&h));
    }
    let hours = sent.windows(1_201).map(|hour| hour[1_200] - hour[0]);
    let most = hours.max().unwrap();
    assert!((180..=230).contains(&most), "{most} messages in one hour");

    // The next change to go out takes what the last minute refilled.
    let before = messages(&h);
    for step in 0.. {
        name(&mut h, only(&[["BTC", "SOL", "ADA"][step / 4 % 3]]));
        advance(&mut h, 3_000.0);
        if messages(&h) > before {
            break;
        }
    }

    // Spent: a named symbol waits on its bulk price and counts as old.
    let (waiting, held) = ("LTC", "BNB");
    name(&mut h, only(&[waiting]));
    advance(&mut h, 6_000.0);
    assert!(!streaming(&h).contains(waiting));
    assert!(
        h.engine
            .stale_tickers(h.now)
            .contains(&format!("{waiting}USDT"))
    );
    // What the account holds does not wait, though the host named it before.
    name(&mut h, only(&[waiting, held]));
    h.private_message(
        &json!({"arg":{"channel":"orders"},"action":"snapshot","data":[{"orderId":"9","symbol":format!("{held}USDT"),
            "size":"2","baseVolume":"0","price":"90","side":"buy","orderType":"limit","status":"live"}]})
        .to_string(),
    );
    advance(&mut h, 3_000.0);
    assert!(streaming(&h).contains(held));
    assert!(!streaming(&h).contains(waiting));
    // The allowance refills on its own; nothing has to change for the rest to follow.
    advance(&mut h, 15.0 * 60_000.0);
    assert!(streaming(&h).contains(waiting));
}

#[test]
fn a_page_engine_agrees_with_its_worker_on_which_prices_are_live() {
    let mut worker = account(Some(only(&["BTC"])));
    tick(&mut worker, "BTC", "200");
    advance(&mut worker, 250.0);
    let snapshot = worker.engine.snapshot_frame(worker.now).to_vec();
    let mut page =
        Harness::started_configure(signed_in(), false, |engine| engine.set_frame_fed().unwrap());
    page.respond("/contracts", 200, &contracts(Product::Usdt));
    page.now = worker.now;
    page.engine.apply_frame(page.now, &snapshot, true).unwrap();
    let follow = |worker: &mut Harness, page: &mut Harness| {
        page.now = worker.now;
        if let Some(frame) = worker.engine.take_frame_owned(worker.now, false) {
            page.engine.apply_frame(page.now, &frame, false).unwrap();
        }
    };
    let stale = |h: &Harness, base: &str| h.engine.ticker_stale(&format!("{base}USDT"), h.now);
    follow(&mut worker, &mut page);
    assert!(
        stale(&page, "ETH"),
        "a bulk row is old the moment it arrives"
    );

    // A quiet market whose stream is up stays live; a bulk row just delivered does not become so.
    advance(&mut worker, 20_000.0);
    worker.respond("/market/tickers", 200, &tickers(Product::Usdt, "101"));
    follow(&mut worker, &mut page);
    assert_eq!(last(&page, "ETH"), 101.0);
    for h in [&worker, &page] {
        assert!(!stale(h, "BTC") && stale(h, "ETH"));
        let last = StopTriggerType::LastPrice;
        assert_eq!(
            fresh_reference(h.engine.store(), "ETHUSDT", last, h.now),
            None
        );
    }

    // The stream moves to ETH, and the page follows without being told.
    name(&mut worker, only(&["ETH"]));
    advance(&mut worker, 40_000.0);
    tick(&mut worker, "ETH", "102");
    advance(&mut worker, 6_000.0);
    follow(&mut worker, &mut page);
    for h in [&worker, &page] {
        assert!(stale(h, "BTC") && !stale(h, "ETH"));
    }
}
