//! TEAL-1267: Hyperliquid cancels the attached stop with a part-filled entry, so a cancel gives the
//! filled part a stop of its own first, and is sent only once a list shows it.
mod support;
use safe_cex_engine::error::CANCEL_HELD;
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
    let action = action(r);
    assert_eq!(action["type"], "cancel", "{action}");
    let rows = action["cancels"].as_array().unwrap();
    rows.iter().map(|c| c["o"].as_u64().unwrap()).collect()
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
        };
        let rows: Vec<_> = rows.iter().map(|row| update(row, "open", 1.)).collect();
        let actions = stream(&mut run.e, s, &rows);
        run.keep(actions);
        run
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
        let actions = prepared_now(&mut self.e);
        self.keep(actions)
    }
    fn cancel(&mut self, ids: &[&str]) -> Vec<Action> {
        self.send(Command::CancelOrders {
            command: 90,
            ids: ids.iter().map(|id| (*id).into()).collect(),
        })
    }
    fn answer(&mut self, request: &HttpRequest, body: &str) -> Vec<Action> {
        reply(&mut self.e, request, 200, body);
        let actions = prepared_now(&mut self.e);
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
            let actions = prepared_now(&mut self.e);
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
    assert!(said(&actions).contains("too small for a stop"));
    assert!(done(&run.answer(&sent[0], CANCELLED)));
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
    let gone = json!({"status":"ok","response":{"type":"cancel","data":{"statuses":[
        {"error":"Order was never placed, already canceled, or filled. asset=0"}]}}});
    let actions = run.answer(&cancel, &gone.to_string());
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("filled", "0"));
    let orders = read(&actions, "frontendOpenOrders").expect("its own stop is looked for");
    let rows = json!([stop(10, "80", "3", TRADERS), stop(50, "80", "1", TRADERS)]);
    let actions = run.answer(&orders, &rows.to_string());
    let sent = writes(&actions);
    assert_eq!(cancelled_ids(&sent[0]), [50]);
    assert!(done(&run.answer(&sent[0], CANCELLED)));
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

#[test]
fn a_failed_cancel_of_the_others_is_the_reason_an_unread_entry_stays() {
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
    let text = "Your BTC-PERP buy at 99 was not cancelled, because cancelling the other orders failed. Try it again.";
    assert!(error.message.ends_with(text), "{}", error.message);
    let unconfirmed = "We couldn’t confirm this change. Check your open orders";
    assert!(error.message.starts_with(unconfirmed), "{}", error.message);
    // Trying again protects the filled part, so this is no "cancel anyway".
    assert!(!error.message.contains(CANCEL_HELD), "{}", error.message);
    assert!(writes(&actions).is_empty());
}

/// A stop under $10 is listed and then rejected when it fires, unless it closes the whole position
/// (live 2026-12-27).
#[test]
fn a_stop_too_small_to_fire_neither_counts_nor_is_placed() {
    // $8 beside a larger position: cancelled and told, nothing placed.
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let mut rows = part(&legs());
    rows.push(stop(12, "80", "1.9", TRADERS));
    let actions = run.judge(&actions, &rows, "2");
    assert_eq!(cancelled_ids(&writes(&actions)[0]), [9]);
    let told = said(&actions);
    assert!(told.contains("The 0.1 that filled is too small"), "{told}");

    // A standing stop that small protects nothing.
    let mut run = started();
    let actions = run.cancel(&["9"]);
    let mut rows = part(&legs());
    rows.push(stop(12, "85", "0.1", TRADERS));
    let actions = run.judge(&actions, &rows, "1");
    run.separate(&actions, "1");
}

#[test]
fn late_fills_too_small_for_a_stop_are_told() {
    let mut run = started();
    let cancel = run.covered(&part(&legs()));
    let actions = run.answer(&cancel, CANCELLED);
    let last = read(&actions, "orderStatus").unwrap();
    let actions = run.answer(&last, &ended("canceled", "1.9"));
    assert!(writes(&actions).is_empty());
    let told = said(&actions);
    assert!(told.contains("filled 0.1 more"), "{told}");
    assert!(told.contains("does not run stops this small"), "{told}");
    assert!(done(&actions), "{actions:?}");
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
    assert!(writes(actions).is_empty());
    let orders = read(actions, "frontendOpenOrders").expect("the open orders are read");
    let mut next = run.answer(&orders, &json!(rows).to_string());
    if let Some(request) = read(&next, "historicalOrders") {
        assert!(writes(&next).is_empty());
        next = run.answer(&request, &json!(history).to_string());
    }
    match read(&next, "clearinghouseState") {
        Some(state) => run.answer(&state, STATE),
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

#[test]
fn an_unconfirmed_separate_stop_is_never_sent_again() {
    let mut run = started();
    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("2", &[]), &[]);
    let (place, _) = run.separate(&actions, "1");
    run.answer(&place, RESTING);
    let error = failure(&run.later(30_000.)).expect("it was never listed");
    assert!(
        error.message.contains("may still be open"),
        "{}",
        error.message
    );
    let actions = keep(&mut run);
    let actions = past(&mut run, &actions, &filled("2", &[]), &[]);
    assert!(done(&actions) && writes(&actions).is_empty());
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
    let sent = writes(&actions);
    assert_eq!(
        cancelled_ids(&sent[0]),
        [51],
        "it goes before the larger one"
    );
    let actions = other.answer(&sent[0], CANCELLED);
    let (_, larger) = other.separate(&actions, "0.3");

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
            assert!(done(&actions));
        }
    }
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
