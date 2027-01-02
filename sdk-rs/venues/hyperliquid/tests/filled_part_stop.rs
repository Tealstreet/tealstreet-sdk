//! TEAL-1267: Hyperliquid cancels the attached stop with a part-filled entry, so a cancel gives the
//! filled part a stop of its own first, and is sent only once a list shows it.
mod support;
use safe_cex_engine::error::{CANCEL_HELD, ErrorCause};
use safe_cex_engine::log::code::STOP_TOO_SMALL;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::request_context::{Error, HttpAction, Prepared};
use safe_cex_engine::write_plan::ElementResult;
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Notice, Outcome, SocketId, VenueError,
};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use support::*;

const TRADERS: &str = "0x11111111111111111111111111111111";
const TAGGED: &str = "0x74736173aaaaaaaaaaaaaaaaaaaaaaaa";
const CANCELLED: &str =
    r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#;
const GONE: &str = r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Order was never placed, already canceled, or filled. asset=0"}]}}}"#;
const RESTING: &str =
    r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":50}}]}}}"#;

fn refused(text: &str) -> String {
    json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"error":text}]}}})
        .to_string()
}
fn stop(oid: u64, trigger: &str, size: &str, cloid: &str) -> Value {
    json!({"coin":"BTC","oid":oid,"side":"A","limitPx":"70","triggerPx":trigger,
        "origSz":size,"sz":size,"reduceOnly":true,"orderType":"Stop Market",
        "children":[],"isTrigger":true,"isPositionTpsl":size=="0","cloid":cloid})
}
fn take_profit(oid: u64) -> Value {
    let mut row = stop(oid, "120", "3", TRADERS);
    row["orderType"] = "Take Profit Market".into();
    row
}
/// A buy of 3 at 99 with these legs, of which `open` still rests.
fn entry(oid: u64, open: &str, legs: &[Value]) -> Value {
    json!({"coin":"BTC","oid":oid,"side":"B","limitPx":"99","triggerPx":"0.0",
        "origSz":"3","sz":open,"reduceOnly":false,"orderType":"Limit","tif":"Gtc",
        "children":legs,"isTrigger":false,"isPositionTpsl":false,"cloid":null})
}
fn update(row: &Value, status: &str, at: f64) -> Value {
    json!({"order":row,"status":status,"statusTimestamp":at})
}
fn stream(e: &mut Engine<Hyperliquid>, s: SocketId, rows: &[Value]) -> Vec<Action> {
    let now = safe_cex_engine::test_support::dispatch_now(e);
    let frame = json!({"channel":"orderUpdates","data":rows});
    message(e, s, now, &frame.to_string());
    prepared_now(e)
}
fn writes(actions: &[Action]) -> Vec<HttpRequest> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r.clone()),
            _ => None,
        })
        .collect()
}
fn action(r: &HttpRequest) -> Value {
    serde_json::from_str::<Value>(r.body.as_deref().unwrap()).unwrap()["action"].clone()
}
fn cancelled_ids(r: &HttpRequest) -> Vec<u64> {
    cancelled_oids(&action(r))
}
fn read(actions: &[Action], name: &str) -> Option<HttpRequest> {
    actions.iter().find_map(|a| match a {
        Action::Http(r) if r.url.ends_with("/info") && kind(r) == name => Some(r.clone()),
        _ => None,
    })
}
fn failure(actions: &[Action]) -> Option<VenueError> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error.clone()),
        _ => None,
    })
}
fn done(actions: &[Action]) -> bool {
    actions
        .iter()
        .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 90, .. })))
}
fn said(actions: &[Action]) -> String {
    actions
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

struct Run {
    e: Engine<Hyperliquid>,
    s: SocketId,
    timers: Vec<Action>,
    /// Refuses the next write before it is sent.
    refuse: Option<Error>,
}
impl Run {
    /// Order 9 with an attached stop 10 at 80, and whatever else rests.
    fn new(rows: &[Value]) -> Self {
        answer_listing_by_hand();
        answer_final_by_hand();
        let (e, s) = ready("disabled");
        let mut run = Self {
            e,
            s,
            timers: Vec::new(),
            refuse: None,
        };
        let rows: Vec<_> = rows.iter().map(|row| update(row, "open", 1.)).collect();
        let actions = stream(&mut run.e, s, &rows);
        run.keep(actions);
        run
    }
    fn settle(&mut self) -> Vec<Action> {
        let Some(reason) = self.refuse else {
            return prepared_now(&mut self.e);
        };
        let now = safe_cex_engine::test_support::dispatch_now(&self.e);
        self.e.prepare_dispatch(now);
        let mut queue: std::collections::VecDeque<_> = self.e.drain_actions().collect();
        let mut seen = Vec::new();
        while let Some(next) = queue.pop_front() {
            match next {
                Action::ManagedHttp(http) => match *http {
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } if self.refuse.is_some() && request.url.ends_with("/exchange") => {
                        self.refuse = None;
                        let error = VenueError::new("The request was not sent");
                        (self.e).http_preparation_failed(now, preparation, reason, error);
                    }
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } if self.e.http_preparation_pending(preparation) => {
                        let id = request.id.0;
                        let expires_at = None;
                        let ready = Prepared { id, expires_at };
                        self.e.http_prepared(now, preparation, ready);
                    }
                    HttpAction::Bind {
                        permit, request, ..
                    } => {
                        self.e.claim_http(now, permit).unwrap();
                        seen.push(Action::Http(request));
                    }
                    _ => {}
                },
                other => seen.push(other),
            }
            queue.extend(self.e.drain_actions());
        }
        seen
    }
    fn keep(&mut self, actions: Vec<Action>) -> Vec<Action> {
        let timers = actions
            .iter()
            .filter(|a| matches!(a, Action::SetTimer { .. }));
        self.timers.extend(timers.cloned());
        actions
    }
    fn send(&mut self, command: Command) -> Vec<Action> {
        self.e.handle(2000., Event::Command(command));
        let actions = self.settle();
        self.keep(actions)
    }
    fn cancel(&mut self, ids: &[&str]) -> Vec<Action> {
        let mut actions = self.send(Command::CancelOrders {
            command: 90,
            ids: ids.iter().map(|id| (*id).into()).collect(),
        });
        // Woken behind a waiting order, its first read is refused inside that callback and
        // asked again 1 ms later.
        actions.extend(self.later(1.));
        actions
    }
    fn answer(&mut self, request: &HttpRequest, body: &str) -> Vec<Action> {
        reply(&mut self.e, request, 200, body);
        let actions = self.settle();
        let mut actions = self.keep(actions);
        // Writes are paced, so the next one can wait its turn.
        let next = |a: &Action| matches!(a, Action::Http(_));
        if !done(&actions) && failure(&actions).is_none() && !actions.iter().any(next) {
            actions.extend(self.later(340.));
        }
        actions
    }
    /// Answers the two reads a cancel starts with.
    fn judge(&mut self, actions: &[Action], rows: &[Value], held: &str) -> Vec<Action> {
        assert!(
            writes(actions).is_empty(),
            "nothing is sent before the reads"
        );
        let orders = read(actions, "frontendOpenOrders").expect("the open orders are read");
        let next = self.answer(&orders, &json!(rows).to_string());
        match read(&next, "clearinghouseState") {
            Some(state) => {
                assert!(writes(&next).is_empty(), "the position is read first");
                self.answer(
                    &state,
                    &STATE.replace(r#""szi":"2""#, &format!(r#""szi":"{held}""#)),
                )
            }
            None => next,
        }
    }
    fn show(&mut self, row: &Value) -> Vec<Action> {
        let s = self.s;
        let actions = stream(&mut self.e, s, &[update(row, "open", 1.)]);
        self.keep(actions);
        let now = safe_cex_engine::test_support::dispatch_now(&self.e);
        self.run(now + 300.)
    }
    /// Fires every timer due by `until`, and those they set.
    fn run(&mut self, until: f64) -> Vec<Action> {
        let mut seen = Vec::new();
        loop {
            let due = self.timers.iter().enumerate().filter_map(|(i, a)| match a {
                Action::SetTimer { timer, at_ms } if *at_ms <= until => Some((i, *timer, *at_ms)),
                _ => None,
            });
            let Some((index, timer, at)) = due.min_by(|a, b| a.2.total_cmp(&b.2)) else {
                return seen;
            };
            self.timers.remove(index);
            let now = safe_cex_engine::test_support::dispatch_now(&self.e);
            self.e.handle(at.max(now), Event::TimerFired { timer });
            let actions = self.settle();
            seen.extend(self.keep(actions));
        }
    }
    fn later(&mut self, ms: f64) -> Vec<Action> {
        let now = safe_cex_engine::test_support::dispatch_now(&self.e);
        self.run(now + ms)
    }
    /// The one stop this step sends, checked in full; its own client ID is returned.
    fn separate(&self, actions: &[Action], size: &str) -> (HttpRequest, String) {
        let sent = writes(actions);
        assert_eq!(
            sent.len(),
            1,
            "one write, not {:?}",
            failure(actions).map(|e| e.message)
        );
        let order = action(&sent[0]);
        assert_eq!(order["type"], "order");
        assert_eq!(order["grouping"], "na", "sized, never the whole position");
        let row = &order["orders"][0];
        assert_eq!(row["s"], size);
        assert_eq!((&row["b"], &row["r"]), (&json!(false), &json!(true)));
        assert_eq!(row["t"]["trigger"]["triggerPx"], "80");
        assert_eq!(row["t"]["trigger"]["tpsl"], "sl");
        (sent[0].clone(), row["c"].as_str().unwrap().to_owned())
    }
    /// Up to the entry's cancel, with the separate stop accepted and listed.
    fn covered(&mut self, rows: &[Value]) -> HttpRequest {
        let actions = self.cancel(&["9"]);
        let actions = self.judge(&actions, rows, "2");
        let (place, cloid) = self.separate(&actions, "1");
        let accepted = self.answer(&place, RESTING);
        assert!(
            writes(&accepted).is_empty(),
            "an answer proves nothing rests"
        );
        let waited = self.later(600.);
        assert!(
            writes(&waited).is_empty(),
            "not listed yet, so not cancelled"
        );
        let shown = self.show(&stop(50, "80", "1", &cloid));
        let sent = writes(&shown);
        assert_eq!(sent.len(), 1);
        assert_eq!(cancelled_ids(&sent[0]), [9]);
        sent[0].clone()
    }
}
fn part(legs: &[Value]) -> Vec<Value> {
    let mut rows = vec![entry(9, "2", legs)];
    rows.extend(legs.iter().cloned());
    rows
}
fn legs() -> Vec<Value> {
    vec![stop(10, "80", "3", TRADERS)]
}
fn started() -> Run {
    Run::new(&[entry(9, "3", &legs()), stop(10, "80", "3", TRADERS)])
}
/// The entry of `started`, and order 20 in a market without a stop.
fn beside() -> Run {
    let other = json!({"coin":"ETH","oid":20,"side":"B","limitPx":"150","origSz":"1","sz":"1",
        "reduceOnly":false,"orderType":"Limit","tif":"Gtc","children":[]});
    Run::new(&[entry(9, "3", &legs()), stop(10, "80", "3", TRADERS), other])
}
fn ended(status: &str, open: &str) -> String {
    json!({"status":"order","order":{"order":entry(9, open, &[]),"status":status}}).to_string()
}

#[test]
fn the_filled_part_has_a_listed_stop_before_the_entry_is_cancelled() {
    let mut run = started();
    let cancel = run.covered(&part(&legs()));
    let actions = run.answer(&cancel, CANCELLED);
    assert!(!done(&actions), "what filled last is still unread");
    let last = read(&actions, "orderStatus").unwrap();
    // The venue can still call a cancelled order open for seconds (live 2026-12-27).
    let actions = run.answer(&last, &ended("open", "3"));
    assert!(!done(&actions));
    let last = read(&actions, "orderStatus").unwrap_or_else(|| panic!("asked again: {actions:?}"));
    let actions = run.answer(&last, &ended("canceled", "2"));
    assert!(done(&actions), "{actions:?}");
    assert!(writes(&actions).is_empty());
    let told = said(&actions);
    assert!(told.contains("cancelled after 1 filled"), "{told}");
    assert!(told.contains("separate stop at 80"), "{told}");
    assert!(!told.contains("take profit"), "{told}");
    assert!(run.e.store().order("9").is_none());
    assert!(run.e.store().order("50").is_some());
}

#[test]
fn a_take_profit_that_goes_with_the_entry_is_named() {
    let legs = [stop(10, "80", "3", TRADERS), take_profit(11)];
    let mut run = Run::new(&[entry(9, "3", &legs), legs[0].clone(), legs[1].clone()]);
    let cancel = run.covered(&part(&legs));
    let actions = run.answer(&cancel, CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("canceled", "2"));
    assert!(done(&actions));
    let told = said(&actions);
    assert!(told.contains("Its take profit was cancelled"), "{told}");
}

#[test]
fn what_fills_during_the_cancel_gets_a_stop_too() {
    let mut run = started();
    let cancel = run.covered(&part(&legs()));
    let actions = run.answer(&cancel, CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("canceled", "1.5"));
    assert!(!done(&actions));
    let (more, _) = run.separate(&actions, "0.5");
    let actions = run.answer(&more, &RESTING.replace("50", "51"));
    assert!(done(&actions), "{actions:?}");
}

