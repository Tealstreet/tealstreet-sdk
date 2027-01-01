//! TEAL-1370: a write without an answer does not hold up stops, targets, closes and cancels
//! that need nothing from it. Orders that could open keep their place in the queue.
mod support;

use safe_cex_engine::test_support::Revocable;
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Notice, Outcome, Response, SocketId, TimerId,
    VenueError,
};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use std::collections::HashSet;
use support::*;

const CANCELLED: &str =
    r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#;
const WAITING: &str =
    r#"{"status":"ok","response":{"type":"order","data":{"statuses":["waitingForTrigger"]}}}"#;
const REFUSED: &str = r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Insufficient margin to place order. asset=0"}]}}}"#;
/// Hyperliquid's writes leave this far apart, whatever they are.
const GAP: f64 = 340.;

fn resting(oid: u64) -> String {
    json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":oid}}]}}})
        .to_string()
}

/// One engine on one clock, long 2 BTC, where only the test answers.
struct Run {
    e: Engine<Hyperliquid>,
    socket: SocketId,
    now: f64,
    timers: Vec<(TimerId, f64)>,
    writes: Vec<(f64, HttpRequest)>,
    reads: Vec<HttpRequest>,
    results: Vec<(u32, Result<String, VenueError>)>,
}
impl Run {
    fn new() -> Self {
        let (e, socket) = ready("disabled");
        let mut run = Self {
            e,
            socket,
            now: 2000.,
            timers: vec![],
            writes: vec![],
            reads: vec![],
            results: vec![],
        };
        run.show(
            json!({"coin":"BTC","oid":9,"side":"B","limitPx":"90","origSz":"1","sz":"1",
            "reduceOnly":false,"orderType":"Limit","tif":"Alo"}),
        );
        run.show(
            json!({"coin":"ETH","oid":8,"side":"B","limitPx":"90","origSz":"1","sz":"1",
            "reduceOnly":false,"orderType":"Limit","tif":"Alo"}),
        );
        run.reads.clear();
        run
    }
    /// The stream shows this order open.
    fn show(&mut self, row: Value) {
        let frame = json!({"channel":"orderUpdates","data":[{"order":row,"status":"open"}]});
        message(&mut self.e, self.socket, self.now, &frame.to_string());
        self.until(self.now);
    }
    fn collect(&mut self) {
        for action in prepared_now(&mut self.e) {
            match action {
                Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => self.timers.retain(|(id, _)| *id != timer),
                Action::Http(r) if r.url.ends_with("/exchange") => self.writes.push((self.now, r)),
                Action::Http(r) => self.reads.push(r),
                Action::Notice(Notice::CommandDone { command, result }) => {
                    self.results.push((command, Ok(result)));
                }
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    self.results.push((command, Err(error)));
                }
                _ => {}
            }
        }
    }
    fn until(&mut self, until: f64) {
        self.collect();
        for _ in 0..1024 {
            self.timers.sort_by(|a, b| b.1.total_cmp(&a.1));
            let Some((timer, at)) = self.timers.pop_if(|(_, at)| *at <= until) else {
                self.now = until;
                return;
            };
            self.now = self.now.max(at);
            self.e.handle(self.now, Event::TimerFired { timer });
            self.collect();
        }
        panic!("timers did not settle");
    }
    fn later(&mut self, ms: f64) {
        self.until(self.now + ms);
    }
    fn send(&mut self, command: Command) {
        self.e.handle_command(self.now, command, None).unwrap();
        self.until(self.now);
    }
    fn place(&mut self, command: u32, order: Value) {
        self.send(place(command, order));
    }
    fn answer(&mut self, write: usize, body: &str) {
        self.answer_status(write, 200, body);
    }
    fn answer_status(&mut self, write: usize, status: u16, body: &str) {
        let request = self.writes[write].1.id;
        let response = Response {
            status,
            headers: "",
            body,
        };
        self.e
            .handle(self.now, Event::HttpResponse { request, response });
        self.until(self.now);
    }
    fn action(&self, write: usize) -> Value {
        body(&self.writes[write].1)["action"].clone()
    }
    /// Each write in the order it left: what it is, its coin and its price or order.
    fn sent(&self) -> Vec<String> {
        (0..self.writes.len())
            .map(|write| {
                let action = self.action(write);
                let coin = |row: &Value| if row["a"] == 0 { "BTC" } else { "ETH" };
                match action["type"].as_str().unwrap() {
                    "order" => {
                        let row = &action["orders"][0];
                        let trigger = &row["t"]["trigger"];
                        let kind = trigger["tpsl"].as_str().unwrap_or("order");
                        let price = trigger["triggerPx"].as_str();
                        let price = price.unwrap_or(row["p"].as_str().unwrap());
                        format!("{kind} {} {price}", coin(row))
                    }
                    "cancel" => {
                        let row = &action["cancels"][0];
                        format!("cancel {} {}", coin(row), row["o"])
                    }
                    other => other.to_owned(),
                }
            })
            .collect()
    }
    fn result(&self, command: u32) -> Option<&Result<String, VenueError>> {
        let mut found = self.results.iter().filter(|(id, _)| *id == command);
        let result = found.next().map(|(_, result)| result);
        assert!(found.next().is_none(), "{command} ended twice");
        result
    }
    fn ok(&self, command: u32) -> &str {
        match self.result(command) {
            Some(Ok(result)) => result,
            other => panic!("{command}: {other:?}"),
        }
    }
    fn outcome(&self, command: u32) -> Option<Outcome> {
        self.result(command)?.as_ref().unwrap_err().outcome
    }
    /// No write ever repeats a nonce.
    fn nonces_differ(&self) {
        let nonces: HashSet<String> = (self.writes.iter())
            .map(|(_, write)| body(write)["nonce"].to_string())
            .collect();
        assert_eq!(nonces.len(), self.writes.len());
    }
    fn read(&mut self, wanted: &str) -> HttpRequest {
        let index = self.reads.iter().rposition(|read| kind(read) == wanted);
        self.reads.remove(index.expect(wanted))
    }
}
fn body(request: &HttpRequest) -> Value {
    serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
}
fn place(command: u32, order: Value) -> Command {
    Command::PlaceOrders {
        command,
        orders: vec![serde_json::from_value(order).expect("fixture order")],
    }
}
fn entry(coin: &str) -> Value {
    json!({"symbol":format!("{coin}-PERP"),"type":"limit","side":"buy","amount":1,"price":95})
}
fn trigger(coin: &str, kind: &str, price: f64) -> Value {
    json!({"symbol":format!("{coin}-PERP"),"type":kind,"side":"sell","amount":1,
        "price":price,"triggerPrice":price,"reduceOnly":true})
}
fn stop(coin: &str) -> Value {
    trigger(coin, "stop_market", 80.)
}
fn close(coin: &str, amount: f64) -> Value {
    json!({"symbol":format!("{coin}-PERP"),"type":"limit","side":"sell","amount":amount,
        "price":110,"reduceOnly":true})
}
fn cancel(command: u32, id: &str) -> Command {
    Command::CancelOrders {
        command,
        ids: vec![id.into()],
    }
}
fn amend(command: u32, id: &str, price: f64) -> Command {
    Command::AmendOrder {
        command,
        id: id.into(),
        price: Some(price),
        amount: None,
    }
}

