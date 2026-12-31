//! History has a connection of its own: closed public feeds must not close it, one connection
//! serves every read, and it leaves nothing behind when it closes.
mod support;
use safe_cex_engine::model::Interval;
use safe_cex_engine::{
    Action, Command, Engine, Event, Notice, PublicFeedPolicy, Query, Response, SocketChannel,
    SocketId, TimerId, test_support::prepared_actions,
};
use safe_cex_venue_bitrue::Bitrue;
use serde_json::Value;
use std::collections::HashMap;
use support::Options;

const MARKETS: &str = r#"[
    {"symbol":"E-BTC-USDT","pricePrecision":1,"multiplier":0.0001,"minOrderVolume":1,"maxMarketVolume":1000,"status":1},
    {"symbol":"E-DOGE-USDT","pricePrecision":5,"multiplier":50,"minOrderVolume":1,"maxMarketVolume":440,"status":1}
]"#;
/// Bitrue's own answer, 31 December 2026, to `endIdx` 1796097600 and `pageSize` 5.
const RECORDED: &str = include_str!("fixtures/candle-history.json");

/// What one engine step asked its host for, with the timers still running.
#[derive(Default)]
struct Host {
    timers: HashMap<TimerId, f64>,
    connects: Vec<(SocketId, Option<SocketChannel>)>,
    /// The first history connection.
    first: Option<SocketId>,
    closes: Vec<SocketId>,
    sent: Vec<Value>,
    done: Vec<(u32, Result<String, String>)>,
}
impl Host {
    fn step(&mut self, e: &mut Engine<Bitrue>, now: f64, event: Event<'_>) {
        e.handle(now, event);
        self.collect(e, now);
    }
    fn collect(&mut self, e: &mut Engine<Bitrue>, now: f64) {
        self.connects.clear();
        self.closes.clear();
        self.sent.clear();
        self.done.clear();
        for action in prepared_actions(e, now) {
            match action {
                Action::SetTimer { timer, at_ms } => {
                    self.timers.insert(timer, at_ms);
                }
                Action::ClearTimer { timer } => {
                    self.timers.remove(&timer);
                }
                Action::WsConnect {
                    socket, channel, ..
                } => {
                    self.first.get_or_insert(socket);
                    self.connects.push((socket, channel));
                }
                Action::WsClose { socket } => self.closes.push(socket),
                Action::WsSend { text, .. } => self
                    .sent
                    .push(serde_json::from_str(&text).unwrap_or(Value::Null)),
                Action::Notice(Notice::CommandDone { command, result }) => {
                    self.done.push((command, Ok(result)))
                }
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    self.done.push((command, Err(error.legacy_text())))
                }
                _ => {}
            }
        }
    }
    /// Fires every timer up to `until`, each at its own time.
    fn run(&mut self, e: &mut Engine<Bitrue>, until: f64) {
        let mut all = Host::default();
        while let Some((timer, at)) = self
            .timers
            .iter()
            .map(|(timer, at)| (*timer, *at))
            .filter(|(_, at)| *at <= until)
            .min_by(|a, b| a.1.total_cmp(&b.1))
        {
            self.timers.remove(&timer);
            self.step(e, at, Event::TimerFired { timer });
            all.connects.append(&mut self.connects);
            all.closes.append(&mut self.closes);
            all.sent.append(&mut self.sent);
            all.done.append(&mut self.done);
        }
        let timers = std::mem::take(&mut self.timers);
        let first = self.first;
        *self = Host {
            timers,
            first,
            ..all
        };
    }
    fn answer(&mut self, e: &mut Engine<Bitrue>, now: f64, socket: SocketId, channel: &str) {
        let text =
            &format!(r#"{{"event_rep":"rep","channel":"{channel}","data":[],"status":"ok"}}"#);
        self.step(e, now, Event::WsMessage { socket, text });
    }
    fn failure(&self, command: u32) -> &str {
        let done = self.done.iter().find(|(id, _)| *id == command);
        done.expect("a finished read").1.as_ref().unwrap_err()
    }
}
/// An engine as the candle server runs it (`Disabled`) or a hosted account does (`Shared`).
fn boot(policy: PublicFeedPolicy) -> (Engine<Bitrue>, Host) {
    let mut e = support::engine(Options {
        public_data_only: true,
        ..Options::default()
    });
    e.set_public_feed_policy(policy).unwrap();
    e.start(0.0);
    let request = prepared_actions(&mut e, 0.0)
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) => Some(r.id),
            _ => None,
        })
        .unwrap();
    let response = Response {
        status: 200,
        headers: "",
        body: MARKETS,
    };
    let mut host = Host::default();
    host.step(&mut e, 1.0, Event::HttpResponse { request, response });
    host.timers.clear();
    (e, host)
}
fn candles(command: u32, symbol: &str, interval: Interval, to_ms: Option<f64>) -> Event<'static> {
    Event::Command(Command::FetchCandles {
        command,
        symbol: symbol.into(),
        interval,
        limit: Some(5),
        from_ms: None,
        to_ms,
    })
}
const BTC_HOUR: &str = "market_e_btcusdt_kline_60min";
const DOGE_HOUR: &str = "market_e_dogeusdt_kline_60min";

