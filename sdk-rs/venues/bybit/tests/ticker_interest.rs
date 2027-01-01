//! Linear, inverse and spot tickers stream by interest once the host names one
//! (TEAL-943); until then, and under `All`, every listed ticker streams.
mod support;

use safe_cex_engine::model::{OrderSide, OrderStatus, OrderType};
use safe_cex_engine::protective_amend::fresh_reference;
use safe_cex_engine::ticker_interest::TickerInterest;
use safe_cex_engine::{Command, Event, VenueAction, model::StopTriggerType};
use safe_cex_venue_bybit::Variant;
use std::collections::BTreeSet;
use support::{Harness, Options};

const EMPTY: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":""}}"#;
const VARIANTS: [Variant; 3] = [Variant::Linear, Variant::Inverse, Variant::Spot];

fn feed(variant: Variant) -> &'static str {
    match variant {
        Variant::Inverse => "/v5/public/inverse",
        Variant::Spot => "/v5/public/spot",
        _ => "/v5/public/linear",
    }
}

/// `BTCUSDT` or, for inverse, `BTCUSD`.
fn sym(variant: Variant, base: &str) -> String {
    format!(
        "{base}{}",
        if variant.is_inverse() { "USD" } else { "USDT" }
    )
}

fn native(variant: Variant, text: &str) -> String {
    let text = with_sol(text);
    if !variant.is_inverse() {
        return text;
    }
    text.replace("BTCUSDT", "BTCUSD")
        .replace("ETHUSDT", "ETHUSD")
        .replace("SOLUSDT", "SOLUSD")
        .replace("LinearPerpetual", "InversePerpetual")
        .replace("\"USDT\"", "\"USD\"")
        .replace("1190.000", "10")
        .replace("0.001", "1")
}

