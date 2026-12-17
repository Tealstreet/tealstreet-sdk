// Rule 5 (Sam, 2026-11-20): display pins move; outcome and no-resend assertions stay.
//! Stop edits BloFin cannot make in place (a leg of a partly filled entry): the
//! cancel is re-checked when it is finally sent, and a refused replacement puts
//! the original entry and its legs back once.
#[allow(dead_code)]
mod support;
use safe_cex_engine::error::Protection;
use safe_cex_engine::{Action, Command, Event, Notice, Outcome};
use support::*;

fn failure(h: &Harness) -> Option<safe_cex_engine::VenueError> {
    h.actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.clone()),
        _ => None,
    })
}
fn body(r: &safe_cex_engine::HttpRequest) -> serde_json::Value {
    serde_json::from_str(r.body.as_deref().unwrap()).unwrap()
}
fn writes(h: &Harness) -> Vec<String> {
    h.pending
        .iter()
        .filter(|r| r.method == safe_cex_engine::Method::Post)
        .map(|r| r.url.clone())
        .collect()
}

/// A buy limit entry 4/10 filled, carrying TP 65000 and SL 55000.
fn partly_filled(h: &mut Harness) {
    partly_filled_with(
        h,
        r#""tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"last""#,
    );
}
/// The same entry with `legs` as its row's TP/SL fields.
fn partly_filled_with(h: &mut Harness, legs: &str) {
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"balance":"1000","available":"1000","frozen":"0"}]}"#,
    );
    h.reply("orders-pending",&format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","state":"partially_filled",{legs}}}]}}"#));
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    h.e.store_mut().update_ticker("BTCUSDT", |t| {
        t.mark = 60010.0;
        t.last = 60005.0;
        t.index = 60000.0;
    });
}
/// Edits the stop to `price`; the cancel is planned but not yet sent.
fn edit_stop(h: &mut Harness, price: f64) {
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "12__stop_loss".into(),
            price: Some(price),
            amount: None,
        }),
    );
}
/// The cancel lands and the entry reads as cancelled: the replacement is next.
fn to_replacement(h: &mut Harness) -> safe_cex_engine::HttpRequest {
    h.collect();
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"0","msg":null}]}"#,
    );
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == h.now + 350.0 => Some(*timer),
            _ => None,
        })
        .unwrap();
    let at = h.now + 350.0;
    h.handle(at, Event::TimerFired { timer });
    h.collect();
    h.reply("order-detail", r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"canceled","filledSize":"4"}}"#);
    h.take("batch-orders")
}
const REFUSED: &str = r#"{"code":"1","msg":"All operations failed","data":[{"orderId":"0","code":"102014","msg":"trigger refused"}]}"#;

#[test]
fn a_refused_replacement_puts_the_original_entry_and_legs_back_once() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    assert_eq!(
        body(&replacement)[0]["attachAlgoOrders"][0]["slTriggerPrice"],
        "56000"
    );
    h.respond(replacement, REFUSED);
    let restore = h.take("batch-orders");
    let p = body(&restore);
    assert_eq!(p[0]["side"], "buy");
    assert_eq!(p[0]["orderType"], "limit");
    assert_eq!(p[0]["price"], "60000");
    assert_eq!(
        p[0]["size"], "6",
        "the unfilled remainder, as before the edit"
    );
    assert_eq!(p[0]["tpTriggerPrice"], "65000");
    assert_eq!(
        p[0]["slTriggerPrice"], "55000",
        "the original stop, not the edit"
    );
    let client = p[0]["clientOrderId"].as_str().unwrap();
    h.respond(
        restore,
        &format!(r#"{{"code":"0","data":[{{"orderId":"13","clientOrderId":"{client}","code":"0","msg":null}}]}}"#),
    );
    let error = failure(&h).expect("the edit did not happen");
    assert!(
        error.message.contains("is unchanged") && error.message.contains("put back"),
        "{}",
        error.message
    );
    assert_eq!(
        error.protection,
        Some(safe_cex_engine::error::Protection::Restored)
    );
    assert!(writes(&h).is_empty(), "one put-back only: {:?}", writes(&h));
}

#[test]
fn a_refused_put_back_is_typed_unprotected_and_never_retried() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond(replacement, REFUSED);
    let restore = h.take("batch-orders");
    h.respond(restore, REFUSED);
    let error = failure(&h).expect("nothing stands");
    assert_eq!(error.protection, Some(Protection::Unprotected));
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
}

