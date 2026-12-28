//! A public Spot socket that answers pings but sends no prices is replaced;
//! one that only follows a quiet market is not (TEAL-1312).
use super::*;
use safe_cex_engine::TimerId;
use safe_cex_engine::wire::{section, sections};

struct Live {
    e: Engine<BingxSpot>,
    now: f64,
    timers: Vec<(TimerId, f64)>,
    sockets: Vec<SocketId>,
    sent: Vec<(SocketId, String)>,
    closed: Vec<SocketId>,
}

impl Live {
    /// BTC and a quiet market are listed; only the quiet one is followed.
    fn following_only_the_quiet_market() -> Self {
        let mut markets: Value = serde_json::from_str(MARKETS).unwrap();
        let rows = markets["data"]["symbols"].as_array_mut().unwrap();
        let mut quiet = rows[0].clone();
        quiet["symbol"] = json!("QUIET-USDT");
        rows.push(quiet);
        let mut e = engine(false);
        e.start(NOW);
        let mut h = Self {
            e,
            now: NOW,
            timers: vec![],
            sockets: vec![],
            sent: vec![],
            closed: vec![],
        };
        h.collect(&markets.to_string());
        h.event(Event::Command(Command::SetTickerSymbols {
            symbols: vec!["QUIETUSDT".into()],
        }));
        assert_eq!(h.sockets.len(), 1);
        h.open();
        h
    }
    fn collect(&mut self, markets: &str) {
        loop {
            let actions = safe_cex_engine::test_support::prepared_actions(&mut self.e, self.now);
            if actions.is_empty() {
                return;
            }
            for action in actions {
                match action {
                    Action::WsConnect { socket, .. } => self.sockets.push(socket),
                    Action::WsSend { socket, text } => self.sent.push((socket, text)),
                    Action::WsClose { socket } => self.closed.push(socket),
                    Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                    Action::ClearTimer { timer } => self.timers.retain(|(t, _)| *t != timer),
                    Action::Http(r) => {
                        let body = if r.url.contains("/common/symbols") {
                            markets
                        } else {
                            TICKERS
                        };
                        reply(&mut self.e, &r, 200, body);
                    }
                    _ => {}
                }
            }
        }
    }
    fn event(&mut self, event: Event<'_>) {
        self.e.handle(self.now, event);
        self.collect(MARKETS);
    }
    fn open(&mut self) {
        let socket = *self.sockets.last().unwrap();
        self.event(Event::WsOpened { socket });
    }
    fn message(&mut self, text: &str) {
        let socket = *self.sockets.last().unwrap();
        self.event(Event::WsMessage { socket, text });
    }
    /// `seconds` with every ping answered, the venue's own pings, and BTC's price if `priced`.
    fn run(&mut self, seconds: usize, priced: bool) {
        for second in 0..seconds {
            let until = self.now + 1_000.;
            while let Some(&(timer, at)) = self
                .timers
                .iter()
                .filter(|(_, at)| *at <= until)
                .min_by(|a, b| a.1.total_cmp(&b.1))
            {
                self.timers.retain(|(t, _)| *t != timer);
                self.now = self.now.max(at);
                self.event(Event::TimerFired { timer });
            }
            self.now = until;
            if !self.closed.is_empty() {
                return;
            }
            if priced {
                self.message(&ticker("BTC-USDT", "121621.7"));
            }
            if second % 5 == 0 {
                self.message("Ping");
                self.message("Pong");
                self.message(r#"{"code":0,"id":"1","msg":"SUCCESS","timestamp":1}"#);
            }
        }
    }
    fn subscribed(&self, socket: SocketId, topic: &str) -> bool {
        self.sent
            .iter()
            .any(|(s, text)| *s == socket && text.contains(r#""sub""#) && text.contains(topic))
    }
    /// Whether the topic's row has a receipt in the stats the app reads.
    fn received(&mut self, topic: &str) -> bool {
        let frame = self.e.snapshot_frame(self.now);
        let part = |wanted| sections(frame).find(|(kind, _)| *kind == wanted).unwrap().1;
        let u32_at = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        let strings = part(section::STRINGS);
        let base = 4 + (u32_at(strings, 0) as usize + 1) * 4;
        let text = |i: usize| {
            let at = |i: usize| base + u32_at(strings, 4 + i * 4) as usize;
            std::str::from_utf8(&strings[at(i)..at(i + 1)]).unwrap()
        };
        part(section::MESSAGE_HANDLER_STATS)[8..]
            .as_chunks::<24>()
            .0
            .iter()
            .any(|row| text(u32_at(row, 4) as usize).ends_with(topic) && u32_at(row, 8) == 3)
    }
}

fn ticker(id: &str, last: &str) -> String {
    format!(
        r#"{{"code":0,"dataType":"{id}@ticker","data":{{"s":"{id}","P":"-0.21","c":"{last}","v":"17030.6463","q":"210028.10","A":"121621.7","B":"121621.5"}}}}"#
    )
}

#[test]
fn a_public_socket_that_only_answers_pings_is_replaced() {
    let mut h = Live::following_only_the_quiet_market();
    let first = h.sockets[0];
    h.run(50, false);
    assert!(h.closed.is_empty(), "within the limit");
    h.run(15, false);
    assert_eq!(h.closed, [first]);
    h.closed.clear();
    h.run(2, false);
    assert_eq!(h.sockets.len(), 2, "redialled");
    h.open();
    assert!(h.subscribed(h.sockets[1], "QUIET-USDT@ticker"));
}

#[test]
fn a_public_socket_with_only_a_quiet_market_is_never_replaced() {
    let mut h = Live::following_only_the_quiet_market();
    let socket = h.sockets[0];
    assert!(h.subscribed(socket, "QUIET-USDT@ticker") && h.subscribed(socket, "BTC-USDT@ticker"));
    h.run(1_800, true);
    assert!(h.closed.is_empty());
    assert_eq!(h.sockets.len(), 1);
}

#[test]
fn an_unfollowed_btc_price_is_not_written() {
    let mut h = Live::following_only_the_quiet_market();
    let before = h.e.store().ticker("BTCUSDT").map(|t| t.last);
    h.message(&ticker("BTC-USDT", "1"));
    assert_eq!(h.e.store().ticker("BTCUSDT").map(|t| t.last), before);
}

#[test]
fn a_price_arrival_is_recorded_for_its_market() {
    let mut h = Live::following_only_the_quiet_market();
    assert!(!h.received("QUIET-USDT@ticker"));
    h.message(&ticker("QUIET-USDT", "2"));
    assert!(h.received("QUIET-USDT@ticker"));
    assert!(!h.received("BTC-USDT@ticker"));
}
