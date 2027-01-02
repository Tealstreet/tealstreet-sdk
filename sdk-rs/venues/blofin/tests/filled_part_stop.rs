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

/// TEAL-1292: the same stop while the entry still rests.
fn keep(run: &mut Run) {
    run.send(Command::CoverFilledPart {
        command: 90,
        id: "13".into(),
    });
}
fn ours(id: &str, size: &str, client: &Value) -> Value {
    let mut row = stop(id, size, "55000", "");
    row["clientOrderId"] = client.clone();
    row
}
/// The reads before a stop is placed. History is asked for once, and again when a stop is gone.
fn looked(run: &mut Run, filled: &str, stops: &[Value], history: Option<&[Value]>) {
    let row = entry("13", filled, "partially_filled");
    run.read("orders-pending?", &list(&[row]));
    run.read("orders-tpsl-pending?", &list(stops));
    if let Some(rows) = history {
        run.read("orders-tpsl-history?", &list(rows));
    }
    run.read("account/positions?", &position("10"));
}
fn resting() -> Run {
    Run::new(&[entry("13", "4", "partially_filled")])
}
/// Up to the first separate stop, for 4 of 10, listed. Its client ID.
fn kept(run: &mut Run) -> Value {
    keep(run);
    looked(run, "4", &[], Some(&[]));
    let sent = run.placed("50");
    assert_eq!(
        (&sent["size"], &sent["slTriggerPrice"]),
        (&json!("4"), &json!("55000"))
    );
    assert!(!run.done(), "a list shows it first");
    run.listed("50");
    assert!(run.done(), "{:?}", run.failure());
    assert_eq!(run.posts(), 1, "the entry is not cancelled");
    sent["clientOrderId"].clone()
}

#[test]
fn a_resting_entrys_filled_part_gets_one_stop_and_new_fills_only_theirs() {
    let mut run = resting();
    let client = kept(&mut run);
    let text = client.as_str().unwrap();
    assert_eq!(text.len(), 32);
    assert_eq!(&text[16..18], "f9");

    keep(&mut run);
    looked(&mut run, "4", &[ours("50", "4", &client)], None);
    assert!(run.done());
    assert_eq!(run.posts(), 1);

    keep(&mut run);
    looked(&mut run, "7", &[ours("50", "4", &client)], None);
    let sent = run.placed("51");
    assert_eq!(sent["size"], "3");
    assert_ne!(sent["clientOrderId"], client);
}

#[test]
fn a_separate_stop_the_trader_cancelled_is_never_put_back() {
    let mut run = resting();
    let client = kept(&mut run);
    let mut ended = ours("50", "4", &client);
    ended["state"] = "canceled".into();
    keep(&mut run);
    looked(&mut run, "4", &[], Some(std::slice::from_ref(&ended)));
    assert!(run.done());
    assert_eq!(run.posts(), 1);

    // Another client knows it from BloFin's history alone.
    let mut other = resting();
    keep(&mut other);
    looked(&mut other, "4", &[], Some(&[ended]));
    assert!(other.done());
    assert_eq!(other.posts(), 0);
}

#[test]
fn a_whole_position_stop_needs_no_separate_one() {
    let mut run = resting();
    keep(&mut run);
    let row = entry("13", "4", "partially_filled");
    run.read("orders-pending?", &list(&[row]));
    run.read(
        "orders-tpsl-pending?",
        &list(&[stop("60", "-1", "50000", "")]),
    );
    assert!(run.done());
    assert_eq!(run.posts(), 0);
}

#[test]
fn a_whole_filled_entrys_own_stop_replaces_the_separate_ones() {
    let mut run = resting();
    let client = kept(&mut run);
    for own in [false, true] {
        keep(&mut run);
        run.read("orders-pending?", &list(&[]));
        run.ended("10", "filled");
        let mut stops = vec![ours("50", "4", &client)];
        if own {
            stops.push(stop("70", "10", "55000", "13"));
        }
        run.read("orders-tpsl-pending?", &list(&stops));
        if own {
            run.cancelled(&["50"]);
        } else {
            run.read("account/positions?", &position("10"));
        }
        assert!(run.done(), "{:?}", run.failure());
        assert_eq!(run.posts(), 1 + usize::from(own));
    }
}

