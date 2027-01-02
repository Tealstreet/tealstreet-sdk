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
        store: json!({"venue":"binance","markets":[{"symbol":"BTCUSDT","base":"BTC","quote":"USDT","precision":{"amount":0.001,"price":0.5}}],"tickers":[{"symbol":"BTCUSDT","last":50000}],"balance":{"free":1000},"positions":[],"orders":[{"id":"low","symbol":"BTCUSDT","status":"open","type":"limit","side":"buy","price":49000,"amount":1,"reduceOnly":false,"lastUpdate":3},{"id":"high","symbol":"BTCUSDT","status":"open","type":"limit","side":"sell","price":51000,"amount":2,"reduceOnly":true,"lastUpdate":1},{"id":"mid","symbol":"BTCUSDT","status":"open","type":"limit","side":"buy","price":50000,"amount":3,"lastUpdate":2},{"id":"stop","symbol":"BTCUSDT","status":"open","type":"stop_market","side":"sell","price":48000},{"id":"elsewhere","symbol":"ETHUSDT","status":"open","type":"limit","side":"buy","price":2000}]}),
        ..Default::default()
    }
}
fn req(command: &str) -> Value {
    json!({"symbol":"BTCUSDT","command":command,"reqId":"r"})
}
fn run(command: &str) -> (Exec, Port) {
    let mut e = Exec::default();
    let mut p = port();
    e.handle(&req(command), &mut p);
    (e, p)
}
fn result(p: &Port) -> &Value {
    &p.events
        .iter()
        .rev()
        .find(|(o, _)| o == "exec-result")
        .unwrap()
        .1
}
#[test]
fn cancel_selectors_sort_only_open_limits_in_the_requested_scope() {
    for (command, id) in [
        ("x top 1", "high"),
        ("x bottom 1", "low"),
        ("x first 1", "high"),
        ("x last 1", "low"),
    ] {
        let (_, p) = run(command);
        let rows = p.calls[0].2[0].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], id);
    }
}
#[test]
fn cancel_range_and_side_stops_do_not_sweep_other_order_types() {
    let (_, p) = run("cancel from 48999 to 50001");
    assert_eq!(p.calls[0].2[0].as_array().unwrap().len(), 2);
    let (_, p) = run("cancel sell stops");
    assert_eq!(p.calls[0].2[0][0]["id"], "stop");
    assert_eq!(p.calls[0].2[0].as_array().unwrap().len(), 1);
}
#[test]
fn empty_selector_does_not_issue_empty_cancel_and_bad_scope_refuses() {
    let (_, p) = run("cancel from 1 to 2");
    assert!(p.calls.is_empty());
    assert_eq!(result(&p)["success"], true);
    for text in [
        "cancel top 2 ETHFI",
        "cancel top 0",
        "cancel from 61k to 62k",
    ] {
        let (_, p) = run(text);
        assert!(p.calls.is_empty());
        assert_eq!(result(&p)["success"], false);
    }
}
#[test]
fn bump_filters_side_and_top_count_and_keeps_amend_price_only() {
    let (_, p) = run("bump buy top 1 +0.26");
    assert_eq!(p.calls.len(), 1);
    let a = &p.calls[0].2[0];
    assert_eq!(a["order"]["id"], "mid");
    assert_eq!(a["update"], json!({"price":50000.5}));
    assert_eq!(a["order"]["amount"], 3);
}
#[test]
fn bump_catches_each_order_error_and_does_not_retry_unknown() {
    let (mut e, mut p) = run("bump +10");
    let t = p.calls[0].0;
    e.complete(
        t,
        Err(json!({"message":"lost","outcome":"unknown"})),
        &mut p,
    );
    assert_eq!(p.calls.len(), 2);
    e.complete(p.calls[1].0, Ok(json!([])), &mut p);
    assert_eq!(p.calls.len(), 3);
    e.complete(p.calls[2].0, Ok(json!([])), &mut p);
    e.complete(t, Ok(json!([])), &mut p);
    assert_eq!(p.calls.len(), 3);
    // TEAL-1108: a partial failure is a failure, and names every order.
    assert_eq!(result(&p)["success"], false);
    assert!(
        result(&p)["error"]
            .as_str()
            .unwrap()
            .starts_with("Bumped: high, mid. Not confirmed: low (lost).")
    );
}
#[test]
fn bump_legacy_side_flag_and_strict_amount_do_not_change_unrelated_orders() {
    let (_, p) = run("bump +10 --sells");
    assert_eq!(p.calls[0].2[0]["order"]["id"], "high");
    for command in ["bump 61k", "bump +5 ETHFI", "bump 0"] {
        let (_, p) = run(command);
        assert!(p.calls.is_empty());
        assert_eq!(result(&p)["success"], false);
    }
}
#[test]
fn scale_prepares_all_rungs_then_sends_one_native_batch_and_captures_native_ids() {
    let (mut e, mut p) = run("scale buy $300 into 3 from 49000 to 51000");
    assert_eq!(p.calls.len(), 1);
    assert_eq!(p.calls[0].1, "placeOrders");
    let orders = p.calls[0].2[0].as_array().unwrap();
    assert_eq!(orders.len(), 3);
    for (i, o) in orders.iter().enumerate() {
        assert_eq!(o["amount"], 0.002);
        assert_eq!(o["price"], 49000. + i as f64 * 1000.);
        assert_eq!(o["timeInForce"], "PostOnly");
    }
    e.complete(p.calls[0].0, Ok(json!(["one", "two", "three"])), &mut p);
    assert_eq!(
        result(&p)["data"]["orderIds"],
        json!(["one", "two", "three"])
    );
    assert!(
        p.events
            .iter()
            .any(|(_, d)| d["message"] == "Created orders one,two,three")
    );
}
#[test]
fn scale_taker_reduce_and_percent_sizing_preserve_the_selected_side() {
    let mut p = port();
    p.store["positions"] = json!([{"symbol":"BTCUSDT","side":"long","contracts":0.03}]);
    let mut e = Exec::default();
    e.handle(
        &req("scale sell 50% into 3 from 51000 to 52000 reduce taker"),
        &mut p,
    );
    let orders = p.calls[0].2[0].as_array().unwrap();
    assert_eq!(orders.len(), 3);
    for o in orders {
        assert_eq!(o["amount"], 0.005);
        assert_eq!(o["reduceOnly"], true);
        assert!(o.get("timeInForce").is_none());
    }
}
#[test]
fn scale_bounds_unknown_scope_bad_modifier_and_too_small_rungs_refuse_before_any_send() {
    for command in [
        "scale buy $300 into 129 from 49000 to 51000",
        "scale buy $300 into 0 from 49000 to 51000",
        "scale buy $300 into 1 from 49000 to 51000",
        "scale buy $300 into 3 from 49000 to 51000 ETHFI",
        "scale buy $300 into 3 from 49000 to 51000 cubic",
        "scale buy $1 into 3 from 49000 to 51000",
    ] {
        let (_, p) = run(command);
        assert!(p.calls.is_empty(), "{command}");
        assert_eq!(result(&p)["success"], false);
    }
}
#[test]
fn partial_scale_keeps_structured_effects_and_never_resends_batch_or_tail() {
    for outcome in [Value::Null, json!("unknown")] {
        let (mut e, mut p) = run("scale buy $300 into 3 from 49000 to 51000");
        let t = p.calls[0].0;
        let error = json!({"message":"partial","partialOrderIds":["native-one"],"failedOrderIndex":1,"totalOrderCount":3,"outcome":outcome});
        e.complete(t, Err(error.clone()), &mut p);
        e.complete(t, Ok(json!(["late"])), &mut p);
        assert_eq!(p.calls.len(), 1);
        assert_eq!(result(&p)["errorDetails"], error);
        assert_eq!(result(&p)["success"], false);
    }
}
#[test]
fn a_listed_market_named_ro_cannot_capture_the_reduce_filter() {
    let mut p = port();
    p.store["markets"]
        .as_array_mut()
        .unwrap()
        .push(json!({"symbol":"ROUSDT","base":"RO","quote":"USDT"}));
    let mut e = Exec::default();
    e.handle(&req("cancel sells ro"), &mut p);
    assert_eq!(p.calls[0].2[0][0]["symbol"], "BTCUSDT");
    assert_eq!(p.calls[0].2[0][0]["id"], "high");
}
#[cfg(feature = "options")]
#[test]
fn scale_on_an_option_market_refuses_before_any_send() {
    // TEAL-426: the snapshot marks an option market `isOption` (AlgoStore::is_option).
    let mut p = port();
    p.store["markets"][0]["isOption"] = json!(true);
    let mut e = Exec::default();
    e.handle(&req("scale buy $300 into 3 from 49000 to 51000"), &mut p);
    assert!(p.calls.is_empty());
    assert_eq!(result(&p)["success"], false);
    assert!(
        result(&p)
            .to_string()
            .contains("Scale isn’t available for options: BTCUSDT is an option market."),
        "{}",
        result(&p)
    );
}
fn amounts(command: &str, store: impl FnOnce(&mut Value)) -> Result<Vec<f64>, String> {
    let mut p = port();
    store(&mut p.store);
    Exec::default().handle(&req(command), &mut p);
    match p.calls.first() {
        Some((_, _, args)) => Ok(args[0]
            .as_array()
            .cloned()
            .unwrap_or_else(|| vec![args[0].clone()])
            .iter()
            .map(|order| order["amount"].as_f64().unwrap())
            .collect()),
        None => Err(result(&p)["error"].to_string()),
    }
}
/// The same rows as `ScaleCommand.test.ts`.
#[test]
fn scaled_orders_never_add_up_to_more_than_the_size_entered() {
    // 11 steps over 3 rows.
    let rows = amounts("scale buy $550 into 3 from 49000 to 51000", |_| {}).unwrap();
    assert_eq!(rows, [0.003, 0.003, 0.003]);
    for count in [2, 3, 4, 5, 7] {
        let command = format!("scale buy $983 into {count} from 49000 to 51000");
        let rows = amounts(&command, |_| {}).unwrap();
        assert_eq!(rows.len(), count);
        assert!(
            rows.iter().sum::<f64>() <= 983. / 50000.,
            "{count}: {rows:?}"
        );
    }
    // One that only reduces keeps the nearest step: 11 steps of a position over 3 rows.
    let long = |store: &mut Value| {
        store["positions"] = json!([{"symbol":"BTCUSDT","side":"long","contracts":0.011}]);
    };
    let rows = amounts("scale sell 100% into 3 from 51000 to 52000 reduce", long).unwrap();
    assert_eq!(rows, [0.004, 0.004, 0.004]);
}
#[test]
fn a_spot_buy_stop_is_sized_down_and_a_protective_stop_to_the_nearest_step() {
    let spot = |store: &mut Value| store["markets"][0]["isSpot"] = json!(true);
    let short = |store: &mut Value| {
        store["positions"] = json!([{"symbol":"BTCUSDT","side":"short","contracts":1}]);
    };
    // One and a half steps, a little over.
    let stop = "stop buy $76 at 51000";
    assert_eq!(amounts(stop, spot).unwrap(), [0.001]);
    assert_eq!(amounts(stop, short).unwrap(), [0.002]);
}
#[test]
fn a_reduce_only_spot_order_rounds_down_and_a_spot_stop_sell_to_the_nearest_step() {
    let spot = |store: &mut Value| store["markets"][0]["isSpot"] = json!(true);
    // A little over one and a half steps.
    for command in ["sell $78 reduce", "sell $78 at 51000 reduce", "buy $78"] {
        assert_eq!(amounts(command, spot).unwrap(), [0.001], "{command}");
    }
    assert_eq!(amounts("stop sell $78 at 49000", spot).unwrap(), [0.002]);
}
/// MEXC states its step in coins, while an order counts contracts of `contractSize` coins.
#[test]
fn a_mexc_order_is_sized_in_contracts() {
    let mexc = |contract: f64| {
        move |store: &mut Value| {
            store["venue"] = json!("mexc");
            store["markets"][0]["contractSize"] = json!(contract);
            store["markets"][0]["precision"]["amount"] = json!(contract);
            store["tickers"][0]["last"] = json!(1);
        }
    };
    let buy = |size: &str, contract| amounts(&format!("buy {size}"), mexc(contract));
    assert_eq!(buy("$59", 10.).unwrap(), [5.]);
    assert_eq!(buy("$59", 0.0001).unwrap(), [590_000.]);
    assert!(buy("$9", 10.).is_err());
    let rows = amounts("scale buy $119 into 3 from 0.5 to 1", mexc(10.)).unwrap();
    assert_eq!(rows, [3., 3., 3.]);
}