#[test]
fn protection_passes_a_write_without_an_answer() {
    let target = trigger("BTC", "take_profit_market", 130.);
    for (command, sent) in [
        (place(2, stop("BTC")), "sl BTC 80"),
        (place(2, target), "tp BTC 130"),
        (place(2, close("BTC", 2.)), "order BTC 110"),
        (place(2, stop("ETH")), "sl ETH 80"),
        (place(2, close("ETH", 1.)), "order ETH 110"),
        (cancel(2, "8"), "cancel ETH 8"),
    ] {
        // Right behind the write, and long after it.
        for wait in [0., 5000.] {
            let mut run = Run::new();
            run.place(1, entry("BTC"));
            run.later(wait);
            let asked = run.now;
            run.send(command.clone());
            run.later(GAP);
            assert_eq!(run.sent(), ["order BTC 95", sent]);
            let late = run.writes[1].0 - asked;
            assert!(late <= if wait > 0. { 0. } else { GAP }, "{sent}: {late}");
            run.nonces_differ();
            assert!(run.results.is_empty());
        }
    }
}

#[test]
fn an_order_that_could_open_waits_for_every_write_before_it() {
    for coin in ["BTC", "ETH"] {
        let mut run = Run::new();
        run.place(1, entry("BTC"));
        run.place(2, entry(coin));
        run.place(3, stop("BTC"));
        run.later(10_000.);
        assert_eq!(run.sent(), ["order BTC 95", "sl BTC 80"]);
        run.answer(0, &resting(31));
        run.later(1000.);
        assert_eq!(run.sent().len(), 2, "the stop is unanswered too");
        run.answer(1, &resting(32));
        run.later(1000.);
        assert_eq!(run.sent()[2..], [format!("order {coin} 95")]);
    }
}

