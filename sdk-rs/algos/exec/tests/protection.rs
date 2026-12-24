// Rule 5 (Sam, 2026-11-20): display pins move; outcome and no-resend assertions stay.
use safe_cex_exec::{Exec, Host};
use serde_json::{Value, json};
#[derive(Default)]
struct Port {
    store: Value,
    calls: Vec<(u64, String, Value)>,
    events: Vec<(String, Value)>,
}
impl Host for Port {
    fn snapshot(&self) -> Value {
        self.store.clone()
    }
    fn call(&mut self, t: u64, m: &str, a: Value) -> Result<(), Value> {
        self.calls.push((t, m.into(), a));
        Ok(())
    }
    fn emit(&mut self, o: &str, d: Value) {
        self.events.push((o.into(), d));
    }
}
fn port() -> Port {
    Port {
        store: json!({"venue":"hyperliquid","markets":[{"symbol":"BTCUSDT","base":"BTC","quote":"USDT","precision":{"amount":0.001,"price":0.5},"contractSize":0.01},{"symbol":"ETHUSDT","base":"ETH","quote":"USDT","precision":{"amount":0.01,"price":0.1}}],"tickers":[{"symbol":"BTCUSDT","last":50000,"mark":50000}],"positions":[{"symbol":"BTCUSDT","side":"long","contracts":0.1,"entryPrice":49000}],"orders":[]}),
        ..Default::default()
    }
}
fn req(text: &str) -> Value {
    json!({"symbol":"BTCUSDT","command":text,"reqId":"r"})
}
fn result(p: &Port) -> &Value {
    &p.events
        .iter()
        .rev()
        .find(|(op, _)| op == "exec-result")
        .unwrap()
        .1
}
fn run(text: &str) -> (Exec, Port) {
    let mut p = port();
    let mut e = Exec::default();
    e.handle(&req(text), &mut p);
    (e, p)
}
#[test]
fn close_converts_full_and_partial_base_position_into_native_contracts() {
    let (_, p) = run("close");
    assert_eq!(p.calls[0].2[0]["amount"], 10.);
    assert_eq!(p.calls[0].2[0]["side"], "sell");
    assert_eq!(p.calls[0].2[0]["reduceOnly"], true);
    let (_, p) = run("close 50%");
    assert_eq!(p.calls[0].2[0]["amount"], 5.);
    let (_, p) = run("close 200%");
    assert_eq!(p.calls[0].2[0]["amount"], 10.);
}
#[test]
fn hedge_partial_close_requires_side_and_picks_opposite_order_side() {
    let mut p = port();
    p.store["positions"]
        .as_array_mut()
        .unwrap()
        .push(json!({"symbol":"BTCUSDT","side":"short","contracts":0.2}));
    let mut e = Exec::default();
    e.handle(&req("close 50%"), &mut p);
    assert!(p.calls.is_empty());
    assert_eq!(result(&p)["success"], false);
    e.handle(&req("close short 50%"), &mut p);
    assert_eq!(p.calls[0].2[0]["amount"], 10.);
    assert_eq!(p.calls[0].2[0]["side"], "buy");
}
#[test]
fn global_close_continues_after_a_failed_symbol_without_retrying_it() {
    let mut p = port();
    p.store["positions"]
        .as_array_mut()
        .unwrap()
        .push(json!({"symbol":"ETHUSDT","side":"short","contracts":3}));
    let mut e = Exec::default();
    e.handle(&req("close all"), &mut p);
    let first = p.calls[0].0;
    e.complete(
        first,
        Err(json!({"message":"lost","outcome":"unknown"})),
        &mut p,
    );
    assert_eq!(p.calls.len(), 2);
    assert_eq!(p.calls[1].2[0]["symbol"], "ETHUSDT");
    e.complete(p.calls[1].0, Ok(json!(["real"])), &mut p);
    e.complete(first, Ok(json!(["late"])), &mut p);
    assert_eq!(p.calls.len(), 2);
    assert_eq!(result(&p)["success"], true);
    assert!(result(&p).get("data").is_none());
    assert!(
        p.events
            .iter()
            .any(|(_, d)| d["message"] == "Closing 1 open position(s)")
    );
}
#[test]
fn global_close_missing_market_does_not_abort_other_positions() {
    let mut p = port();
    p.store["positions"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"symbol":"MISSING","side":"long","contracts":1}));
    let mut e = Exec::default();
    e.handle(&req("close all"), &mut p);
    assert_eq!(p.calls.len(), 1);
    assert_eq!(p.calls[0].2[0]["symbol"], "BTCUSDT");
    e.complete(p.calls[0].0, Ok(json!([])), &mut p);
    assert_eq!(result(&p)["success"], true);
}
#[test]
fn stop_bare_price_infers_reducing_side_and_native_full_position_shape() {
    let (_, p) = run("stop 48500.26");
    let o = &p.calls[0].2[0];
    assert_eq!(o["type"], "stop_market");
    assert_eq!(o["side"], "sell");
    assert_eq!(o["amount"], 0.);
    assert_eq!(o["price"], 48500.5);
    assert_eq!(o["triggerPrice"], 48500.5);
    assert_eq!(o["reduceOnly"], true);
    let (_, p) = run("stop at 1%");
    assert_eq!(p.calls[0].2[0]["type"], "take_profit_market");
}
#[test]
fn sized_limit_stop_keeps_trigger_and_limit_distinct_and_native_amount() {
    let (_, p) = run("stop sell $500 at 49000 trigger 49500");
    let o = &p.calls[0].2[0];
    assert_eq!(o["amount"], 1.);
    assert_eq!(o["price"], 49000.);
    assert_eq!(o["triggerPrice"], 49500.);
}
#[test]
fn unsupported_infinity_and_malformed_trigger_refuse_before_call() {
    let mut p = port();
    p.store["venue"] = json!("lighter");
    let mut e = Exec::default();
    e.handle(&req("stop 48000"), &mut p);
    assert!(p.calls.is_empty());
    assert!(
        result(&p)["error"]
            .as_str()
            .unwrap()
            .contains("does not support Full")
    );
    for command in ["stop", "stop at", "stop 48000 trigger 0"] {
        let (_, p) = run(command);
        assert!(p.calls.is_empty(), "{command}");
        assert_eq!(result(&p)["success"], false);
    }
}
#[test]
fn breakeven_cancels_only_protective_stop_before_replacement() {
    let mut p = port();
    p.store["orders"] = json!([{"symbol":"BTCUSDT","id":"sl","type":"stop_market","side":"sell"},{"symbol":"BTCUSDT","id":"tp","type":"take_profit_market","side":"sell"}]);
    let mut e = Exec::default();
    e.handle(&req("be +1%"), &mut p);
    assert_eq!(p.calls.len(), 1);
    assert_eq!(p.calls[0].1, "cancelOrders");
    assert_eq!(p.calls[0].2[0].as_array().unwrap().len(), 1);
    assert_eq!(p.calls[0].2[0][0]["id"], "sl");
    e.complete(p.calls[0].0, Ok(json!([])), &mut p);
    assert_eq!(p.calls[1].2[0]["price"], 49490.);
    assert_eq!(p.calls[1].2[0]["amount"], 0.);
}
// Cancelling a waiting entry's stop cancels the entry on Bitunix (TEAL-1183).
#[test]
fn breakeven_leaves_the_stop_of_a_waiting_entry() {
    let entry = json!({"symbol":"BTCUSDT","id":"e","status":"open","type":"limit","side":"buy","reduceOnly":false});
    let own = json!({"symbol":"BTCUSDT","id":"own","status":"open","type":"stop_market","side":"sell","reduceOnly":true});
    let cancelled = |entry: &Value, leg: Value| {
        let mut row = json!({"symbol":"BTCUSDT","status":"open","type":"stop_market","side":"sell","reduceOnly":true});
        row.as_object_mut()
            .unwrap()
            .extend(leg.as_object().unwrap().clone());
        let mut p = port();
        p.store["orders"] = json!([entry, row, own]);
        Exec::default().handle(&req("be"), &mut p);
        assert_eq!(p.calls[0].1, "cancelOrders");
        p.calls[0].2[0]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    for leg in [
        json!({"id":"e__sl"}),
        json!({"id":"e__stop_loss","reduceOnly":false}),
        json!({"id":"native","parentId":"e"}),
    ] {
        assert_eq!(cancelled(&entry, leg.clone()), ["own"], "{leg}");
    }
    // The entry is gone, filled, or on the same side: the stop is the position's.
    for (field, value) in [
        ("id", json!("other")),
        ("status", json!("closed")),
        ("side", json!("sell")),
        ("symbol", json!("ETHUSDT")),
        ("reduceOnly", json!(true)),
    ] {
        let mut entry = entry.clone();
        entry[field] = value;
        assert_eq!(
            cancelled(&entry, json!({"id":"e__sl"})),
            ["e__sl", "own"],
            "{field}"
        );
    }
    let native = json!({"id":"native","parentId":"e","reduceOnly":false});
    assert_eq!(cancelled(&entry, native), ["native", "own"]);
}
#[test]
fn breakeven_with_only_a_waiting_entrys_stop_cancels_nothing() {
    let mut p = port();
    p.store["orders"] = json!([
        {"symbol":"BTCUSDT","id":"e","status":"open","type":"limit","side":"buy"},
        {"symbol":"BTCUSDT","id":"e__sl","status":"open","type":"stop_market","side":"sell","reduceOnly":true}
    ]);
    Exec::default().handle(&req("be"), &mut p);
    assert_eq!(p.calls.len(), 1);
    assert_eq!(p.calls[0].1, "placeOrder");
}
// Until TEAL-922 a failed cancel sent no replacement, which could leave the position
// with no stop. The replacement now goes out once; late cancel replies still change nothing.
#[test]
fn failed_breakeven_cancel_sends_one_replacement_and_late_completion_is_ignored() {
    let mut p = port();
    p.store["orders"] = json!([{"symbol":"BTCUSDT","id":"sl","type":"stop_market","side":"sell"}]);
    let mut e = Exec::default();
    e.handle(&req("be"), &mut p);
    let t = p.calls[0].0;
    e.complete(
        t,
        Err(json!({"message":"lost","outcome":"unknown"})),
        &mut p,
    );
    e.complete(t, Ok(json!([])), &mut p);
    assert_eq!(p.calls.len(), 2);
    assert_eq!(p.calls[1].1, "placeReplacement");
    e.complete(p.calls[1].0, Ok(json!(["new"])), &mut p);
    e.complete(t, Err(json!({"message":"late"})), &mut p);
    assert_eq!(p.calls.len(), 2);
    assert_eq!(result(&p)["success"], false);
}
#[test]
fn underwater_breakeven_warns_that_it_is_not_a_stop_loss() {
    let (mut e, mut p) = run("be 51000");
    assert_eq!(p.calls[0].2[0]["type"], "take_profit_market");
    e.complete(p.calls[0].0, Ok(json!([])), &mut p);
    assert!(p.events.iter().any(|(_, d)| {
        d["message"]
            .as_str()
            .is_some_and(|s| s.contains("position has no stop loss now"))
    }));
}
#[test]
fn trailing_distance_uses_current_price_and_capability_gate() {
    let mut p = port();
    p.store["venue"] = json!("binance");
    let mut e = Exec::default();
    e.handle(&req("trail 20%"), &mut p);
    assert_eq!(p.calls[0].2[0]["price"], 40000.);
    assert_eq!(p.calls[0].2[0]["type"], "trailing_stop_market");
    let (_, p) = run("trail 20%");
    assert!(p.calls.is_empty());
    assert!(
        result(&p)["error"]
            .as_str()
            .unwrap()
            .contains("does not support trailing")
    );
}
#[test]
fn move_uses_unique_prefix_and_tick_rounding_without_changing_size() {
    let mut p = port();
    p.store["orders"] = json!([{"symbol":"BTCUSDT","id":"abcd","type":"limit","side":"buy","status":"open","price":49000,"amount":2}]);
    let mut e = Exec::default();
    e.handle(&req("mv abc +0.26"), &mut p);
    assert_eq!(p.calls[0].1, "updateOrder");
    assert_eq!(p.calls[0].2[0]["update"], json!({"price":49000.5}));
    assert_eq!(p.calls[0].2[0]["order"]["id"], "abcd");
    p.store["orders"]
        .as_array_mut()
        .unwrap()
        .push(json!({"symbol":"BTCUSDT","id":"abce","type":"limit","status":"open","price":50000}));
    e.handle(&req("move abc 49500"), &mut p);
    assert_eq!(p.calls.len(), 1);
    assert_eq!(result(&p)["error"], "Ambiguous order ID");
}

#[test]
fn null_close_reply_is_unknown_and_does_not_become_success() {
    let (mut e, mut p) = run("close");
    e.complete(p.calls[0].0, Ok(Value::Null), &mut p);
    assert_eq!(result(&p)["success"], false);
    assert_eq!(result(&p)["errorDetails"]["outcome"], "unknown");
}

#[test]
fn failed_replacement_after_a_confirmed_cancel_is_explicitly_unprotected_and_never_retried() {
    for (outcome, state) in [
        ("rejected", "position unprotected; no stop is in place"),
        (
            "unknown",
            "the position may be unprotected, check your open orders",
        ),
    ] {
        let mut p = port();
        p.store["orders"] =
            json!([{"symbol":"BTCUSDT","id":"sl","type":"stop_market","side":"sell"}]);
        let mut e = Exec::default();
        e.handle(&req("be"), &mut p);
        e.complete(p.calls[0].0, Ok(json!([])), &mut p);
        let replacement = p.calls[1].0;
        e.complete(
            replacement,
            Err(json!({"message":"lost replacement","outcome":outcome})),
            &mut p,
        );
        e.complete(replacement, Ok(json!(["late"])), &mut p);
        assert_eq!(p.calls.len(), 2);
        assert_eq!(result(&p)["success"], false);
        assert!(result(&p)["error"].as_str().unwrap().contains(&format!(
            "stop-loss removed, replacement not confirmed — {state}"
        )));
        assert_eq!(result(&p)["errorDetails"]["outcome"], outcome);
    }
}
fn two_stops() -> (Exec, Port) {
    let mut p = port();
    p.store["orders"] = json!([
        {"symbol":"BTCUSDT","id":"sl1","type":"stop_market","side":"sell","price":47000},
        {"symbol":"BTCUSDT","id":"sl2","type":"stop_market","side":"sell","price":48000.0}
    ]);
    let mut e = Exec::default();
    e.handle(&req("be"), &mut p);
    assert_eq!(p.calls[0].1, "cancelOrders");
    (e, p)
}
#[test]
fn replacement_is_still_placed_after_a_failed_or_unknown_cancel_and_names_open_stops() {
    // (cancel outcome, old stops still open afterwards)
    for (outcome, open) in [
        ("rejected", vec!["sl2"]),
        ("rejected", vec!["sl1", "sl2"]),
        ("unknown", vec![]),
    ] {
        let (mut e, mut p) = two_stops();
        p.store["orders"]
            .as_array_mut()
            .unwrap()
            .retain(|o| open.contains(&o["id"].as_str().unwrap()));
        e.complete(
            p.calls[0].0,
            Err(json!({"message":"cancel failed","outcome":outcome})),
            &mut p,
        );
        assert_eq!(p.calls.len(), 2);
        assert_eq!(p.calls[1].1, "placeReplacement");
        assert_eq!(p.calls[1].2[0]["type"], "stop_market");
        e.complete(p.calls[1].0, Ok(json!(["new"])), &mut p);
        assert_eq!(p.calls.len(), 2);
        let error = result(&p)["error"].as_str().unwrap();
        assert_eq!(result(&p)["success"], false);
        assert_eq!(result(&p)["errorDetails"]["outcome"], "unknown");
        assert!(error.contains("new stop placed at 49000,"), "{error}");
        assert!(error.contains("cancel failed"), "{error}");
        assert!(!error.contains("no stop is in place"), "{error}");
        for id in ["sl1", "sl2"] {
            assert_eq!(error.contains(id), open.contains(&id), "{error}");
        }
    }
}
#[test]
fn failed_cancel_and_failed_replacement_report_both_and_the_open_stops() {
    let (mut e, mut p) = two_stops();
    p.store["orders"].as_array_mut().unwrap().remove(0);
    e.complete(
        p.calls[0].0,
        Err(json!({"message":"cancel failed","outcome":"rejected"})),
        &mut p,
    );
    e.complete(
        p.calls[1].0,
        Err(json!({"message":"place failed","outcome":"rejected"})),
        &mut p,
    );
    assert_eq!(p.calls.len(), 2);
    let error = result(&p)["error"].as_str().unwrap();
    assert_eq!(result(&p)["success"], false);
    assert!(error.contains("neither was the new stop"), "{error}");
    assert!(error.contains("48000 (sl2)"), "{error}");
    assert!(error.contains("cancel failed; place failed"), "{error}");
}
#[test]
fn two_failures_end_definite_only_when_neither_can_still_take_effect() {
    for (cancel, place, outcome) in [
        ("notSent", "notSent", "notSent"),
        ("rejected", "notSent", "rejected"),
        ("unknown", "rejected", "unknown"),
        ("rejected", "unknown", "unknown"),
    ] {
        let (mut e, mut p) = two_stops();
        e.complete(
            p.calls[0].0,
            Err(json!({"message":"c","outcome":cancel})),
            &mut p,
        );
        e.complete(
            p.calls[1].0,
            Err(json!({"message":"p","outcome":place})),
            &mut p,
        );
        assert_eq!(result(&p)["errorDetails"]["outcome"], outcome);
    }
}
#[test]
fn a_combined_failure_keeps_the_venue_details_of_the_last_failed_call() {
    let cancel = json!({"message":"c","outcome":"rejected","venueCode":"cancel-code"});
    let (mut e, mut p) = two_stops();
    e.complete(p.calls[0].0, Err(cancel.clone()), &mut p);
    e.complete(p.calls[1].0, Ok(json!(["new"])), &mut p);
    assert_eq!(
        result(&p)["errorDetails"],
        json!({"message":"c","outcome":"unknown","venueCode":"cancel-code"})
    );
    let (mut e, mut p) = two_stops();
    e.complete(p.calls[0].0, Err(cancel), &mut p);
    e.complete(
        p.calls[1].0,
        Err(json!({"message":"p","outcome":"unknown","clientOrderId":"mine"})),
        &mut p,
    );
    assert_eq!(
        result(&p)["errorDetails"],
        json!({"message":"c; p","outcome":"unknown","clientOrderId":"mine"})
    );
}
#[test]
fn an_underwater_replacement_after_a_failed_cancel_reports_the_rounded_take_profit() {
    let mut p = port();
    p.store["orders"] =
        json!([{"symbol":"BTCUSDT","id":"sl","type":"stop_market","side":"sell","price":47000}]);
    p.store["positions"][0]["entryPrice"] = json!(51000.1234);
    let mut e = Exec::default();
    e.handle(&req("be"), &mut p);
    e.complete(p.calls[0].0, Err(json!({"message":"c"})), &mut p);
    e.complete(p.calls[1].0, Ok(json!(["new"])), &mut p);
    let error = result(&p)["error"].as_str().unwrap();
    assert!(
        error.contains("new take-profit placed at 51000,"),
        "{error}"
    );
}
#[test]
fn a_replacement_that_cannot_be_prepared_leaves_the_old_stops_alone() {
    let mut p = port();
    p.store["orders"] = json!([{"symbol":"BTCUSDT","id":"sl","type":"stop_market","side":"sell"}]);
    p.store["venue"] = json!("no-full-position-stops");
    let mut e = Exec::default();
    e.handle(&req("be"), &mut p);
    assert!(p.calls.is_empty());
    assert_eq!(result(&p)["success"], false);
}
#[test]
fn replacement_preparation_failure_after_cancel_is_also_explicitly_unprotected() {
    let mut p = port();
    p.store["orders"] = json!([{"symbol":"BTCUSDT","id":"sl","type":"stop_market","side":"sell"}]);
    let mut e = Exec::default();
    e.handle(&req("be"), &mut p);
    p.store["markets"] = json!([]);
    e.complete(p.calls[0].0, Ok(json!([])), &mut p);
    assert_eq!(p.calls.len(), 1);
    assert!(
        result(&p)["error"]
            .as_str()
            .unwrap()
            .contains("position unprotected")
    );
}

#[test]
fn unknown_explicit_protective_or_close_symbol_cannot_fall_back_to_focused_position() {
    for text in [
        "close ETHFI",
        "close long SOLX",
        "stop SOLX 150",
        "stop 150 SOLX",
        "be ETHFI",
        "trail 20% SOLX",
    ] {
        let (_, p) = run(text);
        assert!(p.calls.is_empty(), "{text}");
        assert!(
            result(&p)["error"]
                .as_str()
                .unwrap()
                .contains("Unknown symbol"),
            "{text}"
        );
    }
    for text in ["close", "stop 150"] {
        let (_, p) = run(text);
        assert_eq!(p.calls.len(), 1);
        assert_eq!(p.calls[0].2[0]["symbol"], "BTCUSDT");
    }
}
#[test]
fn malformed_move_and_trigger_prices_refuse_the_whole_token() {
    for malformed in ["61k", "61,000", "6100O"] {
        let mut p = port();
        p.store["orders"] = json!([{"symbol":"BTCUSDT","id":"abc","type":"limit","side":"sell","status":"open","price":62000}]);
        let mut e = Exec::default();
        e.handle(&req(&format!("mv abc {malformed}")), &mut p);
        assert!(p.calls.is_empty());
        assert_eq!(result(&p)["error"], "Invalid price");
        e.handle(&req(&format!("stop 48000 trigger {malformed}")), &mut p);
        assert!(p.calls.is_empty());
        assert_eq!(result(&p)["success"], false);
    }
}
#[test]
fn unprotected_replacement_surfaces_symbol_in_error_result_and_one_error_notice() {
    let mut p = port();
    p.store["orders"] = json!([{"symbol":"BTCUSDT","id":"sl","type":"stop_market","side":"sell"}]);
    let mut e = Exec::default();
    e.handle(&req("be"), &mut p);
    e.complete(p.calls[0].0, Ok(json!([])), &mut p);
    let token = p.calls[1].0;
    e.complete(
        token,
        Err(json!({"message":"lost","outcome":"unknown"})),
        &mut p,
    );
    e.complete(token, Ok(json!(["late"])), &mut p);
    let message = result(&p)["error"].as_str().unwrap();
    assert!(message.contains("BTCUSDT"));
    assert!(message.contains("may be unprotected"));
    assert!(!message.contains("no stop is in place"));
    let notices: Vec<_> = p.events.iter().filter(|(op, _)| op == "error").collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].1, json!(message));
    assert_eq!(p.calls.len(), 2);
}

