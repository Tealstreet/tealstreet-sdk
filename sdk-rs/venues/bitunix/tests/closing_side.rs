//! Bitunix's pending TP/SL list names no side. Its rows take the side that closes their
//! position, and wait for that position where it is not known yet (TEAL-1509).
mod support;
use safe_cex_engine::model::{OrderSide, OrderType};
use safe_cex_engine::{Action, Event, HttpRequest, Response, SocketId, TimerId};
use support::TestEngine;

const NO_POSITIONS: &str = r#"{"code":0,"data":{"positionList":[]}}"#;
const NO_TPSL: &str = r#"{"code":0,"data":[]}"#;

/// Answers every read; a positions read waits while `positions` is `None`.
struct Venue {
    now: f64,
    positions: Option<String>,
    tpsl: String,
    waiting: Vec<HttpRequest>,
    timers: Vec<(TimerId, f64)>,
    private: Option<SocketId>,
}

impl Venue {
    fn start(positions: Option<&str>, tpsl: &str) -> (TestEngine, Self) {
        let mut e = support::engine(support::Options {
            key: Some("key".into()),
            secret: Some("secret".into()),
            ..Default::default()
        });
        let mut venue = Self {
            now: 0.0,
            positions: positions.map(str::to_owned),
            tpsl: tpsl.into(),
            waiting: Vec::new(),
            timers: Vec::new(),
            private: None,
        };
        e.start(0.0);
        venue.settle(&mut e);
        (e, venue)
    }

    fn settle(&mut self, e: &mut TestEngine) {
        loop {
            let mut ready = Vec::new();
            if self.positions.is_some() {
                ready.append(&mut self.waiting);
            }
            let actions = safe_cex_engine::test_support::prepared_actions(e, self.now);
            if actions.is_empty() && ready.is_empty() {
                return;
            }
            for action in actions {
                match action {
                    Action::WsConnect { socket, url, .. } => {
                        if url.contains("/private/") {
                            self.private = Some(socket);
                        }
                        e.handle(self.now, Event::WsOpened { socket });
                    }
                    Action::Http(request) => ready.push(request),
                    Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                    Action::ClearTimer { timer } => self.timers.retain(|(id, _)| *id != timer),
                    _ => {}
                }
            }
            for request in ready {
                let url = &request.url;
                let body = if url.contains("get_pending_positions") {
                    match &self.positions {
                        Some(body) => body.as_str(),
                        None => {
                            self.waiting.push(request);
                            continue;
                        }
                    }
                } else if url.ends_with("/trading_pairs") {
                    support::PAIRS
                } else if url.ends_with("/tickers") {
                    support::TICKERS
                } else if url.contains("/tpsl/") {
                    &self.tpsl
                } else if url.contains("get_pending_orders") {
                    r#"{"code":0,"data":{"orderList":[]}}"#
                } else {
                    support::ACCOUNT
                };
                let response = Response {
                    status: 200,
                    headers: "",
                    body,
                };
                let request = request.id;
                e.handle(self.now, Event::HttpResponse { request, response });
            }
        }
    }

    /// Runs the timers due within `ms`, one at a time, each with its answers.
    fn run(&mut self, e: &mut TestEngine, ms: f64) {
        let until = self.now + ms;
        while let Some(index) = (0..self.timers.len())
            .filter(|i| self.timers[*i].1 <= until)
            .min_by(|a, b| self.timers[*a].1.total_cmp(&self.timers[*b].1))
        {
            let (timer, at) = self.timers.remove(index);
            self.now = self.now.max(at);
            e.handle(self.now, Event::TimerFired { timer });
            self.settle(e);
        }
        self.now = until;
    }
}

fn positions(side: &str) -> String {
    support::POSITIONS.replace(r#""side":"SELL""#, &format!(r#""side":"{side}""#))
}

fn legs(e: &TestEngine) -> Vec<(OrderType, OrderSide)> {
    e.store()
        .orders()
        .iter()
        .map(|o| (o.kind, o.side))
        .collect()
}

fn closing(side: OrderSide) -> Vec<(OrderType, OrderSide)> {
    vec![(OrderType::TakeProfit, side), (OrderType::StopLoss, side)]
}

#[test]
fn a_list_answered_before_the_positions_waits_for_them() {
    for (held, side) in [("SELL", OrderSide::Buy), ("BUY", OrderSide::Sell)] {
        let (mut e, mut venue) = Venue::start(None, support::TPSL);
        venue.run(&mut e, 5_000.0);
        assert_eq!(legs(&e), [], "{held}: no side is guessed");
        assert!(!e.store().loaded().orders, "{held}: nor is the list whole");

        venue.positions = Some(positions(held));
        venue.settle(&mut e);
        venue.run(&mut e, 2_500.0);
        assert!(e.store().loaded().orders, "{held}");
        assert_eq!(legs(&e), closing(side), "{held}");
    }
}

/// The position was opened elsewhere after the last positions read.
#[test]
fn a_list_naming_a_new_position_reads_the_positions_first() {
    for (held, side) in [("SELL", OrderSide::Buy), ("BUY", OrderSide::Sell)] {
        let (mut e, mut venue) = Venue::start(Some(NO_POSITIONS), NO_TPSL);
        venue.run(&mut e, 2_500.0);
        assert!(e.store().loaded().orders);

        venue.tpsl = support::TPSL.into();
        venue.positions = None;
        venue.run(&mut e, 20_000.0);
        assert_eq!(legs(&e), [], "{held}: no side is guessed");
        venue.positions = Some(positions(held));
        venue.settle(&mut e);
        venue.run(&mut e, 2_500.0);
        assert_eq!(legs(&e), closing(side), "{held}");
    }
}

/// A push names the closing side, and the list after it must not change it.
#[test]
fn a_pushed_side_stands_while_the_position_is_unknown() {
    let (mut e, mut venue) = Venue::start(Some(NO_POSITIONS), NO_TPSL);
    venue.run(&mut e, 2_500.0);
    let socket = venue.private.expect("a private socket");
    venue.tpsl = support::TPSL.into();
    let push = support::TPSL_SIZED.replace("UPDATE", "CREATE");
    e.handle(
        venue.now,
        Event::WsMessage {
            socket,
            text: &push,
        },
    );
    assert_eq!(legs(&e), closing(OrderSide::Buy));
    for _ in 0..200 {
        venue.run(&mut e, 100.0);
        assert_eq!(legs(&e), closing(OrderSide::Buy));
    }
}

/// A row whose position a later read leaves out too must not hold the account's orders back.
#[test]
fn a_listed_tpsl_of_no_position_is_left_out_and_the_orders_load() {
    let (mut e, mut venue) = Venue::start(Some(NO_POSITIONS), support::TPSL);
    assert!(!e.store().loaded().orders);
    venue.run(&mut e, 5_000.0);
    assert!(e.store().loaded().orders);
    assert_eq!(legs(&e), []);
}

/// A positions answer with an unreadable row does not prove that the position is gone.
#[test]
fn a_tpsl_still_waits_after_a_positions_answer_with_an_unreadable_row() {
    let unreadable = support::POSITIONS.replace(r#""qty":"0.01""#, r#""qty":"?""#);
    let (mut e, mut venue) = Venue::start(Some(&unreadable), support::TPSL);
    venue.run(&mut e, 5_000.0);
    assert!(!e.store().loaded().orders);

    venue.positions = Some(positions("SELL"));
    venue.run(&mut e, 5_000.0);
    assert!(e.store().loaded().orders);
    assert_eq!(legs(&e), closing(OrderSide::Buy));
}
