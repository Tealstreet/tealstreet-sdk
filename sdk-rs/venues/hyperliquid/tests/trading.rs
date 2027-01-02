// Rule 5 (#3726): display pins follow the new copy; outcome and no-send guards remain.
//! Command contract cases derived from the official exchange endpoint shapes.
mod support;
use safe_cex_engine::engine::Query;
use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Response};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::Value;
use support::prepared_now;
use support::*;
const CLOID: &str = "0x00000000000000000000000000000001";

#[test]
fn dispatched_ambiguity_covers_ordinary_and_protective_writes() {
    for (status, text) in [
        (429, "Too many requests"),
        (
            429,
            r#"{"status":"err","response":"User or API Wallet does not exist."}"#,
        ),
        (
            408,
            r#"{"status":"err","response":"User or API Wallet does not exist."}"#,
        ),
        (
            500,
            r#"{"status":"err","response":"User or API Wallet does not exist."}"#,
        ),
        (
            503,
            r#"{"status":"err","response":"User or API Wallet does not exist."}"#,
        ),
    ] {
        for operation in [
            "create",
            "cancel",
            "amend",
            "amend-replacement",
            "modify",
            "setting",
        ] {
            for protective in [false, true] {
                if protective && matches!(operation, "setting" | "amend-replacement" | "modify") {
                    continue;
                }
                let (mut e, socket) = ready("disabled");
                subscribe_amend_quote(&mut e, socket, 1900.);
                let row = serde_json::json!({"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"cloid":CLOID,"side":"A","limitPx":"95","origSz":"1","sz":"1","reduceOnly":protective,"orderType":if protective {"Stop Market"} else {"Limit"},"triggerPx":if protective {"80"} else {"0"}},"status":"open"}]});
                message(&mut e, socket, 1900.0, &row.to_string());
                prepared_now(&mut e);
                let kind = if protective { "stop_market" } else { "limit" };
                let input = opts(&serde_json::json!({"symbol":"BTC-PERP","type":kind,"side":"sell","price":if protective {80} else {110},"amount":1,"reduceOnly":protective}).to_string());
                let cmd = match operation {
                    "create" => Command::PlaceOrders {
                        command: 1,
                        orders: vec![input],
                    },
                    "cancel" => Command::CancelOrders {
                        command: 1,
                        ids: vec!["9".into()],
                    },
                    // A sell limit moved below the 100 mid may execute: cancel-then-replace.
                    "amend" | "amend-replacement" => Command::AmendOrder {
                        command: 1,
                        id: "9".into(),
                        price: Some(if protective { 75.0 } else { 90.0 }),
                        amount: None,
                    },
                    // Moved further from the mid: one native batchModify.
                    "modify" => Command::AmendOrder {
                        command: 1,
                        id: "9".into(),
                        price: Some(110.0),
                        amount: None,
                    },
                    _ => Command::SetLeverage {
                        command: 1,
                        symbol: "BTC-PERP".into(),
                        leverage: 5.0,
                        side: None,
                    },
                };
                e.handle(2000.0, Event::Command(cmd));
                let mut request = write(&mut e);
                if operation == "amend-replacement" {
                    reply(
                        &mut e,
                        &request,
                        200,
                        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
                    );
                    request = write(&mut e);
                    assert_eq!(body(&request)["action"]["type"], "order");
                }
                assert!(request.url.ends_with("/exchange"));
                if operation == "modify" {
                    assert_eq!(body(&request)["action"]["type"], "batchModify");
                }
                reply(&mut e, &request, status, text);
                let actions = prepared_now(&mut e);
                let errors: Vec<_> = actions
                    .iter()
                    .filter_map(|a| match a {
                        Action::Notice(Notice::CommandFailed { command: 1, error }) => Some(error),
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    errors.len(),
                    1,
                    "{operation} protective={protective} {status}: {actions:?}"
                );
                let error = errors[0];
                assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
                assert_eq!(error.protection, None);
                // A setting is no order, so its guidance names the setting (TEALSTREET-NEXT-ESS).
                let standard = if operation == "setting" {
                    SETTING_UNKNOWN_TEXT
                } else {
                    ENGINE_UNKNOWN_TEXT
                };
                // Only the exchange's own quoted words may say "refused".
                let text = safe_cex_engine::test_support::without_cause(&error.message);
                assert!(text.contains(standard), "{error:?}");
                assert!(!text.contains("refused"), "{error:?}");
                assert!(!error.message.contains("no stop"), "{error:?}");
                assert!(
                    !actions
                        .iter()
                        .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
                    "no resend or put-back"
                );
            }
        }
    }
}
#[test]
fn all_actual_bracket_cloids_are_receipted_before_the_signed_write() {
    let (mut e, _) = ready("disabled");
    e.handle(2000., Event::Command(Command::PlaceOrders { command: 91, orders: vec![opts(&format!(r#"{{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":2,"stopLoss":80,"takeProfit":120,"clientOrderId":"{CLOID}"}}"#))] }));
    let actions = e.drain_plain().collect::<Vec<_>>();
    let (at, receipts) = actions
        .iter()
        .enumerate()
        .find_map(|(i, action)| match action {
            Action::Notice(Notice::CommandProgress {
                command: 91,
                receipts,
            }) => Some((i, receipts)),
            _ => None,
        })
        .unwrap();
    let (write_at, request) = actions
        .iter()
        .enumerate()
        .find_map(|(i, action)| match action {
            Action::Http(request) if request.url.ends_with("/exchange") => Some((i, request)),
            _ => None,
        })
        .unwrap();
    assert!(at < write_at);
    let payload = body(request);
    let wires = payload["action"]["orders"].as_array().unwrap();
    assert_eq!(receipts.len(), 3);
    for (receipt, wire) in receipts.iter().zip(wires) {
        assert_eq!(receipt.symbol, "BTC-PERP");
        assert_eq!(
            receipt.kind,
            safe_cex_engine::OrderIdentityKind::ClientOrderId
        );
        assert_eq!(receipt.identity, wire["c"].as_str().unwrap());
    }
    assert_eq!(receipts[0].identity, CLOID);
    for receipt in receipts.iter().skip(1) {
        assert!(receipt.identity.starts_with(&CLOID[..10]));
        assert_ne!(receipt.identity, CLOID);
        assert_eq!(receipt.identity.len(), 34);
    }
    assert_eq!(
        receipts
            .iter()
            .map(|r| r.identity.as_bytes().last())
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3
    );
}
/// codex-mxb4mq's P1: mark, last and index disagree by over 25%, so the TP-to-SL
/// projection does not run; a sell take profit moved below the mark already fires,
/// and is refused before its cancel.
#[test]
fn a_take_profit_that_stays_one_is_refused_before_its_cancel_when_it_fires() {
    let (mut e, s) = ready("disabled");
    message(
        &mut e,
        s,
        2000.0,
        &format!(
            r#"{{"channel":"orderUpdates","data":[{{"order":{{"coin":"BTC","oid":9,"cloid":"{CLOID}","side":"A","limitPx":"95","origSz":"2","sz":"2","reduceOnly":true,"orderType":"Take Profit Market","triggerPx":"140"}},"status":"open"}}]}}"#
        ),
    );
    e.store_mut().update_ticker("BTC-PERP", |ticker| {
        ticker.mark = 100.0;
        ticker.last = 130.0;
        ticker.index = 100.0;
    });
    e.handle(
        2001.0,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "9".into(),
            price: Some(90.0),
            amount: None,
        }),
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
        "nothing canceled"
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. }))),
        "{actions:?} {:?}",
        e.store().order("9")
    );
}

fn opts(text: &str) -> PlaceOrderOpts {
    serde_json::from_str(text).unwrap()
}
fn write(e: &mut Engine<Hyperliquid>) -> HttpRequest {
    for _ in 0..3 {
        let requests: Vec<_> = fire_timers(e)
            .into_iter()
            .filter_map(|a| match a {
                Action::Http(r) => Some(r),
                _ => None,
            })
            .collect();
        if let Some(r) = requests.iter().find(|r| r.url.ends_with("/exchange")) {
            return r.clone();
        }
        for r in requests.iter().filter(|r| kind(r) == "orderStatus") {
            answer_order_status(e, r);
        }
        for r in requests.iter().filter(|r| support::reads_setting(r)) {
            let body = support::unchanged_setting(e, r);
            reply(e, r, 200, &body);
        }
    }
    panic!("no write");
}
fn body(r: &HttpRequest) -> Value {
    serde_json::from_str(r.body.as_deref().unwrap()).unwrap()
}
#[test]
fn bracket_honors_caller_id_and_mints_unique_leg_ids() {
    let (mut e, _) = ready("disabled");
    e.handle(2000.0,Event::Command(Command::PlaceOrders{command:1,orders:vec![opts(&format!(r#"{{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":2,"stopLoss":80,"takeProfit":120,"clientOrderId":"{CLOID}"}}"#))]}));
    let r = write(&mut e);
    let b = body(&r);
    let a = &b["action"];
    assert_eq!(a["grouping"], "normalTpsl");
    let wires = a["orders"].as_array().unwrap();
    assert_eq!(wires.len(), 3);
    assert_eq!(wires[0]["c"], CLOID);
    assert_ne!(wires[1]["c"], wires[0]["c"]);
    assert_ne!(wires[2]["c"], wires[1]["c"]);
    assert_eq!(a["builder"]["f"], 10);
    assert_eq!(
        a["builder"]["b"],
        "0xea629e1e8534b82f704a818643f2daf38cb7fd4d"
    );
    let raw = r.body.unwrap();
    assert!(raw.find("\"t\"").unwrap() < raw.find("\"c\"").unwrap());
}
#[test]
fn invalid_or_duplicate_caller_id_rejects_entire_batch_before_a_write() {
    for id in ["0x0000000000000000000000000000000F", CLOID] {
        let (mut e, _) = ready("disabled");
        let make = |cloid: &str| {
            opts(&format!(
                r#"{{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1,"clientOrderId":"{cloid}"}}"#
            ))
        };
        e.handle(
            2000.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![make(CLOID), make(id)],
            }),
        );
        let actions = e.drain_plain().collect::<Vec<_>>();
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
        );
    }
}
#[test]
fn bybit_controls_reject_the_whole_batch_before_any_write() {
    for (field, value) in [
        (
            "bybitBbo",
            serde_json::json!({"sideType":"Queue","level":1}),
        ),
        ("bybitSlippageToleranceTicks", serde_json::json!(2)),
    ] {
        let (mut e, _) = ready("disabled");
        let good =
            opts(r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1}"#);
        let mut unsupported: Value = serde_json::to_value(&good).unwrap();
        unsupported[field] = value;
        e.handle(
            2000.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![good, serde_json::from_value(unsupported).unwrap()],
            }),
        );
        let actions = e.drain_plain().collect::<Vec<_>>();
        assert!(
            !actions.iter().any(|a| matches!(a, Action::Http(_))),
            "{field} emitted a write"
        );
        assert!(actions.iter().any(|a| matches!(
            a,
            Action::Notice(Notice::CommandFailed { command: 1, error })
                if error.legacy_text().contains("Bybit")
        )));
    }
}

#[test]
fn a_position_stop_is_sent_reduce_only_even_unasked() {
    // TEAL-486: a positionTpsl order closes the position, so `r` says so on the wire.
    let (mut e, _) = ready("disabled");
    e.handle(
        2000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![opts(
                r#"{"symbol":"BTC-PERP","type":"stop_market","side":"sell","price":80,"amount":0}"#,
            )],
        }),
    );
    let b = body(&write(&mut e));
    assert_eq!(b["action"]["grouping"], "positionTpsl");
    assert_eq!(b["action"]["orders"][0]["s"], "0");
    assert_eq!(b["action"]["orders"][0]["r"], true);
}

/// A stop for the whole position would also close what the trader adds to it later.
#[test]
fn a_stop_scoped_to_its_order_keeps_its_size() {
    for (scope, grouping, size) in [("position", "positionTpsl", "0"), ("order", "na", "2")] {
        let (mut e, _) = ready("disabled");
        e.handle(
            2000.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![opts(&format!(
                    r#"{{"symbol":"BTC-PERP","type":"stop_market","side":"sell","price":80,"amount":2,"reduceOnly":true,"attachedStopScope":"{scope}"}}"#
                ))],
            }),
        );
        let b = body(&write(&mut e));
        assert_eq!(b["action"]["grouping"], grouping, "{scope}");
        assert_eq!(b["action"]["orders"][0]["s"], size, "{scope}");
        assert_eq!(b["action"]["orders"][0]["r"], true, "{scope}");
    }
}