#[test]
fn a_refused_stop_for_the_late_fills_is_told_and_the_cancel_stands() {
    let mut run = started();
    let cancel = run.covered(&part(&legs()));
    let actions = run.answer(&cancel, CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("canceled", "1.5"));
    let (more, _) = run.separate(&actions, "0.5");
    let actions = run.answer(&more, &refused("Invalid TP/SL price. asset=0"));
    assert!(done(&actions), "{actions:?}");
    let told = said(&actions);
    assert!(told.contains("filled 0.5 more"), "{told}");
}

#[test]
fn a_refused_stop_holds_that_cancel_and_the_other_orders_go() {
    let mut run = Run::new(&[
        entry(9, "3", &legs()),
        stop(10, "80", "3", TRADERS),
        // Its own market has no stop, so it needs no read.
        json!({"coin":"ETH","oid":20,"side":"B","limitPx":"150","origSz":"1","sz":"1",
            "reduceOnly":false,"orderType":"Limit","tif":"Gtc","children":[]}),
    ]);
    let actions = run.cancel(&["9", "20"]);
    let first = writes(&actions);
    assert_eq!(
        cancelled_ids(&first[0]),
        [20],
        "nothing waits for the reads"
    );
    let actions = run.answer(&first[0], CANCELLED);
    let actions = run.judge(&actions, &part(&legs()), "2");
    let (place, _) = run.separate(&actions, "1");
    let actions = run.answer(&place, &refused("Invalid TP/SL price. asset=0"));
    let error = failure(&actions).expect("the held cancel is reported");
    assert!(writes(&actions).is_empty(), "the entry is not cancelled");
    assert!(error.message.ends_with(CANCEL_HELD), "{}", error.message);
    // Both what went and what stayed are told, and the rows carry the same.
    assert!(
        error
            .message
            .starts_with("Cancelled: ETH-PERP buy at 150. Your BTC-PERP buy at 99 was not"),
        "{}",
        error.message
    );
    // Part of it was done, so it is neither refused nor unsent as a whole.
    assert_eq!(error.outcome, None);
    let rows = serde_json::to_value(error.elements.as_ref().unwrap()).unwrap();
    assert!(
        rows.to_string().contains(r#""targetOrderId":"20""#),
        "{rows}"
    );
    assert!(
        error.message.contains("Invalid TP/SL price"),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .contains("was not cancelled. 1 of it has filled")
    );
    assert!(run.e.store().order("9").is_some());
    assert!(run.e.store().order("20").is_none());
}

/// Each order's own result, in the order the request named them (TEAL-1306).
fn results(error: &VenueError) -> Vec<String> {
    let rows = serde_json::to_value(error.elements.as_ref().unwrap()).unwrap();
    (rows.as_array().unwrap().iter())
        .map(|row| row["status"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn one_entry_still_open_and_one_cancelled_each_have_their_own_result() {
    let mut run = Run::new(&[
        entry(9, "3", &legs()),
        stop(10, "80", "3", TRADERS),
        json!({"coin":"ETH","oid":20,"side":"B","limitPx":"150","origSz":"1","sz":"1",
            "reduceOnly":false,"orderType":"Limit","tif":"Gtc","children":[]}),
    ]);
    let actions = run.cancel(&["9", "20"]);
    let first = writes(&actions);
    assert_eq!(cancelled_ids(&first[0]), [20]);
    let actions = run.answer(&first[0], CANCELLED);
    let actions = run.judge(&actions, &part(&legs()), "2");
    let (place, _) = run.separate(&actions, "1");
    let actions = run.answer(&place, &refused("Invalid TP/SL price. asset=0"));
    let error = failure(&actions).expect("the held cancel is reported");
    assert!(run.e.store().order("9").is_some());
    assert!(run.e.store().order("20").is_none());
    assert_eq!(results(&error), ["notSent", "applied"], "9 stays, 20 went");
}

#[test]
fn a_refused_stop_alone_is_a_plain_refusal() {
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let actions = run.judge(&actions, &part(&legs()), "2");
    let (place, _) = run.separate(&actions, "1");
    let actions = run.answer(&place, &refused("Invalid TP/SL price. asset=0"));
    let error = failure(&actions).unwrap();
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert!(error.message.ends_with(CANCEL_HELD), "{}", error.message);
}

#[test]
fn a_lost_stop_answer_holds_the_cancel_and_is_never_sent_again() {
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let actions = run.judge(&actions, &part(&legs()), "2");
    let (place, _) = run.separate(&actions, "1");
    let now = safe_cex_engine::test_support::dispatch_now(&run.e);
    run.e.handle(
        now,
        Event::HttpFailed {
            request: place.id,
            error: "network",
        },
    );
    let actions = prepared_now(&mut run.e);
    let actions = run.keep(actions);
    let error = failure(&actions).unwrap();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(
        error.message.contains("may still be open"),
        "{}",
        error.message
    );
    assert!(error.message.ends_with(CANCEL_HELD), "{}", error.message);
    assert!(writes(&actions).is_empty());
    assert!(writes(&run.later(15_000.)).is_empty());
}

#[test]
fn an_accepted_stop_no_list_shows_holds_the_cancel() {
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let actions = run.judge(&actions, &part(&legs()), "2");
    let (place, _) = run.separate(&actions, "1");
    run.answer(&place, RESTING);
    let actions = run.later(12_000.);
    let error = failure(&actions).unwrap();
    // The accepted stop is named, never called refused.
    assert_eq!(error.outcome, None);
    assert_eq!(error.partial.unwrap().order_ids, ["50"]);
    assert!(
        error.message.contains("may still be open"),
        "{}",
        error.message
    );
    assert!(error.message.ends_with(CANCEL_HELD), "{}", error.message);
    assert!(
        writes(&actions).is_empty(),
        "neither cancelled nor sent again"
    );
}

#[test]
fn a_part_too_small_for_a_stop_is_cancelled_and_told() {
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let actions = run.judge(&actions, &part(&legs()), "2");
    let (place, _) = run.separate(&actions, "1");
    let words = "Order must have minimum value of $10. asset=0";
    let actions = run.answer(&place, &refused(words));
    let sent = writes(&actions);
    assert_eq!(cancelled_ids(&sent[0]), [9]);
    let actions = run.answer(&sent[0], CANCELLED);
    let last = read(&actions, "orderStatus").expect("its end is read");
    let actions = run.answer(&last, &ended("canceled", "2"));
    assert!(
        done(&actions) && writes(&actions).is_empty(),
        "nothing more filled, so the refused stop is not sent again: {actions:?}"
    );
    assert!(said(&actions).contains("too small for a stop"));
}

/// Hyperliquid accepts a stop worth under $10 and refuses it only when it fires (TEAL-1298). At 80
/// that is under 0.125.
#[test]
fn a_filled_part_under_ten_dollars_gets_no_stop_and_is_told() {
    for tag in [TRADERS, TAGGED] {
        let attached = [stop(10, "80", "3", tag)];
        for (open, size, enough) in [
            ("2.8751", "0.1249", false),
            ("2.875", "0.125", true),
            ("2.8749", "0.1251", true),
        ] {
            let mut run = Run::new(&[entry(9, "3", &attached), attached[0].clone()]);
            let actions = run.cancel(&["9"]);
            let rows = [entry(9, open, &attached), attached[0].clone()];
            let actions = run.judge(&actions, &rows, "2");
            if enough {
                run.separate(&actions, size);
                assert!(said(&actions).is_empty(), "{size}");
                continue;
            }
            let sent = writes(&actions);
            assert_eq!(sent.len(), 1, "{size}");
            assert_eq!(cancelled_ids(&sent[0]), [9]);
            let actions = run.answer(&sent[0], CANCELLED);
            assert!(!done(&actions), "what filled last is still unread");
            let last = read(&actions, "orderStatus").expect("its end is read");
            let actions = run.answer(&last, &ended("canceled", open));
            assert!(done(&actions) && writes(&actions).is_empty(), "{actions:?}");
            assert_eq!(
                said(&actions),
                "Your BTC-PERP buy at 99 was cancelled after 0.1249 filled. That is too small for a stop on Hyperliquid, so it has no stop."
            );
        }
    }
}

#[test]
fn an_older_stop_that_covers_a_small_filled_part_stays() {
    for (size, held) in [("0", "2"), ("2", "2")] {
        let older = stop(12, "80", size, TRADERS);
        let mut run = Run::new(&[
            entry(9, "3", &legs()),
            stop(10, "80", "3", TRADERS),
            older.clone(),
        ]);
        let actions = run.cancel(&["9"]);
        let rows = [entry(9, "2.9", &legs()), legs()[0].clone(), older];
        let actions = run.judge(&actions, &rows, held);
        let sent = writes(&actions);
        assert_eq!(sent.len(), 1);
        assert_eq!(cancelled_ids(&sent[0]), [9], "only the entry goes");
        let last = run.answer(&sent[0], CANCELLED);
        assert!(done(&last) && writes(&last).is_empty(), "{last:?}");
        assert!(run.e.store().order("12").is_some());
        let told = format!("{}{}", said(&actions), said(&last));
        assert!(!told.contains("no stop"), "it has one: {told}");
    }
}

#[test]
fn only_the_part_an_older_stop_leaves_open_is_called_too_small() {
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let mut rows = part(&legs());
    rows.push(stop(12, "80", "1.9", TRADERS));
    let actions = run.judge(&actions, &rows, "2");
    let sent = writes(&actions);
    assert_eq!(cancelled_ids(&sent[0]), [9]);
    let actions = run.answer(&sent[0], CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    let told = said(&run.answer(&last, &ended("canceled", "2")));
    let text = "after 1 filled. 0.1 of it is too small for a stop";
    assert!(told.contains(text), "{told}");
}

/// Up to the answer to the entry's cancel, when the 0.1 that had filled was worth $8.
fn bare(answer: &str) -> (Run, Vec<Action>) {
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let actions = run.judge(
        &actions,
        &[entry(9, "2.9", &legs()), legs()[0].clone()],
        "2",
    );
    let sent = writes(&actions);
    assert_eq!(sent.len(), 1);
    assert_eq!(cancelled_ids(&sent[0]), [9]);
    assert!(said(&actions).is_empty(), "told once its end is known");
    let actions = run.answer(&sent[0], answer);
    (run, actions)
}

#[test]
fn a_small_part_that_grows_during_the_cancel_gets_one_stop_for_all_of_it() {
    let (mut run, actions) = bare(CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    // 0.1 and then 0.05: neither is enough, together they are worth $12.
    let actions = run.answer(&last, &ended("canceled", "2.85"));
    assert!(!done(&actions));
    assert!(said(&actions).is_empty(), "nothing is covered yet");
    let (place, _) = run.separate(&actions, "0.15");
    let actions = run.answer(&place, RESTING);
    assert!(done(&actions), "{actions:?}");
    assert_eq!(
        said(&actions),
        "Your BTC-PERP buy at 99 was cancelled after 0.15 filled. A separate stop at 80 covers the filled part."
    );
}

/// Without a client ID an edit elsewhere leaves the same answers, and the order rests (TEAL-1596).
#[test]
fn an_entry_its_cancel_could_not_find_may_still_be_open() {
    let (mut run, actions) = bare(GONE);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("canceled", "2.9"));
    let list = read(&actions, "frontendOpenOrders").expect("it is looked for");
    let edited = json!([entry(12, "2.9", &legs())]);
    let actions = run.answer(&list, &edited.to_string());
    let error = failure(&actions).expect("never called cancelled");
    assert_eq!(results(&error), ["unknown"]);
    assert!(error.message.contains("may still be open"), "{error:?}");
}

/// What filled is known, so its stop goes out before the entry is looked for, whatever that says.
#[test]
fn the_stop_for_what_filled_never_waits_for_the_open_orders() {
    for answer in [Some("unreadable"), Some("[]"), None] {
        let (mut run, actions) = bare(GONE);
        let last = read(&actions, "orderStatus").unwrap();
        let actions = run.answer(&last, &ended("canceled", "2"));
        assert!(read(&actions, "frontendOpenOrders").is_none());
        let (place, _) = run.separate(&actions, "1");
        let actions = run.answer(&place, RESTING);
        let list = read(&actions, "frontendOpenOrders").expect("it is looked for");
        let actions = match answer {
            Some(body) => run.answer(&list, body),
            None => run.later(2_000.),
        };
        assert!(writes(&actions).is_empty());
        assert!(
            read(&actions, "frontendOpenOrders").is_none(),
            "looked for once"
        );
        if answer == Some("[]") {
            assert!(done(&actions), "{actions:?}");
            continue;
        }
        let error = failure(&actions).expect("never called cancelled");
        assert!(error.message.contains("may still be open"), "{error:?}");
        assert_eq!(results(&error), ["unknown"]);
    }
}

/// The stop itself fails: both that and the entry that may still be open are told.
#[test]
fn a_refused_stop_for_what_filled_does_not_hide_an_entry_that_may_be_open() {
    let (mut run, actions) = bare(GONE);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("canceled", "2"));
    let (place, _) = run.separate(&actions, "1");
    let actions = run.answer(&place, &refused("Invalid TP/SL price. asset=0"));
    let error = failure(&actions).expect("never called cancelled");
    assert!(
        error.message.contains("may still be open"),
        "{} | {}",
        error.message,
        said(&actions)
    );
    let told = said(&actions);
    assert!(told.contains("was refused by Hyperliquid"), "{told}");
}

/// Edited elsewhere and filled in part since: only the order that was read may be cancelled, or the
/// new one would go with its stop and leave the filled part without one.
#[test]
fn an_entry_listed_under_a_new_id_with_fills_is_not_cancelled_unread() {
    let named = |mut row: Value| {
        row["cloid"] = TRADERS.into();
        row
    };
    let mut run = Run::new(&[
        named(entry(9, "3", &[stop(10, "80", "3", "")])),
        stop(10, "80", "3", ""),
    ]);
    let actions = run.cancel(&["9"]);
    let edited = named(entry(12, "2", &[stop(10, "80", "3", "")]));
    let actions = run.judge(&actions, &[edited, stop(10, "80", "3", "")], "2");
    let sent = writes(&actions);
    assert_eq!(action(&sent[0])["cancels"], json!([{"a":0,"o":9}]));
}

#[test]
fn a_small_part_that_stays_small_names_all_that_has_no_stop() {
    let (mut run, actions) = bare(CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("canceled", "2.88"));
    assert!(done(&actions) && writes(&actions).is_empty(), "{actions:?}");
    assert_eq!(
        said(&actions),
        "Your BTC-PERP buy at 99 was cancelled after 0.12 filled. That is too small for a stop on Hyperliquid, so it has no stop."
    );
}

#[test]
fn a_refused_stop_for_a_part_that_grew_is_never_called_covered() {
    let (mut run, actions) = bare(CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("canceled", "2"));
    let (place, _) = run.separate(&actions, "1");
    let actions = run.answer(&place, &refused("Invalid TP/SL price. asset=0"));
    assert!(done(&actions), "{actions:?}");
    let told = said(&actions);
    assert!(
        told.contains("A stop for 1 of it was refused by Hyperliquid"),
        "{told}"
    );
    assert!(!told.contains("covers"), "{told}");
}

#[test]
fn an_unread_end_of_a_small_part_says_it_has_no_stop() {
    let (mut run, actions) = bare(CANCELLED);
    assert!(read(&actions, "orderStatus").is_some());
    let actions = run.later(8_000.);
    assert!(done(&actions), "{actions:?}");
    let told = said(&actions);
    let none = "The 0.1 that had filled is too small for a stop on Hyperliquid, so it has no stop";
    assert!(told.contains(none), "{told}");
    assert!(
        told.contains("did not confirm whether more filled"),
        "{told}"
    );
}

/// Without the row's answer the entry may still be open; what its filled part has is still told.
#[test]
fn a_failed_cancel_says_whether_the_filled_part_has_a_stop() {
    let refusal = json!({"status":"ok","response":{"type":"cancel","data":{"statuses":[
        {"error":"Too many cumulative requests sent"}]}}})
    .to_string();
    let mut run = started();
    let cancel = run.covered(&part(&legs()));
    let covered = run.answer(&cancel, &refusal);
    for (actions, stop) in [
        (
            covered,
            "A separate stop at 80 covers the 1 that had filled.",
        ),
        (
            bare(&refusal).1,
            "The 0.1 that had filled is too small for a stop on Hyperliquid, so it has no stop.",
        ),
    ] {
        let error = failure(&actions).unwrap();
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        for text in ["so it may still be open", stop] {
            assert!(error.message.contains(text), "{}", error.message);
        }
    }
}

#[test]
fn a_small_part_whose_entry_fills_whole_keeps_its_own_stop() {
    let (mut run, actions) = bare(GONE);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("filled", "0"));
    assert!(!done(&actions));
    let error = failure(&actions).expect("a filled order is not cancelled");
    let text = "had already filled (3 of 3) before the cancel";
    assert!(error.message.contains(text), "{}", error.message);
    assert!(writes(&actions).is_empty());
    assert!(!said(&actions).contains("stop"), "{}", said(&actions));
}

#[test]
fn a_late_fill_under_ten_dollars_is_never_called_covered() {
    let mut run = started();
    let cancel = run.covered(&part(&legs()));
    let actions = run.answer(&cancel, CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("canceled", "1.9"));
    assert!(done(&actions) && writes(&actions).is_empty(), "{actions:?}");
    let told = said(&actions);
    assert!(told.contains("filled 0.1 more"), "{told}");
    assert!(told.contains("so it has no stop"), "{told}");
    assert!(
        told.contains("separate stop at 80 covers 1 of it"),
        "{told}"
    );
}

#[test]
fn an_unfilled_entry_is_cancelled_with_no_stop() {
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let rows = [entry(9, "3", &legs()), stop(10, "80", "3", TRADERS)];
    let actions = run.judge(&actions, &rows, "2");
    let sent = writes(&actions);
    assert_eq!(cancelled_ids(&sent[0]), [9]);
    assert!(done(&run.answer(&sent[0], CANCELLED)));
}

#[test]
fn an_order_with_no_stop_in_its_market_is_cancelled_at_once() {
    let mut run = Run::new(&[entry(9, "3", &[])]);
    let actions = run.cancel(&["9"]);
    assert_eq!(cancelled_ids(&writes(&actions)[0]), [9]);
    assert!(read(&actions, "frontendOpenOrders").is_none());
}

#[test]
fn cancel_anyway_sends_no_stop() {
    let mut run = started();
    let actions = run.send(Command::CancelOrdersWithoutStop {
        command: 90,
        ids: vec!["9".into()],
    });
    let sent = writes(&actions);
    assert_eq!(cancelled_ids(&sent[0]), [9]);
    assert!(read(&actions, "frontendOpenOrders").is_none());
    assert!(done(&run.answer(&sent[0], CANCELLED)));
}

/// The trader's cancel sends nothing while a grid's own of the same order runs, but what they chose
/// about the stop still counts.
#[test]
fn cancel_anyway_beside_a_grids_own_cancel_is_still_the_traders_choice() {
    // Also when the trader first cancelled as usual.
    for (without_stop, usual) in [(false, false), (true, false), (true, true)] {
        let mut level = entry(9, "2", &legs());
        level["cloid"] = format!(
            "{}{:024x}",
            safe_cex_engine::client_order_id::GRID_MARKER,
            1
        )
        .into();
        let own_stop = stop(10, "80", "3", TRADERS);
        let mut run = Run::new(&[level.clone(), own_stop.clone()]);
        let sent = run.send(Command::CancelOrdersWithSymbols {
            command: 80,
            orders: vec![safe_cex_engine::model::CancelOrderRef {
                id: "9".into(),
                symbol: "BTC-PERP".into(),
            }],
            own_orders: true,
        });
        assert_eq!(writes(&sent).len(), 1);
        let ids = vec!["9".into()];
        if usual {
            let ids = ids.clone();
            run.send(Command::CancelOrders { command: 85, ids });
        }
        let command = 90;
        let actions = run.send(if without_stop {
            Command::CancelOrdersWithoutStop { command, ids }
        } else {
            Command::CancelOrders { command, ids }
        });
        assert!(writes(&actions).is_empty() && failure(&actions).is_none());
        let ended = [
            update(&level, "canceled", 5.),
            update(&own_stop, "canceled", 5.),
        ];
        let s = run.s;
        let told = format!("{:?}", stream(&mut run.e, s, &ended));
        assert_eq!(told.contains("no stop"), !without_stop, "{told}");
    }
}

#[test]
fn a_stop_cancelled_with_its_entry_is_not_replaced() {
    let mut run = Run::new(&[
        entry(9, "3", &legs()),
        stop(10, "80", "3", TRADERS),
        // Another stop keeps the market worth a read.
        stop(12, "60", "1", TRADERS),
    ]);
    let actions = run.cancel(&["9", "10"]);
    let first = writes(&actions);
    assert_eq!(cancelled_ids(&first[0]), [10]);
    let actions = run.answer(&first[0], CANCELLED);
    let actions = run.judge(&actions, &part(&legs()), "2");
    assert_eq!(cancelled_ids(&writes(&actions)[0]), [9]);
}

#[test]
fn an_unanswered_read_holds_the_cancel() {
    let mut run = started();
    let actions = run.cancel(&["9"]);
    assert!(read(&actions, "frontendOpenOrders").is_some());
    let actions = run.later(6_000.);
    let error = failure(&actions).unwrap();
    assert!(error.message.ends_with(CANCEL_HELD), "{}", error.message);
    assert!(
        error.message.contains("did not say how much"),
        "{}",
        error.message
    );
    assert!(writes(&actions).is_empty());
}

#[test]
fn the_separate_stop_is_never_larger_than_what_is_unprotected() {
    // 1 filled; 2 held, of which a stop at the same price already covers 1.5.
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let mut rows = part(&legs());
    rows.push(stop(12, "80", "1.5", TRADERS));
    let actions = run.judge(&actions, &rows, "2");
    run.separate(&actions, "0.5");
}

#[test]
fn a_whole_stop_at_least_as_near_is_enough_and_a_farther_one_is_not() {
    for (trigger, enough) in [("85", true), ("80", true), ("75", false)] {
        let mut run = started();
        let actions = run.cancel(&["9"]);
        let mut rows = part(&legs());
        rows.push(stop(12, trigger, "0", TRADERS));
        let actions = run.judge(&actions, &rows, "2");
        if enough {
            assert_eq!(cancelled_ids(&writes(&actions)[0]), [9], "{trigger}");
        } else {
            run.separate(&actions, "1");
        }
    }
}

#[test]
fn auto_stop_loss_keeps_its_own_whole_stop_and_owns_a_stop_made_from_its_own() {
    for whole in [true, false] {
        let attached = stop(10, "80", "3", TAGGED);
        let mut run = Run::new(&[
            entry(9, "3", std::slice::from_ref(&attached)),
            attached.clone(),
        ]);
        let actions = run.cancel(&["9"]);
        let mut rows = part(&[attached]);
        if whole {
            rows.push(stop(12, "70", "0", TAGGED));
        }
        let actions = run.judge(&actions, &rows, "2");
        if whole {
            assert_eq!(cancelled_ids(&writes(&actions)[0]), [9]);
        } else {
            let (_, cloid) = run.separate(&actions, "1");
            assert!(cloid.starts_with("0x74736173"), "{cloid}");
        }
    }
}

#[test]
fn an_entry_that_fills_whole_meanwhile_keeps_only_its_own_stop() {
    let mut run = started();
    let cancel = run.covered(&part(&legs()));
    let actions = run.answer(&cancel, GONE);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("filled", "0"));
    let orders = read(&actions, "frontendOpenOrders").expect("its own stop is looked for");
    let rows = json!([stop(10, "80", "3", TRADERS), stop(50, "80", "1", TRADERS)]);
    let actions = run.answer(&orders, &rows.to_string());
    let sent = writes(&actions);
    assert_eq!(cancelled_ids(&sent[0]), [50]);
    // Its stops are in order, but the entry filled: it is never reported cancelled (TEAL-1262).
    let actions = run.answer(&sent[0], CANCELLED);
    assert!(!done(&actions));
    let error = failure(&actions).expect("a filled order is not cancelled");
    let text = "had already filled (3 of 3) before the cancel";
    assert!(error.message.contains(text), "{}", error.message);
    assert!(!error.message.contains(CANCEL_HELD), "{}", error.message);
}

#[test]
fn an_unread_end_of_a_gone_entry_is_not_reported_cancelled() {
    let mut run = started();
    let cancel = run.covered(&part(&legs()));
    let actions = run.answer(&cancel, GONE);
    assert!(read(&actions, "orderStatus").is_some());
    let actions = run.later(8_000.);
    assert!(!done(&actions));
    let error = failure(&actions).expect("nothing proves it was cancelled");
    let text = "may still be open";
    assert!(error.message.contains(text), "{}", error.message);
    let told = said(&actions);
    assert!(told.contains("separate stop at 80"), "{told}");
    assert!(!told.contains("was cancelled"), "{told}");
}

/// An entry that needed no stop of its own is cancelled last, so its end is read as any other's.
#[test]
fn an_unfilled_entry_that_fills_before_its_cancel_is_order_gone() {
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let rows = [entry(9, "3", &legs()), stop(10, "80", "3", TRADERS)];
    let actions = run.judge(&actions, &rows, "2");
    let actions = run.answer(&writes(&actions)[0], GONE);
    assert!(!done(&actions));
    let last = read(&actions, "orderStatus").expect("its final status is read");
    let actions = run.answer(&last, &ended("filled", "0"));
    let error = failure(&actions).expect("a filled order is not cancelled");
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(error.cause_code, Some(ErrorCause::OrderGone));
}

/// The plan still has an entry to protect, so the gone order is told as unproven, never cancelled.
#[test]
fn a_gone_order_beside_a_protected_entry_is_told_and_the_entry_is_still_cancelled() {
    let mut run = Run::new(&[
        entry(9, "3", &legs()),
        stop(10, "80", "3", TRADERS),
        json!({"coin":"ETH","oid":20,"side":"B","limitPx":"150","origSz":"1","sz":"1",
            "reduceOnly":false,"orderType":"Limit","tif":"Gtc","children":[]}),
    ]);
    let actions = run.cancel(&["9", "20"]);
    let first = writes(&actions);
    assert_eq!(cancelled_ids(&first[0]), [20]);
    let actions = run.answer(&first[0], GONE);
    let actions = run.judge(&actions, &part(&legs()), "2");
    let (place, cloid) = run.separate(&actions, "1");
    run.answer(&place, RESTING);
    let shown = run.show(&stop(50, "80", "1", &cloid));
    let cancel = writes(&shown);
    assert_eq!(cancelled_ids(&cancel[0]), [9]);
    let actions = run.answer(&cancel[0], CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("canceled", "2"));
    assert!(!done(&actions));
    let error = failure(&actions).expect("the gone order is told");
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    // "Cancelled: BTC-PERP buy at 99." is no longer in the text: the message names only what
    // went wrong, and the entry's own result says it went (TEAL-1306, c9a416a864).
    assert_eq!(results(&error), ["applied", "unknown"]);
    for text in ["Your ETH-PERP order was already closed", "Check your fills"] {
        assert!(error.message.contains(text), "{}", error.message);
    }
    assert!(!error.message.contains(CANCEL_HELD), "{}", error.message);
}

#[test]
fn both_stops_stay_when_the_filled_entrys_own_stop_is_not_listed() {
    let mut run = started();
    let cancel = run.covered(&part(&legs()));
    let actions = run.answer(&cancel, CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("filled", "0"));
    let orders = read(&actions, "frontendOpenOrders").unwrap();
    let rows = json!([stop(50, "80", "1", TRADERS)]);
    let actions = run.answer(&orders, &rows.to_string());
    assert!(writes(&actions).is_empty());
    assert!(done(&actions));
    assert!(said(&actions).contains("may still be open too"));
}

#[test]
fn a_cancel_made_elsewhere_says_the_filled_part_has_no_stop() {
    let cut = |status: &str, open: &str, extra: &[Value]| {
        let mut rows = vec![entry(9, "3", &legs()), stop(10, "80", "3", TRADERS)];
        rows.extend_from_slice(extra);
        let mut run = Run::new(&rows);
        let ends = [
            update(&stop(10, "80", "3", TRADERS), status, 77.),
            update(&entry(9, open, &[]), status, 77.),
        ];
        let s = run.s;
        said(&stream(&mut run.e, s, &ends))
    };
    let told = cut("canceled", "2", &[]);
    assert!(told.contains("The filled part has no stop"), "{told}");
    assert!(cut("canceled", "3", &[]).is_empty(), "nothing had filled");
    // For want of margin Hyperliquid places the stop itself.
    assert!(cut("marginCanceled", "2", &[]).is_empty());
    let other = stop(12, "80", "1", TRADERS);
    assert!(
        cut("canceled", "2", &[other]).is_empty(),
        "another stop covers it"
    );
}

#[test]
fn a_filled_part_that_is_the_whole_position_still_gets_a_sized_stop() {
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let mut rows = part(&legs());
    rows[0] = entry(9, "1", &legs());
    let actions = run.judge(&actions, &rows, "2");
    run.separate(&actions, "2");
}

// Was `a_failed_cancel_of_the_others_is_the_reason_an_unread_entry_stays`. Its "because cancelling
// the other orders failed" text is gone: only a failure of the account itself stops the rest now,
// and each order then has a sentence and a result of its own (TEAL-1306, c9a416a864).
#[test]
fn a_request_limit_on_the_others_leaves_an_unread_entry_unsent() {
    let mut run = Run::new(&[
        entry(9, "3", &legs()),
        stop(10, "80", "3", TRADERS),
        json!({"coin":"ETH","oid":20,"side":"B","limitPx":"150","origSz":"1","sz":"1",
            "reduceOnly":false,"orderType":"Limit","tif":"Gtc","children":[]}),
    ]);
    let actions = run.cancel(&["9", "20"]);
    let first = writes(&actions);
    assert_eq!(cancelled_ids(&first[0]), [20]);
    let error = json!({"status":"ok","response":{"type":"cancel","data":{"statuses":[
        {"error":"Too many cumulative requests sent"}]}}});
    let actions = run.answer(&first[0], &error.to_string());
    let error = failure(&actions).unwrap();
    // The account's own limit stops the rest, and each order says what became of it.
    assert_eq!(results(&error), ["notSent", "unknown"]);
    for text in [
        "The cancel of your BTC-PERP order was not sent, so it may still be open",
        "We couldn’t confirm the cancel of your ETH-PERP order",
    ] {
        assert!(error.message.contains(text), "{}", error.message);
    }
    // Trying again protects the filled part, so this is no "cancel anyway".
    assert!(!error.message.contains(CANCEL_HELD), "{}", error.message);
    assert!(writes(&actions).is_empty());
}

/// A standing stop worth under $10 is listed and then rejected when it fires, unless it closes the
/// whole position (live 2026-12-27), so it protects nothing.
#[test]
fn a_standing_stop_too_small_to_fire_does_not_count() {
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let mut rows = part(&legs());
    rows.push(stop(12, "85", "0.1", TRADERS));
    let actions = run.judge(&actions, &rows, "1");
    run.separate(&actions, "1");
}

/// The position as the stream tells it.
fn hold(run: &mut Run, size: &str) -> Vec<Action> {
    let now = safe_cex_engine::test_support::dispatch_now(&run.e);
    let state = json!({"assetPositions":[{"position":{"coin":"BTC","szi":size,"entryPx":"100",
        "positionValue":"4","unrealizedPnl":"0","liquidationPx":"50","marginUsed":"1",
        "leverage":{"type":"cross","value":10}}}],
        "marginSummary":{"accountValue":"1000","totalMarginUsed":"1"},"time":now as u64});
    let frame = json!({"channel":"clearinghouseState",
        "data":{"dex":"","user":"x","clearinghouseState":state}});
    message(&mut run.e, run.s, now, &frame.to_string());
    let actions = run.settle();
    run.keep(actions)
}
/// How often the trader was told that a resting stop is too small for the position.
fn outgrown(actions: &[Action]) -> usize {
    let is_told = |a: &&Action| matches!(a, Action::Notice(Notice::Event(event)) if event.code == STOP_TOO_SMALL);
    actions.iter().filter(is_told).count()
}

#[test]
fn a_late_fill_moves_a_small_whole_position_to_one_stop_and_no_warning_comes_between() {
    for is_refused in [false, true] {
        let mut run = started();
        let mut seen = hold(&mut run, "0.1");
        let actions = run.cancel(&["9"]);
        let rows = [entry(9, "2.9", &legs()), legs()[0].clone()];
        let actions = run.judge(&actions, &rows, "0.1");
        let (place, small) = run.separate(&actions, "0.1");
        seen.extend(run.answer(&place, RESTING));
        let shown = run.show(&stop(50, "80", "0.1", &small));
        assert_eq!(cancelled_ids(&writes(&shown)[0]), [9]);
        seen.extend(hold(&mut run, "0.3"));
        let actions = run.answer(&writes(&shown)[0], CANCELLED);
        let last = read(&actions, "orderStatus").unwrap();
        let actions = run.answer(&last, &ended("canceled", "2.7"));
        let (place, all) = run.separate(&actions, "0.3");
        assert_eq!(outgrown(&seen), 0, "it is being replaced");
        if is_refused {
            let actions = run.answer(&place, &refused("Invalid TP/SL price. asset=0"));
            assert!(done(&actions), "{actions:?}");
            let told = said(&actions);
            assert!(told.contains("A stop for all of it was refused"), "{told}");
            assert_eq!(outgrown(&actions), 0, "the lease holder may replace it");
            assert_eq!(outgrown(&hold(&mut run, "0.3")), 0);
            assert_eq!(outgrown(&run.later(31_000.)), 1, "it stays");
            continue;
        }
        seen.extend(run.answer(&place, &RESTING.replace("50", "51")));
        let shown = run.show(&stop(51, "80", "0.3", &all));
        assert_eq!(cancelled_ids(&writes(&shown)[0]), [50], "only now");
        // Told with the answer to that cancel, when nothing is left to go wrong.
        let ended = run.answer(&writes(&shown)[0], CANCELLED);
        assert!(done(&ended), "{ended:?}");
        let told = said(&ended);
        assert!(
            told.contains("0.3 filled. A separate stop at 80 covers"),
            "{told}"
        );
        seen.extend(shown);
        seen.extend(ended);
        assert_eq!(outgrown(&seen), 0);
    }
}

/// The other order's cancel goes first, so by place its result would be the entry's.
#[test]
fn a_cancel_never_sent_keeps_each_orders_own_result() {
    let mut run = beside();
    run.refuse = Some(Error::TimedOut);
    let actions = run.cancel(&["9", "20"]);
    let error = failure(&actions).expect("told");
    assert!(run.refuse.is_none() && writes(&actions).is_empty());
    assert!(writes(&run.later(15_000.)).is_empty());
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(results(&error), ["notSent", "notSent"]);
    let rows = &error.elements.as_ref().unwrap().0;
    for (row, symbol) in rows.iter().zip(["BTC-PERP", "ETH-PERP"]) {
        let ElementResult::NotSent { error: Some(own) } = &row.result else {
            panic!("{symbol} has a reason of its own");
        };
        let text = format!("The cancel of your {symbol} order was not sent");
        assert!(own.message.starts_with(&text), "{}", own.message);
    }
}

/// Its separate stop rests, so an entry whose own cancel failed is not tried again: another try
/// could place a second stop.
#[test]
fn an_entry_whose_cancel_was_never_sent_gets_no_second_stop() {
    let mut run = beside();
    let actions = run.cancel(&["9", "20"]);
    let actions = run.answer(&writes(&actions)[0], CANCELLED);
    let actions = run.judge(&actions, &part(&legs()), "2");
    let (place, cloid) = run.separate(&actions, "1");
    run.answer(&place, RESTING);
    run.refuse = Some(Error::State);
    let actions = run.show(&stop(50, "80", "1", &cloid));
    assert!(run.refuse.is_none(), "the entry's cancel was refused");
    // A second try would read the open orders first, so the command could not end here.
    let error = failure(&actions).expect("told at once");
    assert!(writes(&actions).is_empty() && writes(&run.later(15_000.)).is_empty());
    assert_eq!(results(&error), ["notSent", "applied"]);
    let covered = "A separate stop at 80 covers the 1 that had filled";
    assert!(error.message.contains(covered), "{}", error.message);
    assert!(error.message.contains("so it is still open"));
    assert_ne!(
        error.outcome,
        Some(Outcome::Unknown),
        "nothing about it is open"
    );
}

/// The same with a filled part too small for a stop: told once, with one result per order.
#[test]
fn a_small_part_whose_cancel_was_never_sent_is_told_once() {
    let mut run = beside();
    let actions = run.cancel(&["9", "20"]);
    let actions = run.answer(&writes(&actions)[0], CANCELLED);
    run.refuse = Some(Error::State);
    let rows = [entry(9, "2.9", &legs()), legs()[0].clone()];
    let actions = run.judge(&actions, &rows, "2");
    assert!(run.refuse.is_none(), "the entry's cancel was refused");
    let error = failure(&actions).expect("told at once");
    assert!(writes(&actions).is_empty() && writes(&run.later(15_000.)).is_empty());
    assert_eq!(results(&error), ["notSent", "applied"]);
    let bare = "The 0.1 that had filled is too small for a stop on Hyperliquid, so it has no stop";
    assert_eq!(error.message.matches(bare).count(), 1, "{}", error.message);
    assert!(error.message.contains("so it is still open"));
}

/// An unclear answer about one order leaves the entry its turn, with its stop first (TEAL-1306).
#[test]
fn an_unclear_cancel_of_another_order_never_keeps_the_entry_from_its_own() {
    let mut run = Run::new(&[
        entry(9, "3", &legs()),
        stop(10, "80", "3", TRADERS),
        json!({"coin":"ETH","oid":20,"side":"B","limitPx":"150","origSz":"1","sz":"1",
            "reduceOnly":false,"orderType":"Limit","tif":"Gtc","children":[]}),
    ]);
    let actions = run.cancel(&["9", "20"]);
    let first = writes(&actions);
    assert_eq!(cancelled_ids(&first[0]), [20]);
    let unclear = json!({"status":"ok","response":{"type":"cancel","data":{"statuses":[
        {"error":"unclassified cancel result"}]}}});
    // The unclear answer also makes the account's own list read, before the entry's.
    let mut actions = run.answer(&first[0], &unclear.to_string());
    actions.reverse();
    let actions = run.judge(&actions, &part(&legs()), "2");
    let (place, cloid) = run.separate(&actions, "1");
    run.answer(&place, RESTING);
    let shown = run.show(&stop(50, "80", "1", &cloid));
    let sent = writes(&shown);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        cancelled_ids(&sent[0]),
        [9],
        "the unclear cancel is never sent again"
    );
    let actions = run.answer(&sent[0], CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("canceled", "2"));
    let error = failure(&actions).expect("the unclear cancel is told");
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(results(&error), ["applied", "unknown"]);
}

/// The stop that may rest is told beside the orders, and the held entry keeps its reason.
#[test]
fn a_lost_stop_beside_a_cancelled_order_names_each_result() {
    let mut run = Run::new(&[
        entry(9, "3", &legs()),
        stop(10, "80", "3", TRADERS),
        json!({"coin":"ETH","oid":20,"side":"B","limitPx":"150","origSz":"1","sz":"1",
            "reduceOnly":false,"orderType":"Limit","tif":"Gtc","children":[]}),
    ]);
    let actions = run.cancel(&["20", "9"]);
    let first = writes(&actions);
    let actions = run.answer(&first[0], CANCELLED);
    let actions = run.judge(&actions, &part(&legs()), "2");
    let (place, _) = run.separate(&actions, "1");
    let now = safe_cex_engine::test_support::dispatch_now(&run.e);
    let request = place.id;
    let error = "network";
    run.e.handle(now, Event::HttpFailed { request, error });
    let actions = prepared_now(&mut run.e);
    let actions = run.keep(actions);
    let error = failure(&actions).unwrap();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(results(&error), ["applied", "notSent"]);
    assert!(error.message.contains(CANCEL_HELD), "{}", error.message);
    let open = "A separate stop at 80 may still be open";
    assert!(error.message.contains(open), "{}", error.message);
    assert!(writes(&run.later(15_000.)).is_empty(), "never sent again");
}

#[test]
fn cancel_anyway_of_several_orders_skips_a_missing_one() {
    let mut run = started();
    let actions = run.send(Command::CancelOrdersWithoutStop {
        command: 90,
        ids: vec!["404".into(), "9".into()],
    });
    let sent = writes(&actions);
    assert_eq!(cancelled_ids(&sent[0]), [9]);
    assert!(read(&actions, "frontendOpenOrders").is_none());
    let error = failure(&run.answer(&sent[0], CANCELLED)).expect("the missing one is told");
    assert_eq!(results(&error), ["notSent", "applied"]);
}

/// Someone else cancelled the entry first: its end is told, never as this cancel's doing.
#[test]
fn an_entry_already_closed_with_a_part_filled_is_not_called_cancelled_by_this() {
    let mut run = started();
    let cancel = run.covered(&part(&legs()));
    let covered = run.answer(&cancel, GONE);
    let (bare_run, bare) = bare(GONE);
    for (mut run, actions, open, stop) in [
        (
            run,
            covered,
            "2",
            "A separate stop at 80 covers the filled part.",
        ),
        (bare_run, bare, "2.9", "That is too small for a stop"),
    ] {
        let last = read(&actions, "orderStatus").unwrap();
        let mut actions = run.answer(&last, &ended("canceled", open));
        let list = read(&actions, "frontendOpenOrders").expect("it is looked for");
        actions.extend(run.answer(&list, "[]"));
        assert!(done(&actions), "{actions:?}");
        let told = said(&actions);
        for text in ["was already closed after", stop] {
            assert!(told.contains(text), "{told}");
        }
        assert!(!told.contains("was cancelled"), "{told}");
    }
}

/// The second entry, order 20, with its own stop 21.
fn second(size: &str, open: &str) -> Value {
    let mut row = entry(20, open, &[stop(21, "80", size, TRADERS)]);
    row["origSz"] = size.into();
    row
}
/// Cancels order 9, 1 of 3 filled, and then order 20. Order 9 ends on the stream while its status
/// is being read, and the read's answer closes it. Returns what follows order 20's accepted cancel.
fn second_cancelled(size: &str, open: &str, filled: &str, held: &str) -> (Run, Vec<Action>) {
    let mut run = Run::new(&[
        entry(9, "3", &legs()),
        legs()[0].clone(),
        second(size, size),
        stop(21, "80", size, TRADERS),
    ]);
    let mut rows = part(&legs());
    rows.extend([second(size, open), stop(21, "80", size, TRADERS)]);
    let actions = run.cancel(&["9", "20"]);
    let actions = run.judge(&actions, &rows, held);
    let (place, cloid) = run.separate(&actions, "1");
    run.answer(&place, RESTING);
    let shown = run.show(&stop(50, "80", "1", &cloid));
    let sent = writes(&shown);
    assert_eq!(cancelled_ids(&sent[0]), [9]);
    let actions = run.answer(&sent[0], CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    let s = run.s;
    let late = stream(
        &mut run.e,
        s,
        &[update(&entry(9, "2", &[]), "canceled", 77.)],
    );
    run.keep(late);
    let actions = run.answer(&last, &ended("canceled", "2"));
    assert!(said(&actions).contains("cancelled after 1 filled"));
    let sent = writes(&actions);
    assert_eq!(sent.len(), 1, "{actions:?}");
    let cancel = if action(&sent[0]).get("cancels").is_some() {
        sent[0].clone()
    } else {
        let (place, cloid) = run.separate(&actions, filled);
        run.answer(&place, &RESTING.replace("50", "60"));
        writes(&run.show(&stop(60, "80", filled, &cloid)))[0].clone()
    };
    assert_eq!(cancelled_ids(&cancel), [20]);
    let actions = run.answer(&cancel, CANCELLED);
    (run, actions)
}
fn second_ended(size: &str, open: &str) -> String {
    json!({"status":"order","order":{"order":second(size, open),"status":"canceled"}}).to_string()
}

/// Order 9's 1 is all of order 20 (0.5), or more than it had filled (0.1 of 3).
#[test]
fn a_late_end_of_one_entry_never_closes_the_next_one() {
    for (size, open) in [("0.5", "0.4"), ("3", "2.9")] {
        let (mut run, actions) = second_cancelled(size, open, "0.1", "1.1");
        assert!(writes(&actions).is_empty(), "{size}: {actions:?}");
        let last = read(&actions, "orderStatus").expect("its own end is read");
        let actions = run.answer(&last, &second_ended(size, open));
        assert!(done(&actions) && writes(&actions).is_empty(), "{size}");
        let told = said(&actions);
        let text = "after 0.1 filled. That is too small for a stop";
        assert!(told.contains(text), "{size}: {told}");
    }
}

/// Order 9's 1 is less than the 1.5 of order 20 that had filled.
#[test]
fn a_smaller_late_end_of_one_entry_never_hides_what_the_next_one_filled() {
    for (open, total, more) in [("1.5", "1.5", None), ("1", "2", Some("0.5"))] {
        let (mut run, actions) = second_cancelled("3", "1.5", "1.5", "2.5");
        let last = read(&actions, "orderStatus").expect("its own end is read");
        let mut actions = run.answer(&last, &second_ended("3", open));
        let told = said(&actions);
        let text = format!("cancelled after {total} filled");
        assert!(told.contains(&text), "{told}");
        if let Some(more) = more {
            let (place, _) = run.separate(&actions, more);
            actions = run.answer(&place, &RESTING.replace("50", "61"));
        }
        assert!(done(&actions) && writes(&actions).is_empty(), "{total}");
    }
}

/// The stream can tell the end before the cancel is answered: no status read is needed then.
#[test]
fn a_small_part_whose_end_the_stream_told_first_is_told_at_once() {
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let rows = [entry(9, "2.9", &legs()), legs()[0].clone()];
    let actions = run.judge(&actions, &rows, "2");
    let sent = writes(&actions);
    let s = run.s;
    let row = entry(9, "2.88", &[]);
    let late = stream(&mut run.e, s, &[update(&row, "canceled", 77.)]);
    assert!(said(&late).is_empty(), "{late:?}");
    run.keep(late);
    let actions = run.answer(&sent[0], CANCELLED);
    assert!(read(&actions, "orderStatus").is_none());
    assert!(done(&actions), "{actions:?}");
    let told = said(&actions);
    let text = "after 0.12 filled. That is too small for a stop";
    assert!(told.contains(text), "{told}");
}

/// A sent leverage change, never answered here.
fn change_leverage(run: &mut Run) -> HttpRequest {
    let actions = run.send(Command::SetLeverage {
        command: 91,
        symbol: "BTC-PERP".into(),
        leverage: 7.,
        side: None,
    });
    let read = read(&actions, "activeAssetData").expect("the margin mode is read first");
    let body = unchanged_setting(&run.e, &read);
    let actions = run.answer(&read, &body);
    let sent = writes(&actions);
    assert_eq!(sent.len(), 1, "{actions:?}");
    assert_eq!(action(&sent[0])["type"], "updateLeverage");
    sent[0].clone()
}

/// TEAL-1338: only an order that could open the coin waits for a leverage change without an answer.
#[test]
fn a_waiting_leverage_change_and_the_order_held_for_it_never_hold_the_cancel() {
    let mut run = started();
    change_leverage(&mut run);
    let order = json!({"symbol":"BTC-PERP","type":"limit","side":"buy","amount":1,"price":98});
    let held = run.send(Command::PlaceOrders {
        command: 92,
        orders: vec![serde_json::from_value(order).unwrap()],
    });
    assert!(writes(&held).is_empty(), "it could open the position");
    let cancel = run.covered(&part(&legs()));
    let actions = run.answer(&cancel, CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("canceled", "2"));
    assert!(done(&actions), "{actions:?}");
    assert!(writes(&actions).is_empty(), "the order still waits");
}

/// The change's answer arrives while the cancel reads, waits for its stop, or reads the end.
#[test]
fn a_leverage_answer_in_the_middle_of_a_cancel_changes_nothing_about_it() {
    let ok = (200, r#"{"status":"ok","response":{"type":"default"}}"#);
    let refused = (200, r#"{"status":"err","response":"Invalid leverage"}"#);
    let unknown = (502, "bad gateway");
    for (status, body) in [ok, refused, unknown] {
        for point in 0..4 {
            let mut run = started();
            let change = change_leverage(&mut run);
            let mut settled = false;
            let mut settle = |run: &mut Run, at: usize| {
                if at != point {
                    return;
                }
                reply(&mut run.e, &change, status, body);
                let actions = prepared_now(&mut run.e);
                let actions = run.keep(actions);
                assert!(writes(&actions).is_empty(), "{status} {point}: {actions:?}");
                assert!(!done(&actions) && failure(&actions).is_none());
                settled = actions.iter().any(|a| {
                    matches!(
                        a,
                        Action::Notice(Notice::CommandDone { command: 91, .. })
                            | Action::Notice(Notice::CommandFailed { command: 91, .. })
                    )
                });
            };
            let reading = run.cancel(&["9"]);
            settle(&mut run, 0);
            let actions = run.judge(&reading, &part(&legs()), "2");
            let (place, cloid) = run.separate(&actions, "1");
            settle(&mut run, 1);
            run.answer(&place, RESTING);
            settle(&mut run, 2);
            let shown = run.show(&stop(50, "80", "1", &cloid));
            let sent = writes(&shown);
            assert_eq!(sent.len(), 1, "{status} {point}");
            assert_eq!(cancelled_ids(&sent[0]), [9]);
            let actions = run.answer(&sent[0], CANCELLED);
            let last = read(&actions, "orderStatus").unwrap();
            settle(&mut run, 3);
            let actions = run.answer(&last, &ended("canceled", "2"));
            assert!(done(&actions), "{status} {point}: {actions:?}");
            assert!(settled, "{status} {point}: the change was answered once");
        }
    }
}

/// TEAL-1292: the same stop while the entry still rests.
fn keep(run: &mut Run) -> Vec<Action> {
    run.send(Command::CoverFilledPart {
        command: 90,
        id: "9".into(),
    })
}
/// The history read, when one is due, then the position.
fn past(run: &mut Run, actions: &[Action], rows: &[Value], history: &[Value]) -> Vec<Action> {
    past_held(run, actions, rows, history, "2")
}
fn past_held(
    run: &mut Run,
    actions: &[Action],
    rows: &[Value],
    history: &[Value],
    held: &str,
) -> Vec<Action> {
    assert!(writes(actions).is_empty());
    let orders = read(actions, "frontendOpenOrders").expect("the open orders are read");
    let mut next = run.answer(&orders, &json!(rows).to_string());
    if let Some(request) = read(&next, "historicalOrders") {
        assert!(writes(&next).is_empty());
        next = run.answer(&request, &json!(history).to_string());
    }
    // Asked for once a stop has fired. This one would let another be placed.
    if let Some(request) = read(&next, "activeAssetData") {
        next = run.answer(&request, r#"{"coin":"BTC","markPx":"81"}"#);
    }
    match read(&next, "clearinghouseState") {
        Some(state) => {
            let held = STATE.replace(r#""szi":"2""#, &format!(r#""szi":"{held}""#));
            run.answer(&state, &held)
        }
        None => next,
    }
}
fn result(actions: &[Action]) -> Option<String> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandDone {
            command: 90,
            result,
            ..
        }) => Some(result.to_string()),
        _ => None,
    })
}
/// The entry with this much filled and the stops beside it.
fn filled(open: &str, beside: &[Value]) -> Vec<Value> {
    let mut rows = vec![entry(9, open, &legs())];
    rows.extend(legs());
    rows.extend(beside.iter().cloned());
    rows
}
/// Up to the first separate stop, for 1 of 3, listed. Its client ID.
fn kept(run: &mut Run) -> String {
    let actions = keep(run);
    let actions = past(run, &actions, &filled("2", &[]), &[]);
    let (place, cloid) = run.separate(&actions, "1");
    let accepted = run.answer(&place, RESTING);
    assert!(!done(&accepted), "a list shows it first");
    let shown = run.show(&stop(50, "80", "1", &cloid));
    assert!(writes(&shown).is_empty(), "the entry is not cancelled");
    assert_eq!(result(&shown).as_deref(), Some(r#"["50"]"#));
    cloid
}

#[test]
fn a_resting_entrys_filled_part_gets_one_stop_and_new_fills_only_theirs() {
    let mut run = started();
    let cloid = kept(&mut run);
    assert_eq!(&cloid[..10], &TRADERS[..10], "the trader's own namespace");
    assert_eq!(&cloid[10..12], "f9");
    let ours = stop(50, "80", "1", &cloid);

    let actions = keep(&mut run);
    let actions = past(
        &mut run,
        &actions,
        &filled("2", std::slice::from_ref(&ours)),
        &[],
    );
    assert!(done(&actions) && writes(&actions).is_empty(), "{actions:?}");

    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("1.5", &[ours]), &[]);
    let (_, more) = run.separate(&actions, "0.5");
    assert_ne!(more, cloid);
    assert_eq!(more[..20], cloid[..20], "tied to the same entry");
}

#[test]
fn a_separate_stop_the_trader_cancelled_is_never_put_back() {
    let mut run = started();
    let cloid = kept(&mut run);
    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("2", &[]), &[]);
    assert!(done(&actions) && writes(&actions).is_empty());

    // Another client knows it from the venue's history alone.
    let mut other = started();
    let actions = keep(&mut other);
    let ended = update(&stop(50, "80", "1", &cloid), "canceled", 2.);
    let actions = past(&mut other, &actions, &filled("2", &[]), &[ended]);
    assert!(done(&actions) && writes(&actions).is_empty());
}

#[test]
fn an_unread_history_places_nothing() {
    let mut run = started();
    let actions = keep(&mut run);
    let orders = read(&actions, "frontendOpenOrders").unwrap();
    let actions = run.answer(&orders, &json!(filled("2", &[])).to_string());
    assert!(read(&actions, "historicalOrders").is_some());
    let actions = run.later(6_000.);
    let error = failure(&actions).unwrap();
    assert!(
        error.message.contains("no stop was added"),
        "{}",
        error.message
    );
    assert!(!error.message.contains(CANCEL_HELD), "{}", error.message);
    assert!(writes(&actions).is_empty());
}

#[test]
fn a_whole_position_stop_needs_no_separate_one() {
    let mut run = started();
    let actions = keep(&mut run);
    let whole = stop(12, "85", "0", TRADERS);
    let actions = past(&mut run, &actions, &filled("2", &[whole]), &[]);
    assert!(done(&actions) && writes(&actions).is_empty());
}

fn cover() -> Command {
    Command::CoverFilledPart {
        command: 90,
        id: "9".into(),
    }
}
/// A command this much later. After a minute, what was sent before can no longer land unseen.
fn after(run: &mut Run, ms: f64, command: Command) -> Vec<Action> {
    let now = safe_cex_engine::test_support::dispatch_now(&run.e);
    run.e.handle(now + ms, Event::Command(command));
    let actions = run.settle();
    run.keep(actions)
}
/// Up to a separate stop whose answer is lost. Its client ID.
fn lost() -> (Run, String) {
    let mut run = started();
    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("2", &[]), &[]);
    let (place, cloid) = run.separate(&actions, "1");
    reply(&mut run.e, &place, 500, "");
    let actions = run.settle();
    let actions = run.keep(actions);
    assert_eq!(failure(&actions).unwrap().outcome, Some(Outcome::Unknown));
    run.later(1_000.);
    (run, cloid)
}

#[test]
fn an_unconfirmed_separate_stop_is_sent_again_only_once_it_can_no_longer_land() {
    let mut run = started();
    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("2", &[]), &[]);
    let (place, first) = run.separate(&actions, "1");
    run.answer(&place, RESTING);
    let error = failure(&run.later(30_000.)).expect("it was never listed");
    assert!(
        error.message.contains("may still be open"),
        "{}",
        error.message
    );
    for _ in 0..2 {
        let actions = after(&mut run, 1., cover());
        let actions = past(&mut run, &actions, &filled("2", &[]), &[]);
        let error = failure(&actions).expect("it may still land");
        assert_eq!(error.outcome, Some(Outcome::NotSent), "by this command");
        assert!(
            error.message.contains("may still be open"),
            "{}",
            error.message
        );
        assert!(writes(&actions).is_empty() && !done(&actions));
    }
    let actions = after(&mut run, 60_000., cover());
    let actions = past(&mut run, &actions, &filled("2", &[]), &[]);
    let (_, second) = run.separate(&actions, "1");
    assert_ne!(first, second);
}