/// A signed-in engine with its public feed open. `interest` is named before the
/// feed opens, as a host does at startup.
fn ready(variant: Variant, interest: Option<TickerInterest>) -> Harness {
    let mut h = Harness::started(Options {
        variant,
        key: Some("key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    if let Some(interest) = interest {
        h.command(Command::SetTickerInterest { interest });
    }
    for (path, body) in [
        ("/v5/account/info", support::ACCOUNT_INFO.to_owned()),
        ("/v5/account/fee-rate", EMPTY.to_owned()),
        ("status=PreLaunch", EMPTY.to_owned()),
        (
            "/v5/market/instruments-info",
            native(variant, support::INSTRUMENTS),
        ),
        ("/v5/market/tickers", native(variant, support::TICKERS)),
    ] {
        if h.has_request(path) {
            h.respond(path, 200, &body);
        }
    }
    for path in [feed(variant), "/v5/private"] {
        let socket = h.socket(path).expect("socket");
        h.event(Event::WsOpened { socket });
    }
    h.message(
        "/v5/private",
        r#"{"success":true,"ret_msg":"","op":"auth","conn_id":"c"}"#,
    );
    h.flush_subscriptions();
    h
}

/// Time passing on healthy sockets, where only BTC, the anchor, is busy enough to tick.
fn run(h: &mut Harness, variant: Variant, ms: f64) {
    let until = h.now + ms;
    while h.now < until {
        h.advance((until - h.now).min(5_000.0));
        if streaming(h, variant).contains("BTC") {
            snapshot(h, variant, &sym(variant, "BTC"), "66000");
        }
        for path in [feed(variant), "/v5/private"] {
            if h.socket(path).is_some() {
                h.message(path, r#"{"success":true,"ret_msg":"pong","op":"ping"}"#);
            }
        }
    }
}

/// The last ticker subscribes and unsubscribes, in order.
fn moves(h: &Harness, variant: Variant) -> Vec<String> {
    let mut sent = h.sent_on(feed(variant));
    sent.retain(|text| text.contains("tickers."));
    sent
}

fn symbols(list: &[String]) -> TickerInterest {
    TickerInterest::Symbols(list.to_vec())
}

fn name(h: &mut Harness, interest: TickerInterest) {
    h.command(Command::SetTickerInterest { interest });
    h.flush_subscriptions();
}

/// The bases whose ticker is live on the feed's current socket.
fn streaming(h: &Harness, variant: Variant) -> BTreeSet<String> {
    let mut live = BTreeSet::new();
    for text in h.sent_on(feed(variant)) {
        let message: serde_json::Value = serde_json::from_str(&text).unwrap();
        for topic in message["args"].as_array().into_iter().flatten() {
            let Some(symbol) = topic.as_str().unwrap().strip_prefix("tickers.") else {
                continue;
            };
            let base = symbol[..3].to_owned();
            match message["op"].as_str() {
                Some("subscribe") => assert!(live.insert(base), "subscribed twice: {text}"),
                Some("unsubscribe") => assert!(live.remove(&base), "not subscribed: {text}"),
                _ => unreachable!(),
            }
        }
    }
    live
}

/// `list`, beside the busiest market that keeps a feed with anything on it alive.
fn bases(list: &[&str]) -> BTreeSet<String> {
    let anchor = (!list.is_empty()).then_some("BTC");
    list.iter()
        .copied()
        .chain(anchor)
        .map(str::to_owned)
        .collect()
}

/// The support fixtures' BTC and ETH, and ETH's rows again as SOL.
fn with_sol(body: &str) -> String {
    let mut body: serde_json::Value = serde_json::from_str(body).unwrap();
    let list = body["result"]["list"].as_array_mut().unwrap();
    let eth = list.iter().find(|row| row["symbol"] == "ETHUSDT").unwrap();
    let sol = eth.to_string().replace("ETH", "SOL");
    list.push(serde_json::from_str(&sol).unwrap());
    body.to_string()
}

fn snapshot(h: &mut Harness, variant: Variant, symbol: &str, last: &str) {
    h.message(
        feed(variant),
        &format!(
            r#"{{"topic":"tickers.{symbol}","type":"snapshot","data":{{"symbol":"{symbol}","lastPrice":"{last}","markPrice":"{last}","indexPrice":"{last}"}}}}"#
        ),
    );
}

fn position(h: &mut Harness, symbol: &str, size: &str) {
    let side = if size == "0" { "" } else { "Buy" };
    let category = if symbol.ends_with("USD") {
        "inverse"
    } else {
        "linear"
    };
    h.message(
        "/v5/private",
        &format!(
            r#"{{"topic":"position","data":[{{"category":"{category}","symbol":"{symbol}","side":"{side}","size":"{size}","entryPrice":"3000","avgPrice":"3000","positionValue":"3000","unrealisedPnl":"0","leverage":"10","positionIdx":0}}]}}"#
        ),
    );
    h.flush_subscriptions();
}

/// The latest open refresh read, answered with ETH and SOL at `price` and BTC at 1.
fn refresh(h: &mut Harness, variant: Variant, price: &str) {
    let body = native(variant, support::TICKERS)
        .replace("\"3000.00\"", &format!("\"{price}\""))
        .replace("\"66666.60\"", "\"1\"");
    h.respond("/v5/market/tickers", 200, &body);
}

fn last(h: &Harness, symbol: &str) -> f64 {
    h.engine.store().ticker(symbol).unwrap().last
}

#[test]
fn every_ticker_streams_until_a_host_names_an_interest() {
    for variant in VARIANTS {
        let mut h = ready(variant, None);
        assert_eq!(
            streaming(&h, variant),
            bases(&["ETH", "SOL"]),
            "{variant:?}"
        );
        // Today's hosts already send this list for options; it must never narrow perps.
        h.command(Command::SetTickerSymbols {
            symbols: vec![sym(variant, "ETH")],
        });
        run(&mut h, variant, 120_000.0);
        assert_eq!(
            streaming(&h, variant),
            bases(&["ETH", "SOL"]),
            "{variant:?}"
        );
        assert!(
            !h.has_request("/v5/market/tickers"),
            "{variant:?}: no refresh"
        );
    }
}

#[test]
fn a_named_interest_subscribes_growth_now_and_releases_the_rest_later() {
    for variant in VARIANTS {
        let (btc, eth) = (sym(variant, "ETH"), sym(variant, "SOL"));
        let mut h = ready(variant, Some(symbols(std::slice::from_ref(&btc))));
        assert_eq!(streaming(&h, variant), bases(&["ETH"]), "{variant:?}");
        name(&mut h, symbols(&[eth, "NOTLISTED".into()]));
        assert_eq!(
            streaming(&h, variant),
            bases(&["ETH", "SOL"]),
            "{variant:?}"
        );
        run(&mut h, variant, 29_000.0);
        assert_eq!(
            streaming(&h, variant),
            bases(&["ETH", "SOL"]),
            "{variant:?}"
        );
        run(&mut h, variant, 2_000.0);
        assert_eq!(streaming(&h, variant), bases(&["SOL"]), "{variant:?}");
        name(&mut h, symbols(&[]));
        run(&mut h, variant, 31_000.0);
        assert_eq!(
            streaming(&h, variant),
            bases(&[]),
            "{variant:?}: empty is not all"
        );
    }
}

#[test]
fn a_list_opened_and_closed_quickly_moves_no_subscription() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&["ETHUSDT".into()])));
    name(&mut h, TickerInterest::default());
    assert_eq!(streaming(&h, v), bases(&["ETH", "SOL"]));
    let sent = moves(&h, v).len();
    for _ in 0..5 {
        name(&mut h, symbols(&["ETHUSDT".into()]));
        run(&mut h, v, 3_000.0);
        name(&mut h, TickerInterest::default());
    }
    assert_eq!(moves(&h, v).len(), sent);
    name(&mut h, symbols(&["ETHUSDT".into()]));
    run(&mut h, v, 31_000.0);
    assert_eq!(streaming(&h, v), bases(&["ETH"]));
}

/// What broke in February 2026 (f17b440592d, reverted by fbc55201f7c): rows outside the
/// active set kept their startup price for good, because nothing said a list was open.
#[test]
fn an_opened_list_is_priced_by_one_read_and_then_streams_every_row() {
    for variant in VARIANTS {
        let (btc, eth) = (sym(variant, "ETH"), sym(variant, "SOL"));
        let mut h = ready(variant, Some(symbols(std::slice::from_ref(&btc))));
        snapshot(&mut h, variant, &btc, "70000");
        name(&mut h, TickerInterest::default());
        refresh(&mut h, variant, "3100");
        assert_eq!(
            last(&h, &eth),
            3100.0,
            "{variant:?}: seeded before its stream"
        );
        assert_eq!(
            last(&h, &btc),
            70_000.0,
            "{variant:?}: a live row keeps its stream"
        );
        snapshot(&mut h, variant, &eth, "3200");
        assert_eq!(last(&h, &eth), 3200.0, "{variant:?}");
        run(&mut h, variant, 120_000.0);
        assert!(
            !h.has_request("/v5/market/tickers"),
            "{variant:?}: all stream"
        );
    }
}

