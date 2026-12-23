//! TEAL-1108: a command of several requests answers for all of them, not for one.
use safe_cex_exec::{Exec, Host};
use serde_json::{Value, json};
const UNCONFIRMED: &str =
    "We couldn’t confirm this order. Check Open Orders and Positions before trying again.";
#[derive(Default)]
struct Port {
    expired: bool,
    store: Value,
    calls: Vec<(u64, String, Value)>,
    events: Vec<(String, Value)>,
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
}
fn position(symbol: &str, side: &str) -> Value {
    json!({"symbol":symbol,"side":side,"contracts":1,"entryPrice":1000})
}
fn order(id: &str) -> Value {
    json!({"id":id,"symbol":"BTCUSDT","status":"open","type":"limit","side":"buy","price":49000,"amount":1})
}
/// Two open positions on `side`, two open limit orders, two tradable symbols.
fn port(side: &str) -> Port {
    let market = |base: &str| json!({"symbol":format!("{base}USDT"),"base":base,"quote":"USDT","precision":{"amount":0.001,"price":0.5}});
    Port {
        store: json!({
            "venue":"binance",
            "markets":[market("BTC"), market("ETH")],
            "tickers":[{"symbol":"BTCUSDT","last":50000,"mark":50000},{"symbol":"ETHUSDT","last":2000,"mark":2000}],
            "balance":{"free":1000},
            "positions":[position("BTCUSDT", side), position("ETHUSDT", side)],
            "orders":[order("one"), order("two")],
        }),
        ..Default::default()
    }
}
type Reply = Result<Value, Value>;
fn placed(id: &str) -> Reply {
    Ok(json!([id]))
}
fn failed(message: &str, outcome: &str) -> Reply {
    Err(json!({"message":message,"outcome":outcome}))
}
/// Answers each call in turn; the time limit passes before the last answer when `expires`.
fn run_until(command: &str, replies: Vec<Reply>, expires: bool) -> Port {
    let mut p = port(if command.contains("shorts") {
        "short"
    } else {
        "long"
    });
    let mut e = Exec::default();
    e.handle(
        &json!({"symbol":"BTCUSDT","command":command,"reqId":"r"}),
        &mut p,
    );
    let last = replies.len() - 1;
    for (index, reply) in replies.into_iter().enumerate() {
        p.expired = expires && index == last;
        let token = p
            .calls
            .get(index)
            .unwrap_or_else(|| panic!("{command}: call {index}"))
            .0;
        e.complete(token, reply, &mut p);
    }
    p
}
fn run(command: &str, replies: Vec<Reply>) -> Port {
    run_until(command, replies, false)
}
fn result(p: &Port) -> &Value {
    let results: Vec<_> = p
        .events
        .iter()
        .filter(|(op, _)| op == "exec-result")
        .collect();
    assert_eq!(results.len(), 1, "{:?}", p.events);
    &results[0].1
}
fn error(p: &Port) -> &str {
    result(p)["error"].as_str().unwrap()
}
fn outcome(p: &Port) -> &Value {
    assert_eq!(result(p)["success"], false, "{}", result(p));
    &result(p)["errorDetails"]["outcome"]
}
const ENTRIES: [&str; 2] = ["buy BTC,ETH $100", "sell BTC,ETH $100"];
const CLOSES: [&str; 4] = [
    "close all",
    "close longs",
    "close shorts",
    "close longs 50%",
];