const RATE_LIMITED: &str = r#"{"code":"429","msg":"Too Many Requests"}"#;

#[test]
fn documented_http400_replacement_refusal_puts_the_original_back_once() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond_status(
        replacement,
        400,
        r#"{"code":"102014","msg":"trigger refused","data":[]}"#,
    );
    let restore = h.take("batch-orders");
    assert_eq!(body(&restore)[0]["size"], "6");
    assert_eq!(body(&restore)[0]["slTriggerPrice"], "55000");
    h.respond(
        restore,
        r#"{"code":"0","data":[{"orderId":"13","code":"0"}]}"#,
    );
    assert_eq!(
        failure(&h).unwrap().protection,
        Some(safe_cex_engine::error::Protection::Restored)
    );
    assert!(writes(&h).is_empty());
}

#[test]
fn unproven_http400_replacement_never_claims_unprotected_or_puts_back() {
    for response in [
        r#"{"code":"103013","msg":"internal failure","data":[]}"#,
        r#"{"code":"","msg":"internal failure","data":[]}"#,
        r#"{"code":"999999","msg":"internal failure","data":[]}"#,
        "Bad Request",
    ] {
        let mut h = Harness::new();
        partly_filled(&mut h);
        edit_stop(&mut h, 56000.0);
        let replacement = to_replacement(&mut h);
        h.respond_status(replacement, 400, response);
        assert_unknown_stop(&h);
    }
}

/// A 429 may have placed the order, so it is unknown, never Unprotected.
fn assert_unknown_stop(h: &Harness) {
    let error = failure(h).expect("the edit did not finish");
    assert!(
        error
            .message
            .contains("wasn’t confirmed. Check your open orders")
            || error.message
                == "The exchange reply didn’t confirm this change. Check your open orders before trying again.",
        "{}",
        error.message
    );
    assert!(
        !error.message.contains("refused")
            || error
                .message
                .contains("restoring the original wasn’t confirmed"),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.protection, None);
    assert!(writes(h).is_empty(), "{:?}", writes(h));
}

#[test]
fn a_rate_limited_put_back_is_unknown_not_unprotected() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond(replacement, REFUSED);
    let restore = h.take("batch-orders");
    h.respond_status(restore, 429, RATE_LIMITED);
    assert_unknown_stop(&h);
}

#[test]
fn a_rate_limited_replacement_is_unknown_and_never_put_back() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond_status(replacement, 429, RATE_LIMITED);
    assert_unknown_stop(&h);
}

#[test]
fn a_put_back_keeps_each_legs_trigger_reference() {
    for (legs, tp, sl) in [
        (
            r#""tpTriggerPrice":"65000","tpTriggerPriceType":"mark","slTriggerPrice":"55000","slTriggerPriceType":"index""#,
            "mark",
            "index",
        ),
        (
            r#""attachAlgoOrders":[{"tpTriggerPrice":"65000","tpTriggerPriceType":"index","slTriggerPrice":"55000","slTriggerPriceType":"mark"}]"#,
            "index",
            "mark",
        ),
        // A reported Last stop is preserved even when the take-profit source is omitted.
        (
            r#""tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"last""#,
            "last",
            "last",
        ),
    ] {
        for leg in ["12__stop_loss", "12__take_profit"] {
            let mut h = Harness::new();
            partly_filled_with(&mut h, legs);
            h.handle(
                1.0,
                Event::Command(Command::AmendOrder {
                    command: 7,
                    id: leg.into(),
                    price: Some(if leg.ends_with("loss") {
                        56000.0
                    } else {
                        66000.0
                    }),
                    amount: None,
                }),
            );
            let replacement = to_replacement(&mut h);
            h.respond(replacement, REFUSED);
            let restore = body(&h.take("batch-orders"));
            for p in [&restore[0], &restore[0]["attachAlgoOrders"][0]] {
                assert_eq!(p["tpTriggerPrice"], "65000", "{leg}: {restore}");
                assert_eq!(p["slTriggerPrice"], "55000", "{leg}: {restore}");
                assert_eq!(p["tpTriggerPriceType"], tp, "{leg}: {restore}");
                assert_eq!(p["slTriggerPriceType"], sl, "{leg}: {restore}");
            }
        }
    }
}

