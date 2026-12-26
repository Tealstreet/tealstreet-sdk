//! TEAL-550: a caller's client order ID on one standalone stop-loss or take-profit goes
//! out verbatim as its TP/SL `clientOrderId`, so Auto SL can recognise its own stops.
//! Live 2026-12-13 (DOGE-USDT, long_short_mode): a sized SL and a `size` -1 TP on
//! `order-tpsl` acked the caller's `clientOrderId`, and `orders-tpsl-pending` and the
//! `orders-algo` channel returned it.
mod support;

use safe_cex_engine::model::{OrderType, PlaceOrderOpts};
use safe_cex_engine::{Action, Command, Event, Method, Notice, Outcome};
use support::*;

const CALLER: &str = "tsaslwzgyVKEhc2gqpiwM76qwBGf7L8k";

fn place(h: &mut Harness, raw: &str) {
    let orders: Vec<PlaceOrderOpts> = serde_json::from_str(raw).unwrap();
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders { command: 7, orders }),
    );
    h.collect();
}

fn writes(h: &Harness) -> usize {
    h.requests
        .iter()
        .filter(|(method, _)| *method != Method::Get)
        .count()
}

fn refused(h: &Harness) -> &safe_cex_engine::VenueError {
    assert!(
        h.actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, .. }))),
        "{:?}",
        h.actions
    );
    h.failures.last().expect("typed refusal")
}

#[test]
fn a_sized_stop_or_whole_position_take_profit_sends_the_caller_id() {
    for (kind, amount, size) in [
        ("stop_market", "0.1", "0.1"),
        ("take_profit_market", "0", "-1"),
    ] {
        let mut h = Harness::new();
        h.seed();
        h.requests.clear();
        place(
            &mut h,
            &format!(
                r#"[{{"symbol":"BTCUSDT","type":"{kind}","side":"sell","amount":{amount},"price":55000,"clientOrderId":"{CALLER}"}}]"#
            ),
        );
        let r = h.take("order-tpsl");
        let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
        assert_eq!(p["clientOrderId"], CALLER, "{kind}: {p}");
        assert_eq!(p["size"], size, "{kind}: {p}");
    }
}

#[test]
fn a_stop_with_a_redundant_trigger_price_keeps_the_caller_id() {
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        &format!(
            r#"[{{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0.1,"price":55000,"triggerPrice":55000,"clientOrderId":"{CALLER}"}}]"#
        ),
    );
    let r = h.take("order-tpsl");
    let p: serde_json::Value = serde_json::from_str(r.body.as_ref().unwrap()).unwrap();
    assert_eq!(p["clientOrderId"], CALLER, "{p}");
}

#[test]
fn a_tpsl_placement_needs_its_exact_client_id_echo() {
    use safe_cex_engine::write_plan::ElementResult;
    use serde_json::json;

    for echo in [
        Some(CALLER),
        Some("straystopfromotherrequest"),
        Some(""),
        None,
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        place(
            &mut h,
            &format!(
                r#"[{{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0.1,"price":55000,"clientOrderId":"{CALLER}"}}]"#
            ),
        );
        let request = h.take("order-tpsl");
        let mut row = json!({"code":"0","tpslId":"43691"});
        if let Some(echo) = echo {
            row["clientOrderId"] = json!(echo);
        }
        h.respond(request, &json!({"code":"0","data":row}).to_string());

        if echo == Some(CALLER) {
            assert!(h.failures.is_empty());
            assert!(h.actions.iter().any(|action| matches!(
                action,
                Action::Notice(Notice::CommandDone { command: 7, result })
                    if result == r#"["43691"]"#
            )));
        } else {
            let error = refused(&h);
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{echo:?}");
            assert!(matches!(
                error.elements.as_ref().unwrap()[0].result,
                ElementResult::Unknown { .. }
            ));
            assert!(error.partial.is_none());
            let before = writes(&h);
            h.handle(
                h.now,
                Event::Command(Command::CancelOrders {
                    command: 8,
                    ids: vec!["43691".into()],
                }),
            );
            h.collect();
            assert_eq!(
                writes(&h),
                before,
                "the uncorrelated ID must not be routable"
            );
        }
    }
}

