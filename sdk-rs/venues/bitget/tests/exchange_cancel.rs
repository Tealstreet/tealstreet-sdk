//! TEAL-1190: one notice for each order Bitget ends by itself. Frames are the unified account's
//! `order` topic as read live 2026-12-24, moved onto the fixture market.
mod support;

use safe_cex_engine::exchange_cancel::EXCHANGE_CANCEL;
use safe_cex_engine::model::RejectReason;
use safe_cex_engine::{LogEvent, Value};
use serde_json::json;
use support::Harness;

fn uta() -> Harness {
    let mut h = Harness::private_started();
    for (path, body) in [
        (
            "/account/settings",
            r#"{"code":"00000","data":{"holdMode":"hedge_mode"}}"#,
        ),
        (
            "/current-position",
            r#"{"code":"00000","data":{"list":[]}}"#,
        ),
        (
            "/account/assets",
            r#"{"code":"00000","data":{"accountEquity":"1000","effEquity":"900","unrealisedPnl":"0"}}"#,
        ),
        ("/unfilled-orders", r#"{"code":"00000","data":{"list":[]}}"#),
    ] {
        h.respond(path, 200, body);
    }
    h.login();
    h.events.clear();
    h
}

fn frame(id: &str, reason: &str, tif: &str, more: serde_json::Value) -> String {
    let mut row = json!({
        "category":"usdt-futures","orderId":id,"clientOid":format!("c-{id}"),"symbol":"BTCUSDT",
        "orderType":"limit","side":"buy","price":"90","qty":"2","cumExecQty":"0",
        "timeInForce":tif,"orderStatus":"cancelled","posSide":"long","holdMode":"hedge_mode",
        "reduceOnly":"no","cancelReason":reason,
    });
    for (key, value) in more.as_object().unwrap() {
        row[key] = value.clone();
    }
    json!({"action":"snapshot","arg":{"instType":"UTA","topic":"order"},"data":[row]}).to_string()
}

fn notices(h: &Harness) -> Vec<&LogEvent> {
    h.events
        .iter()
        .filter(|event| event.code == "order.rejected")
        .collect()
}

fn field<'a>(event: &'a LogEvent, name: &str) -> Option<&'a Value> {
    event
        .fields
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, v)| v)
}

#[test]
fn a_crossing_post_only_is_told_once_with_its_order() {
    let mut h = uta();
    let row = frame("1", "post_only_fill_cancel", "post_only", json!({}));
    h.private_message(&row);
    h.private_message(&row);
    let [event] = notices(&h)[..] else {
        panic!("{:?}", h.events)
    };
    for (name, value) in [
        (EXCHANGE_CANCEL, Value::from("postOnly")),
        ("orderId", "1".into()),
        ("clientOrderId", "c-1".into()),
        ("symbol", "BTCUSDT".into()),
        ("side", "buy".into()),
        ("orderType", "limit".into()),
        ("price", 90.0.into()),
        ("amount", 2.0.into()),
        ("filled", 0.0.into()),
        ("remaining", 2.0.into()),
        ("venueCode", "post_only_fill_cancel".into()),
        ("causeCode", "POST_ONLY_WOULD_TAKE".into()),
    ] {
        assert_eq!(field(event, name), Some(&value), "{name}");
    }
    // A chase reads the refusal from the row, on the unified account too.
    let order = h
        .engine
        .store()
        .order("1")
        .expect("the refused order shows");
    assert_eq!(
        order.extra.as_ref().and_then(|extra| extra.reject_reason),
        Some(RejectReason::PostOnly)
    );
}

#[test]
fn a_part_filled_order_says_how_much_filled() {
    let mut h = uta();
    h.private_message(&frame(
        "1",
        "risk_cancel",
        "gtc",
        json!({"cumExecQty":"0.5"}),
    ));
    let [event] = notices(&h)[..] else {
        panic!("{:?}", h.events)
    };
    assert_eq!(field(event, EXCHANGE_CANCEL), Some(&"other".into()));
    assert_eq!(field(event, "filled"), Some(&0.5.into()));
    assert_eq!(field(event, "remaining"), Some(&1.5.into()));
    assert_eq!(field(event, "venueCode"), Some(&"risk_cancel".into()));
}

#[test]
fn a_cancel_somebody_asked_for_is_silent() {
    for (reason, tif) in [
        ("normal_cancel", "gtc"),
        ("normal_cancel", "post_only"),
        ("ioc_not_full_cancel", "ioc"),
        ("fok_not_full_cancel", "fok"),
        ("", "gtc"),
    ] {
        let mut h = uta();
        h.private_message(&frame("1", reason, tif, json!({})));
        assert!(notices(&h).is_empty(), "{reason} {:?}", h.events);
    }
}

#[test]
fn a_target_that_ended_with_its_position_is_silent() {
    let mut h = uta();
    h.private_message(&frame(
        "1",
        "other_cancel",
        "gtc",
        json!({"reduceOnly":"yes"}),
    ));
    // A hedge close carries no reduce-only flag; its side and position side say it.
    h.private_message(&frame("2", "other_cancel", "gtc", json!({"side":"sell"})));
    assert!(notices(&h).is_empty(), "{:?}", h.events);
}

#[test]
fn an_old_cancel_replayed_by_the_feed_is_silent() {
    let mut h = uta();
    h.now += 120_000.;
    h.private_message(&frame(
        "1",
        "post_only_fill_cancel",
        "post_only",
        json!({"updatedTime":"1"}),
    ));
    assert!(notices(&h).is_empty(), "{:?}", h.events);
}