#[test]
fn history_answers_while_the_public_feed_stays_closed() {
    for policy in [PublicFeedPolicy::Disabled, PublicFeedPolicy::Shared] {
        let (mut e, mut host) = boot(policy);
        assert!(host.connects.is_empty(), "nothing opens before a request");
        let to = 1_796_097_600_000.0;
        host.step(
            &mut e,
            2.0,
            candles(1, "E-BTC-USDT", Interval::H1, Some(to)),
        );
        let [(socket, Some(SocketChannel::Business))] = host.connects[..] else {
            panic!("one connection, not the public one: {:?}", host.connects);
        };
        assert!(host.sent.is_empty() && host.done.is_empty(), "it waits");

        host.step(&mut e, 900.0, Event::WsOpened { socket });
        assert_eq!(host.sent.len(), 1);
        let params = &host.sent[0]["params"];
        assert_eq!(params["channel"], BTC_HOUR);
        // As a string this makes Bitrue drop the connection.
        assert_eq!(params["endIdx"], Value::from(1_796_097_600_u64));
        assert_eq!(params["pageSize"], 5);

        let text = RECORDED;
        host.step(&mut e, 1_800.0, Event::WsMessage { socket, text });
        let rows: Vec<Value> = serde_json::from_str(host.done[0].1.as_ref().unwrap()).unwrap();
        let times: Vec<_> = rows
            .iter()
            .map(|r| r["timestamp"].as_f64().unwrap())
            .collect();
        assert_eq!(times.first(), Some(&1_796_083_200.0));
        assert_eq!(times.last(), Some(&1_796_097_600.0));
        assert_eq!(rows[0]["close"], 59497.7);
        assert_eq!(rows[0]["volume"], 851.94);
    }
}

#[test]
fn many_charts_share_one_connection_and_each_channel_asks_one_at_a_time() {
    let (mut e, mut host) = boot(PublicFeedPolicy::Disabled);
    host.step(&mut e, 2.0, candles(1, "E-BTC-USDT", Interval::H1, None));
    let socket = host.connects[0].0;
    for (command, symbol) in [(2, "E-BTC-USDT"), (3, "E-DOGE-USDT")] {
        host.step(&mut e, 3.0, candles(command, symbol, Interval::H1, None));
        assert!(host.connects.is_empty());
    }
    let trades = Query::PublicTrades {
        symbol: "E-BTC-USDT".into(),
        limit: Some(3),
    };
    let command = Command::Query {
        command: 4,
        query: trades,
    };
    host.step(&mut e, 4.0, Event::Command(command));
    assert!(host.connects.is_empty());

    host.step(&mut e, 5.0, Event::WsOpened { socket });
    let mut asked: Vec<_> = host
        .sent
        .iter()
        .map(|s| s["params"]["channel"].clone())
        .collect();
    asked.sort_by_key(|channel| channel.to_string());
    assert_eq!(
        asked,
        [BTC_HOUR, "market_e_btcusdt_trade_ticker", DOGE_HOUR]
    );

    host.answer(&mut e, 6.0, socket, BTC_HOUR);
    assert_eq!(host.done, [(1, Ok("[]".into()))]);
    assert_eq!(host.sent.len(), 1, "the second BTC chart asks now");
    host.answer(&mut e, 7.0, socket, BTC_HOUR);
    assert_eq!(host.done, [(2, Ok("[]".into()))]);
}

