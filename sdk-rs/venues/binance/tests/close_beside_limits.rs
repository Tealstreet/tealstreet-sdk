//! A reduce-only order in one-way mode while closing limits already reserve the position:
//! Binance refuses it with -4118. A close of the whole position cancels those limits, never
//! a stop, and is sent once more; any other order is refused naming them.
mod support;

use safe_cex_engine::error::{Outcome, VenueError};
use safe_cex_engine::model::{OrderSide, OrderType, PlaceOrderOpts};
use safe_cex_engine::{Command, Event, HttpRequest, Method};
use safe_cex_venue_binance::Variant;
use support::{Harness, Options, keyed};

const ORDER: &str = "/fapi/v1/order";
const BATCH: &str = "/fapi/v1/batchOrders";
const RESERVED: &str = r#"{"code":-4118,"msg":"ReduceOnly Order Failed. Please check your existing position and open orders"}"#;
const PLACED: &str = r#"{"orderId":900,"symbol":"BTCUSDT","clientOrderId":"c"}"#;
const STOP: &str = r#"{"algoId":2146760,"clientAlgoId":"c2146760","algoType":"CONDITIONAL","orderType":"STOP_MARKET","symbol":"BTCUSDT","side":"SELL","positionSide":"BOTH","timeInForce":"GTC","quantity":"0","algoStatus":"NEW","triggerPrice":"85000","price":"0","workingType":"CONTRACT_PRICE","reduceOnly":false,"closePosition":true,"createTime":1750485492076}"#;

fn limit(id: u64, side: &str, size: &str, price: &str, reduce: bool) -> String {
    format!(
        r#"{{"avgPrice":"0","clientOrderId":"x{id}","executedQty":"0","orderId":{id},"origQty":"{size}","origType":"LIMIT","price":"{price}","reduceOnly":{reduce},"side":"{side}","positionSide":"BOTH","status":"NEW","symbol":"BTCUSDT","time":1579276756075,"timeInForce":"GTC","type":"LIMIT","updateTime":1579276756075}}"#
    )
}

/// A long of 0.010 BTC with a stop for all of it and these orders.
fn ready(orders: &[String]) -> Harness {
    let mut h = Harness::started(keyed(Variant::UsdM, "test-key", "test-seed"));
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond("/fapi/v1/leverageBracket", 200, "[]");
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.respond("/fapi/v1/listenKey", 200, r#"{"listenKey":"private-key"}"#);
    h.respond(
        "/fapi/v1/positionSide/dual",
        200,
        r#"{"dualSidePosition":false}"#,
    );
    h.respond(
        "/fapi/v3/positionRisk",
        200,
        r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"0.010","entryPrice":"95000","markPrice":"95000","unRealizedProfit":"0","liquidationPrice":"0","notional":"950"}]"#,
    );
    h.respond("/fapi/v1/symbolConfig", 200, "[]");
    h.respond("/fapi/v3/account", 200, r#"{"assets":[]}"#);
    h.respond(
        "/fapi/v1/openOrders",
        200,
        &format!("[{}]", orders.join(",")),
    );
    h.respond("/fapi/v1/openAlgoOrders", 200, &format!("[{STOP}]"));
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsOpened { socket });
    h.answer_open_reads();
    h.requests.clear();
    h
}

fn reserving() -> Vec<String> {
    vec![limit(71, "SELL", "0.010", "99000", true)]
}

fn close(amount: f64) -> PlaceOrderOpts {
    let mut order: PlaceOrderOpts = serde_json::from_value(serde_json::json!({
        "symbol": "BTCUSDT", "type": "market", "side": "sell", "amount": amount,
    }))
    .unwrap();
    order.reduce_only = Some(true);
    order
}

fn place(h: &mut Harness, orders: Vec<PlaceOrderOpts>) {
    h.event(Event::Command(Command::PlaceOrders { command: 5, orders }));
}

fn param(request: &HttpRequest, name: &str) -> Option<String> {
    let query = request.url.split_once('?')?.1;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
        .map(str::to_owned)
}