/// The full-position merge cancels the held leg and re-places both on one TP/SL
/// order, whose single `clientOrderId` would then also tag the other leg.
#[test]
fn a_caller_id_is_refused_where_its_full_leg_would_merge_with_the_held_one() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"index","state":"live"}]}"#);
    h.requests.clear();
    place(
        &mut h,
        &format!(
            r#"[{{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":55000,"clientOrderId":"{CALLER}"}}]"#
        ),
    );
    assert_eq!(writes(&h), 0, "{:?}", h.requests);
    let error = refused(&h);
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(
        error
            .message
            .contains("keeps only one caller client order ID"),
        "{error:?}"
    );
    assert!(h.e.store().order("91__take_profit").is_some());
}

#[test]
fn other_stop_shapes_still_refuse_a_caller_id_before_any_write() {
    for shape in [
        r#""type":"stop_market","side":"sell","amount":0.1,"price":55000,"triggerPrice":54000"#,
        r#""type":"limit","side":"buy","amount":0.1,"price":60000,"stopLoss":55000"#,
        r#""type":"limit","side":"buy","amount":0.1,"price":60000,"triggerPrice":61000"#,
    ] {
        let mut h = Harness::new();
        h.seed();
        h.requests.clear();
        place(
            &mut h,
            &format!(r#"[{{"symbol":"BTCUSDT",{shape},"clientOrderId":"{CALLER}"}}]"#),
        );
        assert_eq!(writes(&h), 0, "{shape}: {:?}", h.requests);
        assert_eq!(refused(&h).outcome, Some(Outcome::NotSent), "{shape}");
    }
}

/// Rows trimmed from the live capture, renamed to the fixture market.
#[test]
fn a_stop_row_carries_its_client_order_id_from_rest_and_ws() {
    let mut h = Harness::new();
    h.open_private();
    h.modes();
    h.reply(
        "account/positions",
        &format!("{{\"code\":\"0\",\"data\":[{POSITION}]}}"),
    );
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#,
    );
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"tpslId":"10032428965","instId":"BTC-USDT","marginMode":"cross","positionSide":"net","positionId":"","sourceOrderId":"","side":"sell","tpTriggerPrice":null,"tpOrderPrice":null,"slTriggerPrice":"55000","slOrderPrice":"-1","size":"0.1","state":"live","leverage":"10","reduceOnly":"true","actualSize":null,"clientOrderId":"tsaslwzgyVKEhc2gqpiwM76qwBGf7L8k","createTime":"1797166427662","brokerId":"b3cdedc0a20880ba","tpTriggerPriceType":null,"slTriggerPriceType":"last"}]}"#);
    // A listed row asks for the next page by its cursor.
    while h
        .pending
        .iter()
        .any(|r| r.url.contains("orders-tpsl-pending"))
    {
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    }
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    let stop =
        h.e.store()
            .order("10032428965__stop_loss")
            .expect("REST stop row");
    assert_eq!(stop.kind, OrderType::StopLoss);
    assert_eq!(stop.client_order_id.as_deref(), Some(CALLER));

    h.ws(r#"{"action":"update","arg":{"channel":"orders-algo"},"data":[{"instType":"SWAP","instId":"BTC-USDT","tpslId":"10032428966","algoId":"10032428966","clientOrderId":"tsaslr1xl8itMzUirLKQ1scpGKhJLyJs","positionId":"","sourceOrderId":"","size":null,"orderType":"conditional","side":"sell","positionSide":"net","marginMode":"cross","leverage":"10","state":"live","tpTriggerPrice":"65000","tpTriggerPriceType":"last","tpOrderPrice":"-1","slTriggerPrice":null,"slTriggerPriceType":null,"slOrderPrice":null,"triggerPrice":null,"triggerPriceType":"last","orderPrice":null,"actualSize":"","actualSide":"","reduceOnly":"true","cancelType":"not_canceled","amendResult":null,"createTime":"1797166427805","updateTime":"1797166427805","brokerId":"b3cdedc0a20880ba"}]}"#);
    let take_profit =
        h.e.store()
            .order("10032428966__take_profit")
            .expect("WS take-profit row");
    assert_eq!(
        take_profit.client_order_id.as_deref(),
        Some("tsaslr1xl8itMzUirLKQ1scpGKhJLyJs")
    );
}