fn inverse_notional_port() -> Port {
    let mut p = port();
    p.store["venue"] = json!("bybitinverse");
    p.store["markets"][0]["symbol"] = json!("BTCUSD");
    p.store["markets"][0]["isInverse"] = json!(true);
    p.store["markets"][0]["contractSize"] = json!(1.0);
    p.store["markets"][0]["precision"]["amount"] = json!(1.0);
    p.store["positions"][0]["symbol"] = json!("BTCUSD");
    p.store["tickers"][0]["symbol"] = json!("BTCUSD");
    p
}
fn inverse_notional_request(command: &str) -> Value {
    json!({"symbol":"BTCUSD","command":command,"reqId":"r"})
}

#[test]
fn unknown_notional_inverse_close_refuses_before_size_coercion() {
    let mut p = inverse_notional_port();
    p.store["positions"][0]["notional"] = Value::Null;
    Exec::default().handle(&inverse_notional_request("close"), &mut p);
    assert!(p.calls.is_empty());
    assert_eq!(result(&p)["success"], false);
    assert!(
        result(&p)["error"]
            .as_str()
            .unwrap()
            .contains("Position size is unknown"),
        "{}",
        result(&p)
    );
}

#[test]
fn unknown_notional_percentage_size_refuses_before_arithmetic() {
    let mut p = inverse_notional_port();
    p.store["positions"][0]["notional"] = Value::Null;
    Exec::default().handle(&inverse_notional_request("sell 50%pos reduce"), &mut p);
    assert!(p.calls.is_empty());
    assert_eq!(result(&p)["success"], false);
    assert!(
        result(&p)["error"]
            .as_str()
            .unwrap()
            .contains("Position size is unknown"),
        "{}",
        result(&p)
    );
}

