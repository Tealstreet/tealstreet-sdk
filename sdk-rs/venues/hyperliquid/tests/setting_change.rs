//! A leverage or margin change without an answer: it ends as unknown, it is never sent
//! again by itself, and only orders that could open a position in its coin wait for it.
mod support;

use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Notice, Outcome, Response, TimerId, VenueError,
};
use safe_cex_venue_hyperliquid::{Hyperliquid, Options};
use serde_json::{Value, json};
use support::*;

const ACCOUNT: &str = "0x14791697260e4c9a71f18484c9f997b308e59325";
const OK: &str = r#"{"status":"ok","response":{"type":"default"}}"#;
const ISOLATED: &str = r#"{"user":"0x14791697260e4c9a71f18484c9f997b308e59325","coin":"BTC","leverage":{"type":"isolated","value":10,"rawUsd":"0"},"maxTradeSzs":["1","1"],"availableToTrade":["1","1"],"markPx":"100"}"#;
const RESTING: &str =
    r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":31}}]}}}"#;

/// One engine on one clock: every timer fires when due, and only the test answers writes.
struct Run {
    e: Engine<Hyperliquid>,
    now: f64,
    timers: Vec<(TimerId, f64)>,
    writes: Vec<HttpRequest>,
    reads: Vec<HttpRequest>,
    results: Vec<(u32, Result<String, VenueError>)>,
    events: Vec<&'static str>,
}