/// A stop never shares an action with another order, whatever its scope, so the entry's
/// look-up cannot name one sent beside it.
#[test]
fn a_stop_asked_for_beside_an_entry_goes_alone_and_is_not_named_as_its_own() {
    let (mut e, _) = ready("disabled");
    e.handle(
        2000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![
                opts(&format!(
                    r#"{{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1,"clientOrderId":"{CLOID}"}}"#
                )),
                // As large as the position, which only a stop scoped to its order may be here.
                opts(
                    r#"{"symbol":"BTC-PERP","type":"stop_market","side":"sell","price":80,"amount":2,"reduceOnly":true,"attachedStopScope":"order","clientOrderId":"0x00000000000000000000000000000002"}"#,
                ),
            ],
        }),
    );
    for (oid, size) in [(9, "1"), (10, "2")] {
        let r = write(&mut e);
        let action = &body(&r)["action"];
        assert_eq!(action["orders"].as_array().unwrap().len(), 1, "{action}");
        assert_eq!(
            (&action["grouping"], &action["orders"][0]["s"]),
            (&"na".into(), &size.into())
        );
        reply(
            &mut e,
            &r,
            200,
            &format!(
                r#"{{"status":"ok","response":{{"type":"order","data":{{"statuses":[{{"resting":{{"oid":{oid}}}}}]}}}}}}"#
            ),
        );
    }
    let answer = look_up(&mut e);
    assert_eq!(answer["order"]["id"], "9");
    assert!(answer.get("attachedStopClientId").is_none(), "{answer}");
}

/// What a look-up of `CLOID` answers.
fn look_up(e: &mut Engine<Hyperliquid>) -> Value {
    e.handle(
        2100.0,
        Event::Command(Command::Query {
            command: 2,
            query: Query::OrderByClientId {
                symbol: "BTC-PERP".into(),
                client_order_id: CLOID.into(),
            },
        }),
    );
    prepared_now(e)
        .into_iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandDone {
                command: 2, result, ..
            }) => Some(serde_json::from_str::<Value>(&result).unwrap()),
            _ => None,
        })
        .unwrap()
}

/// The open orders may never list the stop, so the entry's look-up says what to look for.
#[test]
fn a_look_up_names_the_stop_sent_with_an_entry_until_a_list_does() {
    let (mut e, _) = ready("disabled");
    e.handle(
        2000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![opts(&format!(
                r#"{{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1,"stopLoss":80,"takeProfit":120,"clientOrderId":"{CLOID}"}}"#
            ))],
        }),
    );
    let r = write(&mut e);
    let b = body(&r);
    reply(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":9}},"waitingForFill","waitingForFill"]}}}"#,
    );
    let answer = look_up(&mut e);
    assert_eq!(answer["order"]["id"], "9");
    assert_eq!(b["action"]["orders"][1]["t"]["trigger"]["tpsl"], "sl");
    assert_eq!(
        answer["attachedStopClientId"],
        b["action"]["orders"][1]["c"]
    );
}

