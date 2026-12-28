//! A whole-position stop or take profit placed over an existing one: Binance allows one per
//! direction, so the old one is cancelled first and must come back if the new one is refused.
mod support;

use safe_cex_engine::error::{Outcome, Protection, VenueError};
use safe_cex_engine::model::{OrderSide, OrderStatus, OrderType, PlaceOrderOpts, StopTriggerType};
use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
use safe_cex_engine::{Command, Event, HttpRequest, Method};
use safe_cex_venue_binance::Variant;
use support::{Harness, keyed};

const ALGO: &str = "/fapi/v1/algoOrder";
const STOP: &str = "2146760";
const TAKE_PROFIT: &str = "2146770";
const CANCELLED: &str = r#"{"algoId":2146760,"clientAlgoId":"x","code":"200","msg":"success"}"#;
const NO_POSITION: &str =
    r#"{"code":-4509,"msg":"Time in Force (TIF) GTE can only be used with open positions."}"#;
const EXISTS: &str = r#"{"code":-4130,"msg":"An open stop or take profit order with GTE and closePosition in the direction is existing."}"#;
const WOULD_TRIGGER: &str = r#"{"code":-2021,"msg":"Order would immediately trigger."}"#;

fn row(id: &str, kind: &str, trigger: &str, side: &str, position: &str) -> String {
    format!(
        r#"{{"algoId":{id},"clientAlgoId":"c{id}","algoType":"CONDITIONAL","orderType":"{kind}","symbol":"BTCUSDT","side":"{side}","positionSide":"{position}","timeInForce":"GTC","quantity":"0","algoStatus":"NEW","triggerPrice":"{trigger}","price":"0","workingType":"CONTRACT_PRICE","reduceOnly":false,"closePosition":true,"createTime":1750485492076}}"#
    )
}

fn ready_with(hedged: bool, algos: &[String]) -> Harness {
    let options = keyed(Variant::UsdM, "test-key", "test-seed");
    loaded(Harness::started(options), hedged, algos)
}