#[test]
fn a_lost_separate_stop_that_landed_or_ended_after_all_is_never_sent_again() {
    for late in [Some("open"), Some("canceled"), Some("filled"), None] {
        let (mut run, cloid) = lost();
        let mut ours = stop(50, "80", "1", &cloid);
        if late == Some("filled") {
            ours["sz"] = "0".into();
        }
        let (listed, history) = match late {
            Some("open") => (vec![ours], vec![]),
            Some(status) => (vec![], vec![update(&ours, status, 3.)]),
            // As many rows as Hyperliquid returns, all newer than the stop.
            None => {
                let other = update(&stop(7, "80", "1", TRADERS), "canceled", 9e15);
                (vec![], vec![other; 2_000])
            }
        };
        for _ in 0..2 {
            let actions = after(&mut run, 60_000., cover());
            let actions = past(&mut run, &actions, &filled("2", &listed), &history);
            assert!(writes(&actions).is_empty(), "{late:?}");
            assert_eq!(done(&actions), late.is_some(), "{late:?}: {actions:?}");
        }
    }
}

const LATE: &str = "0x11111111f90000000000000000000000";
/// A stop of ours for entry 9, with the mark of `like`.
fn twin(oid: u64, size: &str, like: &str) -> Value {
    let cloid = format!("{}{oid:0>12}", &like[..22]);
    assert_eq!(cloid.len(), LATE.len());
    stop(oid, "80", size, &cloid)
}

