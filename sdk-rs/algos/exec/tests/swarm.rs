use safe_cex_exec::{Exec, Host};
use serde_json::{Value, json};
use std::collections::VecDeque;
const UNCONFIRMED: &str =
    "We couldn’t confirm this order. Check Open Orders and Positions before trying again.";
#[derive(Default)]
struct Port {
    expired: bool,
    store: Value,
    calls: Vec<(u64, String, Value)>,
    events: Vec<(String, Value)>,
    random: VecDeque<f64>,
}
impl Host for Port {
    fn snapshot(&self) -> Value {
        self.store.clone()
    }
    fn deadline_expired(&self) -> bool {
        self.expired
    }
    fn call(&mut self, t: u64, m: &str, a: Value) -> Result<(), Value> {
        self.calls.push((t, m.into(), a));
        Ok(())
    }
    fn emit(&mut self, o: &str, d: Value) {
        self.events.push((o.into(), d));
    }
    fn random(&mut self) -> Result<f64, String> {
        self.random.pop_front().ok_or("missing random".into())
    }
}
fn port() -> Port {
    Port {
        store: json!({"venue":"binance","markets":[{"symbol":"BTCUSDT","base":"BTC","quote":"USDT","precision":{"amount":0.001,"price":0.1}}],"tickers":[{"symbol":"BTCUSDT","last":50000}],"balance":{"free":1000},"positions":[],"orders":[]}),
        ..Default::default()
    }
}
fn req(command: &str, id: &str) -> Value {
    json!({"symbol":"BTCUSDT","command":command,"reqId":id})
}
fn result<'a>(p: &'a Port, id: &str) -> &'a Value {
    &p.events
        .iter()
        .rev()
        .find(|(op, d)| op == "exec-result" && d["reqId"] == id)
        .unwrap()
        .1
}
#[test]
fn equal_swarm_fires_every_slice_concurrently_and_spreads_the_lots_left_over() {
    let mut p = port();
    let mut e = Exec::default();
    e.handle(&req("swarm buy $500 into 3", "r"), &mut p);
    assert_eq!(p.calls.len(), 3);
    let sizes: Vec<_> = p
        .calls
        .iter()
        .map(|c| c.2[0]["amount"].as_f64().unwrap())
        .collect();
    assert_eq!(sizes, vec![0.004, 0.003, 0.003]);
    assert!(p.events.iter().all(|(op, _)| op != "exec-result"));
    for (i, id) in [(2, "third"), (0, "first"), (1, "second")] {
        e.complete(p.calls[i].0, Ok(json!([id])), &mut p);
    }
    assert_eq!(
        result(&p, "r")["data"]["orderIds"],
        json!(["first", "second", "third"])
    );
}
#[test]
fn irregular_weights_match_ts_distribution_and_keep_exact_total_after_rounding() {
    let mut p = port();
    p.random = vec![0., 0.9999999, 0.5].into();
    let mut e = Exec::default();
    e.handle(&req("swarm buy $600 into 3 irregular", "r"), &mut p);
    let sizes: Vec<_> = p
        .calls
        .iter()
        .map(|c| c.2[0]["amount"].as_f64().unwrap())
        .collect();
    assert_eq!(sizes, vec![0.003, 0.005, 0.004]);
}
#[test]
fn mixed_unknown_and_success_keep_only_fulfilled_native_ids_and_never_retry_failed_slice() {
    let mut p = port();
    let mut e = Exec::default();
    e.handle(&req("swarm sell $500 into 2", "r"), &mut p);
    let first = p.calls[0].0;
    e.complete(
        first,
        Err(json!({"message":"lost","outcome":"unknown"})),
        &mut p,
    );
    assert!(p.events.iter().all(|(op, _)| op != "exec-result"));
    e.complete(p.calls[1].0, Ok(json!(["real"])), &mut p);
    e.complete(first, Ok(json!(["late"])), &mut p);
    assert_eq!(p.calls.len(), 2);
    assert_eq!(result(&p, "r")["data"]["orderIds"], json!(["real"]));
    assert_eq!(result(&p, "r")["success"], false);
    assert!(p.events.iter().any(|(_, d)| d["message"]
        == format!(
            "Swarm partial: 1 placed (order IDs real), 1 BTCUSDT sell order(s) not confirmed. {UNCONFIRMED}"
        )));
}
/// A macro button sends no `reqId`, so only an `error` event reaches its trader.
#[test]
fn a_macro_swarm_shows_an_unconfirmed_order_once() {
    let errors = |answers: Vec<Result<Value, Value>>| {
        let mut p = port();
        let mut e = Exec::default();
        let command = format!("swarm buy $1000 into {}", answers.len());
        e.handle(&json!({"symbol":"BTCUSDT","command":command}), &mut p);
        for (i, answer) in answers.into_iter().enumerate() {
            e.complete(p.calls[i].0, answer, &mut p);
        }
        let shown = p.events.into_iter().filter(|(op, _)| op == "error");
        shown.map(|(_, text)| text).collect::<Vec<_>>()
    };
    assert_eq!(
        errors(vec![
            Ok(json!(["a"])),
            failed("lost", "unknown"),
            Ok(json!(["b"])),
        ]),
        [json!(format!(
            "Swarm partial: 2 placed (order IDs a, b), 1 BTCUSDT buy order(s) not confirmed. {UNCONFIRMED}"
        ))]
    );
    assert_eq!(
        errors(vec![failed("no", "notSent"), failed("lost", "unknown")]).len(),
        1
    );
    assert!(errors(vec![Ok(json!(["a"])), failed("no", "rejected")]).is_empty());
}
#[test]
fn all_failed_swarm_returns_failure_with_native_error_details() {
    let mut p = port();
    let mut e = Exec::default();
    e.handle(&req("swarm buy $500 into 2", "r"), &mut p);
    for i in 0..2 {
        e.complete(
            p.calls[i].0,
            Err(json!({"message":"lost","outcome":"unknown","partialOrderIds":["known"]})),
            &mut p,
        );
    }
    assert_eq!(result(&p, "r")["success"], false);
    assert_eq!(
        result(&p, "r")["errorDetails"]["partialOrderIds"],
        json!(["known"])
    );
    assert_eq!(p.calls.len(), 2);
}
#[test]
fn a_second_swarm_is_refused_whole_against_calls_from_first_payload() {
    let mut p = port();
    let mut e = Exec::default();
    e.handle(&req("swarm buy $5000 into 20", "one"), &mut p);
    assert_eq!(p.calls.len(), 20);
    e.handle(&req("swarm buy $5000 into 20", "two"), &mut p);
    assert_eq!(p.calls.len(), 20);
    assert_eq!(result(&p, "two")["success"], false);
}
/// A refused swarm sends nothing, so it must not say that its orders were made smaller.
#[test]
fn a_swarm_says_its_cuts_only_when_it_goes_out() {
    let said = |p: &Port| {
        let logs = p.events.iter().filter(|(op, _)| op == "exec-log");
        logs.filter(|(_, d)| d["message"].as_str().unwrap().starts_with("Reduced"))
            .count()
    };
    let mut p = port();
    p.store["venue"] = json!("hyperliquid");
    // The slices count each other, so only the last one is made smaller.
    p.store["positions"] = json!([{"symbol":"BTCUSDT","side":"long","contracts":0.1}]);
    p.store["orders"] = json!([{"symbol":"BTCUSDT","side":"sell","type":"limit","status":"open","amount":0.061,"price":49000}]);
    let mut e = Exec::default();
    e.handle(&req("swarm sell $2000 into 20 reduce", "first"), &mut p);
    assert_eq!((p.calls.len(), said(&p)), (20, 1));
    e.handle(&req("swarm sell $2000 into 20 reduce", "second"), &mut p);
    assert_eq!((p.calls.len(), said(&p)), (20, 1));
}
/// The slices of one swarm are in no order list yet, so each one counts for the next (TEAL-1534).
#[test]
fn a_reduce_swarm_counts_its_own_slices() {
    for (command, sizes, said, summary) in [
        (
            "swarm sell $400 into 4 reduce",
            vec![0.002, 0.002, 0.002, 0.002],
            vec![],
            "Swarm placed: 4 BTCUSDT sell order(s)",
        ),
        (
            "swarm sell $450 into 3 reduce",
            vec![0.003, 0.003, 0.002],
            vec![
                "Reduced from 0.003 to 0.002: 0.008 of your BTCUSDT position is reserved by 1 open close order and 2 earlier orders of this batch",
            ],
            "Swarm placed: 3 BTCUSDT sell order(s)",
        ),
        (
            "swarm sell $600 into 4 reduce",
            vec![0.003, 0.003, 0.002],
            vec![
                "Reduced from 0.003 to 0.002: 0.008 of your BTCUSDT position is reserved by 1 open close order and 2 earlier orders of this batch",
                "Order of 0.003 not sent: 0.01 of your BTCUSDT position is reserved by 1 open close order and 3 earlier orders of this batch",
            ],
            "Swarm partial: 3 placed, 1 failed",
        ),
    ] {
        let mut p = port();
        p.store["venue"] = json!("hyperliquid");
        p.store["positions"] =
            json!([{"symbol":"BTCUSDT","side":"long","contracts":0.01,"positionMode":"hedged"}]);
        p.store["orders"] = json!([{"symbol":"BTCUSDT","side":"sell","type":"limit","status":"open","amount":0.002,"price":49000,"reduceOnly":true}]);
        let mut e = Exec::default();
        e.handle(&req(command, "r"), &mut p);
        let sent: Vec<_> = p
            .calls
            .iter()
            .map(|c| c.2[0]["amount"].as_f64().unwrap())
            .collect();
        assert_eq!(sent, sizes, "{command}");
        for i in 0..p.calls.len() {
            e.complete(p.calls[i].0, Ok(json!([format!("id{i}")])), &mut p);
        }
        let logs: Vec<_> = p
            .events
            .iter()
            .filter(|(op, _)| op == "exec-log")
            .map(|(_, d)| d["message"].as_str().unwrap())
            .collect();
        assert_eq!(logs, [said, vec![summary]].concat(), "{command}");
        assert_eq!(result(&p, "r")["success"], true);
    }
}
#[test]
fn oversized_tiny_bad_symbol_and_bad_randomness_swarm_refuse_without_dispatch() {
    for text in [
        "swarm buy $1000 into 33",
        "swarm buy $1000 into 0",
        "swarm buy $1 into 3",
        "swarm buy $1000 into 3 ETHFI",
        "swarm buy $1000 into 3 irregular",
    ] {
        let mut p = port();
        let mut e = Exec::default();
        e.handle(&req(text, "r"), &mut p);
        assert!(p.calls.is_empty(), "{text}");
        assert_eq!(result(&p, "r")["success"], false);
    }
}
#[test]
fn swarm_waits_for_all_slices_before_driving_the_next_sequential_step() {
    let mut p = port();
    let mut e = Exec::default();
    e.handle(&req("swarm buy $500 into 2; lev 3", "r"), &mut p);
    e.complete(p.calls[0].0, Ok(json!(["one"])), &mut p);
    assert_eq!(p.calls.len(), 2);
    e.complete(p.calls[1].0, Ok(json!(["two"])), &mut p);
    assert_eq!(p.calls.len(), 3);
    assert_eq!(p.calls[2].1, "setLeverage");
}
#[test]
fn dispose_drops_swarm_completions_and_never_drives_a_later_write() {
    let mut p = port();
    let mut e = Exec::default();
    e.handle(&req("swarm buy $500 into 2; lev 3", "r"), &mut p);
    e.dispose();
    for i in 0..2 {
        e.complete(p.calls[i].0, Ok(json!(["late"])), &mut p);
    }
    assert_eq!(p.calls.len(), 2);
    assert!(p.events.iter().all(|(op, _)| op != "exec-result"));
}
#[cfg(feature = "options")]
#[test]
fn swarm_on_an_option_market_refuses_before_any_send_and_a_perp_still_splits() {
    // TEAL-426: the snapshot marks an option market `isOption` (AlgoStore::is_option).
    let mut p = port();
    let markets = p.store["markets"].as_array_mut().unwrap();
    markets.push(json!({"symbol":"BTC-27DEC26-100000-C","base":"BTC","quote":"USDT","precision":{"amount":0.01,"price":5},"isOption":true}));
    p.store["tickers"]
        .as_array_mut()
        .unwrap()
        .push(json!({"symbol":"BTC-27DEC26-100000-C","last":1200}));
    let mut e = Exec::default();
    e.handle(
        &req("swarm buy 10 into 3 BTC-27DEC26-100000-C", "option"),
        &mut p,
    );
    assert!(p.calls.is_empty());
    assert_eq!(result(&p, "option")["success"], false);
    assert!(
        result(&p, "option").to_string().contains(
            "Swarm isn’t available for options: BTC-27DEC26-100000-C is an option market."
        ),
        "{}",
        result(&p, "option")
    );
    e.handle(&req("swarm buy $500 into 3", "perp"), &mut p);
    assert_eq!(p.calls.len(), 3);
    assert!(p.calls.iter().all(|c| c.2[0]["symbol"] == "BTCUSDT"));
}