#[test]
fn a_bracket_leg_size_edit_is_refused_before_any_write() {
    for leg in ["12__stop_loss", "12__take_profit"] {
        let mut h = Harness::new();
        partly_filled(&mut h);
        h.handle(
            1.0,
            Event::Command(Command::AmendOrder {
                command: 7,
                id: leg.into(),
                price: Some(56000.0),
                amount: Some(3.0),
            }),
        );
        h.collect();
        let error = failure(&h).expect("refused");
        assert_eq!(
            error.message, "BloFin attached stop size follows its entry",
            "{leg}"
        );
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{leg}");
        assert_eq!(error.protection, None, "{leg}");
        assert!(
            !h.pending
                .iter()
                .any(|r| r.method != safe_cex_engine::Method::Get),
            "{leg}: no write: {:?}",
            h.pending.iter().map(|r| &r.url).collect::<Vec<_>>()
        );
        assert!(h.e.store().order(leg).is_some(), "{leg}: untouched");
    }
}

#[test]
fn an_unknown_replacement_is_never_doubled() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond(replacement, r#"{"code":"103013","msg":"Internal error; unable to process your request. Please try again.","data":null}"#);
    let error = failure(&h).expect("unknown");
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.protection, None);
    assert!(
        writes(&h).is_empty(),
        "no put-back over an unknown: {:?}",
        writes(&h)
    );
}

#[test]
fn a_stale_crossed_or_changed_entry_at_the_final_send_cancels_nothing() {
    for case in ["stale", "crossed", "filled"] {
        let mut h = Harness::new();
        partly_filled(&mut h);
        edit_stop(&mut h, 56000.0);
        match case {
            "stale" => h.collect_at(1.0 + 6_000.0),
            "crossed" => {
                // The last price fell through the new stop before the cancel left.
                h.e.store_mut()
                    .update_ticker("BTCUSDT", |t| t.last = 55900.0);
                h.collect();
            }
            _ => {
                h.e.store_mut().update_order("12", |o| o.filled = 5.0);
                h.collect();
            }
        }
        assert!(
            !h.pending.iter().any(|r| r.url.contains("cancel")),
            "{case}: {:?}",
            h.pending.iter().map(|r| &r.url).collect::<Vec<_>>()
        );
        let error = failure(&h).expect(case);
        assert!(
            error.message.contains("was not changed"),
            "{case}: {}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{case}");
    }
}

#[test]
fn a_cancel_of_the_stop_while_it_is_replaced_is_refused_visibly() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.handle(
        h.now,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["12__stop_loss".into()],
        }),
    );
    h.collect();
    assert!(
        h.failures
            .iter()
            .any(|e| e.message.contains("already in flight")),
        "the cancel waits out the edit, visibly"
    );
    h.respond(replacement, REFUSED);
    assert_eq!(
        h.pending
            .iter()
            .filter(|r| r.url.ends_with("/batch-orders"))
            .count(),
        1,
        "one put-back"
    );
}