#[test]
fn an_entry_refused_after_an_accepted_one_never_reads_as_not_sent() {
    for command in ENTRIES {
        for refusal in ["notSent", "rejected"] {
            let p = run(
                command,
                vec![placed("real-1"), failed("no margin", refusal)],
            );
            assert_eq!(outcome(&p), "rejected", "{command} {refusal}");
            assert_eq!(
                error(&p),
                "Placed: BTCUSDT (order IDs real-1). Not placed: ETHUSDT (no margin)."
            );
            let details = &result(&p)["errorDetails"];
            assert_eq!(details["partialOrderIds"], json!(["real-1"]));
            assert_eq!(details["totalOrderCount"], 2);
            assert_eq!(details["failedOrderIndex"], 1);
            assert_eq!(details["elements"][0]["status"], "placed");
            assert_eq!(details["elements"][1]["status"], "notSent");
            assert_eq!(result(&p)["data"]["orderIds"], json!(["real-1"]));
        }
    }
}
#[test]
fn an_entry_lost_after_an_accepted_one_is_unknown_and_names_both() {
    for command in ENTRIES {
        let p = run(command, vec![placed("real-1"), failed("lost", "unknown")]);
        assert_eq!(outcome(&p), "unknown", "{command}");
        assert_eq!(
            error(&p),
            format!(
                "Placed: BTCUSDT (order IDs real-1). Not confirmed: ETHUSDT (lost). {UNCONFIRMED}"
            )
        );
        assert_eq!(result(&p)["data"]["orderIds"], json!(["real-1"]));
    }
}
#[test]
fn a_first_entry_failure_stops_the_rest_and_keeps_its_own_outcome() {
    for command in ENTRIES {
        for name in ["notSent", "rejected", "unknown"] {
            let p = run(command, vec![failed("first", name)]);
            assert_eq!(p.calls.len(), 1);
            assert_eq!(outcome(&p), name, "{command}");
            assert!(result(&p).get("data").is_none());
            assert!(error(&p).contains("BTCUSDT (first)"), "{}", error(&p));
            assert!(
                error(&p).contains("ETHUSDT (not attempted"),
                "{}",
                error(&p)
            );
        }
    }
}
#[test]
fn an_entry_that_cannot_be_prepared_after_an_accepted_one_never_reads_as_not_sent() {
    let mut p = port("long");
    let mut e = Exec::default();
    e.handle(
        &json!({"symbol":"BTCUSDT","command":"buy BTC,ETH $100","reqId":"r"}),
        &mut p,
    );
    p.store["markets"].as_array_mut().unwrap().pop();
    e.complete(p.calls[0].0, placed("real-1"), &mut p);
    assert_eq!(outcome(&p), "rejected");
    assert_eq!(
        result(&p)["errorDetails"]["partialOrderIds"],
        json!(["real-1"])
    );
}
#[test]
fn a_close_refused_beside_an_accepted_one_fails_and_names_each_position() {
    for command in CLOSES {
        let side = if command.contains("shorts") {
            "short"
        } else {
            "long"
        };
        for refusal in ["notSent", "rejected"] {
            for refused_first in [true, false] {
                let mut replies = vec![placed("real-1"), failed("no", refusal)];
                let (closed, open) = if refused_first {
                    replies.reverse();
                    ("ETHUSDT", "BTCUSDT")
                } else {
                    ("BTCUSDT", "ETHUSDT")
                };
                let p = run(command, replies);
                assert_eq!(p.calls.len(), 2, "{command}");
                assert_eq!(outcome(&p), "rejected", "{command}");
                assert_eq!(
                    error(&p),
                    format!(
                        "Closing: {closed} {side} (order IDs real-1). Not closed: {open} {side} (no)."
                    )
                );
                assert_eq!(
                    result(&p)["errorDetails"]["partialOrderIds"],
                    json!(["real-1"])
                );
            }
        }
    }
}
#[test]
fn a_lost_close_is_unknown_whatever_the_others_answered() {
    for command in CLOSES {
        for other in [
            placed("real-1"),
            failed("no", "notSent"),
            failed("no", "rejected"),
        ] {
            for lost_first in [true, false] {
                let mut replies = vec![other.clone(), failed("lost", "unknown")];
                if lost_first {
                    replies.reverse();
                }
                let p = run(command, replies);
                assert_eq!(outcome(&p), "unknown", "{command}");
                assert!(error(&p).ends_with(UNCONFIRMED), "{}", error(&p));
            }
        }
    }
}
#[test]
fn closes_that_were_all_refused_are_not_sent_only_when_every_one_was_not_sent() {
    for command in CLOSES {
        for (second, expected) in [("notSent", "notSent"), ("rejected", "rejected")] {
            let p = run(command, vec![failed("a", "notSent"), failed("b", second)]);
            assert_eq!(outcome(&p), expected, "{command}");
            assert_eq!(result(&p)["errorDetails"]["partialOrderCount"], 0);
        }
    }
}
#[test]
fn a_close_of_named_symbols_keeps_the_first_when_the_second_is_refused() {
    let p = run(
        "close BTC,ETH",
        vec![placed("real-1"), failed("no", "notSent")],
    );
    assert_eq!(outcome(&p), "rejected");
    assert_eq!(
        error(&p),
        "Closing: BTCUSDT long (order IDs real-1). Not closed: ETHUSDT long (no)."
    );
}
#[test]
fn a_bump_refused_beside_an_accepted_one_fails_and_names_each_order() {
    for refusal in ["notSent", "rejected"] {
        for refused_first in [true, false] {
            let mut replies = vec![Ok(json!([])), failed("no", refusal)];
            let (moved, kept) = if refused_first {
                replies.reverse();
                ("two", "one")
            } else {
                ("one", "two")
            };
            let p = run("bump +10", replies);
            assert_eq!(p.calls.len(), 2);
            assert_eq!(outcome(&p), "rejected");
            assert_eq!(
                error(&p),
                format!("Bumped: {moved}. Not bumped: {kept} (no).")
            );
            let details = &result(&p)["errorDetails"];
            assert_eq!(details["partialOrderIds"], json!([]));
            let row = &details["elements"][usize::from(refused_first)];
            assert_eq!(
                *row,
                json!({"index":usize::from(refused_first),"status":"applied","effect":"amend","targetOrderId":moved})
            );
        }
    }
}
#[test]
fn a_lost_bump_is_unknown_whatever_the_others_answered() {
    for other in [
        Ok(json!([])),
        failed("no", "notSent"),
        failed("no", "rejected"),
    ] {
        for lost_first in [true, false] {
            let mut replies = vec![other.clone(), failed("lost", "unknown")];
            if lost_first {
                replies.reverse();
            }
            let p = run("bump +10", replies);
            assert_eq!(outcome(&p), "unknown");
            assert!(error(&p).ends_with(UNCONFIRMED), "{}", error(&p));
        }
    }
}
#[test]
fn bumps_that_were_all_refused_are_not_sent_only_when_every_one_was_not_sent() {
    for (second, expected) in [("notSent", "notSent"), ("rejected", "rejected")] {
        let p = run(
            "bump +10",
            vec![failed("a", "notSent"), failed("b", second)],
        );
        assert_eq!(outcome(&p), expected);
    }
}
#[test]
fn a_command_whose_every_request_was_accepted_still_succeeds() {
    for command in ENTRIES
        .iter()
        .chain(CLOSES.iter())
        .chain(["bump +10"].iter())
    {
        let p = run(command, vec![placed("a"), placed("b")]);
        assert_eq!(result(&p)["success"], true, "{command}");
        assert!(result(&p).get("errorDetails").is_none(), "{command}");
    }
}
#[test]
fn the_time_limit_keeps_what_was_accepted_and_names_what_was_never_sent() {
    for command in ENTRIES.iter().chain(CLOSES.iter()) {
        let p = run_until(command, vec![placed("real-1")], true);
        assert_eq!(p.calls.len(), 1, "{command}");
        assert_eq!(outcome(&p), "unknown", "{command}");
        assert_eq!(result(&p)["data"]["orderIds"], json!(["real-1"]));
        assert!(error(&p).contains("ETHUSDT"), "{command}: {}", error(&p));
        assert_eq!(error(&p).matches("real-1").count(), 1, "{}", error(&p));
        assert_eq!(
            result(&p)["errorDetails"]["elements"][1]["status"],
            "notSent"
        );
        let p = run_until(command, vec![failed("no", "notSent")], true);
        assert_eq!(outcome(&p), "notSent", "{command}");
    }
    let p = run_until(
        "bump +10",
        vec![failed("a", "notSent"), Ok(json!([]))],
        true,
    );
    assert_eq!(outcome(&p), "unknown");
}

