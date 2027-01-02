//! The trader's own actions go ahead of a grid's waiting writes (`trading/trader_first.rs`).
mod support;

use safe_cex_engine::client_order_id::{self, GRID_MARKER, first_stop_id};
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

/// The same ID each time, given out as a grid's own are.
fn grid_id(n: u32) -> String {
    client_order_id::grid_id(0, n)
}

/// One account, long 2 BTC, whose every write is answered `answers` ms after it left. A write
/// numbered in `lost` never is.
struct Run {
    e: Engine<Hyperliquid>,
    now: f64,
    answers: f64,
    lost: Option<usize>,
    /// This write's one row is refused.
    refuse: Option<usize>,
    timers: Vec<(TimerId, f64)>,
    /// Reads of an order that is about to move, answered at the next step.
    reads: Vec<HttpRequest>,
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
            refuse: None,
            timers: vec![],
            reads: vec![],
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
                    if let Some((last, _)) = self.writes.last() {
                        assert!(self.now - last >= 334., "{} after {last}", self.now);
                    }
                    self.writes.push((self.now, r));
                    self.answered.push(false);
                }
                Action::Http(r)
                    if (r.body.as_deref())
                        .is_some_and(|b| b.contains("orderStatus") || b.contains("l2Book")) =>
                {
                    self.reads.push(r);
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
            while let Some(read) = self.reads.pop() {
                let asked: Value = serde_json::from_str(read.body.as_deref().unwrap()).unwrap();
                if asked["type"] == "l2Book" {
                    let depth = json!({"coin":asked["coin"],"time":self.now,
                        "levels":[[{"px":"99","sz":"1"}],[{"px":"101","sz":"1"}]]});
                    reply(&mut self.e, &read, 200, &depth.to_string());
                    self.collect();
                    continue;
                }
                if self.e.store().order(&asked["oid"].to_string()).is_none() {
                    continue;
                }
                answer_order_status(&mut self.e, &read);
                self.collect();
            }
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
        let cancels = action["cancels"].as_array();
        let statuses: Vec<Value> = if let Some(cancels) = cancels {
            vec![json!("success"); cancels.len()]
        } else {
            let rows = action.get("orders").unwrap_or(&action["modifies"]);
            (0..rows.as_array().unwrap().len())
                .map(|row| json!({"resting":{"oid":1000 * (write + 1) + row}}))
                .collect()
        };
        let statuses = if self.refuse == Some(write) {
            vec![json!({"error":"Order was never placed, already canceled, or filled. asset=0"})]
        } else {
            statuses
        };
        let kind = if kind == "batchModify" {
            json!("order")
        } else if cancels.is_some() {
            json!("cancel")
        } else {
            kind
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
    /// What the write says, with the order IDs of the orders a cancel names.
    fn says(&self, write: usize) -> String {
        let action = self.action(write);
        match action.get("cancels") {
            Some(_) => format!("{:?}", cancelled_oids(&action)),
            None => action.to_string(),
        }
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
        self.grid_stops_from(coin, 0, count);
    }
    fn grid_stops_from(&mut self, coin: &str, first: u32, count: u32) {
        for n in first..first + count {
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
            .find(|write| self.says(*write).contains(mark))
            .unwrap_or_else(|| panic!("{mark} never left"))
    }
    /// Runs on until a write with this mark has left.
    fn until(&mut self, mark: &str) {
        while !(0..self.writes.len()).any(|write| self.says(write).contains(mark)) {
            self.later(10.);
        }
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
        ("cancel", cancel(TRADER, "9", false), "[9]"),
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
    assert_eq!([run.trader("[9]"), run.trader("505")], [1, 2]);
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

/// A grid sends a second stop only on purpose, once the first has gone unanswered too long. It then
/// leaves at once, while the trader's own like stop still waits: that one could be a second copy.
#[test]
fn a_grids_second_stop_passes_its_first_without_an_answer() {
    let mut run = Run::new(100.);
    run.lost = Some(0);
    run.grid_stops_from("BTC", 0, 1);
    run.later(3_000.);
    run.place(TRADER, stop("BTC", 1.));
    run.grid_stops_from("BTC", 1, 1);
    run.later(1_100.);
    assert_eq!(run.writes.len(), 2);
    let second = run.action(1);
    assert_eq!(second["orders"].as_array().unwrap().len(), 1);
    assert_eq!(second["orders"][0]["c"], grid_id(1));
    let done: Vec<u32> = run.results.iter().map(|(command, _)| *command).collect();
    assert_eq!(done, [101], "only the second is answered");
}

/// Every cancel or closing order before it would leave the grid's fills without a stop for another
/// 334 ms. A market close protects more, and the trader's own action still goes first.
#[test]
fn a_grids_stop_goes_ahead_of_what_the_grid_only_tidies() {
    let limit = |n: u32| {
        json!({"symbol":"BTC-PERP","type":"limit","side":"sell","amount":0.1,"price":120 + n,
            "reduceOnly":true,"clientOrderId":grid_id(60 + n)})
    };
    let mut run = Run::new(100.);
    run.grid_cancels();
    run.place(160, limit(0));
    run.send(cancel(TRADER, "9", false));
    run.grid_stops("BTC", 1);
    run.later(20_000.);
    // The first cancel had left already.
    assert_eq!(run.trader("[9]"), 1);
    assert_eq!(run.trader(&grid_id(0)), 2);
    assert!(run.trader(&grid_id(60)) > 2);
    run.all_done();

    let mut run = Run::new(100.);
    run.grid_cancels();
    let mut close = stop("BTC", 0.5);
    close["type"] = json!("market");
    close["price"] = json!(100);
    close["triggerPrice"] = json!(null);
    close["clientOrderId"] = json!(grid_id(70));
    run.place(170, close);
    run.grid_stops("BTC", 1);
    run.later(20_000.);
    assert!(run.trader(&grid_id(70)) < run.trader(&grid_id(0)));
    run.all_done();
}

/// With four trades out and none answered nothing more may leave. So a grid stops at three, and
/// the trader's action takes the fourth place, in a coin nothing under way is about.
#[test]
fn a_grid_leaves_the_last_free_place_to_the_trader() {
    let mut run = Run::new(1e9);
    run.grid_stops("BTC", 1);
    for (n, kind) in ["take_profit_market", "market"].into_iter().enumerate() {
        let mut order = stop("BTC", 0.2);
        order["type"] = json!(kind);
        order["price"] = json!(if n == 0 { 130 } else { 100 });
        order["triggerPrice"] = json!(if n == 0 { json!(130) } else { json!(null) });
        order["clientOrderId"] = json!(grid_id(50 + n as u32));
        run.place(150 + n as u32, order);
    }
    // One more of the grid's that nothing but the last place holds back.
    let mut target = stop("ETH", 0.2);
    target["type"] = json!("take_profit_market");
    target["price"] = json!(130);
    target["triggerPrice"] = json!(130);
    target["clientOrderId"] = json!(grid_id(60));
    run.place(160, target);
    run.later(3_000.);
    assert_eq!(run.writes.len(), 3);
    run.send(Command::CancelOrders {
        command: TRADER,
        ids: vec!["8".into()],
    });
    run.later(1_000.);
    assert_eq!(run.writes.len(), 4);
    assert_eq!(run.trader("[8]"), 3);
}

/// The trader's action jumps in between, the grid's own writes keep their order, and every
/// command gets the answer to its own order.
#[test]
fn the_grids_own_order_holds_and_each_command_gets_its_own_answer() {
    for asked in [0., 50., 400., 1_000.] {
        let mut run = Run::new(100.);
        run.grid_stops("BTC", 50);
        run.grid_cancels();
        run.later(asked);
        let mut own = stop("ETH", 1.);
        own["clientOrderId"] = json!(format!("0x{:032x}", 7));
        run.place(TRADER, own);
        run.later(20_000.);
        run.all_done();
        let (mut stops, mut cancels) = (vec![], vec![]);
        for write in 0..run.writes.len() {
            let action = run.action(write);
            if action.get("cancels").is_some() {
                cancels.extend(cancelled_oids(&action));
            }
            for (row, order) in action["orders"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                let id = order["c"].as_str().unwrap();
                let n = u32::from_str_radix(&id[id.len() - 8..], 16).unwrap();
                let grid = id.starts_with(GRID_MARKER);
                let command = if grid { 100 + n } else { TRADER };
                stops.extend(grid.then_some(n));
                let answered = run.results.iter().find(|own| own.0 == command).unwrap();
                let expected = format!("[\"{}\"]", 1000 * (write + 1) + row);
                assert_eq!(answered.1.as_deref().ok(), Some(expected.as_str()));
            }
        }
        assert_eq!(stops, (0..50).collect::<Vec<_>>(), "asked after {asked} ms");
        assert_eq!(cancels, [500, 501, 502, 503, 504]);
    }
}

/// The trader cancels an order whose cancel by the grid still waits or is under way: one write,
/// next to leave, whose answer is for both.
#[test]
fn a_cancel_the_grid_already_sends_answers_the_trader_too() {
    for (asked, writes) in [(0_f64, 1), (50., 1), (2100., 0)] {
        let mut run = Run::new(100.);
        run.grid_stops("ETH", 1);
        run.grid_stops_from("BTC", 10, 3);
        run.send(cancel(200, "505", true));
        run.later(asked.min(50.));
        if asked > 50. {
            // Under way already, and not answered yet.
            run.until("505");
        }
        let before = run.writes.len();
        run.send(cancel(TRADER, "505", false));
        run.send(cancel(2, "505", false));
        run.later(20_000.);
        let named: Vec<_> = (0..run.writes.len())
            .filter(|write| run.says(*write).contains("505"))
            .collect();
        assert_eq!(named.len(), 1, "asked after {asked} ms");
        assert_eq!(named[0] + 1 - before, writes, "asked after {asked} ms");
        for command in [TRADER, 2, 200] {
            let own: Vec<_> = (run.results.iter())
                .filter(|own| own.0 == command)
                .collect();
            assert_eq!(own.len(), 1, "{command}");
            assert_eq!(own[0].1.as_deref().ok(), Some("[]"), "{command}");
        }
        run.all_done();
    }
}

/// The same for one order of several: the others get their own cancel.
#[test]
fn a_cancel_of_several_shares_only_the_running_one() {
    let mut run = Run::new(100.);
    run.send(cancel(200, "505", true));
    run.send(Command::CancelOrders {
        command: TRADER,
        ids: vec!["505".into(), "9".into()],
    });
    run.later(20_000.);
    assert_eq!(run.writes.len(), 2);
    assert_eq!([run.trader("505"), run.trader("[9]")], [0, 1]);
    assert_eq!(run.results.len(), 2);
    run.all_done();
}

/// A refusal is for both as well, and the same order can be cancelled again after it.
#[test]
fn a_refused_cancel_is_refused_for_the_trader_too() {
    let mut run = Run::new(100.);
    run.send(cancel(200, "505", true));
    run.send(cancel(TRADER, "505", false));
    run.refuse = Some(0);
    run.later(20_000.);
    let error = |run: &Run, command: u32| {
        let own = run.results.iter().find(|own| own.0 == command);
        own.unwrap().1.as_ref().unwrap_err().clone()
    };
    assert_eq!(error(&run, TRADER).message, error(&run, 200).message);
    assert_eq!(error(&run, TRADER).outcome, error(&run, 200).outcome);
    // Neither still holds the order, so a new cancel is not turned away.
    run.send(cancel(3, "505", false));
    run.later(20_000.);
    assert!(!error(&run, 3).message.contains("in flight"));
}

/// The trader's own second cancel gets the first one's answer too.
#[test]
fn the_traders_own_second_cancel_gets_the_first_ones_answer() {
    let mut run = Run::new(100.);
    run.send(cancel(TRADER, "9", false));
    run.send(cancel(2, "9", false));
    run.later(1_000.);
    assert_eq!(run.writes.len(), 1);
    assert_eq!(run.results.len(), 2);
    run.all_done();
}

/// Cancel all takes the grid's waiting cancels along: they go ahead of its other writes.
#[test]
fn a_cancel_all_hurries_the_cancels_the_grid_already_sends() {
    let mut run = Run::new(100.);
    run.grid_stops("ETH", 1);
    run.grid_stops_from("BTC", 10, 3);
    run.send(cancel(200, "505", true));
    run.later(50.);
    let before = run.writes.len();
    run.send(Command::CancelSymbolOrders {
        command: TRADER,
        symbol: "BTC-PERP".into(),
    });
    run.later(20_000.);
    let named: Vec<_> = (0..run.writes.len())
        .filter(|write| run.says(*write).contains("505"))
        .collect();
    assert_eq!(named, [before], "one write, the next to leave");
}

/// A script sends more than Hyperliquid's writes allow, for 20 s, in the grid's coin or another.
#[test]
fn a_script_holds_up_a_first_stop_for_a_second_at_most() {
    for coin in ["BTC", "ETH"] {
        for answers in [100., 250.] {
            let mut run = Run::new(answers);
            let mut asked = vec![];
            for tick in 0..100 {
                run.place(
                    1_000 + tick,
                    json!({"symbol":format!("{coin}-PERP"),"type":"limit","side":"buy",
                        "amount":1,"price":90,"timeInForce":if tick % 2 == 0 { "GoodTillCancel" } else { "PostOnly" }}),
                );
                if tick % 25 == 5 {
                    let id = first_stop_id(&grid_id(tick));
                    let mut order = stop("BTC", 0.2);
                    order["clientOrderId"] = json!(id);
                    run.place(100 + tick, order);
                    asked.push((run.now, id));
                    // A stop that replaces another one, or a cancel, has no such limit.
                    run.send(cancel(200 + tick, &format!("{}", 500 + tick / 25), true));
                }
                run.later(200.);
            }
            let ended = run.now;
            let trader =
                |run: &Run, write: usize| !run.action(write).to_string().contains("74736764");
            for (at, id) in &asked {
                let write = run.trader(id);
                let waited = run.writes[write].0 - at;
                let case = format!("{coin}, answers {answers} ms: {waited}");
                assert!(waited <= 1_000. + 2. * GAP + answers, "{case}");
                assert!(trader(&run, write + 1), "the trader is next: {case}");
            }
            // Everything else of the grid's still waits for the script to stop.
            assert!((0..run.writes.len()).all(|write| {
                run.writes[write].0 >= ended || run.action(write).get("cancels").is_none()
            }));
        }
    }
}

/// A chase that moves its order again as soon as the last move is answered, for 20 s.
#[test]
fn a_chase_holds_up_a_first_stop_for_a_second_at_most() {
    for (coin, first, above) in [("BTC", "9", 110.), ("ETH", "8", 210.)] {
        for answers in [20., 100., 400.] {
            let mut run = Run::new(answers);
            let mut order = first.to_owned();
            let (mut asked, mut moves, mut moving) = (vec![], 0, None);
            for tick in 0..2_000 {
                let done = moving.is_none_or(|command| run.results.iter().any(|r| r.0 == command));
                if done {
                    if let Some(command) = moving {
                        let (_, result) = run.results.iter().find(|r| r.0 == command).unwrap();
                        let result = (result.as_ref()).unwrap_or_else(|error| {
                            panic!(
                                "{coin}, answers {answers} ms, move {moves}: {}",
                                error.message
                            )
                        });
                        let ids: Vec<String> = serde_json::from_str(result).unwrap();
                        order = ids[0].clone();
                    }
                    moves += 1;
                    run.send(Command::AmendOrder {
                        command: 1_000 + moves,
                        id: order.clone(),
                        price: Some(above + f64::from(moves % 5 + 1)),
                        amount: None,
                    });
                    moving = Some(1_000 + moves);
                }
                if tick % 500 == 50 {
                    let id = first_stop_id(&grid_id(tick));
                    let mut order = stop("BTC", 0.2);
                    order["clientOrderId"] = json!(id);
                    run.place(100 + tick, order);
                    asked.push((run.now, id));
                }
                run.later(10.);
            }
            assert!(moves > 20, "{coin}, answers {answers} ms: {moves} moves");
            for (at, id) in &asked {
                let waited = run.writes[run.trader(id)].0 - at;
                let case = format!("{coin}, answers {answers} ms: {waited}");
                assert!(waited <= 1_000. + 2. * GAP + answers, "{case}");
            }
        }
    }
}

/// The first eight digits alone prove nothing: anyone can send them. Such a stop waits behind the
/// trader's own like order without an answer, as every other does (lead, 2026-12-30).
#[test]
fn an_id_that_only_looks_like_a_grids_gets_no_grid_rights() {
    let mut run = Run::new(100.);
    run.lost = Some(0);
    run.grid_stops_from("BTC", 0, 1);
    run.later(3_000.);
    let mut copied = stop("BTC", 1.);
    copied["clientOrderId"] = json!(format!("{GRID_MARKER}f00000000000000000badc0de"));
    run.place(TRADER, copied);
    run.later(1_100.);
    assert_eq!(
        run.writes.len(),
        1,
        "it could be a second copy of the first"
    );
}