#[test]
fn a_separate_stop_that_landed_late_leaves_one_that_covers_the_part() {
    // This client, and another one that takes over and knows neither.
    for takes_over in [false, true] {
        let mut run = started();
        let cloid = kept(&mut run);
        if takes_over {
            run = started();
        }
        let ours = stop(50, "80", "1", &cloid);
        let traders = stop(60, "85", "0.5", TRADERS);
        let both = [ours.clone(), twin(51, "1", &cloid), traders.clone()];
        let actions = after(&mut run, 1., cover());
        let actions = past(&mut run, &actions, &filled("2", &both), &[]);
        let sent = writes(&actions);
        assert_eq!(sent.len(), 1, "{actions:?}");
        let gone = cancelled_ids(&sent[0]);
        assert!(gone == [50] || gone == [51], "{gone:?}");
        let actions = run.answer(&sent[0], CANCELLED);
        assert!(done(&actions) && writes(&actions).is_empty());
        assert!(said(&actions).contains("The extra one was cancelled"));

        // A further fill then gets its own, though more was sent than has filled before.
        let (left, over) = match gone == [50] {
            true => (both[1].clone(), &both[0]),
            false => (both[0].clone(), &both[1]),
        };
        let ended = [update(over, "canceled", 3.)];
        let actions = after(&mut run, 1., cover());
        let rows = filled("1.5", &[left, traders]);
        let actions = past(&mut run, &actions, &rows, &ended);
        run.separate(&actions, "0.5");
    }
}

