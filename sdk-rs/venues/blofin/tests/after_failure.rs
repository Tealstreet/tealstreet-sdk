// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[allow(dead_code)]
mod support;

use safe_cex_engine::write_plan::ElementResult;
use safe_cex_engine::{Action, Command, Event, Method, Outcome};
use serde_json::{Value, json};
use support::*;

const ENGINE_UNKNOWN_TEXT: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";

const TS: &str = "packages/safe-cex/src/__tests__/reference/blofin/blofin.exchange.ts";

fn setup(maximum: u32) -> Harness {
    let mut instrument: Value = serde_json::from_str(INSTRUMENT).unwrap();
    instrument["data"][0]["maxLimitSize"] = json!(maximum.to_string());
    instrument["data"][0]["minSize"] = json!("1");
    instrument["data"][0]["lotSize"] = json!("1");
    let mut h = Harness::with_instruments(&instrument.to_string());
    h.open_private();
    h.seed();
    h.requests.clear();
    h
}

fn place(h: &mut Harness, orders: Value) {
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: serde_json::from_value(orders).unwrap(),
        }),
    );
    h.collect();
}

fn normal(amount: u32) -> Value {
    json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":amount,"price":60000})
}

fn pause(h: &mut Harness, millis: u32) {
    let at = h.now + f64::from(millis);
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == at => Some(*timer),
            _ => None,
        })
        .expect("legacy continuation must schedule the remaining write");
    h.handle(at, Event::TimerFired { timer });
    h.collect();
}

fn writes(h: &Harness) -> Vec<&str> {
    h.requests
        .iter()
        .filter(|(method, _)| *method == Method::Post)
        .map(|(_, url)| url.rsplit('/').next().unwrap())
        .collect()
}

fn refused_first_batch(h: &mut Harness, message: Option<Value>) {
    let request = h.take("batch-orders");
    let payload: Vec<Value> = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(payload.len(), 20);
    let mut rows: Vec<_> = payload.iter().enumerate().map(|(i, row)| {
        json!({"orderId":(100+i).to_string(),"clientOrderId":row["clientOrderId"],"code":"0"})
    }).collect();
    rows[19]["orderId"] = json!("0");
    rows[19]["code"] = json!("102014");
    if let Some(message) = message {
        rows[19]["msg"] = message;
    }
    h.respond(request, &json!({"code":"0","data":rows}).to_string());
}

#[test]
fn native_lots_continue_after_a_refused_row_without_a_failure_message() {
    // TS:2232-2257 ignores row.code; :2140-2141 adds no metadata admission gate.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: blofin | native-lot-metadata admission
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: blofin | trading.rs:830 max-qty-splitting
    for msg in [
        None,
        Some(Value::Null),
        Some(json!(" success ")),
        Some(json!("ORDER PLACED")),
    ] {
        let mut h = setup(1);
        place(&mut h, json!([normal(21)]));
        refused_first_batch(&mut h, msg);
        pause(&mut h, 350);
        let request = h.take("batch-orders");
        let payload: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(payload.as_array().unwrap().len(), 1, "{TS}:2240");
        assert_eq!(payload[0]["size"], "1");
        h.respond(
            request,
            r#"{"code":"1","data":[{"code":"102014","msg":"tail refused"}]}"#,
        );
        let elements = h.failures.last().unwrap().elements.as_ref().unwrap();
        assert_eq!(elements.len(), 21);
        assert!(
            matches!(&elements[19].result, safe_cex_engine::write_plan::ElementResult::NotSent {error:Some(error)} if error.outcome == Some(Outcome::Rejected))
        );
        assert_eq!(writes(&h), ["batch-orders", "batch-orders"]);
    }
}

#[test]
fn grouped_batches_continue_after_a_refused_row() {
    // TS:2240-2257 dispatches the next chunk after a code-only row refusal.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: blofin | trading.rs:890 grouped-batch-chunking
    let mut h = setup(5);
    place(&mut h, json!(vec![normal(1); 21]));
    refused_first_batch(&mut h, None);
    pause(&mut h, 350);
    assert_eq!(writes(&h), ["batch-orders", "batch-orders"]);
    let request = h.take("batch-orders");
    let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(body.as_array().unwrap().len(), 1);
}

#[test]
fn ordinary_batches_stop_on_a_failure_message_even_with_accepted_native_ids() {
    // TS:2253-2257 throws on a supplied non-success message, including empty text.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: blofin | trading.rs:890 grouped-batch-chunking
    for msg in ["denied", ""] {
        let mut h = setup(1);
        place(&mut h, json!([normal(21)]));
        let request = h.take("batch-orders");
        let rows: Vec<_> = (100..120)
            .map(|id| json!({"orderId":id.to_string(),"code":"0","msg":msg}))
            .collect();
        h.respond_batch(request, &json!({"code":"0","data":rows}).to_string());
        assert!(!h.failures.is_empty(), "{TS}:2254");
        assert_eq!(writes(&h), ["batch-orders"]);
        let elements = h.failures.last().unwrap().elements.as_ref().unwrap();
        assert!(matches!(
            elements[0].result,
            safe_cex_engine::write_plan::ElementResult::Placed { .. }
        ));
        assert!(matches!(
            elements[20].result,
            safe_cex_engine::write_plan::ElementResult::NotSent { error: None }
        ));
    }
}