/// A refused entry frees its client ID, so the next one under it may have no stop.
#[test]
fn a_look_up_never_names_the_stop_of_an_earlier_entry_with_the_same_id() {
    let (mut e, _) = ready("disabled");
    for (at, stop, status) in [
        (
            2000.0,
            r#","stopLoss":80"#,
            r#"{"error":"Insufficient margin to place order. asset=0"}"#,
        ),
        (2050.0, "", r#"{"resting":{"oid":9}}"#),
    ] {
        e.handle(
            at,
            Event::Command(Command::PlaceOrders {
                command: at as _,
                orders: vec![opts(&format!(
                    r#"{{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1{stop},"clientOrderId":"{CLOID}"}}"#
                ))],
            }),
        );
        let r = write(&mut e);
        reply(
            &mut e,
            &r,
            200,
            &format!(
                r#"{{"status":"ok","response":{{"type":"order","data":{{"statuses":[{status}]}}}}}}"#
            ),
        );
    }
    let answer = look_up(&mut e);
    assert_eq!(answer["order"]["id"], "9");
    assert!(answer.get("attachedStopClientId").is_none(), "{answer}");
}

#[test]
fn full_position_stop_without_oid_is_an_accepted_setting() {
    let (mut e, _) = ready("disabled");
    e.handle(2000.0,Event::Command(Command::PlaceOrders{command:1,orders:vec![opts(&format!(r#"{{"symbol":"BTC-PERP","type":"stop_market","side":"sell","price":80,"amount":2,"reduceOnly":true,"clientOrderId":"{CLOID}"}}"#))]}));
    let r = write(&mut e);
    let b = body(&r);
    assert_eq!(b["action"]["grouping"], "positionTpsl");
    assert_eq!(b["action"]["orders"][0]["s"], "0");
    assert_eq!(b["action"]["orders"][0]["p"], "95");
    reply(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":["waitingForTrigger"]}}}"#,
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    // Ruled: never [], which the page reads as nothing placed. The pending id is its cloid.
    let sent_cloid = b["action"]["orders"][0]["c"].as_str().unwrap().to_owned();
    assert!(actions.iter().any(|a| matches!(a,
        Action::Notice(Notice::CommandDone { command: 1, result }) if *result == format!(r#"["{sent_cloid}"]"#))),
        "{actions:?}");
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
}
#[test]
fn own_bracket_leg_is_inferred_from_cloid_before_rest_returns() {
    let (mut e, s) = ready("disabled");
    e.handle(2000.0,Event::Command(Command::PlaceOrders{command:1,orders:vec![opts(r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":2,"stopLoss":80}"#)]}));
    let r = write(&mut e);
    let b = body(&r);
    let c = b["action"]["orders"][1]["c"].as_str().unwrap();
    message(
        &mut e,
        s,
        2001.0,
        &format!(
            r#"{{"channel":"orderUpdates","data":[{{"order":{{"coin":"BTC","oid":9,"cloid":"{c}","side":"A","limitPx":"90","origSz":"2","sz":"2","reduceOnly":true}},"status":"open"}}]}}"#
        ),
    );
    let order = e.store().order("9").unwrap();
    assert_eq!(order.kind, safe_cex_engine::model::OrderType::StopLoss);
    assert_eq!(order.price, 80.0);
    assert_eq!(order.client_order_id.as_deref(), Some(c));
}
#[test]
fn lost_placement_response_reconciles_and_never_resends_write() {
    let (mut e, _) = ready("disabled");
    e.handle(
        2000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![opts(
                r#"{"symbol":"BTC-PERP","type":"market","side":"buy","amount":1}"#,
            )],
        }),
    );
    let r = write(&mut e);
    assert_eq!(body(&r)["action"]["orders"][0]["p"], "105");
    e.handle(
        2001.0,
        Event::HttpFailed {
            request: r.id,
            error: "response lost",
        },
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/exchange")))
    );
    assert!(actions.iter().any(|a| matches!(a, Action::SetTimer { .. })));
}
#[test]
fn amend_cancels_then_replaces_with_fresh_cloid_and_tp_to_sl_only() {
    let (mut e, s) = ready("disabled");
    message(
        &mut e,
        s,
        2000.0,
        &format!(
            r#"{{"channel":"orderUpdates","data":[{{"order":{{"coin":"BTC","oid":9,"cloid":"{CLOID}","side":"A","limitPx":"95","origSz":"0","sz":"0","isPositionTpsl":true,"reduceOnly":true,"orderType":"Take Profit Market","triggerPx":"120"}},"status":"open"}}]}}"#
        ),
    );
    e.handle(
        2001.0,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "9".into(),
            price: Some(80.0),
            amount: None,
        }),
    );
    let r = write(&mut e);
    assert_eq!(body(&r)["action"]["type"], "cancelByCloid");
    reply(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
    );
    let r = write(&mut e);
    let b = body(&r);
    let wire = &b["action"]["orders"][0];
    assert_ne!(wire["c"], CLOID);
    assert_eq!(wire["t"]["trigger"]["tpsl"], "sl");
    assert_eq!(wire["t"]["trigger"]["triggerPx"], "80");
    reply(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":["waitingForTrigger"]}}}"#,
    );
    assert_eq!(b["action"]["grouping"], "positionTpsl");
    assert_eq!(wire["s"], "0");
    let actions = e.drain_plain().collect::<Vec<_>>();
    let result = actions
        .iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandDone { command: 2, result }) => {
                Some(serde_json::from_str::<Value>(result).unwrap())
            }
            _ => None,
        })
        .expect("confirmed full-position replacement succeeds");
    // Ruled: the rested replacement's cloid is its pending id, never an empty list.
    assert_eq!(result["orderIds"], serde_json::json!([wire["c"]]));
    assert_eq!(result["clientOrderId"], wire["c"]);
    assert!(e.store().order("9").is_none());
    assert!(!actions.iter().any(|action| matches!(
        action,
        Action::Notice(Notice::CommandFailed { .. }) | Action::Http(_)
    )));
}
#[test]
fn malformed_cancel_ack_stops_replacement_and_keeps_original() {
    let (mut e, s) = ready("disabled");
    subscribe_amend_quote(&mut e, s, 1900.);
    message(
        &mut e,
        s,
        2000.0,
        r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"B","limitPx":"90","origSz":"1","sz":"1","orderType":"Limit","tif":"Gtc"},"status":"open"}]}"#,
    );
    e.handle(
        2001.0,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "9".into(),
            price: Some(85.0),
            amount: None,
        }),
    );
    let r = write(&mut e);
    reply(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","response":{"type":"default"}}"#,
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("/exchange")))
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
    );
    assert_eq!(
        e.store().order("9").unwrap().status,
        safe_cex_engine::model::OrderStatus::Open
    );
}
#[test]
fn queued_leverage_uses_margin_mode_from_preceding_command() {
    let (mut e, _) = ready("disabled");
    e.handle(
        2000.0,
        Event::Command(Command::SetMarginType {
            command: 1,
            symbol: "BTC-PERP".into(),
            isolated: true,
        }),
    );
    let first = write(&mut e);
    e.handle(
        2001.0,
        Event::Command(Command::SetLeverage {
            command: 2,
            symbol: "BTC-PERP".into(),
            leverage: 5.0,
            side: None,
        }),
    );
    reply(
        &mut e,
        &first,
        200,
        r#"{"status":"ok","response":{"type":"default"}}"#,
    );
    let second = write(&mut e);
    let b = body(&second);
    assert_eq!(b["action"]["isCross"], false);
    assert_eq!(b["action"]["leverage"], 5);
    assert!(!second.body.as_ref().unwrap().contains("5.0"));
}
// TEAL-950: the (50, approved 30) row used to place without a builder; every
// configured pair now rides the order and Hyperliquid enforces the approved rate.
// An explicit 0 is a rate too, never the 1 bp default (TEAL-927).
#[test]
fn configured_builder_pair_rides_every_order_whatever_the_approved_rate() {
    for fee in [0, 30, 50] {
        let (mut e, _) = ready_custom(
            "disabled",
            false,
            Some(safe_cex_venue_hyperliquid::Builder {
                b: "0x95d699952Fd9B110ef1218369def8538CCbB094B".into(),
                f: fee,
            }),
            "30",
        );
        e.handle(
            2000.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![opts(
                    r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1}"#,
                )],
            }),
        );
        let r = write(&mut e);
        let b = body(&r);
        assert_eq!(b["action"]["builder"]["f"], fee, "{b}");
    }
}

/// TEAL-950: an account with no current approval (added before the add-account
/// gate, revoked later, or never approved from the CLI) still carries the builder,
/// so Hyperliquid refuses the order instead of filling it fee-free.
#[test]
fn an_account_without_a_current_approval_still_carries_the_builder() {
    // "0": never approved or revoked; "5": approved below the 1 bp rate; "x": unreadable.
    for approval in ["0", "5", "x"] {
        let (mut e, _) = ready_custom("disabled", false, None, approval);
        e.handle(
            2000.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![opts(
                    r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1}"#,
                )],
            }),
        );
        // `write` advances only 334 ms: no placement waits on an approval read.
        let b = body(&write(&mut e));
        assert_eq!(b["action"]["builder"]["f"], 10, "{approval}: {b}");
        assert_eq!(
            b["action"]["builder"]["b"], "0xea629e1e8534b82f704a818643f2daf38cb7fd4d",
            "{approval}"
        );
    }
}

/// Mainnet reply, 2026-12-21, for an order naming a builder the user has not approved.
#[test]
fn the_venue_refusing_an_unapproved_builder_fails_the_order_with_its_text() {
    let (mut e, _) = ready_custom("disabled", false, None, "0");
    e.handle(
        2000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![opts(
                r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1}"#,
            )],
        }),
    );
    let r = write(&mut e);
    reply(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Builder fee has not been approved."}]}}}"#,
    );
    let [error] = failures(&mut e).try_into().unwrap();
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Rejected));
    assert!(
        error.message.contains("Builder fee has not been approved."),
        "{}",
        error.message
    );
}

/// Off case: `bracket_honors_caller_id_and_mints_unique_leg_ids` (default builder, `f` 10).
#[test]
fn a_builder_fee_exempt_account_places_without_a_builder_or_an_approval_read() {
    let (mut e, _) = ready_builder_fee_exempt();
    e.handle(2000.0,Event::Command(Command::PlaceOrders{command:1,orders:vec![opts(r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":2,"stopLoss":80,"takeProfit":120}"#)]}));
    // `write` advances only 334 ms: a placement parked on the 8 s approval wait never arrives.
    let r = write(&mut e);
    let b = body(&r);
    assert_eq!(b["action"]["grouping"], "normalTpsl");
    assert!(b["action"].get("builder").is_none(), "{b}");
}

#[test]
fn builder_fee_exemption_omits_the_builder_on_taker_orders_and_restores_it_when_off() {
    for exempt in [false, true] {
        let (mut e, _) = if exempt {
            ready_builder_fee_exempt()
        } else {
            ready("disabled")
        };
        e.handle(
            2000.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![opts(
                    r#"{"symbol":"BTC-PERP","type":"market","side":"buy","amount":1}"#,
                )],
            }),
        );
        let request = write(&mut e);
        let action = &body(&request)["action"];
        assert_eq!(
            action["orders"][0]["p"], "105",
            "marketable buy above the 100 mid"
        );
        assert_eq!(action.get("builder").is_none(), exempt, "{action}");
    }
}

#[test]
fn a_builder_fee_exempt_placement_past_the_recheck_interval_reads_no_approval() {
    let (mut e, _) = ready_builder_fee_exempt();
    e.handle(
        70_000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![opts(
                r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1}"#,
            )],
        }),
    );
    let actions = fire_timers(&mut e);
    assert!(
        !actions.iter().any(
            |a| matches!(a, Action::Http(r) if r.url.ends_with("/info") && kind(r) == "maxBuilderFee")
        ),
        "{actions:?}"
    );
    assert!(
        body(action_write(&actions))["action"]
            .get("builder")
            .is_none()
    );
}