/// The next request is this market close; returns its client order ID too.
fn sent(h: &mut Harness, quantity: &str) -> (HttpRequest, String) {
    let request = h.take(ORDER);
    assert_eq!(request.method, Method::Post);
    assert_eq!(param(&request, "type").as_deref(), Some("MARKET"));
    assert_eq!(param(&request, "reduceOnly").as_deref(), Some("true"));
    assert_eq!(param(&request, "quantity").as_deref(), Some(quantity));
    let client = param(&request, "newClientOrderId").unwrap();
    (request, client)
}

/// The whole close was refused over the limits; what follows is under test.
fn refused(orders: &[String]) -> (Harness, String) {
    let mut h = ready(orders);
    place(&mut h, vec![close(0.01)]);
    let (request, client) = sent(&mut h, "0.01");
    h.reply(request.id, 400, "", RESERVED);
    (h, client)
}

fn cancelled(id: u64) -> String {
    format!(
        r#"{{"orderId":{id},"symbol":"BTCUSDT","clientOrderId":"x{id}","status":"CANCELED","origQty":"0.010","executedQty":"0"}}"#
    )
}

fn take_cancel(h: &mut Harness, id: u64) -> HttpRequest {
    let request = h.take(ORDER);
    assert_eq!(request.method, Method::Delete);
    assert_eq!(param(&request, "orderId"), Some(id.to_string()));
    request
}

fn failure(h: &Harness) -> &VenueError {
    &h.failures.iter().find(|(id, _)| *id == 5).expect("fails").1
}

fn nothing_more(h: &Harness) {
    for path in [ORDER, BATCH, "/fapi/v1/algoOrder"] {
        assert!(!h.has_request(path), "nothing more is sent to {path}");
    }
}

#[test]
fn a_whole_close_cancels_the_reserving_limit_and_goes_once_more() {
    let (mut h, client) = refused(&reserving());
    let cancel = take_cancel(&mut h, 71);
    let told = "Binance refused to close your BTCUSDT position, because 1 closing limit order(s) reserve it";
    assert!(h.logs.iter().any(|message| message.starts_with(told)));
    assert!(!h.has_request(ORDER), "the close waits for the cancel");
    h.reply(cancel.id, 200, "", &cancelled(71));
    let (again, same) = sent(&mut h, "0.01");
    assert_eq!(same, client, "the refused ID was never used");
    h.reply(again.id, 200, "", PLACED);
    assert!(h.failures.is_empty(), "{:?}", h.failures);
    // The refusal that the second close made good is no error to the trader.
    assert!(
        h.errors.is_empty() && h.command_errors.is_empty(),
        "{:?}",
        h.errors
    );
    assert!(
        h.engine.store().order("2146760").is_some(),
        "the stop stays"
    );
    nothing_more(&h);
}

#[test]
fn only_closing_limits_of_this_side_are_cancelled() {
    let (mut h, _) = refused(&[
        limit(71, "SELL", "0.004", "99000", true),
        limit(72, "SELL", "0.006", "99500", true),
        limit(73, "BUY", "0.010", "90000", false),
        limit(74, "SELL", "0.020", "99900", false),
    ]);
    let cancel = h.take(BATCH);
    assert_eq!(cancel.method, Method::Delete);
    assert!(cancel.url.contains("71") && cancel.url.contains("72"));
    assert!(!cancel.url.contains("73") && !cancel.url.contains("74"));
    let answer = format!("[{},{}]", cancelled(71), cancelled(72));
    h.reply(cancel.id, 200, "", &answer);
    let (again, _) = sent(&mut h, "0.01");
    h.reply(again.id, 200, "", PLACED);
    assert!(h.failures.is_empty(), "{:?}", h.failures);
}

#[test]
fn a_second_refusal_ends_it_and_says_the_position_is_open() {
    let (mut h, _) = refused(&reserving());
    let cancel = take_cancel(&mut h, 71);
    h.reply(cancel.id, 200, "", &cancelled(71));
    let (again, _) = sent(&mut h, "0.01");
    h.reply(again.id, 400, "", RESERVED);
    let error = failure(&h);
    assert!(
        error.message.starts_with("Your BTCUSDT position is still open. Its closing limits were cancelled, but the close was refused again"),
        "{}",
        error.message
    );
    assert_eq!(error.venue_code.as_deref(), Some("-4118"));
    nothing_more(&h);
}

