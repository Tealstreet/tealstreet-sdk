//! The part of a waiting order that has filled gets a stop of its own, also before the rest is cancelled (TEAL-1431).
//! A small ApeX answers every call from the orders and the position it holds.
use super::*;
use safe_cex_engine::error::CANCEL_HELD;
use safe_cex_engine::{Outcome, VenueError};

#[derive(Clone, Debug)]
struct Row {
    id: String,
    client: String,
    kind: &'static str,
    side: &'static str,
    size: f64,
    filled: f64,
    status: &'static str,
    trigger: f64,
    source: String,
}
impl Row {
    fn stop(id: &str, client: &str, size: f64, trigger: f64) -> Self {
        Self {
            id: id.into(),
            client: client.into(),
            kind: "STOP_MARKET",
            side: "SELL",
            size,
            filled: 0.0,
            status: "UNTRIGGERED",
            trigger,
            source: "INDEX".into(),
        }
    }
    fn json(&self) -> serde_json::Value {
        let mut row = serde_json::json!({"id":self.id,"clientOrderId":self.client,"symbol":"BTC-USDT",
            "side":self.side,"type":self.kind,"status":self.status,"size":num_text(self.size),"price":"60000",
            "cumSuccessFillSize":num_text(self.filled),"createdAt":NOW,"updatedAt":NOW});
        if self.kind == "LIMIT" {
            row["openSlParams"] = serde_json::json!({"clientOrderId":"own-sl","triggerPrice":"50000","triggerPriceType":"INDEX"});
            row["openTpParams"] = serde_json::json!({"clientOrderId":"own-tp","triggerPrice":"65000","triggerPriceType":"MARKET"});
        } else {
            row["triggerPrice"] = num_text(self.trigger).into();
            row["triggerPriceType"] = self.source.clone().into();
            row["reduceOnly"] = true.into();
        }
        row
    }
    fn rests(&self) -> bool {
        matches!(self.status, "OPEN" | "PENDING" | "UNTRIGGERED")
    }
}
/// What ApeX does with one call instead of carrying it out.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    Refuse,
    /// It is carried out, but its answer never arrives.
    Lose,
    /// It never answers, and nothing was carried out.
    Drop,
}
struct Apex {
    e: TestEngine,
    socket: SocketId,
    rows: Vec<Row>,
    /// The long position `/v3/account` shows.
    held: f64,
    /// Writes in the order they were sent: `place 6@50000`, `cancel parent`.
    writes: Vec<String>,
    told: Vec<String>,
    ended: Option<Result<String, VenueError>>,
    faults: Vec<(&'static str, Fault)>,
    /// How many position reads still miss the last fill.
    lag: u32,
    /// The side the entry opens.
    opens: &'static str,
    /// What the entry has filled once its cancel arrives.
    fills_at_cancel: Option<f64>,
    /// The state a new stop takes.
    new_stop: &'static str,
    timers: Vec<(safe_cex_engine::TimerId, f64)>,
    /// The trader sends this while the first call of the command is out.
    also: Option<Command>,
    command: safe_cex_engine::CommandId,
    /// What `/v3/ticker` says, and how often it was asked.
    price: &'static str,
    price_reads: u32,
}
impl Apex {
    /// A buy of 10 at 60000 with a stop at 50000 and a take profit at 65000, `filled` of it filled.
    fn with(filled: f64) -> Self {
        let (mut e, socket) = ready_with_socket();
        parent_update(&mut e, socket, NOW + 5.0, filled, "OPEN", true);
        e.store_mut().set_positions(vec![holds(filled)]);
        e.drain_actions().for_each(drop);
        let entry = Row {
            kind: "LIMIT",
            side: "BUY",
            filled,
            status: "OPEN",
            ..Row::stop("parent", "apexomni-1-1-1", 10.0, 0.0)
        };
        Self {
            e,
            socket,
            rows: vec![entry],
            held: filled,
            writes: vec![],
            told: vec![],
            ended: None,
            faults: vec![],
            lag: 0,
            opens: "LONG",
            fills_at_cancel: None,
            new_stop: "UNTRIGGERED",
            timers: vec![],
            also: None,
            command: 500,
            price: "60000",
            price_reads: 0,
        }
    }
    fn row(&mut self, id: &str) -> &mut Row {
        self.rows.iter_mut().find(|row| row.id == id).unwrap()
    }
    /// The stream tells the order's state, and the position follows.
    fn stream(&mut self, filled: f64, status: &'static str) {
        let (at, socket) = (self.e.now + 1.0, self.socket);
        let row = self.row("parent");
        (row.filled, row.status) = (filled, status);
        parent_update(&mut self.e, socket, at, filled, status, false);
        self.held = filled;
        self.e.store_mut().set_positions(vec![holds(filled)]);
        self.e.drain_actions().for_each(drop);
    }
    fn fault(&mut self, path: &str) -> Option<Fault> {
        let at = self
            .faults
            .iter()
            .position(|(what, _)| path.contains(what))?;
        Some(self.faults.remove(at).1)
    }
    fn list(rows: impl Iterator<Item = serde_json::Value>) -> String {
        serde_json::json!({"data": rows.collect::<Vec<_>>()}).to_string()
    }
    fn answer(&mut self, request: &HttpRequest) -> Option<String> {
        let url = request.url.clone();
        let write = request.body.is_some();
        let fault = self.fault(if write && url.ends_with("/v3/order") {
            "place"
        } else {
            &url
        });
        if write {
            let fields = form(request);
            let what = match fields.get("type").map(String::as_str) {
                Some("STOP_MARKET") => {
                    format!("place {}@{}", fields["size"], fields["triggerPrice"])
                }
                Some("MARKET") => format!("close {}", fields["size"]),
                Some("LIMIT") => format!("order {}@{}", fields["size"], fields["price"]),
                Some(_) => format!("profit {}@{}", fields["size"], fields["triggerPrice"]),
                None if url.ends_with("/v3/delete-open-orders") => "cancel all".into(),
                None => format!("cancel {}", fields["id"]),
            };
            self.writes.push(what);
        }
        match fault {
            Some(Fault::Refuse) => return Some(REFUSED.into()),
            Some(Fault::Drop) => return None,
            _ => {}
        }
        let query = url.rsplit_once('=').map_or("", |(_, id)| id).to_owned();
        let one = |row: Option<&Row>| {
            let row = row.map_or_else(|| serde_json::json!({"id":""}), Row::json);
            serde_json::json!({ "data": row }).to_string()
        };
        let body = if write && url.ends_with("/v3/order") {
            let fields = form(request);
            let id = format!("stop-{}", self.rows.len());
            let number = |name: &str| fields.get(name).map_or(0.0, |text| text.parse().unwrap());
            let (size, trigger) = (number("size"), number("triggerPrice"));
            let mut row = Row::stop(&id, &fields["clientOrderId"], size, trigger);
            if fields["type"] == "MARKET" {
                (row.kind, row.status, row.filled) = ("MARKET", "FILLED", size);
            } else if fields["type"] == "LIMIT" {
                (row.kind, row.side, row.status) = ("LIMIT", "BUY", "OPEN");
            } else {
                let closes = if self.opens == "LONG" { "SELL" } else { "BUY" };
                assert_eq!((&*fields["side"], &*fields["reduceOnly"]), (closes, "true"));
                row.side = closes;
                row.source.clone_from(&fields["triggerPriceType"]);
                match &*fields["type"] {
                    "STOP_MARKET" => row.status = self.new_stop,
                    _ => row.kind = "TAKE_PROFIT_MARKET",
                }
            }
            self.rows.push(row);
            serde_json::json!({"data":{"id":id}}).to_string()
        } else if url.ends_with("/v3/delete-open-orders") {
            for row in self.rows.iter_mut().filter(|row| row.rests()) {
                row.status = "CANCELED";
            }
            r#"{"timeCost":6476}"#.into()
        } else if write {
            let id = form(request)["id"].clone();
            let filled = self.fills_at_cancel.take_if(|_| id == "parent");
            let Some(row) = self.rows.iter_mut().find(|row| row.id == id) else {
                return Some(REAL_CANCEL.into());
            };
            row.filled = filled.unwrap_or(row.filled);
            row.status = if row.filled >= row.size {
                "FILLED"
            } else {
                "CANCELED"
            };
            if row.status == "FILLED" {
                self.rows.push(Row::stop("own", "own-sl", 10.0, 50000.0));
            }
            if id == "parent" {
                self.held = self.held.max(filled.unwrap_or(0.0));
            }
            REAL_CANCEL.into()
        } else if url.contains("/v3/account") {
            let held = if self.lag > 0 { 0.0 } else { self.held };
            self.lag = self.lag.saturating_sub(1);
            holding(self.opens, held)
        } else if url.contains("/v3/ticker") {
            assert!(url.ends_with("symbol=BTCUSDT"), "{url}");
            self.price_reads += 1;
            serde_json::json!({"data":[{"symbol":"BTCUSDT","markPrice":self.price,"lastPrice":""}]})
                .to_string()
        } else if url.contains("/v3/open-orders") {
            // ApeX never lists the stop it makes of a whole fill here.
            Self::list(
                self.rows
                    .iter()
                    .filter(|row| row.rests() && row.client != "own-sl")
                    .map(Row::json),
            )
        } else if url.contains("/v3/history-orders") {
            let over = self.rows.iter().filter(|row| !row.rests()).map(Row::json);
            serde_json::json!({"data":{"orders":over.collect::<Vec<_>>(),"totalSize":1}})
                .to_string()
        } else if url.contains("/v3/order-by-client-order-id") {
            one(self.rows.iter().find(|row| row.client == query))
        } else {
            one(self.rows.iter().find(|row| row.id == query))
        };
        (fault != Some(Fault::Lose)).then_some(body)
    }
    /// Carries the command out, through every answer and pause.
    fn send(&mut self, command: Command) -> Result<String, VenueError> {
        self.writes.clear();
        self.told.clear();
        self.ended = None;
        let id = self.command;
        self.e.handle(self.e.now + 1000.0, Event::Command(command));
        for _ in 0..400 {
            let mut calls = vec![];
            for action in actions(&mut self.e) {
                match action {
                    Action::Http(request) => calls.push(request),
                    Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                    Action::ClearTimer { timer } => self.timers.retain(|(id, _)| *id != timer),
                    Action::Notice(Notice::CommandDone { command, result }) if command == id => {
                        self.ended = Some(Ok(result));
                    }
                    Action::Notice(Notice::CommandFailed { command, error }) if command == id => {
                        self.ended = Some(Err(error));
                    }
                    Action::Notice(Notice::Event(event))
                        if event.code == "order.partially_filled" =>
                    {
                        self.told.push(event.message);
                    }
                    _ => {}
                }
            }
            let at = self.e.now;
            if let Some(ended) = self.ended.take() {
                // What waited behind it goes out now.
                for call in calls {
                    self.answer(&call);
                }
                return ended;
            }
            if let Some(call) = (!calls.is_empty()).then(|| calls.remove(0)) {
                for call in std::iter::once(call).chain(calls) {
                    match self.answer(&call) {
                        Some(body) => response(&mut self.e, &call, at, &body),
                        None => self.e.handle(
                            at + 5000.0,
                            Event::HttpFailed {
                                request: call.id,
                                error: "lost",
                            },
                        ),
                    }
                }
                if let Some(also) = self.also.take() {
                    self.e.handle(self.e.now, Event::Command(also));
                }
                continue;
            }
            self.timers.sort_by(|a, b| b.1.total_cmp(&a.1));
            let (timer, due) = self.timers.pop().expect("the command goes on");
            self.e.handle(due.max(at), Event::TimerFired { timer });
        }
        panic!("the command never ended: {:?}", self.writes);
    }
    fn keep(&mut self) -> Result<String, VenueError> {
        self.command += 1;
        self.send(Command::CoverFilledPart {
            command: self.command,
            id: "parent".into(),
        })
    }
    /// The trader's answer to a cancel that was held.
    fn cancel_anyway(&mut self) -> Result<String, VenueError> {
        self.command += 1;
        self.send(Command::CancelOrdersWithoutStop {
            command: self.command,
            ids: vec!["parent".into()],
        })
    }
    fn cancel(&mut self, id: &str) -> Result<String, VenueError> {
        self.command += 1;
        self.send(Command::CancelOrders {
            command: self.command,
            ids: vec![id.into()],
        })
    }
}

#[test]
fn the_filled_part_of_a_waiting_order_gets_one_stop_and_new_fills_only_theirs() {
    let mut apex = Apex::with(4.0);
    apex.keep().unwrap();
    assert_eq!(apex.writes, ["place 4@50000"]);
    assert_eq!(apex.row("stop-1").source, "INDEX");
    // Asked again, nothing is missing.
    apex.keep().unwrap();
    assert!(apex.writes.is_empty(), "{:?}", apex.writes);
    apex.stream(6.0, "OPEN");
    apex.keep().unwrap();
    assert_eq!(apex.writes, ["place 2@50000"]);
    assert_eq!(apex.row("parent").status, "OPEN", "the order keeps waiting");
}

#[test]
fn a_cancel_gives_the_filled_part_its_stop_first() {
    let mut apex = Apex::with(4.0);
    apex.cancel("parent").unwrap();
    assert_eq!(apex.writes, ["place 4@50000", "cancel parent"]);
    assert!(
        apex.told
            .iter()
            .any(|text| text.contains("A separate stop at 50000 covers the filled part")),
        "{:?}",
        apex.told
    );
    // One that already has its stop is cancelled at once.
    let mut apex = Apex::with(4.0);
    apex.keep().unwrap();
    apex.cancel("parent").unwrap();
    assert_eq!(apex.writes, ["cancel parent"]);
    // An order of which nothing filled needs none.
    let mut apex = Apex::with(0.0);
    apex.cancel("parent").unwrap();
    assert_eq!(apex.writes, ["cancel parent"]);
}

#[test]
fn a_stop_the_trader_took_back_is_not_put_back() {
    let mut apex = Apex::with(4.0);
    apex.keep().unwrap();
    apex.row("stop-1").status = "CANCELED";
    apex.keep().unwrap();
    assert!(apex.writes.is_empty(), "{:?}", apex.writes);
    // A further fill gets its own, and nothing for the part the trader left open.
    apex.stream(6.0, "OPEN");
    apex.keep().unwrap();
    assert_eq!(apex.writes, ["place 2@50000"]);
}

#[test]
fn a_stop_that_fired_without_closing_its_part_is_placed_once_more() {
    let mut apex = Apex::with(4.0);
    apex.keep().unwrap();
    apex.row("stop-1").status = "EXPIRED";
    apex.keep().unwrap();
    assert_eq!(apex.writes, ["place 4@50000"]);
    apex.row("stop-2").status = "EXPIRED";
    let _ = apex.keep();
    assert!(apex.writes.is_empty(), "{:?}", apex.writes);
}

/// A separate stop at 50000 that fired against the rest of its own order, `age` after the last price.
fn fired(stored: f64, age: f64, now: &'static str) -> Apex {
    let mut apex = Apex::with(4.0);
    apex.keep().unwrap();
    apex.row("stop-1").status = "EXPIRED";
    let store = apex.e.store_mut();
    store.update_ticker("BTCUSDT", |t| (t.mark, t.last) = (stored, stored));
    store.observe_ticker_fields("BTCUSDT", (1 << 2) | (1 << 3));
    (apex.price, apex.price_reads) = (now, 0);
    apex.e.now += age;
    apex
}

#[test]
fn a_fired_stop_is_placed_again_by_a_price_just_read_never_by_an_old_one() {
    for (stored, now, placed) in [(49000.0, "51000", true), (51000.0, "49000", false)] {
        let mut apex = fired(stored, 10_000.0, now);
        apex.keep().unwrap();
        assert_eq!(apex.price_reads, 1);
        assert_eq!(apex.writes.len(), usize::from(placed), "{:?}", apex.writes);
        let told = apex.told.join(" ");
        assert_eq!(
            told.contains("still open without a stop"),
            !placed,
            "{told}"
        );
    }
    let mut apex = fired(51000.0, 1_000.0, "49000");
    apex.keep().unwrap();
    assert_eq!(
        (apex.price_reads, apex.writes.len()),
        (0, 1),
        "seen just now"
    );
}

#[test]
fn without_a_price_a_fired_stop_is_not_placed_again_and_that_is_told() {
    let mut apex = fired(51000.0, 10_000.0, "");
    apex.keep().unwrap();
    assert_eq!((apex.price_reads, apex.writes.len()), (3, 0));
    let told = apex.told.join(" ");
    assert!(told.contains("still open without a stop"), "{told}");
    let mut apex = fired(51000.0, 10_000.0, "51000");
    apex.faults.push(("/v3/ticker", Fault::Drop));
    apex.keep().unwrap();
    assert_eq!(apex.writes, ["place 4@50000"], "the next try answers");
}

#[test]
fn a_refused_stop_is_told_and_the_order_keeps_waiting() {
    let mut apex = Apex::with(4.0);
    apex.faults.push(("place", Fault::Refuse));
    let error = apex.keep().unwrap_err();
    assert!(
        error.message.contains("refused a separate stop"),
        "{}",
        error.message
    );
    assert_eq!(apex.row("parent").status, "OPEN");
    apex.keep().unwrap();
    assert_eq!(apex.writes, ["place 4@50000"]);
    // ApeX can also take one and then cancel it.
    let mut apex = Apex::with(4.0);
    apex.new_stop = "CANCELED";
    let error = apex.keep().unwrap_err();
    assert!(
        error.message.contains("refused a separate stop"),
        "{}",
        error.message
    );
    assert_eq!(apex.row("parent").status, "OPEN");
}

#[test]
fn a_stop_without_an_answer_is_not_sent_again_while_it_may_still_land() {
    let mut apex = Apex::with(4.0);
    apex.faults.push(("place", Fault::Lose));
    let error = apex.keep().unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{}", error.message);
    assert_eq!(apex.writes, ["place 4@50000"]);
    apex.keep().unwrap();
    assert!(apex.writes.is_empty(), "it rests: {:?}", apex.writes);
    // One that never arrived is placed again once it can no longer land.
    let mut apex = Apex::with(4.0);
    apex.faults.push(("place", Fault::Drop));
    apex.keep().unwrap_err();
    let _ = apex.keep();
    assert!(apex.writes.is_empty(), "too early: {:?}", apex.writes);
    apex.e.now += 120_000.0;
    apex.keep().unwrap();
    assert_eq!(apex.writes, ["place 4@50000"]);
    apex.keep().unwrap();
    assert!(apex.writes.is_empty(), "once: {:?}", apex.writes);
}

#[test]
fn a_cancel_waits_for_the_stop_and_pressing_again_tries_again() {
    let mut apex = Apex::with(4.0);
    for _ in 0..2 {
        apex.faults.push(("place", Fault::Refuse));
        let error = apex.cancel("parent").unwrap_err();
        // It is still open, why, and the words hosts offer "Cancel anyway" on.
        assert!(
            error.message.contains("was not cancelled"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("ApeX refused a separate stop"),
            "{}",
            error.message
        );
        assert!(error.message.contains(CANCEL_HELD), "{}", error.message);
        assert_eq!(apex.writes, ["place 4@50000"]);
        assert_eq!(apex.row("parent").status, "OPEN");
    }
    apex.cancel("parent").unwrap();
    assert_eq!(apex.writes, ["place 4@50000", "cancel parent"]);
}

#[test]
fn a_cancel_behind_a_stop_without_an_answer_never_places_a_second_one() {
    let mut apex = Apex::with(4.0);
    apex.faults.push(("place", Fault::Drop));
    let error = apex.cancel("parent").unwrap_err();
    assert!(error.message.contains(CANCEL_HELD), "{}", error.message);
    assert_eq!(apex.writes, ["place 4@50000"]);
    let error = apex.cancel("parent").unwrap_err();
    assert!(error.message.contains(CANCEL_HELD), "{}", error.message);
    assert!(apex.writes.is_empty(), "{:?}", apex.writes);
    apex.cancel_anyway().unwrap();
    assert_eq!(apex.writes, ["cancel parent"]);
    // It had landed after all.
    let mut apex = Apex::with(4.0);
    apex.faults.push(("place", Fault::Lose));
    apex.cancel("parent").unwrap_err();
    apex.cancel("parent").unwrap();
    assert_eq!(apex.writes, ["cancel parent"]);
}

#[test]
fn a_cancel_is_never_held_by_a_stop_that_cannot_work() {
    // Under the market's minimum no try can succeed, so it goes at once and says so.
    let mut apex = Apex::with(4.0);
    (apex.e.store_mut()).update_markets(|market| market.limits.amount.min = 5.0);
    apex.cancel("parent").unwrap();
    assert_eq!(apex.writes, ["cancel parent"]);
    assert!(
        apex.told
            .iter()
            .any(|text| text.contains("so it has no stop")),
        "{:?}",
        apex.told
    );
    // Past its price the stop fires at once, which closes the filled part.
    let mut apex = Apex::with(4.0);
    apex.new_stop = "FILLED";
    apex.cancel("parent").unwrap();
    assert_eq!(apex.writes, ["place 4@50000", "cancel parent"]);
    // One ApeX refuses every time still leaves the trader's own way out.
    let mut apex = Apex::with(4.0);
    apex.new_stop = "CANCELED";
    for _ in 0..2 {
        let error = apex.cancel("parent").unwrap_err();
        assert!(error.message.contains(CANCEL_HELD), "{}", error.message);
    }
    apex.cancel_anyway().unwrap();
    assert_eq!(apex.writes, ["cancel parent"]);
}

#[test]
fn a_cancel_ends_soon_when_apex_answers_nothing() {
    for silent in ["open-orders", "/v3/account"] {
        let mut apex = Apex::with(4.0);
        apex.faults = vec![(silent, Fault::Drop); 40];
        let began = apex.e.now;
        let error = apex.cancel("parent").unwrap_err();
        assert!(error.message.contains(CANCEL_HELD), "{}", error.message);
        assert!(apex.writes.is_empty(), "{:?}", apex.writes);
        assert!(apex.e.now - began < 30_000.0, "{}", apex.e.now - began);
        apex.faults.clear();
        apex.cancel("parent").unwrap();
        assert_eq!(apex.writes, ["place 4@50000", "cancel parent"]);
    }
}

#[test]
fn a_cancel_of_the_whole_market_waits_for_no_stop() {
    let mut apex = Apex::with(4.0);
    apex.command += 1;
    apex.send(Command::CancelSymbolOrders {
        command: apex.command,
        symbol: "BTCUSDT".into(),
    })
    .unwrap();
    assert_eq!(apex.writes, ["cancel all"]);
}

#[test]
fn what_the_trader_sends_goes_before_a_stop_nobody_waits_for() {
    let close = || Command::PlaceOrders {
        command: 900,
        orders: vec![order(
            serde_json::json!({"type":"market","side":"sell","amount":4,"reduceOnly":true}),
        )],
    };
    let mut apex = Apex::with(4.0);
    apex.also = Some(close());
    let error = apex.keep().unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{}", error.message);
    assert!(
        !apex.writes.iter().any(|write| write.starts_with("place")),
        "{:?}",
        apex.writes
    );
    // Not twice in a row, or a busy account would never get its stop.
    let mut apex = Apex::with(4.0);
    for (left, stop) in [(true, false), (false, true)] {
        apex.also = Some(Command::CancelOrders {
            command: 900 + apex.command,
            ids: vec!["another".into()],
        });
        assert_eq!(apex.keep().is_err(), left);
        assert_eq!(apex.writes.contains(&"place 4@50000".to_owned()), stop);
    }
}

#[test]
fn a_cancel_that_apex_refuses_leaves_the_order_and_its_stop() {
    let mut apex = Apex::with(4.0);
    apex.faults = vec![
        ("delete-order", Fault::Refuse),
        ("delete-order", Fault::Refuse),
    ];
    let error = apex.cancel("parent").unwrap_err();
    assert!(error.message.contains("still open"), "{}", error.message);
    assert_eq!(apex.row("parent").status, "OPEN");
    assert_eq!(apex.row("stop-1").status, "UNTRIGGERED");
}

#[test]
fn what_fills_during_the_cancel_gets_a_stop_too() {
    let mut apex = Apex::with(4.0);
    apex.fills_at_cancel = Some(7.0);
    apex.cancel("parent").unwrap();
    assert_eq!(
        apex.writes,
        ["place 4@50000", "cancel parent", "place 3@50000"]
    );
    // All of it filled: ApeX's own stop works, so ours goes.
    let mut apex = Apex::with(4.0);
    apex.fills_at_cancel = Some(10.0);
    apex.cancel("parent").unwrap();
    assert_eq!(
        apex.writes,
        ["place 4@50000", "cancel parent", "cancel stop-1"]
    );
    assert_eq!(apex.row("own").status, "UNTRIGGERED");
}

#[test]
fn once_the_order_has_filled_whole_only_its_own_stop_stays() {
    let mut apex = Apex::with(4.0);
    apex.keep().unwrap();
    (
        apex.row("parent").status,
        apex.row("parent").filled,
        apex.held,
    ) = ("FILLED", 10.0, 10.0);
    // Until ApeX's own stop works, ours stays.
    apex.keep().unwrap();
    assert!(apex.writes.is_empty(), "{:?}", apex.writes);
    apex.rows.push(Row::stop("own", "own-sl", 10.0, 50000.0));
    apex.keep().unwrap();
    assert_eq!(apex.writes, ["cancel stop-1"]);
}

#[test]
fn a_position_read_that_trails_the_fill_is_read_again() {
    let mut apex = Apex::with(4.0);
    apex.stream(5.0, "OPEN");
    apex.e.store_mut().set_positions(vec![]);
    apex.lag = 2;
    apex.keep().unwrap();
    assert_eq!(apex.writes, ["place 5@50000"]);
}

#[test]
fn nothing_held_or_no_attached_stop_needs_no_stop() {
    let mut apex = Apex::with(4.0);
    apex.held = 0.0;
    apex.e.store_mut().set_positions(vec![]);
    apex.keep().unwrap();
    assert!(apex.writes.is_empty(), "{:?}", apex.writes);
    // Half of the filled part was closed by hand.
    let mut apex = Apex::with(4.0);
    apex.held = 2.0;
    apex.e.store_mut().set_positions(vec![holds(2.0)]);
    apex.e.now += 10_000.0;
    apex.keep().unwrap();
    assert_eq!(apex.writes, ["place 2@50000"]);
}

#[test]
fn a_short_gets_a_stop_that_buys() {
    let mut apex = Apex::with(4.0);
    apex.opens = "SHORT";
    apex.row("parent").side = "SELL";
    apex.e.store_mut().set_positions(vec![]);
    apex.keep().unwrap();
    assert_eq!(apex.writes, ["place 4@50000"]);
}

#[test]
fn a_cancel_told_to_go_without_a_stop_goes_at_once() {
    let mut apex = Apex::with(4.0);
    apex.cancel_anyway().unwrap();
    assert_eq!(apex.writes, ["cancel parent"]);
    // The trader named the stop as well.
    let mut apex = Apex::with(4.0);
    apex.command += 1;
    apex.send(Command::CancelOrders {
        command: apex.command,
        ids: vec!["parent".into(), "parent__stop_loss".into()],
    })
    .unwrap();
    assert_eq!(apex.writes, ["cancel parent"]);
}

#[test]
fn an_edit_counts_the_stop_the_filled_part_has() {
    let mut apex = Apex::with(4.0);
    apex.keep().unwrap();
    let stop = apex.row("stop-1").clone();
    let (at, socket) = (apex.e.now + 1.0, apex.socket);
    let row = serde_json::json!({"type":"delta","topic":"ws_zk_accounts_v3","contents":{"orders":[stop.json()]}});
    ws(&mut apex.e, socket, at, &row.to_string());
    apex.e.drain_actions().for_each(drop);
    apex.command += 1;
    apex.send(Command::AmendOrder {
        command: apex.command,
        id: "parent".into(),
        price: Some(59000.0),
        amount: None,
    })
    .unwrap();
    assert_eq!(
        apex.writes,
        ["profit 4@65000", "cancel parent", "order 6@59000"]
    );
    assert_eq!(apex.row("stop-1").status, "UNTRIGGERED");
}
