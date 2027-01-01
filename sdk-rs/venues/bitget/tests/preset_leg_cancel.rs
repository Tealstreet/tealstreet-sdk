//! A Classic entry's preset TP/SL shares the entry's native id. Cancelling only the leg
//! must never send that id to a cancel endpoint, which would end the entry instead: the
//! leg is removed alone by `modify-order` with its preset at "0", or refused unsent.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{Command, Method, Outcome};
use serde_json::Value;
use support::*;

const ENTRY: &str = r#"{"arg":{"channel":"orders"},"data":[{"orderId":"1","symbol":"BTCUSDT","size":"2","baseVolume":"0","price":"90","side":"buy","orderType":"limit","status":"live","presetStopLossPrice":"80","presetStopSurplusPrice":"120"}]}"#;

fn entry() -> Harness {
    let mut h = Harness::classic();
    h.private_message(ENTRY);
    h.requests.clear();
    h
}

fn cancel(h: &mut Harness, ids: &[&str]) {
    h.command(Command::CancelOrders {
        command: 7,
        ids: ids.iter().map(|id| (*id).into()).collect(),
    });
}

fn parsed(h: &mut Harness, path: &str) -> (safe_cex_engine::RequestId, Value) {
    let r = h.take(path);
    (
        r.id,
        serde_json::from_str(r.body.as_deref().unwrap()).unwrap(),
    )
}

fn status(h: &Harness, id: &str) -> OrderStatus {
    h.engine.store().order(id).unwrap().status
}