#[test]
fn a_seed_never_overwrites_a_row_the_stream_delivered_first() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    name(&mut h, TickerInterest::default());
    snapshot(&mut h, v, "SOLUSDT", "3200");
    refresh(&mut h, v, "3100");
    assert_eq!(last(&h, "SOLUSDT"), 3200.0);
}

#[test]
fn a_row_nobody_declared_is_read_every_thirty_seconds() {
    for variant in VARIANTS {
        let eth = sym(variant, "SOL");
        let mut h = ready(variant, Some(symbols(&[sym(variant, "ETH")])));
        for price in ["3100", "3200"] {
            assert!(!h.has_request("/v5/market/tickers"), "{variant:?}");
            run(&mut h, variant, 30_000.0);
            refresh(&mut h, variant, price);
            assert_eq!(last(&h, &eth), price.parse::<f64>().unwrap(), "{variant:?}");
        }
        // A failed read is reported and the next one still runs.
        run(&mut h, variant, 30_000.0);
        h.respond("/v5/market/tickers", 503, "unavailable");
        run(&mut h, variant, 30_000.0);
        refresh(&mut h, variant, "3300");
        assert_eq!(last(&h, &eth), 3300.0, "{variant:?}");
    }
}

#[test]
fn a_refreshed_row_without_a_price_keeps_the_stored_one() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&["ETHUSDT".into()])));
    run(&mut h, v, 30_000.0);
    refresh(&mut h, v, "3100");
    for empty in ["", "0"] {
        run(&mut h, v, 30_000.0);
        refresh(&mut h, v, empty);
        assert_eq!(last(&h, "SOLUSDT"), 3100.0, "{empty:?}");
    }
}

#[test]
fn a_position_in_an_unwatched_symbol_streams_from_its_first_event_until_it_closes() {
    for variant in [Variant::Linear, Variant::Inverse] {
        let eth = sym(variant, "SOL");
        let mut h = ready(variant, Some(symbols(&[sym(variant, "ETH")])));
        position(&mut h, &eth, "1");
        assert_eq!(
            streaming(&h, variant),
            bases(&["ETH", "SOL"]),
            "{variant:?}"
        );
        run(&mut h, variant, 300_000.0);
        assert_eq!(
            streaming(&h, variant),
            bases(&["ETH", "SOL"]),
            "{variant:?}"
        );
        position(&mut h, &eth, "0");
        run(&mut h, variant, 31_000.0);
        assert_eq!(streaming(&h, variant), bases(&["ETH"]), "{variant:?}");
    }
}

/// The data-silence watch redials a feed whose streams go quiet for a minute.
#[test]
fn a_narrow_or_empty_set_is_not_redialled_for_silence() {
    for variant in VARIANTS {
        for named in [vec![], vec![sym(variant, "SOL")]] {
            let mut h = ready(variant, Some(symbols(&named)));
            let socket = h.socket(feed(variant));
            run(&mut h, variant, 300_000.0);
            assert_eq!(h.socket(feed(variant)), socket, "{variant:?} {named:?}");
        }
    }
}

#[test]
fn a_live_order_streams_until_it_ends() {
    for variant in VARIANTS {
        let (topic, category) = match variant {
            Variant::Spot => ("order", "spot"),
            Variant::Inverse => ("order", "inverse"),
            _ => ("order", "linear"),
        };
        let eth = sym(variant, "SOL");
        let mut h = ready(variant, Some(symbols(&[])));
        let mut event = |status: &str| {
            h.message(
                "/v5/private",
                &format!(
                    r#"{{"topic":"{topic}","data":[{{"category":"{category}","symbol":"{eth}","orderId":"1","side":"Buy","orderType":"Limit","orderStatus":"{status}","price":"2000","qty":"1","leavesQty":"1","cumExecQty":"0","timeInForce":"GTC"}}]}}"#
                ),
            );
            run(&mut h, variant, 31_000.0);
            streaming(&h, variant)
        };
        assert_eq!(event("New"), bases(&["SOL"]), "{variant:?}");
        assert_eq!(event("Cancelled"), bases(&[]), "{variant:?}");
    }
}

#[test]
fn an_open_book_streams_its_ticker() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    h.command(Command::SubscribeOrderBook {
        symbol: "SOLUSDT".into(),
    });
    h.flush_subscriptions();
    assert_eq!(streaming(&h, v), bases(&["SOL"]));
    h.command(Command::UnsubscribeOrderBook {
        symbol: "SOLUSDT".into(),
    });
    run(&mut h, v, 31_000.0);
    assert_eq!(streaming(&h, v), bases(&[]));
}