/// Both sides of one symbol, with a stop on the long.
fn hedged(command: &str, long_only: bool, replies: Vec<Reply>) -> Port {
    let mut p = port("long");
    let long = position("BTCUSDT", "long");
    p.store["positions"] = if long_only {
        json!([long])
    } else {
        json!([long, position("BTCUSDT", "short")])
    };
    p.store["orders"] = json!([{"id":"old","symbol":"BTCUSDT","status":"open","type":"stop_market","side":"sell","price":900,"amount":0}]);
    let mut e = Exec::default();
    e.handle(
        &json!({"symbol":"BTCUSDT","command":command,"reqId":"r"}),
        &mut p,
    );
    for (index, reply) in replies.into_iter().enumerate() {
        let token = p.calls[index].0;
        e.complete(token, reply, &mut p);
    }
    p
}
#[test]
fn a_two_sided_close_never_reads_as_not_sent_once_one_side_went_through() {
    let p = hedged(
        "close",
        false,
        vec![placed("real-1"), failed("no", "notSent")],
    );
    assert_eq!(outcome(&p), "rejected");
    assert_eq!(
        error(&p),
        "Closing: BTCUSDT long (order IDs real-1). Not closed: BTCUSDT short (no)."
    );
}
#[test]
fn a_break_even_never_reads_as_not_sent_once_the_old_stop_was_cancelled() {
    for (cancel, place, expected) in [
        (Ok(Value::Null), "notSent", "rejected"),
        (Ok(Value::Null), "rejected", "rejected"),
        (Ok(Value::Null), "unknown", "unknown"),
        (failed("no", "notSent"), "notSent", "notSent"),
        // Part of this refused cancel did take effect.
        (
            Err(
                json!({"message":"no","outcome":"rejected","elements":[{"index":0,"status":"applied","effect":"cancel","targetOrderId":"old"}]}),
            ),
            "notSent",
            "unknown",
        ),
    ] {
        let p = hedged("be", true, vec![cancel, failed("no stop", place)]);
        assert_eq!(outcome(&p), expected, "{place}: {}", result(&p));
    }
}
#[test]
fn a_command_refused_before_any_request_is_proven_not_sent() {
    let long = "x".repeat(20_000_000);
    for command in [
        "buy",
        "nuke sideways",
        "close long short",
        "be NOPE",
        long.as_str(),
    ] {
        let p = hedged(command, false, vec![]);
        assert!(p.calls.is_empty());
        assert_eq!(outcome(&p), "notSent", "{}", result(&p));
        assert_eq!(result(&p)["errorDetails"]["message"], result(&p)["error"]);
    }
}
#[test]
fn a_chain_never_reads_as_not_sent_once_an_earlier_step_went_out() {
    let bad = "be NOPE";
    for (chain, replies, expected) in [
        (format!("{bad}; {bad}"), vec![], "notSent"),
        (format!("wait 1s; {bad}"), vec![Ok(Value::Null)], "notSent"),
        (format!("buy $100; {bad}"), vec![placed("a")], "rejected"),
        (
            format!("buy $100; {bad}"),
            vec![failed("no", "notSent")],
            "notSent",
        ),
        (
            format!("buy $100; {bad}"),
            vec![failed("no", "rejected")],
            "rejected",
        ),
        (
            format!("buy $100; {bad}"),
            vec![failed("lost", "unknown")],
            "unknown",
        ),
        (
            format!("buy $100; {bad}"),
            vec![Err(json!({"message":"lost"}))],
            "unknown",
        ),
        (
            "buy $100; sell $100".into(),
            vec![failed("lost", "unknown"), failed("no", "rejected")],
            "unknown",
        ),
        // Nobody has waited for the `@` step yet.
        (format!("@buy $100; {bad}"), vec![], "unknown"),
    ] {
        let p = hedged(&chain, false, replies);
        assert_eq!(outcome(&p), expected, "{chain}: {}", result(&p));
    }
}
/// A macro button reads no reply, so only an `error` event reaches its trader.
#[test]
fn an_unconfirmed_order_is_also_an_error_event() {
    let shown = |command: &str, replies: Vec<Reply>| {
        let p = run(command, replies);
        let errors: Vec<_> = p.events.iter().filter(|(op, _)| op == "error").collect();
        assert!(errors.len() <= 1, "{command}: {errors:?}");
        if let Some((_, text)) = errors.first() {
            assert_eq!(text, error(&p), "{command}");
        }
        !errors.is_empty()
    };
    let commands = ENTRIES.iter().chain(&CLOSES).chain(&["bump +10"]);
    for command in commands {
        let lost = || failed("lost", "unknown");
        assert!(shown(command, vec![placed("a"), lost()]), "{command}");
        assert!(
            shown(command, vec![placed("a"), Err(json!({"message":"lost"}))]),
            "{command}: a missing outcome is unknown"
        );
        assert!(
            !shown(command, vec![placed("a"), failed("no", "rejected")]),
            "{command}: a refusal leaves nothing to check"
        );
    }
    for command in ["buy $100", "scale buy $300 into 3 from 49000 to 51000"] {
        assert!(shown(command, vec![failed("lost", "unknown")]), "{command}");
        assert!(
            shown(command, vec![Err(json!({"message":"lost"}))]),
            "{command}"
        );
        assert!(!shown(command, vec![failed("no", "notSent")]), "{command}");
    }
}