#[test]
fn the_filled_part_keeps_its_stop() {
    let mut gone = Vec::new();
    for reversed in [false, true] {
        let cloid = kept(&mut started());
        let mut run = started();
        let mut both = [twin(50, "1", &cloid), twin(51, "1", &cloid)];
        if reversed {
            both.reverse();
        }
        let actions = after(&mut run, 1., cover());
        let actions = past(&mut run, &actions, &filled("2", &both), &[]);
        gone.push(cancelled_ids(&writes(&actions)[0]));
        run.answer(&writes(&actions)[0], CANCELLED);

        // The other one goes too, right after or much later.
        let ended: Vec<_> = both.iter().map(|own| update(own, "canceled", 3.)).collect();
        let wait = if reversed { 61_000. } else { 1_000. };
        let actions = after(&mut run, wait, cover());
        let actions = past(&mut run, &actions, &filled("2", &[]), &ended);
        if reversed {
            assert!(
                done(&actions) && writes(&actions).is_empty(),
                "the trader's choice"
            );
            let text = "1 of your BTC-PERP order has filled and has no stop. Place a stop for 1.";
            assert_eq!(said(&actions), text);
            let actions = after(&mut run, 1., cover());
            let actions = past(&mut run, &actions, &filled("2", &[]), &ended);
            assert!(done(&actions) && writes(&actions).is_empty());
            assert_eq!(said(&actions), "", "once");
            continue;
        }
        let (place, cloid) = run.separate(&actions, "1");
        run.answer(&place, RESTING);
        let again = stop(52, "80", "1", &cloid);
        assert!(done(&run.show(&again)));
        // Once only: the trader takes that one back too, and nothing more is sent.
        let mut all = ended.clone();
        all.push(update(&again, "canceled", 4.));
        for wait in [1., 61_000.] {
            let actions = after(&mut run, wait, cover());
            let actions = past(&mut run, &actions, &filled("2", &[]), &all);
            assert!(done(&actions) && writes(&actions).is_empty(), "{wait}");
        }
        // It counts like any other: a further fill gets only its own.
        let actions = after(&mut run, 1., cover());
        let actions = past(&mut run, &actions, &filled("1.5", &[again]), &ended);
        run.separate(&actions, "0.5");
    }
    assert_eq!(gone[0], gone[1]);
}

