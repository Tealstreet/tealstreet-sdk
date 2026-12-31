//! TEAL-1292: BloFin has no working stop for a partly filled entry and drops it with the cancelled
//! rest, so a cancel gives the filled part a stop of its own first, and is sent only once BloFin
//! lists it.
#[allow(dead_code)]
mod support;
use safe_cex_engine::error::CANCEL_HELD;
use safe_cex_engine::{Action, Command, Event, HttpRequest, Method, Notice, Outcome, VenueError};
use serde_json::{Value, json};
use support::*;

/// A buy of 10 contracts with a stop at 55000 and a take profit at 65000.
fn entry(id: &str, filled: &str, state: &str) -> Value {
    json!({"instId":"BTC-USDT","orderCategory":"normal","orderId":id,"orderType":"limit",
        "side":"buy","marginMode":"isolated","positionSide":"net","size":"10","filledSize":filled,
        "price":"60000","state":state,"tpTriggerPrice":"65000","tpOrderPrice":"-1",
        "slTriggerPrice":"55000","slOrderPrice":"54900","slTriggerPriceType":"mark"})
}
fn bare(id: &str) -> Value {
    json!({"instId":"BTC-USDT","orderCategory":"normal","orderId":id,"orderType":"limit",
        "side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0",
        "price":"59000","state":"live"})
}
/// A stop BloFin lists. An entry's own names it (`sourceOrderId`, live 2026-12-27).
fn stop(id: &str, size: &str, trigger: &str, entry: &str) -> Value {
    json!({"instId":"BTC-USDT","tpslId":id,"sourceOrderId":entry,"side":"sell",
        "marginMode":"isolated","positionSide":"net","size":size,"state":"live",
        "slTriggerPrice":trigger,"slOrderPrice":"-1","reduceOnly":"true"})
}
fn list(rows: &[Value]) -> String {
    json!({"code":"0","data":rows}).to_string()
}
fn position(size: &str) -> String {
    list(&[
        json!({"instId":"BTC-USDT","positionSide":"net","marginMode":"isolated",
        "positions":size,"averagePrice":"60000","markPrice":"60000","leverage":"20"}),
    ])
}