#[test]
fn a_reconnect_resubscribes_the_named_set_and_the_held_position() {
    for variant in [Variant::Linear, Variant::Inverse] {
        let mut h = ready(variant, Some(symbols(&[])));
        let eth = sym(variant, "SOL");
        position(&mut h, &eth, "1");
        snapshot(&mut h, variant, &eth, "3100");
        let old = h.socket(feed(variant)).unwrap();
        h.event(Event::WsClosed {
            socket: old,
            code: 1006,
        });
        for _ in 0..60 {
            if h.socket(feed(variant)) != Some(old) {
                break;
            }
            h.advance(1_000.0);
        }
        let fresh = h.socket(feed(variant)).unwrap();
        assert_ne!(fresh, old);
        h.event(Event::WsOpened { socket: fresh });
        h.flush_subscriptions();
        assert_eq!(streaming(&h, variant), bases(&["SOL"]), "{variant:?}");
    }
}

fn conditional(symbol: &str, trigger: f64) -> Command {
    let mut order = support::order();
    order.symbol = symbol.into();
    order.kind = OrderType::Conditional;
    order.price = None;
    order.amount = 1.0;
    order.trigger_price = Some(trigger);
    Command::PlaceOrders {
        command: 7,
        orders: vec![order],
    }
}

const ONE_WAY: &str = r#"{"retCode":0,"result":{"list":[{"symbol":"SOLUSDT","positionIdx":0}]}}"#;

#[test]
fn a_trigger_on_an_unstreamed_symbol_reads_the_price_before_choosing_its_side() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    run(&mut h, v, 10_000.0);
    // Stored 3000 would call 3050 a rise; the market is already above it.
    h.command(conditional("SOLUSDT", 3050.0));
    h.respond(
        "/v5/position/list?category=linear&symbol=SOLUSDT",
        200,
        ONE_WAY,
    );
    assert!(!h.has_request("/v5/order/create"));
    // A read naming a symbol answers one row, as the live API does.
    h.respond(
        "/v5/market/tickers?category=linear&symbol=SOLUSDT",
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"SOLUSDT","lastPrice":"3100","indexPrice":"3100","markPrice":"3100"}]}}"#,
    );
    let create = h.take("/v5/order/create");
    let body = create.body.unwrap();
    assert!(body.contains("\"triggerDirection\":\"2\""), "{body}");
    assert_eq!(
        last(&h, "SOLUSDT"),
        3000.0,
        "the read stays out of the store"
    );
}

#[test]
fn a_trigger_whose_price_cannot_be_read_is_not_sent() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    run(&mut h, v, 10_000.0);
    h.command(conditional("SOLUSDT", 3050.0));
    h.respond(
        "/v5/position/list?category=linear&symbol=SOLUSDT",
        200,
        ONE_WAY,
    );
    h.respond("/v5/market/tickers", 200, EMPTY);
    assert!(!h.has_request("/v5/order/create"));
    let error = h.result(7).unwrap().as_ref().unwrap_err();
    assert!(error.contains("wasn't sent"), "{error}");
}

#[test]
fn a_trigger_on_a_live_ticker_or_without_an_interest_reads_no_price() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&["SOLUSDT".into()])));
    snapshot(&mut h, v, "SOLUSDT", "3100");
    h.command(conditional("SOLUSDT", 3050.0));
    h.respond(
        "/v5/position/list?category=linear&symbol=SOLUSDT",
        200,
        ONE_WAY,
    );
    assert!(
        h.take("/v5/order/create")
            .body
            .unwrap()
            .contains("\"triggerDirection\":\"2\"")
    );

    let mut h = ready(v, None);
    run(&mut h, v, 10_000.0);
    h.command(conditional("SOLUSDT", 3050.0));
    h.respond(
        "/v5/position/list?category=linear&symbol=SOLUSDT",
        200,
        ONE_WAY,
    );
    assert!(
        h.take("/v5/order/create")
            .body
            .unwrap()
            .contains("\"triggerDirection\":\"1\"")
    );
}

#[test]
fn a_spot_stop_typed_against_an_unstreamed_price_is_retyped_on_its_first_tick() {
    let v = Variant::Spot;
    let mut h = ready(v, Some(symbols(&[])));
    // Stored 3000: a sell trigger at 3050 reads as a take-profit. The market is 3100.
    h.message("/v5/private", r#"{"topic":"order","data":[{"category":"spot","symbol":"SOLUSDT","orderId":"stop","orderStatus":"Untriggered","orderType":"Market","stopOrderType":"tpslOrder","side":"Sell","price":"0","triggerPrice":"3050","qty":"0.1","cumExecQty":"0","leavesQty":"0.1"}]}"#);
    h.flush_subscriptions();
    assert_eq!(streaming(&h, v), bases(&["SOL"]));
    // Opening every market meanwhile does not cancel the correction.
    name(&mut h, TickerInterest::default());
    snapshot(&mut h, v, "SOLUSDT", "3100");
    let order = h.engine.store().order("stop").unwrap();
    assert_eq!(
        (order.kind, order.side, order.status),
        (OrderType::StopLoss, OrderSide::Sell, OrderStatus::Open)
    );
}

#[test]
fn a_read_price_never_stands_in_for_a_live_one_on_a_held_symbol() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    position(&mut h, "SOLUSDT", "1");
    snapshot(&mut h, v, "SOLUSDT", "3100");
    run(&mut h, v, 30_000.0);
    refresh(&mut h, v, "2000");
    assert_eq!(last(&h, "SOLUSDT"), 3100.0);
    assert!(
        fresh_reference(
            h.engine.store(),
            "SOLUSDT",
            StopTriggerType::MarkPrice,
            h.now
        )
        .is_none()
    );
}