/// Up to one of two separate stops that was taken back beside a position of 2, and what both were.
fn trimmed() -> (Run, [Value; 2]) {
    let cloid = kept(&mut started());
    let mut run = started();
    let both = [twin(50, "1", &cloid), twin(51, "1", &cloid)];
    let looked = looks(&mut run, &filled("2", &both), &[]);
    assert_eq!(looked, (None, vec![50]));
    (run, both)
}
/// A look this much later that finds no separate stop.
fn finds_none(run: &mut Run, ms: f64, held: &str, history: &[Value]) -> Vec<Action> {
    let actions = after(run, ms, cover());
    past_held(run, &actions, &filled("2", &[]), history, held)
}

#[test]
fn the_filled_part_keeps_its_stop_beside_a_position_as_large() {
    // The history says nothing of the other one yet.
    let (mut run, _) = trimmed();
    let actions = finds_none(&mut run, 1_000., "2", &[]);
    run.separate(&actions, "1");
}

#[test]
fn the_filled_part_beside_a_smaller_position_waits_for_the_history() {
    // What the read and the stream say of the position, which one alone can show.
    for (held, streamed) in [("1", "2"), ("2", "1"), ("1", "1")] {
        for end in ["filled", "canceled", "canceled late", "none"] {
            let (mut run, both) = trimmed();
            hold(&mut run, streamed);
            let actions = finds_none(&mut run, 1_000., held, &[]);
            let error = failure(&actions).expect("it is asked again");
            assert_eq!(error.outcome, Some(Outcome::NotSent));
            assert!(writes(&actions).is_empty() && said(&actions).is_empty());

            let mut other = both[1].clone();
            if end == "filled" {
                other["sz"] = "0".into();
            }
            let mut history = vec![update(&both[0], "canceled", 3.)];
            if end != "none" {
                history.push(update(&other, end.trim_end_matches(" late"), 4.));
            }
            let is_late = matches!(end, "canceled late" | "none");
            let wait = if is_late { 61_000. } else { 5_000. };
            let actions = finds_none(&mut run, wait, held, &history);
            if end == "canceled" {
                run.separate(&actions, "1");
                continue;
            }
            assert!(done(&actions) && writes(&actions).is_empty(), "{end}");
            assert_eq!(said(&actions).contains("has no stop"), is_late, "{end}");
            // Told once.
            let actions = finds_none(&mut run, 1_000., held, &history);
            assert!(done(&actions) && writes(&actions).is_empty(), "{end}");
            assert_eq!(said(&actions), "", "{end}");
        }
    }
}

/// One look by a client: the stop it places, if any, and those it cancels.
fn looks(run: &mut Run, rows: &[Value], history: &[Value]) -> (Option<String>, Vec<u64>) {
    let actions = after(run, 1., cover());
    let actions = past(run, &actions, rows, history);
    let Some(sent) = writes(&actions).first().cloned() else {
        assert!(done(&actions), "{actions:?}");
        return (None, Vec::new());
    };
    if action(&sent).get("cancels").is_some() {
        let ids = cancelled_ids(&sent);
        let ok = vec!["success"; ids.len()];
        let body = json!({"status":"ok","response":{"type":"cancel","data":{"statuses":ok}}});
        assert!(done(&run.answer(&sent, &body.to_string())));
        return (None, ids);
    }
    let order = &action(&sent)["orders"][0];
    let (cloid, size) = (order["c"].as_str().unwrap(), order["s"].as_str().unwrap());
    run.answer(&sent, RESTING);
    let shown = run.show(&stop(60, "80", size, cloid));
    if let Some(request) = writes(&shown).first() {
        let ok = vec!["success"; cancelled_ids(request).len()];
        let body = json!({"status":"ok","response":{"type":"cancel","data":{"statuses":ok}}});
        assert!(done(&run.answer(request, &body.to_string())));
        return (Some(cloid.to_owned()), cancelled_ids(request));
    }
    assert!(done(&shown));
    (Some(cloid.to_owned()), Vec::new())
}