#[test]
fn protective_children_continue_after_a_row_refusal_but_stop_on_envelope_failure() {
    // TS:2295-2315 checks only the envelope between TP/SL children.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: blofin | trading.rs:890 grouped-batch-chunking
    for envelope in ["0", "1"] {
        let mut h = setup(5);
        place(
            &mut h,
            json!([
                {"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":1,"price":55000},
                {"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":1,"price":65000}
            ]),
        );
        h.reply(
            "order-tpsl",
            &json!({"code":envelope,"data":[{"code":"102014","msg":"refused"}]}).to_string(),
        );
        if envelope == "0" {
            pause(&mut h, 350);
            assert_eq!(writes(&h), ["order-tpsl", "order-tpsl"]);
            // The refused child still fails the command once the rest are sent (TEAL-954).
            let request = h.take("order-tpsl");
            h.accept_tpsl(request, "92");
            let [error] = h.failures.as_slice() else {
                panic!("expected one terminal failure: {:?}", h.failures);
            };
            assert!(error.message.contains("refused"), "{}", error.message);
        } else {
            assert_eq!(writes(&h), ["order-tpsl"]);
            assert!(!h.failures.is_empty());
        }
    }
}

#[test]
fn duplicate_whole_position_stop_does_not_hide_an_accepted_child() {
    use safe_cex_engine::write_plan::ElementResult;

    let mut h = setup(5);
    place(
        &mut h,
        json!([
            {"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":1,"price":55000},
            {"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":54000}
        ]),
    );
    let request = h.take("order-tpsl");
    h.accept_tpsl(request, "100");
    pause(&mut h, 350);
    h.reply(
        "order-tpsl",
        r#"{"code":"102114","msg":"TP/SL orders for the entire position are already set.","data":null}"#,
    );

    let [error] = h.failures.as_slice() else {
        panic!("expected one terminal failure: {:?}", h.failures);
    };
    assert_eq!(error.partial.as_ref().unwrap().order_ids, ["100"]);
    let elements = error.elements.as_deref().unwrap();
    assert_eq!(elements.len(), 2);
    assert!(matches!(
        &elements[0].result,
        ElementResult::Placed { order_ids } if order_ids == &["100"]
    ));
    assert!(matches!(
        &elements[1].result,
        ElementResult::NotSent { error: Some(error) } if error.venue_code.as_deref() == Some("102114")
    ));
    assert_ne!(error.outcome, Some(Outcome::NotSent));
}

#[test]
fn contradictory_duplicate_stop_acknowledges_only_the_confirmed_child() {
    let mut h = setup(5);
    place(
        &mut h,
        json!([
            {"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":1,"price":55000},
            {"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":54000}
        ]),
    );
    let request = h.take("order-tpsl");
    h.accept_tpsl(request, "100");
    pause(&mut h, 350);
    h.reply(
        "order-tpsl",
        r#"{"code":"102114","data":{"tpslId":"123","code":"0"}}"#,
    );
    assert_unknown_halt(&mut h, &["order-tpsl", "order-tpsl"], 1, &["100".into()]);

    h.handle(
        h.now,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["123".into()],
        }),
    );
    h.collect();
    assert_eq!(writes(&h), ["order-tpsl", "order-tpsl"]);
    assert_eq!(h.failures.last().unwrap().outcome, Some(Outcome::NotSent));
}

/// A plain limit's price move and resize are native amend-order edits, so the
/// normal cancel-replacement is reached through a partly filled entry's attached
/// stop, whose native cancel target is the entry itself.
fn entry_with_stop() -> Harness {
    let mut h = Harness::new();
    h.open_private();
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"balance":"1000","available":"1000","frozen":"0"}]}"#,
    );
    h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"4","filledSize":"1","price":"60000","slTriggerPrice":"55000","state":"partially_filled"}]}"#);
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    h.requests.clear();
    h.e.store_mut().update_ticker("BTCUSDT", |ticker| {
        ticker.mark = 60000.0;
        ticker.last = 60000.0;
        ticker.index = 60000.0;
    });
    h
}

fn amend(h: &mut Harness, id: &str, price: Option<f64>, amount: Option<f64>) {
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: id.into(),
            price,
            amount,
        }),
    );
    h.collect();
}

#[test]
fn normal_cancel_replacement_continues_after_an_ignored_row_refusal() {
    // TS:1355-1361/2445-2464: successful envelope ignores row failures before placeOrder.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: blofin | trading.rs:1449 cancel-replace ordinary/protective
    for envelope in ["0", "1"] {
        let mut h = entry_with_stop();
        amend(&mut h, "12__stop_loss", Some(54000.0), None);
        h.reply(
            "cancel-batch-orders",
            &json!({"code":envelope,"data":[{"orderId":"12","code":"102014","msg":"refused"}]})
                .to_string(),
        );
        if envelope == "0" {
            pause(&mut h, 350);
            h.reply("order-detail", r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"partially_canceled","filledSize":"1"}}"#);
            assert_eq!(writes(&h), ["cancel-batch-orders", "batch-orders"]);
        } else {
            assert_eq!(writes(&h), ["cancel-batch-orders"]);
            assert!(!h.failures.is_empty());
        }
    }
}

fn seed_siblings(h: &mut Harness) {
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"index","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"}]}"#);
}

#[test]
fn sibling_put_back_is_skipped_after_a_refused_cancel_row() {
    // TEAL-892: TS:1410-1436/2488-2510 still reaches preserveOrder after a refused row under
    // envelope 0, duplicating the stop that still rests. The put-back is skipped instead.
    for envelope in ["0", "1"] {
        let mut h = setup(5);
        seed_siblings(&mut h);
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec!["91__take_profit".into()],
            }),
        );
        h.collect();
        // Existing Rust amend fast path falls back to TS's cancel/preserve sequence.
        h.reply(
            "amend-tpsl",
            r#"{"code":"102014","msg":"refused","data":null}"#,
        );
        h.reply(
            "cancel-tpsl",
            &json!({"code":envelope,"data":[{"tpslId":"91","code":"102014","msg":"refused"}]})
                .to_string(),
        );
        assert_eq!(writes(&h), ["amend-tpsl", "cancel-tpsl"]);
        assert_eq!(h.failures.len(), 1);
    }
}

