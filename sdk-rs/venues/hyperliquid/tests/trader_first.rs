//! The trader's own actions go ahead of a grid's waiting writes (`trading/trader_first.rs`).
mod support;

use safe_cex_engine::client_order_id::GRID_MARKER;
use safe_cex_engine::model::CancelOrderRef;
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Notice, Response, SocketId, TimerId, VenueError,
};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use support::*;

/// Hyperliquid's writes leave this far apart, give or take a timer.
const GAP: f64 = 340.;
const TRADER: u32 = 1;

fn grid_id(n: u32) -> String {
    format!("{GRID_MARKER}{n:024x}")
}

/// One account, long 2 BTC, whose every write is answered `answers` ms after it left. A write
/// numbered in `lost` never is.
struct Run {
    e: Engine<Hyperliquid>,
    now: f64,
    answers: f64,
    lost: Option<usize>,
    timers: Vec<(TimerId, f64)>,
    writes: Vec<(f64, HttpRequest)>,
    answered: Vec<bool>,
    results: Vec<(u32, Result<String, VenueError>)>,
}
impl Run {
    fn new(answers: f64) -> Self {
        let (e, socket) = ready("disabled");
        let mut run = Self {
            e,
            now: 2000.,
            answers,
            lost: None,
            timers: vec![],
            writes: vec![],
            answered: vec![],
            results: vec![],
        };
        run.show(socket, "BTC", 9, None);
        run.show(socket, "ETH", 8, None);
        // Orders of the grid's own: it cancels all but the last later.
        for n in 0..6 {
            run.show(socket, "BTC", 500 + n, Some(grid_id(900 + n as u32)));
        }
        run
    }
    /// An order that only reduces: cancelling one that opens first reads what it has filled.
    fn show(&mut self, socket: SocketId, coin: &str, oid: u64, cloid: Option<String>) {
        let row = json!({"coin":coin,"oid":oid,"side":"A","limitPx":"110","origSz":"1","sz":"1",
            "reduceOnly":true,"orderType":"Limit","tif":"Alo","cloid":cloid});
        let frame = json!({"channel":"orderUpdates","data":[{"order":row,"status":"open"}]});
        message(&mut self.e, socket, self.now, &frame.to_string());
        self.collect();
    }
    fn collect(&mut self) {
        for action in prepared_now(&mut self.e) {
            match action {
                Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => self.timers.retain(|(id, _)| *id != timer),
                Action::Http(r) if r.url.ends_with("/exchange") => {
                    self.writes.push((self.now, r));
                    self.answered.push(false);
                }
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
    /// Timers and answers in the order they are due.
    fn later(&mut self, ms: f64) {
        let until = self.now + ms;
        self.collect();
        loop {
            let timer = (self.timers.iter().map(|(_, at)| *at)).fold(f64::MAX, f64::min);
            let write = (0..self.writes.len())
                .find(|write| !self.answered[*write] && self.lost != Some(*write));
            let answer = write.map_or(f64::MAX, |write| self.writes[write].0 + self.answers);
            if timer.min(answer) > until {
                break;
            }
            self.now = self.now.max(timer.min(answer));
            if answer <= timer {
                self.answer(write.unwrap());
            } else {
                let index = self.timers.iter().position(|(_, at)| *at == timer);
                let (timer, _) = self.timers.remove(index.unwrap());
                self.e.handle(self.now, Event::TimerFired { timer });
            }
            self.collect();
        }
        self.now = until;
    }
    fn answer(&mut self, write: usize) {
        self.answered[write] = true;
        let action = self.action(write);
        let kind = action["type"].clone();
        let statuses: Vec<Value> = if kind == "cancel" {
            vec![json!("success"); action["cancels"].as_array().unwrap().len()]
        } else {
            (0..action["orders"].as_array().unwrap().len())
                .map(|row| json!({"resting":{"oid":1000 * (write + 1) + row}}))
                .collect()
        };
        let body = json!({"status":"ok","response":{"type":kind,"data":{"statuses":statuses}}});
        let response = Response {
            status: 200,
            headers: "",
            body: &body.to_string(),
        };
        let request = self.writes[write].1.id;
        self.e
            .handle(self.now, Event::HttpResponse { request, response });
    }
    fn action(&self, write: usize) -> Value {
        let body: Value =
            serde_json::from_str(self.writes[write].1.body.as_deref().unwrap()).unwrap();
        body["action"].clone()
    }
    fn send(&mut self, command: Command) {
        self.e.handle_command(self.now, command, None).unwrap();
        self.collect();
    }
    fn place(&mut self, command: u32, order: Value) {
        self.send(Command::PlaceOrders {
            command,
            orders: vec![serde_json::from_value(order).expect("fixture order")],
        });
    }
    /// The grid's own stops, one command each.
    fn grid_stops(&mut self, coin: &str, count: u32) {
        for n in 0..count {
            let mut order = stop(coin, 0.2);
            order["clientOrderId"] = json!(grid_id(n));
            self.place(100 + n, order);
        }
    }
    /// The grid's own cancels, one command each: like ones of one coin leave one by one.
    fn grid_cancels(&mut self) {
        for n in 0..5 {
            self.send(cancel(200 + n, &format!("{}", 500 + n), true));
        }
    }
    /// The write that carries the trader's action, found by what only it says.
    fn trader(&self, mark: &str) -> usize {
        (0..self.writes.len())
            .find(|write| self.action(*write).to_string().contains(mark))
            .unwrap_or_else(|| panic!("{mark} never left"))
    }
    fn all_done(&self) {
        assert!(self.results.iter().all(|(_, result)| result.is_ok()));
    }
}
fn stop(coin: &str, amount: f64) -> Value {
    json!({"symbol":format!("{coin}-PERP"),"type":"stop_market","side":"sell","amount":amount,
        "price":80,"triggerPrice":80,"reduceOnly":true})
}
fn cancel(command: u32, id: &str, own_orders: bool) -> Command {
    Command::CancelOrdersWithSymbols {
        command,
        orders: vec![CancelOrderRef {
            id: id.into(),
            symbol: "BTC-PERP".into(),
        }],
        own_orders,
    }
}
/// The trader's actions, each with what its write alone says.
fn actions() -> Vec<(&'static str, Command, &'static str)> {
    let place = |order: Value| Command::PlaceOrders {
        command: TRADER,
        orders: vec![serde_json::from_value(order).expect("fixture order")],
    };
    let mut own_stop = stop("BTC", 1.);
    own_stop["price"] = json!(71);
    own_stop["triggerPrice"] = json!(71);
    vec![
        (
            "close",
            place(
                json!({"symbol":"BTC-PERP","type":"market","side":"sell","amount":1,
                "price":100,"reduceOnly":true}),
            ),
            "\"Ioc\"",
        ),
        ("cancel", cancel(TRADER, "9", false), "\"o\":9}"),
        // The grid's own order, but the trader's own wish.
        ("cancel a grid order", cancel(TRADER, "505", false), "505"),
        ("stop", place(own_stop), "\"71\""),
        (
            "entry",
            place(json!({"symbol":"ETH-PERP","type":"limit","side":"buy","amount":1,"price":94.3})),
            "\"94.3\"",
        ),
        (
            "entry in the same coin",
            place(json!({"symbol":"BTC-PERP","type":"limit","side":"buy","amount":1,"price":94.3})),
            "\"94.3\"",
        ),
    ]
}

/// Whenever it is asked for, it takes the next write that may leave. What cannot pass a write
/// under way in its coin also waits for that answer, but never for a second one of the grid's.
#[test]
fn the_traders_action_takes_the_next_write() {
    for answers in [100., 250., 700.] {
        for asked in [0., 50., 150., 333., 400., 1000., 1200.] {
            for (name, command, mark) in actions() {
                let mut run = Run::new(answers);
                run.grid_stops("BTC", 50);
                run.grid_cancels();
                run.later(asked);
                let (at, before) = (run.now, run.writes.len());
                run.send(command);
                run.later(20_000.);
                let write = run.trader(mark);
                let case = format!("{name} after {asked} ms, answers {answers} ms");
                let waited = run.writes[write].0 - at;
                assert_eq!(write, before, "{case}");
                assert!(waited <= f64::max(GAP, answers + 1.), "{case}: {waited}");
                run.all_done();
            }
        }
    }
}

/// The trader's actions keep the order they were asked in, all ahead of the grid's.
#[test]
fn the_traders_own_actions_keep_their_order() {
    let mut run = Run::new(100.);
    run.grid_stops("BTC", 50);
    run.grid_cancels();
    run.send(cancel(1, "9", false));
    run.later(50.);
    run.send(cancel(2, "505", false));
    run.later(20_000.);
    assert_eq!([run.trader("\"o\":9}"), run.trader("505")], [1, 2]);
    run.all_done();
}

/// A grid's stop holds back only while an answer can be expected: a lost one leaves the
/// trader's opening order waiting, as before, but never a grid's stop.
#[test]
fn a_lost_answer_does_not_hold_up_a_grids_stops() {
    let mut run = Run::new(100.);
    run.lost = Some(0);
    run.place(
        50,
        json!({"symbol":"ETH-PERP","type":"limit","side":"buy","amount":1,"price":94}),
    );
    run.place(
        TRADER,
        json!({"symbol":"ETH-PERP","type":"limit","side":"buy","amount":1,"price":95}),
    );
    run.grid_stops("BTC", 3);
    run.later(900.);
    assert_eq!(
        run.writes.len(),
        1,
        "the trader's order may still get its turn"
    );
    run.later(200.);
    assert_eq!(run.action(1)["orders"].as_array().unwrap().len(), 3);
    assert_eq!(run.writes[1].0, 3000.);
}

/// With four trades out and none answered nothing more may leave, so a grid stops at three.
#[test]
fn a_grid_leaves_the_last_free_place_to_the_trader() {
    let mut run = Run::new(1e9);
    run.place(
        50,
        json!({"symbol":"ETH-PERP","type":"limit","side":"buy","amount":1,"price":94}),
    );
    run.grid_stops("BTC", 1);
    for (n, kind) in ["take_profit_market", "market"].into_iter().enumerate() {
        let mut order = stop("BTC", 0.2);
        order["type"] = json!(kind);
        order["price"] = json!(if n == 0 { 130 } else { 100 });
        order["triggerPrice"] = json!(if n == 0 { json!(130) } else { json!(null) });
        order["clientOrderId"] = json!(grid_id(50 + n as u32));
        run.place(150 + n as u32, order);
    }
    run.later(3_000.);
    assert_eq!(run.writes.len(), 3);
    run.send(cancel(TRADER, "9", false));
    run.later(1_000.);
    assert_eq!(
        run.writes.len(),
        3,
        "a cancel waits for the writes under way in its coin"
    );
}
