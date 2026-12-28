//! TEAL-1190: one notice for each order Bitget ends by itself. Frames are the unified account's
//! `order` topic as read live 2026-12-24, moved onto the fixture market.
mod support;

use safe_cex_engine::exchange_cancel::EXCHANGE_CANCEL;
use safe_cex_engine::model::RejectReason;
use safe_cex_engine::{Command, Event, LogEvent, Value};
use serde_json::json;
use support::Harness;

fn uta() -> Harness {
    finish(Harness::private_started())
}

/// Bitget's clock is `offset` ms ahead of this computer's, learned the way a refused signature
/// teaches it.
fn uta_with_clock(offset: f64) -> Harness {
    let mut h = Harness::private_started();
    let expired = r#"{"code":"40008","msg":"Request timestamp expired","data":null}"#;
    h.respond("/account/settings", 200, expired);
    let sample = h.take("/public/time");
    let time = json!({"code":"00000","data":{"serverTime":(h.now + offset).to_string()}});
    h.reply(sample.id, 200, &time.to_string());
    assert_eq!(h.engine.signing_clock(h.now).0, h.now + offset);
    while !h
        .requests
        .iter()
        .any(|r| r.url.contains("/account/settings"))
    {
        let next = h.timers.iter().copied().min_by(|a, b| a.1.total_cmp(&b.1));
        let (timer, at) = next.expect("the settings read is retried");
        h.timers.retain(|(id, _)| *id != timer);
        h.now = h.now.max(at);
        h.event(Event::TimerFired { timer });
    }
    finish(h)
}

fn finish(mut h: Harness) -> Harness {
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
        ("remaining", 2.0.into()),
        ("venueCode", "post_only_fill_cancel".into()),
        ("causeCode", "POST_ONLY_WOULD_TAKE".into()),
    ] {
        assert_eq!(field(event, name), Some(&value), "{name}");
    }
    assert_eq!(field(event, "filled"), None);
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

#[test]
fn a_wrong_computer_clock_neither_hides_a_live_cancel_nor_tells_an_old_one() {
    // This computer two minutes fast, then two minutes slow.
    for offset in [-120_000., 120_000.] {
        for (age, told) in [(200., 1), (90_000., 0)] {
            let mut h = uta_with_clock(offset);
            let at = json!({"updatedTime":(h.now + offset - age).to_string()});
            h.private_message(&frame("1", "post_only_fill_cancel", "post_only", at));
            assert_eq!(notices(&h).len(), told, "{offset} {age} {:?}", h.events);
        }
    }
}

#[test]
fn a_row_without_a_venue_time_is_told_on_a_wrong_clock() {
    let mut h = uta_with_clock(120_000.);
    h.private_message(&frame("1", "post_only_fill_cancel", "post_only", json!({})));
    assert_eq!(notices(&h).len(), 1, "{:?}", h.events);
}

fn classic_cancel(id: &str) -> String {
    json!({"action":"snapshot","arg":{"channel":"orders"},"data":[{
        "orderId":id,"symbol":"BTCUSDT","size":"2","baseVolume":"0","price":"90","side":"buy",
        "orderType":"limit","status":"canceled","cancelReason":"other_cancel",
    }]})
    .to_string()
}

#[test]
fn a_classic_order_replaced_by_our_edit_is_silent_and_its_replacement_is_not() {
    let mut h = Harness::classic();
    h.command(Command::AmendOrder {
        command: 1,
        id: "1".into(),
        price: Some(91.0),
        amount: None,
    });
    let edit = h.take("/modify-order");
    // The old order's row beats the reply that names the new one.
    h.private_message(&classic_cancel("1"));
    assert!(notices(&h).is_empty(), "{:?}", h.events);
    h.reply(edit.id, 200, r#"{"code":"00000","data":{"orderId":"2"}}"#);
    h.private_message(&classic_cancel("2"));
    let [event] = notices(&h)[..] else {
        panic!("{:?}", h.events)
    };
    assert_eq!(field(event, "orderId"), Some(&"2".into()));
}

#[test]
fn a_classic_order_nobody_edited_is_told() {
    let mut h = Harness::classic();
    h.private_message(&classic_cancel("1"));
    assert_eq!(notices(&h).len(), 1, "{:?}", h.events);
}

#[test]
fn self_trade_prevention_has_its_own_reason() {
    let mut h = uta();
    h.private_message(&frame("1", "stp_cancel", "gtc", json!({})));
    let [event] = notices(&h)[..] else {
        panic!("{:?}", h.events)
    };
    assert_eq!(field(event, EXCHANGE_CANCEL), Some(&"selfTrade".into()));
}

#[test]
fn a_market_order_carries_no_price() {
    for price in ["", "0"] {
        let mut h = uta();
        let more = json!({"orderType":"market","price":price,"cumExecQty":"0.5"});
        h.private_message(&frame("1", "risk_cancel", "gtc", more));
        let [event] = notices(&h)[..] else {
            panic!("{:?}", h.events)
        };
        assert_eq!(field(event, "price"), None);
        assert_eq!(field(event, "orderType"), Some(&"market".into()));
        assert_eq!(field(event, "remaining"), Some(&1.5.into()));
        assert_eq!(
            event.message,
            "Bitget cancelled your BTCUSDT order 1: risk_cancel"
        );
    }
}