#[test]
fn refused_cancel_row_skips_only_its_own_put_back() {
    // TEAL-892: a refused cancel-tpsl row leaves that TP/SL order resting, so putting its
    // kept leg back would duplicate protection. A confirmed row's kept leg still goes back.
    use safe_cex_engine::write_plan::ElementResult;
    let mut h = setup(5);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[
        {"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"},
        {"instId":"BTC-USDT","tpslId":"92","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"66000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"56000","slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"}
    ]}"#);
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["91__take_profit".into(), "92__take_profit".into()],
        }),
    );
    h.collect();
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"91","code":"102014","msg":"refused"},{"tpslId":"92","code":"0","msg":"success"}]}"#,
    );
    pause(&mut h, 1000);
    let request = h.take("order-tpsl");
    let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["slTriggerPrice"], "56000");
    h.accept_tpsl(request, "300");
    assert_eq!(writes(&h), ["cancel-tpsl", "order-tpsl"]);
    let error = h.failures.last().expect("the refused cancel is reported");
    assert!(error.message.contains("still open"), "{}", error.message);
    let elements = error.elements.as_ref().unwrap();
    assert!(
        elements
            .iter()
            .any(|row| matches!(row.result, ElementResult::NotSent { .. })),
        "{elements:?}"
    );
}

#[test]
fn a_skipped_put_back_is_named_unsent_when_a_later_chunk_is_refused() {
    // TEAL-892: the dropped put-back never left, so the account must not say BloFin refused it.
    let mut h = setup(5);
    let rows: Vec<_> = (100..111).map(|id| {
        json!({"instId":"BTC-USDT","tpslId":id.to_string(),"side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"})
    }).collect();
    h.ws(&json!({"arg":{"channel":"orders-algo"},"data":rows}).to_string());
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: (100..111).map(|id| format!("{id}__take_profit")).collect(),
        }),
    );
    h.collect();
    let rows: Vec<_> = (100..110)
        .map(|id| json!({"tpslId":id.to_string(),"code":if id == 100 {"102014"} else {"0"},"msg":"refused"}))
        .collect();
    h.reply("cancel-tpsl", &json!({"code":"0","data":rows}).to_string());
    for id in 0..9 {
        pause(&mut h, if id == 0 { 1000 } else { 350 });
        let request = h.take("order-tpsl");
        h.accept_tpsl(request, 300 + id);
    }
    pause(&mut h, 350);
    h.reply(
        "cancel-tpsl",
        r#"{"code":"1","data":[{"tpslId":"110","code":"102014","msg":"refused"}]}"#,
    );
    let message = &h.failures.last().unwrap().message;
    assert!(
        message.contains("were not placed again: BloFin didn’t cancel TP/SL order 100"),
        "{message}"
    );
    assert!(!message.contains("BloFin refused the orders"), "{message}");
}

#[test]
fn a_skipped_put_back_keeps_an_earlier_chunks_refusal_in_the_message() {
    // TEAL-892: the ending gives every refusal's reason, not only the skipped put-back's.
    let mut h = setup(5);
    let rows: Vec<_> = (100..111).map(|id| {
        let mut row = json!({"instId":"BTC-USDT","tpslId":id.to_string(),"side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","state":"live"});
        if id == 110 {
            row["slTriggerPrice"] = json!("55000");
            row["slOrderPrice"] = json!("-1");
            row["slTriggerPriceType"] = json!("mark");
        }
        row
    }).collect();
    h.ws(&json!({"arg":{"channel":"orders-algo"},"data":rows}).to_string());
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: (100..111).map(|id| format!("{id}__take_profit")).collect(),
        }),
    );
    h.collect();
    let rows: Vec<_> = (100..110)
        .map(|id| json!({"tpslId":id.to_string(),"code":if id == 100 {"102014"} else {"0"},"msg":"first reason"}))
        .collect();
    h.reply("cancel-tpsl", &json!({"code":"0","data":rows}).to_string());
    pause(&mut h, 1000);
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"110","code":"102014","msg":"second reason"}]}"#,
    );
    assert_eq!(writes(&h), ["cancel-tpsl", "cancel-tpsl"]);
    assert_eq!(h.failures.len(), 1);
    let message = &h.failures[0].message;
    assert!(message.contains("first reason"), "{message}");
    assert!(
        message.contains("BloFin didn’t cancel TP/SL order 110 (second reason)"),
        "{message}"
    );
}

#[test]
fn a_skipped_put_back_ends_cleanly_after_an_oversized_accepted_id() {
    // TEAL-892: an accepted id over the engine's field budget leaves the last call unsealable.
    let mut h = setup(5);
    let rows: Vec<_> = [91, 92].into_iter().map(|id| {
        json!({"instId":"BTC-USDT","tpslId":id.to_string(),"side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"})
    }).collect();
    h.ws(&json!({"arg":{"channel":"orders-algo"},"data":rows}).to_string());
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["91__take_profit".into(), "92__take_profit".into()],
        }),
    );
    h.collect();
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"91","code":"102014","msg":"refused"},{"tpslId":"92","code":"0","msg":"success"}]}"#,
    );
    pause(&mut h, 1000);
    let request = h.take("order-tpsl");
    h.accept_tpsl(request, "3".repeat(1025));
    assert_eq!(writes(&h), ["cancel-tpsl", "order-tpsl"]);
    assert_eq!(h.failures.len(), 1);
}