/// What depends on the unanswered write, or could repeat it, waits as before.
#[test]
fn what_depends_on_the_unanswered_write_waits_for_it() {
    let entry_with_stop = json!({"symbol":"BTC-PERP","type":"limit","side":"buy","amount":1,
        "price":95,"stopLoss":80});
    let mut open_stop = stop("ETH");
    open_stop["reduceOnly"] = json!(false);
    let sell = json!({"symbol":"BTC-PERP","type":"limit","side":"sell","amount":1,
        "price":120,"reduceOnly":true});
    for (first, second) in [
        // No position to protect or close yet, or more than the position shown.
        (place(1, entry("ETH")), place(2, stop("ETH"))),
        (place(1, entry("ETH")), place(2, close("ETH", 1.))),
        (place(1, entry("BTC")), place(2, close("BTC", 3.))),
        // A second stop, or a second close, while nobody knows about the first.
        (place(1, stop("BTC")), place(2, stop("BTC"))),
        (place(1, entry_with_stop), place(2, stop("BTC"))),
        (place(1, sell), place(2, close("BTC", 1.))),
        // A stop that could open, since it is not reduce-only.
        (place(1, entry("BTC")), place(2, open_stop)),
        // A cancel in the same coin.
        (place(1, entry("BTC")), cancel(2, "9")),
    ] {
        let mut run = Run::new();
        run.send(first);
        run.send(second);
        run.later(15_000.);
        assert_eq!(run.sent().len(), 1, "{:?}", run.sent());
        run.later(6000.);
        assert_eq!(run.outcome(1), Some(Outcome::Unknown));
        assert_eq!(run.sent().len(), 2, "it goes once the first has ended");
    }
}

/// A market close of the whole long, as the apps send it.
fn market_close(amount: f64) -> Value {
    json!({"symbol":"BTC-PERP","type":"market","side":"sell","amount":amount,"reduceOnly":true})
}

/// Hyperliquid itself keeps what passes from opening anything: it is told "reduce-only".
#[test]
fn whatever_passes_as_a_close_is_sent_as_reduce_only() {
    let mut whole = stop("BTC");
    whole["amount"] = json!(0);
    whole["reduceOnly"] = json!(false);
    for order in [
        close("BTC", 2.),
        close("ETH", 1.),
        market_close(2.),
        stop("BTC"),
        stop("ETH"),
        whole,
    ] {
        let mut run = Run::new();
        run.place(1, entry("BTC"));
        run.place(2, order.clone());
        run.later(GAP);
        assert_eq!(run.sent().len(), 2, "{order}");
        assert_eq!(run.action(1)["orders"][0]["r"], true, "{order}");
    }
}

/// Changed in #4944: this order used to wait, because Hyperliquid was not told about `close`; the
/// engine now marks it reduce-only.
#[test]
fn an_order_with_only_close_passes_as_a_reduce_only_close_does() {
    for (coin, amount, passes) in [("BTC", 2., true), ("BTC", 3., false), ("ETH", 1., true)] {
        for only_close in [false, true] {
            for kind in ["limit", "market"] {
                let mut order = close(coin, amount);
                order["type"] = json!(kind);
                if only_close {
                    order["reduceOnly"] = json!(false);
                    order["close"] = json!(true);
                }
                let mut run = Run::new();
                run.place(1, entry("BTC"));
                run.place(2, order.clone());
                run.later(10_000.);
                assert_eq!(run.sent().len(), if passes { 2 } else { 1 }, "{order}");
                run.answer(0, &resting(31));
                run.later(1000.);
                assert_eq!(run.sent().len(), 2, "{order}");
                assert_eq!(run.action(1)["orders"][0]["r"], true, "{order}");
            }
        }
    }
}

