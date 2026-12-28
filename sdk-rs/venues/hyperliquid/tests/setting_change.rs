//! A leverage or margin change without an answer: it ends as unknown, it is never sent
//! again by itself, and no order waits behind it.
mod support;

use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Notice, Outcome, Response, TimerId, VenueError,
};
use safe_cex_venue_hyperliquid::{Hyperliquid, Options};
use serde_json::{Value, json};
use support::*;

const ACCOUNT: &str = "0x14791697260e4c9a71f18484c9f997b308e59325";
const OK: &str = r#"{"status":"ok","response":{"type":"default"}}"#;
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
            r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"B","limitPx":"90","origSz":"1","sz":"1","reduceOnly":false,"orderType":"Limit","tif":"Alo"},"status":"open"}]}"#,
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
        self.e.handle(self.now, Event::Command(command));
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
        let order = json!({"symbol":"BTC-PERP","type":"limit","side":side,"amount":1,
            "price":price,"reduceOnly":reduce_only});
        self.send(Command::PlaceOrders {
            command,
            orders: vec![serde_json::from_value(order).expect("fixture order")],
        });
    }
    fn answer(&mut self, write: usize, body: &str) {
        let request = self.writes[write].id;
        self.e.handle(
            self.now,
            Event::HttpResponse {
                request,
                response: Response {
                    status: 200,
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

#[test]
fn no_order_waits_for_an_unanswered_leverage_change() {
    for mut run in [Run::own(), Run::page()] {
        run.leverage(1, 5.);
        run.order(2, "buy", 90., false);
        run.order(3, "sell", 110., true);
        run.until(3000.);
        assert_eq!(run.sent(), ["leverage 5 cross", "order 90"]);
        assert!(run.result(1).is_none(), "the change still waits");
        // The queue itself is unchanged: each order waits for the one before it.
        run.answer(1, RESTING);
        run.until(4000.);
        assert_eq!(run.sent(), ["leverage 5 cross", "order 90", "order 110"]);
        run.answer(2, RESTING);
        assert!(run.result(2).unwrap().is_ok() && run.result(3).unwrap().is_ok());
        // An answer in time still ends the change as before.
        run.answer(0, OK);
        assert!(run.result(1).unwrap().is_ok());
        assert_eq!(run.setting(), 5.);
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
fn a_second_change_waits_for_the_first_but_holds_no_order() {
    for mut run in [Run::own(), Run::page()] {
        run.leverage(1, 5.);
        run.leverage(2, 7.);
        run.order(3, "sell", 110., true);
        run.until(3000.);
        assert_eq!(run.sent(), ["leverage 5 cross", "order 110"]);
        run.answer(0, OK);
        run.answer(1, RESTING);
        run.until(4000.);
        assert_eq!(
            run.sent(),
            ["leverage 5 cross", "order 110", "leverage 7 cross"]
        );
        run.answer(2, OK);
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
    // Leverage goes out together with the margin mode, which nobody knows yet.
    run.leverage(2, 7.);
    assert_eq!(run.outcome(2), Some(Outcome::NotSent));
    // Setting the mode itself again replaces the unknown value.
    run.margin(3, true);
    run.until(22_500.);
    assert_eq!(run.sent(), ["leverage 10 isolated", "leverage 10 isolated"]);
    // The source may report no change at all, so the wait ends by itself.
    run.until(80_000.);
    run.leverage(4, 7.);
    run.until(81_000.);
    assert_eq!(run.sent().last().unwrap(), "leverage 7 cross");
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