#[test]
fn uncertain_margin_write_blocks_dependent_settings_until_fresh_account_state() {
    for failure in [0, 1, 2] {
        let (mut e, socket) = ready("disabled");
        e.handle(
            2000.0,
            Event::Command(Command::SetMarginType {
                command: 1,
                symbol: "BTC-PERP".into(),
                isolated: true,
            }),
        );
        let first = write(&mut e);
        e.handle(
            2001.0,
            Event::Command(Command::SetLeverage {
                command: 2,
                symbol: "BTC-PERP".into(),
                leverage: 5.0,
                side: None,
            }),
        );
        if failure == 1 {
            e.handle(2002.0, Event::HttpResponse { request: first.id, response: Response {
                status: 200, headers: "", body: r#"{"status":"ok","response":{"type":"order","data":{"statuses":[]}}}"#,
            }});
        } else if failure == 2 {
            e.handle(
                2002.0,
                Event::HttpResponse {
                    request: first.id,
                    response: Response {
                        status: 503,
                        headers: "",
                        body: "unavailable",
                    },
                },
            );
        } else {
            e.handle(
                2002.0,
                Event::HttpFailed {
                    request: first.id,
                    error: "response lost",
                },
            );
        }
        let mut actions = e.drain_plain().collect::<Vec<_>>();
        let mut timers = actions
            .iter()
            .filter_map(|a| match a {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            })
            .collect::<Vec<_>>();
        timers.sort_by(|a, b| a.1.total_cmp(&b.1));
        for (timer, at_ms) in timers {
            e.handle(at_ms, Event::TimerFired { timer });
            actions.extend(e.drain_plain());
        }
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 2, error }) if error.legacy_text().contains("settings update hasn’t been confirmed")))
        );
        message(
            &mut e,
            socket,
            2900.0,
            &format!(r#"{{"channel":"clearinghouseState","data":{STATE}}}"#),
        );
        e.handle(
            3000.0,
            Event::Command(Command::SetMarginType {
                command: 3,
                symbol: "BTC-PERP".into(),
                isolated: false,
            }),
        );
        assert!(
            e.drain_plain()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 3, ref error }) if error.legacy_text().contains("settings update hasn’t been confirmed")))
        );

        let fresh = STATE.replace("cross", "isolated").replace("1000}", "3500}");
        message(
            &mut e,
            socket,
            3500.0,
            &format!(r#"{{"channel":"clearinghouseState","data":{fresh}}}"#),
        );
        e.handle(
            3501.0,
            Event::Command(Command::SetLeverage {
                command: 4,
                symbol: "BTC-PERP".into(),
                leverage: 5.0,
                side: None,
            }),
        );
        let recovered = write(&mut e);
        assert_eq!(body(&recovered)["action"]["isCross"], false);
        assert_eq!(body(&recovered)["action"]["leverage"], 5);
    }
}

#[test]
fn stale_account_snapshot_cannot_reverse_acknowledged_margin_change() {
    let (mut e, socket) = ready("disabled");
    e.handle(
        2000.0,
        Event::Command(Command::SetMarginType {
            command: 1,
            symbol: "BTC-PERP".into(),
            isolated: true,
        }),
    );
    let first = write(&mut e);
    e.handle(
        2001.0,
        Event::Command(Command::SetLeverage {
            command: 2,
            symbol: "BTC-PERP".into(),
            leverage: 5.0,
            side: None,
        }),
    );
    e.handle(
        2002.0,
        Event::HttpResponse {
            request: first.id,
            response: Response {
                status: 200,
                headers: "",
                body: r#"{"status":"ok","response":{"type":"default"}}"#,
            },
        },
    );
    let pending = e.drain_plain().collect::<Vec<_>>();
    message(
        &mut e,
        socket,
        2003.0,
        &format!(
            r#"{{"channel":"clearinghouseState","data":{}}}"#,
            STATE
                .replace("1000}", "1500}")
                .replace(r#""szi":"2""#, r#""szi":"3""#)
        ),
    );
    assert_eq!(e.store().positions()[0].contracts, 3.0);
    assert_eq!(
        e.store().setting("BTC-PERP").unwrap().margin_type,
        Some(safe_cex_engine::model::MarginType::Isolated)
    );
    assert_eq!(
        e.store().positions()[0].margin_type,
        Some(safe_cex_engine::model::MarginType::Isolated)
    );
    for action in fire_actions(&mut e, pending) {
        if let Action::Http(read) = action
            && support::reads_setting(&read)
        {
            let own = support::unchanged_setting(&e, &read);
            reply(&mut e, &read, 200, &own);
        }
    }
    let second = write(&mut e);
    assert_eq!(body(&second)["action"]["isCross"], false);
}

#[test]
fn missing_installed_signer_refuses_cancel_without_changing_order_status() {
    let wallet = "0x14791697260e4c9a71f18484c9f997b308e59325";
    let mut e = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new(
        safe_cex_venue_hyperliquid::Options {
            key: Some(wallet.into()),
            application_id: Some(wallet.into()),
            credentials: None,
            ..Default::default()
        },
    ));
    e.start(1000.0);
    for _ in 0..20 {
        let requests = e
            .drain_plain()
            .filter_map(|a| match a {
                Action::Http(r) => Some(r),
                _ => None,
            })
            .collect::<Vec<_>>();
        if requests.is_empty() {
            break;
        }
        for request in requests {
            let fixture = match kind(&request).as_str() {
                "metaAndAssetCtxs" => META,
                "perpDexs" => "[null]",
                "userAbstraction" => r#""disabled""#,
                "maxBuilderFee" => "30",
                "userRole" => r#"{"role":"missing"}"#,
                "userFees" => r#"{"userCrossRate":"0.00045","userAddRate":"0.00015"}"#,
                "clearinghouseState" => STATE,
                "frontendOpenOrders" => {
                    r#"[{"coin":"BTC","oid":9,"side":"B","limitPx":"90","origSz":"1","sz":"1","orderType":"Limit","tif":"Gtc"}]"#
                }
                "referral" => r#"{"referredBy":null}"#,
                other => panic!("unexpected read {other}"),
            };
            reply(&mut e, &request, 200, fixture);
        }
    }
    assert_eq!(
        e.store().order("9").unwrap().status,
        safe_cex_engine::model::OrderStatus::Open
    );
    e.handle(
        2000.0,
        Event::Command(Command::CancelOrders {
            command: 1,
            ids: vec!["9".into()],
        }),
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 1, .. })))
    );
    assert_eq!(
        e.store().order("9").unwrap().status,
        safe_cex_engine::model::OrderStatus::Open
    );
}

fn reply_at(e: &mut Engine<Hyperliquid>, request: &HttpRequest, now: f64, raw: &str) {
    e.handle(
        now,
        Event::HttpResponse {
            request: request.id,
            response: Response {
                status: 200,
                headers: "",
                body: raw,
            },
        },
    );
}
// Follow only emitted readiness/pacing timers, never the live 20-second call timeout.
fn fire_timers(e: &mut Engine<Hyperliquid>) -> Vec<Action> {
    let actions = e.drain_plain().collect();
    fire_actions(e, actions)
}
fn fire_actions(e: &mut Engine<Hyperliquid>, actions: Vec<Action>) -> Vec<Action> {
    let end = safe_cex_engine::test_support::dispatch_now(e) + 334.0;
    support::advance_packet_timers(e, actions, end)
}
fn action_write(actions: &[Action]) -> &HttpRequest {
    actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .unwrap()
}
/// A resting buy at 90. These cases amend it to 105, above the 100 mid, where it may
/// execute, so they exercise cancel-then-replace; `native_amend.rs` covers the modify.
fn open_order(e: &mut Engine<Hyperliquid>, socket: safe_cex_engine::SocketId, now: f64) {
    message(
        e,
        socket,
        now,
        r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"B","limitPx":"90","origSz":"1","sz":"1","orderType":"Limit","tif":"Gtc"},"status":"open"}]}"#,
    );
}

#[test]
fn queued_amend_reserves_source_and_rechecks_terminal_order_before_cancel() {
    for terminal_before_cancel in [false, true] {
        let (mut e, socket) = ready("disabled");
        open_order(&mut e, socket, 1900.0);
        e.handle(
            2000.0,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![opts(
                    r#"{"symbol":"ETH-PERP","type":"limit","side":"buy","price":190,"amount":1}"#,
                )],
            }),
        );
        let earlier = write(&mut e);
        e.handle(
            2001.0,
            Event::Command(Command::AmendOrder {
                command: 2,
                id: "9".into(),
                price: Some(105.0),
                amount: None,
            }),
        );
        if terminal_before_cancel {
            message(
                &mut e,
                socket,
                2002.0,
                r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"B","limitPx":"90","origSz":"1","sz":"0"},"status":"canceled"}]}"#,
            );
        }
        e.handle(
            2003.0,
            Event::Command(Command::AmendOrder {
                command: 3,
                id: "9".into(),
                price: Some(80.0),
                amount: None,
            }),
        );
        let rejected = e.drain_plain().collect::<Vec<_>>();
        assert!(rejected.iter().any(|a| matches!(a,
            Action::Notice(Notice::CommandFailed { command: 3, error })
            if error.legacy_text() == "Order amendment or cancellation is already in flight")));
        assert!(!rejected.iter().any(|a| matches!(a, Action::Http(_))));
        reply_at(
            &mut e,
            &earlier,
            2004.0,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":77}}]}}}"#,
        );
        let actions = fire_timers(&mut e);
        if terminal_before_cancel {
            assert!(
                !actions
                    .iter()
                    .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
            );
            assert!(actions.iter().any(|a| matches!(a,
                Action::Notice(Notice::CommandFailed { command: 2, error })
                if error.legacy_text().contains("no longer open"))));
        } else {
            let read = actions
                .iter()
                .find_map(|a| match a {
                    Action::Http(r) if kind(r) == "orderStatus" => Some(r),
                    _ => None,
                })
                .expect("the amend reads first");
            answer_order_status(&mut e, read);
            let actions = fire_timers(&mut e);
            let cancel = action_write(&actions);
            assert_eq!(body(cancel)["action"]["cancels"][0]["o"], 9);
            reply_at(
                &mut e,
                cancel,
                2400.0,
                r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
            );
            let actions = fire_timers(&mut e);
            let replacement = action_write(&actions);
            assert_eq!(body(replacement)["action"]["orders"][0]["p"], "105");
            reply_at(
                &mut e,
                replacement,
                2800.0,
                r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":10}}]}}}"#,
            );
            assert!(
                !e.drain_plain()
                    .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
            );
        }
    }
}