#[test]
fn a_cancellation_frame_publishes_an_unlisted_whole_stop_with_its_venue_time() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let id = "91__stop_loss";
    assert!(h.e.store().order(id).is_none());
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","size":null,"side":"sell","orderType":"conditional","slTriggerPrice":"55000","state":"canceled","updateTime":"1200"}]}"#);
    let stop = h.e.store().order(id).expect("terminal frame is published");
    assert_eq!(stop.status, safe_cex_engine::model::OrderStatus::Canceled);
    assert_eq!(stop.kind, OrderType::StopLoss);
    assert_eq!(stop.amount, 0.0);
    assert_eq!(stop.last_update, 1200.0);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"92","size":"2","side":"sell","orderType":"conditional","slTriggerPrice":"55000","state":"canceled","updateTime":"1201"}]}"#);
    assert!(h.e.store().order("92__stop_loss").is_none());
}

/// The reverse merge: a plain full leg would cancel the caller's stop and re-place its
/// leg under a minted ID, so the caller's ID would vanish. A broker-prefixed ID still merges.
#[test]
fn a_plain_full_leg_never_merges_away_a_held_caller_id() {
    for (held_id, refused_expected) in [(CALLER, true), ("b3cdedc0a20880baabcdefabcdefabcd", false)]
    {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        h.ws(&format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"91","clientOrderId":"{held_id}","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"index","state":"live"}}]}}"#));
        h.requests.clear();
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":55000}]"#,
        );
        if refused_expected {
            assert_eq!(writes(&h), 0, "{:?}", h.requests);
            let error = refused(&h);
            assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
            assert!(
                error
                    .message
                    .contains("keeps only one caller client order ID"),
                "{error:?}"
            );
        } else {
            assert!(
                h.pending.iter().any(|r| r.url.contains("cancel-tpsl")),
                "{:?}",
                h.requests
            );
        }
    }
}

#[test]
fn stop_loss_defaults_to_mark_and_honors_explicit_last() {
    for (trigger_field, expected) in [("", "mark"), (r#","slTriggerType":"last_price""#, "last")] {
        let mut h = Harness::new();
        h.seed();
        place(
            &mut h,
            &format!(
                r#"[{{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0.1,"price":55000{trigger_field}}}]"#
            ),
        );
        let request = h.take("order-tpsl");
        let body: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
        assert_eq!(body["slTriggerPriceType"], expected);
    }
}

/// A standalone stop or take-profit takes its leg source, then its own `triggerType`,
/// then the default (mark for a stop, last for a take-profit).
#[test]
fn standalone_protection_honors_its_trigger_type() {
    for (kind, trigger_field, field, expected) in [
        (
            "stop_market",
            r#","triggerType":"last_price""#,
            "slTriggerPriceType",
            "last",
        ),
        (
            "stop_market",
            r#","triggerType":"index_price","slTriggerType":"last_price""#,
            "slTriggerPriceType",
            "last",
        ),
        ("take_profit_market", "", "tpTriggerPriceType", "last"),
        (
            "take_profit_market",
            r#","triggerType":"mark_price""#,
            "tpTriggerPriceType",
            "mark",
        ),
    ] {
        let mut h = Harness::new();
        h.seed();
        let price = if kind == "stop_market" { 55000 } else { 65000 };
        place(
            &mut h,
            &format!(
                r#"[{{"symbol":"BTCUSDT","type":"{kind}","side":"sell","amount":0.1,"price":{price}{trigger_field}}}]"#
            ),
        );
        let request = h.take("order-tpsl");
        let body: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
        assert_eq!(body[field], expected, "{kind}{trigger_field}: {body}");
    }
}

/// A protective order's own `triggerType` names only its own leg's source; the other
/// leg keeps its default (mark for a stop, last for a take-profit).
#[test]
fn a_protective_trigger_type_names_only_its_own_leg() {
    for (kind, price, other, trigger, tp, sl) in [
        (
            "stop_market",
            55000,
            r#""takeProfit":65000"#,
            "mark_price",
            "last",
            "mark",
        ),
        (
            "take_profit_market",
            65000,
            r#""stopLoss":55000"#,
            "last_price",
            "last",
            "mark",
        ),
        (
            "stop_market",
            55000,
            r#""takeProfit":65000"#,
            "index_price",
            "last",
            "index",
        ),
    ] {
        let mut h = Harness::new();
        h.seed();
        place(
            &mut h,
            &format!(
                r#"[{{"symbol":"BTCUSDT","type":"{kind}","side":"sell","amount":0.1,"price":{price},{other},"triggerType":"{trigger}"}}]"#
            ),
        );
        let request = h.take("order-tpsl");
        let body: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
        assert_eq!(body["tpTriggerPriceType"], tp, "{kind} {trigger}: {body}");
        assert_eq!(body["slTriggerPriceType"], sl, "{kind} {trigger}: {body}");
    }
}

/// A replaced stop keeps master's last when no source was ever stored for it: the mark
/// default is for fresh placements only (TEAL-755).
#[test]
fn a_stop_replaced_without_a_stored_source_stays_on_last() {
    use safe_cex_engine::model::{Order, OrderSide, OrderStatus};

    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.e.store_mut().upsert_order(Order {
        id: "77__stop_loss".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::StopLoss,
        side: OrderSide::Sell,
        price: 55000.0,
        amount: 0.0,
        filled: 0.0,
        remaining: 0.0,
        reduce_only: true,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    });
    h.e.store_mut().update_ticker("BTCUSDT", |t| {
        t.mark = 60000.0;
        t.last = 60000.0;
        t.index = 60000.0;
    });
    h.requests.clear();
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "77__stop_loss".into(),
            price: Some(54000.0),
            amount: None,
        }),
    );
    h.collect();
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"77","code":"0","msg":null}]}"#,
    );
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms > h.now => Some((*timer, *at_ms)),
            _ => None,
        })
        .expect("the replacement waits for the cancel to settle");
    h.handle(timer.1, Event::TimerFired { timer: timer.0 });
    h.collect();
    let request = h.take("order-tpsl");
    let body: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["slTriggerPrice"], "54000", "{body}");
    assert_eq!(body["slTriggerPriceType"], "last", "{body}");
}