fn loaded(mut h: Harness, hedged: bool, algos: &[String]) -> Harness {
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond("/fapi/v1/leverageBracket", 200, "[]");
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.respond("/fapi/v1/listenKey", 200, r#"{"listenKey":"private-key"}"#);
    h.respond(
        "/fapi/v1/positionSide/dual",
        200,
        &format!(r#"{{"dualSidePosition":{hedged}}}"#),
    );
    let (side, size) = if hedged {
        ("SHORT", "-0.010")
    } else {
        ("BOTH", "0.010")
    };
    h.respond(
        "/fapi/v3/positionRisk",
        200,
        &format!(r#"[{{"symbol":"BTCUSDT","positionSide":"{side}","positionAmt":"{size}","entryPrice":"95000","markPrice":"95000","unRealizedProfit":"0","liquidationPrice":"0","notional":"950"}}]"#),
    );
    h.respond("/fapi/v1/symbolConfig", 200, "[]");
    h.respond("/fapi/v3/account", 200, r#"{"assets":[]}"#);
    h.respond("/fapi/v1/openOrders", 200, "[]");
    h.respond(
        "/fapi/v1/openAlgoOrders",
        200,
        &format!("[{}]", algos.join(",")),
    );
    let socket = h.socket("/private/ws").unwrap();
    h.event(Event::WsOpened { socket });
    h.answer_open_position_read();
    price_is(&mut h, 95_000.0);
    h
}

fn both() -> [String; 2] {
    [
        row(STOP, "STOP_MARKET", "85000", "SELL", "BOTH"),
        row(TAKE_PROFIT, "TAKE_PROFIT_MARKET", "99000", "SELL", "BOTH"),
    ]
}

fn ready() -> Harness {
    ready_with(false, &both())
}

fn price_is(h: &mut Harness, price: f64) {
    h.engine.store_mut().update_ticker("BTCUSDT", |ticker| {
        ticker.mark = price;
        ticker.last = price;
    });
}

fn whole(kind: OrderType, side: OrderSide, price: f64) -> PlaceOrderOpts {
    let mut order: PlaceOrderOpts = serde_json::from_value(serde_json::json!({
        "symbol": "BTCUSDT", "type": "limit", "side": "buy", "amount": 0.0, "price": price,
    }))
    .unwrap();
    order.kind = kind;
    order.side = side;
    order.close = Some(true);
    order
}

fn stop(price: f64) -> PlaceOrderOpts {
    whole(OrderType::StopLoss, OrderSide::Sell, price)
}

fn place(h: &mut Harness, orders: Vec<PlaceOrderOpts>) {
    h.event(Event::Command(Command::PlaceOrders { command: 5, orders }));
}

fn param(request: &HttpRequest, name: &str) -> Option<String> {
    request
        .url
        .split_once('?')?
        .1
        .split('&')
        .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
        .map(str::to_owned)
}

fn failure(h: &Harness) -> &VenueError {
    &h.failures.iter().find(|(id, _)| *id == 5).expect("fails").1
}

fn cancel(h: &mut Harness, id: &str) {
    let cancel = h.take(ALGO);
    assert_eq!(cancel.method, Method::Delete);
    assert_eq!(param(&cancel, "algoId").as_deref(), Some(id));
    h.reply(cancel.id, 200, "", &CANCELLED.replace(STOP, id));
}

fn sent(h: &mut Harness, kind: &str, trigger: &str) -> HttpRequest {
    let placed = h.take(ALGO);
    assert_eq!(placed.method, Method::Post);
    assert_eq!(param(&placed, "type").as_deref(), Some(kind));
    assert_eq!(param(&placed, "triggerPrice").as_deref(), Some(trigger));
    assert_eq!(param(&placed, "closePosition").as_deref(), Some("true"));
    placed
}

/// The new stop at 90000 is refused with `refusal`, once the old one at 85000 was cancelled.
fn refused(refusal: &str) -> Harness {
    let mut h = ready();
    place(&mut h, vec![stop(90_000.0)]);
    cancel(&mut h, STOP);
    let new = sent(&mut h, "STOP_MARKET", "90000");
    h.reply(new.id, 400, "", refusal);
    h
}

fn rows(error: &VenueError) -> Vec<&ElementResult> {
    let elements = error.elements.as_ref().expect("reported rows");
    elements.iter().map(|element| &element.result).collect()
}

/// The refused stop's own row carries the command's words, for a caller that shows rows.
fn assert_row_says_it(error: &VenueError) {
    let rows = rows(error);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(matches!(
        rows[0],
        ElementResult::Applied {
            effect: AppliedEffect::Cancel,
            ..
        }
    ));
    match rows[1] {
        ElementResult::NotSent { error: Some(row) } => assert_eq!(row.message, error.message),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_refused_new_stop_puts_the_old_one_back_at_once() {
    let mut h = refused(WOULD_TRIGGER);
    let back = sent(&mut h, "STOP_MARKET", "85000");
    assert_eq!(param(&back, "side").as_deref(), Some("SELL"));
    // Its own trigger source, not the refused one's (mark by default).
    assert_eq!(
        param(&back, "workingType").as_deref(),
        Some("CONTRACT_PRICE")
    );
    h.reply(back.id, 200, "", r#"{"algoId":2146799,"algoStatus":"NEW"}"#);
    let error = failure(&h);
    assert_eq!(
        error.message,
        "Your new BTCUSDT stop was refused, so your old stop at 85000 was put back: Order would immediately trigger."
    );
    // The old stop has a new order ID, so the command isn't a clean rejection.
    assert_eq!(error.outcome, None);
    assert_eq!(error.protection, Some(Protection::Restored));
    assert_eq!(error.venue_code.as_deref(), Some("-2021"));
    assert_row_says_it(error);
    assert!(!h.has_request(ALGO), "once only");
}

#[test]
fn a_put_back_that_is_refused_too_says_there_is_no_stop() {
    let mut h = refused(WOULD_TRIGGER);
    let back = sent(&mut h, "STOP_MARKET", "85000");
    h.reply(
        back.id,
        400,
        "",
        r#"{"code":-4045,"msg":"Reach max stop order limit."}"#,
    );
    let error = failure(&h);
    assert_eq!(error.protection, Some(Protection::Unprotected));
    assert!(
        error
            .message
            .starts_with("Your BTCUSDT long position has no stop"),
        "{}",
        error.message
    );
    assert!(error.message.contains("Reach max stop order limit"));
    assert_row_says_it(error);
    assert!(!h.has_request(ALGO), "never loops");
}

#[test]
fn an_unconfirmed_put_back_is_neither_restored_nor_unprotected() {
    let mut h = refused(WOULD_TRIGGER);
    let back = sent(&mut h, "STOP_MARKET", "85000");
    h.event(Event::HttpFailed {
        request: back.id,
        error: "connection reset",
    });
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.protection, None);
    assert!(
        error
            .message
            .contains("restoring the original wasn’t confirmed"),
        "{}",
        error.message
    );
    assert!(matches!(rows(error)[1], ElementResult::Unknown { .. }));
    assert!(!h.has_request(ALGO));
}

#[test]
fn an_unconfirmed_new_stop_never_adds_the_old_one_beside_it() {
    for lost in [true, false] {
        let mut h = ready();
        place(&mut h, vec![stop(90_000.0)]);
        cancel(&mut h, STOP);
        let new = sent(&mut h, "STOP_MARKET", "90000");
        if lost {
            h.event(Event::HttpFailed {
                request: new.id,
                error: "connection reset",
            });
        } else {
            h.reply(
                new.id,
                503,
                "",
                r#"{"code":-1007,"msg":"Timeout waiting for response from backend server."}"#,
            );
        }
        assert!(!h.has_request(ALGO), "{lost}");
        let error = failure(&h);
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{lost}");
        assert_eq!(error.protection, None, "{lost}");
        assert!(
            error
                .message
                .contains("stop was cancelled, but its replacement wasn’t confirmed"),
            "{lost} {}",
            error.message
        );
    }
}

#[test]
fn an_accepted_new_stop_completes_as_before() {
    let mut h = ready();
    place(&mut h, vec![stop(90_000.0)]);
    cancel(&mut h, STOP);
    let new = sent(&mut h, "STOP_MARKET", "90000");
    h.reply(new.id, 200, "", r#"{"algoId":2146761}"#);
    assert_eq!(h.result(5), Some(&Ok(r#"["2146761"]"#.to_owned())));
    assert!(!h.has_request(ALGO));
}

#[test]
fn a_stop_that_would_fire_at_once_is_refused_with_the_old_one_untouched() {
    let mut h = ready();
    place(&mut h, vec![stop(96_000.0)]);
    assert!(!h.has_request(ALGO), "nothing is cancelled");
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("your BTCUSDT stop is unchanged"),
        "{}",
        error.message
    );
    let old = h.engine.store().order(STOP).unwrap();
    assert_eq!(old.status, OrderStatus::Open);
}

#[test]
fn a_failed_cancel_sends_no_new_stop_and_says_where_the_old_one_is() {
    for (status, body, outcome, says) in [
        (
            400,
            r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action."}"#,
            Outcome::Rejected,
            "Your old BTCUSDT stop at 85000 is still there, and the new one was not sent",
        ),
        (
            503,
            r#"{"code":-1001,"msg":"Internal error; unable to process your request."}"#,
            Outcome::Unknown,
            "Your old BTCUSDT stop at 85000 may have been cancelled, and the new one was not sent",
        ),
    ] {
        let mut h = ready();
        place(&mut h, vec![stop(90_000.0)]);
        let cancel = h.take(ALGO);
        h.reply(cancel.id, status, "", body);
        assert!(!h.has_request(ALGO), "{status}");
        let error = failure(&h);
        assert_eq!(error.outcome, Some(outcome), "{status}");

        assert!(error.message.contains(says), "{status} {}", error.message);
    }
}

#[test]
fn an_old_stop_that_was_already_gone_is_not_put_back() {
    let mut h = ready();
    place(&mut h, vec![stop(90_000.0)]);
    let cancel = h.take(ALGO);
    h.reply(
        cancel.id,
        400,
        "",
        r#"{"code":-2011,"msg":"Unknown order sent."}"#,
    );
    let new = sent(&mut h, "STOP_MARKET", "90000");
    h.reply(new.id, 400, "", WOULD_TRIGGER);
    assert!(!h.has_request(ALGO), "it may have filled");
    let error = failure(&h);
    assert_eq!(error.protection, None);
    assert!(
        error
            .message
            .contains("was already closed (filled or cancelled)"),
        "{}",
        error.message
    );
}

/// Binance says so twice, for the new stop and for the old one: only then is it believed.
#[test]
fn a_position_closed_meanwhile_needs_no_stop_back() {
    for first in [NO_POSITION, WOULD_TRIGGER] {
        let mut h = refused(first);
        let back = sent(&mut h, "STOP_MARKET", "85000");
        h.reply(back.id, 400, "", NO_POSITION);
        assert!(!h.has_request(ALGO));
        let error = failure(&h);
        assert_eq!(error.outcome, None);
        assert_eq!(error.protection, None);
        assert_eq!(
            error.message,
            "Your BTCUSDT long position is already closed, so its stop was not replaced"
        );
    }
}

#[test]
fn another_stop_placed_meanwhile_is_left_in_force() {
    for first in [EXISTS, WOULD_TRIGGER] {
        let mut h = ready();
        place(&mut h, vec![stop(90_000.0)]);
        cancel(&mut h, STOP);
        let new = sent(&mut h, "STOP_MARKET", "90000");
        // Its row is here already: the put-back must not cancel it.
        let mut other = h.engine.store().order(STOP).unwrap().clone();
        other.id = "2146900".into();
        other.status = OrderStatus::Open;
        h.engine.store_mut().upsert_order(other);
        h.reply(new.id, 400, "", first);
        let back = sent(&mut h, "STOP_MARKET", "85000");
        h.reply(back.id, 400, "", EXISTS);
        assert!(!h.has_request(ALGO));
        let error = failure(&h);
        assert_eq!(error.outcome, None);
        assert_eq!(error.protection, None);
        assert!(
            error
                .message
                .contains("another stop for the whole position is already open"),
            "{}",
            error.message
        );
    }
}

#[test]
fn a_refused_stop_leaves_the_take_profit_beside_it_alone() {
    let mut h = ready();
    place(
        &mut h,
        vec![
            stop(90_000.0),
            whole(OrderType::TakeProfit, OrderSide::Sell, 98_000.0),
        ],
    );
    cancel(&mut h, STOP);
    let new = sent(&mut h, "STOP_MARKET", "90000");
    h.reply(new.id, 400, "", WOULD_TRIGGER);
    let back = sent(&mut h, "STOP_MARKET", "85000");
    h.reply(back.id, 200, "", r#"{"algoId":2146799}"#);
    assert!(!h.has_request(ALGO), "the take profit is never cancelled");
    assert_eq!(
        h.engine.store().order(TAKE_PROFIT).unwrap().status,
        OrderStatus::Open
    );
    assert_eq!(failure(&h).protection, Some(Protection::Restored));
}

#[test]
fn each_of_two_replaced_orders_gets_its_own_old_one_back() {
    let mut h = ready();
    place(
        &mut h,
        vec![
            stop(90_000.0),
            whole(OrderType::TakeProfit, OrderSide::Sell, 98_000.0),
        ],
    );
    cancel(&mut h, STOP);
    let new = sent(&mut h, "STOP_MARKET", "90000");
    h.reply(new.id, 200, "", r#"{"algoId":2146761}"#);
    cancel(&mut h, TAKE_PROFIT);
    let new = sent(&mut h, "TAKE_PROFIT_MARKET", "98000");
    h.reply(new.id, 400, "", WOULD_TRIGGER);
    let back = sent(&mut h, "TAKE_PROFIT_MARKET", "99000");
    h.reply(back.id, 200, "", r#"{"algoId":2146799}"#);
    let error = failure(&h);
    assert!(
        error
            .message
            .starts_with("Your new BTCUSDT take profit was refused, so your old take profit at 99000 was put back"),
        "{}",
        error.message
    );
    let rows = rows(error);
    assert_eq!(rows.len(), 4);
    assert!(matches!(rows[1], ElementResult::Placed { .. }));
    assert!(matches!(rows[3], ElementResult::NotSent { .. }));
}

#[test]
fn a_hedged_short_gets_its_stop_back_on_its_own_side() {
    let mut h = ready_with(true, &[row(STOP, "STOP_MARKET", "99000", "BUY", "SHORT")]);
    let mut order = whole(OrderType::StopLoss, OrderSide::Buy, 97_000.0);
    order.sl_trigger_type = Some(StopTriggerType::MarkPrice);
    place(&mut h, vec![order]);
    cancel(&mut h, STOP);
    let new = sent(&mut h, "STOP_MARKET", "97000");
    h.reply(new.id, 400, "", WOULD_TRIGGER);
    let back = sent(&mut h, "STOP_MARKET", "99000");
    assert_eq!(param(&back, "positionSide").as_deref(), Some("SHORT"));
    assert_eq!(param(&back, "side").as_deref(), Some("BUY"));
    h.reply(back.id, 200, "", r#"{"algoId":2146799}"#);
    assert_eq!(failure(&h).protection, Some(Protection::Restored));
}

/// COSIGNED: the browser cancelled the old stop, then could not sign the new one.
#[test]
fn a_new_stop_that_could_not_be_signed_puts_the_old_one_back() {
    for signs_the_put_back in [true, false] {
        let options = keyed(Variant::UsdM, "test-key", "test-seed");
        let mut h = loaded(Harness::started_deferred(options), false, &both());
        place(&mut h, vec![stop(90_000.0)]);
        h.hold_signatures(true);
        cancel(&mut h, STOP);
        refuse_signature(&mut h);
        if signs_the_put_back {
            h.sign(ALGO);
            let back = sent(&mut h, "STOP_MARKET", "85000");
            h.reply(back.id, 200, "", r#"{"algoId":2146799}"#);
            assert_eq!(failure(&h).protection, Some(Protection::Restored));
        } else {
            refuse_signature(&mut h);
            let error = failure(&h);
            assert_eq!(error.protection, Some(Protection::Unprotected));
            assert!(error.message.contains("has no stop"), "{}", error.message);
        }
        assert!(!h.has_request(ALGO));
    }
}

fn refuse_signature(h: &mut Harness) {
    let (attempt, _) = h.deferred.as_mut().unwrap().parked.remove(0);
    h.event(Event::Signed {
        attempt,
        result: Err(safe_cex_engine::signing::SignError::Refused),
    });
}