impl Run {
    fn new(e: Engine<Hyperliquid>) -> Self {
        let mut run = Self {
            e,
            now: 2000.,
            timers: vec![],
            writes: vec![],
            reads: vec![],
            results: vec![],
            events: vec![],
        };
        run.until(2000.);
        run.reads.clear();
        run
    }
    /// An engine that reads its own account.
    fn own() -> Self {
        Self::new(ready("disabled").0)
    }
    /// A page whose account state arrives as frames, as in the browser client.
    fn page() -> Self {
        let mut e = private_engine(
            Options {
                key: Some(ACCOUNT.into()),
                application_id: Some(ACCOUNT.into()),
                ..Options::default()
            },
            TEST_SECRET.into(),
            false,
        );
        e.set_frame_fed().unwrap();
        e.start(1000.);
        for _ in 0..20 {
            for action in prepared_now(&mut e) {
                if let Action::Http(r) = action {
                    let body = if kind(&r) == "perpDexs" {
                        "[null]"
                    } else {
                        META
                    };
                    reply(&mut e, &r, 200, body);
                }
            }
        }
        let (mut source, socket) = ready("disabled");
        message(
            &mut source,
            socket,
            1500.,
            r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"B","limitPx":"90","origSz":"1","sz":"1","reduceOnly":true,"orderType":"Limit","tif":"Alo"},"status":"open"}]}"#,
        );
        let frame = source.snapshot_frame(1500.).to_vec();
        e.apply_frame(1500., &frame, true).unwrap();
        Self::new(e)
    }
    fn collect(&mut self) {
        for action in prepared_now(&mut self.e) {
            match action {
                Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => self.timers.retain(|(id, _)| *id != timer),
                Action::Http(r) if r.url.ends_with("/exchange") => self.writes.push(r),
                Action::Http(r) => self.reads.push(r),
                Action::Notice(Notice::CommandDone { command, result }) => {
                    self.results.push((command, Ok(result)));
                }
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    self.results.push((command, Err(error)));
                }
                Action::Notice(Notice::Event(event)) => self.events.push(event.code),
                _ => {}
            }
        }
    }
    fn until(&mut self, until: f64) {
        self.collect();
        for _ in 0..512 {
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
    fn send(&mut self, command: Command) {
        self.send_within(command, None);
    }
    /// `wait` is how long the caller waits for the result.
    fn send_within(&mut self, command: Command, wait: Option<u32>) {
        self.e.handle_command(self.now, command, wait).unwrap();
        self.until(self.now);
    }
    fn leverage(&mut self, command: u32, leverage: f64) {
        self.send(Command::SetLeverage {
            command,
            symbol: "BTC-PERP".into(),
            leverage,
            side: None,
        });
    }
    fn margin(&mut self, command: u32, isolated: bool) {
        self.send(Command::SetMarginType {
            command,
            symbol: "BTC-PERP".into(),
            isolated,
        });
    }
    fn order(&mut self, command: u32, side: &str, price: f64, reduce_only: bool) {
        self.send(place(
            command,
            json!({"symbol":"BTC-PERP","type":"limit","side":side,"amount":1,
            "price":price,"reduceOnly":reduce_only}),
        ));
    }
    fn answer(&mut self, write: usize, body: &str) {
        self.answer_status(write, 200, body);
    }
    fn answer_status(&mut self, write: usize, status: u16, body: &str) {
        let request = self.writes[write].id;
        self.e.handle(
            self.now,
            Event::HttpResponse {
                request,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        self.until(self.now);
    }
    /// What each write asked for: its type, and the leverage or the first order's price.
    fn sent(&self) -> Vec<String> {
        self.writes
            .iter()
            .map(|write| {
                let body: Value =
                    serde_json::from_str(write.body.as_deref().unwrap()).expect("JSON");
                let action = &body["action"];
                match action["type"].as_str().unwrap() {
                    "updateLeverage" => format!(
                        "leverage {} {}",
                        action["leverage"],
                        if action["isCross"] == true {
                            "cross"
                        } else {
                            "isolated"
                        }
                    ),
                    "order" => format!("order {}", action["orders"][0]["p"].as_str().unwrap()),
                    other => other.to_owned(),
                }
            })
            .collect()
    }
    fn first_order(&self, write: usize) -> Value {
        let body: Value =
            serde_json::from_str(self.writes[write].body.as_deref().unwrap()).unwrap();
        body["action"]["orders"][0].clone()
    }
    fn result(&self, command: u32) -> Option<&Result<String, VenueError>> {
        let mut found = self.results.iter().filter(|(id, _)| *id == command);
        let result = found.next().map(|(_, result)| result);
        assert!(found.next().is_none(), "{command} ended twice");
        result
    }
    fn outcome(&self, command: u32) -> Option<Outcome> {
        self.result(command)?.as_ref().unwrap_err().outcome
    }
    fn setting(&self) -> f64 {
        self.e.store().setting("BTC-PERP").unwrap().leverage
    }
}

fn place(command: u32, order: Value) -> Command {
    Command::PlaceOrders {
        command,
        orders: vec![serde_json::from_value(order).expect("fixture order")],
    }
}

#[test]
fn an_opening_order_waits_for_the_change_before_it() {
    for mut run in [Run::own(), Run::page()] {
        run.leverage(1, 5.);
        run.order(2, "buy", 90., false);
        run.until(12_000.);
        assert_eq!(run.sent(), ["leverage 5 cross"]);
        run.answer(0, OK);
        run.until(13_000.);
        assert_eq!(run.sent(), ["leverage 5 cross", "order 90"]);
        run.answer(1, RESTING);
        assert!(run.result(1).unwrap().is_ok() && run.result(2).unwrap().is_ok());
        assert_eq!(run.setting(), 5.);
    }
}

#[test]
fn an_opening_order_never_goes_out_when_the_change_before_it_got_no_answer() {
    for margin in [false, true] {
        for mut run in [Run::own(), Run::page()] {
            if margin {
                run.margin(1, true);
            } else {
                run.leverage(1, 5.);
            }
            // As the web Agent does: it stops waiting after 10 s and sends its next step.
            run.until(12_000.);
            run.order(2, "buy", 90., false);
            run.until(21_900.);
            assert!(run.result(2).is_none());
            run.until(22_100.);
            assert_eq!(run.outcome(1), Some(Outcome::Unknown));
            assert_eq!(run.outcome(2), Some(Outcome::NotSent));
            let error = run.result(2).unwrap().as_ref().unwrap_err();
            assert!(error.message.contains("wasn’t sent"), "{}", error.message);
            run.answer(0, OK);
            run.until(120_000.);
            assert_eq!(run.sent().len(), 1, "only the change was ever sent");
        }
    }
}

#[test]
fn an_opening_order_goes_out_after_a_refused_change() {
    for mut run in [Run::own(), Run::page()] {
        run.margin(1, true);
        run.order(2, "buy", 90., false);
        run.answer(
            0,
            r#"{"status":"err","response":"Cannot switch leverage type with open position."}"#,
        );
        run.until(4000.);
        assert_eq!(run.outcome(1), Some(Outcome::Rejected));
        assert_eq!(run.sent(), ["leverage 10 isolated", "order 90"]);
    }
}

#[test]
fn everything_that_cannot_open_the_coin_passes_an_unanswered_change() {
    let stop = json!({"symbol":"BTC-PERP","type":"stop_market","side":"sell","amount":1,
        "price":80,"triggerPrice":80,"reduceOnly":true});
    let close = json!({"symbol":"BTC-PERP","type":"limit","side":"sell","amount":1,
        "price":110,"close":true});
    let cancel = Command::CancelOrders {
        command: 3,
        ids: vec!["9".into()],
    };
    for (command, sent) in [
        (place(3, stop), "order 95"),
        (place(3, close), "order 110"),
        (cancel, "cancel"),
    ] {
        let mut run = Run::page();
        run.leverage(1, 5.);
        // Even past an opening order that waits.
        run.order(2, "buy", 90., false);
        run.send(command);
        run.until(3000.);
        assert_eq!(run.sent(), ["leverage 5 cross", sent]);
        // What passes says so on the wire: Hyperliquid may only reduce with it.
        let wire: Value = serde_json::from_str(run.writes[1].body.as_deref().unwrap()).unwrap();
        if sent != "cancel" {
            assert_eq!(wire["action"]["orders"][0]["r"], true, "{sent}: {wire}");
        }
        run.until(22_100.);
        assert_eq!(run.outcome(2), Some(Outcome::NotSent));
    }
}

fn trigger(kind: &str, amount: f64, reduce_only: bool) -> Value {
    json!({"symbol":"BTC-PERP","type":kind,"side":"sell","amount":amount,
        "price":80,"triggerPrice":80,"reduceOnly":reduce_only})
}

/// A stop or target with its own size and without reduce-only can open a position.
#[test]
fn a_sized_trigger_without_reduce_only_waits_as_an_opening_order_does() {
    for kind in ["stop_market", "take_profit_market"] {
        for answered in [true, false] {
            for mut run in [Run::own(), Run::page()] {
                run.leverage(1, 5.);
                run.send(place(2, trigger(kind, 1., false)));
                run.until(12_000.);
                assert_eq!(run.sent(), ["leverage 5 cross"], "{kind}");
                if answered {
                    run.answer(0, OK);
                    run.until(13_000.);
                    assert_eq!(run.sent().len(), 2, "{kind}");
                    assert_eq!(run.first_order(1)["r"], false, "{kind}");
                } else {
                    run.until(22_100.);
                    assert_eq!(run.outcome(2), Some(Outcome::NotSent), "{kind}");
                    run.until(60_000.);
                    assert_eq!(run.sent().len(), 1, "{kind}");
                }
            }
        }
    }
}

#[test]
fn a_reduce_only_or_whole_position_trigger_passes_an_unanswered_change() {
    for kind in ["stop_market", "take_profit_market"] {
        for (amount, reduce_only) in [(1., true), (0., true), (0., false)] {
            for mut run in [Run::own(), Run::page()] {
                run.leverage(1, 5.);
                run.send(place(2, trigger(kind, amount, reduce_only)));
                run.until(3000.);
                assert_eq!(run.sent().len(), 2, "{kind} {amount} {reduce_only}");
                assert_eq!(run.first_order(1)["r"], true, "{kind} {amount}");
            }
        }
    }
}

#[test]
fn another_coin_passes_and_does_not_take_the_waiting_order_with_it() {
    let eth = json!({"symbol":"ETH-PERP","type":"limit","side":"buy","amount":1,"price":90});
    for mut run in [Run::own(), Run::page()] {
        run.leverage(1, 5.);
        run.order(2, "buy", 80., false);
        run.send(place(3, eth.clone()));
        run.until(3000.);
        assert_eq!(run.sent(), ["leverage 5 cross", "order 90"]);
        let body: Value = serde_json::from_str(run.writes[1].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["action"]["orders"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn an_amend_of_an_opening_order_waits_too() {
    let mut run = Run::own();
    run.order(1, "buy", 90., false);
    run.answer(0, RESTING);
    run.until(3000.);
    run.leverage(2, 5.);
    run.send(Command::AmendOrder {
        command: 3,
        id: "31".into(),
        price: Some(85.),
        amount: None,
    });
    run.until(4000.);
    assert_eq!(run.sent(), ["order 90", "leverage 5 cross"]);
    run.until(24_000.);
    assert_eq!(run.outcome(3), Some(Outcome::NotSent));
}

/// An amend is judged by the order it leaves, a stop or target like any other.
#[test]
fn an_amend_of_a_stop_or_target_waits_unless_it_is_reduce_only() {
    for kind in ["stop_market", "take_profit_market"] {
        for reduce_only in [false, true] {
            let mut run = Run::own();
            run.send(place(1, trigger(kind, 1., reduce_only)));
            run.answer(0, RESTING);
            run.until(3000.);
            run.leverage(2, 5.);
            run.reads.clear();
            run.send(Command::AmendOrder {
                command: 3,
                id: "31".into(),
                price: Some(85.),
                amount: None,
            });
            run.until(4000.);
            assert_eq!(run.sent().len(), 2, "{kind}: {:?}", run.sent());
            // An amend that goes on first asks for the order it changes.
            let started = run
                .reads
                .iter()
                .any(|read| support::kind(read) == "orderStatus");
            assert_eq!(started, reduce_only, "{kind} {reduce_only}");
            if !reduce_only {
                run.until(24_000.);
                assert_eq!(run.outcome(3), Some(Outcome::NotSent), "{kind}");
                assert_eq!(run.sent().len(), 2, "{kind}");
            }
        }
    }
}

/// The caller's own time runs out, for the change and for the order that waits.
#[test]
fn a_caller_that_gives_up_first_leaves_nothing_to_go_out_later() {
    for mut run in [Run::own(), Run::page()] {
        let change = Command::SetLeverage {
            command: 1,
            symbol: "BTC-PERP".into(),
            leverage: 5.,
            side: None,
        };
        run.send_within(change, Some(5000));
        let order = json!({"symbol":"BTC-PERP","type":"limit","side":"buy","amount":1,"price":90});
        run.send_within(place(2, order), Some(3000));
        run.until(5100.);
        assert_eq!(run.outcome(2), Some(Outcome::NotSent));
        run.until(23_000.);
        assert_eq!(run.outcome(1), Some(Outcome::Unknown), "it was sent");
        run.answer(0, OK);
        run.until(60_000.);
        assert_eq!(run.sent(), ["leverage 5 cross"]);
        // The coin is free again.
        run.order(3, "buy", 90., false);
        assert_eq!(run.sent().last().unwrap(), "order 90");
    }
}

/// The engine ends the change itself on a 5xx, without asking the venue code.
#[test]
fn a_change_the_engine_retires_ends_the_order_that_waits() {
    for mut run in [Run::own(), Run::page()] {
        run.leverage(1, 5.);
        run.order(2, "buy", 90., false);
        run.answer_status(0, 503, "");
        run.until(3000.);
        assert_eq!(run.outcome(1), Some(Outcome::Unknown));
        assert_eq!(run.outcome(2), Some(Outcome::NotSent));
        run.order(3, "sell", 110., true);
        run.until(60_000.);
        assert_eq!(run.sent(), ["leverage 5 cross", "order 110"]);
    }
}

#[test]
fn a_close_sent_while_the_change_waits_goes_out_at_once() {
    for mut run in [Run::own(), Run::page()] {
        run.leverage(1, 5.);
        run.order(2, "sell", 110., true);
        run.until(2400.);
        assert_eq!(run.sent(), ["leverage 5 cross", "order 110"]);
    }
}

#[test]
fn an_unanswered_change_ends_unknown_and_is_not_sent_again() {
    for (page, mut run) in [(false, Run::own()), (true, Run::page())] {
        run.leverage(1, 5.);
        run.until(21_900.);
        assert!(run.result(1).is_none());
        run.until(22_100.);
        assert_eq!(run.outcome(1), Some(Outcome::Unknown), "page {page}");
        run.until(60_000.);
        assert_eq!(run.sent(), ["leverage 5 cross"], "nothing is sent again");
        run.order(2, "buy", 90., false);
        assert_eq!(run.sent().last().unwrap(), "order 90");
    }
}

#[test]
fn a_page_can_change_the_leverage_again_and_a_late_answer_does_not_touch_it() {
    let mut run = Run::page();
    run.leverage(1, 5.);
    run.until(22_100.);
    assert_eq!(run.outcome(1), Some(Outcome::Unknown));
    let before = run.setting();
    run.leverage(2, 7.);
    run.until(22_500.);
    assert_eq!(run.sent(), ["leverage 5 cross", "leverage 7 cross"]);
    // The old answer arrives now: it ends nothing and changes nothing.
    run.answer(0, OK);
    assert!(run.result(2).is_none());
    assert_eq!(run.setting(), before);
    run.answer(1, OK);
    assert!(run.result(2).unwrap().is_ok());
    assert_eq!(run.setting(), 7.);
    run.answer(0, OK);
    assert_eq!(run.setting(), 7.);
}

#[test]
fn a_second_change_waits_for_the_first_and_the_opening_order_for_both() {
    for mut run in [Run::own(), Run::page()] {
        run.leverage(1, 5.);
        run.leverage(2, 7.);
        run.order(3, "buy", 90., false);
        run.order(4, "sell", 110., true);
        run.until(3000.);
        assert_eq!(run.sent(), ["leverage 5 cross", "order 110"]);
        run.answer(0, OK);
        run.answer(1, RESTING);
        run.until(4000.);
        assert_eq!(run.sent()[2..], ["leverage 7 cross"]);
        run.answer(2, OK);
        run.until(5000.);
        assert_eq!(run.sent()[2..], ["leverage 7 cross", "order 90"]);
        assert_eq!(run.setting(), 7.);
    }
}

#[test]
fn a_page_does_not_send_an_unknown_margin_mode_with_a_leverage_change() {
    let mut run = Run::page();
    run.margin(1, true);
    run.until(22_100.);
    assert_eq!(run.outcome(1), Some(Outcome::Unknown));
    assert!(run.events.contains(&"settings.held"), "the source re-reads");
    // Leverage goes out together with the margin mode, which nobody knows, however long it takes.
    for (command, at) in [(2, 22_200.), (3, 90_000.)] {
        run.until(at);
        run.leverage(command, 7.);
        assert_eq!(run.outcome(command), Some(Outcome::NotSent));
    }
    // The page's own read says what is in force, and only that is sent on.
    let read = run.reads.pop().expect("the page reads the setting back");
    assert_eq!(kind(&read), "activeAssetData");
    reply(&mut run.e, &read, 200, ISOLATED);
    run.until(91_000.);
    run.leverage(4, 7.);
    run.until(92_000.);
    assert_eq!(run.sent(), ["leverage 10 isolated", "leverage 7 isolated"]);
}

#[test]
fn a_page_can_set_the_unknown_margin_mode_again_at_once() {
    let mut run = Run::page();
    run.margin(1, true);
    run.until(22_100.);
    run.margin(2, true);
    run.until(22_500.);
    assert_eq!(run.sent(), ["leverage 10 isolated", "leverage 10 isolated"]);
    run.answer(1, OK);
    run.leverage(3, 7.);
    run.until(23_000.);
    assert_eq!(run.sent().last().unwrap(), "leverage 7 isolated");
}

#[test]
fn a_refused_change_on_a_page_leaves_the_coin_free() {
    let mut run = Run::page();
    run.margin(1, true);
    run.answer(
        0,
        r#"{"status":"err","response":"Cannot switch leverage type with open position."}"#,
    );
    assert_eq!(run.outcome(1), Some(Outcome::Rejected));
    run.until(3000.);
    run.leverage(2, 7.);
    assert_eq!(run.sent(), ["leverage 10 isolated", "leverage 7 cross"]);
}

#[test]
fn an_answered_change_does_not_disturb_the_amend_that_passed_it() {
    let mut run = Run::page();
    run.leverage(1, 5.);
    run.send(Command::AmendOrder {
        command: 2,
        id: "9".into(),
        price: Some(85.),
        amount: None,
    });
    run.until(2500.);
    let read = run.reads.pop().expect("the amend sizes itself first");
    assert_eq!(kind(&read), "orderStatus");
    run.answer(0, OK);
    assert!(run.result(1).unwrap().is_ok());
    assert!(run.result(2).is_none());
    answer_order_status(&mut run.e, &read);
    run.until(2600.);
    let book = run.reads.pop().expect("then it reads the book");
    assert_eq!(kind(&book), "l2Book");
    reply(
        &mut run.e,
        &book,
        200,
        r#"{"coin":"BTC","time":2600,"levels":[[{"px":"99","sz":"1"}],[{"px":"101","sz":"1"}]]}"#,
    );
    run.until(3000.);
    assert_eq!(run.sent(), ["leverage 5 cross", "batchModify"]);
}