#[test]
fn a_put_back_still_goes_when_the_read_back_shows_its_leg_gone() {
    // TEAL-892: the amend landed but BloFin no longer lists the stop, so a refused cancel does
    // not prove it rests. As on master the stop goes back: a duplicate beats no stop.
    for listed in [
        json!([]),
        json!([{"tpslId":"91","tpTriggerPrice":"65000","slTriggerPrice":""}]),
    ] {
        let mut h = setup(5);
        seed_siblings(&mut h);
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec!["91__take_profit".into()],
            }),
        );
        h.collect();
        h.reply(
            "amend-tpsl",
            r#"{"code":"0","msg":"success","data":{"tpslId":"91","code":"0"}}"#,
        );
        h.reply(
            "orders-tpsl-pending",
            &json!({"code":"0","data":listed}).to_string(),
        );
        h.reply(
            "cancel-tpsl",
            r#"{"code":"0","data":[{"tpslId":"91","code":"102014","msg":"refused"}]}"#,
        );
        pause(&mut h, 1000);
        let request = h.take("order-tpsl");
        let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["slTriggerPrice"], "55000");
        h.accept_tpsl(request, "300");
        assert_eq!(writes(&h), ["amend-tpsl", "cancel-tpsl", "order-tpsl"]);
        assert!(h.failures.is_empty(), "{:?}", h.failures);
    }
}

#[test]
fn a_contradictory_cancel_reply_never_says_the_order_is_still_open() {
    // TEAL-892: a reply that misses a row proves nothing, so its refused row does not either.
    let mut h = setup(5);
    let rows: Vec<_> = [91, 92].into_iter().map(|id| {
        json!({"instId":"BTC-USDT","tpslId":id.to_string(),"side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"})
    }).collect();
    h.ws(&json!({"arg":{"channel":"orders-algo"},"data":rows}).to_string());
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["91__take_profit".into(), "92__take_profit".into()],
        }),
    );
    h.collect();
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"91","code":"102014","msg":"refused"}]}"#,
    );
    assert_eq!(writes(&h), ["cancel-tpsl"]);
    assert_eq!(h.failures.len(), 1);
    let error = &h.failures[0];
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    let told = format!("{} {:?}", error.message, error.elements);
    assert!(!told.contains("still open"), "{told}");
    // TEAL-994: nor does the refused row's own entry read as a definite refusal.
    let mut cancels = error.elements.as_ref().unwrap().iter().take(2);
    assert!(
        cancels.all(|row| matches!(row.result, ElementResult::Unknown { .. })),
        "{told}"
    );
    assert!(!error.message.contains("rejected"), "{told}");
    // The put-back of each order's other leg is named as what it is, not as "the orders".
    assert!(
        error
            .message
            .contains("The other TP/SL orders for BTCUSDT were not placed again"),
        "{told}"
    );
}

fn seed_trigger(h: &mut Harness, reference: &str) {
    h.ws(&json!({"arg":{"channel":"orders-algo"},"data":[{
        "instId":"BTC-USDT","algoId":"500","orderType":"trigger","side":"buy",
        "marginMode":"cross","positionSide":"net","size":"4","orderPrice":"-1",
        "triggerPrice":"61000","triggerPriceType":"last","state":"live",
        "attachAlgoOrders":[{"slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":reference}]
    }]}).to_string());
    h.e.store_mut().update_ticker("BTCUSDT", |ticker| {
        ticker.mark = 60000.0;
        ticker.last = 60000.0;
        ticker.index = 60000.0;
    });
}

#[test]
fn opening_trigger_and_normalized_nested_protection_stop_after_failed_cancel() {
    // TS:1292-1297/2513-2554: normalization doesn't bypass a failed trigger cancellation.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: blofin | nested-trigger-reference refusal
    for reference in ["mark", "unknown"] {
        let mut h = setup(5);
        seed_trigger(&mut h, reference);
        amend(&mut h, "500", Some(62000.0), None);
        h.reply(
            "cancel-algo",
            r#"{"code":"0","data":{"algoId":"500","code":"102014","msg":"refused"}}"#,
        );
        assert_eq!(writes(&h), ["cancel-algo"]);
        assert!(!h.failures.is_empty());
    }
}

#[test]
fn opening_trigger_refuses_invalid_shape_before_cancel() {
    // TS:1271-1297/1971-1997 formats a valid trigger before cancelling the original.
    let mut h = setup(5);
    seed_trigger(&mut h, "mark");
    h.requests.clear();
    amend(&mut h, "500", Some(62000.0), Some(0.0));
    assert!(h.requests.is_empty(), "{TS}:1994");
    assert_eq!(h.failures.last().unwrap().outcome, Some(Outcome::NotSent));
}

#[test]
fn normal_and_protective_cancel_chunks_continue_after_ignored_row_refusals() {
    // TS:2436-2466/2478-2510 continues later cancellation chunks under envelope 0.
    // KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: blofin | trading.rs:1449 cancel-replace ordinary/protective
    for protective in [false, true] {
        let mut h = setup(5);
        let count = if protective { 11 } else { 21 };
        let rows: Vec<_> = (100..100 + count).map(|id| {
            if protective {
                json!({"instId":"BTC-USDT","tpslId":id.to_string(),"side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slOrderPrice":"-1","state":"live"})
            } else {
                json!({"instId":"BTC-USDT","orderCategory":"normal","orderId":id.to_string(),"orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"1","filledSize":"0","price":"60000","state":"live"})
            }
        }).collect();
        h.ws(
            &json!({"arg":{"channel":if protective {"orders-algo"} else {"orders"}},"data":rows})
                .to_string(),
        );
        let ids = (100..100 + count)
            .map(|id| {
                if protective {
                    format!("{id}__stop_loss")
                } else {
                    id.to_string()
                }
            })
            .collect();
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders { command: 7, ids }),
        );
        h.collect();
        let endpoint = if protective {
            "cancel-tpsl"
        } else {
            "cancel-batch-orders"
        };
        let request = h.take(endpoint);
        let payload: Vec<Value> = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(payload.len(), count - 1);
        let key = if protective { "tpslId" } else { "orderId" };
        let rows: Vec<_> = payload.iter().enumerate().map(|(i, row)| {
            json!({key:row[key],"code":if i==0 {"102014"} else {"0"},"msg":"refused"})
        }).collect();
        h.respond(request, &json!({"code":"0","data":rows}).to_string());
        pause(&mut h, if protective { 1000 } else { 350 });
        assert_eq!(writes(&h), [endpoint, endpoint]);
        let request = h.take(endpoint);
        let tail: Vec<Value> = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0][key], (99 + count).to_string());
    }
}