#[test]
fn a_refused_cancel_sends_no_second_close() {
    let (mut h, _) = refused(&reserving());
    let cancel = take_cancel(&mut h, 71);
    let body = r#"{"code":-1102,"msg":"Mandatory parameter was not sent."}"#;
    h.reply(cancel.id, 400, "", body);
    let message = &failure(&h).message;
    assert!(
        message.starts_with("Your BTCUSDT position is still open. Binance didn’t cancel the closing limit that reserves it, so the close was not sent again"),
        "{message}"
    );
    nothing_more(&h);
}

/// An answer that proves nothing, and none at all.
fn unanswered(h: &mut Harness, request: &HttpRequest, lost: bool) {
    if lost {
        h.event(Event::HttpFailed {
            request: request.id,
            error: "connection reset",
        });
    } else {
        h.reply(request.id, 503, "", "upstream timed out");
    }
}

#[test]
fn an_unanswered_cancel_sends_no_second_close() {
    for (lost, says) in [
        (
            true,
            "Your BTCUSDT position is still open. We couldn’t confirm that its closing limits were cancelled, so the close was not sent again",
        ),
        // On a 5xx after a refusal the engine shows its own words on every exchange.
        (
            false,
            safe_cex_engine::request_context::UNKNOWN_AFTER_REFUSAL,
        ),
    ] {
        let (mut h, _) = refused(&reserving());
        let cancel = take_cancel(&mut h, 71);
        unanswered(&mut h, &cancel, lost);
        let error = failure(&h);
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{lost}");
        assert!(error.message.contains(says), "{lost} {}", error.message);
        nothing_more(&h);
    }
}

#[test]
fn an_unanswered_second_close_is_unknown_and_never_repeated() {
    for lost in [true, false] {
        let (mut h, _) = refused(&reserving());
        let cancel = take_cancel(&mut h, 71);
        h.reply(cancel.id, 200, "", &cancelled(71));
        let (again, _) = sent(&mut h, "0.01");
        unanswered(&mut h, &again, lost);
        let error = failure(&h);
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{lost}");
        assert!(
            error.message.contains("Your BTCUSDT position may still be open. Its closing limits were cancelled, but we couldn’t confirm the close"),
            "{lost} {}",
            error.message
        );
        nothing_more(&h);
    }
}

#[test]
fn an_unanswered_first_close_cancels_nothing() {
    let mut h = ready(&reserving());
    place(&mut h, vec![close(0.01)]);
    let (request, _) = sent(&mut h, "0.01");
    h.reply(request.id, 503, "", "upstream timed out");
    assert_eq!(failure(&h).outcome, Some(Outcome::Unknown));
    nothing_more(&h);
}

/// A limit that filled or was cancelled meanwhile reserves nothing any more.
#[test]
fn a_limit_that_is_already_gone_does_not_hold_the_close() {
    let (mut h, _) = refused(&reserving());
    let cancel = take_cancel(&mut h, 71);
    h.reply(
        cancel.id,
        400,
        "",
        r#"{"code":-2011,"msg":"Unknown order sent."}"#,
    );
    let (again, _) = sent(&mut h, "0.01");
    h.reply(again.id, 200, "", PLACED);
    assert!(h.failures.is_empty(), "{:?}", h.failures);
}

#[test]
fn a_partial_close_is_refused_naming_the_limits() {
    for (orders, says) in [
        (
            reserving(),
            "Your open sell limit (0.01 BTC at 99000) and this order are together larger than your BTCUSDT position, so Binance refused this order. Cancel that limit first, or close the whole position.",
        ),
        (
            vec![
                limit(71, "SELL", "0.004", "99000", true),
                limit(72, "SELL", "0.006", "99500", true),
            ],
            "Your open sell limits (0.004 BTC at 99000, 0.006 BTC at 99500) and this order are together larger than your BTCUSDT position, so Binance refused this order. Cancel them first, or close the whole position.",
        ),
    ] {
        let mut h = ready(&orders);
        place(&mut h, vec![close(0.005)]);
        let (request, _) = sent(&mut h, "0.005");
        h.reply(request.id, 400, "", RESERVED);
        let error = failure(&h);
        assert_eq!(error.message, says);
        assert_eq!(error.outcome, Some(Outcome::Rejected));
        nothing_more(&h);
    }
}