/// Up to a separate stop whose answer is lost. Its client ID.
fn lost() -> (Run, Value) {
    let mut run = resting();
    keep(&mut run);
    looked(&mut run, "4", &[], Some(&[]));
    let (request, sent) = run.placement();
    run.h.respond_status(request, 500, "");
    let error = run.failure().unwrap();
    assert!(!error.message.contains(CANCEL_HELD), "{}", error.message);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    (run, sent["clientOrderId"].clone())
}

#[test]
fn a_lost_separate_stop_is_sent_again_only_once_it_can_no_longer_land() {
    let (mut run, first) = lost();
    for _ in 0..2 {
        run.h.failures.clear();
        keep(&mut run);
        looked(&mut run, "4", &[], Some(&[]));
        let error = run.failure().expect("it may still land");
        assert_eq!(error.outcome, Some(Outcome::NotSent), "by this command");
        assert!(
            error.message.contains("may still be open"),
            "{}",
            error.message
        );
        assert!(!run.done());
        assert_eq!(run.posts(), 1);
    }
    run.h.now += 60_000.;
    keep(&mut run);
    looked(&mut run, "4", &[], Some(&[]));
    assert_ne!(run.placed("51")["clientOrderId"], first);
}

#[test]
fn a_lost_separate_stop_that_landed_or_may_be_left_out_is_never_sent_again() {
    for late in ["live", "canceled", "a full page of newer ones"] {
        let (mut run, client) = lost();
        let mut own = ours("50", "4", &client);
        own["state"] = late.into();
        let (listed, history) = match late {
            "live" => (vec![own], vec![]),
            "canceled" => (vec![], vec![own]),
            _ => {
                let mut other = stop("7", "4", "55000", "");
                other["state"] = "canceled".into();
                other["createTime"] = "9000000000000000".into();
                (vec![], vec![other; 100])
            }
        };
        for _ in 0..2 {
            run.h.now += 61_000.;
            keep(&mut run);
            looked(&mut run, "4", &listed, Some(&history));
            assert_eq!(run.done(), late.len() < 9, "{late}");
            assert_eq!(run.posts(), 1, "{late}");
        }
    }
}

/// The second of two separate stops for the same part.
fn twin(id: &str, client: &Value) -> Value {
    let client = format!("{}{id:0>6}", &client.as_str().unwrap()[..26]);
    ours(id, "4", &client.into())
}

#[test]
fn a_separate_stop_that_landed_late_leaves_one_that_covers_the_part() {
    for takes_over in [false, true] {
        let mut run = resting();
        let client = kept(&mut run);
        if takes_over {
            run = resting();
        }
        let before = run.posts();
        let traders = stop("60", "2", "56000", "");
        let both = [
            ours("50", "4", &client),
            twin("51", &client),
            traders.clone(),
        ];
        keep(&mut run);
        looked(&mut run, "4", &both, takes_over.then_some(&[][..]));
        let (request, ids) = run.cancels();
        assert!(ids == ["50"] || ids == ["51"], "{ids:?}");
        let rows = list(&[json!({"tpslId":ids[0],"code":"0"})]);
        run.h.respond(request, &rows);
        assert!(run.done(), "{:?}", run.failure());
        assert_eq!(run.posts(), before + 1);
        assert!(run.said().contains("The extra one was cancelled"));

        let index = usize::from(ids[0] == "50");
        let mut over = both[1 - index].clone();
        over["state"] = "canceled".into();
        keep(&mut run);
        let rows = [both[index].clone(), traders];
        looked(&mut run, "7", &rows, Some(&[over]));
        assert_eq!(run.placed("70")["size"], "3");
    }
}

