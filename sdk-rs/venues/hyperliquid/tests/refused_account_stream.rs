//! Hyperliquid streams at most so many accounts per address. One it refuses must not look current.
mod support;

use safe_cex_engine::test_support::prepared_now;
use safe_cex_engine::{Action, Engine, Event, SocketId};
use safe_cex_venue_hyperliquid::Hyperliquid;

const REFUSED: &str = r#"{"channel":"error","data":"Cannot track more than 15 total users."}"#;
const ACCEPTED: &str = r#"{"channel":"subscriptionResponse","data":{}}"#;
const SNAPSHOT: &str = r#"{"channel":"clearinghouseState","data":{"user":"x","dex":"","clearinghouseState":{"assetPositions":[{"position":{"coin":"BTC","szi":"3","entryPx":"100","positionValue":"300","unrealizedPnl":"0","marginUsed":"30","leverage":{"type":"cross","value":10}}}],"marginSummary":{"accountValue":"1000","totalMarginUsed":"30"},"time":TIME}}}"#;

const ROUND_TRIP_MS: f64 = 150.;

/// The venue: it answers every read at once, and refuses account streams while `full`.
struct World {
    engine: Engine<Hyperliquid>,
    socket: SocketId,
    now: f64,
    full: bool,
    timers: Vec<(safe_cex_engine::TimerId, f64)>,
    /// What the venue has yet to say, in order.
    answers: Vec<(f64, SocketId, String)>,
    connects: Vec<f64>,
    /// The orders it was sent.
    orders: Vec<serde_json::Value>,
    notices: Vec<String>,
    /// When the trader was told that live updates are missing or back, and of which outage.
    told: Vec<(f64, &'static str, f64)>,
    /// Nothing can connect: each new socket closes at once.
    unreachable: bool,
}

impl World {
    fn new() -> Self {
        let (mut engine, socket) = support::ready("disabled");
        let mut world_timers = Vec::new();
        for action in prepared_now(&mut engine) {
            if let Action::SetTimer { timer, at_ms } = action {
                world_timers.push((timer, at_ms));
            }
        }
        Self {
            engine,
            socket,
            now: 1000.,
            full: false,
            timers: world_timers,
            answers: vec![],
            connects: vec![],
            orders: vec![],
            notices: vec![],
            told: vec![],
            unreachable: false,
        }
    }
    fn settle(&mut self) {
        loop {
            let actions: Vec<_> = prepared_now(&mut self.engine).into_iter().collect();
            if actions.is_empty() {
                return;
            }
            for action in actions {
                match action {
                    Action::Http(request) => {
                        if request.url.ends_with("/exchange") {
                            let sent = serde_json::from_str::<serde_json::Value>(
                                request.body.as_deref().unwrap(),
                            )
                            .unwrap()["action"]["orders"]
                                .clone();
                            self.orders.extend(sent.as_array().unwrap().iter().cloned());
                            continue;
                        }
                        // As at Hyperliquid, a read is never older than what was streamed before.
                        let time = format!("\"time\":{}", 100_000_000. + self.now);
                        let state = support::STATE.replace("\"time\":1000", &time);
                        let body = match support::kind(&request).as_str() {
                            "clearinghouseState" => state.as_str(),
                            "frontendOpenOrders" => "[]",
                            "spotClearinghouseState" => r#"{"balances":[]}"#,
                            "userAbstraction" => r#""disabled""#,
                            "maxBuilderFee" => "30",
                            "userRole" => support::OWNER,
                            _ => "null",
                        };
                        support::reply(&mut self.engine, &request, 200, body);
                    }
                    Action::WsConnect { socket, .. } => {
                        self.socket = socket;
                        self.connects.push(self.now);
                        let event = if self.unreachable {
                            Event::WsClosed { socket, code: 1006 }
                        } else {
                            Event::WsOpened { socket }
                        };
                        self.engine.handle(self.now, event);
                    }
                    Action::WsSend { socket, text } if text.contains("\"subscribe\"") => {
                        let account = text.contains("\"user\":");
                        let answer = if account && self.full {
                            REFUSED
                        } else {
                            ACCEPTED
                        };
                        self.answers
                            .push((self.now + ROUND_TRIP_MS, socket, answer.into()));
                        if account && !self.full && text.contains("\"clearinghouseState\"") {
                            let time = (100_000_000. + self.now).to_string();
                            let snapshot = SNAPSHOT.replace("TIME", &time);
                            (self.answers).push((self.now + ROUND_TRIP_MS, socket, snapshot));
                        }
                    }
                    Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                    Action::ClearTimer { timer } => self.timers.retain(|(id, _)| *id != timer),
                    Action::Notice(safe_cex_engine::Notice::Event(event)) => {
                        if event.code.starts_with("account.updates_") {
                            let since = event.fields.iter().find(|(name, _)| *name == "since");
                            let Some((_, safe_cex_engine::Value::Num(since))) = since else {
                                panic!("an outage is told with its start");
                            };
                            self.told.push((self.now, event.code, *since));
                        }
                        self.notices.push(event.message.to_string())
                    }
                    _ => {}
                }
            }
        }
    }
    fn message(&mut self, socket: SocketId, text: &str) {
        self.engine
            .handle(self.now, Event::WsMessage { socket, text });
    }
    /// Runs the clock. The socket itself stays alive.
    fn run(&mut self, until: f64) {
        self.settle();
        loop {
            let timer = (0..self.timers.len())
                .min_by(|a, b| self.timers[*a].1.total_cmp(&self.timers[*b].1))
                .filter(|i| self.timers[*i].1 <= until);
            let answer = self.answers.first().map(|(at, ..)| *at);
            if let Some(at) = answer.filter(|at| *at <= until)
                && timer.is_none_or(|i| at <= self.timers[i].1)
            {
                let (_, socket, text) = self.answers.remove(0);
                self.now = self.now.max(at);
                self.message(socket, &text);
            } else if let Some(index) = timer {
                let (timer, at) = self.timers.swap_remove(index);
                self.now = self.now.max(at);
                self.message(
                    self.socket,
                    r#"{"channel":"allMids","data":{"mids":{"BTC":"100"}}}"#,
                );
                self.engine.handle(self.now, Event::TimerFired { timer });
            } else {
                break;
            }
            self.settle();
        }
        self.now = until;
    }
    fn drop_socket(&mut self) {
        let socket = self.socket;
        self.engine
            .handle(self.now, Event::WsClosed { socket, code: 1006 });
    }
    fn current(&self) -> bool {
        let loaded = self.engine.store().loaded();
        loaded.orders && loaded.positions && !loaded.orders_stale && !loaded.positions_stale
    }
}

#[test]
fn a_refused_account_is_never_current_and_comes_back_by_itself() {
    let mut world = World::new();
    world.now = 2000.;
    world.drop_socket();
    world.run(20_000.);
    assert!(world.current(), "an ordinary reconnect ends up current");

    world.full = true;
    world.notices.clear();
    world.drop_socket();
    world.connects.clear();
    for at in 1..=60 {
        world.run(20_000. + f64::from(at) * 10_000.);
        assert!(!world.current(), "current {} s after the refusal", at * 10);
    }
    let pauses: Vec<_> = world.connects.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(
        pauses.len() >= 3 && pauses.windows(2).all(|p| p[1] >= p[0]),
        "asks again, each time later: {pauses:?}"
    );
    let told: Vec<_> = (world.notices.iter())
        .filter(|text| text.contains("live updates"))
        .collect();
    assert_eq!(told.len(), 1, "told once: {:?}", world.notices);

    world.full = false;
    world.run(1_000_000.);
    assert!(world.current(), "accepted again");
}

/// Only what is automatic waits: a trader can always close, and set a stop.
#[test]
fn a_trader_closes_and_sets_a_stop_while_the_account_is_refused() {
    for order in [
        serde_json::json!({"symbol":"BTC-PERP","type":"market","side":"sell","amount":2,"reduceOnly":true}),
        serde_json::json!({"symbol":"BTC-PERP","type":"stop_market","side":"sell","amount":2,"price":80,"triggerPrice":80,"reduceOnly":true}),
    ] {
        let mut world = World::new();
        world.full = true;
        world.now = 2000.;
        world.drop_socket();
        world.run(20_000.);
        assert!(!world.current());
        let placed = safe_cex_engine::Command::PlaceOrders {
            command: 7,
            orders: vec![serde_json::from_value(order.clone()).unwrap()],
        };
        world
            .engine
            .handle_command(world.now, placed, None)
            .unwrap();
        world.run(21_000.);
        assert_eq!(world.orders.len(), 1, "{order}: {:?}", world.notices);
        assert_eq!(world.orders[0]["r"], true, "{order}");
    }
}

/// A host with no address left does not dial: the trader hears of it, and it is tried again.
#[test]
fn a_host_with_no_address_left_keeps_the_account_out_of_date_and_tries_again() {
    let mut world = World::new();
    world.now = 2000.;
    world.notices.clear();
    let socket = world.socket;
    let code = safe_cex_engine::socket::ADDRESSES_FULL;
    world
        .engine
        .handle(world.now, Event::WsClosed { socket, code });
    let wake = loop {
        let actions: Vec<_> = prepared_now(&mut world.engine).into_iter().collect();
        assert!(!actions.is_empty(), "it must try again");
        let mut wake = None;
        for action in actions {
            match action {
                Action::SetTimer { timer, at_ms } => {
                    world.timers.push((timer, at_ms));
                    wake = Some(wake.map_or(at_ms, |at: f64| at.min(at_ms)));
                }
                Action::Notice(safe_cex_engine::Notice::Event(event)) => {
                    world.notices.push(event.message.to_string());
                }
                _ => {}
            }
        }
        if let Some(at) = wake {
            break at;
        }
    };
    assert!(!world.current());
    let told = |world: &World| {
        (world.notices.iter())
            .filter(|text| text.contains("No live updates"))
            .count()
    };
    world.run(wake + 20_000.);
    assert!(world.current(), "an address is free again");
    assert_eq!(told(&world), 0, "so soon that the trader need not know");
}

const MISSING: &str = "account.updates_missing";
const BACK: &str = "account.updates_back";

/// The trader hears of an outage once, whatever causes it and however often it reconnects.
#[test]
fn a_trader_is_told_once_per_outage_that_lasts() {
    for refused in [true, false] {
        let mut world = World::new();
        world.now = 2_000.;
        (world.full, world.unreachable) = (refused, !refused);
        world.drop_socket();
        world.run(200_000.);
        assert!(!world.current());
        (world.full, world.unreachable) = (false, false);
        world.run(800_000.);
        assert!(world.current(), "refused {refused}");
        let codes: Vec<_> = world.told.iter().map(|(_, code, _)| *code).collect();
        assert_eq!(
            codes,
            [MISSING, BACK],
            "refused {refused}: {:?}",
            world.told
        );
        let ((at, _, since), (back, _, of)) = (world.told[0], world.told[1]);
        assert!((2_000. ..3_000.).contains(&since), "{since}");
        assert_eq!((at - since, of), (30_000., since));
        assert!(back > 200_000.);
    }
}

#[test]
fn a_gap_that_heals_by_itself_is_not_told() {
    let mut world = World::new();
    world.now = 2_000.;
    world.unreachable = true;
    world.drop_socket();
    world.run(8_000.);
    assert!(!world.current(), "marked out of date from the first moment");
    world.unreachable = false;
    world.run(100_000.);
    assert!(world.current());
    assert!(world.told.is_empty(), "{:?}", world.told);
}

/// A machine that slept through the wait gives the account its time to reconnect first.
#[test]
fn a_timer_that_fires_late_waits_again() {
    let mut world = World::new();
    world.now = 2_000.;
    world.full = true;
    world.drop_socket();
    world.settle();
    world.now = 3_600_000.;
    world.full = false;
    world.run(4_000_000.);
    assert!(world.current());
    assert!(world.told.is_empty(), "{:?}", world.told);
}