fn assert_unknown_halt(h: &mut Harness, expected_writes: &[&str], index: usize, placed: &[String]) {
    use safe_cex_engine::write_plan::ElementResult;
    assert_eq!(writes(h), expected_writes);
    assert_eq!(h.failures.len(), 1);
    let error = &h.failures[0];
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(
        error
            .partial
            .as_ref()
            .map_or(&[][..], |p| p.order_ids.as_slice()),
        placed
    );
    let rows = error
        .elements
        .as_ref()
        .expect("journal survives terminal projection");
    let ElementResult::Unknown { error: unknown } = &rows[index].result else {
        panic!("unknown physical write is not reported: {:?}", rows[index]);
    };
    if !placed.is_empty() {
        for (row, id) in rows[..index].iter().zip(placed) {
            assert!(matches!(&row.result, ElementResult::Placed { order_ids }
                if order_ids.as_slice() == std::slice::from_ref(id)));
        }
    }
    assert!(
        rows[index + 1..]
            .iter()
            .all(|row| matches!(row.result, ElementResult::NotSent { error: None }))
    );
    let guidance = ENGINE_UNKNOWN_TEXT;
    // The composed message keeps one action, last, and no ".;" join (#3726).
    let message_ok = error.message.contains("couldn’t confirm this change")
        && error.message.matches("Check your open orders").count() == 1
        && !error.message.contains(".;")
        && !error.message.to_ascii_lowercase().contains("reject")
        && !error.message.to_ascii_lowercase().contains("refused")
        && unknown.message.contains(guidance);
    let telemetry = h.actions.iter().filter(|action| matches!(action,
        Action::Notice(safe_cex_engine::Notice::Event(event))
        if event.code == safe_cex_engine::log::code::CHILD_LEG_FAILED
            && event.message.contains(guidance)
            && event.fields.iter().any(|(key, value)| *key == "outcome" && value.as_str() == Some("unknown"))
    )).count();
    assert!(
        message_ok && telemetry == 1,
        "standard message={message_ok}, telemetry={telemetry}, error={error:?}"
    );
    // Codex #3870: every journal-derived Unknown terminal reports exactly one outcome event.
    let outcome_events = h.actions.iter().filter(|action| matches!(action,
        Action::Notice(safe_cex_engine::Notice::Event(event)) if event.code == "order.outcome_unknown"
    )).count();
    assert_eq!(
        outcome_events, 1,
        "order.outcome_unknown events: {:?}",
        h.actions
    );
    let mut timers: Vec<_> = h
        .actions
        .iter()
        .filter_map(|action| match action {
            Action::SetTimer { timer, at_ms } if *at_ms > h.now && *at_ms <= h.now + 1000.0 => {
                Some((*timer, *at_ms))
            }
            _ => None,
        })
        .collect();
    timers.sort_by(|a, b| a.1.total_cmp(&b.1));
    for (timer, at) in timers {
        h.handle(at, Event::TimerFired { timer });
        h.collect();
    }
    assert_eq!(
        writes(h),
        expected_writes,
        "no delayed continuation or retry"
    );
    assert_eq!(h.failures.len(), 1, "one terminal only");
}

fn unknown_normal_batch(h: &mut Harness, code: &str, message: Option<Value>) {
    let request = h.take("batch-orders");
    let mut rows: Vec<_> = (0..20).map(|i| {
        json!({"orderId":if i==19 {"0".into()} else {(100+i).to_string()},"code":if i==19 {code} else {"0"}})
    }).collect();
    if let Some(message) = message {
        rows[19]["msg"] = message;
    }
    h.respond_batch(request, &json!({"code":"0","data":rows}).to_string());
}

#[test]
fn native_lots_stop_after_an_unknown_row() {
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/blofin/blofin.exchange.ts:2232-2257.
    for (code, message) in [
        ("103013", None),
        ("103013", Some(Value::Null)),
        ("103013", Some(json!("success"))),
        ("429", None),
        ("999999", None),
    ] {
        let mut h = setup(1);
        place(&mut h, json!([normal(21)]));
        unknown_normal_batch(&mut h, code, message);
        assert_unknown_halt(
            &mut h,
            &["batch-orders"],
            19,
            &(100..119).map(|id| id.to_string()).collect::<Vec<_>>(),
        );
    }
}

#[test]
fn grouped_batches_stop_after_an_unknown_row() {
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/blofin/blofin.exchange.ts:2240-2257.
    let mut h = setup(5);
    place(&mut h, json!(vec![normal(1); 21]));
    unknown_normal_batch(&mut h, "103013", None);
    assert_unknown_halt(
        &mut h,
        &["batch-orders"],
        19,
        &(100..119).map(|id| id.to_string()).collect::<Vec<_>>(),
    );
}

#[test]
fn partial_batch_keeps_a_confirmed_row_beside_an_unusable_id() {
    for unusable_id in [json!("0"), json!(""), json!(" "), Value::Null] {
        let mut h = setup(5);
        place(&mut h, json!([normal(1), normal(1)]));
        let request = h.take("batch-orders");
        let payload: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let response = json!({"code":"2","msg":"partially succeeded","data":[
            {"orderId":unusable_id,"clientOrderId":payload[1]["clientOrderId"],"code":"0"},
            {"orderId":"50711","clientOrderId":payload[0]["clientOrderId"],"code":"0"}
        ]});
        h.respond(request, &response.to_string());
        assert_unknown_halt(&mut h, &["batch-orders"], 1, &["50711".into()]);
    }
}