#[test]
fn the_filled_part_keeps_its_stop() {
    for wait in [1_000., 61_000.] {
        let mut run = resting();
        let client = kept(&mut run);
        let both = [ours("50", "4", &client), twin("51", &client)];
        keep(&mut run);
        looked(&mut run, "4", &both, None);
        let (request, ids) = run.cancels();
        let rows = list(&[json!({"tpslId":ids[0],"code":"0"})]);
        run.h.respond(request, &rows);
        assert!(run.done(), "{:?}", run.failure());

        // The one that was to stay goes too, right after or much later.
        let mut ended = both.map(|mut own| {
            own["state"] = "canceled".into();
            own
        });
        run.h.now += wait;
        keep(&mut run);
        looked(&mut run, "4", &[], Some(&ended));
        if wait > 60_000. {
            assert!(run.done(), "{:?}", run.failure());
            let text =
                "0.004 of your BTCUSDT order has filled and has no stop. Place a stop for 0.004.";
            assert_eq!(run.said(), text);
            keep(&mut run);
            looked(&mut run, "4", &[], None);
            assert!(run.done() && run.said().is_empty(), "once");
            continue;
        }
        let sent = run.placed("52");
        assert_eq!(sent["size"], "4");
        run.listed("52");
        assert!(run.done(), "{:?}", run.failure());

        // Once only: the trader takes that one back too.
        let posts = run.posts();
        ended[0] = ours("52", "4", &sent["clientOrderId"]);
        ended[0]["state"] = "canceled".into();
        keep(&mut run);
        looked(&mut run, "4", &[], Some(&ended));
        assert!(run.done(), "{:?}", run.failure());
        assert_eq!(run.posts(), posts);
    }
}

#[test]
fn the_filled_part_beside_a_smaller_position_waits_for_the_history() {
    for end in ["effective", "canceled", "canceled late", "none"] {
        let mut run = resting();
        let client = kept(&mut run);
        let rows: Value = serde_json::from_str(&position("10")).unwrap();
        let frame = json!({"arg":{"channel":"positions"},"data":rows["data"]});
        run.h.ws(&frame.to_string());
        let both = [ours("50", "4", &client), twin("51", &client)];
        keep(&mut run);
        looked(&mut run, "4", &both, None);
        let (request, ids) = run.cancels();
        let rows = list(&[json!({"tpslId":ids[0],"code":"0"})]);
        run.h.respond(request, &rows);
        assert!(run.done(), "{:?}", run.failure());
        let posts = run.posts();

        // The trader closes 6 of 10, and the history says nothing of the other one yet.
        let look = |run: &mut Run, wait: f64, history: Option<&[Value]>| {
            run.h.now += wait;
            run.h.failures.clear();
            keep(run);
            run.read(
                "orders-pending?",
                &list(&[entry("13", "4", "partially_filled")]),
            );
            run.read("orders-tpsl-pending?", &list(&[]));
            if let Some(rows) = history {
                run.read("orders-tpsl-history?", &list(rows));
            }
            // Asked for once a stop has fired. This one would let another be placed.
            if run.h.pending.iter().any(|r| r.url.contains(PRICE)) {
                run.read(PRICE, &price("56000"));
            }
            run.read("account/positions?", &position("4"));
        };
        look(&mut run, 1_000., Some(&[]));
        assert_eq!(run.failure().unwrap().outcome, Some(Outcome::NotSent));
        assert!(run.said().is_empty());

        let is_late = matches!(end, "canceled late" | "none");
        let history: Vec<_> = both
            .iter()
            .filter(|own| end != "none" || own["tpslId"] == ids[0])
            .map(|own| {
                let mut own = own.clone();
                let is_taken = own["tpslId"] == ids[0];
                let state = if is_taken { "canceled" } else { end };
                own["state"] = state.trim_end_matches(" late").into();
                own
            })
            .collect();
        look(
            &mut run,
            if is_late { 61_000. } else { 5_000. },
            Some(&history),
        );
        if end == "canceled" {
            assert_eq!(run.placed("52")["size"], "4");
            continue;
        }
        assert!(run.done(), "{end}: {:?}", run.failure());
        assert_eq!(run.said().contains("has no stop"), is_late, "{end}");
        let again = (end == "none").then_some(&history[..]);
        look(&mut run, 1_000., again);
        assert!(run.done() && run.said().is_empty(), "{end}: once");
        assert_eq!(run.posts(), posts, "{end}");
    }
}