const POSITION_READ: &str = "/v5/position/list?category=linear&symbol=";
const CREATED: &str = r#"{"retCode":0,"result":{"list":[{"orderId":"made"}]},"retExtInfo":{"list":[{"code":0,"msg":"OK"}]}}"#;
const PRICE_READ: &str = "/v5/market/tickers?category=linear&symbol=";

fn price(h: &mut Harness, symbol: &str, last: &str) {
    h.respond(
        &format!("{PRICE_READ}{symbol}"),
        200,
        &format!(
            r#"{{"retCode":0,"retMsg":"OK","result":{{"category":"linear","list":[{{"symbol":"{symbol}","lastPrice":"{last}","indexPrice":"{last}","markPrice":"{last}"}}]}}}}"#
        ),
    );
}

#[test]
fn a_display_read_never_prices_an_order() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    run(&mut h, v, 30_000.0);
    refresh(&mut h, v, "3010");
    assert_eq!(last(&h, "SOLUSDT"), 3010.0);
    h.command(conditional("SOLUSDT", 3050.0));
    h.respond(&format!("{POSITION_READ}SOLUSDT"), 200, ONE_WAY);
    price(&mut h, "SOLUSDT", "3100");
    let body = h.take("/v5/order/create").body.unwrap();
    assert!(body.contains("\"triggerDirection\":\"2\""), "{body}");
}

/// A read kept for one reference never answers another it did not report.
#[test]
fn a_kept_read_without_the_mark_price_does_not_price_a_mark_trigger() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    run(&mut h, v, 10_000.0);
    let mut by_last = conditional("SOLUSDT", 3050.0);
    let mut by_mark = conditional("SOLUSDT", 3050.0);
    for (command, id, trigger) in [
        (&mut by_last, 7, StopTriggerType::LastPrice),
        (&mut by_mark, 8, StopTriggerType::MarkPrice),
    ] {
        let Command::PlaceOrders { command, orders } = command else {
            unreachable!()
        };
        *command = id;
        orders[0].trigger_type = Some(trigger);
    }
    h.command(by_last);
    h.respond(&format!("{POSITION_READ}SOLUSDT"), 200, ONE_WAY);
    h.respond(
        &format!("{PRICE_READ}SOLUSDT"),
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"SOLUSDT","lastPrice":"3100","indexPrice":"","markPrice":""}]}}"#,
    );
    h.respond("/v5/order/create", 200, CREATED);
    assert!(h.result(7).unwrap().is_ok(), "{:?}", h.result(7));
    h.command(by_mark);
    if h.has_request(&format!("{POSITION_READ}SOLUSDT")) {
        h.respond(&format!("{POSITION_READ}SOLUSDT"), 200, ONE_WAY);
    }
    assert!(!h.has_request("/v5/order/create"), "{:?}", h.paths());
    price(&mut h, "SOLUSDT", "3100");
    let body = h.take("/v5/order/create").body.unwrap();
    assert!(body.contains("\"triggerDirection\":\"2\""), "{body}");
}

/// Its distance is measured from the last price, so moving a trailing stop needs a live one.
#[test]
fn moving_a_trailing_stop_measures_from_a_fresh_price() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    run(&mut h, v, 10_000.0);
    position(&mut h, "SOLUSDT", "1");
    h.message("/v5/private", r#"{"topic":"order","data":[{"category":"linear","symbol":"SOLUSDT","orderId":"trail","orderStatus":"Untriggered","orderType":"Market","stopOrderType":"TrailingStop","side":"Sell","price":"0","triggerPrice":"2900","qty":"1","cumExecQty":"0","leavesQty":"1","reduceOnly":true,"closeOnTrigger":true,"positionIdx":0}]}"#);
    h.command(Command::AmendOrder {
        command: 7,
        id: "trail".into(),
        price: Some(2_800.0),
        amount: None,
    });
    assert!(!h.has_request("/v5/position/trading-stop"));
    price(&mut h, "SOLUSDT", "3100");
    let body = h.take("/v5/position/trading-stop").body.unwrap();
    assert!(body.contains("\"trailingStop\":\"300\""), "{body}");
}

/// The stream's first tick may come while the read is out: it is newer than the answer.
#[test]
fn a_tick_during_an_orders_price_read_beats_the_answer() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    run(&mut h, v, 10_000.0);
    position(&mut h, "SOLUSDT", "1");
    h.message("/v5/private", r#"{"topic":"order","data":[{"category":"linear","symbol":"SOLUSDT","orderId":"trail","orderStatus":"Untriggered","orderType":"Market","stopOrderType":"TrailingStop","side":"Sell","price":"0","triggerPrice":"2900","qty":"1","cumExecQty":"0","leavesQty":"1","reduceOnly":true,"closeOnTrigger":true,"positionIdx":0}]}"#);
    h.command(Command::AmendOrder {
        command: 7,
        id: "trail".into(),
        price: Some(2_800.0),
        amount: None,
    });
    h.flush_subscriptions();
    h.advance(100.0);
    snapshot(&mut h, v, "SOLUSDT", "3200");
    h.advance(100.0);
    price(&mut h, "SOLUSDT", "3100");
    let body = h.take("/v5/position/trading-stop").body.unwrap();
    assert!(body.contains("\"trailingStop\":\"400\""), "{body}");
}