/// A held full leg merges on its per-leg source; the row's generic `triggerPriceType` is not
/// one (live, 2026-12-18), so a row naming only that merges on master's last.
#[test]
fn a_merged_full_leg_reads_only_its_per_leg_source() {
    for (reported, expected) in [
        (r#""triggerPriceType":"mark""#, "last"),
        (
            r#""tpTriggerPriceType":"mark","triggerPriceType":"last""#,
            "mark",
        ),
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        h.ws(&format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1",{reported},"state":"live"}}]}}"#));
        h.requests.clear();
        place(
            &mut h,
            r#"[{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":55000}]"#,
        );
        h.reply(
            "cancel-tpsl",
            r#"{"code":"0","data":[{"tpslId":"91","code":"0","msg":null}]}"#,
        );
        if let Some((timer, at)) = h.actions.iter().rev().find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms > h.now => Some((*timer, *at_ms)),
            _ => None,
        }) {
            h.handle(at, Event::TimerFired { timer });
            h.collect();
        }
        let request = h.take("order-tpsl");
        let body: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
        assert_eq!(body["tpTriggerPrice"], "65000", "{reported}: {body}");
        assert_eq!(body["tpTriggerPriceType"], expected, "{reported}: {body}");
    }
}

/// An unrecognised per-leg source is never carried forward by a row that omits it, nor
/// sent back when the held full leg merges: it goes out as last.
#[test]
fn an_unrecognised_leg_source_merges_on_last() {
    for (held, held_type, placed, placed_price, field, omitted) in [
        (
            "tp",
            "tpTriggerPriceType",
            "stop_market",
            55000,
            "tpTriggerPriceType",
            true,
        ),
        (
            "sl",
            "slTriggerPriceType",
            "take_profit_market",
            65000,
            "slTriggerPriceType",
            true,
        ),
        (
            "tp",
            "tpTriggerPriceType",
            "stop_market",
            55000,
            "tpTriggerPriceType",
            false,
        ),
        (
            "sl",
            "slTriggerPriceType",
            "take_profit_market",
            65000,
            "slTriggerPriceType",
            false,
        ),
    ] {
        let price = if held == "tp" { 65000 } else { 55000 };
        let frame = |source: &str| {
            format!(
                r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","{held}TriggerPrice":"{price}","{held}OrderPrice":"-1"{source},"state":"live"}}]}}"#
            )
        };
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        h.ws(&frame(&format!(r#","{held_type}":"market""#)));
        if omitted {
            h.ws(&frame(""));
        }
        h.requests.clear();
        place(
            &mut h,
            &format!(
                r#"[{{"symbol":"BTCUSDT","type":"{placed}","side":"sell","amount":0,"price":{placed_price}}}]"#
            ),
        );
        h.reply(
            "cancel-tpsl",
            r#"{"code":"0","data":[{"tpslId":"91","code":"0","msg":null}]}"#,
        );
        if let Some((timer, at)) = h.actions.iter().rev().find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms > h.now => Some((*timer, *at_ms)),
            _ => None,
        }) {
            h.handle(at, Event::TimerFired { timer });
            h.collect();
        }
        let request = h.take("order-tpsl");
        let body: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
        assert_eq!(
            body[format!("{held}TriggerPrice")],
            price.to_string(),
            "{held} {omitted}: {body}"
        );
        assert_eq!(body[field], "last", "{held} {omitted}: {body}");
    }
}

/// TEAL-755 moves only stops to mark: a conditional entry's take-profit stays on last.
#[test]
fn conditional_entry_take_profit_stays_on_last() {
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"conditional","side":"buy","amount":0.1,"triggerPrice":61000,"stopLoss":55000,"takeProfit":65000}]"#,
    );
    let request = h.take("order-algo");
    let body: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
    let legs = &body["attachAlgoOrders"][0];
    assert_eq!(legs["tpTriggerPriceType"], "last", "{body}");
    assert_eq!(legs["slTriggerPriceType"], "mark", "{body}");
}