#[test]
fn unknown_notional_can_use_an_independently_known_native_quantity() {
    for (command, amount) in [("close", 20.0), ("sell 50%pos reduce", 10.0)] {
        let mut p = inverse_notional_port();
        p.store["positions"][0]["notional"] = Value::Null;
        p.store["positions"][0]["extra"] = json!({"contractsNative":20.0});
        Exec::default().handle(&inverse_notional_request(command), &mut p);
        assert_eq!(p.calls.len(), 1, "{command}: {:?}", p.events);
        assert_eq!(p.calls[0].2[0]["amount"], amount);
    }
}

#[test]
fn conflicting_notional_and_native_quantity_cannot_choose_the_larger_guess() {
    for command in ["close", "sell 50%pos reduce"] {
        let mut p = inverse_notional_port();
        p.store["positions"][0]["notional"] = json!(10.0);
        p.store["positions"][0]["extra"] = json!({"contractsNative":20.0});
        Exec::default().handle(&inverse_notional_request(command), &mut p);
        assert!(p.calls.is_empty(), "{command}: {:?}", p.calls);
        assert_eq!(result(&p)["success"], false);
    }
}

#[test]
fn explicit_unknown_native_quantity_cannot_fall_back_to_base_size() {
    for command in ["close", "sell 50%pos reduce"] {
        let mut p = port();
        p.store["positions"][0]["extra"] = json!({"contractsNative":null});
        Exec::default().handle(&req(command), &mut p);
        assert!(p.calls.is_empty(), "{command}: {:?}", p.calls);
        assert_eq!(result(&p)["success"], false);
        assert!(
            result(&p)["error"]
                .as_str()
                .unwrap()
                .contains("Position size is unknown")
        );
    }
}

#[test]
fn explicit_unknown_contract_size_cannot_assume_one() {
    for command in ["close", "sell 50%pos reduce"] {
        let mut p = port();
        p.store["markets"][0]["contractSize"] = Value::Null;
        Exec::default().handle(&req(command), &mut p);
        assert!(p.calls.is_empty(), "{command}: {:?}", p.calls);
        assert_eq!(result(&p)["success"], false);
        assert!(
            result(&p)["error"]
                .as_str()
                .unwrap()
                .contains("Position size is unknown")
        );
    }
}