#[test]
fn opening_every_market_still_reads_a_price_its_stream_has_not_delivered() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    run(&mut h, v, 10_000.0);
    name(&mut h, TickerInterest::default());
    h.command(conditional("SOLUSDT", 3050.0));
    h.respond(&format!("{POSITION_READ}SOLUSDT"), 200, ONE_WAY);
    price(&mut h, "SOLUSDT", "3100");
    let body = h.take("/v5/order/create").body.unwrap();
    assert!(body.contains("\"triggerDirection\":\"2\""), "{body}");
}

#[test]
fn a_read_that_went_stale_while_a_batch_waited_sends_nothing() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    run(&mut h, v, 10_000.0);
    let mut both = conditional("SOLUSDT", 3050.0);
    let Command::PlaceOrders { orders, .. } = &mut both else {
        unreachable!()
    };
    let mut eth = orders[0].clone();
    eth.symbol = "ETHUSDT".into();
    orders.push(eth);
    h.command(both);
    for symbol in ["SOLUSDT", "ETHUSDT"] {
        if h.has_request(&format!("{POSITION_READ}{symbol}")) {
            let body = ONE_WAY.replace("SOLUSDT", symbol);
            h.respond(&format!("{POSITION_READ}{symbol}"), 200, &body);
        }
    }
    price(&mut h, "SOLUSDT", "3000");
    h.advance(6_000.0);
    price(&mut h, "ETHUSDT", "3100");
    assert!(!h.has_request("/v5/order/create"));
    let error = h.result(7).unwrap().as_ref().unwrap_err();
    assert!(error.contains("wasn't sent"), "{error}");
}

#[test]
fn a_stop_covering_the_position_needs_no_price() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    position(&mut h, "SOLUSDT", "1");
    run(&mut h, v, 10_000.0);
    let mut stop = conditional("SOLUSDT", 2900.0);
    let Command::PlaceOrders { orders, .. } = &mut stop else {
        unreachable!()
    };
    orders[0].kind = OrderType::StopLoss;
    orders[0].side = OrderSide::Sell;
    orders[0].amount = 0.0;
    orders[0].price = Some(2900.0);
    h.command(stop);
    if h.has_request(POSITION_READ) {
        h.respond(&format!("{POSITION_READ}SOLUSDT"), 200, ONE_WAY);
    }
    assert!(!h.has_request(PRICE_READ), "{:?}", h.paths());
    let body = h.take("/v5/position/trading-stop").body.unwrap();
    assert!(body.contains("\"stopLoss\":\"2900\""), "{body}");
}

#[test]
fn a_symbol_wanted_again_before_its_unsubscribe_went_out_gets_a_new_snapshot() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&["SOLUSDT".into()])));
    snapshot(&mut h, v, "SOLUSDT", "3100");
    name(&mut h, symbols(&[]));
    let sent = moves(&h, v).len();
    // A book's subscribe just before the release holds the unsubscribe in the paced queue.
    run(&mut h, v, 29_850.0);
    h.advance(49.5);
    h.command(Command::SubscribeOrderBook {
        symbol: "BTCUSDT".into(),
    });
    h.advance(1.0);
    assert_eq!(moves(&h, v).len(), sent, "not sent yet");
    name(&mut h, symbols(&["SOLUSDT".into()]));
    let moved = moves(&h, v).split_off(sent);
    assert_eq!(moved.len(), 2, "{moved:?}");
    assert!(moved[0].contains("\"unsubscribe\"") && moved[1].contains("\"subscribe\""));
    assert_eq!(streaming(&h, v), bases(&["SOL"]));
}

#[test]
fn a_spot_stop_whose_first_tick_beats_its_order_read_is_still_retyped() {
    spot_stop_retyped_around_its_order_read(&["SOLUSDT"], false, &[]);
}

/// Another market's first tick must not use up a correction whose row is still being read.
#[test]
fn a_spot_stop_still_being_read_keeps_its_correction_when_another_market_ticks() {
    spot_stop_retyped_around_its_order_read(&["ETHUSDT"], false, &["SOLUSDT"]);
}

/// The next read starts before this one's rows are stored, and must not drop the correction.
#[test]
fn a_spot_stop_keeps_its_correction_when_another_order_read_follows() {
    spot_stop_retyped_around_its_order_read(&[], true, &["SOLUSDT"]);
}

fn spot_stop_retyped_around_its_order_read(during: &[&str], follow_up: bool, after: &[&str]) {
    let v = Variant::Spot;
    let mut h = ready(v, Some(symbols(&["SOLUSDT".into(), "ETHUSDT".into()])));
    let row = r#"{"symbol":"SOLUSDT","orderId":"stop","orderStatus":"Untriggered","orderType":"Market","stopOrderType":"tpslOrder","side":"Sell","price":"0","triggerPrice":"3050","qty":"0.1","cumExecQty":"0","leavesQty":"0.1","createdTime":"1","updatedTime":"1"}"#;
    let page = |rows: &str, cursor: &str| {
        format!(
            r#"{{"retCode":0,"retMsg":"OK","result":{{"category":"spot","list":[{rows}],"nextPageCursor":"{cursor}"}}}}"#
        )
    };
    // Stored 3000 reads the sell trigger at 3050 as a take-profit. The market is 3100.
    h.respond("/v5/order/realtime", 200, &page(row, "next"));
    for symbol in during {
        snapshot(&mut h, v, symbol, "3100");
    }
    if follow_up {
        h.command(Command::Venue {
            command: 50,
            action: VenueAction::RefreshOrders { symbols: None },
        });
    }
    h.respond("/v5/order/realtime", 200, &page("", ""));
    assert_eq!(h.has_request("/v5/order/realtime"), follow_up);
    for symbol in after {
        snapshot(&mut h, v, symbol, "3100");
    }
    assert_eq!(
        h.engine.store().order("stop").unwrap().kind,
        OrderType::StopLoss
    );
}