/// TEAL-1534: the rungs of one reduce ladder share the position.
#[test]
fn a_reduce_scale_counts_its_own_rungs() {
    for (command, sizes, cuts) in [
        (
            "scale sell $500 into 5 from 51000 to 52000 reduce",
            vec![0.002; 5],
            0,
        ),
        (
            "scale sell $600 into 4 from 51000 to 52000 reduce",
            vec![0.003, 0.003, 0.003, 0.001],
            1,
        ),
        // Dearest first changes nothing: the rungs count each other at any price.
        (
            "scale sell $900 into 6 from 52000 to 51000 reduce",
            vec![0.003, 0.003, 0.003, 0.001],
            3,
        ),
    ] {
        let mut p = port();
        p.store["venue"] = json!("hyperliquid");
        p.store["positions"] = json!([{"symbol":"BTCUSDT","side":"long","contracts":0.01}]);
        p.store["orders"] = json!([]);
        Exec::default().handle(&req(command), &mut p);
        assert_eq!((p.calls.len(), p.calls[0].1.as_str()), (1, "placeOrders"));
        let rungs = p.calls[0].2[0].as_array().unwrap();
        let sent: Vec<_> = rungs
            .iter()
            .map(|o| o["amount"].as_f64().unwrap())
            .collect();
        assert_eq!(sent, sizes, "{command}");
        let said = p.events.iter().filter(|(op, _)| op == "exec-log").count();
        assert_eq!(said, cuts, "{command}");
    }
}