#[test]
fn a_later_cancel_of_the_original_follows_it_to_the_put_back_entry() {
    for mode in [
        "evicted",
        "reused",
        "target_reused",
        "target_changed_at_release",
        "foreign_original",
        "foreign_native",
        "retained_foreign_leg",
        "repeat_terminal",
    ] {
        let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
        let mut eth = instruments["data"][0].clone();
        eth["instId"] = "ETH-USDT".into();
        eth["baseCurrency"] = "ETH".into();
        instruments["data"].as_array_mut().unwrap().push(eth);
        let mut h = Harness::with_instruments(&instruments.to_string());
        if matches!(mode, "foreign_native" | "retained_foreign_leg") {
            h.open_private();
        }
        partly_filled(&mut h);
        let old_entry = h.e.store().order("12").unwrap().clone();
        let old_projection = h.e.store().order("12__stop_loss").unwrap().clone();
        edit_stop(&mut h, 56000.0);
        let replacement = to_replacement(&mut h);
        h.respond(replacement, REFUSED);
        let restore = h.take("batch-orders");
        let client = body(&restore)[0]["clientOrderId"]
            .as_str()
            .unwrap()
            .to_owned();
        h.respond(
        restore,
        &format!(r#"{{"code":"0","data":[{{"orderId":"13","clientOrderId":"{client}","code":"0","msg":null}}]}}"#),
    );
        h.e.store_mut().remove_orders(&["12", "12__stop_loss"]);
        if mode == "repeat_terminal" {
            let mut order = old_entry.clone();
            order.id = "13".into();
            order.client_order_id = Some(client.clone());
            order.status = safe_cex_engine::model::OrderStatus::Open;
            h.e.store_mut().set_orders(vec![order]);
        }

        if mode == "reused" {
            let mut replacement = old_projection;
            replacement.price += 100.0;
            h.e.store_mut().set_orders(vec![replacement]);
        }
        let unrelated = || {
            let mut order = old_entry.clone();
            order.id = "13".into();
            order.parent_id = None;
            order.status = safe_cex_engine::model::OrderStatus::Open;
            order.client_order_id = Some("unrelated".into());
            order
        };
        if mode == "target_reused" {
            h.e.store_mut().set_orders(vec![unrelated()]);
        }
        if mode == "foreign_original" {
            let mut foreign = old_entry.clone();
            foreign.symbol = "ETHUSDT".into();
            h.e.store_mut().set_orders(vec![foreign]);
        }
        if mode == "foreign_native" {
            h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"ETH-USDT","tpslId":"12","side":"sell","size":"4","slTriggerPrice":"55000","tpTriggerPrice":"65000","state":"live"}]}"#);
            assert!(h.e.store().order("12").is_none());
            assert_eq!(
                h.e.store().order("12__stop_loss").unwrap().symbol,
                "ETHUSDT"
            );
        }
        if mode == "retained_foreign_leg" {
            h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"ETH-USDT","tpslId":"12","side":"sell","size":"4","slTriggerPrice":"55000","state":"live"}]}"#);
            h.e.store_mut().set_orders(vec![]);
            assert_eq!(
                h.e.store().lost_order("12__stop_loss").unwrap().symbol,
                "ETHUSDT"
            );
        }
        // A screen still showing the original cancels it by its old id.
        h.handle(
            h.now,
            Event::Command(Command::CancelOrders {
                command: 8,
                ids: match mode {
                    "foreign_original" => vec!["12".into()],
                    "foreign_native" => vec!["12".into(), "12__take_profit".into()],
                    _ => vec!["12__stop_loss".into()],
                },
            }),
        );
        if mode == "target_changed_at_release" {
            h.e.store_mut().set_orders(vec![unrelated()]);
        }
        h.collect();
        if mode == "foreign_original" {
            let cancel = h.take("cancel-batch-orders");
            assert_eq!(body(&cancel)[0]["instId"], "ETH-USDT");
            assert_eq!(body(&cancel)[0]["orderId"], "12");
            continue;
        }
        if matches!(mode, "foreign_native" | "retained_foreign_leg") {
            let cancel = h.take("cancel-tpsl");
            assert_eq!(body(&cancel)[0]["instId"], "ETH-USDT");
            assert_eq!(body(&cancel)[0]["tpslId"], "12");
            h.respond(
                cancel,
                r#"{"code":"0","data":[{"tpslId":"12","code":"0"}]}"#,
            );
            // A restore queued by the ACK would leave after the native cancel's pause.
            let pause = h.actions.iter().rev().find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms == h.now + 1000.0 => Some(*timer),
                _ => None,
            });
            if let Some(timer) = pause {
                h.handle(h.now + 1000.0, Event::TimerFired { timer });
                h.collect();
            }
            assert!(
                h.requests
                    .iter()
                    .all(|(_, path)| !path.ends_with("/order-tpsl")),
                "{mode}: {:?}",
                h.requests
            );
            assert!(h.actions.iter().any(|a| matches!(
                a,
                Action::Notice(Notice::CommandDone { command: 8, .. })
                    | Action::Notice(Notice::CommandFailed { command: 8, .. })
            )));
            continue;
        }
        if mode.starts_with("target_") {
            assert!(
                h.pending
                    .iter()
                    .all(|request| !request.url.ends_with("/cancel-batch-orders"))
            );
            assert!(
                h.failures
                    .last()
                    .unwrap()
                    .message
                    .contains(if mode == "target_reused" {
                        "verify the restored cancel target"
                    } else {
                        "restored cancel target changed before release"
                    })
            );
            continue;
        }
        let cancel = h.take("cancel-batch-orders");
        assert!(
            cancel.body.as_deref().unwrap().contains("\"13\""),
            "{:?}",
            cancel.body
        );
        assert!(!cancel.body.as_deref().unwrap().contains(r#""12""#));
        assert!(
            h.pending
                .iter()
                .all(|request| !request.url.ends_with("/cancel-tpsl"))
        );
        if mode == "repeat_terminal" {
            h.respond(
                cancel,
                r#"{"code":"0","data":[{"orderId":"13","code":"0"}]}"#,
            );
            let before = h.requests.len();
            h.handle(
                h.now,
                Event::Command(Command::CancelOrders {
                    command: 9,
                    ids: vec!["12__stop_loss".into()],
                }),
            );
            h.collect();
            assert_eq!(h.failures.len(), 1);
            assert!(
                h.requests[before..]
                    .iter()
                    .all(|(_, path)| !path.ends_with("/cancel-batch-orders"))
            );
        }
    }
}

