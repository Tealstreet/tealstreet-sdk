//! When the positions list is proven whole (TEAL-1252). A consumer treats a missing row on a
//! complete list as a flat side, so a list nothing proved whole must never say so.
#![allow(dead_code)]
mod support;
use safe_cex_engine::{Action, Engine, Event, SocketId, TimerId};
use safe_cex_venue_okx::Okx;
use support::*;

const POSITION: &str = r#"{"instId":"BTC-USDT-SWAP","instType":"SWAP","pos":"5","posSide":"net","avgPx":"39000","markPx":"40000","lever":"10","upl":"50","liqPx":"30000","mgnMode":"cross","imr":"200","mmr":"20"}"#;
const RISK: &str = r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#;
const POSITIONS: &str = "/account/positions?";
const RISK_PATH: &str = "account-position-risk";
const LOGIN: &str = r#"{"event":"login","code":"0","msg":""}"#;

fn leg(side: &str, size: &str) -> String {
    POSITION
        .replace(r#""posSide":"net""#, &format!(r#""posSide":"{side}""#))
        .replace(r#""pos":"5""#, &format!(r#""pos":"{size}""#))
}
fn change(rows: &[String]) -> String {
    format!(
        r#"{{"arg":{{"channel":"positions","instType":"SWAP"}},"eventType":"event_update","data":[{}]}}"#,
        rows.join(",")
    )
}
fn page(page: u32, last: bool, rows: &[String]) -> String {
    format!(
        r#"{{"arg":{{"channel":"positions","instType":"SWAP"}},"eventType":"snapshot","curPage":{page},"lastPage":{last},"data":[{}]}}"#,
        rows.join(",")
    )
}

struct H {
    e: Engine<Okx>,
    http: Vec<Action>,
    sockets: Vec<(SocketId, String)>,
    timers: Vec<(TimerId, f64)>,
    private: SocketId,
    now: f64,
}
impl H {
    fn pump(&mut self) {
        for action in prepared(&mut self.e, self.now) {
            match action {
                Action::Http(_) => self.http.push(action),
                Action::WsConnect { socket, url, .. } => self.sockets.push((socket, url)),
                Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => self.timers.retain(|(t, _)| *t != timer),
                _ => {}
            }
        }
    }
    fn advance(&mut self, by: f64) {
        let end = self.now + by;
        while let Some(i) = (0..self.timers.len())
            .filter(|i| self.timers[*i].1 <= end)
            .min_by(|a, b| self.timers[*a].1.total_cmp(&self.timers[*b].1))
        {
            let (timer, at) = self.timers.remove(i);
            self.now = self.now.max(at);
            self.e.handle(self.now, Event::TimerFired { timer });
            self.pump();
        }
        self.now = end;
        self.pump();
    }
    /// Time passes on a stream that answers its pings.
    fn idle(&mut self, by: f64) {
        for _ in 0..(by / 5_000.0) as u32 {
            self.advance(5_000.0);
            self.ws("pong");
        }
        self.advance(by % 5_000.0);
    }
    fn has(&self, part: &str) -> bool {
        self.http
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains(part)))
    }
    fn take(&mut self, part: &str) -> Action {
        let index = self
            .http
            .iter()
            .position(|a| matches!(a, Action::Http(r) if r.url.contains(part)))
            .unwrap_or_else(|| panic!("a request for {part}"));
        self.http.remove(index)
    }
    fn reply(&mut self, action: &Action, body: &str) {
        self.now += 1.0;
        reply(&mut self.e, action, body, self.now);
        self.pump();
    }
    fn answer(&mut self, rows: &[String]) {
        let risk = self.take(RISK_PATH);
        self.reply(&risk, &envelope(RISK));
        let positions = self.take(POSITIONS);
        self.reply(&positions, &envelope(&rows.join(",")));
    }
    /// Answers every read asked for within a second, `rows` each time.
    fn settle(&mut self, rows: &[String]) {
        for _ in 0..3 {
            while self.has(POSITIONS) {
                self.answer(rows);
            }
            self.advance(500.0);
        }
        self.http.clear();
    }
    fn ws(&mut self, text: &str) {
        let socket = self.private;
        self.e.handle(self.now, Event::WsMessage { socket, text });
        self.pump();
    }
    fn complete(&self) -> bool {
        self.e.store().positions_complete()
    }
    /// What a page is told of second positions; "" is "can't tell".
    fn told(&self) -> String {
        let state = safe_cex_engine::Venue::export_venue_state_for(self.e.venue(), self.e.store());
        String::from_utf8(state.unwrap()[2..].to_vec()).unwrap()
    }
    fn open(&self) -> Vec<(String, f64)> {
        self.e
            .store()
            .positions()
            .iter()
            .map(|p| (p.id.clone(), p.contracts))
            .collect()
    }
    fn login(&mut self) {
        let (private, _) = self
            .sockets
            .iter()
            .rev()
            .find(|(_, url)| url.contains("/private"))
            .cloned()
            .expect("a private socket");
        self.private = private;
        self.e.handle(self.now, Event::WsOpened { socket: private });
        self.pump();
        self.ws(LOGIN);
        self.advance(0.0);
        // Unconfirmed, the order topic would retire the socket after 10 s (TEAL-935).
        self.ws(r#"{"event":"subscribe","arg":{"channel":"orders","instType":"SWAP"}}"#);
    }
    fn read_soon(&mut self) {
        self.advance(500.0);
        assert!(self.has(POSITIONS), "an unproven list is read again");
    }
}

/// Logged in, every read answered with `rows`.
fn started(mode: &str, rows: &[String]) -> H {
    started_at(mode, "2", rows)
}
fn started_at(mode: &str, level: &str, rows: &[String]) -> H {
    let mut h = H {
        e: support::engine(FixtureOptions {
            key: Some("test-key".into()),
            secret: Some("test-secret".into()),
            passphrase: Some("test-passphrase".into()),
            ..FixtureOptions::default()
        }),
        http: Vec::new(),
        sockets: Vec::new(),
        timers: Vec::new(),
        private: SocketId(0),
        now: 0.0,
    };
    h.e.start(0.0);
    h.pump();
    while let Some(action) = h.http.pop() {
        let Action::Http(request) = &action else {
            continue;
        };
        let url = request.url.as_str();
        let body = if url.contains("instruments?instType=SWAP") {
            envelope(MARKET)
        } else if url.contains("tickers?instType=SWAP") {
            envelope(TICKER)
        } else if url.contains("/account/config") {
            envelope(&format!(r#"{{"posMode":"{mode}","acctLv":"{level}"}}"#))
        } else if url.contains(RISK_PATH) {
            envelope(RISK)
        } else if url.contains(POSITIONS) {
            envelope(&rows.join(","))
        } else {
            envelope("")
        };
        h.reply(&action, &body);
    }
    h.login();
    h.settle(rows);
    h
}
const HEDGE: &str = "long_short_mode";
const NET: &str = "net_mode";

#[test]
fn a_full_read_proves_the_list_flat_or_open() {
    assert!(started(HEDGE, &[]).complete());
    assert!(started(HEDGE, &[leg("long", "5")]).complete());
}

#[test]
fn a_flat_accounts_first_entry_keeps_the_list_proven() {
    for (mode, side) in [(HEDGE, "long"), (NET, "net")] {
        let mut h = started(mode, &[]);
        let proofs = h.e.store().positions_undated();
        h.ws(&change(&[leg(side, "1")]));
        assert!(h.complete(), "{mode}");
        assert_eq!(h.open().len(), 1);
        h.ws(&change(&[leg(side, "2")]));
        h.ws(&page(1, true, &[leg(side, "2")]));
        assert!(h.complete(), "{mode}");
        h.ws(&change(&[leg(side, "0")]));
        assert!(h.complete(), "{mode}");
        assert!(h.open().is_empty());
        // A box ends a trade it never saw on a later proof, so a push must not pass for one.
        assert_eq!(h.e.store().positions_undated(), proofs);
    }
}

#[test]
fn an_order_event_during_a_read_does_not_spoil_it() {
    let mut h = started(HEDGE, &[]);
    h.ws(&change(&[leg("long", "bad")]));
    assert!(!h.complete());
    h.read_soon();
    h.ws(r#"{"arg":{"channel":"orders","instType":"SWAP"},"data":[{"instId":"BTC-USDT-SWAP","instType":"SWAP","ordId":"1","ordType":"limit","state":"live","side":"buy","posSide":"long","px":"30000","sz":"1","accFillSz":"0","uTime":"5","cTime":"5"}]}"#);
    h.answer(&[]);
    assert!(h.complete());
}

#[test]
fn a_push_it_cannot_read_ends_the_proof_until_a_full_read() {
    for bad in [
        change(&[leg("long", "bad")]),
        change(&["7".to_owned()]),
        r#"{"arg":{"channel":"positions","instType":"SWAP"}}"#.to_owned(),
    ] {
        let mut h = started(HEDGE, &[leg("long", "5")]);
        h.ws(&bad);
        assert!(!h.complete(), "{bad}");
        h.ws(&change(&[leg("long", "5")]));
        assert!(!h.complete(), "a later clean push does not repair it");
        h.read_soon();
        h.answer(&[leg("long", "5")]);
        assert!(h.complete(), "{bad}");
    }
}

#[test]
fn a_push_on_an_unlisted_market_ends_the_proof_and_is_read_once() {
    let mut h = started(HEDGE, &[]);
    let unlisted = leg("long", "1").replace("BTC-USDT-SWAP", "NEW-USDT-SWAP");
    h.ws(&change(std::slice::from_ref(&unlisted)));
    assert!(!h.complete());
    h.read_soon();
    h.answer(&[unlisted]);
    assert!(!h.complete(), "the read lists it too");
    h.advance(1_000.0);
    assert!(!h.has(POSITIONS), "not read in a loop");
}

#[test]
fn a_read_a_push_overtook_is_followed_by_another() {
    let mut h = started(HEDGE, &[]);
    h.ws(&change(&[leg("long", "bad")]));
    h.read_soon();
    h.ws(&change(&[leg("long", "2")]));
    h.answer(&[]);
    assert_eq!(h.open(), [("BTCUSDT:long".to_owned(), 0.02)]);
    assert!(!h.complete(), "asked before the push");
    h.read_soon();
    h.answer(&[leg("long", "2")]);
    assert!(h.complete());
}

#[test]
fn a_clean_push_during_a_read_keeps_a_proven_list_proven() {
    let mut h = started(HEDGE, &[]);
    h.idle(31_000.0);
    if h.has("/account/config") {
        let config = h.take("/account/config");
        h.reply(
            &config,
            &envelope(r#"{"posMode":"long_short_mode","acctLv":"2"}"#),
        );
    }
    assert!(h.has(POSITIONS), "the 30 s read");
    h.ws(&change(&[leg("long", "2")]));
    h.answer(&[]);
    assert!(h.complete());
    assert_eq!(h.open(), [("BTCUSDT:long".to_owned(), 0.02)]);
}

#[test]
fn a_held_position_missing_from_a_full_push_waits_for_a_read() {
    let mut h = started(HEDGE, &[leg("long", "5"), leg("short", "3")]);
    h.ws(&page(1, true, &[leg("long", "5"), leg("short", "3")]));
    assert!(h.complete());
    h.ws(&page(1, true, &[leg("long", "5")]));
    assert!(!h.complete());
    h.read_soon();
    h.answer(&[leg("long", "5")]);
    assert!(h.complete());
    assert_eq!(h.open().len(), 1);
}

/// The other margin mode's flat row shares the held position's id, so it is no sign of it (TEAL-1313).
#[test]
fn a_flat_row_for_the_other_margin_mode_neither_spoils_nor_supports_the_list() {
    for (mode, side) in [(HEDGE, "long"), (NET, "net")] {
        let isolated = leg(side, "5").replace(r#""cross""#, r#""isolated""#);
        let mut h = started(mode, std::slice::from_ref(&isolated));
        let open = h.open();
        assert_eq!(open.len(), 1);
        h.ws(&change(&[leg(side, "0")]));
        h.ws(&page(1, true, &[isolated.clone(), leg(side, "0")]));
        assert!(h.complete(), "{mode}");
        assert_eq!(h.open(), open);
        h.ws(&page(1, true, &[leg(side, "0")]));
        assert!(!h.complete(), "{mode}: the held position was left out");
        assert_eq!(h.open(), open);
        h.read_soon();
        h.answer(&[]);
        assert!(h.complete(), "{mode}");
        assert!(h.open().is_empty());
    }
}

#[test]
fn a_full_push_is_judged_on_its_last_page_only() {
    let mut h = started(HEDGE, &[leg("long", "5"), leg("short", "3")]);
    h.ws(&page(1, false, &[leg("long", "5")]));
    assert!(h.complete(), "the other may be on the next page");
    h.ws(&page(2, true, &[leg("short", "3")]));
    assert!(h.complete());
    h.ws(&page(1, false, &[leg("long", "5")]));
    h.ws(&page(2, true, &[]));
    assert!(!h.complete());
}

#[test]
fn a_failed_or_partial_read_ends_the_proof() {
    for rows in [
        leg("long", "bad"),
        leg("long", "1").replace("BTC-USDT-SWAP", "NEW-USDT-SWAP"),
        "{".to_owned(),
    ] {
        let mut h = started(HEDGE, &[]);
        h.idle(31_000.0);
        if h.has("/account/config") {
            let config = h.take("/account/config");
            h.reply(
                &config,
                &envelope(r#"{"posMode":"long_short_mode","acctLv":"2"}"#),
            );
        }
        h.answer(std::slice::from_ref(&rows));
        assert!(!h.complete(), "{rows}");
        h.ws(&page(1, true, &[]));
        assert!(!h.complete(), "a push does not repair it");
    }
}

#[test]
fn a_reconnect_ends_the_proof_until_a_later_read_finishes() {
    let mut h = started(HEDGE, &[leg("long", "5")]);
    h.sockets.clear();
    let socket = h.private;
    h.e.handle(h.now, Event::WsClosed { socket, code: 1006 });
    h.pump();
    assert!(!h.complete(), "the stream is down");
    h.advance(1_500.0);
    h.http.clear();
    h.login();
    assert!(!h.complete(), "logged in again, nothing read yet");
    h.ws(&page(1, true, &[leg("long", "5")]));
    assert!(!h.complete(), "a push alone never proves it");
    h.settle(&[leg("long", "5")]);
    assert!(h.complete());
}

/// TEAL-1317: a page that hears "none" cancels the stops of that side, so a list with a hole never says it.
#[test]
fn no_second_position_is_said_again_only_after_a_reconnect_is_read() {
    let cross = leg("net", "5");
    let isolated = cross.replace(r#""cross""#, r#""isolated""#);
    let both = [cross.clone(), isolated];
    let mut h = started(NET, std::slice::from_ref(&cross));
    assert_eq!(h.told(), "[]");
    let drop_stream = |h: &mut H| {
        h.sockets.clear();
        let socket = h.private;
        h.e.handle(h.now, Event::WsClosed { socket, code: 1006 });
        h.pump();
    };
    drop_stream(&mut h);
    assert_eq!(h.told(), "", "the stream is down");
    h.advance(1_500.0);
    h.http.clear();
    h.login();
    assert_eq!(h.told(), "", "logged in again, nothing read yet");
    h.settle(&both);
    assert!(
        h.complete() && h.told().contains("isolated"),
        "{}",
        h.told()
    );
    drop_stream(&mut h);
    assert!(!h.complete(), "not confirmed any more");
    assert!(h.told().contains("isolated"), "but still told");
}

#[test]
fn no_second_position_is_said_only_after_the_last_page() {
    let cross = leg("net", "5");
    let isolated = cross.replace(r#""cross""#, r#""isolated""#);
    let mut h = started(NET, std::slice::from_ref(&cross));
    h.ws(&page(1, false, std::slice::from_ref(&cross)));
    assert!(h.complete());
    assert_eq!(h.told(), "", "the other may be on the next page");
    h.ws(&page(2, true, &[]));
    assert_eq!(h.told(), "[]");
    h.ws(&page(1, false, &[cross]));
    h.ws(&page(2, true, &[isolated]));
    assert!(h.told().contains("isolated"), "{}", h.told());
}

#[test]
fn second_positions_are_told_without_the_account_level() {
    let cross = leg("net", "5");
    let isolated = cross.replace(r#""cross""#, r#""isolated""#);
    let h = started_at(NET, "", &[cross, isolated]);
    assert!(h.told().contains("isolated"), "{}", h.told());
}