fn no_cancel_sent(h: &Harness) {
    assert!(
        !h.requests.iter().any(|r| r.url.contains("cancel")),
        "{:?}",
        h.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
}

fn no_write_sent(h: &Harness) {
    assert!(
        !h.requests.iter().any(|r| r.method == Method::Post),
        "{:?}",
        h.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
}

fn refused(h: &Harness, needle: &str) {
    let failure = h.failures.last().expect("the cancel was refused");
    assert_eq!(failure.outcome, Some(Outcome::NotSent), "{failure:?}");
    assert!(failure.message.contains(needle), "{}", failure.message);
}

const ACCEPTED: &str =
    r#"{"code":"00000","msg":"success","data":{"orderId":"1","clientOid":"next"}}"#;

#[test]
fn a_listed_stop_loss_alone_is_cleared_without_cancelling_its_entry() {
    let mut h = entry();
    cancel(&mut h, &["1__stop_loss"]);
    let (request, p) = parsed(&mut h, "/modify-order");
    no_cancel_sent(&h);
    assert_eq!(p["orderId"], "1");
    assert_eq!(p["newPresetStopLossPrice"], "0");
    // Classic drops a preset the request omits, so the sibling is restated.
    assert_eq!(p["newPresetStopSurplusPrice"], "120");
    assert!(p.get("newSize").is_none() && p.get("newPrice").is_none());
    assert!(p["newClientOid"].as_str().is_some_and(|c| !c.is_empty()));
    h.reply(request, 200, ACCEPTED);
    assert!(
        h.done.iter().any(|(id, r)| *id == 7 && r.is_ok()),
        "{:?}",
        h.done
    );
    no_cancel_sent(&h);
    assert_eq!(status(&h, "1__stop_loss"), OrderStatus::Canceled);
    assert_eq!(status(&h, "1"), OrderStatus::Open);
    assert_eq!(status(&h, "1__take_profit"), OrderStatus::Open);
    let parent = h.engine.store().order("1").unwrap();
    assert_eq!(parent.stop_loss, None);
    assert_eq!(parent.take_profit, Some(120.0));
    assert_eq!(
        h.engine.store().order("1__take_profit").unwrap().price,
        120.0
    );
}

#[test]
fn both_listed_legs_alone_clear_in_one_modify_and_keep_the_entry() {
    let mut h = entry();
    cancel(&mut h, &["1__stop_loss", "1__take_profit"]);
    let (request, p) = parsed(&mut h, "/modify-order");
    assert_eq!(p["newPresetStopLossPrice"], "0");
    assert_eq!(p["newPresetStopSurplusPrice"], "0");
    h.reply(request, 200, ACCEPTED);
    assert_eq!(
        h.requests
            .iter()
            .filter(|r| r.method == Method::Post)
            .count(),
        0
    );
    no_cancel_sent(&h);
    assert_eq!(status(&h, "1"), OrderStatus::Open);
    assert_eq!(status(&h, "1__stop_loss"), OrderStatus::Canceled);
    assert_eq!(status(&h, "1__take_profit"), OrderStatus::Canceled);
}

#[test]
fn a_leg_named_with_its_entry_rides_the_entrys_single_cancel() {
    let mut h = entry();
    cancel(&mut h, &["1__stop_loss", "1"]);
    let r = h.take("/batch-cancel-orders");
    let p: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    assert_eq!(p["orderIdList"], serde_json::json!([{"orderId":"1"}]));
    h.reply(
        r.id,
        200,
        r#"{"code":"00000","data":{"successList":[{"orderId":"1"}],"failureList":[]}}"#,
    );
    assert_eq!(
        h.requests
            .iter()
            .filter(|r| r.method == Method::Post)
            .count(),
        0
    );
    for id in ["1", "1__stop_loss", "1__take_profit"] {
        assert_eq!(status(&h, id), OrderStatus::Canceled);
    }
}

#[test]
fn an_unknown_clear_keeps_every_row_and_is_never_resent() {
    let mut h = entry();
    cancel(&mut h, &["1__stop_loss"]);
    h.respond("/modify-order", 503, "busy");
    let failure = h.failures.last().expect("the clear failed");
    assert_eq!(failure.outcome, Some(Outcome::Unknown), "{failure:?}");
    for id in ["1", "1__stop_loss", "1__take_profit"] {
        assert_eq!(status(&h, id), OrderStatus::Open);
    }
    assert_eq!(h.engine.store().order("1").unwrap().stop_loss, Some(80.0));
    assert_eq!(
        h.requests
            .iter()
            .filter(|r| r.method == Method::Post)
            .count(),
        0,
        "no resend and no fallback cancel pending"
    );
    no_cancel_sent(&h);
}

#[test]
fn a_refused_clear_keeps_every_row_and_sends_no_fallback() {
    let mut h = entry();
    cancel(&mut h, &["1__stop_loss"]);
    h.respond(
        "/modify-order",
        200,
        r#"{"code":"40017","msg":"invalid preset","data":null}"#,
    );
    let failure = h.failures.last().expect("the clear failed");
    assert_ne!(failure.outcome, Some(Outcome::Unknown), "{failure:?}");
    for id in ["1", "1__stop_loss", "1__take_profit"] {
        assert_eq!(status(&h, id), OrderStatus::Open);
    }
    assert_eq!(
        h.requests
            .iter()
            .filter(|r| r.method == Method::Post)
            .count(),
        0
    );
    no_cancel_sent(&h);
}

#[test]
fn a_dropped_leg_alone_is_refused_unsent() {
    let mut h = entry();
    h.engine.store_mut().set_orders(vec![]);
    assert!(h.engine.store().lost_order("1__stop_loss").is_some());
    h.requests.clear();
    cancel(&mut h, &["1__stop_loss"]);
    refused(&h, "wasn’t cancelled");
    no_write_sent(&h);
    assert!(h.engine.store().lost_order("1").is_some());
    assert!(h.engine.store().lost_order("1__take_profit").is_some());
}

#[test]
fn a_dropped_leg_named_with_its_dropped_entry_still_cancels_the_entry() {
    let mut h = entry();
    h.engine.store_mut().set_orders(vec![]);
    h.requests.clear();
    cancel(&mut h, &["1__stop_loss", "1"]);
    let r = h.take("/batch-cancel-orders");
    assert!(r.body.as_deref().unwrap().contains(r#""orderId":"1""#));
}

#[test]
fn a_leg_on_a_partly_filled_entry_alone_is_refused_unsent() {
    let mut h = Harness::classic();
    h.private_message(
        &ENTRY
            .replace(r#""baseVolume":"0""#, r#""baseVolume":"1""#)
            .replace("\"live\"", "\"partially_filled\""),
    );
    h.requests.clear();
    cancel(&mut h, &["1__stop_loss"]);
    refused(&h, "unfilled");
    no_write_sent(&h);
    assert_eq!(status(&h, "1"), OrderStatus::Open);
}

#[test]
fn a_leg_alone_by_symbol_is_cleared_without_cancelling_its_entry() {
    let mut h = entry();
    h.command(Command::CancelOrdersWithSymbols {
        command: 7,
        orders: vec![CancelOrderRef {
            id: "1__take_profit".into(),
            symbol: "BTCUSDT".into(),
        }],
        own_orders: false,
    });
    let (request, p) = parsed(&mut h, "/modify-order");
    no_cancel_sent(&h);
    assert_eq!(p["newPresetStopLossPrice"], "80");
    assert_eq!(p["newPresetStopSurplusPrice"], "0");
    h.reply(request, 200, ACCEPTED);
    assert_eq!(status(&h, "1"), OrderStatus::Open);
    assert_eq!(status(&h, "1__stop_loss"), OrderStatus::Open);
    assert_eq!(status(&h, "1__take_profit"), OrderStatus::Canceled);
}

#[test]
fn a_uta_entry_leg_alone_is_refused_unsent() {
    let mut h = Harness::private_started();
    h.respond(
        "/account/settings",
        200,
        r#"{"code":"00000","data":{"holdMode":"hedge_mode"}}"#,
    );
    h.respond(
        "/current-position",
        200,
        r#"{"code":"00000","data":{"list":[]}}"#,
    );
    h.respond(
        "/account/assets",
        200,
        r#"{"code":"00000","data":{"accountEquity":"1000","effEquity":"900","unrealisedPnl":"0"}}"#,
    );
    h.respond(
        "/unfilled-orders",
        200,
        r#"{"code":"00000","data":{"list":[]}}"#,
    );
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
    h.private_message(r#"{"arg":{"topic":"order"},"data":[{"category":"USDT-FUTURES","orderId":"entry","symbol":"BTCUSDT","qty":"1","cumExecQty":"0","price":"90","side":"buy","posSide":"long","orderType":"limit","orderStatus":"live","stopLoss":"80","takeProfit":"120","slTriggerBy":"market","tpTriggerBy":"market"}]}"#);
    assert_eq!(status(&h, "entry__stop_loss"), OrderStatus::Open);
    h.requests.clear();
    cancel(&mut h, &["entry__stop_loss"]);
    refused(&h, "wasn’t cancelled");
    no_write_sent(&h);
    assert_eq!(status(&h, "entry"), OrderStatus::Open);
}

fn amend(h: &mut Harness, id: &str, price: f64) {
    h.command(Command::AmendOrder {
        command: 8,
        id: id.into(),
        price: Some(price),
        amount: None,
    });
}

fn clear_accepted(h: &mut Harness, id: &str) {
    cancel(h, &[id]);
    let (request, _) = parsed(h, "/modify-order");
    h.reply(request, 200, ACCEPTED);
    assert_eq!(status(h, id), OrderStatus::Canceled);
}

#[test]
fn a_cleared_stop_loss_is_not_restated_by_the_next_take_profit_cancel() {
    let mut h = entry();
    clear_accepted(&mut h, "1__stop_loss");
    cancel(&mut h, &["1__take_profit"]);
    let (_, p) = parsed(&mut h, "/modify-order");
    assert_eq!(p["newPresetStopSurplusPrice"], "0");
    assert!(p.get("newPresetStopLossPrice").is_none(), "{p}");
}

#[test]
fn a_cleared_take_profit_is_not_restated_by_the_next_stop_loss_cancel() {
    let mut h = entry();
    clear_accepted(&mut h, "1__take_profit");
    cancel(&mut h, &["1__stop_loss"]);
    let (_, p) = parsed(&mut h, "/modify-order");
    assert_eq!(p["newPresetStopLossPrice"], "0");
    assert!(p.get("newPresetStopSurplusPrice").is_none(), "{p}");
}

#[test]
fn a_cleared_stop_loss_is_not_restated_by_the_next_take_profit_edit() {
    let mut h = entry();
    clear_accepted(&mut h, "1__stop_loss");
    amend(&mut h, "1__take_profit", 130.0);
    let (_, p) = parsed(&mut h, "/modify-order");
    assert_eq!(p["newPresetStopSurplusPrice"], "130");
    assert!(p.get("newPresetStopLossPrice").is_none(), "{p}");
}

#[test]
fn a_venue_reported_zero_wins_over_a_retained_stop_loss_child() {
    for edit in [false, true] {
        let mut h = entry();
        h.private_message(&ENTRY.replace(
            r#""presetStopLossPrice":"80""#,
            r#""presetStopLossPrice":"0""#,
        ));
        assert_eq!(h.engine.store().order("1").unwrap().stop_loss, None);
        assert_eq!(status(&h, "1__stop_loss"), OrderStatus::Open);
        h.requests.clear();
        if edit {
            amend(&mut h, "1__take_profit", 130.0);
        } else {
            cancel(&mut h, &["1__take_profit"]);
        }
        let (_, p) = parsed(&mut h, "/modify-order");
        assert_eq!(
            p["newPresetStopSurplusPrice"],
            if edit { "130" } else { "0" }
        );
        assert!(
            p.get("newPresetStopLossPrice").is_none(),
            "edit={edit}: {p}"
        );
    }
}

#[test]
fn an_edited_sibling_price_is_restated_by_a_later_leg_cancel() {
    let mut h = entry();
    amend(&mut h, "1__take_profit", 130.0);
    let (request, _) = parsed(&mut h, "/modify-order");
    h.reply(request, 200, ACCEPTED);
    cancel(&mut h, &["1__stop_loss"]);
    let (_, p) = parsed(&mut h, "/modify-order");
    assert_eq!(p["newPresetStopLossPrice"], "0");
    assert_eq!(p["newPresetStopSurplusPrice"], "130");
}

#[test]
fn a_sibling_the_entry_carries_without_a_live_child_refuses_unsent() {
    let mut h = entry();
    clear_accepted(&mut h, "1__stop_loss");
    // The entry restates its stop-loss while the cleared child is still held terminal.
    h.private_message(ENTRY);
    assert_eq!(h.engine.store().order("1").unwrap().stop_loss, Some(80.0));
    assert_eq!(status(&h, "1__stop_loss"), OrderStatus::Canceled);
    h.requests.clear();
    cancel(&mut h, &["1__take_profit"]);
    refused(&h, "isn’t confirmed");
    no_write_sent(&h);
    amend(&mut h, "1__take_profit", 130.0);
    refused(&h, "isn’t confirmed");
    no_write_sent(&h);
}

/// The entry `1` partly filled, so its legs stay, beside two orders that can go.
fn beside_others() -> (Harness, safe_cex_engine::RequestId) {
    let mut h = Harness::classic();
    h.private_message(
        &ENTRY
            .replace(r#""baseVolume":"0""#, r#""baseVolume":"1""#)
            .replace("\"live\"", "\"partially_filled\""),
    );
    for (id, symbol) in [("2", "BTCUSDT"), ("3", "ETHUSDT")] {
        let mut order = h.engine.store().order("1").unwrap().clone();
        order.id = id.into();
        order.symbol = symbol.into();
        order.client_order_id = None;
        order.stop_loss = None;
        order.take_profit = None;
        order.status = OrderStatus::Open;
        h.engine.store_mut().upsert_order(order);
    }
    h.requests.clear();
    cancel(&mut h, &["1__stop_loss", "2", "3", "1__take_profit"]);
    let (request, p) = parsed(&mut h, "/batch-cancel-orders");
    assert_eq!(p["orderIdList"], serde_json::json!([{"orderId":"2"}]));
    (h, request)
}

fn cancelled(id: &str) -> String {
    format!(
        r#"{{"code":"00000","data":{{"successList":[{{"orderId":"{id}"}}],"failureList":[]}}}}"#
    )
}

#[test]
fn a_leg_that_cannot_go_alone_does_not_hold_back_the_other_cancels() {
    let (mut h, request) = beside_others();
    h.reply(request, 200, &cancelled("2"));
    let (request, p) = parsed(&mut h, "/batch-cancel-orders");
    assert_eq!(p["orderIdList"], serde_json::json!([{"orderId":"3"}]));
    h.reply(request, 200, &cancelled("3"));
    let failure = h.failures.last().expect("the legs that stayed are named");
    assert_eq!(failure.outcome, None, "{failure:?}");
    assert!(
        failure.message.starts_with(
            "The cancel of 2 of your BTCUSDT orders was not sent, so they may still be open: The take-profit and stop-loss on order 1 wasn’t cancelled"
        ),
        "{}",
        failure.message
    );
    no_write_sent(&h);
    for id in ["2", "3"] {
        assert_eq!(status(&h, id), OrderStatus::Canceled);
    }
    for id in ["1", "1__stop_loss", "1__take_profit"] {
        assert_ne!(status(&h, id), OrderStatus::Canceled);
    }
}

#[test]
fn a_refused_cancel_does_not_stop_the_next_and_every_order_that_stayed_is_named() {
    let coded = r#"{"code":"40017","msg":"busy","data":null}"#;
    let row = r#"{"code":"00000","data":{"successList":[],"failureList":[{"orderId":"2","errorMsg":"busy","errorCode":"40017"}]}}"#;
    for refusal in [coded, row] {
        let (mut h, request) = beside_others();
        h.reply(request, 200, refusal);
        let (request, _) = parsed(&mut h, "/batch-cancel-orders");
        h.reply(request, 200, &cancelled("3"));
        let failure = h.failures.last().expect("the cancel failed");
        assert_eq!(failure.outcome, None, "{failure:?}");
        for part in [
            "on order 1 wasn’t",
            "The cancel of your BTCUSDT order was refused, so it may still be open: ",
            "busy",
        ] {
            assert!(failure.message.contains(part), "{}", failure.message);
        }
        assert!(!failure.message.contains("other orders were cancelled"));
        assert_eq!(status(&h, "2"), OrderStatus::Open);
        assert_eq!(status(&h, "3"), OrderStatus::Canceled);
    }
}

#[test]
fn an_unclear_cancel_still_stops_the_rest_and_names_the_legs() {
    let (mut h, request) = beside_others();
    h.reply(request, 503, "unavailable");
    let failure = h.failures.last().expect("the cancel failed");
    assert_eq!(failure.outcome, Some(Outcome::Unknown), "{failure:?}");
    assert!(
        failure.message.contains(
            "The cancel of 2 of your BTCUSDT orders was not sent, so they may still be open: The exchange didn’t confirm an earlier cancel"
        ),
        "{}",
        failure.message
    );
    no_cancel_sent(&h);
    assert_eq!(status(&h, "3"), OrderStatus::Open);
}
