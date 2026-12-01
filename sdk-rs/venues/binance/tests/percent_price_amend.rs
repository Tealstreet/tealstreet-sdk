//! PM and Spot limits amend by cancel-then-replace, so a replacement past the price
//! band would be refused after the original is gone (TEAL-30). The band is checked first:
//! PM against the mark price, Spot against Binance's reference price, read before the cancel.
//! https://developers.binance.com/docs/derivatives/usds-margined-futures/common-definition#filters
//! https://developers.binance.com/docs/binance-spot-api-docs/filters#percent_price_by_side
use support::Options;
mod support;

use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Command, Event, Method};
use safe_cex_venue_binance::Variant;
use support::Harness;

const PM_ORDER: &str = "/papi/v1/um/order";
const SPOT_ORDER: &str = "/api/v3/order";

/// USD-M's band as Binance publishes it: a buy at most mark × up, a sell at least mark × down.
const PM_EXCHANGE_INFO: &str = r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","marginAsset":"USDT","contractType":"PERPETUAL","filters":[{"filterType":"MIN_NOTIONAL","notional":"5"},{"filterType":"PRICE_FILTER","tickSize":"0.10"},{"filterType":"LOT_SIZE","stepSize":"0.001","minQty":"0.001","maxQty":"1000"},{"filterType":"MARKET_LOT_SIZE","stepSize":"0.001","minQty":"0.001","maxQty":"120"},{"filterType":"PERCENT_PRICE","multiplierUp":"1.0300","multiplierDown":"0.9700","multiplierDecimal":"4"}]}]}"#;

fn pm(premium: &str) -> Harness {
    pm_with(PM_EXCHANGE_INFO, premium)
}