#[test]
fn batch_rows_are_attributed_only_by_exact_client_echo() {
    use safe_cex_engine::write_plan::ElementResult;

    enum Expected {
        Placed(&'static str),
        Refused,
        Unknown,
    }
    use Expected::*;

    let a = (Some(0), "50711", "0");
    let b = (Some(1), "50712", "0");
    let refusal = (Some(1), "0", "102014");
    let foreign_refusal = (Some(99), "0", "102014");
    let no_echo = (None, "50711", "0");
    let foreign = (Some(99), "50713", "0");

    for (shape, envelope, rows, expected, uncertain) in [
        (
            "reordered",
            "0",
            vec![b, a],
            vec![Placed(a.1), Placed(b.1)],
            false,
        ),
        (
            "mismatched echo",
            "0",
            vec![a, (Some(99), "50712", "0")],
            vec![Placed(a.1), Unknown],
            true,
        ),
        (
            "short",
            "0",
            vec![a],
            vec![Placed(a.1), Unknown, Unknown],
            true,
        ),
        (
            "short partial",
            "2",
            vec![refusal, a],
            vec![Placed(a.1), Refused, Unknown],
            true,
        ),
        (
            "no echo before matched",
            "2",
            vec![no_echo, a],
            vec![Placed(a.1), Unknown],
            true,
        ),
        (
            "no echo after matched",
            "2",
            vec![a, no_echo],
            vec![Placed(a.1), Unknown],
            true,
        ),
        (
            "no echoes",
            "0",
            vec![no_echo, (None, "50712", "0")],
            vec![Unknown, Unknown],
            true,
        ),
        (
            "surplus refusal",
            "2",
            vec![foreign_refusal, b, a],
            vec![Placed(a.1), Placed(b.1)],
            true,
        ),
        (
            "surplus acceptance without echo",
            "0",
            vec![b, (None, "50713", "0"), a],
            vec![Placed(a.1), Placed(b.1)],
            true,
        ),
        (
            "surplus foreign acceptance",
            "0",
            vec![a, b, foreign],
            vec![Placed(a.1), Placed(b.1)],
            true,
        ),
        (
            "identical ack with unusable sibling",
            "0",
            vec![a, a, (b.0, "0", "0")],
            vec![Placed(a.1), Unknown],
            true,
        ),
        (
            "identical ack with confirmed sibling",
            "0",
            vec![b, a, a],
            vec![Placed(a.1), Placed(b.1)],
            false,
        ),
        (
            "conflicting acks",
            "0",
            vec![(a.0, "50713", "0"), b, a],
            vec![Unknown, Placed(b.1)],
            true,
        ),
    ] {
        let mut h = setup(5);
        let mut orders = vec![normal(1); expected.len()];
        if uncertain {
            orders.push(json!({"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":55000}));
        }
        place(&mut h, json!(orders));
        let request = h.take("batch-orders");
        let payload: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let rows: Vec<_> = rows
            .into_iter()
            .map(|(client, id, code)| {
                let mut row = json!({"orderId":id,"code":code});
                if let Some(index) = client {
                    row["clientOrderId"] = payload
                        .get(index)
                        .map_or_else(|| json!("Foreign"), |sent| sent["clientOrderId"].clone());
                }
                row
            })
            .collect();
        h.respond(request, &json!({"code":envelope,"data":rows}).to_string());
        let expected_ids: Vec<_> = expected
            .iter()
            .filter_map(|result| match result {
                Placed(id) => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(writes(&h), ["batch-orders"], "{shape}");
        if !uncertain {
            assert!(h.failures.is_empty(), "{shape}: {:?}", h.failures);
            assert!(
                h.actions.iter().any(|action| matches!(action,
                    Action::Notice(safe_cex_engine::Notice::CommandDone { command: 7, result })
                        if serde_json::from_str::<Vec<&str>>(result.as_str())
                            .is_ok_and(|ids| ids == expected_ids)
                )),
                "{shape}"
            );
            continue;
        }
        let [error] = h.failures.as_slice() else {
            panic!("{shape}: expected one terminal failure");
        };
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{shape}");
        let ids = error
            .partial
            .as_ref()
            .map_or(&[][..], |p| p.order_ids.as_slice());
        assert_eq!(ids, expected_ids, "{shape}");
        let elements = error.elements.as_deref().unwrap();
        assert_eq!(elements.len(), expected.len() + 1, "{shape}");
        for (element, expectation) in elements.iter().zip(expected) {
            assert!(
                match (&element.result, expectation) {
                    (ElementResult::Placed { order_ids }, Placed(id)) => order_ids == &[id],
                    (ElementResult::NotSent { error: Some(error) }, Refused) =>
                        error.venue_code.as_deref() == Some("102014"),
                    (ElementResult::Unknown { .. }, Unknown) => true,
                    _ => false,
                },
                "{shape}: {element:?}"
            );
        }
        assert!(
            matches!(
                elements.last().unwrap().result,
                ElementResult::NotSent { error: None }
            ),
            "{shape}"
        );
    }
}

#[test]
fn protective_children_stop_after_an_unknown_row() {
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/blofin/blofin.exchange.ts:2295-2315.
    let mut h = setup(5);
    let child =
        json!({"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":1,"price":55000});
    place(&mut h, json!([child, child, child]));
    let request = h.take("order-tpsl");
    h.accept_tpsl(request, "100");
    pause(&mut h, 350);
    h.reply(
        "order-tpsl",
        r#"{"code":"0","data":{"code":"103013","msg":"Internal error"}}"#,
    );
    assert_unknown_halt(&mut h, &["order-tpsl", "order-tpsl"], 1, &["100".into()]);
}

fn unknown_cancel_chunk(protective: bool) {
    let mut h = setup(5);
    let count = if protective { 11 } else { 21 };
    let rows: Vec<_> = (100..100+count).map(|id| if protective {
        json!({"instId":"BTC-USDT","tpslId":id.to_string(),"side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slOrderPrice":"-1","state":"live"})
    } else {
        json!({"instId":"BTC-USDT","orderCategory":"normal","orderId":id.to_string(),"orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"1","filledSize":"0","price":"60000","state":"live"})
    }).collect();
    h.ws(
        &json!({"arg":{"channel":if protective {"orders-algo"} else {"orders"}},"data":rows})
            .to_string(),
    );
    let ids = (100..100 + count)
        .map(|id| {
            if protective {
                format!("{id}__stop_loss")
            } else {
                id.to_string()
            }
        })
        .collect();
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders { command: 7, ids }),
    );
    h.collect();
    let endpoint = if protective {
        "cancel-tpsl"
    } else {
        "cancel-batch-orders"
    };
    let request = h.take(endpoint);
    let payload: Vec<Value> = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    let key = if protective { "tpslId" } else { "orderId" };
    let rows: Vec<_> = payload
        .iter()
        .enumerate()
        .map(|(i, row)| json!({key:row[key],"code":if i+1==payload.len() {"103013"} else {"0"}}))
        .collect();
    h.respond(request, &json!({"code":"0","data":rows}).to_string());
    // An unclear answer about one order is never sent again and stops no other (TEAL-1306).
    let last = h.take(endpoint);
    let tail: Vec<Value> = serde_json::from_str(last.body.as_deref().unwrap()).unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0][key], (99 + count).to_string());
    h.respond(
        last,
        &json!({"code":"0","data":[{key:tail[0][key],"code":"0"}]}).to_string(),
    );
    assert_eq!(writes(&h), [endpoint, endpoint]);
    let error = &h.failures[0];
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    let elements = error.elements.as_ref().unwrap();
    assert_eq!(elements.len(), count);
    for (index, row) in elements.iter().enumerate() {
        use safe_cex_engine::write_plan::ElementResult;
        if index + 2 == count {
            assert!(matches!(row.result, ElementResult::Unknown { .. }));
        } else {
            assert!(matches!(row.result, ElementResult::Applied { .. }));
        }
    }
}

#[test]
fn normal_cancel_chunks_go_on_after_an_unknown_row() {
    unknown_cancel_chunk(false);
}

#[test]
fn protective_cancel_chunks_go_on_after_an_unknown_row() {
    unknown_cancel_chunk(true);
}

#[test]
fn normal_cancel_replacement_stops_after_an_unknown_cancel() {
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/blofin/blofin.exchange.ts:1355-1361,2445-2464.
    let mut h = entry_with_stop();
    amend(&mut h, "12__stop_loss", Some(54000.0), None);
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"103013"}]}"#,
    );
    assert_unknown_halt(&mut h, &["cancel-batch-orders"], 0, &[]);
}