struct Run {
    h: Harness,
    seen: usize,
}
impl Run {
    fn new(orders: &[Value]) -> Self {
        let mut h = Harness::new();
        h.open_private();
        h.modes();
        h.reply("account/positions", &position("4"));
        h.reply(
            "balances",
            r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#,
        );
        h.reply("orders-pending", &list(orders));
        if !orders.is_empty() {
            h.reply("orders-pending", &list(&[]));
        }
        for path in ["orders-tpsl-pending", "orders-algo-pending"] {
            h.reply(path, &list(&[]));
        }
        assert!(h.e.store().loaded().orders);
        h.pending.clear();
        Self { h, seen: 0 }
    }
    fn send(&mut self, command: Command) {
        self.seen = self.h.actions.len();
        self.h.handle(self.h.now + 1., Event::Command(command));
        self.h.collect();
    }
    fn cancel(&mut self, ids: &[&str]) {
        self.send(Command::CancelOrders {
            command: 90,
            ids: ids.iter().map(|id| (*id).into()).collect(),
        });
    }
    /// The one call now out, waiting through a pause for it.
    fn next(&mut self) -> HttpRequest {
        for _ in 0..4 {
            if let Some(index) = self
                .h
                .pending
                .iter()
                .position(|request| !request.url.contains("limit=100&") && self.ours(request))
            {
                return self.h.pending.remove(index);
            }
            assert!(
                self.wake(),
                "no call is out and none is due: {:?}",
                self.failure()
            );
        }
        panic!("no call went out");
    }
    fn ours(&self, request: &HttpRequest) -> bool {
        request.method == Method::Post || request.url.contains("instId=")
    }
    fn wake(&mut self) -> bool {
        let now = self.h.now;
        let due = self.h.actions[self.seen..]
            .iter()
            .filter_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms > now && *at_ms <= now + 1_000. => {
                    Some((*at_ms, *timer))
                }
                _ => None,
            })
            .min_by(|a, b| a.0.total_cmp(&b.0));
        let Some((at, timer)) = due else {
            return false;
        };
        self.h.handle(at, Event::TimerFired { timer });
        self.h.collect();
        true
    }
    fn read(&mut self, path: &str, body: &str) {
        let request = self.next();
        assert_eq!(request.method, Method::Get, "{}", request.url);
        assert!(request.url.contains(path), "{} is not {path}", request.url);
        self.h.respond(request, body);
    }
    /// The call itself fails, with no answer at all.
    fn lose_read(&mut self, path: &str) {
        let request = self.next();
        assert!(request.url.contains(path), "{} is not {path}", request.url);
        let (request, error) = (request.id, "connection reset");
        self.h
            .handle(self.h.now, Event::HttpFailed { request, error });
        self.h.collect();
    }
    /// The entry has filled 4 of 10, no other stop rests and the whole 4 is held.
    fn judged(&mut self) {
        self.read(
            "orders-pending?",
            &list(&[entry("13", "4", "partially_filled")]),
        );
        self.read("orders-tpsl-pending?", &list(&[]));
        self.read("account/positions?", &position("4"));
    }
    fn placement(&mut self) -> (HttpRequest, Value) {
        let request = self.next();
        assert!(request.url.ends_with("/order-tpsl"), "{}", request.url);
        let body = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        (request, body)
    }
    fn placed(&mut self, id: &str) -> Value {
        let (request, body) = self.placement();
        self.h.accept_tpsl(request, id);
        body
    }
    fn listed(&mut self, id: &str) {
        self.read(
            &format!("tpslId={id}"),
            &list(&[stop(id, "4", "55000", "")]),
        );
    }
    fn cancels(&mut self) -> (HttpRequest, Vec<String>) {
        let request = self.next();
        assert!(request.url.contains("/cancel-"), "{}", request.url);
        let body: Vec<Value> = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let ids = body
            .iter()
            .map(|row| {
                let id = row.get("orderId").or(row.get("tpslId"));
                id.unwrap().as_str().unwrap().to_owned()
            })
            .collect();
        (request, ids)
    }
    fn cancelled(&mut self, expected: &[&str]) {
        let (request, ids) = self.cancels();
        assert_eq!(ids, expected);
        let key = if request.url.ends_with("cancel-tpsl") {
            "tpslId"
        } else {
            "orderId"
        };
        let rows: Vec<_> = ids.iter().map(|id| json!({key:id,"code":"0"})).collect();
        self.h.respond(request, &list(&rows));
    }
    fn ended(&mut self, filled: &str, state: &str) {
        self.read("order-detail?", &list(&[entry("13", filled, state)]));
    }
    fn failure(&self) -> Option<VenueError> {
        self.h.failures.last().cloned()
    }
    fn done(&self) -> bool {
        self.h.actions[self.seen..]
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 90, .. })))
    }
    fn said(&self) -> String {
        self.h.actions[self.seen..]
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::Event(event)) if event.code == "order.partially_filled" => {
                    Some(event.message.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn posts(&self) -> usize {
        let posts = self.h.requests.iter();
        posts.filter(|(method, _)| *method == Method::Post).count()
    }
}
fn started() -> Run {
    let mut run = Run::new(&[entry("13", "4", "partially_filled")]);
    run.cancel(&["13"]);
    run
}

#[test]
fn the_filled_part_has_a_listed_stop_before_the_entry_is_cancelled() {
    let mut run = started();
    run.judged();
    let sent = run.placed("50");
    assert_eq!(sent["side"], "sell");
    assert_eq!(sent["size"], "4");
    assert_eq!(sent["reduceOnly"], "true");
    assert_eq!(sent["marginMode"], "isolated");
    assert_eq!(sent["slTriggerPrice"], "55000");
    // The attached stop's own source and execution price.
    assert_eq!(sent["slTriggerPriceType"], "mark");
    assert_eq!(sent["slOrderPrice"], "54900");
    assert!(sent.get("tpTriggerPrice").is_none());
    assert_eq!(run.posts(), 1, "the entry waits for the list");
    run.listed("50");
    run.cancelled(&["13"]);
    run.ended("4", "partially_canceled");
    assert!(run.done(), "{:?}", run.failure());
    assert!(
        run.said().contains("cancelled after 0.004 filled"),
        "{}",
        run.said()
    );
    assert!(
        run.said().contains("take profit was cancelled"),
        "{}",
        run.said()
    );
    assert_eq!(run.posts(), 2);
}

#[test]
fn an_accepted_stop_that_is_never_listed_holds_the_cancel() {
    let mut run = started();
    run.judged();
    run.placed("50");
    while run.failure().is_none() {
        run.read("tpslId=50", &list(&[]));
    }
    let error = run.failure().unwrap();
    assert!(error.message.contains(CANCEL_HELD), "{}", error.message);
    assert!(
        error.message.contains("may still be open"),
        "{}",
        error.message
    );
    // The accepted stop is named, never called refused.
    assert_eq!(error.outcome, None);
    assert_eq!(error.partial.unwrap().order_ids, ["50"]);
    assert_eq!(
        run.posts(),
        1,
        "the entry is not cancelled and no stop is sent again"
    );
}

#[test]
fn a_refused_stop_holds_that_cancel_and_the_other_orders_go() {
    let mut run = Run::new(&[entry("13", "4", "partially_filled"), bare("14")]);
    run.cancel(&["13", "14"]);
    run.cancelled(&["14"]);
    run.judged();
    let (request, _) = run.placement();
    run.h.respond(
        request,
        r#"{"code":"102037","msg":"SL trigger price should be lower","data":null}"#,
    );
    let error = run.failure().expect("the cancel was held");
    assert!(error.message.contains(CANCEL_HELD), "{}", error.message);
    assert!(
        error.message.contains("SL trigger price should be lower"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("Cancelled: BTCUSDT buy at 59000"),
        "{}",
        error.message
    );
    assert_eq!(run.posts(), 2);
    let status = run.h.e.store().order("13").unwrap().status;
    assert_eq!(status, safe_cex_engine::model::OrderStatus::Open);
}

#[test]
fn a_lost_stop_answer_holds_the_cancel_and_is_never_sent_again() {
    for status in [500, 429] {
        let mut run = started();
        run.judged();
        let (request, _) = run.placement();
        run.h.respond_status(request, status, "");
        let error = run.failure().expect("the cancel was held");
        assert!(
            error.message.contains(CANCEL_HELD),
            "{status}: {}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{status}");
        assert_eq!(run.posts(), 1, "{status}");
    }
}

#[test]
fn what_fills_during_the_cancel_gets_a_stop_too() {
    let mut run = started();
    run.judged();
    run.placed("50");
    run.listed("50");
    run.cancelled(&["13"]);
    run.ended("7", "partially_canceled");
    let sent = run.placed("51");
    assert_eq!(sent["size"], "3");
    assert_eq!(sent["slTriggerPrice"], "55000");
    assert!(run.done(), "{:?}", run.failure());
}

#[test]
fn a_refused_stop_for_the_late_fills_is_told_and_the_cancel_stands() {
    let mut run = started();
    run.judged();
    run.placed("50");
    run.listed("50");
    run.cancelled(&["13"]);
    run.ended("7", "partially_canceled");
    let (request, _) = run.placement();
    run.h
        .respond(request, r#"{"code":"102037","msg":"No","data":null}"#);
    assert!(run.said().contains("filled 0.003 more"), "{}", run.said());
    assert!(run.done(), "{:?}", run.failure());
}

#[test]
fn an_entry_that_fills_whole_meanwhile_keeps_only_its_own_stop() {
    for gone in [false, true] {
        let mut run = started();
        run.judged();
        run.placed("50");
        run.listed("50");
        if gone {
            let (request, _) = run.cancels();
            run.h.respond(
                request,
                r#"{"code":"1","msg":"","data":[{"orderId":"13","code":"1000","msg":"The order has been canceled"}]}"#,
            );
        } else {
            run.cancelled(&["13"]);
        }
        run.ended("10", "filled");
        // Its own stop takes a moment to be listed: the separate one waits.
        run.read(
            "orders-tpsl-pending?",
            &list(&[stop("50", "4", "55000", "")]),
        );
        let both = [
            stop("50", "4", "55000", ""),
            stop("60", "10", "55000", "13"),
        ];
        run.read("orders-tpsl-pending?", &list(&both));
        run.cancelled(&["50"]);
        // One that had filled before its cancel arrived is not reported cancelled (TEAL-1262).
        let filled = run.failure().map(|error| error.message);
        assert_eq!(run.done(), !gone, "{filled:?}");
        let text = "had already filled (0.01 of 0.01) before the cancel";
        assert_eq!(filled.is_some_and(|told| told.contains(text)), gone);
        assert_eq!(run.said(), "");
    }
}

#[test]
fn both_stops_stay_when_the_filled_entrys_own_stop_is_not_listed() {
    let mut run = started();
    run.judged();
    run.placed("50");
    run.listed("50");
    run.cancelled(&["13"]);
    run.ended("10", "filled");
    while !run.done() {
        run.read(
            "orders-tpsl-pending?",
            &list(&[stop("50", "4", "55000", "")]),
        );
    }
    assert!(
        run.said().contains("may still be open too"),
        "{}",
        run.said()
    );
    assert_eq!(run.posts(), 2, "the separate stop is not cancelled");
}

#[test]
fn an_unanswered_read_holds_the_cancel() {
    let mut run = started();
    while run.failure().is_none() {
        run.read(
            "orders-pending?",
            r#"{"code":"500","msg":"busy","data":null}"#,
        );
    }
    let error = run.failure().unwrap();
    assert!(error.message.contains(CANCEL_HELD), "{}", error.message);
    assert!(
        error.message.contains("BloFin did not say"),
        "{}",
        error.message
    );
    assert_eq!(run.posts(), 0);
}

#[test]
fn an_unfilled_entry_is_cancelled_with_no_stop() {
    let mut run = Run::new(&[entry("13", "0", "live")]);
    run.cancel(&["13"]);
    run.read("orders-pending?", &list(&[entry("13", "0", "live")]));
    run.cancelled(&["13"]);
    assert!(run.done(), "{:?}", run.failure());
}

#[test]
fn an_order_without_a_stop_is_cancelled_at_once() {
    let mut run = Run::new(&[bare("14")]);
    run.cancel(&["14"]);
    run.cancelled(&["14"]);
    assert!(run.done(), "{:?}", run.failure());
}

#[test]
fn cancel_anyway_and_a_stop_cancelled_with_its_entry_place_nothing() {
    let mut run = Run::new(&[entry("13", "4", "partially_filled")]);
    run.send(Command::CancelOrdersWithoutStop {
        command: 90,
        ids: vec!["13".into()],
    });
    run.cancelled(&["13"]);
    assert!(run.done(), "{:?}", run.failure());

    let mut run = Run::new(&[entry("13", "4", "partially_filled")]);
    run.cancel(&["13", "13__stop_loss"]);
    run.cancelled(&["13"]);
    assert!(run.done(), "{:?}", run.failure());
}

#[test]
fn the_separate_stop_is_never_larger_than_what_is_unprotected() {
    for (stops, held, size) in [
        (vec![stop("40", "1", "56000", "")], "4", Some("3")),
        (vec![stop("40", "1", "54000", "")], "4", Some("4")),
        (vec![stop("40", "4", "55000", "")], "4", None),
        // A whole-position stop is enough wherever it stands: it may be auto stop loss's.
        (vec![stop("40", "-1", "56000", "")], "4", None),
        (vec![stop("40", "-1", "54000", "")], "4", None),
    ] {
        let mut run = started();
        run.read(
            "orders-pending?",
            &list(&[entry("13", "4", "partially_filled")]),
        );
        run.read("orders-tpsl-pending?", &list(&stops));
        let request = run.next();
        if request.url.contains("account/positions?") {
            run.h.respond(request, &position(held));
            if let Some(size) = size {
                assert_eq!(run.placed("50")["size"], size, "{stops:?}");
                continue;
            }
        } else {
            run.h.pending.insert(0, request);
        }
        assert_eq!(size, None, "{stops:?}");
        run.cancelled(&["13"]);
        assert!(run.done(), "{:?}", run.failure());
    }
}

#[test]
fn a_cancel_made_elsewhere_says_the_filled_part_has_no_stop() {
    let push = |run: &mut Run| {
        let mut row = entry("13", "4", "partially_canceled");
        row["cancelSource"] = "user_canceled".into();
        let frame = json!({"arg":{"channel":"orders"},"data":[row]}).to_string();
        run.h.ws(&frame);
    };
    let mut run = Run::new(&[entry("13", "4", "partially_filled")]);
    push(&mut run);
    assert!(
        run.said().contains("The filled part has no stop"),
        "{}",
        run.said()
    );
    let told = run.said();
    push(&mut run);
    assert_eq!(run.said(), told, "said once");

    // A cancel that protected the part, or one the trader sent anyway, says nothing.
    let mut run = started();
    run.judged();
    run.placed("50");
    run.listed("50");
    run.cancelled(&["13"]);
    push(&mut run);
    assert!(!run.said().contains("has no stop"), "{}", run.said());
}

/// BloFin refuses a cancel as a whole, with no order rows (both seen live 2026-12-31), or by its row.
#[test]
fn a_refused_cancel_says_the_entry_is_still_open_and_its_separate_stop_stays() {
    for refusal in [
        r#"{"code":"152409","msg":"Signature verification failed"}"#,
        r#"{"code":"152006","msg":"Batch orders can be placed for up to 20 at once."}"#,
        r#"{"code":"1","msg":"","data":[{"orderId":"13","code":"152406","msg":"No permission"}]}"#,
    ] {
        let mut run = started();
        run.judged();
        run.placed("50");
        run.listed("50");
        let (request, _) = run.cancels();
        run.h.respond(request, refusal);
        let error = run.failure().expect("the cancel failed");
        for text in ["so it is still open", "A separate stop at 55000"] {
            assert!(error.message.contains(text), "{refusal}: {}", error.message);
        }
        // The order's own result is a refusal. The stop accepted before it is named beside it, so the
        // command as a whole is neither refused nor unknown.
        let rows = serde_json::to_value(error.elements.as_ref().unwrap()).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1, "{refusal}: {rows}");
        assert_eq!(rows[0]["status"], "notSent", "{refusal}: {rows}");
        assert_eq!(error.outcome, None, "{refusal}");
        assert_eq!(error.partial.unwrap().order_ids, ["50"], "{refusal}");
        assert_eq!(run.posts(), 2, "{refusal}");
    }
}

#[test]
fn a_read_whose_call_fails_is_asked_again() {
    let mut run = started();
    run.lose_read("orders-pending?");
    run.lose_read("orders-pending?");
    run.judged();
    run.placed("50");
    run.lose_read("tpslId=50");
    run.listed("50");
    run.cancelled(&["13"]);
    run.lose_read("order-detail?");
    run.ended("4", "partially_canceled");
    assert!(run.done(), "{:?}", run.failure());
    assert_eq!(run.posts(), 2, "one stop and one cancel");
}

#[test]
fn an_entry_the_list_leaves_out_is_read_by_its_own_id() {
    let mut run = started();
    // Just after a fill the list can miss the entry, and its own row can trail the stream.
    run.read("orders-pending?", &list(&[]));
    run.read(
        "order-detail?",
        r#"{"code":"102068","msg":"does not exist","data":null}"#,
    );
    let row = json!({"code":"0","data":entry("13", "0", "live")});
    run.read("order-detail?", &row.to_string());
    run.read("orders-tpsl-pending?", &list(&[]));
    run.read("account/positions?", &position("4"));
    assert_eq!(run.placed("50")["size"], "4");

    let mut run = started();
    run.read("orders-pending?", &list(&[]));
    run.read("order-detail?", &list(&[entry("13", "10", "filled")]));
    run.cancelled(&["13"]);
    assert!(run.done(), "{:?}", run.failure());
}