fn pm_with(exchange_info: &str, premium: &str) -> Harness {
    let mut h = Harness::started(Options {
        variant: Variant::PortfolioMargin,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    h.respond("/fapi/v1/exchangeInfo", 200, exchange_info);
    h.respond("/papi/v1/um/leverageBracket", 200, "[]");
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, premium);
    h.respond("/papi/v1/listenKey", 200, r#"{"listenKey":"private-key"}"#);
    h.respond(
        "/papi/v1/um/positionSide/dual",
        200,
        r#"{"dualSidePosition":false}"#,
    );
    h.respond("/papi/v1/um/positionRisk", 200, "[]");
    h.respond("/papi/v1/um/symbolConfig", 200, "[]");
    h.respond("/papi/v1/balance", 200, "[]");
    h.respond("/papi/v1/um/openOrders", 200, r#"[{"symbol":"BTCUSDT","orderId":12,"clientOrderId":"maker","price":"100","origQty":"7","executedQty":"0","type":"LIMIT","side":"BUY","status":"NEW","timeInForce":"GTC"},{"symbol":"BTCUSDT","orderId":13,"clientOrderId":"taker","price":"100","origQty":"7","executedQty":"0","type":"LIMIT","side":"SELL","status":"NEW","timeInForce":"GTC"}]"#);
    h.respond("/papi/v1/um/algo/openAlgoOrders", 200, r#"[{"clientAlgoId":"stop","algoId":42,"algoStatus":"NEW","orderType":"STOP_MARKET","quantity":"7","price":"0","side":"SELL","triggerPrice":"90","symbol":"BTCUSDT","workingType":"MARK_PRICE","closePosition":false}]"#);
    let private = h.socket("/pm/ws").unwrap();
    h.event(Event::WsOpened { socket: private });
    h.answer_open_position_read();
    h
}

fn spot_catalogue(tick: &str, filters: &str, sibling: &str) -> String {
    format!(
        r#"{{"symbols":[{{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","filters":[{{"filterType":"PRICE_FILTER","tickSize":"{tick}"}},{{"filterType":"LOT_SIZE","stepSize":"1","minQty":"1","maxQty":"100"}}{filters}]}}{sibling}]}}"#
    )
}

fn spot(filters: &str) -> Harness {
    spot_with(&spot_catalogue("0.1", filters, ""))
}

fn spot_with(exchange_info: &str) -> Harness {
    let mut h = Harness::started(Options {
        variant: Variant::Spot,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    h.respond("/api/v3/exchangeInfo", 200, exchange_info);
    h.respond("/api/v3/ticker/24hr", 200, r#"[{"symbol":"BTCUSDT","lastPrice":"10000","bidPrice":"9999","askPrice":"10001","priceChangePercent":"0","volume":"1","quoteVolume":"10000"}]"#);
    let orders = r#"[{"symbol":"BTCUSDT","orderId":12,"clientOrderId":"maker","price":"9000","origQty":"7","executedQty":"0","type":"LIMIT","side":"BUY","timeInForce":"GTC"},{"symbol":"BTCUSDT","orderId":13,"clientOrderId":"taker","price":"11000","origQty":"7","executedQty":"0","type":"LIMIT","side":"SELL","timeInForce":"GTC"}]"#;
    h.respond("/api/v3/account", 200, r#"{"balances":[]}"#);
    h.respond("/api/v3/openOrders", 200, orders);
    let socket = h.socket("ws-api/v3").unwrap();
    h.event(Event::WsOpened { socket });
    h.answer_open_position_read();
    h.message(
        "ws-api/v3",
        r#"{"id":"tealstreet-user-data-10","status":200,"result":{"subscriptionId":0}}"#,
    );
    h.respond("/api/v3/account", 200, r#"{"balances":[]}"#);
    h.respond("/api/v3/openOrders", 200, orders);
    h.message(
        "ws-api/v3",
        r#"{"id":"tealstreet-user-data-heartbeat-11","status":200,"result":[{"subscriptionId":0}]}"#,
    );
    h
}

fn amend(h: &mut Harness, command: u32, id: &str, price: Option<f64>, amount: Option<f64>) {
    h.event(Event::Command(Command::AmendOrder {
        command,
        id: id.into(),
        price,
        amount,
    }));
}

/// Refused before anything is sent, with the order still resting at its old price.
fn refused(h: &Harness, command: u32, id: &str, price: f64) -> String {
    assert!(
        h.requests.is_empty(),
        "nothing may be sent: {:?}",
        h.requests
    );
    let error = h
        .result(command)
        .expect("refused at once")
        .clone()
        .expect_err("refused");
    let order = h.engine.store().order(id).unwrap();
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.price, price);
    error
}

fn cancels(h: &mut Harness, path: &str) {
    let cancel = h.take(path);
    assert_eq!(cancel.method, Method::Delete, "{}", cancel.url);
}

#[test]
fn pm_buy_amended_above_the_mark_band_is_refused_before_the_cancel() {
    let mut h = pm(support::PREMIUM);
    amend(&mut h, 91, "maker", Some(103.1), None);
    let error = refused(&h, 91, "maker", 100.0);
    assert_eq!(
        error,
        "Your BTCUSDT order was not changed: Binance accepts a buy limit at most 103 right now (the mark price 100 × 1.03), so its replacement at 103.1 would be refused after the cancel"
    );

    amend(&mut h, 92, "maker", Some(103.0), None);
    cancels(&mut h, PM_ORDER);
}

#[test]
fn pm_sell_amended_below_the_mark_band_is_refused_and_a_far_buy_is_not() {
    let mut h = pm(support::PREMIUM);
    amend(&mut h, 91, "taker", Some(96.9), None);
    let error = refused(&h, 91, "taker", 100.0);
    assert_eq!(
        error,
        "Your BTCUSDT order was not changed: Binance accepts a sell limit at least 97 right now (the mark price 100 × 0.97), so its replacement at 96.9 would be refused after the cancel"
    );

    // USD-M bounds a buy only from above and a sell only from below.
    amend(&mut h, 92, "maker", Some(50.0), None);
    cancels(&mut h, PM_ORDER);
}

#[test]
fn pm_size_only_amend_is_refused_once_the_mark_has_left_the_resting_price_behind() {
    let mut h = pm(
        r#"[{"symbol":"BTCUSDT","markPrice":"90","indexPrice":"90","lastFundingRate":"0.0001","nextFundingTime":1700000000000}]"#,
    );
    amend(&mut h, 91, "maker", None, Some(5.0));
    let error = refused(&h, 91, "maker", 100.0);
    assert!(
        error.contains("at most 92.7") && error.contains("replacement at 100 "),
        "{error}"
    );
}

#[test]
fn pm_without_a_mark_price_keeps_its_cancel_replace() {
    let mut h = pm("[]");
    amend(&mut h, 91, "maker", Some(150.0), None);
    cancels(&mut h, PM_ORDER);
}

#[test]
fn pm_stop_trigger_outside_the_band_still_cancel_replaces() {
    // A sell stop rests below the band's floor by design; only limits are bounded.
    let mut h = pm(support::PREMIUM);
    amend(&mut h, 91, "stop", Some(89.0), None);
    assert_eq!(h.take("/papi/v1/um/algo/order").method, Method::Delete);
}

const BY_SIDE: &str = r#",{"filterType":"PERCENT_PRICE_BY_SIDE","bidMultiplierUp":"1.2","bidMultiplierDown":"0.5","askMultiplierUp":"2","askMultiplierDown":"0.8","avgPriceMins":5}"#;

fn reference(price: &str) -> String {
    format!(r#"{{"symbol":"BTCUSDT","referencePrice":{price},"timestamp":1796130597568}}"#)
}

/// Spot reads Binance's own reference before anything is cancelled; it is unsigned.
fn answer_reference(h: &mut Harness, status: u16, body: &str) {
    let read = h.take("/api/v3/referencePrice");
    assert_eq!(read.method, Method::Get);
    assert!(
        read.url.ends_with("/api/v3/referencePrice?symbol=BTCUSDT"),
        "{}",
        read.url
    );
    assert!(h.requests.is_empty(), "the cancel waits for the reference");
    h.reply(read.id, status, "", body);
}

#[test]
fn spot_band_by_side_bounds_each_side_from_binances_reference_price() {
    // The last price is 10000; Binance's reference is what the band follows.
    for (id, price, text) in [
        (
            "maker",
            11880.1,
            "a buy limit at most 11880 right now (the reference price 9900 × 1.2)",
        ),
        (
            "maker",
            4949.9,
            "a buy limit at least 4950 right now (the reference price 9900 × 0.5)",
        ),
        (
            "taker",
            7919.9,
            "a sell limit at least 7920 right now (the reference price 9900 × 0.8)",
        ),
        (
            "taker",
            19800.1,
            "a sell limit at most 19800 right now (the reference price 9900 × 2)",
        ),
    ] {
        let mut h = spot(BY_SIDE);
        amend(&mut h, 91, id, Some(price), None);
        answer_reference(&mut h, 200, &reference(r#""9900""#));
        let resting = if id == "maker" { 9000.0 } else { 11000.0 };
        let error = refused(&h, 91, id, resting);
        assert_eq!(
            error,
            format!(
                "Your BTCUSDT order was not changed: Binance accepts {text}, so its replacement at {price} would be refused after the cancel"
            )
        );
    }
    for (id, price) in [
        ("maker", 11880.0),
        ("maker", 4950.0),
        ("taker", 7920.0),
        ("taker", 19800.0),
    ] {
        let mut h = spot(BY_SIDE);
        amend(&mut h, 91, id, Some(price), None);
        answer_reference(&mut h, 200, &reference(r#""9900""#));
        cancels(&mut h, SPOT_ORDER);
    }
}

#[test]
fn spot_reference_above_the_last_price_does_not_refuse_what_binance_accepts() {
    // 10100 × 1.2 = 12120: a buy at 12050 is inside Binance's band, though above last × 1.2.
    let mut h = spot(BY_SIDE);
    amend(&mut h, 91, "maker", Some(12050.0), None);
    answer_reference(&mut h, 200, &reference(r#""10100""#));
    cancels(&mut h, SPOT_ORDER);
}

#[test]
fn spot_without_a_reference_price_uses_the_average_binance_falls_back_to() {
    let mut h = spot(BY_SIDE);
    amend(&mut h, 91, "maker", Some(11950.0), None);
    answer_reference(&mut h, 200, &reference("null"));
    let read = h.take("/api/v3/avgPrice");
    assert!(
        read.url.ends_with("/api/v3/avgPrice?symbol=BTCUSDT"),
        "{}",
        read.url
    );
    assert!(h.requests.is_empty());
    h.reply(
        read.id,
        200,
        "",
        r#"{"mins":5,"price":"9900","closeTime":1796130594598}"#,
    );
    let error = refused(&h, 91, "maker", 9000.0);
    assert!(
        error.contains("at most 11880 right now (the 5-minute average price 9900 × 1.2)"),
        "{error}"
    );
}

#[test]
fn spot_refuses_before_the_cancel_when_the_reference_cannot_be_read() {
    let unreadable = [
        (500, String::new()),
        (
            429,
            r#"{"code":-1003,"msg":"Too many requests"}"#.to_owned(),
        ),
        (200, r#"{"code":-1121,"msg":"Invalid symbol."}"#.to_owned()),
        (200, reference(r#""0""#)),
        (
            200,
            r#"{"symbol":"ETHUSDT","referencePrice":"9900","timestamp":1}"#.to_owned(),
        ),
        (200, "[]".to_owned()),
        // Positional sequences and a missing field are not the documented object.
        (200, r#"["BTCUSDT","10000"]"#.to_owned()),
        (200, r#"{"symbol":"BTCUSDT"}"#.to_owned()),
        (200, reference("9900")),
        (400, r#"{"code":-1121,"msg":"Invalid symbol."}"#.to_owned()),
    ];
    for (status, body) in unreadable {
        let mut h = spot(BY_SIDE);
        amend(&mut h, 91, "maker", Some(9100.0), None);
        answer_reference(&mut h, status, &body);
        let error = refused(&h, 91, "maker", 9000.0);
        assert_eq!(
            error,
            "Your BTCUSDT order was not changed: Binance's reference price for its price band could not be read, so the replacement could not be checked before the cancel. Try again shortly",
            "{status} {body}"
        );
    }
}

#[test]
fn spot_plain_percent_price_bounds_both_sides() {
    let plain = r#",{"filterType":"PERCENT_PRICE","multiplierUp":"1.1","multiplierDown":"0.9","avgPriceMins":5}"#;
    let mut h = spot(plain);
    amend(&mut h, 91, "maker", Some(8999.9), None);
    answer_reference(&mut h, 200, &reference(r#""10000""#));
    let error = refused(&h, 91, "maker", 9000.0);
    assert!(error.contains("a buy limit at least 9000 "), "{error}");
    let mut h = spot(plain);
    amend(&mut h, 91, "taker", Some(11000.1), None);
    answer_reference(&mut h, 200, &reference(r#""10000""#));
    let error = refused(&h, 91, "taker", 11000.0);
    assert!(error.contains("a sell limit at most 11000 "), "{error}");
}

#[test]
fn spot_by_side_outranks_a_plain_percent_price_on_the_same_symbol() {
    // Plain ±10% would refuse a buy at 11950; BY_SIDE's bid ceiling (×1.2) is Binance's rule.
    let both = format!(
        r#"{BY_SIDE},{{"filterType":"PERCENT_PRICE","multiplierUp":"1.1","multiplierDown":"0.9","avgPriceMins":5}}"#
    );
    let mut h = spot(&both);
    amend(&mut h, 91, "maker", Some(11950.0), None);
    answer_reference(&mut h, 200, &reference(r#""10000""#));
    cancels(&mut h, SPOT_ORDER);
}

#[test]
fn spot_without_a_band_keeps_its_cancel_replace_with_no_read() {
    let mut h = spot("");
    amend(&mut h, 91, "maker", Some(50000.0), None);
    assert!(!h.has_request("/api/v3/referencePrice"));
    cancels(&mut h, SPOT_ORDER);
    assert!(!h.has_request("/api/v3/referencePrice"));
}

#[test]
fn pm_just_outside_the_exact_band_is_refused_in_both_directions() {
    // 99.99999999 × 1.03 = 102.9999999897 and 100.00000001 × 0.97 = 97.0000000097.
    let mut h = pm(
        r#"[{"symbol":"BTCUSDT","markPrice":"99.99999999","indexPrice":"100","lastFundingRate":"0.0001","nextFundingTime":1700000000000}]"#,
    );
    amend(&mut h, 91, "maker", Some(103.0), None);
    let error = refused(&h, 91, "maker", 100.0);
    assert!(error.contains("at most 102.9 "), "{error}");
    let mut h = pm(
        r#"[{"symbol":"BTCUSDT","markPrice":"100.00000001","indexPrice":"100","lastFundingRate":"0.0001","nextFundingTime":1700000000000}]"#,
    );
    amend(&mut h, 91, "taker", Some(97.0), None);
    let error = refused(&h, 91, "taker", 100.0);
    assert!(error.contains("at least 97.1 "), "{error}");
}

#[test]
fn the_refusal_names_the_furthest_tick_inside_the_band() {
    let mut h = pm(
        r#"[{"symbol":"BTCUSDT","markPrice":"100.05","indexPrice":"100","lastFundingRate":"0.0001","nextFundingTime":1700000000000}]"#,
    );
    // 100.05 × 1.03 = 103.0515 and 100.05 × 0.97 = 97.0485, on a 0.1 tick.
    amend(&mut h, 91, "maker", Some(103.1), None);
    let error = refused(&h, 91, "maker", 100.0);
    assert!(
        error.contains("at most 103 right now (the mark price 100.05 × 1.03)"),
        "{error}"
    );
    amend(&mut h, 92, "taker", Some(97.0), None);
    let error = refused(&h, 92, "taker", 100.0);
    assert!(
        error.contains("at least 97.1 right now (the mark price 100.05 × 0.97)"),
        "{error}"
    );
}

#[test]
fn spot_symbol_without_a_reference_falls_back_to_the_average() {
    // Binance documents -2043 for a symbol that has never had a reference price.
    let mut h = spot(BY_SIDE);
    amend(&mut h, 91, "maker", Some(11950.0), None);
    answer_reference(
        &mut h,
        400,
        r#"{"code":-2043,"msg":"This symbol doesn't have a reference price."}"#,
    );
    let read = h.take("/api/v3/avgPrice");
    h.reply(
        read.id,
        200,
        "",
        r#"{"mins":5,"price":"9900","closeTime":1796130594598}"#,
    );
    let error = refused(&h, 91, "maker", 9000.0);
    assert!(
        error.contains("(the 5-minute average price 9900 × 1.2)"),
        "{error}"
    );
}

#[test]
fn spot_average_must_be_the_documented_object() {
    for body in [r#"["10000"]"#, r#"{"mins":5}"#, r#"{"mins":5,"price":"0"}"#] {
        let mut h = spot(BY_SIDE);
        amend(&mut h, 91, "maker", Some(9100.0), None);
        answer_reference(&mut h, 200, &reference("null"));
        let read = h.take("/api/v3/avgPrice");
        h.reply(read.id, 200, "", body);
        let error = refused(&h, 91, "maker", 9000.0);
        assert!(error.contains("could not be read"), "{body}: {error}");
    }
}

#[test]
fn pm_band_is_exact_in_decimal_at_eight_mark_decimals() {
    // 102.13592233 × 1.03 = 105.1999999999 exactly: 105.2 is one tick past Binance's ceiling.
    let premium = r#"[{"symbol":"BTCUSDT","markPrice":"102.13592233","indexPrice":"100","lastFundingRate":"0.0001","nextFundingTime":1700000000000}]"#;
    let mut h = pm(premium);
    amend(&mut h, 91, "maker", Some(105.2), None);
    let error = refused(&h, 91, "maker", 100.0);
    assert!(error.contains("at most 105.1 "), "{error}");
    amend(&mut h, 92, "maker", Some(105.1), None);
    cancels(&mut h, PM_ORDER);
}

#[test]
fn a_failed_catalogue_refresh_keeps_the_band_it_was_replacing() {
    // A malformed sibling row makes discovery read exchangeInfo again later.
    let first = PM_EXCHANGE_INFO.replace(r#"]}]}"#, r#"]},{"symbol":7}]}"#);
    let mut h = pm_with(&first, support::PREMIUM);
    amend(&mut h, 91, "maker", Some(104.0), None);
    refused(&h, 91, "maker", 100.0);
    // Answer the retry as soon as discovery sends it, inside its own deadline.
    while !h.has_request("/fapi/v1/exchangeInfo") {
        h.advance(1_000.0);
    }
    let retry = h.take("/fapi/v1/exchangeInfo");
    let without_band = r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","marginAsset":"USDT","contractType":"PERPETUAL","filters":[{"filterType":"MIN_NOTIONAL","notional":"5"},{"filterType":"PRICE_FILTER","tickSize":"0.10"},{"filterType":"LOT_SIZE","stepSize":"0.001","minQty":"0.001","maxQty":"1000"},{"filterType":"MARKET_LOT_SIZE","stepSize":"0.001","minQty":"0.001","maxQty":"120"}]},"#;
    h.event(Event::HttpStart {
        request: retry.id,
        status: 200,
        headers: "",
    });
    h.event(Event::HttpChunk {
        request: retry.id,
        data: without_band.as_bytes(),
    });
    h.event(Event::HttpFailed {
        request: retry.id,
        error: "connection reset",
    });
    // Ten minutes of unanswered background reads are not the amend's.
    h.requests.clear();
    amend(&mut h, 92, "maker", Some(104.0), None);
    let error = refused(&h, 92, "maker", 100.0);
    assert!(error.contains("at most 103 "), "{error}");
}

#[test]
fn spot_window_of_zero_falls_back_to_binances_last_price() {
    let last = BY_SIDE.replace(r#""avgPriceMins":5"#, r#""avgPriceMins":0"#);
    let mut h = spot(&last);
    amend(&mut h, 91, "maker", Some(12050.0), None);
    answer_reference(&mut h, 200, &reference("null"));
    let read = h.take("/api/v3/ticker/price");
    assert!(
        read.url.ends_with("/api/v3/ticker/price?symbol=BTCUSDT"),
        "{}",
        read.url
    );
    h.reply(read.id, 200, "", r#"{"symbol":"BTCUSDT","price":"10000"}"#);
    let error = refused(&h, 91, "maker", 9000.0);
    assert!(
        error.contains("at most 12000 right now (the last price 10000 × 1.2)"),
        "{error}"
    );
}

#[test]
fn spot_average_must_span_the_filters_own_window() {
    let one_minute = BY_SIDE.replace(r#""avgPriceMins":5"#, r#""avgPriceMins":1"#);
    let mut h = spot(&one_minute);
    amend(&mut h, 91, "maker", Some(9100.0), None);
    answer_reference(&mut h, 200, &reference("null"));
    let read = h.take("/api/v3/avgPrice");
    h.reply(
        read.id,
        200,
        "",
        r#"{"mins":5,"price":"10100","closeTime":1796130594598}"#,
    );
    let error = refused(&h, 91, "maker", 9000.0);
    assert!(error.contains("could not be read"), "{error}");

    let mut h = spot(&one_minute);
    amend(&mut h, 91, "maker", Some(12050.0), None);
    answer_reference(&mut h, 200, &reference("null"));
    let read = h.take("/api/v3/avgPrice");
    h.reply(
        read.id,
        200,
        "",
        r#"{"mins":1,"price":"9900","closeTime":1796130594598}"#,
    );
    let error = refused(&h, 91, "maker", 9000.0);
    assert!(
        error.contains("(the 1-minute average price 9900 × 1.2)"),
        "{error}"
    );
}

#[test]
fn spot_last_price_must_name_the_symbol_and_an_unknown_window_refuses() {
    let last = BY_SIDE.replace(r#""avgPriceMins":5"#, r#""avgPriceMins":0"#);
    for body in [
        r#"{"symbol":"ETHUSDT","price":"10000"}"#,
        r#"{"price":"10000"}"#,
    ] {
        let mut h = spot(&last);
        amend(&mut h, 91, "maker", Some(9100.0), None);
        answer_reference(&mut h, 200, &reference("null"));
        let read = h.take("/api/v3/ticker/price");
        h.reply(read.id, 200, "", body);
        let error = refused(&h, 91, "maker", 9000.0);
        assert!(error.contains("could not be read"), "{body}: {error}");
    }
    let unknown = BY_SIDE.replace(r#","avgPriceMins":5"#, "");
    let mut h = spot(&unknown);
    amend(&mut h, 91, "maker", Some(9100.0), None);
    answer_reference(&mut h, 200, &reference("null"));
    let error = refused(&h, 91, "maker", 9000.0);
    assert!(error.contains("could not be read"), "{error}");
}

#[test]
fn a_band_edge_exactly_on_a_tick_is_accepted_as_binance_accepts_it() {
    // 170 × 1.03 = 175.1 exactly, though f64 makes it 175.09999999999998.
    let premium = r#"[{"symbol":"BTCUSDT","markPrice":"170","indexPrice":"170","lastFundingRate":"0.0001","nextFundingTime":1700000000000}]"#;
    let mut h = pm(premium);
    amend(&mut h, 91, "maker", Some(175.1), None);
    cancels(&mut h, PM_ORDER);
    let mut h = pm(premium);
    amend(&mut h, 91, "maker", Some(175.2), None);
    let error = refused(&h, 91, "maker", 100.0);
    assert!(error.contains("at most 175.1 "), "{error}");
}

#[test]
fn only_the_reference_read_takes_minus_2043_as_no_reference() {
    let mut h = spot(BY_SIDE);
    amend(&mut h, 91, "maker", Some(9100.0), None);
    answer_reference(&mut h, 200, &reference("null"));
    let read = h.take("/api/v3/avgPrice");
    h.reply(
        read.id,
        400,
        "",
        r#"{"code":-2043,"msg":"This symbol doesn't have a reference price."}"#,
    );
    let error = refused(&h, 91, "maker", 9000.0);
    assert!(error.contains("could not be read"), "{error}");
}

#[test]
fn the_replacement_carries_the_price_the_band_approved_across_a_tick_refresh() {
    // A malformed sibling makes discovery read exchangeInfo again while the amend waits.
    let mut h = spot_with(&spot_catalogue("0.1", BY_SIDE, r#",{"symbol":7}"#));
    amend(&mut h, 91, "maker", Some(12000.01), None);
    let read = h.take("/api/v3/referencePrice");
    while !h.has_request("/api/v3/exchangeInfo") {
        h.advance(1_000.0);
    }
    h.respond(
        "/api/v3/exchangeInfo",
        200,
        &spot_catalogue("0.01", BY_SIDE, ""),
    );
    h.reply(read.id, 200, "", &reference(r#""10000""#));
    let cancel = h.take(SPOT_ORDER);
    assert_eq!(cancel.method, Method::Delete);
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"symbol":"BTCUSDT","orderId":12,"clientOrderId":"cancel-request","origClientOrderId":"maker","origQty":"7","executedQty":"0","status":"CANCELED"}"#,
    );
    let replacement = h.take(SPOT_ORDER);
    assert_eq!(replacement.method, Method::Post);
    let price = replacement
        .url
        .split(['?', '&'])
        .find_map(|field| field.strip_prefix("price="));
    assert_eq!(price, Some("12000"), "{}", replacement.url);
}

#[test]
fn a_successful_catalogue_without_the_filter_withdraws_the_band() {
    let first = PM_EXCHANGE_INFO.replace(r#"]}]}"#, r#"]},{"symbol":7}]}"#);
    let mut h = pm_with(&first, support::PREMIUM);
    while !h.has_request("/fapi/v1/exchangeInfo") {
        h.advance(1_000.0);
    }
    let without_band = PM_EXCHANGE_INFO.replace(
        r#",{"filterType":"PERCENT_PRICE","multiplierUp":"1.0300","multiplierDown":"0.9700","multiplierDecimal":"4"}"#,
        "",
    );
    assert_ne!(without_band, PM_EXCHANGE_INFO);
    h.respond("/fapi/v1/exchangeInfo", 200, &without_band);
    h.requests.clear();
    amend(&mut h, 91, "maker", Some(104.0), None);
    cancels(&mut h, PM_ORDER);
}

/// Amend across a tick refresh during the reference read; the replacement's wire price.
fn replaced_across_refresh(from: &str, to: &str, id: &str, price: f64, reference: &str) -> String {
    let mut h = spot_with(&spot_catalogue(from, BY_SIDE, r#",{"symbol":7}"#));
    amend(&mut h, 91, id, Some(price), None);
    let read = h.take("/api/v3/referencePrice");
    while !h.has_request("/api/v3/exchangeInfo") {
        h.advance(1_000.0);
    }
    h.respond(
        "/api/v3/exchangeInfo",
        200,
        &spot_catalogue(to, BY_SIDE, ""),
    );
    h.reply(read.id, 200, "", &self::reference(reference));
    let cancel = h.take(SPOT_ORDER);
    assert_eq!(cancel.method, Method::Delete);
    let (native, client) = if id == "maker" {
        (12, "maker")
    } else {
        (13, "taker")
    };
    h.reply(
        cancel.id,
        200,
        "",
        &format!(r#"{{"symbol":"BTCUSDT","orderId":{native},"clientOrderId":"cancel-request","origClientOrderId":"{client}","origQty":"7","executedQty":"0","status":"CANCELED"}}"#),
    );
    let replacement = h.take(SPOT_ORDER);
    assert_eq!(replacement.method, Method::Post);
    replacement
        .url
        .split(['?', '&'])
        .find_map(|field| field.strip_prefix("price="))
        .expect("a priced replacement")
        .to_owned()
}

#[test]
fn a_coarser_tick_refresh_keeps_the_replacement_inside_the_band() {
    // 10000.05 × 1.2 = 12000.06 and × 0.8 = 8000.04: on a 0.1 tick, 12000.1 and 8000
    // would each cross the edge; the replacement takes the furthest tick inside instead.
    assert_eq!(
        replaced_across_refresh("0.01", "0.1", "maker", 12000.06, r#""10000.05""#),
        "12000"
    );
    assert_eq!(
        replaced_across_refresh("0.01", "0.1", "taker", 8000.04, r#""10000.05""#),
        "8000.1"
    );
    // Away from an edge the refresh only re-rounds.
    assert_eq!(
        replaced_across_refresh("0.01", "0.1", "maker", 11000.04, r#""10000.05""#),
        "11000"
    );
}

/// A band one tick of 0.01 wide around 10000.05, with no 0.1 tick inside it.
const NARROW: &str = r#",{"filterType":"PERCENT_PRICE_BY_SIDE","bidMultiplierUp":"1.000001","bidMultiplierDown":"0.999999","askMultiplierUp":"1.000001","askMultiplierDown":"0.999999","avgPriceMins":5}"#;

#[test]
fn a_tick_refresh_leaving_no_price_in_the_band_refuses_before_the_cancel() {
    let mut h = spot_with(&spot_catalogue("0.01", NARROW, r#",{"symbol":7}"#));
    amend(&mut h, 91, "maker", Some(10000.05), None);
    let read = h.take("/api/v3/referencePrice");
    while !h.has_request("/api/v3/exchangeInfo") {
        h.advance(1_000.0);
    }
    h.respond(
        "/api/v3/exchangeInfo",
        200,
        &spot_catalogue("0.1", NARROW, ""),
    );
    h.reply(read.id, 200, "", &reference(r#""10000.05""#));
    assert!(!h.has_request(SPOT_ORDER), "no cancel may follow");
    let error = h.result(91).unwrap().clone().unwrap_err();
    assert!(
        error.contains("no price on its current tick size fits"),
        "{error}"
    );
    assert_eq!(
        h.engine.store().order("maker").unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn a_tick_refresh_after_the_cancel_never_sends_a_price_outside_the_band() {
    let mut h = spot_with(&spot_catalogue("0.01", NARROW, r#",{"symbol":7}"#));
    amend(&mut h, 91, "maker", Some(10000.05), None);
    let read = h.take("/api/v3/referencePrice");
    while !h.has_request("/api/v3/exchangeInfo") {
        h.advance(1_000.0);
    }
    let refresh = h.take("/api/v3/exchangeInfo");
    h.reply(read.id, 200, "", &reference(r#""10000.05""#));
    let cancel = h.take(SPOT_ORDER);
    assert_eq!(cancel.method, Method::Delete);
    h.reply(refresh.id, 200, "", &spot_catalogue("0.1", NARROW, ""));
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"symbol":"BTCUSDT","orderId":12,"clientOrderId":"cancel-request","origClientOrderId":"maker","origQty":"7","executedQty":"0","status":"CANCELED"}"#,
    );
    assert!(!h.has_request(SPOT_ORDER), "no out-of-band replacement");
    let error = h.result(91).unwrap().clone().unwrap_err();
    assert_eq!(
        error,
        "Your BTCUSDT order was cancelled and its replacement was declined: no price on its new tick size fits Binance's price band"
    );
}

#[test]
fn pm_replacement_stays_inside_the_mark_band_across_a_tick_refresh() {
    // 100.05 × 1.03 = 103.0515: 103.05 on a 0.01 tick, but 103.1 once re-rounded on 0.1.
    let premium = r#"[{"symbol":"BTCUSDT","markPrice":"100.05","indexPrice":"100","lastFundingRate":"0.0001","nextFundingTime":1700000000000}]"#;
    let fine = PM_EXCHANGE_INFO.replace(r#""tickSize":"0.10""#, r#""tickSize":"0.01""#);
    assert_ne!(fine, PM_EXCHANGE_INFO);
    let mut h = pm_with(&fine.replace(r#"]}]}"#, r#"]},{"symbol":7}]}"#), premium);
    amend(&mut h, 91, "maker", Some(103.05), None);
    let cancel = h.take(PM_ORDER);
    assert_eq!(cancel.method, Method::Delete);
    while !h.has_request("/fapi/v1/exchangeInfo") {
        h.advance(1_000.0);
    }
    h.respond("/fapi/v1/exchangeInfo", 200, PM_EXCHANGE_INFO);
    h.reply(
        cancel.id,
        200,
        "",
        r#"{"symbol":"BTCUSDT","orderId":12,"clientOrderId":"maker","origQty":"7","executedQty":"0","status":"CANCELED"}"#,
    );
    let replacement = h.take(PM_ORDER);
    assert_eq!(replacement.method, Method::Post);
    let price = replacement
        .url
        .split(['?', '&'])
        .find_map(|field| field.strip_prefix("price="));
    assert_eq!(price, Some("103"), "{}", replacement.url);
}