#[test]
fn protective_cancel_replacement_stops_after_an_unknown_cancel() {
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/blofin/blofin.exchange.ts:1355-1361,2445-2464.
    let mut h = Harness::new();
    h.open_private();
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"balance":"1000","available":"1000","frozen":"0"}]}"#,
    );
    h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","slTriggerPrice":"55000","state":"partially_filled"}]}"#);
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    h.requests.clear();
    h.e.store_mut().update_ticker("BTCUSDT", |ticker| {
        ticker.mark = 60000.0;
        ticker.last = 60000.0;
        ticker.index = 60000.0;
    });
    amend(&mut h, "12__stop_loss", Some(54000.0), None);
    assert!(h.failures.is_empty(), "fixture admission: {:?}", h.failures);
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"103013"}]}"#,
    );
    assert_unknown_halt(&mut h, &["cancel-batch-orders"], 0, &[]);
}

#[test]
fn sibling_compensation_stops_after_an_unknown_cancel() {
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/blofin/blofin.exchange.ts:1410-1436,2488-2510.
    let mut h = setup(5);
    seed_siblings(&mut h);
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["91__take_profit".into()],
        }),
    );
    h.collect();
    h.reply(
        "amend-tpsl",
        r#"{"code":"102014","msg":"refused","data":null}"#,
    );
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"91","code":"103013"}]}"#,
    );
    assert_unknown_halt(&mut h, &["amend-tpsl", "cancel-tpsl"], 1, &[]);
    // The first row is the named order's own, whose fallback cancel is unproven too.
    assert!(matches!(
        h.failures[0].elements.as_ref().unwrap()[0].result,
        safe_cex_engine::write_plan::ElementResult::Unknown { .. }
    ));
}

/// TEAL-1252: 102067 ("filled, triggered, canceled or does not exist") on the amend-tpsl that
/// drops one leg may follow a stop that already fired: nothing more is sent, and it is Unknown.
#[test]
fn a_leg_drop_answered_102067_sends_nothing_more() {
    for reply in [
        r#"{"code":"102067","msg":"Order modification failed as the order has been filled, triggered, canceled or does not exist.","data":null}"#,
        r#"{"code":"1","msg":"","data":[{"tpslId":"91","code":"102067","msg":"Order modification failed as the order has been filled, triggered, canceled or does not exist."}]}"#,
    ] {
        let mut h = setup(5);
        seed_siblings(&mut h);
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec!["91__take_profit".into()],
            }),
        );
        h.collect();
        h.reply("amend-tpsl", reply);
        assert_unknown_halt(&mut h, &["amend-tpsl"], 0, &[]);
        // Only the census may follow: no cancel, no put-back.
        assert!(
            h.pending.iter().all(|r| r.method == Method::Get),
            "{reply}: {:?}",
            h.requests
        );
    }
}