#[test]
fn it_closes_when_idle_without_a_timer_left_and_opens_again() {
    let (mut e, mut host) = boot(PublicFeedPolicy::Disabled);
    host.step(&mut e, 2.0, candles(1, "E-BTC-USDT", Interval::H1, None));
    let socket = host.connects[0].0;
    host.step(&mut e, 3.0, Event::WsOpened { socket });
    host.answer(&mut e, 4.0, socket, BTC_HOUR);

    // Another request in time keeps the connection.
    host.run(&mut e, 20_000.0);
    let again = candles(2, "E-BTC-USDT", Interval::H1, None);
    host.step(&mut e, 20_000.0, again);
    assert!(host.connects.is_empty() && host.sent.len() == 1);
    host.answer(&mut e, 20_500.0, socket, BTC_HOUR);

    host.run(&mut e, 50_499.0);
    assert!(host.closes.is_empty());
    // The last timer is the engine's pause before a next connection, which nobody waits for.
    host.run(&mut e, 52_000.0);
    assert_eq!(host.closes, [socket]);
    assert!(host.connects.is_empty() && host.timers.is_empty());

    let again = candles(3, "E-BTC-USDT", Interval::H1, None);
    host.step(&mut e, 60_000.0, again);
    assert_eq!(host.connects.len(), 1);
    assert_ne!(host.connects[0].0, socket);
}

#[test]
fn thirty_queued_reads_all_succeed_though_the_last_waits_longer_than_five_seconds() {
    let (mut e, mut host) = boot(PublicFeedPolicy::Disabled);
    let mut dials = 0;
    for command in 1..=30 {
        host.step(
            &mut e,
            2.0,
            candles(command, "E-BTC-USDT", Interval::H1, None),
        );
        dials += host.connects.len();
    }
    assert_eq!(dials, 1, "one connection");
    let socket = host.first.unwrap();
    let mut now = 900.0;
    host.step(&mut e, now, Event::WsOpened { socket });
    for command in 1..=30 {
        assert_eq!(host.sent.len(), 1);
        now += 400.0;
        host.run(&mut e, now);
        assert!(host.done.is_empty() && host.closes.is_empty());
        host.answer(&mut e, now, socket, BTC_HOUR);
        assert_eq!(host.done, [(command, Ok("[]".into()))]);
    }
}

#[test]
fn a_read_nobody_could_send_gives_up_after_thirty_seconds() {
    let (mut e, mut host) = boot(PublicFeedPolicy::Disabled);
    for command in 1..=8 {
        host.step(
            &mut e,
            2.0,
            candles(command, "E-BTC-USDT", Interval::H1, None),
        );
    }
    let socket = host.first.unwrap();
    host.step(&mut e, 3.0, Event::WsOpened { socket });
    let mut now = 3.0;
    for command in 1..=6 {
        now += 4_900.0;
        host.run(&mut e, now);
        assert!(host.done.is_empty());
        host.answer(&mut e, now, socket, BTC_HOUR);
        assert_eq!(host.done, [(command, Ok("[]".into()))]);
    }
    host.run(&mut e, 30_002.0);
    assert_eq!(host.done.len(), 1);
    assert!(host.failure(8).contains("waited 30 seconds"));
    host.answer(&mut e, 30_003.0, socket, BTC_HOUR);
    assert_eq!(host.done, [(7, Ok("[]".into()))]);
}