#[test]
fn a_client_that_takes_over_ends_with_one_separate_stop() {
    // The first client's stop is on its way and nowhere to be seen when the second one looks.
    let first = kept(&mut started());
    let mut second = started();
    let (own, gone) = looks(&mut second, &filled("2", &[]), &[]);
    assert!(gone.is_empty());
    let both = [
        stop(50, "80", "1", &first),
        stop(60, "80", "1", &own.unwrap()),
    ];
    let (placed, gone) = looks(&mut second, &filled("2", &both), &[]);
    assert_eq!((placed, gone.len()), (None, 1));

    // And back again: the first one knows only its own and finds the one that is left.
    let left = both
        .iter()
        .find(|row| row["oid"] != gone[0])
        .unwrap()
        .clone();
    let over = both.iter().find(|row| row["oid"] == gone[0]).unwrap();
    let ended = [update(over, "canceled", 3.)];
    let mut back = started();
    let nothing = (None, Vec::new());
    let rows = filled("2", std::slice::from_ref(&left));
    assert_eq!(looks(&mut back, &rows, &ended), nothing);
    let (more, _) = looks(&mut back, &filled("1.5", &[left]), &ended);
    assert!(more.is_some(), "a further fill gets its own");
}

#[test]
fn a_restart_in_the_middle_of_a_replacement_ends_with_one_separate_stop() {
    let cloid = kept(&mut started());
    let two = [twin(50, "1", &cloid), twin(51, "1", &cloid)];
    let (all, gone) = looks(&mut started(), &filled("1.5", &two), &[]);
    assert_eq!(gone, [50, 51]);
    let all = stop(52, "80", "1.5", &all.unwrap());

    // Restarted once the new one is listed, before the old ones went, and between those.
    for rest in [&two[..], &two[..1]] {
        let mut rows = rest.to_vec();
        rows.push(all.clone());
        let went = two[rest.len()..].iter();
        let ended: Vec<_> = went.map(|own| update(own, "canceled", 3.)).collect();
        let (placed, gone) = looks(&mut started(), &filled("1.5", &rows), &ended);
        assert_eq!(placed, None);
        assert_eq!(gone.len(), rest.len());
        assert!(!gone.contains(&52));
    }
    // Restarted before it was listed: the second new one replaces the old ones, and one of the two goes.
    let mut run = started();
    let (again, gone) = looks(&mut run, &filled("1.5", &two), &[]);
    assert_eq!(gone, [50, 51]);
    let both = [all, stop(60, "80", "1.5", &again.unwrap())];
    let ended: Vec<_> = two.iter().map(|own| update(own, "canceled", 3.)).collect();
    let (placed, gone) = looks(&mut run, &filled("1.5", &both), &ended);
    assert_eq!((placed, gone.len()), (None, 1));
}

#[test]
fn extra_separate_stops_that_do_not_fit_are_replaced_by_one_that_is_listed_first() {
    let mut run = started();
    let cloid = kept(&mut run);
    let ours = [stop(50, "80", "1", &cloid), twin(51, "1", &cloid)];
    let actions = after(&mut run, 1., cover());
    let actions = past(&mut run, &actions, &filled("1.5", &ours), &[]);
    let (place, all) = run.separate(&actions, "1.5");
    let accepted = run.answer(&place, RESTING);
    assert!(writes(&accepted).is_empty(), "both stay until it is listed");
    let shown = run.show(&stop(52, "80", "1.5", &all));
    let sent = writes(&shown);
    assert_eq!(cancelled_ids(&sent[0]), [50, 51]);
    let two =
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success","success"]}}}"#;
    assert!(done(&run.answer(&sent[0], two)));
}

#[test]
fn a_late_separate_stop_goes_after_its_entry_or_position_has_ended() {
    for (status, open, held, expected) in [
        ("canceled", "2", "2", 1),
        ("filled", "0", "3", 0),
        ("canceled", "2", "0", 2),
        ("filled", "0", "0", 2),
    ] {
        let mut run = started();
        let cloid = kept(&mut run);
        let ours = [stop(50, "80", "1", &cloid), twin(51, "1", &cloid)];
        hold(&mut run, held);
        let actions = after(&mut run, 1., cover());
        let orders = read(&actions, "frontendOpenOrders").unwrap();
        let actions = run.answer(&orders, &json!(ours).to_string());
        let last = read(&actions, "orderStatus").expect("how it ended");
        let mut actions = run.answer(&last, &ended(status, open));
        if let Some(history) = read(&actions, "historicalOrders") {
            actions = run.answer(&history, "[]");
        }
        let state = read(&actions, "clearinghouseState").expect("the position");
        let body = STATE.replace(r#""szi":"2""#, &format!(r#""szi":"{held}""#));
        let actions = run.answer(&state, &body);
        let gone: Vec<_> = writes(&actions).iter().flat_map(cancelled_ids).collect();
        assert_eq!(gone.len(), expected, "{status} {held}: {actions:?}");
    }
}

#[test]
fn a_closed_position_takes_the_separate_stops_of_a_resting_entry_and_a_further_fill_gets_its_own() {
    let mut run = started();
    let cloid = kept(&mut run);
    let ours = stop(50, "80", "1", &cloid);
    let rows = filled("2", std::slice::from_ref(&ours));
    // One of the two alone can be behind.
    let actions = after(&mut run, 1., cover());
    let actions = past_held(&mut run, &actions, &rows, &[], "0");
    assert!(done(&actions) && writes(&actions).is_empty());
    hold(&mut run, "0");
    let actions = after(&mut run, 1., cover());
    let actions = past_held(&mut run, &actions, &rows, &[], "0");
    let sent = writes(&actions);
    assert_eq!(cancelled_ids(&sent[0]), [50]);
    let actions = run.answer(&sent[0], CANCELLED);
    assert!(said(&actions).contains("Your position is closed"));
    let actions = after(&mut run, 1., cover());
    let over = [update(&ours, "canceled", 3.)];
    let actions = past_held(&mut run, &actions, &filled("1.5", &[]), &over, "0.5");
    run.separate(&actions, "0.5");
}

#[test]
fn a_new_fill_gets_its_stop_while_an_earlier_one_is_unknown() {
    let (mut run, first) = lost();
    let actions = after(&mut run, 1., cover());
    let actions = past(&mut run, &actions, &filled("1.5", &[]), &[]);
    let (place, second) = run.separate(&actions, "0.5");
    run.answer(&place, RESTING);
    let more = stop(50, "80", "0.5", &second);
    let error = failure(&run.show(&more)).expect("the first may still land");
    assert!(error.message.contains("may still be open"));

    // It does: nothing is extra, and nothing is missing.
    let rows = filled("1.5", &[more, stop(51, "80", "1", &first)]);
    let actions = after(&mut run, 1., cover());
    let actions = past(&mut run, &actions, &rows, &[]);
    assert!(done(&actions) && writes(&actions).is_empty());
}

#[test]
fn a_cancel_after_a_lost_separate_stop_waits_until_that_can_no_longer_land() {
    let (mut run, _) = lost();
    let cancel = || Command::CancelOrders {
        command: 90,
        ids: vec!["9".into()],
    };
    let actions = after(&mut run, 1., cancel());
    let actions = past(&mut run, &actions, &filled("2", &[]), &[]);
    let error = failure(&actions).expect("the order is kept");
    assert!(error.message.contains(CANCEL_HELD), "{}", error.message);
    assert!(writes(&actions).is_empty());
    let actions = after(&mut run, 60_000., cancel());
    let actions = past(&mut run, &actions, &filled("2", &[]), &[]);
    run.separate(&actions, "1");
}

#[test]
fn a_refused_separate_stop_is_told_and_can_be_tried_again() {
    let mut run = started();
    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("2", &[]), &[]);
    let (place, _) = run.separate(&actions, "1");
    let words = "Order must have minimum value of $10. asset=0";
    let actions = run.answer(&place, &refused(words));
    assert!(failure(&actions).is_some());
    assert!(writes(&actions).is_empty(), "the entry is not cancelled");
    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("2", &[]), &[]);
    run.separate(&actions, "1");
}

#[test]
fn fills_too_small_for_a_stop_are_collected_and_told_once() {
    let mut run = started();
    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("2.9", &[]), &[]);
    assert!(done(&actions) && writes(&actions).is_empty());
    let told = said(&actions);
    assert!(told.contains("none until more fills"), "{told}");
    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("2.9", &[]), &[]);
    assert_eq!(said(&actions), "");
    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("2.8", &[]), &[]);
    run.separate(&actions, "0.2");
}

/// $10.40 at its trigger can be worth less than $10 when it fires, and more can still fill.
#[test]
fn a_waiting_order_collects_up_to_the_real_minimum_and_a_cancel_places_from_ten_dollars() {
    let mut run = started();
    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("2.87", &[]), &[]);
    assert!(done(&actions) && writes(&actions).is_empty(), "{actions:?}");
    assert!(said(&actions).contains("none until more fills"));
    let actions = run.cancel(&["9"]);
    let actions = run.judge(&actions, &filled("2.87", &[]), "2");
    run.separate(&actions, "0.13");

    let mut run = started();
    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("2.86", &[]), &[]);
    run.separate(&actions, "0.14");
}

/// $10.40: worth too little to be sure, so it is no cover, and nothing better goes for it either.
#[test]
fn a_cancel_replaces_ours_that_may_be_refused_only_by_a_larger_one_and_leaves_the_traders() {
    let cloid = kept(&mut started());
    let ours = stop(51, "80", "0.13", &cloid);

    let mut run = started();
    let actions = run.cancel(&["9"]);
    let rows = filled("2.85", std::slice::from_ref(&ours));
    let actions = run.judge(&actions, &rows, "2");
    let (place, larger) = run.separate(&actions, "0.15");
    run.answer(&place, RESTING);
    let shown = run.show(&stop(50, "80", "0.15", &larger));
    assert_eq!(cancelled_ids(&writes(&shown)[0]), [51]);
    let actions = run.answer(&writes(&shown)[0], CANCELLED);
    assert_eq!(
        cancelled_ids(&writes(&actions)[0]),
        [9],
        "the entry goes last"
    );

    let mut run = started();
    let actions = run.cancel(&["9"]);
    let actions = run.judge(&actions, &filled("2.87", &[ours]), "2");
    assert_eq!(cancelled_ids(&writes(&actions)[0]), [9], "no second one");

    let mut run = started();
    let actions = run.cancel(&["9"]);
    let traders = stop(12, "80", "0.13", TRADERS);
    let actions = run.judge(&actions, &filled("2", &[traders]), "2");
    let (place, whole) = run.separate(&actions, "1");
    run.answer(&place, RESTING);
    let shown = run.show(&stop(50, "80", "1", &whole));
    assert_eq!(cancelled_ids(&writes(&shown)[0]), [9], "the trader's stays");
}