#[test]
fn opening_trigger_children_stop_after_a_code_less_unproven_ack() {
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/blofin/blofin.exchange.ts:1558-1559,2038-2050.
    let mut h = setup(5);
    let child = json!({"symbol":"BTCUSDT","type":"conditional","side":"buy","amount":1,"triggerPrice":61000});
    place(&mut h, json!([child, child, child]));
    h.reply(
        "order-algo",
        r#"{"code":"0","data":{"algoId":"100","code":"0"}}"#,
    );
    pause(&mut h, 350);
    h.reply(
        "order-algo",
        r#"{"code":"0","data":{"algoId":"101","msg":"unproven"}}"#,
    );
    assert_unknown_halt(&mut h, &["order-algo", "order-algo"], 1, &["100".into()]);
}

#[test]
fn native_metadata_path_stops_before_protection_after_unknown() {
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/blofin/blofin.exchange.ts:2140-2141,2232-2257,1561-1564.
    let mut instruments: Value = serde_json::from_str(INSTRUMENT).unwrap();
    instruments["data"][0]["lotSize"] = json!("-1");
    let mut h = Harness::with_instruments(&instruments.to_string());
    h.open_private();
    h.seed();
    h.requests.clear();
    place(
        &mut h,
        json!([normal(1), {"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":55000}]),
    );
    h.reply_batch(r#"{"code":"0","data":[{"code":"103013"}]}"#);
    assert_unknown_halt(&mut h, &["batch-orders"], 0, &[]);
}

#[test]
fn normalized_nested_reference_replacement_reports_final_unknown() {
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at packages/safe-cex/src/__tests__/reference/blofin/blofin.exchange.ts:1296-1297,2038-2050.
    let mut h = setup(5);
    seed_trigger(&mut h, "unknown");
    amend(&mut h, "500", Some(62000.0), None);
    h.reply(
        "cancel-algo",
        r#"{"code":"0","data":{"algoId":"500","code":"0"}}"#,
    );
    pause(&mut h, 350);
    let request = h.take("order-algo");
    let payload: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(payload["attachAlgoOrders"][0]["slTriggerPriceType"], "last");
    h.respond(
        request,
        r#"{"code":"0","data":{"algoId":"101","msg":"unproven"}}"#,
    );
    assert_unknown_halt(&mut h, &["cancel-algo", "order-algo"], 1, &[]);
}

fn engine_sealed_unknown_batch(grouped: bool) {
    use safe_cex_engine::write_plan::ElementResult;
    for status in [408, 503] {
        let mut h = setup(if grouped { 5 } else { 1 });
        place(
            &mut h,
            if grouped {
                json!(vec![normal(1); 21])
            } else {
                json!([normal(21)])
            },
        );
        let request = h.take("batch-orders");
        h.respond_status(request, status, "{}");
        assert_eq!(writes(&h), ["batch-orders"]);
        assert_eq!(h.failures.len(), 1);
        let error = &h.failures[0];
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert!(error.message.contains("The exchange reply didn’t confirm this change. Check your open orders before trying again.")
            || error.message.contains("This order change wasn’t confirmed because a later request didn’t complete. Check your open orders before trying again."));
        let rows = error
            .elements
            .as_ref()
            .expect("engine seal retains indexed outcomes");
        assert_eq!(rows.len(), 21);
        assert!(
            rows[..20]
                .iter()
                .all(|row| matches!(&row.result, ElementResult::Unknown { error }
            if error.message.contains("The exchange reply didn’t confirm this change. Check your open orders before trying again.")))
        );
        assert!(matches!(
            rows[20].result,
            ElementResult::NotSent { error: None }
        ));
        let telemetry = || {
            h.actions.iter().filter(|action| matches!(action,
            Action::Notice(safe_cex_engine::Notice::Event(event))
            if event.code == safe_cex_engine::log::code::CHILD_LEG_FAILED
                && event.message == "We couldn’t confirm this change. Check your open orders before trying again."
                && event.fields.iter().any(|(key, value)| *key == "outcome" && value.as_str() == Some("unknown"))
        )).count()
        };
        assert_eq!(telemetry(), 1, "HTTP {status} must emit Unknown telemetry");
        let timers: Vec<_> = h
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::SetTimer { timer, at_ms } if *at_ms > h.now && *at_ms <= h.now + 1000. => {
                    Some((*timer, *at_ms))
                }
                _ => None,
            })
            .collect();
        for (timer, at) in timers {
            h.handle(at, Event::TimerFired { timer });
            h.collect();
        }
        assert_eq!(
            writes(&h),
            ["batch-orders"],
            "no retry or suffix after engine seal"
        );
        assert_eq!(h.failures.len(), 1);
        assert_eq!(h.actions.iter().filter(|action| matches!(action,
            Action::Notice(safe_cex_engine::Notice::Event(event))
            if event.code == safe_cex_engine::log::code::CHILD_LEG_FAILED
                && event.fields.iter().any(|(key, value)| *key == "outcome" && value.as_str() == Some("unknown"))
        )).count(), 1, "retirement must not duplicate telemetry");
    }
}

#[test]
fn engine_sealed_unknown_native_lots_emit_telemetry_and_halt() {
    // HTTP failures stop TS:2232-2257 too; the engine-owned seal must retain telemetry.
    engine_sealed_unknown_batch(false);
}

#[test]
fn engine_sealed_unknown_grouped_batches_emit_telemetry_and_halt() {
    // HTTP failures also stop TS:2232-2257; engine-sealed Unknown still needs journal and telemetry.
    engine_sealed_unknown_batch(true);
}
