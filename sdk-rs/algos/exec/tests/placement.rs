// Rule 5 (Sam, 2026-11-20): display pins move; outcome and no-resend assertions stay.
use safe_cex_exec::{Exec, Host, close_orders};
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
    fn emit(&mut self, op: &str, data: Value) {
        self.events.push((op.into(), data));
    }
}
fn port() -> Port {
    Port {
        store: json!({"venue":"binance","markets":[{"symbol":"BTCUSDT","base":"BTC","quote":"USDT","precision":{"amount":0.001,"price":0.5}},{"symbol":"ETHUSDT","base":"ETH","quote":"USDT","precision":{"amount":0.01,"price":0.1}}],"tickers":[{"symbol":"BTCUSDT","last":50000,"bid":49999,"ask":50001},{"symbol":"ETHUSDT","last":3000}],"balance":{"free":1000},"positions":[],"orders":[]}),
        ..Default::default()
    }
}
fn request(command: &str) -> Value {
    json!({"symbol":"BTCUSDT","command":command,"reqId":"r"})
}
fn result(p: &Port) -> &Value {
    &p.events
        .iter()
        .rev()
        .find(|(op, _)| op == "exec-result")
        .unwrap()
        .1
}
fn run(command: &str) -> (Exec, Port) {
    let mut e = Exec::default();
    let mut p = port();
    e.handle(&request(command), &mut p);
    (e, p)
}
// Ported sizing/grammar oracles from BuyCommand.test.ts, SellCommand.test.ts and sizeSyntax.test.ts.
#[test]
fn usd_forms_leading_trailing_and_base_symbols_preserve_amount_and_side() {
    for command in ["buy $100", "b 100$", "buy BTC $100", "buy 100$ BTCUSDT"] {
        let (_, p) = run(command);
        assert_eq!(p.calls.len(), 1, "{command}");
        let o = &p.calls[0].2[0];
        assert_eq!(o["amount"], 0.002);
        assert_eq!(o["side"], "buy");
        assert_eq!(o["symbol"], "BTCUSDT");
        assert_eq!(o["type"], "market");
    }
    let (_, p) = run("s 100$ ETH");
    assert_eq!(p.calls[0].2[0]["amount"], 0.03);
    assert_eq!(p.calls[0].2[0]["side"], "sell");
}
#[test]
fn limit_best_and_attached_stop_round_prices_and_keep_post_only() {
    let (_, p) = run("buy $100 at +0.26 stop 49000.26 po");
    let o = &p.calls[0].2[0];
    assert_eq!(o["price"], 50000.5);
    assert_eq!(o["stopLoss"], 49000.5);
    assert_eq!(o["timeInForce"], "PostOnly");
    let (_, p) = run("sell $100 best po");
    assert_eq!(p.calls[0].2[0]["price"], 50001.);
    assert_eq!(p.calls[0].2[0]["type"], "limit");
    let (_, p) = run("buy $100 po");
    assert_eq!(p.calls[0].2[0]["timeInForce"], "GoodTillCancel");
}
#[test]
fn typo_bare_size_stray_price_and_missing_market_refuse_before_dispatch() {
    for command in [
        "buy 100",
        "buy $100 XBTUSD",
        "buy BTC,XBTUSD $100",
        "buy $100 0.05",
        "buy $100 at",
        "buy $0",
        "buy -1%",
        "buy $100 at 0",
    ] {
        let (_, p) = run(command);
        assert!(p.calls.is_empty(), "{command}");
        assert_eq!(result(&p)["success"], false, "{command}");
    }
}
// AGT-135: the engine refuses a reduce-only order carrying a stop-loss (AGT-120), so exec
// refuses `reduce` with `stop` up front, with the engine's copy, before sizing or dispatch.
#[test]
fn reduce_with_an_attached_stop_is_refused_before_dispatch() {
    for command in [
        "buy $100 reduce stop 49000",
        "sell $100 at 51000 stop 52000 reduce",
        "sell 50% reduce stop 52000",
        "buy BTC,ETH $100 stop 49000 reduce",
    ] {
        let (_, p) = run(command);
        assert!(p.calls.is_empty(), "{command}");
        let r = result(&p);
        assert_eq!(r["success"], false, "{command}");
        assert!(
            r.to_string()
                .contains(safe_cex_engine::model::REDUCE_ONLY_LEGS_REFUSAL),
            "{command}: {r}"
        );
    }
    // Each alone is still accepted.
    for command in ["buy $100 at 50000 stop 49000", "buy $100 reduce"] {
        let (_, p) = run(command);
        assert_eq!(p.calls.len(), 1, "{command}");
    }
}
#[test]
fn balance_percent_and_hedged_reduce_percent_use_correct_units() {
    let mut p = port();
    p.store["positions"] = json!([{"symbol":"BTCUSDT","side":"long","contracts":2,"leverage":5},{"symbol":"BTCUSDT","side":"short","contracts":3,"leverage":5}]);
    let mut e = Exec::default();
    e.handle(&request("buy 10%"), &mut p);
    assert_eq!(p.calls[0].2[0]["amount"], 0.01);
    e.handle(&request("buy 50% reduce"), &mut p);
    assert_eq!(p.calls[1].2[0]["amount"], 1.5);
    assert_eq!(p.calls[1].2[0]["reduceOnly"], true);
    e.handle(&request("sell 50%pos reduce"), &mut p);
    assert_eq!(p.calls[2].2[0]["amount"], 1.);
    e.handle(&request("buy 10%bal reduce"), &mut p);
    assert_eq!(p.calls[3].2[0]["amount"], 0.01);
}
#[test]
fn inverse_notional_and_percent_do_not_need_price_and_contract_size_is_respected() {
    let mut p = port();
    p.store["markets"][0]["isInverse"] = json!(true);
    p.store["markets"][0]["contractSize"] = json!(100);
    p.store["markets"][0]["precision"]["amount"] = json!(1);
    p.store["tickers"] = json!([]);
    let mut e = Exec::default();
    e.handle(&request("buy $1000"), &mut p);
    assert_eq!(p.calls[0].2[0]["amount"], 10.);
    e.handle(&request("sell 50%bal"), &mut p);
    assert_eq!(p.calls[1].2[0]["amount"], 5.);
}
#[test]
fn linear_contract_size_and_native_position_extra_match_ts() {
    for contract in [0.01, 1000.] {
        let mut p = port();
        p.store["markets"][0]["contractSize"] = json!(contract);
        p.store["markets"][0]["precision"]["amount"] = json!(0.00000001);
        let mut e = Exec::default();
        e.handle(&request("buy $1000"), &mut p);
        assert_eq!(p.calls.len(), 1, "{:?}", p.events);
        assert_eq!(
            p.calls[0].2[0]["amount"],
            json!((0.02 / contract * 1e8_f64).round() / 1e8)
        );
    }
    let mut p = port();
    p.store["markets"][0]["contractSize"] = json!(0.01);
    p.store["positions"] =
        json!([{"symbol":"BTCUSDT","side":"long","contracts":2,"extra":{"contractsNative":1}}]);
    let mut e = Exec::default();
    e.handle(&request("sell 50%pos reduce"), &mut p);
    assert!(
        p.calls.is_empty(),
        "conflicting quantities must not choose the larger size"
    );
    assert_eq!(result(&p)["success"], false);
    assert!(
        result(&p)["error"]
            .as_str()
            .unwrap()
            .contains("Position size is unknown")
    );
    p.store["positions"][0]["extra"]["contractsNative"] = json!(200.0);
    e.handle(&request("sell 50%pos reduce"), &mut p);
    assert_eq!(p.calls[0].2[0]["amount"], 100.);
}
#[test]
fn multi_symbol_calls_are_sequential_and_ids_are_native_including_empty_results() {
    let (mut e, mut p) = run("buy BTC,ETH $100");
    assert_eq!(p.calls.len(), 1);
    e.complete(p.calls[0].0, Ok(json!(["real-1", "real-sl"])), &mut p);
    assert_eq!(p.calls.len(), 2);
    assert_eq!(p.calls[1].2[0]["symbol"], "ETHUSDT");
    e.complete(p.calls[1].0, Ok(json!([])), &mut p);
    assert_eq!(result(&p)["data"]["orderIds"], json!(["real-1", "real-sl"]));
}
#[test]
fn unknown_placement_stops_symbol_fanout_and_never_retries_but_explicit_chain_keeps_ts_parity() {
    let (mut e, mut p) = run("buy BTC,ETH $100");
    let token = p.calls[0].0;
    e.complete(
        token,
        Err(json!({"message":"lost","outcome":"unknown","partialOrderIds":["real"]})),
        &mut p,
    );
    e.complete(token, Ok(json!(["late"])), &mut p);
    assert_eq!(p.calls.len(), 1);
    assert_eq!(
        result(&p)["errorDetails"]["partialOrderIds"],
        json!(["real"])
    );
    for command in ["cancel; buy $100", "lev 5; buy $100"] {
        let (mut e, mut p) = run(command);
        e.complete(p.calls[0].0, Err(json!({"message":"refused"})), &mut p);
        assert_eq!(p.calls.len(), 2);
        assert_eq!(p.calls[1].1, "placeOrder");
    }
}
#[test]
fn fresh_snapshot_is_used_for_each_successor_and_scope_dispose_never_replays() {
    let (mut e, mut p) = run("buy BTC,ETH $100");
    p.store["tickers"][1]["last"] = json!(1000);
    e.complete(p.calls[0].0, Ok(json!(["first"])), &mut p);
    assert_eq!(p.calls[1].2[0]["amount"], 0.1);
    e.dispose();
    e.complete(p.calls[1].0, Ok(json!(["late"])), &mut p);
    assert!(p.events.iter().all(|(op, _)| op != "exec-result"));
}
#[test]
fn private_health_blocks_entry_but_not_reduce_or_absent_telemetry() {
    let mut p = port();
    p.store["socketHealth"] = json!({"privateInitialized":true,"privateHealthy":false});
    let mut e = Exec::default();
    e.handle(&request("buy $100"), &mut p);
    assert!(p.calls.is_empty());
    e.handle(&request("buy $100 reduce"), &mut p);
    assert_eq!(p.calls.len(), 1);
    p.store["socketHealth"]["privateInitialized"] = json!(false);
    e.handle(&request("buy $100"), &mut p);
    assert_eq!(p.calls.len(), 2);
}
#[test]
fn reduce_only_clamp_subtracts_resting_orders_and_preserves_other_venues() {
    let mut p = port();
    p.store["venue"] = json!("hyperliquid");
    p.store["positions"] = json!([{"symbol":"BTCUSDT","side":"long","contracts":0.01}]);
    p.store["orders"] = json!([{"symbol":"BTCUSDT","side":"sell","type":"limit","status":"open","amount":0.004,"price":49000}]);
    let mut e = Exec::default();
    e.handle(&request("sell $1000 at 49500 reduce"), &mut p);
    assert_eq!(p.calls[0].2[0]["amount"], 0.006);
    p.store["venue"] = json!("binance");
    e.handle(&request("sell $1000 at 49500 reduce"), &mut p);
    assert_eq!(p.calls[1].2[0]["amount"], 0.02);
}
#[test]
fn a_full_market_close_is_not_cut_by_resting_orders_where_measured() {
    let mut p = port();
    p.store["orders"] = json!([{"symbol":"BTCUSDT","side":"sell","type":"limit","status":"open","amount":0.004,"price":49000,"reduceOnly":true}]);
    let (unified, classic, absent) = (json!(true), json!(false), Value::Null);
    for (venue, account, mode, command, amount) in [
        ("bitget", &unified, "hedged", "close", 0.01),
        ("bitgetusdc", &unified, "hedged", "close", 0.01),
        ("bitget", &unified, "hedged", "close 80%", 0.006),
        ("bitget", &unified, "oneway", "close", 0.01),
        ("bitget", &unified, "oneway", "close 80%", 0.006),
        ("bitget", &classic, "oneway", "close", 0.006),
        ("bitget", &classic, "hedged", "close", 0.006),
        ("bitget", &absent, "hedged", "close", 0.006),
        ("bitunix", &classic, "hedged", "close", 0.01),
        ("bitunix", &classic, "hedged", "close 80%", 0.006),
        ("bitunix", &classic, "oneway", "close", 0.006),
        ("weex", &unified, "hedged", "close", 0.006),
    ] {
        p.store["venue"] = json!(venue);
        p.store["unifiedAccount"] = account.clone();
        p.store["positions"] =
            json!([{"symbol":"BTCUSDT","side":"long","contracts":0.01,"positionMode":mode}]);
        p.calls.clear();
        Exec::default().handle(&request(command), &mut p);
        let order = close_orders(&p.calls[0].2, &p.store).remove(0).unwrap();
        assert_eq!(order["amount"], amount, "{venue} {mode} {command}");
    }
    // Half a step of float noise in the position is still a full close.
    p.store["venue"] = json!("bitunix");
    p.store["positions"] =
        json!([{"symbol":"BTCUSDT","side":"long","contracts":0.0103,"positionMode":"hedged"}]);
    p.calls.clear();
    Exec::default().handle(&request("close"), &mut p);
    let order = close_orders(&p.calls[0].2, &p.store).remove(0).unwrap();
    assert_eq!(order["amount"], 0.01);
}
/// The cut is said before the smaller order goes, in `close`'s words (TEAL-1520).
#[test]
fn a_cut_reduce_order_says_so_before_it_goes() {
    let said = |p: &Port| -> Vec<Value> {
        let logs = p.events.iter().filter(|(op, _)| op == "exec-log");
        logs.map(|(_, data)| data["message"].clone()).collect()
    };
    let cut = |from: &str, to: &str| {
        json!(format!(
            "Reduced from {from} to {to}: 0.004 of your BTCUSDT position is reserved by 1 open close order"
        ))
    };
    let mut p = port();
    p.store["venue"] = json!("hyperliquid");
    p.store["positions"] = json!([{"symbol":"BTCUSDT","side":"long","contracts":0.01}]);
    p.store["orders"] = json!([{"symbol":"BTCUSDT","side":"sell","type":"limit","status":"open","amount":0.004,"price":49000}]);
    for (command, sent, expected) in [
        ("sell $500 reduce", vec![0.006], vec![cut("0.01", "0.006")]),
        // 0.006 is free: what fits keeps its size (TEAL-1534), and only the rest is cut.
        ("sell $250 reduce", vec![0.005], vec![]),
        ("sell $300 reduce", vec![0.006], vec![]),
        ("sell $350 reduce", vec![0.006], vec![cut("0.007", "0.006")]),
        ("sell $500", vec![0.01], vec![]),
    ] {
        p.calls.clear();
        p.events.clear();
        Exec::default().handle(&request(command), &mut p);
        let amounts: Vec<_> = p.calls.iter().map(|c| c.2[0]["amount"].clone()).collect();
        assert_eq!(amounts, sent, "{command}");
        assert_eq!(said(&p), expected, "{command}");
    }
    // Every rung above the resting order loses its size to it.
    p.calls.clear();
    p.events.clear();
    Exec::default().handle(
        &request("scale sell $1000 into 2 from 51000 to 52000 reduce taker"),
        &mut p,
    );
    assert_eq!(p.calls[0].1, "placeOrders", "{:?}", p.events);
    assert_eq!(said(&p).len(), 2);
    // Nothing rests: nothing is said.
    p.store["orders"] = json!([]);
    p.events.clear();
    Exec::default().handle(&request("sell $500 reduce"), &mut p);
    assert!(said(&p).is_empty());
}
#[test]
fn classified_noncrypto_refuses_and_innovation_remains_crypto() {
    let mut p = port();
    p.store["venue"] = json!("bybit");
    p.store["markets"][0]["info"] = json!({"symbolType":"stock","underlyingTicker":"COIN"});
    let mut e = Exec::default();
    e.handle(&request("buy $100"), &mut p);
    assert!(p.calls.is_empty());
    assert!(
        result(&p)["error"]
            .as_str()
            .unwrap()
            .contains("tokenized equity")
    );
    p.store["markets"][0]["info"]["symbolType"] = json!("innovation");
    e.handle(&request("buy $100"), &mut p);
    assert_eq!(p.calls.len(), 1);
}