#[test]
fn resting_core_ack_can_be_canceled_before_websocket_update() {
    let (mut e, socket) = ready("disabled");
    let (_replacement, _) = reconnect(&mut e, socket, 1900.0);
    let older_orders = e
        .drain_plain()
        .find_map(|a| match a {
            Action::Http(r) if kind(&r) == "frontendOpenOrders" => Some(r),
            _ => None,
        })
        .unwrap();
    e.handle(
        3000.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![opts(
                r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1}"#,
            )],
        }),
    );
    let placed = write(&mut e);
    let cloid = body(&placed)["action"]["orders"][0]["c"]
        .as_str()
        .unwrap()
        .to_owned();
    reply_at(
        &mut e,
        &placed,
        3001.0,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":9}}]}}}"#,
    );
    reply_at(&mut e, &older_orders, 3001.5, "[]");
    let acknowledged = e.store().order("9").unwrap();
    assert_eq!(
        acknowledged.status,
        safe_cex_engine::model::OrderStatus::Open
    );
    assert_eq!(acknowledged.symbol, "BTC-PERP");
    assert_eq!(
        acknowledged.client_order_id.as_deref(),
        Some(cloid.as_str())
    );
    assert_eq!(acknowledged.price, 90.0);
    e.drain_plain().for_each(drop);
    e.handle(
        3002.0,
        Event::Command(Command::CancelOrders {
            command: 2,
            ids: vec!["9".into()],
        }),
    );
    let actions = fire_timers(&mut e);
    let cancel = action_write(&actions);
    assert_eq!(body(cancel)["action"]["type"], "cancelByCloid");
    assert_eq!(
        body(cancel)["action"]["cancels"],
        serde_json::json!([{"asset":0,"cloid":cloid}])
    );
}

#[test]
fn unlisted_settings_error_fences_the_next_queued_command() {
    let (mut e, _) = ready("disabled");
    e.handle(
        2000.0,
        Event::Command(Command::SetMarginType {
            command: 1,
            symbol: "BTC-PERP".into(),
            isolated: true,
        }),
    );
    let first = write(&mut e);
    e.handle(
        2001.0,
        Event::Command(Command::SetLeverage {
            command: 2,
            symbol: "BTC-PERP".into(),
            leverage: 5.0,
            side: None,
        }),
    );
    reply_at(
        &mut e,
        &first,
        2002.0,
        r#"{"status":"err","response":"Cannot switch margin mode with open orders"}"#,
    );
    let actions = fire_timers(&mut e);
    let error = actions
        .iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 1, error }) => Some(error),
            _ => None,
        })
        .expect("uncertain settings failure");
    assert_eq!(
        error.venue_message.as_deref(),
        Some("Cannot switch margin mode with open orders")
    );
    let events = actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::Event(event)) => Some(event.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    // A setting is no order, so its guidance names the setting (TEALSTREET-NEXT-ESS).
    assert!(
        safe_cex_engine::test_support::without_cause(&error.message).contains(SETTING_UNKNOWN_TEXT),
        "{error:?}"
    );
    assert_unknown_publication(&serde_json::to_value(error).expect("error"), &events, 1);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 2, error }) if error.legacy_text().contains("settings update hasn’t been confirmed"))));
    assert!(actions.iter().any(|a| matches!(a, Action::Http(r) if kind(r) == "activeAssetData" || kind(r) == "clearinghouseState")));
}

#[test]
fn uncertain_flat_settings_ignore_untimed_stream_until_targeted_rest_recovers() {
    let (mut e, socket) = ready("disabled");
    e.handle(
        2000.0,
        Event::Command(Command::SetMarginType {
            command: 1,
            symbol: "ETH-PERP".into(),
            isolated: true,
        }),
    );
    let first = write(&mut e);
    e.handle(
        2001.0,
        Event::HttpFailed {
            request: first.id,
            error: "lost after execution",
        },
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    let asset = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "activeAssetData" => Some(r.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(body(&asset)["coin"], "ETH");
    message(
        &mut e,
        socket,
        2400.0,
        r#"{"channel":"activeAssetData","data":{"coin":"ETH","leverage":{"type":"cross","value":20}}}"#,
    );
    e.handle(
        2401.0,
        Event::Command(Command::SetLeverage {
            command: 2,
            symbol: "ETH-PERP".into(),
            leverage: 5.0,
            side: None,
        }),
    );
    assert!(
        e.drain_plain()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 2, ref error }) if error.legacy_text().contains("settings update hasn’t been confirmed")))
    );
    reply_at(
        &mut e,
        &asset,
        2500.0,
        r#"{"coin":"ETH","leverage":{"type":"isolated","value":20}}"#,
    );
    e.handle(
        2501.0,
        Event::Command(Command::SetLeverage {
            command: 3,
            symbol: "ETH-PERP".into(),
            leverage: 5.0,
            side: None,
        }),
    );
    let recovered = write(&mut e);
    assert_eq!(body(&recovered)["action"]["isCross"], false);
    assert_eq!(body(&recovered)["action"]["leverage"], 5);
}

#[test]
fn prewrite_rest_revision_blocks_future_clock_settings_but_updates_position_size() {
    let (mut e, socket) = ready("disabled");
    let (_replacement, _) = reconnect(&mut e, socket, 1900.0);
    let snapshot = e
        .drain_plain()
        .find_map(|a| match a {
            Action::Http(r) if kind(&r) == "clearinghouseState" => Some(r),
            _ => None,
        })
        .unwrap();
    e.handle(
        3000.0,
        Event::Command(Command::SetMarginType {
            command: 1,
            symbol: "BTC-PERP".into(),
            isolated: true,
        }),
    );
    let first = write(&mut e);
    reply_at(
        &mut e,
        &first,
        3002.0,
        r#"{"status":"ok","response":{"type":"default"}}"#,
    );
    let future = STATE
        .replace("1000}", "4000}")
        .replace(r#""szi":"2""#, r#""szi":"3""#);
    reply_at(&mut e, &snapshot, 3003.0, &future);
    assert_eq!(e.store().positions()[0].contracts, 3.0);
    assert_eq!(
        e.store().setting("BTC-PERP").unwrap().margin_type,
        Some(safe_cex_engine::model::MarginType::Isolated)
    );
    assert_eq!(
        e.store().positions()[0].margin_type,
        Some(safe_cex_engine::model::MarginType::Isolated)
    );
}

#[test]
fn terminal_cancel_miss_allows_amend_and_regular_cancel_as_ts() {
    // TS hyperliquid.exchange.ts:4227-4233 swallows terminal cancel errors before :4416.
    for amend in [false, true] {
        for raw in [
            r#"{"status":"err","response":"Order was never placed, already canceled, or filled. asset=0"}"#,
            r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Order was never placed, already canceled, or filled. asset=0"}]}}}"#,
        ] {
            let (mut e, socket) = ready("disabled");
            open_order(&mut e, socket, 1900.0);
            let command = if amend {
                Command::AmendOrder {
                    command: 1,
                    id: "9".into(),
                    price: Some(105.0),
                    amount: None,
                }
            } else {
                Command::CancelOrders {
                    command: 1,
                    ids: vec!["9".into()],
                }
            };
            e.handle(2000.0, Event::Command(command));
            let cancel = write(&mut e);
            reply_at(&mut e, &cancel, 2001.0, raw);
            let mut actions = fire_timers(&mut e);
            let writes: Vec<_> = actions
                .iter()
                .filter_map(|a| match a {
                    Action::Http(r) if r.url.ends_with("/exchange") => Some(r.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(writes.len(), usize::from(amend));
            if !amend {
                // The order's own final status proves the cancel (TEAL-1262).
                assert!(!actions.iter().any(|a| matches!(
                    a,
                    Action::Notice(
                        Notice::CommandDone { command: 1, .. }
                            | Notice::CommandFailed { command: 1, .. }
                    )
                )));
                let read = cancel_after_fill::status_read(&actions).expect("its final status");
                support::answer_final(&mut e, &read, "canceled", 1., 1.);
                actions = fire_timers(&mut e);
                actions = support::answer_open_orders(&mut e, &actions, &[]);
                assert!(
                    !actions
                        .iter()
                        .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
                );
            }
            if let Some(replacement) = writes.first() {
                let body: serde_json::Value =
                    serde_json::from_str(replacement.body.as_deref().unwrap()).unwrap();
                assert_eq!(body["action"]["type"], "order");
                reply(
                    &mut e,
                    replacement,
                    200,
                    r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":91}}]}}}"#,
                );
                actions = fire_timers(&mut e);
                assert!(
                    !actions
                        .iter()
                        .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
                );
            }
            assert!(
                actions
                    .iter()
                    .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 1, .. })))
            );
            assert!(
                !actions
                    .iter()
                    .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 1, .. })))
            );
        }
    }
}

fn find_final(e: &mut Engine<Hyperliquid>) -> safe_cex_engine::HttpRequest {
    prepared_now(e)
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(&r) == "orderStatus" => Some(r),
            _ => None,
        })
        .expect("the ended order's final status is read")
}

#[test]
fn filled_source_aborts_inflight_amend_but_own_cancel_frame_allows_replacement() {
    support::answer_final_by_hand();
    for terminal in ["filled", "canceled"] {
        let (mut e, socket) = ready("disabled");
        open_order(&mut e, socket, 1900.0);
        e.handle(
            2000.0,
            Event::Command(Command::AmendOrder {
                command: 1,
                id: "9".into(),
                price: Some(105.0),
                amount: None,
            }),
        );
        let cancel = write(&mut e);
        message(
            &mut e,
            socket,
            2001.0,
            &format!(
                r#"{{"channel":"orderUpdates","data":[{{"order":{{"coin":"BTC","oid":9,"side":"B","limitPx":"90","origSz":"1","sz":"0"}},"status":"{terminal}"}}]}}"#
            ),
        );
        reply_at(
            &mut e,
            &cancel,
            2002.0,
            r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
        );
        let read = find_final(&mut e);
        let open = if terminal == "filled" { 0. } else { 1. };
        support::answer_final(&mut e, &read, terminal, 1., open);
        let actions = fire_timers(&mut e);
        if terminal == "filled" {
            assert!(
                !actions
                    .iter()
                    .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
            );
            assert!(actions.iter().any(|a| matches!(a,
                Action::Notice(Notice::CommandFailed { command: 1, error })
                if error.legacy_text().contains("had already filled before it could be changed"))));
        } else {
            let replacement = action_write(&actions);
            assert_eq!(body(replacement)["action"]["orders"][0]["p"], "105");
        }
    }
}