fn failed(message: &str, outcome: &str) -> Result<Value, Value> {
    Err(json!({"name":"Error","message":message,"outcome":outcome}))
}
/// Answers a swarm's orders in turn; with `expired`, its time limit passes before the last answer.
fn swarm_result(answers: Vec<Result<Value, Value>>, expired: bool) -> Value {
    let mut p = port();
    let mut e = Exec::default();
    let count = answers.len();
    e.handle(&req(&format!("swarm buy $1000 into {count}"), "r"), &mut p);
    for (i, answer) in answers.into_iter().enumerate() {
        assert!(p.events.iter().all(|(op, _)| op != "exec-result"));
        p.expired = expired && i + 1 == count;
        e.complete(p.calls[i].0, answer, &mut p);
    }
    assert_eq!(p.calls.len(), count, "nothing is sent again");
    result(&p, "r").clone()
}
fn statuses(result: &Value) -> Vec<&str> {
    let rows = result["errorDetails"]["elements"].as_array().unwrap();
    rows.iter().map(|r| r["status"].as_str().unwrap()).collect()
}
/// TEAL-1082: the first error used to speak for every order.
#[test]
fn a_lost_order_makes_the_swarm_unknown_whichever_order_failed_first() {
    let refused = || failed("refused", "notSent");
    let lost = || failed("lost", "unknown");
    for (answers, rows) in [
        (vec![refused(), lost()], ["notSent", "unknown"]),
        (vec![lost(), refused()], ["unknown", "notSent"]),
        (
            vec![refused(), Err(json!({"message":"lost"}))],
            ["notSent", "unknown"],
        ),
    ] {
        let result = swarm_result(answers, false);
        assert_eq!(result["success"], false);
        assert_eq!(result["errorDetails"]["outcome"], "unknown", "{result}");
        assert_eq!(result["errorDetails"]["message"], "lost");
        assert_eq!(statuses(&result), rows);
        assert_eq!(
            result["error"],
            format!("Swarm: 1 failed, 1 BTCUSDT buy order(s) not confirmed. {UNCONFIRMED}")
        );
    }
}
#[test]
fn a_swarm_is_not_sent_only_when_every_order_was_not_sent() {
    let all = swarm_result(vec![failed("a", "notSent"), failed("b", "notSent")], false);
    assert_eq!(all["error"], "Swarm: all orders failed to place");
    assert_eq!(all["errorDetails"]["outcome"], "notSent");
    assert_eq!(all["errorDetails"]["partialOrderCount"], 0);
    let mixed = swarm_result(vec![failed("a", "notSent"), failed("b", "rejected")], false);
    assert_eq!(mixed["errorDetails"]["outcome"], "rejected");
    // A refusal that still counts or names an order proves nothing about it.
    let mut counted = failed("part way", "notSent").unwrap_err();
    counted["partialOrderCount"] = json!(1);
    let counted = swarm_result(vec![failed("a", "notSent"), Err(counted)], false);
    assert_eq!(counted["errorDetails"]["outcome"], "unknown");
    let mut kept = failed("part way", "notSent").unwrap_err();
    kept["partialOrderIds"] = json!(["kept"]);
    let named = swarm_result(vec![failed("a", "notSent"), Err(kept)], false);
    assert_eq!(named["errorDetails"]["outcome"], "unknown");
    assert_eq!(named["errorDetails"]["partialOrderIds"], json!(["kept"]));
    assert_eq!(
        named["errorDetails"]["elements"][1]["error"]["partial"]["orderIds"],
        json!(["kept"])
    );
    assert!(
        named["error"]
            .as_str()
            .unwrap()
            .contains("(order IDs kept)")
    );
}
#[test]
fn an_accepted_order_survives_refused_and_lost_ones() {
    let refused = swarm_result(
        vec![
            failed("a", "notSent"),
            Ok(json!(["placed"])),
            failed("b", "notSent"),
        ],
        false,
    );
    assert_eq!(refused["success"], true);
    assert_eq!(refused["data"]["orderIds"], json!(["placed"]));
    assert_eq!(refused["errorDetails"]["outcome"], "rejected");
    assert_eq!(
        refused["errorDetails"]["partialOrderIds"],
        json!(["placed"])
    );
    assert_eq!(statuses(&refused), ["notSent", "placed", "notSent"]);
    let lost = swarm_result(
        vec![Ok(json!(["placed"])), failed("lost", "unknown")],
        false,
    );
    assert_eq!(lost["success"], false);
    assert_eq!(lost["data"]["orderIds"], json!(["placed"]));
    assert_eq!(lost["errorDetails"]["partialOrderIds"], json!(["placed"]));
    assert_eq!(lost["errorDetails"]["outcome"], "unknown");
    assert_eq!(lost["errorReported"], true, "it was already shown");
    assert!(refused.get("errorReported").is_none());
    // An accepted order without an ID cannot be a `placed` row, but it still counts.
    let nameless = swarm_result(vec![Ok(json!([])), failed("a", "notSent")], false);
    assert_eq!(nameless["errorDetails"]["outcome"], "rejected");
    assert_eq!(nameless["errorDetails"]["partialOrderCount"], 1);
    assert!(nameless["errorDetails"].get("elements").is_none());
}
#[test]
fn a_swarm_still_in_flight_at_its_time_limit_reports_every_order() {
    let refused = || failed("the reason", "notSent");
    let unsent = swarm_result(vec![refused(), refused()], true);
    assert_eq!(unsent["errorDetails"]["outcome"], "notSent");
    assert_eq!(
        unsent["error"],
        "Command reached its time limit. The swarm orders were not sent. the reason"
    );
    for answers in [
        vec![refused(), failed("lost", "unknown")],
        vec![failed("lost", "unknown"), refused()],
    ] {
        let lost = swarm_result(answers, true);
        assert_eq!(lost["errorDetails"]["outcome"], "unknown");
        assert_eq!(
            lost["error"],
            format!(
                "Command reached its time limit. The exchange confirmed 0 swarm order(s). 1 order(s) failed. 1 order(s) were not confirmed. {UNCONFIRMED}"
            )
        );
    }
    let placed = swarm_result(vec![refused(), Ok(json!(["placed"]))], true);
    assert_eq!(placed["success"], false);
    assert_eq!(placed["errorDetails"]["outcome"], "unknown");
    assert_eq!(placed["data"]["orderIds"], json!(["placed"]));
    let text = placed["error"].as_str().unwrap();
    assert_eq!(text.matches("placed").count(), 1, "named once: {text}");
}