#[test]
fn ordinary_put_back_requires_matching_explicit_receipt_identity() {
    for foreign in [
        r#"{"orderId":"13","code":"0","clientOrderId":"unrelated"}"#,
        r#"{"orderId":"13","code":"0","instId":"ETH-USDT"}"#,
        r#"{"orderId":"13","code":"0"}"#,
    ] {
        let mut h = Harness::new();
        partly_filled(&mut h);
        edit_stop(&mut h, 56000.0);
        let replacement = to_replacement(&mut h);
        h.respond(replacement, REFUSED);
        if foreign == r#"{"orderId":"13","code":"0"}"# {
            let mut order = h.e.store().order("12").unwrap().clone();
            order.id = "13".into();
            order.status = safe_cex_engine::model::OrderStatus::Open;
            order.client_order_id = Some("unrelated".into());
            h.e.store_mut().set_orders(vec![order]);
        }
        h.reply(
            "batch-orders",
            &format!(r#"{{"code":"0","data":[{foreign}]}}"#),
        );
        assert_eq!(h.failures.last().unwrap().outcome, Some(Outcome::Unknown));
        assert_ne!(
            h.failures.last().unwrap().protection,
            Some(safe_cex_engine::error::Protection::Restored)
        );
        if foreign == r#"{"orderId":"13","code":"0"}"# {
            continue;
        }
        h.handle(
            h.now,
            Event::Command(Command::CancelOrders {
                command: 8,
                ids: vec!["13".into()],
            }),
        );
        h.collect();
        assert!(
            h.pending
                .iter()
                .all(|request| !request.url.ends_with("/cancel-batch-orders"))
        );
    }
}

#[test]
fn ordinary_put_back_cannot_claim_an_ack_only_order_with_omitted_caller() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    h.handle(
        h.now,
        Event::Command(Command::PlaceOrders {
            command: 9,
            orders: serde_json::from_str(
                r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":54000}]"#,
            )
            .unwrap(),
        }),
    );
    h.collect();
    let first = h.take("batch-orders");
    let caller = body(&first)[0]["clientOrderId"]
        .as_str()
        .unwrap()
        .to_owned();
    h.respond(
        first,
        r#"{"code":"0","data":[{"orderId":"13","code":"0"}]}"#,
    );
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond(replacement, REFUSED);
    h.reply(
        "batch-orders",
        r#"{"code":"0","data":[{"orderId":"13","code":"0"}]}"#,
    );
    assert_eq!(h.failures.last().unwrap().outcome, Some(Outcome::Unknown));
    assert_ne!(
        h.failures.last().unwrap().protection,
        Some(safe_cex_engine::error::Protection::Restored)
    );
    h.handle(
        h.now,
        Event::Command(Command::CancelOrders {
            command: 10,
            ids: vec!["13".into()],
        }),
    );
    h.collect();
    let cancel = h.take("cancel-batch-orders");
    assert_eq!(body(&cancel)[0]["orderId"], "13");
    h.respond(cancel, &serde_json::json!({"code":"0","data":[{"orderId":"13","code":"0","clientOrderId":caller}]}).to_string());
    assert_eq!(h.failures.len(), 1);
}