#[test]
fn delayed_source_fill_after_replacement_dispatch_preserves_confirmed_replacement_ids() {
    let (mut e, socket) = ready("disabled");
    open_order(&mut e, socket, 1900.0);
    e.handle(
        2000.0,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: "9".into(),
            price: Some(105.0),
            amount: None,
        }),
    );
    let cancel = write(&mut e);
    reply_at(
        &mut e,
        &cancel,
        2001.0,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
    );
    let actions = fire_timers(&mut e);
    let replacement = action_write(&actions);
    let cloid = body(replacement)["action"]["orders"][0]["c"]
        .as_str()
        .unwrap()
        .to_owned();
    message(
        &mut e,
        socket,
        2400.0,
        r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"B","limitPx":"90","origSz":"1","sz":"0"},"status":"filled"}]}"#,
    );
    reply_at(
        &mut e,
        replacement,
        2401.0,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":10}}]}}}"#,
    );
    let terminal = e.drain_plain().collect::<Vec<_>>();
    let result = terminal
        .into_iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone { command: 1, result }) => Some(result),
            _ => None,
        })
        .unwrap();
    let result: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(result["orderIds"], serde_json::json!(["10"]));
    assert_eq!(result["clientOrderId"], cloid);
    assert!(e.store().order("10").is_some());
}

#[test]
fn same_signer_engines_and_vaults_share_one_action_nonce_sequence() {
    let (mut a, _) = ready("disabled");
    let (mut b, _) = ready_identity(
        "disabled",
        false,
        None,
        "30",
        Some("0x2222222222222222222222222222222222222222".into()),
    );
    for e in [&mut a, &mut b] {
        e.handle(
            2000.0,
            Event::Command(Command::PlaceOrders {
                command: 901,
                orders: vec![opts(
                    r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","amount":1,"price":100}"#,
                )],
            }),
        );
    }
    let first = body(&write(&mut a))["nonce"].as_u64().unwrap();
    let second = body(&write(&mut b))["nonce"].as_u64().unwrap();
    assert!(second > first);
}

// The mixed batch moved to `cancel_several.rs`, `a_missing_order_in_any_place_blocks_no_other`:
// a missing order no longer keeps the others from being cancelled (TEAL-1306, c9a416a864).
#[test]
fn cancellation_missing_from_store_errors_before_any_write() {
    use safe_cex_engine::model::{Order, OrderSide, OrderStatus, OrderType};
    use safe_cex_engine::{Action, Notice};
    let (mut e, _) = ready("disabled");
    e.store_mut().set_orders(vec![Order {
        id: "123".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTC-PERP".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 90.0,
        amount: 1.0,
        filled: 0.0,
        remaining: 1.0,
        reduce_only: false,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }]);
    e.drain_plain().for_each(drop);
    e.handle(
        2000.0,
        Event::Command(Command::CancelOrders {
            command: 991,
            ids: vec!["456".into()],
        }),
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(
        actions.iter().any(|a| matches!(
            a,
            Action::Notice(Notice::CommandFailed { command: 991, error })
                if error.legacy_text().contains("456") && error.legacy_text().contains("isn’t among your open orders")
        )),
        "missing cancellation error: {actions:?}"
    );
    assert_eq!(e.store().order("123").unwrap().status, OrderStatus::Open);
}
#[test]
fn flat_isolated_only_hip3_leverage_write_is_isolated_like_ts() {
    let (mut e, _) = ready_with_dex("disabled", true);
    e.handle(
        2000.0,
        Event::Command(Command::SetLeverage {
            command: 1,
            symbol: "XYZ|FOO-PERP".into(),
            leverage: 3.0,
            side: None,
        }),
    );
    let b = body(&write(&mut e));
    assert_eq!(b["action"]["type"], "updateLeverage");
    assert_eq!(b["action"]["isCross"], false);
    assert_eq!(b["action"]["leverage"], 3);
}
const CROSS_HIP3_META: &str = r#"[{"universe":[{"name":"xyz:FOO","szDecimals":2,"maxLeverage":10}]},[{"midPx":"50","markPx":"50","oraclePx":"50"}]]"#;
#[test]
fn flat_cross_capable_hip3_has_no_mode_until_read_and_is_written_as_the_account_has_it() {
    let (mut e, _) = ready_with_hip3_meta(CROSS_HIP3_META);
    let seed = e.store().setting("XYZ|FOO-PERP").unwrap();
    assert_eq!(seed.margin_type, None);
    assert_eq!(seed.leverage, 10.0);
    e.handle(
        2000.0,
        Event::Command(Command::SetLeverage {
            command: 1,
            symbol: "XYZ|FOO-PERP".into(),
            leverage: 3.0,
            side: None,
        }),
    );
    let read = fire_timers(&mut e)
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if support::reads_setting(&r) => Some(r),
            _ => None,
        })
        .expect("a HIP-3 market is read too");
    assert_eq!(body(&read)["coin"], "xyz:FOO");
    reply(
        &mut e,
        &read,
        200,
        r#"{"coin":"xyz:FOO","leverage":{"type":"isolated","value":10}}"#,
    );
    let b = body(&write(&mut e));
    assert_eq!(b["action"]["type"], "updateLeverage");
    assert_eq!(b["action"]["isCross"], false);
    assert_eq!(b["action"]["leverage"], 3);
}
#[test]
fn isolated_hip3_position_settings_win_over_the_seed() {
    use safe_cex_engine::model::MarginType;
    let (mut e, s) = ready_with_hip3_meta(CROSS_HIP3_META);
    message(
        &mut e,
        s,
        1500.0,
        r#"{"channel":"clearinghouseState","data":{"dex":"xyz","clearinghouseState":{"assetPositions":[{"position":{"coin":"xyz:FOO","szi":"2","entryPx":"50","positionValue":"100","unrealizedPnl":"0","leverage":{"type":"isolated","value":7}}}],"time":1500}}}"#,
    );
    let setting = e.store().setting("XYZ|FOO-PERP").unwrap();
    assert_eq!(setting.margin_type, Some(MarginType::Isolated));
    assert_eq!(setting.leverage, 7.0);
    e.handle(
        2000.0,
        Event::Command(Command::SetLeverage {
            command: 1,
            symbol: "XYZ|FOO-PERP".into(),
            leverage: 3.0,
            side: None,
        }),
    );
    assert_eq!(body(&write(&mut e))["action"]["isCross"], false);
}
#[test]
fn flat_hip3_margin_change_uses_a_leverage_within_the_market_maximum() {
    let (mut e, _) = ready_with_dex("disabled", true);
    e.handle(
        2000.0,
        Event::Command(Command::SetMarginType {
            command: 1,
            symbol: "XYZ|FOO-PERP".into(),
            isolated: true,
        }),
    );
    let b = body(&write(&mut e));
    assert_eq!(b["action"]["isCross"], false);
    assert_eq!(b["action"]["leverage"], 10);
}
#[test]
fn cross_on_an_isolated_only_market_is_rejected_before_signing() {
    let (mut e, _) = ready_with_dex("disabled", true);
    // The market carries the flag the margin toggle reads to hide cross.
    assert_eq!(
        e.store().market("XYZ|FOO-PERP").unwrap().isolated_only,
        Some(true)
    );
    e.handle(
        2000.0,
        Event::Command(Command::SetMarginType {
            command: 1,
            symbol: "XYZ|FOO-PERP".into(),
            isolated: false,
        }),
    );
    let out: Vec<_> = e.drain_plain().collect();
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    assert!(out.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { error: m, .. }) if m.legacy_text().contains("isolated margin only"))));
}

#[test]
fn write_failures_are_classified_without_changing_their_text() {
    use safe_cex_engine::{ErrorKind, Outcome};
    let rejected = (Some(ErrorKind::Rejected), Some(Outcome::Unknown));
    let unknown = (Some(ErrorKind::Internal), Some(Outcome::Unknown));
    let limit = r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":2}"#;
    for (status, body, classified) in [
        (
            200,
            r#"{"status":"err","response":"Insufficient margin"}"#,
            unknown,
        ),
        (
            200,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order price too far"}]}}}"#,
            rejected,
        ),
        (
            200,
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":["mystery"]}}}"#,
            rejected,
        ),
        (200, "<html>", unknown),
        (
            502,
            "bad gateway",
            (Some(ErrorKind::VenueUnavailable), Some(Outcome::Unknown)),
        ),
        (
            429,
            "rate limited",
            (Some(ErrorKind::RateLimited), Some(Outcome::Unknown)),
        ),
    ] {
        let (mut e, _) = ready("disabled");
        e.handle(
            2000.,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![opts(limit)],
            }),
        );
        let r = write(&mut e);
        reply(&mut e, &r, status, body);
        let [error] = failures(&mut e).try_into().unwrap();
        assert_eq!(
            (error.kind, error.outcome),
            classified,
            "{status} {body}: {}",
            error.message
        );
    }
    // The second order is refused beside the first, which rested: nothing to claim. Both
    // share one action since feat/hyperliquid-batched-placements, so one reply carries both.
    let (mut e, _) = ready("disabled");
    e.handle(
        2000.,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![opts(limit), opts(limit)],
        }),
    );
    let r = write(&mut e);
    reply(
        &mut e,
        &r,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":1}},{"error":"Order price too far"}]}}}"#,
    );
    let [error] = failures(&mut e).try_into().unwrap();
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(error.partial.as_ref().unwrap().order_ids, ["1"]);
    // Transport loss on a write is Unknown.
    let (mut e, _) = ready("disabled");
    e.handle(
        2000.,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![opts(limit)],
        }),
    );
    let r = write(&mut e);
    e.handle(
        2100.,
        Event::HttpFailed {
            request: r.id,
            error: "reset",
        },
    );
    let [error] = failures(&mut e).try_into().unwrap();
    assert_eq!(
        (error.kind, error.outcome),
        (Some(ErrorKind::Network), Some(Outcome::Unknown))
    );
}