fn algo_read(h: &mut Harness, id: u32, symbol: &str) {
    h.command(Command::Venue {
        command: id,
        action: VenueAction::ReadTicker {
            symbol: symbol.into(),
        },
    });
    h.flush_subscriptions();
}

fn stale(h: &Harness, symbol: &str) -> bool {
    h.engine
        .stale_tickers(h.now)
        .iter()
        .any(|stale| stale == symbol)
}

#[test]
fn an_algo_reads_a_stale_ticker_into_the_store_and_streams_it_for_a_while() {
    let receipted = |h: &mut Harness| {
        let now = h.now;
        h.engine.take_frame(now).is_some_and(|frame| {
            safe_cex_engine::wire::sections(frame)
                .any(|(kind, _)| kind == safe_cex_engine::wire::section::TICKER_RECEIPTS)
        })
    };
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    assert_eq!(
        h.engine.stale_tickers(h.now),
        Vec::<String>::new(),
        "just read"
    );
    run(&mut h, v, 10_000.0);
    assert!(stale(&h, "SOLUSDT") && stale(&h, "ETHUSDT"));
    h.command(Command::SetTickerReceipts {
        symbols: vec!["SOLUSDT".into()],
    });
    algo_read(&mut h, 40, "SOLUSDT");
    assert_eq!(streaming(&h, v), BTreeSet::from(["SOL".to_owned()]));
    assert!(h.result(40).is_none());
    price(&mut h, "SOLUSDT", "3100");
    assert!(h.result(40).unwrap().is_ok());
    assert_eq!(last(&h, "SOLUSDT"), 3100.0);
    assert!(!stale(&h, "SOLUSDT") && stale(&h, "ETHUSDT"));
    assert!(!receipted(&mut h), "a read is no delivery");
    snapshot(&mut h, v, "SOLUSDT", "3110");
    assert!(receipted(&mut h));
    run(&mut h, v, 10_000.0);
    assert!(!stale(&h, "SOLUSDT"), "streamed, so live");
    run(&mut h, v, 60_000.0);
    assert_eq!(streaming(&h, v), bases(&[]));
}

/// The list read left first, so its answer is older than the algo's.
#[test]
fn a_list_read_sent_before_an_algos_own_never_replaces_its_price() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    run(&mut h, v, 10_000.0);
    h.advance(20_000.0);
    let list = h.take("/v5/market/tickers?category=linear");
    algo_read(&mut h, 40, "SOLUSDT");
    price(&mut h, "SOLUSDT", "3100");
    assert_eq!(last(&h, "SOLUSDT"), 3100.0);
    let row = |symbol: &str| {
        format!(
            r#"{{"symbol":"{symbol}","lastPrice":"2000","indexPrice":"2000","markPrice":"2000"}}"#
        )
    };
    h.reply(
        list.id,
        200,
        &format!(
            r#"{{"retCode":0,"result":{{"category":"linear","list":[{},{}]}}}}"#,
            row("SOLUSDT"),
            row("ETHUSDT")
        ),
    );
    assert_eq!((last(&h, "SOLUSDT"), last(&h, "ETHUSDT")), (3100.0, 2000.0));
    assert!(!stale(&h, "SOLUSDT"));
}