/// A put-back the engine seals on a 408 or 5xx says its outcome is unknown,
/// never the replacement's refusal and never to re-place a second stop.
#[test]
fn a_put_back_sealed_on_a_5xx_says_its_outcome_is_unknown() {
    for status in [408, 503] {
        let mut h = Harness::new();
        partly_filled(&mut h);
        edit_stop(&mut h, 56000.0);
        let replacement = to_replacement(&mut h);
        h.respond(replacement, REFUSED);
        let restore = h.take("batch-orders");
        h.respond_status(restore, status, "");
        let error = failure(&h).expect("the engine seals the Plan");
        assert!(
            error.message.contains("confirm")
                && error
                    .message
                    .replace("Check your open orders", "Check Open Orders")
                    .contains("Check Open Orders")
                && !error.message.contains("trigger refused"),
            "{status}: {}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{status}");
        assert_eq!(error.protection, None, "{status}");
        assert!(writes(&h).is_empty(), "{status}: never resent");
    }
}

#[test]
fn engine_ambiguity_bare_429_replacement_stays_unknown_in_journal() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond_status(replacement, 429, "{}");
    assert_unknown_stop(&h);
}

#[test]
fn dispatched_ambiguity_protective_cancel_and_replacement_never_restore() {
    for (status, response) in [
        (429, "{}"),
        (429, REFUSED),
        (200, RATE_LIMITED),
        (408, REFUSED),
        (500, REFUSED),
        (503, REFUSED),
    ] {
        for replacement in [false, true] {
            let mut h = Harness::new();
            partly_filled(&mut h);
            edit_stop(&mut h, 56000.0);
            let request = if replacement {
                to_replacement(&mut h)
            } else {
                h.collect();
                h.take("cancel-batch-orders")
            };
            h.respond_status(request, status, response);
            let error = failure(&h).expect("one terminal failure");
            assert_eq!(
                error.outcome,
                Some(Outcome::Unknown),
                "{status}: {response}"
            );
            assert_eq!(error.protection, None);
            assert!(
                error.message.to_lowercase().contains("confirm"),
                "{error:?}"
            );
            assert!(
                error
                    .message
                    .replace("Check your open orders", "Check Open Orders")
                    .contains("Check Open Orders"),
                "{error:?}"
            );
            assert!(!error.message.contains("refused"), "{error:?}");
            assert!(!error.message.contains("position has no stop"), "{error:?}");
            assert!(writes(&h).is_empty(), "no resend, replacement or put-back");
        }
    }
}

#[test]
fn dispatched_ambiguity_native_rate_row_cannot_authorize_put_back() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond(replacement, r#"{"code":"1","msg":"All operations failed","data":[{"orderId":"0","code":"429","msg":"Too Many Requests"}]}"#);
    assert!(
        writes(&h).is_empty(),
        "a native rate row must never release a put-back"
    );
    assert_unknown_stop(&h);
    let error = failure(&h).unwrap();
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::RateLimited));
    assert_eq!(error.venue_code.as_deref(), Some("429"));
    assert_eq!(error.venue_message.as_deref(), Some("Too Many Requests"));
}

#[test]
fn unknown_native_replacement_rows_never_authorize_put_back() {
    for (code, message) in [
        ("103013", "internal failure"),
        ("150003", "clientId already exist"),
        ("987654", "unlisted failure"),
    ] {
        let mut h = Harness::new();
        partly_filled(&mut h);
        edit_stop(&mut h, 56000.0);
        let replacement = to_replacement(&mut h);
        let response = serde_json::json!({
            "code": "1", "msg": "All operations failed",
            "data": [{"orderId": "0", "code": code, "msg": message}],
        });
        h.respond(replacement, &response.to_string());
        assert!(
            writes(&h).is_empty(),
            "{code}: never put back an unknown replacement"
        );
        assert_unknown_stop(&h);
        let error = failure(&h).unwrap();
        assert_eq!(error.venue_code.as_deref(), Some(code));
        assert_eq!(error.venue_message.as_deref(), Some(message));
    }
}

fn assert_unproven_replacement_never_puts_back(row: serde_json::Value) {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    let response = serde_json::json!({
        "code": "1", "msg": "All operations failed", "data": [row],
    });
    h.respond(replacement, &response.to_string());
    assert!(
        writes(&h).is_empty(),
        "unproven replacement must never authorize put-back"
    );
    assert_unknown_stop(&h);
}