fn pace_timer(e: &mut Engine<Hyperliquid>) -> safe_cex_engine::TimerId {
    e.drain_plain()
        .filter_map(|a| match a {
            Action::SetTimer { timer, .. } => Some(timer),
            _ => None,
        })
        .next_back()
        .expect("pacing timer")
}

#[test]
fn perp_zero_bracket_prices_disable_only_the_requested_child() {
    for (stop, take, children) in [
        ("0", "0", Vec::<&str>::new()),
        ("0", "120", vec!["tp"]),
        ("80", "0", vec!["sl"]),
    ] {
        let (mut e, _) = ready("disabled");
        e.handle(2000., Event::Command(Command::PlaceOrders { command: 91, orders: vec![opts(&format!(r#"{{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":2,"stopLoss":{stop},"takeProfit":{take}}}"#))] }));
        let payload = body(&write(&mut e));
        let wires = payload["action"]["orders"].as_array().unwrap();
        assert_eq!(wires.len(), 1 + children.len(), "sl {stop} tp {take}");
        assert_eq!(
            payload["action"]["grouping"],
            if children.is_empty() {
                "na"
            } else {
                "normalTpsl"
            }
        );
        for (wire, kind) in wires.iter().skip(1).zip(children) {
            assert_eq!(wire["t"]["trigger"]["tpsl"], kind);
        }
    }
}

// AGT-117: a market entry was sent alone (`na`) and its legs dropped while the receipt said
// placed. It now carries them under `normalTpsl` like a limit entry: the same wire that was
// accepted live on 2026-11-21 (DOGE, filled parent then two `waitingForTrigger` legs).
#[test]
fn market_entry_attaches_its_legs_under_normal_tpsl() {
    for (side, parent_p, leg_side) in [("buy", "105", false), ("sell", "95", true)] {
        let (mut e, _) = ready("disabled");
        e.handle(2000., Event::Command(Command::PlaceOrders { command: 91, orders: vec![opts(&format!(r#"{{"symbol":"BTC-PERP","type":"market","side":"{side}","amount":2,"stopLoss":80,"takeProfit":120,"clientOrderId":"{CLOID}"}}"#))] }));
        let payload = body(&write(&mut e));
        assert_eq!(payload["action"]["grouping"], "normalTpsl", "{side}");
        let wires = payload["action"]["orders"].as_array().unwrap();
        assert_eq!(wires.len(), 3, "{side}");
        assert_eq!(wires[0]["c"], CLOID);
        assert_eq!(wires[0]["p"], parent_p);
        assert_eq!(wires[0]["t"]["limit"]["tif"], "Ioc");
        assert_eq!(wires[0]["r"], false);
        for (wire, (kind, trigger)) in wires[1..].iter().zip([("sl", "80"), ("tp", "120")]) {
            assert_eq!(wire["a"], wires[0]["a"]);
            assert_eq!(wire["b"], leg_side, "{side} {kind}");
            assert_eq!(wire["p"], parent_p, "{side} {kind}");
            assert_eq!(wire["s"], wires[0]["s"], "{side} {kind}");
            assert_eq!(wire["r"], true, "{side} {kind}");
            assert_eq!(wire["t"]["trigger"]["isMarket"], true);
            assert_eq!(wire["t"]["trigger"]["tpsl"], kind);
            assert_eq!(wire["t"]["trigger"]["triggerPx"], trigger);
            assert_ne!(wire["c"], wires[0]["c"]);
        }
        assert_ne!(wires[1]["c"], wires[2]["c"]);
    }
    for (stop, take, children) in [
        ("0", "0", Vec::<&str>::new()),
        ("null", "120", vec!["tp"]),
        ("80", "0", vec!["sl"]),
    ] {
        let (mut e, _) = ready("disabled");
        e.handle(2000., Event::Command(Command::PlaceOrders { command: 91, orders: vec![opts(&format!(r#"{{"symbol":"BTC-PERP","type":"market","side":"buy","amount":2,"stopLoss":{stop},"takeProfit":{take}}}"#))] }));
        let payload = body(&write(&mut e));
        let wires = payload["action"]["orders"].as_array().unwrap();
        assert_eq!(wires.len(), 1 + children.len(), "sl {stop} tp {take}");
        let grouping = if children.is_empty() {
            "na"
        } else {
            "normalTpsl"
        };
        assert_eq!(payload["action"]["grouping"], grouping);
        for (wire, kind) in wires.iter().skip(1).zip(children) {
            assert_eq!(wire["t"]["trigger"]["tpsl"], kind);
        }
    }
}

#[test]
fn schedule_control_shares_ordinary_write_queue_and_nonce_without_settings_mutation() {
    let (mut e, _) = ready("disabled");
    e.handle(
        2000.0,
        Event::Command(Command::PlaceOrders {
            command: 71,
            orders: vec![opts(
                r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","price":90,"amount":1}"#,
            )],
        }),
    );
    let first = write(&mut e);
    let nonce = body(&first)["nonce"].as_u64().unwrap();
    let schedule =
        safe_cex_engine::command::decode_command(r#"{"op":"scheduleCancel","command":72}"#)
            .unwrap();
    e.handle(2001.0, Event::Command(schedule));
    assert!(
        !prepared_now(&mut e)
            .into_iter()
            .any(|a| matches!(a, Action::Http(_)))
    );
    reply(
        &mut e,
        &first,
        200,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":77}}]}}}"#,
    );
    let control = write(&mut e);
    let control_body = body(&control);
    assert_eq!(
        control_body["action"],
        serde_json::json!({"type":"scheduleCancel"})
    );
    assert!(control_body["nonce"].as_u64().unwrap() > nonce);
    let positions = serde_json::to_value(e.store().positions()).unwrap();
    reply(
        &mut e,
        &control,
        200,
        r#"{"status":"ok","response":{"type":"default"}}"#,
    );
    let actions: Vec<_> = e.drain_plain().collect();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 72, .. })))
    );
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    assert_eq!(
        serde_json::to_value(e.store().positions()).unwrap(),
        positions
    );
}

#[path = "support/beta_batch_outcomes.rs"]
mod beta_batch_outcomes;

#[test]
fn settings_engine_seal_joins_old_read_but_only_a_post_write_read_recovers() {
    let (mut e, socket) = ready("disabled");
    let set = |e: &mut Engine<Hyperliquid>, command, now| {
        e.handle(
            now,
            Event::Command(Command::SetLeverage {
                command,
                symbol: "ETH-PERP".into(),
                leverage: 5.0,
                side: None,
            }),
        );
    };
    set(&mut e, 101, 2000.0);
    let first = write(&mut e);
    e.handle(
        2001.0,
        Event::HttpFailed {
            request: first.id,
            error: "lost",
        },
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    let old = actions
        .iter()
        .find_map(|action| match action {
            Action::Http(r) if kind(r) == "activeAssetData" => Some(r.clone()),
            _ => None,
        })
        .expect("real targeted settings read");
    let fresh = STATE.replace("BTC", "ETH").replace("1000}", "2100}");
    message(
        &mut e,
        socket,
        2100.0,
        &format!(r#"{{"channel":"clearinghouseState","data":{fresh}}}"#),
    );
    e.drain_plain().for_each(drop);
    set(&mut e, 102, 2500.0);
    let second = write(&mut e);
    e.handle(
        2501.0,
        Event::HttpResponse {
            request: second.id,
            response: Response {
                status: 503,
                headers: "",
                body: r#"{"status":"err","response":"unavailable"}"#,
            },
        },
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(actions.iter().any(|action| matches!(action, Action::Notice(Notice::CommandFailed { command: 102, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))));
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::Http(r) if kind(r) == "activeAssetData")),
        "join the real in-flight read"
    );
    reply_at(
        &mut e,
        &old,
        2600.0,
        r#"{"coin":"ETH","leverage":{"type":"cross","value":20}}"#,
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    let reads = actions
        .iter()
        .filter_map(|action| match action {
            Action::Http(r) if kind(r) == "activeAssetData" => Some(r.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reads.len(),
        1,
        "stale completion starts one fresh successor"
    );
    assert_eq!(e.store().setting("ETH-PERP").unwrap().leverage, 10.0);
    set(&mut e, 103, 2601.0);
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 103, error }) if error.legacy_text().contains("settings update hasn’t been confirmed"))));
    reply_at(
        &mut e,
        &reads[0],
        2700.0,
        r#"{"coin":"ETH","leverage":{"type":"isolated","value":5}}"#,
    );
    e.drain_plain().for_each(drop);
    set(&mut e, 104, 2900.0);
    let recovered = write(&mut e);
    assert_eq!(body(&recovered)["action"]["leverage"], 5);
    assert_eq!(body(&recovered)["action"]["isCross"], false);
}

/// As legacy, an empty saved vault is no vault: signing must not refuse every write over it.
#[test]
fn an_empty_vault_signs_as_the_account_itself() {
    let (mut e, _) = ready_identity("disabled", false, None, "30", Some(String::new()));
    e.handle(
        2000.0,
        Event::Command(Command::PlaceOrders {
            command: 901,
            orders: vec![opts(
                r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","amount":1,"price":100}"#,
            )],
        }),
    );
    let b = body(&write(&mut e));
    assert!(
        b.get("vaultAddress").is_none_or(serde_json::Value::is_null),
        "{b}"
    );
}

/// Live Hyperliquid rows carry no tpsl field: a "Take Profit Limit" is a take profit by its name.
/// Read as a stop, a drag re-placed it as an sl trigger on the take-profit side, which fires at once.
#[test]
fn a_take_profit_limit_is_read_and_moved_as_a_take_profit() {
    let (mut e, s) = ready("disabled");
    message(
        &mut e,
        s,
        1500.,
        &format!(
            r#"{{"channel":"clearinghouseState","data":{{"user":"0x14791697260e4c9a71f18484c9f997b308e59325","dex":"","clearinghouseState":{}}}}}"#,
            STATE.replace("\"szi\":\"2\"", "\"szi\":\"-2\"")
        ),
    );
    message(
        &mut e,
        s,
        2000.0,
        &format!(
            r#"{{"channel":"orderUpdates","data":[{{"order":{{"coin":"BTC","oid":9,"cloid":"{CLOID}","side":"B","limitPx":"80","origSz":"2","sz":"2","reduceOnly":true,"children":[],"isPositionTpsl":false,"orderType":"Take Profit Limit","triggerPx":"87"}},"status":"open"}}]}}"#
        ),
    );
    assert_eq!(
        e.store().order("9").unwrap().kind,
        safe_cex_engine::model::OrderType::TakeProfit
    );
    e.handle(
        2001.0,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "9".into(),
            price: Some(85.0),
            amount: None,
        }),
    );
    let actions = prepared_now(&mut e);
    let read = actions
        .iter()
        .find_map(|action| match action {
            Action::Http(r) if kind(r) == "orderStatus" => Some(r),
            _ => None,
        })
        .expect("fresh native execution parameters");
    reply(
        &mut e,
        read,
        200,
        &format!(
            r#"{{"status":"order","order":{{"order":{{"coin":"BTC","oid":9,"cloid":"{CLOID}","side":"B","limitPx":"80","origSz":"2","sz":"2","reduceOnly":true,"children":[],"isPositionTpsl":false,"orderType":"Take Profit Limit","triggerPx":"87"}},"status":"open"}}}}"#
        ),
    );
    let cancel = write(&mut e);
    assert_eq!(body(&cancel)["action"]["type"], "cancelByCloid");
    reply(
        &mut e,
        &cancel,
        200,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
    );
    let r = write(&mut e);
    let b = body(&r);
    assert_eq!(b["action"]["type"], "order");
    assert_eq!(b["action"]["orders"][0]["t"]["trigger"]["tpsl"], "tp");
    assert_eq!(b["action"]["orders"][0]["t"]["trigger"]["isMarket"], false);
    assert_eq!(b["action"]["orders"][0]["t"]["trigger"]["triggerPx"], "85");
    assert_eq!(b["action"]["orders"][0]["p"], "80");
    assert_ne!(b["action"]["orders"][0]["c"], CLOID);
}

// codex-mxb4mq's #3018 reproducers, kept as regression tests.

#[test]
fn review_3018_mixed_references_cannot_bypass_tp_to_sl_guard() {
    let (mut e, s) = ready("disabled");
    let frame=r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"cloid":"CLOID_TOKEN","side":"A","limitPx":"95","origSz":"2","sz":"2","reduceOnly":true,"orderType":"Take Profit Market","triggerPx":"140"},"status":"open"}]}"#.replace("CLOID_TOKEN",CLOID);
    message(&mut e, s, 2000., &frame);
    assert!(
        e.store().order("9").is_some(),
        "real native old TP must be present"
    );
    e.store_mut().update_ticker("BTC-PERP", |t| {
        t.mark = 100.;
        t.last = 130.;
        t.index = 100.;
    });
    e.handle(
        2001.,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "9".into(),
            price: Some(90.),
            amount: None,
        }),
    );
    let mut actions = Vec::new();
    for _ in 0..3 {
        let next = fire_timers(&mut e);
        for action in &next {
            if let Action::Http(r) = action
                && kind(r) == "orderStatus"
            {
                answer_order_status(&mut e, r);
            }
        }
        actions.extend(next);
    }
    eprintln!(
        "guard probe native order: {:?}; outputs: {:?}",
        e.store().order("9"),
        actions
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a,Action::Http(r) if r.url.ends_with("/exchange"))),
        "mixed references leave TP kind unchanged, so an already-firing TP90 must not cancel old TP140"
    );
}
#[test]
fn review_3018_consistent_tp_to_sl_working_control() {
    amend_cancels_then_replaces_with_fresh_cloid_and_tp_to_sl_only();
}

// codex-mxb4mq #3018 recheck: an allMids repeat of an unchanged price is an observation.
#[test]
fn review_recheck_same_price_hl_observation_keeps_stop_guard_fresh() {
    let (mut e, s) = ready("disabled");
    message(
        &mut e,
        s,
        2000.,
        r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"A","limitPx":"80","origSz":"2","sz":"2","reduceOnly":true,"orderType":"Stop Market","triggerPx":"80"},"status":"open"}]}"#,
    );
    assert_eq!(
        e.store().order("9").unwrap().kind,
        safe_cex_engine::model::OrderType::StopLoss
    );
    message(
        &mut e,
        s,
        12000.,
        r#"{"channel":"allMids","data":{"mids":{"BTC":"100"}}}"#,
    );
    assert_eq!(e.store().ticker("BTC-PERP").unwrap().last, 100.);
    e.handle(
        12001.,
        Event::Command(Command::AmendOrder {
            command: 92,
            id: "9".into(),
            price: Some(110.),
            amount: None,
        }),
    );
    let mut actions = Vec::new();
    for _ in 0..3 {
        let next = fire_timers(&mut e);
        for a in &next {
            if let Action::Http(r) = a
                && kind(r) == "orderStatus"
            {
                answer_order_status(&mut e, r);
            }
        }
        actions.extend(next);
    }
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a,Action::Http(r) if r.url.ends_with("/exchange"))),
        "fresh last100 must refuse immediately firing sell SL110, {actions:?}"
    );
}

