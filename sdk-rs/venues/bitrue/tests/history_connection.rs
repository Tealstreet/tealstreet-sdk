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
use std::collections::HashSet;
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
    timers: HashSet<TimerId>,
    connects: Vec<(SocketId, Option<SocketChannel>)>,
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
                Action::SetTimer { timer, .. } => {
                    self.timers.insert(timer);
                }
                Action::ClearTimer { timer } => {
                    self.timers.remove(&timer);
                }
                Action::WsConnect {
                    socket, channel, ..
                } => self.connects.push((socket, channel)),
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
    fn fire(&mut self, e: &mut Engine<Bitrue>, now: f64, timer: TimerId) {
        assert!(self.timers.remove(&timer), "timer {timer:?} is not running");
        self.step(e, now, Event::TimerFired { timer });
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
fn answer(channel: &str) -> String {
    format!(r#"{{"event_rep":"rep","channel":"{channel}","data":[],"status":"ok"}}"#)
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

    let text = &answer(BTC_HOUR);
    host.step(&mut e, 6.0, Event::WsMessage { socket, text });
    assert_eq!(host.done, [(1, Ok("[]".into()))]);
    assert_eq!(host.sent.len(), 1, "the second BTC chart asks now");
    host.step(&mut e, 7.0, Event::WsMessage { socket, text });
    assert_eq!(host.done, [(2, Ok("[]".into()))]);
}

#[test]
fn it_closes_when_idle_without_a_timer_left_and_opens_again() {
    let (mut e, mut host) = boot(PublicFeedPolicy::Disabled);
    host.step(&mut e, 2.0, candles(1, "E-BTC-USDT", Interval::H1, None));
    let socket = host.connects[0].0;
    host.step(&mut e, 3.0, Event::WsOpened { socket });
    let text = &answer(BTC_HOUR);
    host.step(&mut e, 4.0, Event::WsMessage { socket, text });
    assert_eq!(host.timers.len(), 1, "only the idle timer runs");

    // Another request in time keeps the connection.
    host.step(
        &mut e,
        20_000.0,
        candles(2, "E-BTC-USDT", Interval::H1, None),
    );
    assert!(host.connects.is_empty() && host.sent.len() == 1);
    host.step(&mut e, 20_500.0, Event::WsMessage { socket, text });
    let idle = *host.timers.iter().next().unwrap();
    assert_eq!(host.timers.len(), 1);

    host.fire(&mut e, 50_500.0, idle);
    assert_eq!(host.closes, [socket]);
    assert!(host.timers.is_empty(), "closing leaves no timer");

    host.step(
        &mut e,
        60_000.0,
        candles(3, "E-BTC-USDT", Interval::H1, None),
    );
    assert_eq!(host.connects.len(), 1);
    assert_ne!(host.connects[0].0, socket);
}

#[test]
fn a_connection_that_never_opens_fails_its_reads_with_the_reason() {
    let (mut e, mut host) = boot(PublicFeedPolicy::Disabled);
    host.step(&mut e, 2.0, candles(1, "E-BTC-USDT", Interval::H1, None));
    let socket = host.connects[0].0;
    let first = *host.timers.iter().next().unwrap();
    host.step(&mut e, 3.0, candles(2, "E-DOGE-USDT", Interval::H1, None));

    host.fire(&mut e, 5_002.0, first);
    let mut reasons = host.done.clone();
    reasons.sort_by_key(|(command, _)| *command);
    assert!(
        reasons[0]
            .1
            .as_ref()
            .unwrap_err()
            .contains("did not open within 5 seconds")
    );
    assert!(
        reasons[1]
            .1
            .as_ref()
            .unwrap_err()
            .contains("earlier request")
    );
    assert_eq!(host.closes, [socket]);
    assert!(host.timers.is_empty());
}

#[test]
fn a_dropped_connection_fails_its_reads_at_once_and_the_next_one_dials() {
    let (mut e, mut host) = boot(PublicFeedPolicy::Disabled);
    host.step(&mut e, 2.0, candles(1, "E-BTC-USDT", Interval::H1, None));
    let socket = host.connects[0].0;
    host.step(&mut e, 3.0, Event::WsOpened { socket });
    host.step(&mut e, 4.0, Event::WsClosed { socket, code: 1006 });
    assert!(
        host.done[0]
            .1
            .as_ref()
            .unwrap_err()
            .contains("closed the history connection")
    );
    assert!(
        host.timers.is_empty() && host.connects.is_empty(),
        "no redial by itself"
    );
    host.step(&mut e, 5.0, candles(2, "E-BTC-USDT", Interval::H1, None));
    assert_eq!(host.connects.len(), 1);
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