#[test]
fn a_late_answer_frees_its_channel_and_answers_nobody() {
    let (mut e, mut host) = boot(PublicFeedPolicy::Disabled);
    host.step(&mut e, 2.0, candles(1, "E-BTC-USDT", Interval::H1, None));
    let socket = host.connects[0].0;
    host.step(&mut e, 3.0, Event::WsOpened { socket });
    host.run(&mut e, 5_003.0);
    assert!(
        host.failure(1)
            .contains("did not answer the history request")
    );
    host.answer(&mut e, 6_000.0, socket, BTC_HOUR);
    assert!(host.done.is_empty());
    host.step(
        &mut e,
        6_001.0,
        candles(2, "E-BTC-USDT", Interval::H1, None),
    );
    assert!(host.closes.is_empty() && host.sent.len() == 1);
    host.answer(&mut e, 6_002.0, socket, BTC_HOUR);
    assert_eq!(host.done, [(2, Ok("[]".into()))]);
}

#[test]
fn a_connection_that_never_opens_fails_its_reads_and_the_next_dials_back_off() {
    let (mut e, mut host) = boot(PublicFeedPolicy::Disabled);
    host.step(&mut e, 2.0, candles(1, "E-BTC-USDT", Interval::H1, None));
    let socket = host.connects[0].0;
    host.step(&mut e, 3.0, candles(2, "E-DOGE-USDT", Interval::H1, None));
    host.run(&mut e, 5_002.0);
    assert!(host.failure(1).contains("did not open"));
    assert!(host.failure(2).contains("did not open"));
    assert_eq!(host.closes, [socket]);

    let mut now = 5_002.0;
    for pause in [1_000.0, 2_000.0, 4_000.0, 8_000.0, 10_000.0, 10_000.0] {
        host.step(&mut e, now, candles(3, "E-BTC-USDT", Interval::H1, None));
        host.run(&mut e, now + 0.74 * pause);
        assert!(host.connects.is_empty(), "too soon after {pause}");
        host.run(&mut e, now + pause);
        let [(socket, _)] = host.connects[..] else {
            panic!("one dial after {pause}: {:?}", host.connects);
        };
        now += pause;
        host.step(&mut e, now, Event::WsClosed { socket, code: 1006 });
        assert!(host.failure(3).contains("did not open"));
    }
}

#[test]
fn a_dropped_connection_fails_what_it_was_asked_and_sends_the_rest_on_the_next() {
    let (mut e, mut host) = boot(PublicFeedPolicy::Disabled);
    host.step(&mut e, 2.0, candles(1, "E-BTC-USDT", Interval::H1, None));
    let socket = host.connects[0].0;
    host.step(&mut e, 3.0, Event::WsOpened { socket });
    host.step(&mut e, 3.0, candles(2, "E-BTC-USDT", Interval::H1, None));
    host.step(&mut e, 4.0, Event::WsClosed { socket, code: 1006 });
    assert_eq!(host.done.len(), 1);
    assert!(host.failure(1).contains("closed the history connection"));

    host.run(&mut e, 1_004.0);
    let socket = host.connects[0].0;
    host.step(&mut e, 1_005.0, Event::WsOpened { socket });
    assert_eq!(host.sent.len(), 1);
    host.answer(&mut e, 1_006.0, socket, BTC_HOUR);
    assert_eq!(host.done, [(2, Ok("[]".into()))]);
}

#[test]
fn it_answers_bitrues_ping() {
    let (mut e, mut host) = boot(PublicFeedPolicy::Disabled);
    host.step(&mut e, 2.0, candles(1, "E-BTC-USDT", Interval::H1, None));
    let socket = host.connects[0].0;
    host.step(&mut e, 3.0, Event::WsOpened { socket });
    let text = r#"{"ping":1700000000000}"#;
    host.step(&mut e, 4.0, Event::WsMessage { socket, text });
    assert_eq!(host.sent.last().unwrap()["pong"], 1_700_000_000_000_u64);
}