#[test]
fn a_late_separate_stop_goes_after_its_entry_or_position_has_ended() {
    for (state, filled, held, expected) in [
        ("partially_canceled", "4", "4", 1),
        ("partially_canceled", "4", "0", 2),
        ("filled", "10", "10", 0),
        ("filled", "10", "0", 2),
    ] {
        let mut run = resting();
        let client = kept(&mut run);
        let rows: Value = serde_json::from_str(&position(held)).unwrap();
        let frame = json!({"arg":{"channel":"positions"},"data":rows["data"]});
        run.h.ws(&frame.to_string());
        keep(&mut run);
        run.read("orders-pending?", &list(&[]));
        run.ended(filled, state);
        let both = [ours("50", "4", &client), twin("51", &client)];
        run.read("orders-tpsl-pending?", &list(&both));
        run.read("account/positions?", &position(held));
        if expected > 0 {
            assert_eq!(run.cancels().1.len(), expected, "{state} {held}");
        } else {
            assert!(run.done(), "{:?}", run.failure());
        }
    }
}

#[test]
fn a_new_fill_gets_its_stop_while_an_earlier_one_is_unknown() {
    let (mut run, _) = lost();
    keep(&mut run);
    looked(&mut run, "7", &[], Some(&[]));
    assert_eq!(run.placed("51")["size"], "3");
}

fn edit(run: &mut Run, price: f64) {
    run.h.e.store_mut().update_ticker("BTCUSDT", |t| {
        t.mark = 60010.0;
        t.last = 60005.0;
        t.index = 60000.0;
    });
    run.send(Command::AmendOrder {
        command: 90,
        id: "13__stop_loss".into(),
        price: Some(price),
        amount: None,
    });
}
fn looked_for_edit(run: &mut Run, stops: &[Value]) {
    let row = entry("13", "4", "partially_filled");
    run.read("orders-pending?", &list(&[row]));
    run.read("orders-tpsl-pending?", &list(stops));
    run.read("account/positions?", &position("4"));
}

#[test]
fn a_stop_edit_protects_the_filled_part_before_it_re_places_the_entry() {
    let mut run = resting();
    edit(&mut run, 56000.);
    looked_for_edit(&mut run, &[]);
    let sent = run.placed("50");
    assert_eq!(
        (&sent["size"], &sent["slTriggerPrice"]),
        (&json!("4"), &json!("56000"))
    );
    run.listed("50");
    run.cancelled(&["13"]);
    run.ended("4", "canceled");
    let request = run.next();
    assert!(request.url.ends_with("/batch-orders"), "{}", request.url);
    let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        (&body[0]["size"], &body[0]["slTriggerPrice"]),
        (&json!("6"), &json!("56000"))
    );
}