#[test]
fn missing_classification_section_refuses_before_bybit_placement() {
    let mut p = port();
    p.store["venue"] = json!("bybit");
    p.store["instrumentClassificationsReady"] = json!(false);
    let mut e = Exec::default();
    e.handle(&request("buy $100"), &mut p);
    assert!(p.calls.is_empty());
    assert!(
        result(&p)["error"]
            .as_str()
            .unwrap()
            .contains("classification is not loaded")
    );
    p.store["instrumentClassificationsReady"] = json!(true);
    e.handle(&request("buy $100"), &mut p);
    assert_eq!(p.calls.len(), 1);
}
#[test]
fn hundredth_contracts_and_tiny_lots_do_not_collapse_size_to_zero() {
    let mut p = port();
    p.store["markets"][0]["precision"]["amount"] = json!(1e-8);
    p.store["markets"][0]["contractSize"] = json!(1000);
    let mut e = Exec::default();
    e.handle(&request("buy $1000"), &mut p);
    assert_eq!(p.calls[0].2[0]["amount"], 0.00002);
}

#[test]
fn a_base_prefix_is_not_an_explicit_market_symbol() {
    for text in ["buy ETHFI $5000", "buy BTCDOM $5000", "buy BTCX $5000"] {
        let (_, p) = run(text);
        assert!(p.calls.is_empty(), "{text}");
        assert_eq!(result(&p)["success"], false);
    }
    for text in ["buy ETH $5000", "buy ETHUSDT $5000", "buy ethusdt $5000"] {
        let (_, p) = run(text);
        assert_eq!(p.calls.len(), 1, "{text}");
        assert_eq!(p.calls[0].2[0]["symbol"], "ETHUSDT");
    }
    for text in ["cancel buys ETHFI", "lev 5 ETHFI", "cancel ETHFI"] {
        let (_, p) = run(text);
        assert!(p.calls.is_empty(), "{text}");
        assert_eq!(result(&p)["success"], false);
    }
}
#[test]
fn null_placement_is_unknown_and_stops_multi_symbol_fanout() {
    let (mut e, mut p) = run("buy BTC,ETH $100");
    e.complete(p.calls[0].0, Ok(Value::Null), &mut p);
    assert_eq!(p.calls.len(), 1);
    assert_eq!(result(&p)["success"], false);
    assert_eq!(result(&p)["errorDetails"]["outcome"], "unknown");
}