/// A limit or market order may carry a trigger too, and its side is read off the price.
#[test]
fn a_limit_or_market_order_with_a_trigger_reads_its_price_first() {
    let v = Variant::Linear;
    for kind in [OrderType::Limit, OrderType::Market] {
        let mut h = ready(v, Some(symbols(&[])));
        run(&mut h, v, 10_000.0);
        let mut place = conditional("SOLUSDT", 3050.0);
        let Command::PlaceOrders { orders, .. } = &mut place else {
            unreachable!()
        };
        orders[0].kind = kind;
        orders[0].price = (kind == OrderType::Limit).then_some(3050.0);
        h.command(place);
        h.respond(&format!("{POSITION_READ}SOLUSDT"), 200, ONE_WAY);
        price(&mut h, "SOLUSDT", "3100");
        let body = h.take("/v5/order/create").body.unwrap();
        assert!(body.contains(r#""triggerDirection":"2""#), "{body}");
    }
}

/// The price just read decides the side even when no row was ever stored.
#[test]
fn a_trigger_is_priced_by_its_own_read_when_the_store_has_no_row() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    h.engine.store_mut().set_tickers(Vec::new());
    h.command(conditional("SOLUSDT", 3050.0));
    h.respond(&format!("{POSITION_READ}SOLUSDT"), 200, ONE_WAY);
    price(&mut h, "SOLUSDT", "3100");
    let body = h.take("/v5/order/create").body.unwrap();
    assert!(body.contains(r#""triggerDirection":"2""#), "{body}");
}

/// A read that repeats the stored price is still news: the price is current.
#[test]
fn an_unchanged_read_ends_staleness() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    run(&mut h, v, 10_000.0);
    algo_read(&mut h, 40, "SOLUSDT");
    price(&mut h, "SOLUSDT", "3000.00");
    assert_eq!(last(&h, "SOLUSDT"), 3000.0);
    assert!(!stale(&h, "SOLUSDT") && stale(&h, "ETHUSDT"));
}

#[test]
fn an_algo_read_without_an_answer_fails_and_stores_nothing() {
    let v = Variant::Linear;
    for (status, body) in [(200, EMPTY), (500, "")] {
        let mut h = ready(v, Some(symbols(&[])));
        run(&mut h, v, 10_000.0);
        algo_read(&mut h, 40, "SOLUSDT");
        h.respond(&format!("{PRICE_READ}SOLUSDT"), status, body);
        run(&mut h, v, 6_000.0);
        let error = h.result(40).unwrap().as_ref().unwrap_err();
        assert!(error.contains("wasn't sent"), "{error}");
        assert_eq!(last(&h, "SOLUSDT"), 3000.0);
        assert!(stale(&h, "SOLUSDT"));
    }
}

#[test]
fn a_stream_that_answers_before_an_algo_read_wins() {
    let v = Variant::Linear;
    let mut h = ready(v, Some(symbols(&[])));
    run(&mut h, v, 10_000.0);
    algo_read(&mut h, 40, "SOLUSDT");
    snapshot(&mut h, v, "SOLUSDT", "3200");
    price(&mut h, "SOLUSDT", "3100");
    assert!(h.result(40).unwrap().is_ok());
    assert_eq!(last(&h, "SOLUSDT"), 3200.0);
}

#[test]
fn an_algo_reads_nothing_for_a_live_ticker_or_without_an_interest() {
    for variant in VARIANTS {
        let sol = sym(variant, "SOL");
        let mut h = ready(variant, None);
        run(&mut h, variant, 60_000.0);
        assert_eq!(h.engine.stale_tickers(h.now), Vec::<String>::new());
        algo_read(&mut h, 40, &sol);
        assert!(h.result(40).unwrap().is_ok());
        assert!(!h.has_request("/v5/market/tickers"), "{variant:?}");

        let mut h = ready(variant, Some(symbols(std::slice::from_ref(&sol))));
        snapshot(&mut h, variant, &sol, "3100");
        run(&mut h, variant, 10_000.0);
        algo_read(&mut h, 40, &sol);
        assert!(h.result(40).unwrap().is_ok());
        assert!(!h.has_request("symbol="), "{variant:?}");
    }
}

/// Inverse contracts are USD over the mark, so an old stored mark would misstate the size.
#[test]
fn a_position_opened_on_a_stale_ticker_is_sized_by_its_own_mark() {
    let v = Variant::Inverse;
    let mut h = ready(v, Some(symbols(&[])));
    run(&mut h, v, 10_000.0);
    h.message(
        "/v5/private",
        r#"{"topic":"position","data":[{"category":"inverse","symbol":"SOLUSD","side":"Buy","size":"6000","entryPrice":"3000","avgPrice":"3000","markPrice":"4000","positionValue":"2","unrealisedPnl":"0","leverage":"10","positionIdx":0}]}"#,
    );
    h.flush_subscriptions();
    let positions = h.engine.store().positions();
    assert_eq!(positions[0].contracts, 1.5);
}

#[test]
fn a_page_engine_agrees_with_its_worker_on_which_prices_are_live() {
    let v = Variant::Linear;
    let mut worker = ready(v, Some(symbols(&["ETHUSDT".into()])));
    snapshot(&mut worker, v, "ETHUSDT", "3100");
    let frame = worker.engine.snapshot_frame(worker.now).to_vec();
    let mut engine = support::engine(Options {
        key: Some("key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    engine.set_frame_fed().unwrap();
    let mut page = Harness::started_engine(engine);
    page.now = worker.now;
    page.engine.apply_frame(page.now, &frame, true).unwrap();
    let follow = |worker: &mut Harness, page: &mut Harness| {
        page.now = worker.now;
        if let Some(frame) = worker.engine.take_frame_owned(worker.now, false) {
            page.engine.apply_frame(page.now, &frame, false).unwrap();
        }
    };
    follow(&mut worker, &mut page);
    assert!(stale(&page, "SOLUSDT"), "a listed row is old on arrival");

    // A quiet market whose stream is up stays live; a refreshed row does not become so.
    run(&mut worker, v, 30_000.0);
    refresh(&mut worker, v, "3010");
    follow(&mut worker, &mut page);
    assert_eq!(last(&page, "SOLUSDT"), 3010.0);
    for h in [&worker, &page] {
        assert!(!stale(h, "ETHUSDT") && stale(h, "SOLUSDT"));
    }

    // The stream moves to SOL, and the page follows without being told.
    name(&mut worker, symbols(&["SOLUSDT".into()]));
    run(&mut worker, v, 40_000.0);
    snapshot(&mut worker, v, "SOLUSDT", "3200");
    run(&mut worker, v, 10_000.0);
    follow(&mut worker, &mut page);
    for h in [&worker, &page] {
        assert!(stale(h, "ETHUSDT") && !stale(h, "SOLUSDT"));
    }
}