#[test]
fn conditional_entry_stop_loss_defaults_to_mark_and_honors_explicit_last() {
    for (trigger_field, expected) in [("", "mark"), (r#","slTriggerType":"last_price""#, "last")] {
        let mut h = Harness::new();
        h.seed();
        place(
            &mut h,
            &format!(
                r#"[{{"symbol":"BTCUSDT","type":"conditional","side":"buy","amount":0.1,"triggerPrice":61000,"stopLoss":55000{trigger_field}}}]"#
            ),
        );
        let request = h.take("order-algo");
        let body: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
        assert_eq!(
            body["attachAlgoOrders"][0]["slTriggerPriceType"], expected,
            "{body}"
        );
    }
}

#[test]
fn entry_carries_the_selected_bracket_triggers() {
    let mut h = Harness::new();
    h.seed();
    place(
        &mut h,
        r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.1,"price":55000,"stopLoss":54000,"slTriggerType":"mark_price","takeProfit":57000,"tpTriggerType":"mark_price"}]"#,
    );
    let request = h.take("batch-orders");
    let body: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
    assert_eq!(body[0]["slTriggerPriceType"], "mark");
    assert_eq!(body[0]["tpTriggerPriceType"], "mark");
}

/// Only conditional entries and standalone stops default to mark (tests above); a limit
/// or market entry bracket with no chosen source sends none, leaving BloFin's own default.
#[test]
fn entry_brackets_without_a_chosen_source_send_no_trigger_type() {
    for shape in [
        r#""type":"limit","side":"buy","amount":0.1,"price":60000"#,
        r#""type":"market","side":"buy","amount":0.1"#,
    ] {
        let mut h = Harness::new();
        h.seed();
        place(
            &mut h,
            &format!(r#"[{{"symbol":"BTCUSDT",{shape},"stopLoss":55000,"takeProfit":65000}}]"#),
        );
        let request = h.take("batch-orders");
        let body: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
        assert_eq!(body[0]["slTriggerPrice"], "55000", "{body}");
        assert_eq!(body[0]["tpTriggerPrice"], "65000", "{body}");
        // BloFin refuses an order that carries its legs in both forms (TEAL-1216).
        assert!(body[0].get("attachAlgoOrders").is_none(), "{body}");
        assert!(
            body[0].get("slTriggerPriceType").is_none(),
            "{shape}: {body}"
        );
        assert!(
            body[0].get("tpTriggerPriceType").is_none(),
            "{shape}: {body}"
        );
    }
}