/// The first close filled, but nobody has heard yet: the store still shows the whole long.
/// Changed in #4944: the order with only `close` used to wait; it now goes out reduce-only.
#[test]
fn a_second_close_cannot_open_the_other_side_after_an_unheard_fill() {
    let mut only_close = close("BTC", 2.);
    only_close["reduceOnly"] = json!(false);
    only_close["close"] = json!(true);
    for (second, passes) in [
        (close("BTC", 2.), true),
        (only_close, true),
        // The same close again could be a second copy, though a market order leaves as a limit.
        (market_close(2.), false),
    ] {
        let mut run = Run::new();
        run.place(1, market_close(2.));
        run.later(1000.);
        run.place(2, second.clone());
        run.later(5000.);
        assert_eq!(run.sent().len(), if passes { 2 } else { 1 }, "{second}");
        for write in 0..run.sent().len() {
            assert_eq!(run.action(write)["orders"][0]["r"], true, "{second}");
        }
    }
}

/// Each answer ends its own command, whichever comes first, and nothing is sent again.
#[test]
fn a_late_answer_ends_its_own_command_only() {
    for stop_first in [true, false] {
        for refused in [false, true] {
            let mut run = Run::new();
            run.place(1, entry("BTC"));
            run.later(3000.);
            run.place(2, stop("BTC"));
            let first = if refused { REFUSED.into() } else { resting(31) };
            for write in if stop_first { [1, 0] } else { [0, 1] } {
                run.later(500.);
                if write == 1 {
                    run.answer(1, &resting(32));
                    assert_eq!(run.ok(2), r#"["32"]"#);
                    assert_eq!(run.result(1).is_some(), !stop_first);
                } else {
                    run.answer(0, &first);
                    assert_eq!(run.result(2).is_some(), stop_first);
                }
            }
            if refused {
                assert_eq!(run.outcome(1), Some(Outcome::Rejected));
                assert!(run.e.store().order("31").is_none());
            } else {
                assert_eq!(run.ok(1), r#"["31"]"#);
                assert_eq!(run.e.store().order("31").unwrap().price, 95.);
            }
            assert_eq!(run.e.store().order("32").unwrap().price, 80.);
            run.later(60_000.);
            assert_eq!(run.sent(), ["order BTC 95", "sl BTC 80"]);
            run.nonces_differ();
        }
    }
}

#[test]
fn a_write_that_times_out_ends_unknown_and_leaves_the_other_alone() {
    let mut run = Run::new();
    run.place(1, entry("BTC"));
    run.later(5000.);
    run.place(2, stop("BTC"));
    run.until(22_100.);
    assert_eq!(run.outcome(1), Some(Outcome::Unknown));
    assert!(run.result(2).is_none());
    // Its answer is too late: it ends nothing and shows nothing.
    run.answer(0, &resting(31));
    assert!(run.result(2).is_none() && run.e.store().order("31").is_none());
    run.answer(1, &resting(32));
    assert_eq!(run.ok(2), r#"["32"]"#);
    run.later(60_000.);
    assert_eq!(run.sent(), ["order BTC 95", "sl BTC 80"]);
}

/// The hold on a coin after a lost answer is the same with or without a stop beside it.
#[test]
fn a_stop_beside_a_lost_order_does_not_end_the_hold_on_its_coin() {
    let mut held = Vec::new();
    for beside in [false, true] {
        let mut run = Run::new();
        run.place(1, entry("BTC"));
        run.later(5000.);
        if beside {
            run.place(2, stop("BTC"));
        }
        run.until(22_100.);
        if beside {
            run.answer(1, &resting(32));
        }
        let sent = run.sent().len();
        run.place(3, entry("BTC"));
        run.later(500.);
        held.push(run.sent().len() == sent);
    }
    assert_eq!(held, [true, true]);
}

fn whole_stop() -> Value {
    json!({"coin":"BTC","oid":7,"side":"A","limitPx":"70","triggerPx":"80","origSz":"0","sz":"0",
        "reduceOnly":true,"orderType":"Stop Market","children":[],"isTrigger":true,
        "isPositionTpsl":true,"cloid":null})
}

/// New stop first, then the old one's cancel: that order stays, also around another write.
#[test]
fn a_stop_move_keeps_its_order_and_lets_other_protection_pass() {
    let mut run = Run::new();
    run.show(whole_stop());
    run.send(amend(1, "7", 75.));
    let read = run.read("orderStatus");
    let row = json!({"status":"order","order":{"order":whole_stop(),"status":"open"}});
    reply(&mut run.e, &read, 200, &row.to_string());
    run.later(1000.);
    assert_eq!(run.sent(), ["sl BTC 75"]);
    // Neither the old stop's cancel nor another stop in the coin; a close and another coin do.
    run.send(cancel(2, "7"));
    run.place(3, stop("BTC"));
    run.place(4, close("BTC", 2.));
    run.place(5, stop("ETH"));
    run.later(2000.);
    let first = ["sl BTC 75", "order BTC 110", "sl ETH 80"];
    assert_eq!(run.sent(), first);
    // The late answer finds the move. Its cancel still waits for a list, then for the coin.
    run.answer(0, WAITING);
    run.later(1000.);
    assert!(!run.sent().iter().any(|sent| sent.starts_with("cancel")));
    let mut new = whole_stop();
    new["oid"] = json!(12);
    new["triggerPx"] = json!("75");
    new["cloid"] = run.action(0)["orders"][0]["c"].clone();
    run.show(new);
    run.later(1000.);
    assert!(!run.sent().iter().any(|sent| sent.starts_with("cancel")));
    run.answer(1, &resting(33));
    run.later(1000.);
    assert!(run.result(2).is_none(), "it waits for the move");
    assert_eq!(run.sent()[3..], ["sl BTC 80"], "the second stop, as before");
    run.answer(3, &resting(34));
    run.later(1000.);
    assert_eq!(run.sent()[4..], ["cancel BTC 7"]);
    run.answer(4, CANCELLED);
    run.later(1000.);
    assert!(run.result(1).unwrap().is_ok(), "{:?}", run.result(1));
    assert_eq!(run.sent()[5..], ["cancel BTC 12"], "the moved stop");
    run.nonces_differ();
}

/// An amend that cancels first: the second half follows the first, beside the write that passed.
#[test]
fn a_cancel_and_replace_amend_finishes_beside_what_passed_it() {
    let mut target = whole_stop();
    target["origSz"] = json!("1");
    target["sz"] = json!("1");
    target["isPositionTpsl"] = json!(false);
    let mut run = Run::new();
    run.show(target.clone());
    run.send(amend(1, "7", 75.));
    // It is still reading: another coin's stop does not wait for that either.
    run.place(2, stop("ETH"));
    run.later(GAP);
    assert_eq!(run.sent(), ["sl ETH 80"]);
    let read = run.read("orderStatus");
    let row = json!({"status":"order","order":{"order":target,"status":"open"}});
    reply(&mut run.e, &read, 200, &row.to_string());
    run.later(1000.);
    assert_eq!(run.sent(), ["sl ETH 80", "cancel BTC 7"]);
    // The same order cannot be changed or cancelled meanwhile.
    run.send(amend(3, "7", 70.));
    assert_eq!(run.outcome(3), Some(Outcome::NotSent));
    run.send(cancel(4, "7"));
    run.later(1000.);
    assert_eq!(run.sent().len(), 2);
    run.answer(1, CANCELLED);
    run.later(GAP);
    assert_eq!(run.sent()[2..], ["sl BTC 75"]);
    run.answer(0, &resting(41));
    assert_eq!(run.ok(2), r#"["41"]"#);
    assert!(run.result(1).is_none());
    run.answer(2, &resting(42));
    assert!(run.ok(1).contains("42"));
}

#[test]
fn a_limit_amend_in_progress_lets_a_stop_pass_and_goes_on() {
    let mut run = Run::new();
    run.send(amend(1, "9", 85.));
    let read = run.read("orderStatus");
    run.place(2, stop("BTC"));
    run.later(GAP);
    assert_eq!(run.sent(), ["sl BTC 80"]);
    answer_order_status(&mut run.e, &read);
    run.later(100.);
    let book = run.read("l2Book");
    let depth = json!({"coin":"BTC","time":run.now,
        "levels":[[{"px":"99","sz":"1"}],[{"px":"101","sz":"1"}]]});
    reply(&mut run.e, &book, 200, &depth.to_string());
    run.later(1000.);
    assert_eq!(run.sent(), ["sl BTC 80", "batchModify"]);
    run.answer(0, &resting(32));
    assert_eq!(run.ok(2), r#"["32"]"#);
    assert!(run.result(1).is_none());
}

#[test]
fn at_most_four_trades_are_out_at_once() {
    let mut run = Run::new();
    run.place(1, entry("BTC"));
    run.place(2, stop("BTC"));
    run.place(3, trigger("BTC", "take_profit_market", 130.));
    run.place(4, close("BTC", 1.));
    // A target since 2026-12-30: a stop now shares the action of the stop before it, past the
    // trades between them (`batch_queued_placements`), so it would not be a fifth one.
    run.place(5, trigger("ETH", "take_profit_market", 230.));
    run.later(5000.);
    assert_eq!(run.sent().len(), 4);
    run.answer(2, &resting(33));
    run.later(GAP);
    assert_eq!(run.sent().len(), 5);
    assert_eq!(run.sent()[4], "tp ETH 230");
    run.nonces_differ();
}

/// No grid here. While a write has no answer, stops share an action past an order that must wait
/// for it, and that order still leaves (README, "Separate commands in one action").
#[test]
fn stops_share_past_a_waiting_order_on_an_account_without_a_grid() {
    let mut run = Run::new();
    run.place(1, entry("BTC"));
    run.place(2, stop("BTC"));
    run.place(3, entry("ETH"));
    run.place(4, stop("BTC"));
    run.later(GAP);
    assert_eq!(run.sent().len(), 2);
    assert_eq!(run.action(1)["orders"].as_array().unwrap().len(), 2);
    run.answer(
        1,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":31}},{"resting":{"oid":32}}]}}}"#,
    );
    assert_eq!((run.ok(2), run.ok(4)), (r#"["31"]"#, r#"["32"]"#));
    run.answer(0, &resting(30));
    run.later(GAP);
    assert_eq!(run.sent().len(), 3);
    assert_eq!(run.sent()[2], "order ETH 95");
}

/// Closes asked for together still share one action, as they do behind an answered write.
#[test]
fn closes_asked_for_together_leave_in_one_action() {
    let mut run = Run::new();
    run.place(1, entry("BTC"));
    run.place(2, close("BTC", 1.));
    run.place(3, close("ETH", 1.));
    run.later(GAP);
    assert_eq!(run.sent().len(), 2);
    assert_eq!(run.action(1)["orders"].as_array().unwrap().len(), 2);
    run.answer(
        1,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":31}},{"resting":{"oid":32}}]}}}"#,
    );
    assert_eq!((run.ok(2), run.ok(3)), (r#"["31"]"#, r#"["32"]"#));
    assert!(run.result(1).is_none());
}

/// Two closes of one position share an action too: neither is unanswered for the other.
#[test]
fn closes_of_one_position_share_an_action_beside_another_coins_write() {
    let mut run = Run::new();
    run.place(1, entry("ETH"));
    run.place(2, close("BTC", 1.));
    run.place(3, close("BTC", 1.));
    run.later(GAP);
    assert_eq!(run.sent().len(), 2);
    assert_eq!(run.action(1)["orders"].as_array().unwrap().len(), 2);
}

/// The host parks the account: it takes back its permission to send. Nothing new leaves, and
/// what was already sent still ends by its own answer.
#[test]
fn an_account_parked_with_two_writes_out_sends_nothing_more() {
    let mut run = Run::new();
    let authority = Revocable::default();
    for command in 1..=4 {
        let own = authority.authority();
        assert!(run.e.set_command_authority(run.now, command, own));
    }
    run.place(1, entry("BTC"));
    run.later(1000.);
    run.place(2, stop("BTC"));
    run.later(1000.);
    assert_eq!(run.sent().len(), 2);
    assert!(authority.revoke());
    run.place(3, entry("BTC"));
    run.place(4, stop("ETH"));
    run.later(1000.);
    assert_eq!(run.outcome(4), Some(Outcome::NotSent));
    run.answer(0, &resting(31));
    run.answer(1, &resting(32));
    run.later(1000.);
    assert_eq!((run.ok(1), run.ok(2)), (r#"["31"]"#, r#"["32"]"#));
    assert_eq!(run.outcome(3), Some(Outcome::NotSent));
    assert_eq!(run.sent(), ["order BTC 95", "sl BTC 80"]);
}

/// The engine ends a write itself on a 5xx, without asking the venue code.
#[test]
fn a_write_the_engine_ends_itself_leaves_the_other_and_the_queue_alone() {
    for write in [0, 1] {
        let mut run = Run::new();
        run.place(1, entry("BTC"));
        run.later(1000.);
        run.place(2, stop("BTC"));
        run.place(3, entry("ETH"));
        run.later(1000.);
        run.answer_status(write, 503, "");
        run.later(1000.);
        let (ended, other) = (write as u32 + 1, 2 - write as u32);
        assert_eq!(run.outcome(ended), Some(Outcome::Unknown));
        assert_eq!(run.sent().len(), 2);
        run.answer(1 - write, &resting(31));
        assert_eq!(run.ok(other), r#"["31"]"#);
        run.later(1000.);
        assert_eq!(run.sent()[2..], ["order ETH 95"]);
    }
}

/// A stop held back only by the ended write goes, though nothing else happens.
#[test]
fn a_stop_goes_once_the_engine_ends_the_like_stop_before_it() {
    let mut run = Run::new();
    run.place(1, stop("BTC"));
    run.later(1000.);
    run.place(2, stop("ETH"));
    run.place(3, trigger("BTC", "stop_market", 85.));
    run.later(1000.);
    assert_eq!(run.sent(), ["sl BTC 80", "sl ETH 80"]);
    run.answer_status(0, 503, "");
    run.later(1000.);
    assert_eq!(run.sent()[2..], ["sl BTC 85"]);
}

/// TEAL-1426: a cancel that still waits in the queue is not sent twice, and cancel all takes
/// the free orders, that one and the entry it waits behind.
#[test]
fn a_cancel_all_beside_waiting_writes_cancels_each_order_once() {
    let mut run = Run::new();
    run.show(
        json!({"coin":"BTC","oid":7,"side":"B","limitPx":"80","origSz":"1","sz":"1",
        "reduceOnly":false,"orderType":"Limit","tif":"Alo"}),
    );
    run.place(1, entry("BTC"));
    run.send(cancel(2, "9"));
    run.send(cancel(3, "9"));
    run.send(Command::CancelSymbolOrders {
        command: 4,
        symbol: "BTC-PERP".into(),
    });
    run.later(1000.);
    assert_eq!(run.sent(), ["order BTC 95"], "the coin's cancels wait");
    let placed = run.action(0)["orders"][0]["c"].clone();
    run.show(
        json!({"coin":"BTC","oid":31,"side":"B","limitPx":"95","origSz":"1","sz":"1",
        "reduceOnly":false,"orderType":"Limit","tif":"Gtc","cloid":placed}),
    );
    run.answer(0, &resting(31));
    let mut answered = 1;
    for _ in 0..20 {
        run.later(500.);
        while answered < run.writes.len() {
            let rows = run.action(answered)["cancels"].as_array().unwrap().len();
            let statuses = vec!["success"; rows];
            let body =
                json!({"status":"ok","response":{"type":"cancel","data":{"statuses":statuses}}});
            run.answer(answered, &body.to_string());
            answered += 1;
        }
    }
    let mut named: Vec<u64> = (1..run.writes.len())
        .flat_map(|write| run.action(write)["cancels"].as_array().unwrap().clone())
        .map(|row| row["o"].as_u64().unwrap())
        .collect();
    named.sort_unstable();
    assert_eq!(named, [7, 9, 31]);
    for command in 1..=4 {
        run.ok(command);
    }
    run.nonces_differ();
}

/// Cancels all of BTC, answers each cancel, and gives the orders those named and how it ended.
fn cancel_all(run: &mut Run, command: u32) -> (Vec<u64>, Result<String, VenueError>) {
    let before = run.writes.len();
    run.send(Command::CancelSymbolOrders {
        command,
        symbol: "BTC-PERP".into(),
    });
    let mut named = vec![];
    let mut answered = before;
    for _ in 0..40 {
        run.later(500.);
        while answered < run.writes.len() {
            let action = run.action(answered);
            let rows = action["cancels"].as_array().unwrap();
            named.extend(rows.iter().map(|row| row["o"].as_u64().unwrap()));
            let statuses = vec!["success"; rows.len()];
            let body =
                json!({"status":"ok","response":{"type":"cancel","data":{"statuses":statuses}}});
            run.answer(answered, &body.to_string());
            answered += 1;
        }
    }
    let end = run.results.iter().find(|(own, _)| *own == command);
    (named, end.expect("the cancel-all ended").1.clone())
}

/// An order that fills as it is placed gets no row. Hyperliquid's own word that it ended is enough,
/// whether that comes before or after the answer.
#[test]
fn a_cancel_all_knows_an_order_that_filled_at_once() {
    for told in ["before", "after", "never"] {
        let mut run = Run::new();
        run.place(1, entry("BTC"));
        let cloid = run.action(0)["orders"][0]["c"].clone();
        let end = json!({"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":31,
            "side":"B","limitPx":"95","origSz":"1","sz":"0","timestamp":2000,"cloid":cloid},
            "status":"filled","statusTimestamp":2000}]});
        let say = |run: &mut Run| {
            message(&mut run.e, run.socket, run.now, &end.to_string());
            run.until(run.now);
        };
        if told == "before" {
            say(&mut run);
        }
        let filled = json!({"filled":{"totalSz":"1","avgPx":"95","oid":31}});
        let body = json!({"status":"ok","response":{"type":"order","data":{"statuses":[filled]}}});
        run.answer(0, &body.to_string());
        if told == "after" {
            say(&mut run);
        }
        let (named, end) = cancel_all(&mut run, 2);
        assert_eq!(named, [9], "{told}");
        assert_eq!(end.is_ok(), told != "never", "{told}: {end:?}");
    }
}

/// What is left of a part-filled order is cancelled, and so is an edited one under its new ID.
#[test]
fn a_cancel_all_cancels_what_an_ended_order_id_does_not_cover() {
    let row = |oid: u64, left: &str| {
        json!({"coin":"BTC","oid":oid,"side":"B","limitPx":"95","origSz":"1","sz":left,
            "reduceOnly":false,"orderType":"Limit","tif":"Gtc"})
    };
    let mut run = Run::new();
    run.place(1, entry("BTC"));
    run.answer(0, &resting(31));
    run.show(row(31, "0.4"));
    let (mut named, end) = cancel_all(&mut run, 2);
    named.sort_unstable();
    assert_eq!(named, [9, 31]);
    assert!(end.is_ok(), "{end:?}");

    let mut run = Run::new();
    run.send(amend(1, "9", 85.));
    let read = run.read("orderStatus");
    answer_order_status(&mut run.e, &read);
    run.later(100.);
    let book = run.read("l2Book");
    let depth = json!({"coin":"BTC","time":run.now,
        "levels":[[{"px":"99","sz":"1"}],[{"px":"101","sz":"1"}]]});
    reply(&mut run.e, &book, 200, &depth.to_string());
    run.later(1000.);
    assert_eq!(run.sent(), ["batchModify"]);
    let gone = json!({"channel":"orderUpdates","data":[{"order":row(9, "1"),
        "status":"canceled","statusTimestamp":3000}]});
    message(&mut run.e, run.socket, run.now, &gone.to_string());
    run.until(run.now);
    run.answer(0, &resting(32));
    run.ok(1);
    let (named, end) = cancel_all(&mut run, 2);
    assert_eq!(named, [32]);
    assert!(end.is_ok(), "{end:?}");
}

/// An order the exchange has and our list lacks (TEAL-1215).
#[test]
fn a_cancel_all_asks_the_exchange_what_is_open() {
    use safe_cex_engine::test_support::cancel_all_with_an_empty_list;
    let (mut e, _) = ready("disabled");
    cancel_all_with_an_empty_list(&mut e, 2000., "BTC-PERP", |_| None)
        .asks_the_exchange("rontendOpenOrders");
}

/// What the extra look costs when the exchange's list shows nothing either (TEAL-1215).
#[test]
fn a_cancel_all_is_done_once_the_exchange_lists_nothing() {
    use safe_cex_engine::test_support::cancel_all_with_an_empty_list;
    let (mut e, _) = ready("disabled");
    cancel_all_with_an_empty_list(&mut e, 2000., "BTC-PERP", |r| {
        let body = r.body.as_deref()?;
        body.contains("rontendOpenOrders").then(|| "[]".to_owned())
    })
    .is_done_within(20.);
}

/// An order the exchange accepted and no list shows yet: a list without it doesn't make it done (TEAL-1215).
#[test]
fn a_cancel_all_never_calls_an_unlisted_order_done() {
    use safe_cex_engine::test_support::cancel_all_beside_an_unlisted_order;
    let (mut e, _) = ready("disabled");
    cancel_all_beside_an_unlisted_order(&mut e, 2000., Vec::new(), "BTC-PERP", "9001000001", |r| {
        let body = r.body.as_deref()?;
        body.contains("rontendOpenOrders").then(|| "[]".to_owned())
    })
    .cancels_by_id_first("9001000001");
}