#[test]
fn a_filled_part_that_is_the_whole_position_needs_no_minimum() {
    let mut run = started();
    hold(&mut run, "0.1");
    let actions = keep(&mut run);
    let orders = read(&actions, "frontendOpenOrders").unwrap();
    let mut actions = run.answer(&orders, &json!(filled("2.9", &[])).to_string());
    if let Some(history) = read(&actions, "historicalOrders") {
        actions = run.answer(&history, "[]");
    }
    let state = read(&actions, "clearinghouseState").unwrap();
    let held = STATE.replace(r#""szi":"2""#, r#""szi":"0.1""#);
    let actions = run.answer(&state, &held);
    run.separate(&actions, "0.1");
}

/// It keeps its size, so what the trader adds later is not covered, and makes it a partial stop.
#[test]
fn a_cancels_stop_for_the_whole_position_is_told_once_the_trader_adds_to_it() {
    let mut run = started();
    hold(&mut run, "0.13");
    let actions = run.cancel(&["9"]);
    let actions = run.judge(&actions, &filled("2.87", &[]), "0.13");
    let (place, cloid) = run.separate(&actions, "0.13");
    run.answer(&place, RESTING);
    let shown = run.show(&stop(50, "80", "0.13", &cloid));
    let actions = run.answer(&writes(&shown)[0], CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    assert!(done(&run.answer(&last, &ended("canceled", "2.87"))));
    assert_eq!(outgrown(&run.later(31_000.)), 0, "it closes everything");

    assert_eq!(outgrown(&hold(&mut run, "0.5")), 0, "a larger one may come");
    let told = run.later(31_000.);
    assert_eq!(outgrown(&told), 1);
    let text = "closes only part of your position and is worth $10.40";
    let is_text = |a: &Action| matches!(a, Action::Notice(Notice::Event(event)) if event.message.contains(text));
    assert!(told.iter().any(is_text), "{told:?}");
    let resting = run.e.store().order("50").unwrap();
    assert_eq!(
        (resting.remaining, resting.status),
        (0.13, OrderStatus::Open)
    );
}

#[test]
fn a_separate_stop_the_position_outgrew_is_told_only_when_it_stays() {
    let mut run = started();
    hold(&mut run, "0.1");
    let ours = stop(51, "80", "0.1", "0x11111111f9aaaaaaaaaaaaaaaaaaaaaa");
    assert_eq!(outgrown(&run.show(&ours)), 0);
    assert_eq!(
        outgrown(&hold(&mut run, "0.3")),
        0,
        "a larger one replaces it"
    );
    assert_eq!(outgrown(&run.later(31_000.)), 1);
}

#[test]
fn one_larger_stop_replaces_ours_that_no_longer_works() {
    let mut run = started();
    let cloid = kept(&mut run);
    // $8 was the whole position once; it would not run beside a larger one.
    let small = stop(51, "80", "0.1", &cloid);
    let mut other = started();
    let actions = keep(&mut other);
    let rows = filled("2.7", std::slice::from_ref(&small));
    let actions = past(&mut other, &actions, &rows, &[]);
    let (place, larger) = other.separate(&actions, "0.3");
    other.answer(&place, RESTING);
    let shown = other.show(&stop(50, "80", "0.3", &larger));
    let sent = writes(&shown);
    assert_eq!(cancelled_ids(&sent[0]), [51], "only once that is listed");
    assert!(done(&other.answer(&sent[0], CANCELLED)));

    // A client that sees only the venue's rows still counts 0.3, not 0.4.
    let mut third = started();
    let actions = keep(&mut third);
    let past_rows = [update(&small, "canceled", 2.)];
    let rows = filled("2.7", &[stop(52, "80", "0.3", &larger)]);
    let actions = past(&mut third, &actions, &rows, &past_rows);
    assert!(done(&actions) && writes(&actions).is_empty());
    let actions = keep(&mut third);
    let rows = filled("2", &[stop(52, "80", "0.3", &larger)]);
    let actions = past(&mut third, &actions, &rows, &past_rows);
    third.separate(&actions, "0.7");
}

#[test]
fn a_whole_filled_entrys_own_stop_replaces_the_separate_ones() {
    let mut run = started();
    let cloid = kept(&mut run);
    let ours = stop(50, "80", "1", &cloid);
    let filled = json!({"status":"order","order":{"order":entry(9, "0", &[]),"status":"filled"}});
    // Its own stop is not listed yet, so ours stays.
    for own in [false, true] {
        let actions = keep(&mut run);
        let orders = read(&actions, "frontendOpenOrders").unwrap();
        let mut rows = vec![ours.clone()];
        if own {
            rows.extend(legs());
        }
        let actions = run.answer(&orders, &json!(rows).to_string());
        let last = read(&actions, "orderStatus").expect("the entry's end is read");
        let actions = run.answer(&last, &filled.to_string());
        let sent = writes(&actions);
        assert_eq!(sent.len(), usize::from(own));
        if own {
            assert_eq!(cancelled_ids(&sent[0]), [50]);
            assert!(done(&run.answer(&sent[0], CANCELLED)));
        } else {
            let state = read(&actions, "clearinghouseState").unwrap();
            let actions = run.answer(&state, STATE);
            assert!(done(&actions) && writes(&actions).is_empty());
        }
    }
}

/// The order stays open, so it can still fill completely; the stop of a cancel is one of ours too.
#[test]
fn the_separate_stop_of_a_cancel_that_was_not_carried_out_goes_once_the_order_fills() {
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let actions = run.judge(&actions, &part(&legs()), "2");
    let (place, cloid) = run.separate(&actions, "1");
    run.answer(&place, RESTING);
    run.refuse = Some(Error::State);
    let ours = stop(50, "80", "1", &cloid);
    let error = failure(&run.show(&ours)).expect("the cancel was not sent");
    assert!(error.message.contains("so it is still open"));

    let actions = keep(&mut run);
    let orders = read(&actions, "frontendOpenOrders").unwrap();
    let mut rows = vec![ours];
    rows.extend(legs());
    let actions = run.answer(&orders, &json!(rows).to_string());
    let last = read(&actions, "orderStatus").expect("the entry's end is read");
    let actions = run.answer(&last, &ended("filled", "0"));
    let sent = writes(&actions);
    assert_eq!(cancelled_ids(&sent[0]), [50], "the order's own stop stays");
    assert!(done(&run.answer(&sent[0], CANCELLED)));
}

#[test]
fn a_cancel_waits_for_the_stop_being_placed_and_counts_it() {
    let mut run = started();
    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("2", &[]), &[]);
    let (place, cloid) = run.separate(&actions, "1");
    run.answer(&place, RESTING);
    let actions = run.send(Command::CancelOrders {
        command: 91,
        ids: vec!["9".into()],
    });
    assert!(read(&actions, "frontendOpenOrders").is_none());
    let ours = stop(50, "80", "1", &cloid);
    run.show(&ours);
    // The wait's own refresh is answered before the cancel's read goes out.
    let refresh = read(&run.later(500.), "frontendOpenOrders").unwrap();
    let rows = filled("2", &[ours]);
    let actions = run.answer(&refresh, &json!(rows).to_string());
    let actions = past(&mut run, &actions, &rows, &[]);
    assert_eq!(cancelled_ids(&writes(&actions)[0]), [9], "no second stop");
}

#[test]
fn nothing_is_read_for_an_entry_with_nothing_resting() {
    let mut run = Run::new(&[]);
    let actions = keep(&mut run);
    assert_eq!(result(&actions).as_deref(), Some("[]"));
    assert!(read(&actions, "frontendOpenOrders").is_none());
}

fn leg_entry(run: &Run) -> Option<String> {
    run.e.store().order("10").unwrap().parent_id.clone()
}
fn parts_due(run: &mut Run, command: u32) -> Value {
    let actions = run.send(Command::Venue {
        command,
        action: safe_cex_engine::VenueAction::FilledPartsDue,
    });
    let answer = actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandDone {
            command: id,
            result,
            ..
        }) if *id == command => Some(serde_json::from_str(result).unwrap()),
        _ => None,
    });
    answer.expect("answered from the store at once")
}
#[test]
fn an_attached_stop_names_its_entry_until_that_has_filled_whole() {
    let mut run = started();
    assert_eq!(leg_entry(&run).as_deref(), Some("9"));
    let s = run.s;
    stream(
        &mut run.e,
        s,
        &[update(&entry(9, "0.0", &[]), "filled", 2.)],
    );
    assert_eq!(leg_entry(&run), None);
}
#[test]
fn a_list_ties_a_leg_listed_before_its_entry_and_frees_one_whose_entry_is_gone() {
    let mut run = started();
    let mut list = |rows: Vec<Value>| {
        let mut actions = run.send(Command::Venue {
            command: 91,
            action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
        });
        actions.extend(run.later(5_000.));
        let request = read(&actions, "frontendOpenOrders").expect("the orders are read");
        run.answer(&request, &json!(rows).to_string());
        leg_entry(&run)
    };
    let gone = list(legs());
    assert_eq!(gone, None);
    let mut rows = part(&legs());
    rows.reverse();
    assert_eq!(list(rows).as_deref(), Some("9"));
}
#[test]
fn a_filled_part_is_due_until_its_stop_is_asked_for() {
    let mut run = started();
    let (none, soon) = (json!([]), json!([{"id":"9","again":false}]));
    assert_eq!(parts_due(&mut run, 80)["due"], none);
    let s = run.s;
    stream(
        &mut run.e,
        s,
        &[update(&entry(9, "2", &legs()), "open", 2.)],
    );
    let first = parts_due(&mut run, 81);
    assert_eq!(first["due"], none);
    let at = first["next"].as_f64().unwrap();
    // `send` runs at a fixed time, so the clock is set by the event itself.
    run.e.handle(
        at,
        Event::Command(Command::Venue {
            command: 83,
            action: safe_cex_engine::VenueAction::FilledPartsDue,
        }),
    );
    let due = prepared_now(&mut run.e).into_iter().find_map(|a| match a {
        Action::Notice(Notice::CommandDone {
            command: 83,
            result,
        }) => Some(serde_json::from_str::<Value>(&result).unwrap()["due"].clone()),
        _ => None,
    });
    assert_eq!(due, Some(soon));
    keep(&mut run);
    assert_eq!(parts_due(&mut run, 84)["due"], none, "one is being placed");
}

/// Whatever read never gets its answer, a cancel ends once, and soon.
#[test]
fn every_cancel_ends_though_a_read_is_never_answered() {
    const READS: [&str; 5] = [
        "",
        "frontendOpenOrders",
        "clearinghouseState",
        "orderStatus",
        "historicalOrders",
    ];
    let mut wrong: Vec<String> = vec![];
    // Open when the cancel starts, and open when the entry ends.
    for (open, last) in [
        ("3", "3"),
        ("2.9", "2.9"),
        ("2.9", "2"),
        ("2", "2"),
        ("2", "1"),
    ] {
        for answer in [CANCELLED, GONE] {
            for (silent, first) in READS
                .iter()
                .flat_map(|read| [(*read, true), (*read, false)])
            {
                let case = format!(
                    "{open} then {last} open, {silent} silent from the start: {first}, {answer}"
                );
                let mut run = started();
                let now = |run: &Run| safe_cex_engine::test_support::dispatch_now(&run.e);
                let began = now(&run);
                let mut actions = run.cancel(&["9"]);
                let mut ends = 0;
                let mut cancelled = false;
                let mut clock = began;
                while clock < began + 30_000. {
                    let ended_now =
                        usize::from(done(&actions)) + usize::from(failure(&actions).is_some());
                    ends += ended_now;
                    let asked: Vec<HttpRequest> = (actions.iter())
                        .filter_map(|a| match a {
                            Action::Http(r) => Some(r.clone()),
                            _ => None,
                        })
                        .collect();
                    let mut next = vec![];
                    for request in asked {
                        if request.url.ends_with("/exchange") {
                            if action(&request).get("cancels").is_some() {
                                cancelled = true;
                                next.extend(run.answer(&request, answer));
                                continue;
                            }
                            let order = action(&request)["orders"][0].clone();
                            let (cloid, size) = (order["c"].as_str(), order["s"].as_str());
                            next.extend(run.answer(&request, RESTING));
                            let row = stop(50, "80", size.unwrap(), cloid.unwrap());
                            next.extend(run.show(&row));
                            continue;
                        }
                        let wanted = kind(&request);
                        if wanted == silent && (first || cancelled) {
                            continue;
                        }
                        let rows = json!([entry(9, open, &legs()), legs()[0]]).to_string();
                        let body = match wanted.as_str() {
                            "frontendOpenOrders" if cancelled => "[]".to_owned(),
                            "frontendOpenOrders" => rows,
                            "clearinghouseState" => STATE.to_owned(),
                            "orderStatus" => ended("canceled", last),
                            "historicalOrders" => "[]".to_owned(),
                            _ => continue,
                        };
                        next.extend(run.answer(&request, &body));
                    }
                    if next.is_empty() {
                        // Engine time moves only with a timer, so the test keeps its own.
                        clock = clock.max(now(&run)) + 250.;
                        next = run.run(clock);
                    }
                    actions = next;
                }
                if ends != 1 {
                    wrong.push(format!("{ends} ends: {case}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A separate stop that fired against the rest of its own order, looked at 10 s after the last mark,
/// up to the price read, when one is due.
fn fired(stored: f64, age: f64) -> (Run, Vec<Action>) {
    let mut run = started();
    let cloid = kept(&mut run);
    let symbol = run.e.store().order("9").unwrap().symbol.clone();
    run.e
        .store_mut()
        .update_ticker(&symbol, |t| t.mark = stored);
    run.e.store_mut().observe_ticker_fields(&symbol, 1 << 3);
    let mut over = stop(50, "80", "1", &cloid);
    over["sz"] = "0".into();
    let actions = after(&mut run, age, cover());
    let orders = read(&actions, "frontendOpenOrders").expect("the open orders are read");
    let next = run.answer(&orders, &json!(filled("1", &[])).to_string());
    let request = read(&next, "historicalOrders").expect("how it ended is read");
    let next = run.answer(&request, &json!([update(&over, "filled", 3.)]).to_string());
    (run, next)
}
fn holds_one(run: &mut Run, actions: &[Action]) -> Vec<Action> {
    let state = read(actions, "clearinghouseState").expect("then the position");
    run.answer(&state, &STATE.replace(r#""szi":"2""#, r#""szi":"1""#))
}

#[test]
fn a_fired_stop_is_placed_again_by_a_mark_just_read_never_by_an_old_one() {
    for (stored, now, placed) in [(79., "81", true), (81., "79", false)] {
        let (mut run, actions) = fired(stored, 10_000.);
        let price = read(&actions, "activeAssetData").expect("the old mark is not trusted");
        assert!(read(&actions, "clearinghouseState").is_none());
        let next = run.answer(
            &price,
            &json!({"user":"0x1","coin":"BTC","markPx":now}).to_string(),
        );
        let ended = holds_one(&mut run, &next);
        if placed {
            run.separate(&ended, "1");
        } else {
            assert!(done(&ended) && writes(&ended).is_empty(), "{ended:?}");
            let said = said(&ended);
            assert!(said.contains("still open without a stop"), "{said}");
        }
    }
    let (mut run, actions) = fired(81., 1_000.);
    assert!(read(&actions, "activeAssetData").is_none(), "seen just now");
    let ended = holds_one(&mut run, &actions);
    run.separate(&ended, "1");
}

#[test]
fn without_a_mark_a_fired_stop_is_not_placed_again_and_that_is_told() {
    for broken in [(500, ""), (200, r#"{"coin":"ETH","markPx":"81"}"#)] {
        let (mut run, mut actions) = fired(81., 10_000.);
        for _ in 0..3 {
            let price = read(&actions, "activeAssetData").expect("asked three times");
            reply(&mut run.e, &price, broken.0, broken.1);
            actions = run.settle();
            actions = run.keep(actions);
            actions.extend(run.later(1_500.));
        }
        assert!(read(&actions, "activeAssetData").is_none());
        let ended = holds_one(&mut run, &actions);
        assert!(done(&ended) && writes(&ended).is_empty(), "{ended:?}");
        let said = said(&ended);
        assert!(said.contains("still open without a stop"), "{said}");
    }
}