#[test]
fn missing_replacement_row_code_never_authorizes_put_back() {
    assert_unproven_replacement_never_puts_back(serde_json::json!({
        "orderId": "0", "msg": "internal failure",
    }));
}

#[test]
fn contradictory_success_row_never_authorizes_put_back() {
    assert_unproven_replacement_never_puts_back(serde_json::json!({
        "orderId": "0", "code": "0", "msg": "Order placed",
    }));
}

#[test]
fn wire_none_placed_row_never_authorizes_put_back() {
    assert_unproven_replacement_never_puts_back(serde_json::json!({
        "orderId": "0", "code": "none-placed", "msg": "unlisted wire failure",
    }));
}

#[test]
fn wire_none_placed_envelope_never_authorizes_put_back() {
    let mut h = Harness::new();
    partly_filled(&mut h);
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    h.respond(
        replacement,
        r#"{"code":"none-placed","msg":"unlisted wire failure","data":[]}"#,
    );
    assert!(writes(&h).is_empty(), "wire text cannot prove a refusal");
    assert_unknown_stop(&h);
}

#[test]
fn partially_accepted_split_replacement_never_puts_back_the_old_remainder() {
    use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
    let instruments = INSTRUMENT
        .replace("\"minSize\":\"0.1\"", "\"minSize\":\"1\"")
        .replace("\"lotSize\":\"0.1\"", "\"lotSize\":\"1\"")
        .replace("\"maxLimitSize\":\"1000\"", "\"maxLimitSize\":\"20\"")
        .replace("\"maxMarketSize\":\"500\"", "\"maxMarketSize\":\"5\"");
    let mut h = Harness::with_instruments(&instruments);
    partly_filled(&mut h);
    h.requests.clear();
    edit_stop(&mut h, 56000.0);
    let replacement = to_replacement(&mut h);
    let rows = body(&replacement);
    // TS:2199-2220 rounds (6 - 1) / 2 to 3 and appends remainder 1.
    assert_eq!(rows.as_array().unwrap().len(), 3);
    assert_eq!(rows[0]["size"], "3");
    assert_eq!(rows[1]["size"], "3");
    assert_eq!(rows[2]["size"], "1");
    h.respond(replacement, r#"{"code":"2","data":[{"orderId":"100","code":"0"},{"orderId":"0","code":"103003","msg":"refused"},{"orderId":"0","code":"103003","msg":"refused"}]}"#);
    let error = failure(&h).expect("partial replacement");
    let outcomes = error.elements.as_ref().expect("all replacement effects");
    assert_eq!(outcomes.len(), 7);
    assert!(
        outcomes[4..]
            .iter()
            .all(|row| matches!(row.result, ElementResult::NotSent { error: None }))
    );
    assert_eq!(
        outcomes[0].result,
        ElementResult::Applied {
            effect: AppliedEffect::Cancel,
            target_order_id: Some("12".into()),
            position_key: None,
        }
    );
    assert_eq!(
        outcomes[1].result,
        ElementResult::Placed {
            order_ids: vec!["100".into()]
        }
    );
    assert!(
        matches!(&outcomes[2].result, ElementResult::NotSent { error: Some(error) } if error.outcome == Some(Outcome::Rejected))
    );
    assert!(
        matches!(&outcomes[3].result, ElementResult::NotSent { error: Some(error) } if error.outcome == Some(Outcome::Rejected))
    );
    assert_eq!(
        error.partial.as_ref().expect("accepted lot").order_ids,
        ["100"]
    );
    assert_eq!(error.protection, None);
    assert_eq!(
        h.requests
            .iter()
            .filter(|(method, _)| *method == safe_cex_engine::Method::Post)
            .count(),
        2,
        "one cancel and one replacement; no put-back"
    );
    assert!(writes(&h).is_empty());
}

#[test]
fn partially_filled_inline_edit_with_unknown_stop_source_leaves_it_in_place() {
    let mut h = Harness::new();
    partly_filled_with(
        &mut h,
        r#""tpTriggerPrice":"65000","slTriggerPrice":"55000""#,
    );
    edit_stop(&mut h, 56000.0);
    h.collect();
    assert!(writes(&h).is_empty());
    assert!(
        failure(&h)
            .unwrap()
            .message
            .contains("stop-loss trigger source")
    );
}