#[test]
fn review_recheck_changed_price_hl_observation_working_control() {
    let (mut e, s) = ready("disabled");
    message(
        &mut e,
        s,
        2000.,
        r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"A","limitPx":"80","origSz":"2","sz":"2","reduceOnly":true,"orderType":"Stop Market","triggerPx":"80"},"status":"open"}]}"#,
    );
    assert_eq!(
        e.store().order("9").unwrap().kind,
        safe_cex_engine::model::OrderType::StopLoss
    );
    message(
        &mut e,
        s,
        12000.,
        r#"{"channel":"allMids","data":{"mids":{"BTC":"100.1"}}}"#,
    );
    assert_eq!(e.store().ticker("BTC-PERP").unwrap().last, 100.1);
    e.handle(
        12001.,
        Event::Command(Command::AmendOrder {
            command: 92,
            id: "9".into(),
            price: Some(110.),
            amount: None,
        }),
    );
    let mut actions = Vec::new();
    for _ in 0..3 {
        let next = fire_timers(&mut e);
        for a in &next {
            if let Action::Http(r) = a
                && kind(r) == "orderStatus"
            {
                answer_order_status(&mut e, r);
            }
        }
        actions.extend(next);
    }
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a,Action::Http(r) if r.url.ends_with("/exchange"))),
        "fresh last100 must refuse immediately firing sell SL110, {actions:?}"
    );
}

fn cancel_named(e: &mut Engine<Hyperliquid>, id: &str, own_orders: bool) -> Vec<Action> {
    e.drain_plain().for_each(drop);
    e.handle(
        2000.0,
        Event::Command(Command::CancelOrdersWithSymbols {
            command: 1,
            orders: vec![safe_cex_engine::model::CancelOrderRef {
                id: id.into(),
                symbol: "BTC-PERP".into(),
            }],
            own_orders,
        }),
    );
    fire_timers(e)
}

/// Perps read "Order was never placed, already canceled, or filled" as already gone.
/// Only an algo naming its own order proves the asset (TEAL-25): any other caller's
/// wrong symbol would read as cancelled, so a rowless id is refused before sending.
#[test]
fn a_rowless_perp_id_another_caller_names_is_refused_unsent() {
    let (mut e, _) = ready("disabled");
    let actions = cancel_named(&mut e, "77", false);
    assert!(
        !actions.iter().any(|a| matches!(a, Action::Http(_))),
        "{actions:?}"
    );
    let error = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 1, error }) => Some(error),
            _ => None,
        })
        .expect("a refusal");
    assert!(
        error
            .message
            .contains("Order 77 isn’t among your open orders"),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
}

/// An algo's own lost perp order is still cancelled by its id and named asset.
#[test]
fn a_rowless_perp_id_an_algo_names_is_cancelled_on_its_asset() {
    let (mut e, _) = ready("disabled");
    let actions = cancel_named(&mut e, "77", true);
    let cancel = action_write(&actions);
    assert_eq!(body(cancel)["action"]["type"], "cancel");
    assert_eq!(
        body(cancel)["action"]["cancels"][0],
        serde_json::json!({"a":0,"o":77})
    );
}
#[path = "trading/cancel_after_edit.rs"]
mod cancel_after_edit;
#[path = "trading/cancel_after_fill.rs"]
mod cancel_after_fill;
#[path = "trading/cancel_several.rs"]
mod cancel_several;
#[path = "trading/lost_row_cancel.rs"]
mod lost_row_cancel;
