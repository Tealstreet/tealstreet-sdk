//! The open candle's close stays between the best bid and ask (TEAL-1401). Prices are made up.
mod trusted;
use safe_cex_engine::{
    Action, Command, Engine, Event, RequestId, Response, SocketId, TimerId,
    model::Interval,
    test_support::prepared_actions,
    wire::{section, sections},
};
use safe_cex_venue_blofin::{Blofin, Options};

const MONDAY: f64 = 4.0 * 86_400_000.0;

fn instrument(quote: &str) -> String {
    format!(
        r#"{{"instId":"BTC-{quote}","instType":"SWAP","contractType":"linear","baseCurrency":"BTC","quoteCurrency":"{quote}","state":"live","contractValue":"0.001","minSize":"0.1","lotSize":"0.1","tickSize":"0.1","maxLimitSize":"1000","maxMarketSize":"500","maxLeverage":"150"}}"#
    )
}

/// `[open time in s, open, high, low, close]` of each candle a frame carries, by market.
type Rows = Vec<(u32, [f64; 5])>;

struct Feed {
    engine: Engine<Blofin>,
    socket: SocketId,
    now: f64,
    timers: Vec<(TimerId, f64)>,
}

impl Feed {
    fn new(candles: &[(&str, Interval)]) -> Self {
        let mut engine = trusted::trusted_engine(Options {
            public_data_only: true,
            ..Options::default()
        });
        engine.start(0.0);
        let mut feed = Self {
            engine,
            socket: SocketId(0),
            now: 0.0,
            timers: vec![],
        };
        let markets = feed.collect().expect("market read");
        feed.reply(
            markets,
            &format!(
                r#"{{"code":"0","data":[{},{}]}}"#,
                instrument("USDT"),
                instrument("USDC")
            ),
        );
        let tickers = feed.collect().expect("ticker read");
        feed.reply(tickers, r#"{"code":"0","data":[]}"#);
        for (symbol, interval) in candles {
            feed.event(Event::Command(Command::SubscribeCandles {
                symbol: (*symbol).into(),
                interval: *interval,
            }));
        }
        feed.event(Event::WsOpened {
            socket: feed.socket,
        });
        feed.rows();
        feed
    }

    fn event(&mut self, event: Event<'_>) {
        self.engine.handle(self.now, event);
        self.collect();
    }

    fn collect(&mut self) -> Option<RequestId> {
        let mut request = None;
        for action in prepared_actions(&mut self.engine, self.now) {
            match action {
                Action::Http(http) => request = Some(http.id),
                Action::WsConnect { socket, .. } => self.socket = socket,
                Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => self.timers.retain(|(t, _)| *t != timer),
                _ => {}
            }
        }
        request
    }

    fn reply(&mut self, request: RequestId, body: &str) {
        self.engine.handle(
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
    }

    fn text(&mut self, text: &str) -> Rows {
        let socket = self.socket;
        self.event(Event::WsMessage { socket, text });
        self.rows()
    }

    fn rows(&mut self) -> Rows {
        let Some(frame) = self.engine.take_frame(self.now) else {
            return vec![];
        };
        let Some((_, body)) = sections(frame).find(|(kind, _)| *kind == section::CANDLES) else {
            return vec![];
        };
        let word = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
        let number = |at: usize| f64::from_le_bytes(body[at..at + 8].try_into().unwrap());
        let count = word(0) as usize;
        let start = (4 + count * 8).next_multiple_of(8);
        (0..count)
            .map(|row| {
                (
                    word(4 + row * 4),
                    std::array::from_fn(|field| number(start + row * 48 + field * 8)),
                )
            })
            .collect()
    }

    /// BloFin's own candle: open 100, high 102, low 98, and this close.
    fn candle(&mut self, bar_ms: f64, close: f64) -> Rows {
        self.candle_on("BTC-USDT", "1m", bar_ms, close, false)
    }

    fn candle_on(&mut self, id: &str, bar: &str, bar_ms: f64, close: f64, last: bool) -> Rows {
        let last = u8::from(last);
        self.text(&format!(
            r#"{{"arg":{{"channel":"candle{bar}","instId":"{id}"}},"data":[["{bar_ms}","100","102","98","{close}","9","10","42","{last}"]]}}"#
        ))
    }

    fn books5(&mut self, venue_ms: f64, bid: f64, ask: f64) -> Rows {
        self.text(&format!(
            r#"{{"arg":{{"channel":"books5","instId":"BTC-USDT"}},"action":"snapshot","data":{{"ts":"{venue_ms}","bids":[["{bid}","1"]],"asks":[["{ask}","1"]]}}}}"#
        ))
    }

    fn books(&mut self, venue_ms: f64, bid: f64, ask: f64) -> Rows {
        self.text(&format!(
            r#"{{"arg":{{"channel":"books","instId":"BTC-USDT"}},"action":"snapshot","data":{{"ts":"{venue_ms}","seqId":"1","bids":[["{bid}","1"]],"asks":[["{ask}","1"]]}}}}"#
        ))
    }
}

fn shown(high: f64, low: f64, close: f64) -> Rows {
    vec![(0, [0.0, 100.0, high, low, close])]
}

#[test]
fn a_candle_message_stays_between_bid_and_ask() {
    let mut feed = Feed::new(&[("BTCUSDT", Interval::M1)]);
    assert_eq!(feed.books5(1_000.0, 100.5, 101.0), []);
    // BloFin's own closes lag the market; each is moved to the nearer side.
    assert_eq!(feed.candle(0.0, 99.0), shown(102.0, 98.0, 100.5));
    assert_eq!(feed.candle(0.0, 101.5), shown(102.0, 98.0, 101.0));
    assert_eq!(feed.candle(0.0, 100.7), shown(102.0, 98.0, 100.7));
}

#[test]
fn the_newest_quote_of_either_stream_counts_until_it_is_old() {
    let mut feed = Feed::new(&[("BTCUSDT", Interval::M1)]);
    feed.event(Event::Command(Command::SubscribeOrderBook {
        symbol: "BTCUSDT".into(),
    }));
    feed.books5(1_000.0, 101.0, 101.5);
    assert_eq!(feed.candle(0.0, 100.0), shown(102.0, 98.0, 101.0));
    // `books5` has stopped; `books` goes on.
    assert_eq!(feed.books(2_000.0, 99.0, 99.5), shown(102.0, 98.0, 99.5));
    // Arriving later, but older by BloFin's clock.
    assert_eq!(feed.books5(1_900.0, 101.0, 101.5), []);
    feed.now += 1_000.0;
    assert_eq!(feed.candle(0.0, 100.1), []);
    feed.now += 1.0;
    assert_eq!(feed.candle(0.0, 100.2), shown(102.0, 98.0, 100.2));
}

#[test]
fn the_close_returns_to_the_last_trade() {
    let mut feed = Feed::new(&[("BTCUSDT", Interval::M1)]);
    feed.candle(0.0, 100.0);
    assert_eq!(
        feed.books5(1_000.0, 101.0, 101.5),
        shown(102.0, 98.0, 101.0)
    );
    assert_eq!(feed.books5(1_100.0, 99.0, 101.5), shown(102.0, 98.0, 100.0));
}

#[test]
fn a_wick_is_never_left_behind_by_the_book() {
    let mut feed = Feed::new(&[("BTCUSDT", Interval::M1)]);
    feed.candle(0.0, 100.0);
    assert_eq!(
        feed.books5(1_000.0, 105.0, 106.0),
        shown(105.0, 98.0, 105.0)
    );
    assert_eq!(feed.books5(1_100.0, 94.0, 95.0), shown(102.0, 95.0, 95.0));
    assert_eq!(feed.books5(1_200.0, 99.0, 101.0), shown(102.0, 98.0, 100.0));
}

#[test]
fn a_finished_bar_ends_as_blofin_sent_it() {
    let mut feed = Feed::new(&[("BTCUSDT", Interval::M1)]);
    feed.books5(59_900.0, 101.0, 101.5);
    feed.candle(0.0, 100.0);
    let last = feed.candle_on("BTC-USDT", "1m", 0.0, 100.0, true);
    assert_eq!(last, shown(102.0, 98.0, 100.0));
    // A late quote from inside the finished bar, then one from the next bar.
    assert_eq!(feed.books5(59_950.0, 101.0, 101.5), []);
    assert_eq!(feed.books5(60_010.0, 101.0, 101.5), []);
    assert_eq!(
        feed.candle(60_000.0, 100.0),
        [(0, [60.0, 100.0, 102.0, 98.0, 101.0])]
    );
}

#[test]
fn a_bar_without_its_final_message_ends_on_blofins_last_values() {
    let mut feed = Feed::new(&[("BTCUSDT", Interval::M1)]);
    feed.books5(59_900.0, 101.0, 101.5);
    feed.candle(0.0, 100.0);
    assert_eq!(
        feed.candle(60_000.0, 100.0),
        [
            (0, [0.0, 100.0, 102.0, 98.0, 100.0]),
            (0, [60.0, 100.0, 102.0, 98.0, 100.0])
        ]
    );
}

#[test]
fn every_open_interval_moves_and_no_other_market() {
    let mut feed = Feed::new(&[
        ("BTCUSDT", Interval::M1),
        ("BTCUSDT", Interval::H4),
        ("BTCUSDT", Interval::W1),
        ("BTCUSDC", Interval::M1),
    ]);
    feed.candle(MONDAY, 100.0);
    feed.candle_on("BTC-USDT", "4H", MONDAY, 100.0, false);
    feed.candle_on("BTC-USDT", "1W", MONDAY, 100.0, false);
    feed.candle_on("BTC-USDC", "1m", MONDAY, 100.0, false);
    // A week does not start at a multiple of its length.
    let bar = [MONDAY / 1000.0, 100.0, 102.0, 98.0, 101.0];
    assert_eq!(feed.books5(MONDAY + 1_000.0, 101.0, 101.5), [(0, bar); 3]);
    // A day later only the weekly bar is open; the other two return to BloFin's own close.
    let closes = |rows: Rows| {
        let mut closes: Vec<_> = rows.iter().map(|(_, row)| row[4]).collect();
        closes.sort_by(f64::total_cmp);
        closes
    };
    let later = feed.books5(MONDAY + 86_400_000.0, 99.0, 99.5);
    assert_eq!(closes(later), [99.5, 100.0, 100.0]);
}

#[test]
fn a_reconnect_forgets_the_quote() {
    let mut feed = Feed::new(&[("BTCUSDT", Interval::M1)]);
    feed.books5(1_000.0, 101.0, 101.5);
    let old = feed.socket;
    let before = feed.timers.clone();
    feed.event(Event::WsClosed {
        socket: old,
        code: 1006,
    });
    let (timer, at) = *feed
        .timers
        .iter()
        .find(|timer| !before.contains(timer))
        .expect("reconnect timer");
    assert!(at <= 1_000.0, "the quote is still young enough to count");
    feed.now = at;
    feed.event(Event::TimerFired { timer });
    assert_ne!(feed.socket, old);
    feed.event(Event::WsOpened {
        socket: feed.socket,
    });
    assert_eq!(feed.candle(0.0, 100.0), shown(102.0, 98.0, 100.0));
    assert_eq!(
        feed.books5(2_000.0, 101.0, 101.5),
        shown(102.0, 98.0, 101.0)
    );
}
