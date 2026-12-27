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
fn run_on_spot(text: &str, change: impl FnOnce(&mut Value)) -> Port {
    let mut p = port();
    p.store["markets"][0]["isSpot"] = json!(true);
    change(&mut p.store);
    Exec::default().handle(&req(text), &mut p);
    p
}
#[test]
fn a_sized_spot_stop_buy_is_an_ordinary_buy_and_a_sell_still_closes() {
    let p = run_on_spot("stop buy $500 at 51000", |_| {});
    let o = &p.calls[0].2[0];
    assert_eq!(o["type"], "stop_market");
    assert_eq!(o["side"], "buy");
    assert_eq!(o["reduceOnly"], false);
    let p = run_on_spot("stop sell $500 at 49000", |_| {});
    assert_eq!(p.calls[0].2[0]["reduceOnly"], true);
    let (_, p) = run("stop buy $500 at 51000");
    assert_eq!(p.calls[0].2[0]["reduceOnly"], true);
}
#[test]
fn a_spot_buy_that_only_closes_a_position_is_refused_before_any_call() {
    let short = |store: &mut Value| {
        store["venue"] = json!("krakenspot");
        store["positions"][0]["side"] = json!("short");
    };
    for text in ["stop buy at 51000", "stop 51000", "trail 1%"] {
        let p = run_on_spot(text, short);
        assert!(p.calls.is_empty(), "{text}");
        let error = result(&p)["error"].as_str().unwrap();
        assert!(error.contains("is a spot market"), "{text}: {error}");
    }
}
#[test]
fn a_spot_stop_buy_waits_for_a_healthy_private_stream() {
    let stale = |store: &mut Value| {
        store["socketHealth"] = json!({"privateInitialized":true,"privateHealthy":false});
    };
    let p = run_on_spot("stop buy $500 at 51000", stale);
    assert!(p.calls.is_empty());
    let p = run_on_spot("stop sell $500 at 49000", stale);
    assert_eq!(p.calls.len(), 1);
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
fn run_on_spot_venue(venue: &str, command: &str) -> Port {
    let mut p = port();
    p.store["venue"] = json!(venue);
    for market in p.store["markets"].as_array_mut().unwrap() {
        market["isSpot"] = json!(true);
    }
    p.store["tickers"]
        .as_array_mut()
        .unwrap()
        .push(json!({"symbol":"ETHUSDT","last":3000,"mark":3000}));
    Exec::default().handle(&req(command), &mut p);
    p
}
// Copied as it stands, the example must be the order the trader asked for, on their market.
#[test]
fn a_spot_stop_sell_without_a_size_is_refused_with_the_traders_own_trigger() {
    for (typed, example, symbol, kind) in [
        (
            "stop sell at 49000",
            "stop sell $500 at 49000",
            "BTCUSDT",
            "stop_market",
        ),
        (
            "stop 49000",
            "stop sell $500 at 49000",
            "BTCUSDT",
            "stop_market",
        ),
        (
            "stop sell at 1%",
            "stop sell $500 at 1%",
            "BTCUSDT",
            "take_profit_market",
        ),
        (
            "stop sell at 48900 trigger 49000",
            "stop sell $500 at 48900 trigger 49000",
            "BTCUSDT",
            "stop_market",
        ),
        (
            "stop sell at 2900 ETHUSDT",
            "stop sell $500 at 2900 ETHUSDT",
            "ETHUSDT",
            "stop_market",
        ),
    ] {
        for venue in ["bybitspot", "kucoinspot", "hyperliquidspot", "hyperliquid"] {
            let p = run_on_spot_venue(venue, typed);
            assert!(p.calls.is_empty(), "{venue}: {typed}");
            assert_eq!(
                result(&p)["error"],
                format!(
                    "stop: {symbol} is a spot market, so a stop sell needs a size, e.g. `{example}`; nothing was placed"
                )
            );
            let p = run_on_spot_venue(venue, example);
            let order = &p.calls[0].2[0];
            assert_eq!(order["symbol"], symbol);
            assert_eq!(order["side"], "sell");
            assert_eq!(order["type"], kind, "{typed}");
            assert_ne!(order["amount"], 0.);
        }
    }
    let (_, p) = run("stop sell at 49000");
    assert_eq!(p.calls[0].2[0]["amount"], 0.);
}
#[test]
fn a_spot_stop_buy_without_a_size_and_break_even_send_nothing() {
    for venue in ["bybitspot", "kucoinspot", "hyperliquidspot"] {
        for command in ["stop buy at 51000", "be"] {
            let p = run_on_spot_venue(venue, command);
            assert!(p.calls.is_empty(), "{venue}: {command}");
            assert_eq!(result(&p)["success"], false, "{venue}: {command}");
        }
    }
}
// How the move itself runs is in `breakeven.rs`.
#[test]
fn breakeven_makes_one_move_with_the_rounded_order_and_reports_its_result() {
    let (mut e, mut p) = run("be +1%");
    assert_eq!(p.calls.len(), 1);
    assert_eq!(p.calls[0].1, "moveStop");
    let order = &p.calls[0].2[0];
    assert_eq!(order["type"], "stop_market");
    assert_eq!(order["price"], 49490.);
    assert_eq!(order["amount"], 0.);
    assert_eq!(p.calls[0].2[1]["size"], 10.);
    let token = p.calls[0].0;
    let lost = json!({"message":"lost","outcome":"unknown"});
    e.complete(token, Err(lost), &mut p);
    e.complete(token, Ok(json!({"summary":"late"})), &mut p);
    assert_eq!(p.calls.len(), 1);
    assert_eq!(result(&p)["success"], false);
    let notices: Vec<_> = p.events.iter().filter(|(op, _)| op == "error").collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].1, "lost");
    let (_, p) = run("be 51000");
    assert_eq!(p.calls[0].2[0]["type"], "take_profit_market");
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
fn a_break_even_order_that_cannot_be_prepared_leaves_the_old_stops_alone() {
    let mut p = port();
    p.store["orders"] = json!([{"symbol":"BTCUSDT","id":"sl","type":"stop_market","side":"sell"}]);
    p.store["venue"] = json!("no-full-position-stops");
    let mut e = Exec::default();
    e.handle(&req("be"), &mut p);
    assert!(p.calls.is_empty());
    assert_eq!(result(&p)["success"], false);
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