#[test]
fn a_refused_stop_leaves_the_edit_unsent() {
    let mut run = resting();
    edit(&mut run, 56000.);
    looked_for_edit(&mut run, &[]);
    let (request, _) = run.placement();
    run.h.respond(
        request,
        r#"{"code":"102037","msg":"SL trigger price should be lower","data":null}"#,
    );
    let error = run.failure().expect("the edit was held");
    assert!(
        error.message.contains("Your stop was not changed"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("SL trigger price should be lower"),
        "{}",
        error.message
    );
    assert_eq!(run.posts(), 1);
}

#[test]
fn a_stop_edit_moves_the_separate_stop_with_it() {
    let mut run = resting();
    let client = kept(&mut run);
    let row = ours("50", "4", &client);
    let frame = json!({"arg":{"channel":"orders-algo"},"data":[row]});
    run.h.ws(&frame.to_string());
    edit(&mut run, 56000.);
    looked_for_edit(&mut run, &[row]);
    let request = run.next();
    assert!(request.url.ends_with("/amend-tpsl"), "{}", request.url);
    let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        (&body["tpslId"], &body["newSlTriggerPrice"]),
        (&json!("50"), &json!("56000"))
    );
    run.h.respond(
        request,
        r#"{"code":"0","data":{"tpslId":"50","code":"0","msg":null}}"#,
    );
    let mut moved = ours("50", "4", &client);
    moved["slTriggerPrice"] = "56000".into();
    run.read("tpslId=50", &list(&[moved]));
    run.cancelled(&["13"]);
    run.ended("4", "canceled");
    // Refused, so the original goes back: the moved stop is not mistaken for a replacement.
    let request = run.next();
    run.h.respond_batch(
        request,
        r#"{"code":"1","msg":"All operations failed","data":[{"orderId":"0","code":"102014","msg":"trigger refused"}]}"#,
    );
    let restore = run.next();
    assert!(restore.url.ends_with("/batch-orders"), "{}", restore.url);
    let body: Value = serde_json::from_str(restore.body.as_deref().unwrap()).unwrap();
    assert_eq!(body[0]["slTriggerPrice"], "55000");
}

/// A separate stop for 4 that fired against the rest of its own order, looked at `age` after the last price,
/// up to the read after the history.
fn fired(stored: f64, age: f64) -> Run {
    let mut run = resting();
    let client = kept(&mut run);
    let store = run.h.e.store_mut();
    store.update_ticker("BTCUSDT", |t| (t.mark, t.last) = (stored, stored));
    store.observe_ticker_fields("BTCUSDT", (1 << 2) | (1 << 3));
    run.h.now += age;
    let mut over = ours("50", "4", &client);
    over["state"] = "effective".into();
    keep(&mut run);
    run.read(
        "orders-pending?",
        &list(&[entry("13", "8", "partially_filled")]),
    );
    run.read("orders-tpsl-pending?", &list(&[]));
    run.read("orders-tpsl-history?", &list(&[over]));
    run
}
const PRICE: &str = "market/tickers?instId=BTC-USDT";
fn price(last: &str) -> String {
    list(&[json!({"instId":"BTC-USDT","last":last})])
}

#[test]
fn a_fired_stop_is_placed_again_by_a_price_just_read_never_by_an_old_one() {
    for (stored, now, placed) in [(54000., "56000", true), (56000., "54000", false)] {
        let mut run = fired(stored, 10_000.);
        run.read(PRICE, &price(now));
        run.read("account/positions?", &position("4"));
        if placed {
            assert_eq!(run.placed("51")["size"], "4");
        } else {
            assert!(run.done(), "{:?}", run.failure());
            assert_eq!(run.posts(), 1, "only the first one");
            let said = run.said();
            assert!(said.contains("still open without a stop"), "{said}");
        }
    }
    let mut run = fired(56000., 1_000.);
    run.read("account/positions?", &position("4"));
    assert_eq!(run.placed("51")["size"], "4", "seen just now");
}

#[test]
fn without_a_price_a_fired_stop_is_not_placed_again_and_that_is_told() {
    let mut run = fired(56000., 10_000.);
    run.lose_read(PRICE);
    run.read(PRICE, &list(&[]));
    run.read(PRICE, &price("0"));
    run.read("account/positions?", &position("4"));
    assert!(run.done(), "{:?}", run.failure());
    assert_eq!(run.posts(), 1);
    let said = run.said();
    assert!(said.contains("still open without a stop"), "{said}");
}