#[test]
fn a_closing_limit_for_the_whole_size_is_refused_and_cancels_nothing() {
    let mut h = ready(&reserving());
    let order = PlaceOrderOpts {
        kind: OrderType::Limit,
        price: Some(98_000.0),
        side: OrderSide::Sell,
        ..close(0.01)
    };
    place(&mut h, vec![order]);
    let request = h.take(ORDER);
    h.reply(request.id, 400, "", RESERVED);
    assert!(
        failure(&h)
            .message
            .contains("together larger than your BTCUSDT position")
    );
    nothing_more(&h);
}

/// It may be there to open a short, so it is named and never cancelled.
#[test]
fn a_limit_that_is_not_reduce_only_is_named_and_stays() {
    let plain = || limit(74, "SELL", "0.020", "99900", false);
    let says = "Your open sell limit (0.02 BTC at 99900) and this order are together larger than your BTCUSDT position, so Binance refused this order. Cancel that limit first.";
    let (h, _) = refused(&[plain()]);
    assert_eq!(failure(&h).message, says);
    nothing_more(&h);

    // Beside a closing limit: that one goes, and the second refusal names what is left.
    let (mut h, _) = refused(&[limit(71, "SELL", "0.010", "99000", true), plain()]);
    let cancel = take_cancel(&mut h, 71);
    h.reply(cancel.id, 200, "", &cancelled(71));
    let (again, _) = sent(&mut h, "0.01");
    h.reply(again.id, 400, "", RESERVED);
    let message = &failure(&h).message;
    assert!(
        message.contains("the close was refused again") && message.contains(says),
        "{message}"
    );
    nothing_more(&h);
}

/// With no closing limit in the list there is nothing to cancel: Binance's own words stay.
#[test]
fn without_a_known_closing_limit_the_refusal_stands() {
    let (h, _) = refused(&[]);
    assert!(failure(&h).message.contains("ReduceOnly Order Failed"));
    nothing_more(&h);
}

/// Portfolio Margin, where this was measured: its orders are cancelled by client ID.
#[test]
fn portfolio_margin_does_the_same() {
    let mut h = Harness::started(Options {
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        portfolio_margin: true,
        ..Options::default()
    });
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond("/papi/v1/um/leverageBracket", 200, "[]");
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.respond("/papi/v1/listenKey", 200, r#"{"listenKey":"pmkey"}"#);
    h.respond(
        "/papi/v1/um/positionSide/dual",
        200,
        r#"{"dualSidePosition":false}"#,
    );
    h.respond("/papi/v1/um/positionRisk", 200, r#"[{"entryPrice":"95000.0","leverage":"20","markPrice":"96000.0","maxNotionalValue":"6000000.0","positionAmt":"0.010","notional":"960.0","symbol":"BTCUSDT","unRealizedProfit":"10.0","liquidationPrice":"80000.5","positionSide":"BOTH","updateTime":1720736417660}]"#);
    h.respond("/papi/v1/um/symbolConfig", 200, "[]");
    h.respond("/papi/v1/balance", 200, "[]");
    h.respond(
        "/papi/v1/um/openOrders",
        200,
        &format!("[{}]", limit(71, "SELL", "0.010", "99000", true)),
    );
    h.respond("/papi/v1/um/algo/openAlgoOrders", 200, "[]");
    for path in ["/public/ws", "/market/ws", "/pm/ws"] {
        let socket = h.socket(path).unwrap();
        h.event(Event::WsOpened { socket });
    }
    h.answer_open_reads();
    h.requests.clear();

    place(&mut h, vec![close(0.01)]);
    let path = "/papi/v1/um/order";
    let first = h.take(path);
    h.reply(first.id, 400, "", RESERVED);
    let cancel = h.take(path);
    assert_eq!(cancel.method, Method::Delete);
    assert_eq!(param(&cancel, "origClientOrderId").as_deref(), Some("x71"));
    h.reply(cancel.id, 200, "", &cancelled(71));
    let again = h.take(path);
    assert_eq!(again.method, Method::Post);
    assert_eq!(
        param(&again, "newClientOrderId"),
        param(&first, "newClientOrderId")
    );
    h.reply(again.id, 200, "", PLACED);
    assert!(h.failures.is_empty(), "{:?}", h.failures);
}
