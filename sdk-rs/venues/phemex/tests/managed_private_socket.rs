//! Whole-family adoption controls against identifiable native private production.
#[path = "support/mod.rs"]
mod support;
use safe_cex_engine::model::{MarginType, OrderStatus, Position, PositionMode, PositionSide};
use safe_cex_engine::{Action, Engine, Event, HttpRequest, Response, SocketChannel, SocketId};
use safe_cex_engine::{Command, RequestId, TimerId};
use safe_cex_venue_phemex::PhemexPerpetuals;
use std::collections::HashMap;
use support::Options;

const NOW: f64 = 1_700_000_000_000.;
const PRODUCTS: &str = r#"{"code":0,"data":{"perpProductsV2":[{"symbol":"BTCUSDT","type":"PerpetualV2","settleCurrency":"USDT","baseCurrency":"BTC","quoteCurrency":"USDT","qtyStepSize":"0.001","tickSize":"0.1","maxOrderQtyRq":"1000","maxLeverage":"100"},{"symbol":"ETHUSDT","type":"PerpetualV2","settleCurrency":"USDT","baseCurrency":"ETH","quoteCurrency":"USDT","qtyStepSize":"0.001","tickSize":"0.1","maxOrderQtyRq":"1000","maxLeverage":"100"}]}}"#;
const DAILY: &str = r#"{"result":[{"symbol":"BTCUSDT","bidRp":"69999","askRp":"70001","lastRp":"70000","markRp":"70000","indexRp":"70000","openRp":"69000","openInterestRv":"100","fundingRateRr":"0","volumeRq":"10"}]}"#;
const AUTHED: &str = r#"{"id":999,"error":null,"result":{"status":"success"}}"#;
const PONG: &str = r#"{"id":1201,"error":null,"result":"pong"}"#;
const ORDER: &str = r#"{"orderID":"one","symbol":"BTCUSDT","side":"Buy","posSide":"Merged","ordType":"Limit","ordStatus":"New","orderQty":"0.3","cumQty":"0","leavesQty":"0.3","priceRp":"69000","timeInForce":"PostOnly","transactTimeNs":1700000000000000001}"#;

fn snapshot(sequence: u64) -> String {
    format!(r#"{{"type":"snapshot","sequence":{sequence},"orders_p":[{ORDER}]}}"#)
}

fn replaced_out_order() -> String {
    ORDER.replace(
        r#""ordStatus":"New""#,
        r#""ordStatus":"Canceled","execStatus":"ReplaceToCanceled""#,
    )
}

const CANCELLED: &str = r#"{"code":0,"data":{"orderID":"one","ordStatus":"Canceled"}}"#;

fn protected_long(e: &mut Engine<PhemexPerpetuals>) {
    e.store_mut().update_ticker("BTCUSDT", |t| {
        t.mark = 69_000.;
        t.last = 69_000.;
        t.index = 69_000.;
    });
    e.store_mut().set_positions(vec![Position {
        id: "BTCUSDT".into(),
        symbol: "BTCUSDT".into(),
        side: PositionSide::Long,
        entry_price: 70000.,
        notional: 34500.,
        leverage: 10.,
        margin_type: Some(MarginType::Cross),
        position_mode: Some(PositionMode::Oneway),
        unrealized_pnl: 0.,
        realized_pnl: None,
        contracts: 0.5,
        liquidation_price: 0.,
        margin_size: None,
        last_update: None,
    }]);
}

struct Harness {
    e: Engine<PhemexPerpetuals>,
    now: f64,
    timers: HashMap<TimerId, f64>,
    http: Vec<HttpRequest>,
    private: Vec<SocketId>,
    public: Vec<SocketId>,
    sent: Vec<(SocketId, String)>,
    closed: Vec<SocketId>,
    /// `orders.unreadable` / `orders.readable` notices, with their `orderId`.
    unreadable: Vec<(&'static str, String)>,
}

impl Harness {
    fn new() -> Self {
        Self::with_policy(safe_cex_engine::PublicFeedPolicy::Direct)
    }
    fn with_policy(policy: safe_cex_engine::PublicFeedPolicy) -> Self {
        let mut h = Self {
            e: support::engine(Options {
                key: Some("key".into()),
                secret: Some("secret".into()),
                ..Options::default()
            }),
            now: NOW,
            timers: HashMap::new(),
            http: vec![],
            private: vec![],
            public: vec![],
            sent: vec![],
            closed: vec![],
            unreadable: vec![],
        };
        h.e.set_public_feed_policy(policy).unwrap();
        h.e.start(NOW);
        h.collect();
        h.respond("products", PRODUCTS);
        h.respond("24hr/all", DAILY);
        let usdt = r#"{"code":0,"data":{"account":{"currency":"USDT","accountBalanceRv":"1000","totalUsedBalanceRv":"0"},"positions":[]}}"#;
        h.respond("currency=USDT", usdt);
        h.respond(
            "currency=USDC",
            &usdt.replace("\"USDT\"", "\"USDC\"").replace("1000", "200"),
        );
        assert_eq!(h.private.len(), 1);
        h
    }
    fn collect(&mut self) {
        for action in safe_cex_engine::test_support::prepared_actions(&mut self.e, self.now) {
            match action {
                Action::SetTimer { timer, at_ms } => {
                    self.timers.insert(timer, at_ms);
                }
                Action::ClearTimer { timer } => {
                    self.timers.remove(&timer);
                }
                Action::Http(request) => self.http.push(request),
                Action::WsConnect {
                    socket,
                    channel: Some(SocketChannel::Private),
                    ..
                } => self.private.push(socket),
                Action::WsConnect { socket, .. } => self.public.push(socket),
                Action::WsSend { socket, text } => self.sent.push((socket, text)),
                Action::WsClose { socket } if self.private.contains(&socket) => {
                    self.closed.push(socket)
                }
                Action::Notice(safe_cex_engine::Notice::Event(event))
                    if event.code.starts_with("orders.unreadable")
                        || event.code.starts_with("orders.readable") =>
                {
                    let id = event
                        .fields
                        .iter()
                        .find(|(name, _)| *name == "orderId")
                        .and_then(|(_, value)| value.as_str())
                        .unwrap_or_default()
                        .to_owned();
                    self.unreadable.push((event.code, id));
                }
                _ => {}
            }
        }
    }
    fn event(&mut self, event: Event<'_>) {
        self.e.handle(self.now, event);
        self.collect();
    }
    fn respond(&mut self, query: &str, body: &str) {
        let id: RequestId = self
            .http
            .iter()
            .rev()
            .find(|r| r.url.contains(query))
            .unwrap()
            .id;
        self.event(Event::HttpResponse {
            request: id,
            response: Response {
                status: 200,
                headers: "",
                body,
            },
        });
    }
    fn socket(&self) -> SocketId {
        *self.private.last().unwrap()
    }
    fn open(&mut self) {
        let socket = self.socket();
        self.event(Event::WsOpened { socket });
    }
    fn message(&mut self, text: &str) {
        let socket = self.socket();
        self.event(Event::WsMessage { socket, text });
    }
    fn advance(&mut self, until: f64) {
        while let Some((&timer, &at)) = self
            .timers
            .iter()
            .filter(|(_, at)| **at <= until)
            .min_by(|a, b| a.1.total_cmp(b.1))
        {
            self.now = at;
            self.timers.remove(&timer);
            self.event(Event::TimerFired { timer });
        }
        self.now = until;
    }
    fn sent_to(&self, socket: SocketId, needle: &str) -> usize {
        self.sent
            .iter()
            .filter(|(s, text)| *s == socket && text.contains(needle))
            .count()
    }
}

#[test]
fn accepted_open_preserves_auth_wire_and_defers_ping_until_login() {
    let mut h = Harness::new();
    let socket = h.socket();
    h.open();
    let sent: Vec<_> = h
        .sent
        .iter()
        .filter(|(s, _)| *s == socket)
        .map(|(_, s)| s)
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0],
        r#"{"method":"user.auth","params":["API","key","46a48d7b73f809f511182a4807f8301321bf3efe6f397c40f50b393e649a1419",1700000060],"id":999}"#
    );
    h.message(AUTHED);
    let sent: Vec<_> = h
        .sent
        .iter()
        .filter(|(s, _)| *s == socket)
        .map(|(_, text)| text.as_str())
        .collect();
    assert_eq!(sent.len(), 3);
    assert_eq!(
        sent[1],
        r#"{"id":1202,"method":"aop_p.subscribe","params":[]}"#
    );
    assert_eq!(sent[2], r#"{"id":1201,"method":"server.ping","params":[]}"#);
}

#[test]
fn accepted_current_snapshot_keeps_native_financial_result() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    let order =
        h.e.store()
            .order("one")
            .expect("live native snapshot publishes");
    assert_eq!(order.symbol, "BTCUSDT");
    assert_eq!(order.price, 69000.);
    assert_eq!(order.status, safe_cex_engine::model::OrderStatus::Open);
    assert!(h.e.store().loaded().orders);
}

#[test]
fn duplicate_private_open_never_replays_login_or_ping() {
    let mut h = Harness::new();
    let socket = h.socket();
    h.open();
    let previous = h.sent.len();
    h.now = NOW + 1.;
    h.open();
    assert_eq!(
        h.sent.len(),
        previous,
        "duplicate private open cannot release another login/ping"
    );
    assert_eq!(h.sent_to(socket, "user.auth"), 1);
}

#[test]
fn expired_private_connect_cannot_release_login() {
    let mut h = Harness::new();
    let socket = h.socket();
    h.now = NOW + 15_000.;
    h.open();
    assert_eq!(
        h.sent_to(socket, "user.auth"),
        0,
        "late open cannot revive expired private connect"
    );
    assert!(h.closed.contains(&socket));
}

#[test]
fn duplicate_auth_ack_never_replays_aop_subscription() {
    let mut h = Harness::new();
    let socket = h.socket();
    h.open();
    h.message(AUTHED);
    h.now = NOW + 1.;
    h.message(AUTHED);
    assert_eq!(
        h.sent_to(socket, "aop_p.subscribe"),
        1,
        "one native AOP subscription per accepted epoch"
    );
}

#[test]
fn snapshot_at_connect_deadline_cannot_publish_without_watchdog_delivery() {
    let mut h = Harness::new();
    let socket = h.socket();
    h.now = NOW + 4_000.;
    h.open();
    h.message(AUTHED);
    h.now = NOW + 19_999.;
    h.message(PONG);
    h.now = NOW + 20_000.;
    h.message(&snapshot(1));
    assert!(
        h.e.store().order("one").is_none(),
        "connect-origin snapshot barrier expires at equality before native publication"
    );
    assert!(h.closed.contains(&socket));
}

#[test]
fn order_after_idle_expiry_cannot_publish_without_watchdog_delivery() {
    let mut h = Harness::new();
    let socket = h.socket();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    h.now = NOW + 12_500.;
    h.message(
        &snapshot(2)
            .replace("snapshot", "incremental")
            .replace("one", "late"),
    );
    assert!(
        h.e.store().order("late").is_none(),
        "expired native financial ingress must not publish"
    );
    assert!(h.closed.contains(&socket));
}

#[test]
fn pong_at_idle_deadline_cannot_revive_expired_private_epoch() {
    let mut h = Harness::new();
    let socket = h.socket();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    h.now = NOW + 12_500.;
    h.message(PONG);
    assert!(
        h.closed.contains(&socket),
        "late pong must retire an expired private epoch before liveness refresh"
    );
}

#[test]
fn auth_ack_and_pongs_preserve_native_connect_origin_snapshot_deadline() {
    let mut h = Harness::new();
    let socket = h.socket();
    h.advance(NOW + 4_000.);
    h.open();
    h.message(AUTHED);
    for delta in [8_000., 12_000., 16_000., 19_999.] {
        h.advance(NOW + delta);
        h.message(PONG);
    }
    assert!(h.closed.is_empty());
    h.advance(NOW + 20_000.);
    assert_eq!(h.closed, [socket]);
}

#[test]
fn malformed_snapshot_cannot_discharge_native_snapshot_deadline() {
    let mut h = Harness::new();
    let socket = h.socket();
    h.advance(NOW + 4_000.);
    h.open();
    h.message(AUTHED);
    h.message(r#"{"type":"snapshot","sequence":1,"orders_p":{}}"#);
    assert!(!h.e.store().loaded().orders);
    for delta in [8_000., 12_000., 16_000., 19_999.] {
        h.advance(NOW + delta);
        h.message(PONG);
    }
    h.advance(NOW + 20_000.);
    assert_eq!(h.closed, [socket]);
}

#[test]
fn positions_or_accounts_only_snapshot_does_not_complete_orders_snapshot_barrier() {
    for body in [
        r#"{"type":"snapshot","sequence":1,"positions_p":[]}"#,
        r#"{"type":"snapshot","sequence":1,"accounts_p":[]}"#,
    ] {
        let mut h = Harness::new();
        let socket = h.socket();
        h.advance(NOW + 4_000.);
        h.open();
        h.message(AUTHED);
        h.message(body);
        for delta in [8_000., 12_000., 16_000., 19_999.] {
            h.advance(NOW + delta);
            h.message(PONG);
        }
        assert!(h.closed.is_empty());
        h.advance(NOW + 20_000.);
        assert_eq!(
            h.closed,
            [socket],
            "non-orders snapshot cannot discharge the native barrier: {body}"
        );
    }
}

#[test]
fn an_unsafe_first_snapshot_preserves_newer_rows_until_the_next_covering_snapshot() {
    let mut h = Harness::new();
    h.advance(NOW + 4_000.);
    let first = h.socket();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1).replace("snapshot", "incremental"));
    assert!(h.e.store().order("one").is_some());
    h.now = NOW + 4_001.;
    h.message(r#"{"type":"snapshot","sequence":2,"orders_p":[]}"#);
    assert!(
        h.e.store().order("one").is_some(),
        "accepted conflicting snapshot preserves the newer native order"
    );
    assert!(h.e.store().loaded().orders && h.e.store().loaded().orders_stale);
    h.advance(NOW + 8_000.);
    assert!(
        h.closed.is_empty(),
        "a conflicting snapshot ends the native barrier before the freshness retry"
    );
    assert_eq!(h.e.store().order("one").unwrap().price, 69000.);
    h.advance(NOW + 14_000.);
    assert_ne!(h.socket(), first);
    h.open();
    h.message(AUTHED);
    h.message(r#"{"type":"snapshot","sequence":1,"orders_p":[]}"#);
    assert!(!h.e.store().loaded().orders_stale);
    assert!(h.e.store().order("one").is_none());
}

#[test]
fn an_unrecognized_working_order_keeps_the_snapshot_stale_until_a_retry() {
    let mut h = Harness::new();
    h.advance(NOW + 4_000.);
    let first = h.socket();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    assert!(!h.e.store().loaded().orders_stale);

    h.event(Event::WsClosed {
        socket: first,
        code: 1006,
    });
    h.advance(NOW + 10_000.);
    let replacement = h.socket();
    assert_ne!(replacement, first);
    h.open();
    h.message(AUTHED);
    let incomplete = snapshot(1)
        .replace("one", "unread-stop")
        .replace("Limit", "Stop")
        .replace("New", "UntriggeredV2");
    h.message(&incomplete);
    assert!(h.e.store().order("unread-stop").is_none());
    assert!(
        h.e.store().loaded().orders_stale,
        "an unreadable stop can still rest"
    );
    assert!(
        h.e.store().order("one").is_none(),
        "the snapshot names every working order, and not this one"
    );

    // TEAL-935: a new snapshot would list the same unreadable stop, so the stream is kept.
    keep_alive(&mut h, NOW + 120_000.);
    assert_eq!(
        h.socket(),
        replacement,
        "no refresh while the unreadable stop rests"
    );
    assert!(h.e.store().loaded().orders_stale);
    // The stop ends: one refresh brings a covering snapshot.
    let ended = at_version(ORDER, 2)
        .replace("one", "unread-stop")
        .replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{ended}]}}"#
    ));
    keep_alive(&mut h, NOW + 140_000.);
    assert_ne!(
        h.socket(),
        replacement,
        "the ended stop no longer holds the stream"
    );
    h.open();
    h.message(AUTHED);
    h.message(r#"{"type":"snapshot","sequence":1,"orders_p":[]}"#);
    assert!(!h.e.store().loaded().orders_stale);
    assert!(h.e.store().order("one").is_none());
}

/// Advances to `until` in steps, answering the server so only an order snapshot retry can
/// replace the private socket.
fn keep_alive(h: &mut Harness, until: f64) {
    while h.now < until {
        let next = (h.now + 1_000.).min(until);
        h.advance(next);
        if !h.closed.contains(&h.socket()) {
            h.message(PONG);
        }
    }
}

fn unreadable_working(version: u64) -> String {
    at_version(ORDER, version)
        .replace("one", "unread-stop")
        .replace("Limit", "Stop")
        .replace("New", "UntriggeredV2")
}

/// CodeRabbit (#4482): an unreadable working row older than the order's native version is
/// history, so it neither pauses a current list nor raises a notice.
#[test]
fn a_superseded_unreadable_working_row_cannot_pause_a_current_list() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    let newer = at_version(ORDER, 5)
        .replace("one", "unread-stop")
        .replace("Limit", "Stop")
        .replace("New", "Untriggered");
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{newer}]}}"#
    ));
    assert!(
        h.e.store().order("unread-stop").is_some(),
        "readable stop stored"
    );
    let older = unreadable_working(3);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":3,"orders_p":[{older}]}}"#
    ));
    assert!(
        !h.e.store().loaded().orders_stale,
        "an older row made the list stale"
    );
    assert!(h.unreadable.is_empty(), "{:?}", h.unreadable);
}

/// CodeRabbit (#4482): a reconnect snapshot's versionless unreadable cancel cannot end a known
/// versioned order, since it cannot prove it covers that version.
#[test]
fn a_versionless_unreadable_cancel_in_a_snapshot_cannot_end_a_known_order() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    h.event(Event::WsClosed {
        socket: h.socket(),
        code: 1006,
    });
    h.advance(NOW + 10_000.);
    h.open();
    h.message(AUTHED);
    let canceled = ORDER
        .replace(r#","transactTimeNs":1700000000000000001"#, "")
        .replace("Limit", "FutureKind")
        .replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{canceled}]}}"#
    ));
    assert_eq!(h.e.store().order("one").unwrap().status, OrderStatus::Open);
    assert!(h.e.store().loaded().orders_stale);
    let moved = ORDER
        .replace("1700000000000000001", "1700000000000000002")
        .replace("69000", "69100");
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{moved}]}}"#
    ));
    let order = h.e.store().order("one").unwrap();
    assert_eq!((order.status, order.price), (OrderStatus::Open, 69100.));
}

/// TEAL-935: one notice per unreadable working order, cleared once a row ends it or reads.
#[test]
fn an_unreadable_working_order_is_told_once_and_cleared_when_it_ends() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    for (sequence, version) in [(2, 2), (3, 3)] {
        let row = unreadable_working(version);
        h.message(&format!(
            r#"{{"type":"incremental","sequence":{sequence},"orders_p":[{row}]}}"#
        ));
    }
    assert_eq!(
        h.unreadable,
        [("orders.unreadable", "unread-stop".to_owned())],
        "told once, however often it is seen"
    );
    let ended = at_version(ORDER, 4)
        .replace("one", "unread-stop")
        .replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":4,"orders_p":[{ended}]}}"#
    ));
    assert_eq!(
        h.unreadable,
        [
            ("orders.unreadable", "unread-stop".to_owned()),
            ("orders.readable", "unread-stop".to_owned())
        ]
    );
}

/// TEAL-935: a readable row of the same order clears its notice too.
#[test]
fn an_unreadable_order_that_becomes_readable_clears_its_notice() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    let row = unreadable_working(2);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{row}]}}"#
    ));
    let readable = at_version(ORDER, 3).replace("one", "unread-stop");
    h.message(&format!(
        r#"{{"type":"incremental","sequence":3,"orders_p":[{readable}]}}"#
    ));
    assert_eq!(h.unreadable.last().unwrap().0, "orders.readable");
    assert!(h.e.store().order("unread-stop").is_some());
}

/// TEAL-935: a snapshot that no longer lists a told unreadable order clears its notice.
#[test]
fn a_snapshot_without_the_unreadable_order_clears_its_notice() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    let row = unreadable_working(1);
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{row}]}}"#
    ));
    assert_eq!(
        h.unreadable,
        [("orders.unreadable", "unread-stop".to_owned())]
    );
    h.event(Event::WsClosed {
        socket: h.socket(),
        code: 1006,
    });
    h.advance(h.now + 10_000.);
    h.open();
    h.message(AUTHED);
    h.message(r#"{"type":"snapshot","sequence":1,"orders_p":[]}"#);
    assert_eq!(h.unreadable.len(), 2);
    assert_eq!(
        h.unreadable[1],
        ("orders.readable", "unread-stop".to_owned())
    );
    assert!(!h.e.store().loaded().orders_stale);
}

#[test]
fn an_unknown_status_on_an_uncatalogued_linear_order_cannot_prove_coverage() {
    let mut h = Harness::new();
    let first = h.socket();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    assert!(!h.e.store().loaded().orders_stale);
    h.event(Event::WsClosed {
        socket: first,
        code: 1006,
    });
    h.advance(NOW + 10_000.);
    assert_ne!(h.socket(), first);
    h.open();
    h.message(AUTHED);
    h.message(
        &snapshot(1)
            .replace("BTCUSDT", "OTHERUSDT")
            .replace("New", "UntriggeredV2"),
    );
    assert!(h.e.store().loaded().orders_stale);
    assert!(h.e.store().order("one").is_some());
    h.message(r#"{"type":"snapshot","sequence":1,"orders_p":[]}"#);
    assert!(!h.e.store().loaded().orders_stale);
    assert!(h.e.store().order("one").is_none());
}

#[test]
fn an_unmatched_replace_row_cannot_cover_the_order_book() {
    for symbol in ["BTCUSDT", "OTHERUSDT"] {
        let mut h = Harness::new();
        h.open();
        h.message(AUTHED);
        h.message(r#"{"type":"snapshot","sequence":1,"orders_p":[]}"#);
        assert!(!h.e.store().loaded().orders_stale);
        let first = h.socket();
        h.event(Event::WsClosed {
            socket: first,
            code: 1006,
        });
        h.advance(NOW + 10_000.);
        h.open();
        h.message(AUTHED);
        let replaced = replaced_out_order().replace("BTCUSDT", symbol);
        h.message(&format!(
            r#"{{"type":"snapshot","sequence":1,"orders_p":[{replaced}]}}"#
        ));
        assert!(
            h.e.store().loaded().orders_stale,
            "the replaced {symbol} order may still rest"
        );
        assert!(h.e.store().order("one").is_none());
    }
}

#[test]
fn a_working_successor_in_the_same_snapshot_covers_the_replace() {
    let replaced = replaced_out_order();
    let successor = ORDER.replace(
        r#""ordStatus":"New""#,
        r#""ordStatus":"New","execStatus":"ReAdded""#,
    );
    for rows in [
        format!("{replaced},{successor}"),
        format!("{successor},{replaced}"),
    ] {
        let mut h = Harness::new();
        h.open();
        h.message(AUTHED);
        h.message(&format!(
            r#"{{"type":"snapshot","sequence":1,"orders_p":[{rows}]}}"#
        ));
        assert!(h.e.store().loaded().orders && !h.e.store().loaded().orders_stale);
        assert!(h.e.store().order("one").is_some());
    }
}

/// The live row of a refused replace: the order's id, Rejected, with no order type (TEAL-1158).
fn refused_replace(version: u64) -> String {
    at_version(ORDER, version).replace(
        r#""ordType":"Limit","ordStatus":"New""#,
        r#""ordStatus":"Rejected","execStatus":"ReplaceRejected""#,
    )
}

/// The order rests on unchanged, so no successor row follows and nothing is stale.
#[test]
fn a_refused_replace_keeps_the_live_list_current_and_the_stream_open() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    let first = h.socket();
    let refused = refused_replace(2);
    assert!(refused.contains("ReplaceRejected"));
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{refused}]}}"#
    ));
    assert!(!h.e.store().loaded().orders_stale);
    keep_alive(&mut h, NOW + 60_000.);
    assert_eq!(h.socket(), first, "a refused edit never reconnects");
    let order = h.e.store().order("one").unwrap();
    assert_eq!((order.status, order.price), (OrderStatus::Open, 69000.));
}

#[test]
fn a_refused_replace_after_a_finished_one_does_not_hide_its_successor() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    let marker = at_version(&replaced_out_order(), 2);
    let successor = at_version(ORDER, 3)
        .replace(
            r#""ordStatus":"New""#,
            r#""ordStatus":"New","execStatus":"ReAdded""#,
        )
        .replace("69000", "69100");
    let refused = refused_replace(4);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{marker},{successor},{refused}]}}"#
    ));
    assert!(!h.e.store().loaded().orders_stale);
    let order = h.e.store().order("one").unwrap();
    assert_eq!((order.status, order.price), (OrderStatus::Open, 69100.));
}

/// A reconnect snapshot showing only the refusal of a known order cannot drop that order.
#[test]
fn a_snapshot_with_only_a_refused_replace_keeps_the_order_and_stays_stale() {
    let refused = refused_replace(2);
    for (rows, stale) in [
        (refused.clone(), true),
        (format!("{ORDER},{refused}"), false),
        (format!("{refused},{ORDER}"), false),
    ] {
        let mut h = Harness::new();
        h.open();
        h.message(AUTHED);
        h.message(&snapshot(1));
        h.event(Event::WsClosed {
            socket: h.socket(),
            code: 1006,
        });
        h.advance(NOW + 10_000.);
        h.open();
        h.message(AUTHED);
        h.message(&format!(
            r#"{{"type":"snapshot","sequence":1,"orders_p":[{rows}]}}"#
        ));
        assert_eq!(h.e.store().loaded().orders_stale, stale, "{rows}");
        let order = h.e.store().order("one").unwrap();
        assert_eq!((order.status, order.price), (OrderStatus::Open, 69000.));
    }
}

#[test]
fn an_ordinary_cancel_at_the_replace_timestamp_is_ambiguous() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    let replaced = replaced_out_order();
    let cancel = ORDER.replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{replaced},{cancel}]}}"#
    ));
    assert!(h.e.store().loaded().orders_stale);
}

#[test]
fn a_replacement_marker_outlives_a_retry_that_only_lists_its_predecessor() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    h.event(Event::WsClosed {
        socket: h.socket(),
        code: 1006,
    });
    h.advance(NOW + 10_000.);
    h.open();
    h.message(AUTHED);
    let replaced = replaced_out_order().replace("1700000000000000001", "1700000000000000002");
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{replaced}]}}"#
    ));
    assert!(h.e.store().loaded().orders_stale);
    let second = h.socket();
    h.advance(NOW + 20_000.);
    assert_ne!(h.socket(), second);
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    assert!(
        h.e.store().loaded().orders_stale,
        "the retry must remember the replacement marker"
    );
    let third = h.socket();
    h.advance(NOW + 34_000.);
    assert_ne!(h.socket(), third);
    h.open();
    h.message(AUTHED);
    let confirmed = snapshot(1)
        .replace("1700000000000000001", "1700000000000000003")
        .replace("69000", "69100");
    h.message(&confirmed);
    assert!(!h.e.store().loaded().orders_stale);
    assert_eq!(h.e.store().order("one").unwrap().price, 69100.);
}

#[test]
fn a_versionless_reconnect_row_cannot_replace_a_known_native_order() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    h.event(Event::WsClosed {
        socket: h.socket(),
        code: 1006,
    });
    h.advance(NOW + 10_000.);
    h.open();
    h.message(AUTHED);
    let canceled = ORDER
        .replace(r#","transactTimeNs":1700000000000000001"#, "")
        .replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"snapshot","timestamp":1700000000000000005,"sequence":1,"orders_p":[{canceled}]}}"#
    ));
    assert!(h.e.store().loaded().orders_stale);
    assert_eq!(h.e.store().order("one").unwrap().status, OrderStatus::Open);
}

#[test]
fn an_incremental_replace_marker_still_guards_the_next_snapshot() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    let replaced = replaced_out_order().replace("1700000000000000001", "1700000000000000002");
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{replaced}]}}"#
    ));
    assert!(h.e.store().loaded().orders_stale);
    h.event(Event::WsClosed {
        socket: h.socket(),
        code: 1006,
    });
    h.advance(NOW + 10_000.);
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    assert!(h.e.store().loaded().orders_stale);
    assert_eq!(h.e.store().order("one").unwrap().price, 69000.);
}

#[test]
fn an_incremental_packet_time_does_not_outrank_a_native_order_version() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    let row = ORDER.replace(r#","transactTimeNs":1700000000000000001"#, "");
    h.message(&format!(
        r#"{{"type":"incremental","timestamp":1700000000000000005,"sequence":2,"orders_p":[{row}]}}"#
    ));
    h.event(Event::WsClosed {
        socket: h.socket(),
        code: 1006,
    });
    h.advance(NOW + 10_000.);
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    assert!(!h.e.store().loaded().orders_stale);
    assert_eq!(h.e.store().order("one").unwrap().status, OrderStatus::Open);
}

#[test]
fn an_older_same_order_row_cannot_cover_a_later_replacement() {
    for status in ["New", "Canceled"] {
        let mut h = Harness::new();
        h.open();
        h.message(AUTHED);
        let replaced = replaced_out_order().replace("1700000000000000001", "1700000000000000002");
        let older = ORDER.replace(
            r#""ordStatus":"New""#,
            &format!(r#""ordStatus":"{status}""#),
        );
        h.message(&format!(
            r#"{{"type":"snapshot","sequence":1,"orders_p":[{replaced},{older}]}}"#
        ));
        assert!(
            h.e.store().loaded().orders_stale,
            "the older {status} row cannot prove the replacement settled"
        );
        assert!(h.e.store().order("one").is_none());
    }
}

#[test]
fn an_out_of_order_snapshot_uses_the_latest_native_revision_of_a_replacement() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    let older_terminal = ORDER.replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    let replaced = replaced_out_order().replace("1700000000000000001", "1700000000000000002");
    let successor = ORDER
        .replace("1700000000000000001", "1700000000000000003")
        .replace(
            r#""ordStatus":"New""#,
            r#""ordStatus":"New","execStatus":"ReAdded""#,
        )
        .replace("69000", "69100");
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{older_terminal},{successor},{replaced}]}}"#
    ));
    assert!(h.e.store().loaded().orders && !h.e.store().loaded().orders_stale);
    assert_eq!(h.e.store().order("one").unwrap().price, 69100.);
}

#[test]
fn a_newer_unreadable_row_keeps_the_replacement_unproven() {
    for previous_status in ["New", "Canceled"] {
        for details in [
            r#""ordType":"Stop","ordStatus":"UntriggeredV2""#,
            r#""ordType":"FutureStop","ordStatus":"Canceled""#,
        ] {
            let mut h = Harness::new();
            h.open();
            h.message(AUTHED);
            let replaced = replaced_out_order();
            let successor = ORDER
                .replace("1700000000000000001", "1700000000000000002")
                .replace(
                    r#""ordStatus":"New""#,
                    &format!(r#""ordStatus":"{previous_status}""#),
                );
            let unreadable = ORDER
                .replace("1700000000000000001", "1700000000000000003")
                .replace(r#""ordType":"Limit","ordStatus":"New""#, details);
            h.message(&format!(
                r#"{{"type":"snapshot","sequence":1,"orders_p":[{replaced},{successor},{unreadable}]}}"#
            ));
            assert!(h.e.store().loaded().orders_stale);
            assert!(h.e.store().order("one").is_none());
        }
    }
}

#[test]
fn the_snapshot_timestamp_does_not_prove_which_replacement_row_is_newer() {
    let replaced = replaced_out_order();
    let replaced_without_version = replaced.replace(r#","transactTimeNs":1700000000000000001"#, "");
    let successor_without_version = ORDER.replace(r#","transactTimeNs":1700000000000000001"#, "");
    for (marker, successor) in [
        (replaced.as_str(), successor_without_version.as_str()),
        (replaced_without_version.as_str(), ORDER),
    ] {
        let mut h = Harness::new();
        h.open();
        h.message(AUTHED);
        h.message(&format!(
            r#"{{"type":"snapshot","timestamp":1700000000000000005,"sequence":1,"orders_p":[{marker},{successor}]}}"#
        ));
        assert!(h.e.store().loaded().orders_stale);
        assert!(h.e.store().order("one").is_none());
    }
}

#[test]
fn an_older_snapshot_cannot_drop_a_known_newer_order() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    let current = snapshot(1).replace("1700000000000000001", "1700000000000000002");
    h.message(&current);
    assert!(!h.e.store().loaded().orders_stale);
    let first = h.socket();
    h.event(Event::WsClosed {
        socket: first,
        code: 1006,
    });
    h.advance(NOW + 10_000.);
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1).replace("69000", "68900"));
    assert!(h.e.store().loaded().orders_stale);
    assert_eq!(h.e.store().order("one").unwrap().price, 69000.);
    let second = h.socket();
    h.advance(NOW + 20_000.);
    assert_ne!(h.socket(), second);
    h.open();
    h.message(AUTHED);
    h.message(
        &current
            .replace("1700000000000000002", "1700000000000000003")
            .replace("69000", "69100"),
    );
    assert!(!h.e.store().loaded().orders_stale);
    assert_eq!(h.e.store().order("one").unwrap().price, 69100.);
}

#[test]
fn competing_incremental_successors_do_not_finish_an_order() {
    let replaced = replaced_out_order().replace("1700000000000000001", "1700000000000000002");
    let working = ORDER.replace("1700000000000000001", "1700000000000000003");
    let canceled = working.replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    let fill = ORDER.replace(
        r#""ordStatus":"New""#,
        r#""ordStatus":"PartiallyFilled","execStatus":"MakerFill","execID":"replacement-fill","execQty":"0.1","execPriceRp":"69000""#,
    );
    for rows in [
        format!("{replaced},{fill},{canceled},{working}"),
        format!("{replaced},{fill},{working},{canceled}"),
    ] {
        let mut h = Harness::new();
        h.open();
        h.message(AUTHED);
        h.message(&snapshot(1));
        h.message(&format!(
            r#"{{"type":"incremental","sequence":2,"orders_p":[{rows}]}}"#
        ));
        assert!(h.e.store().loaded().orders_stale);
        assert_eq!(h.e.store().order("one").unwrap().status, OrderStatus::Open);
        let fills = safe_cex_engine::wire::fills(h.e.take_frame(h.now).unwrap()).unwrap();
        assert_eq!(fills[0].id.as_deref(), Some("replacement-fill"));
    }
}

#[test]
fn a_newer_unreadable_incremental_order_cannot_apply_an_older_cancel() {
    let replaced = replaced_out_order().replace("1700000000000000001", "1700000000000000002");
    let canceled = ORDER
        .replace("1700000000000000001", "1700000000000000003")
        .replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    let unreadable = canceled
        .replace("1700000000000000003", "1700000000000000004")
        .replace(r#""ordType":"Limit""#, r#""ordType":"FutureStop""#);
    for rows in [
        format!("{replaced},{canceled},{unreadable}"),
        format!("{replaced},{unreadable},{canceled}"),
    ] {
        let mut h = Harness::new();
        h.open();
        h.message(AUTHED);
        h.message(&snapshot(1));
        h.message(&format!(
            r#"{{"type":"incremental","sequence":2,"orders_p":[{rows}]}}"#
        ));
        assert!(h.e.store().loaded().orders_stale);
        assert_eq!(h.e.store().order("one").unwrap().status, OrderStatus::Open);
        h.event(Event::WsClosed {
            socket: h.socket(),
            code: 1006,
        });
        h.advance(NOW + 10_000.);
        h.open();
        h.message(AUTHED);
        let successor = snapshot(1)
            .replace("1700000000000000001", "1700000000000000005")
            .replace("69000", "69100");
        h.message(&successor);
        assert!(!h.e.store().loaded().orders_stale);
        assert_eq!(h.e.store().order("one").unwrap().price, 69100.);
    }
}

#[test]
fn a_covering_snapshot_never_keeps_an_order_it_reports_cancelled() {
    let versionless = ORDER.replace(r#","transactTimeNs":1700000000000000001"#, "");
    for prior in [ORDER.to_string(), versionless] {
        let mut h = Harness::new();
        h.open();
        h.message(AUTHED);
        h.message(&format!(
            r#"{{"type":"snapshot","sequence":1,"orders_p":[{prior}]}}"#
        ));
        assert_eq!(h.e.store().order("one").unwrap().status, OrderStatus::Open);
        h.event(Event::WsClosed {
            socket: h.socket(),
            code: 1006,
        });
        h.advance(NOW + 10_000.);
        h.open();
        h.message(AUTHED);
        let canceled = prior
            .replace("Limit", "FutureKind")
            .replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
        h.message(&format!(
            r#"{{"type":"snapshot","sequence":1,"orders_p":[{canceled}]}}"#
        ));
        let open =
            h.e.store()
                .order("one")
                .is_some_and(|order| order.status == OrderStatus::Open);
        assert!(!open, "a snapshot that reports the order cancelled ends it");
        assert!(
            !h.e.store().loaded().orders_stale,
            "the cancelled row covers the order"
        );
    }
}

/// CodeRabbit (#4482): a finished row of unreadable type ends an order a cancel left Canceling.
#[test]
fn an_unreadable_cancel_ends_an_order_already_canceling() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    h.e.store_mut()
        .set_order_status("one", OrderStatus::Canceling);
    let canceled = ORDER
        .replace("1700000000000000001", "1700000000000000002")
        .replace("Limit", "FutureKind")
        .replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{canceled}]}}"#
    ));
    assert_eq!(
        h.e.store().order("one").unwrap().status,
        OrderStatus::Canceled
    );
}

#[test]
fn an_incremental_cancel_of_unreadable_type_cannot_leave_the_order_current() {
    let canceled = ORDER
        .replace("1700000000000000001", "1700000000000000002")
        .replace("Limit", "FutureKind")
        .replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    assert!(!h.e.store().loaded().orders_stale);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{canceled}]}}"#
    ));
    let open =
        h.e.store()
            .order("one")
            .is_some_and(|order| order.status == OrderStatus::Open);
    assert!(
        h.e.store().loaded().orders_stale || !open,
        "a current list cannot keep an order a frame reports cancelled"
    );
}

/// CodeRabbit (#4482): an unreadable finished row older than the stored order's native version
/// cannot end it, as an ordinary older row cannot; a later readable row still applies.
#[test]
fn an_older_unreadable_cancel_cannot_end_a_newer_order() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    let older = ORDER
        .replace("1700000000000000001", "1700000000000000000")
        .replace("Limit", "FutureKind")
        .replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{older}]}}"#
    ));
    assert_eq!(h.e.store().order("one").unwrap().status, OrderStatus::Open);
    let moved = ORDER
        .replace("1700000000000000001", "1700000000000000002")
        .replace("69000", "69100");
    h.message(&format!(
        r#"{{"type":"incremental","sequence":3,"orders_p":[{moved}]}}"#
    ));
    let order = h.e.store().order("one").unwrap();
    assert_eq!((order.status, order.price), (OrderStatus::Open, 69100.));
}

#[test]
fn a_rejected_packet_holding_replacement_evidence_keeps_orders_stale() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    assert!(!h.e.store().loaded().orders_stale);
    let replaced = replaced_out_order().replace("1700000000000000001", "1700000000000000002");
    let canceled = ORDER
        .replace("1700000000000000001", "1700000000000000003")
        .replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{replaced},{canceled}],"positions_p":[{{}}]}}"#
    ));
    assert_eq!(h.e.store().order("one").unwrap().status, OrderStatus::Open);
    assert!(
        h.e.store().loaded().orders_stale,
        "the packet's order changes never landed"
    );
    h.advance(NOW + 10_000.);
    h.open();
    h.message(AUTHED);
    h.message(r#"{"type":"snapshot","sequence":1,"orders_p":[]}"#);
    assert!(!h.e.store().loaded().orders_stale);
    assert!(h.e.store().order("one").is_none());
}

#[test]
fn account_ping_and_aop_require_accepted_login() {
    let mut h = Harness::new();
    let socket = h.socket();
    h.open();
    assert_eq!(h.sent_to(socket, "user.auth"), 1);
    assert_eq!(
        h.sent_to(socket, "server.ping"),
        0,
        "opening cannot release account ping before accepted login"
    );
    assert_eq!(h.sent_to(socket, "aop_p.subscribe"), 0);
    h.message(AUTHED);
    let sent: Vec<_> = h
        .sent
        .iter()
        .filter(|(s, _)| *s == socket)
        .map(|(_, text)| text.as_str())
        .collect();
    assert_eq!(sent.len(), 3);
    assert_eq!(
        sent[1],
        r#"{"id":1202,"method":"aop_p.subscribe","params":[]}"#
    );
    assert_eq!(sent[2], r#"{"id":1201,"method":"server.ping","params":[]}"#);
}

#[test]
fn suppressed_public_modes_keep_private_login_and_financial_publication() {
    for policy in [
        safe_cex_engine::PublicFeedPolicy::Shared,
        safe_cex_engine::PublicFeedPolicy::Disabled,
    ] {
        let mut h = Harness::with_policy(policy);
        assert!(h.public.is_empty());
        assert_eq!(h.private.len(), 1);
        h.open();
        let socket = h.socket();
        assert_eq!(h.sent_to(socket, "user.auth"), 1);
        assert_eq!(h.sent_to(socket, "server.ping"), 0);
        h.message(AUTHED);
        h.message(&snapshot(1));
        assert_eq!(h.e.store().order("one").unwrap().price, 69000.);
        assert!(h.e.store().loaded().orders);
        assert_eq!(h.sent_to(socket, "aop_p.subscribe"), 1);
        assert!(h.public.is_empty());
    }
}

#[test]
fn prelogin_financial_snapshot_cannot_grant_ready_or_publish() {
    let mut h = Harness::new();
    h.open();
    h.message(&snapshot(1));
    assert!(h.e.store().order("one").is_none());
    assert!(!h.e.store().loaded().orders);
    h.message(AUTHED);
    h.message(&snapshot(1));
    assert_eq!(h.e.store().order("one").unwrap().price, 69000.);
}

#[test]
fn retired_private_epoch_cannot_publish_into_a_fresh_snapshot() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    let old = h.socket();
    h.event(Event::WsClosed {
        socket: old,
        code: 1006,
    });
    h.advance(NOW + 1_000.);
    assert_ne!(h.socket(), old);
    h.open();
    h.message(AUTHED);
    h.event(Event::WsMessage {
        socket: old,
        text: &snapshot(2).replace("69000", "68000"),
    });
    assert_eq!(h.e.store().order("one").unwrap().price, 69000.);
    h.message(&snapshot(2).replace("69000", "70000"));
    assert_eq!(h.e.store().order("one").unwrap().price, 70000.);
}

/// TEAL-933: an order ended by this engine while the stream was coming back. The list is asked
/// for after that, so it is whole: an order that is gone must not stay listed.
#[test]
fn an_order_change_before_the_subscription_does_not_spoil_the_list() {
    for late in [false, true] {
        let mut h = Harness::new();
        h.advance(NOW + 4_000.);
        h.open();
        h.message(AUTHED);
        h.message(&snapshot(1));
        let old = h.socket();
        h.event(Event::WsClosed {
            socket: old,
            code: 1006,
        });
        h.e.handle_command(
            h.now,
            safe_cex_engine::Command::CancelOrders {
                command: 1,
                ids: vec!["one".into()],
            },
            None,
        )
        .unwrap();
        h.collect();
        h.advance(h.now + 5_000.);
        assert_ne!(h.socket(), old, "dialled");
        if !late {
            h.respond("/g-orders/cancel", CANCELLED);
        }
        h.open();
        h.message(AUTHED);
        if late {
            h.respond("/g-orders/cancel", CANCELLED);
        }
        h.message(r#"{"type":"snapshot","sequence":1,"orders_p":[]}"#);
        assert_eq!(h.e.store().loaded().orders_stale, late);
    }
}

#[test]
fn an_unsafe_rejoin_snapshot_recovers_after_a_pending_cancel_finishes() {
    let mut h = Harness::new();
    h.advance(NOW + 4_000.);
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    let first = h.socket();
    h.event(Event::WsClosed {
        socket: first,
        code: 1006,
    });
    h.advance(h.now + 5_000.);
    let replacement = h.socket();
    assert_ne!(replacement, first);
    h.e.handle_command(
        h.now,
        Command::CancelOrders {
            command: 1,
            ids: vec!["one".into()],
        },
        None,
    )
    .unwrap();
    h.collect();
    h.open();
    h.message(AUTHED);
    h.message(r#"{"type":"snapshot","sequence":1,"orders_p":[]}"#);
    assert!(h.e.store().loaded().orders_stale);
    h.advance(h.now + 6_000.);
    assert!(
        !h.closed.contains(&replacement),
        "the cancel still owns the stream"
    );
    h.respond("/g-orders/cancel", CANCELLED);
    h.advance(h.now + 10_000.);
    assert_ne!(
        h.socket(),
        replacement,
        "a settled account retries the incomplete snapshot"
    );
    h.open();
    h.message(AUTHED);
    h.message(r#"{"type":"snapshot","sequence":1,"orders_p":[]}"#);
    assert!(!h.e.store().loaded().orders_stale);
}

/// The list was asked for while a cancel waited for its answer, so it may show either side of
/// it. Taken as the truth, it would undo the cancel, and a stop being moved would be lost.
#[test]
fn a_list_asked_for_behind_an_unfinished_write_never_overrules_its_answer() {
    const STOP: &str = r#"{"takeProfitRp":"0","stopLossRp":"0","orderID":"one","symbol":"BTCUSDT","side":"Sell","posSide":"Merged","orderType":"Stop","ordStatus":"Untriggered","orderQtyRq":"0.5","cumQtyRq":"0","leavesQtyRq":"0","priceRp":"0","stopPxRp":"68000","stopDirection":"Falling","trigger":"ByMarkPrice","execInst":"CloseOnTrigger"}"#;
    for (moved, listed) in [(false, true), (true, true), (true, false)] {
        let mut h = Harness::new();
        h.advance(NOW + 4_000.);
        h.open();
        h.message(AUTHED);
        let row = if moved { STOP } else { ORDER };
        h.message(&format!(
            r#"{{"type":"snapshot","sequence":1,"orders_p":[{row}]}}"#
        ));
        let old = h.socket();
        h.event(Event::WsClosed {
            socket: old,
            code: 1006,
        });
        h.advance(h.now + 5_000.);
        assert_ne!(h.socket(), old, "dialled");
        let command = if moved {
            // One-way mode, as the account read reports it.
            h.respond("currency=USDT", r#"{"code":0,"data":{"account":{"currency":"USDT","accountBalanceRv":"1000","totalUsedBalanceRv":"0"},"positions":[{"symbol":"BTCUSDT","currency":"USDT","posMode":"OneWay","posSide":"Merged","size":"0","leverageRr":"-10","crossMargin":true}]}}"#);
            protected_long(&mut h.e);
            Command::AmendOrder {
                command: 1,
                id: "one".into(),
                price: Some(67900.),
                // A move alone edits in place; a resize cancels first.
                amount: Some(0.2),
            }
        } else {
            Command::CancelOrders {
                command: 1,
                ids: vec!["one".into()],
            }
        };
        h.e.handle_command(h.now, command, None).unwrap();
        h.collect();
        h.open();
        h.message(AUTHED);
        let rows = if listed { row } else { "" };
        h.message(&format!(
            r#"{{"type":"snapshot","sequence":1,"orders_p":[{rows}]}}"#
        ));
        assert!(
            h.e.store().loaded().orders_stale,
            "moved: {moved}, listed: {listed}, sent: {:?}",
            h.http
                .iter()
                .map(|r| r.url.as_str().to_owned())
                .collect::<Vec<_>>()
        );
        h.http.retain(|request| request.url.contains("/cancel"));
        h.respond("/g-orders/cancel", CANCELLED);
        let replaced = h.http.iter().any(|r| r.url.contains("/g-orders/create"));
        assert_eq!(replaced, moved, "listed: {listed}");
        assert!(
            h.e.store()
                .order("one")
                .is_none_or(|order| order.status != OrderStatus::Open)
        );
    }
}

// ---- Independent review fixtures (PR #4482, not for merge) ----

fn review_reconnect(h: &mut Harness) {
    let old = h.socket();
    h.event(Event::WsClosed {
        socket: old,
        code: 1006,
    });
    h.advance(h.now + 10_000.);
    assert_ne!(h.socket(), old, "reconnected");
    h.open();
    h.message(AUTHED);
}

fn review_open(h: &Harness) -> bool {
    h.e.store()
        .order("one")
        .is_some_and(|o| o.status == OrderStatus::Open)
}

fn v(n: u64) -> String {
    format!("17000000000000000{n:02}")
}

fn at_version(row: &str, n: u64) -> String {
    row.replace("1700000000000000001", &v(n))
}

/// Review P1: a reconnect snapshot whose cancelled copy is OLDER than the known working version
/// cannot end the order or cover the list; a later covering snapshot does.
#[test]
fn review_reconnect_snapshot_with_an_older_cancelled_copy_stays_stale() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{}]}}"#,
        at_version(ORDER, 5)
    ));
    assert!(!h.e.store().loaded().orders_stale);
    review_reconnect(&mut h);
    let older_cancel =
        at_version(ORDER, 3).replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{older_cancel}]}}"#
    ));
    assert!(
        h.e.store().loaded().orders_stale,
        "a lagging copy cannot cover"
    );
    assert!(
        review_open(&h),
        "the working order must not vanish (Auto SL would re-place)"
    );
    // and a newer readable cancel does end it with a current list
    review_reconnect(&mut h);
    let newer_cancel =
        at_version(ORDER, 6).replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{newer_cancel}]}}"#
    ));
    assert!(!h.e.store().loaded().orders_stale);
    assert!(!review_open(&h));
}

/// Review P2: an incomplete reconnect snapshot keeps the list stale and the last covered rows.
/// Since TEAL-935 (b) it no longer tears the stream down while only an unreadable row holds it.
#[test]
fn review_socket_retries_never_mark_an_incomplete_snapshot_current() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    review_reconnect(&mut h);
    let unreadable = snapshot(1)
        .replace("one", "unread-stop")
        .replace("Limit", "Stop")
        .replace("New", "UntriggeredV2");
    h.message(&unreadable);
    // TEAL-935 (lead, option b): a refresh would list the same row, so the stream is kept.
    let kept = h.socket();
    for _ in 0..3 {
        let until = h.now + 30_000.;
        keep_alive(&mut h, until);
        assert_eq!(
            h.socket(),
            kept,
            "no refresh while only the unreadable row holds it"
        );
        assert!(h.e.store().loaded().orders_stale);
        assert!(!review_open(&h), "the snapshot left it out: gone");
    }
    let readable = at_version(ORDER, 2).replace("one", "unread-stop");
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{readable}]}}"#
    ));
    let until = h.now + 20_000.;
    keep_alive(&mut h, until);
    assert_ne!(
        h.socket(),
        kept,
        "once it reads, one refresh covers the account"
    );
    h.open();
    h.message(AUTHED);
    h.message(r#"{"type":"snapshot","sequence":1,"orders_p":[]}"#);
    assert!(!h.e.store().loaded().orders_stale);
    assert!(h.e.store().order("one").is_none());
}

/// Review P3a: replacement packets out of order: the successor (newer native version) lands
/// first, the replace marker (older) after it. The marker must not reopen a gap or drop the order.
#[test]
fn review_late_replace_marker_after_its_successor_is_ignored() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    let successor = at_version(ORDER, 3)
        .replace(
            r#""ordStatus":"New""#,
            r#""ordStatus":"New","execStatus":"ReAdded""#,
        )
        .replace("69000", "69100");
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{successor}]}}"#
    ));
    let marker = at_version(&replaced_out_order(), 2);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":3,"orders_p":[{marker}]}}"#
    ));
    assert!(review_open(&h));
    assert_eq!(h.e.store().order("one").unwrap().price, 69100.);
}

/// Review P3b: marker first, then an OLDER plain cancel of the same id in the next packet. The
/// cancel must not end the order while the replacement is unresolved.
#[test]
fn review_older_cancel_after_a_replace_marker_cannot_end_the_order() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{}]}}"#,
        at_version(ORDER, 1)
    ));
    let marker = at_version(&replaced_out_order(), 3);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{marker}]}}"#
    ));
    assert!(h.e.store().loaded().orders_stale);
    let older = at_version(ORDER, 2).replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":3,"orders_p":[{older}]}}"#
    ));
    assert!(h.e.store().loaded().orders_stale);
    assert!(
        review_open(&h),
        "an older cancel cannot prove the replaced order gone"
    );
}

/// Review P3c: marker, then its ReAdded successor in a SEPARATE incremental packet. Records whether
/// the list becomes current again without a reconnect (liveness: Auto SL waits while stale).
#[test]
fn review_split_replace_packets_resolve_without_a_reconnect() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    let socket = h.socket();
    let marker = at_version(&replaced_out_order(), 2);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{marker}]}}"#
    ));
    assert!(h.e.store().loaded().orders_stale);
    let successor = at_version(ORDER, 3)
        .replace(
            r#""ordStatus":"New""#,
            r#""ordStatus":"New","execStatus":"ReAdded""#,
        )
        .replace("69000", "69100");
    h.message(&format!(
        r#"{{"type":"incremental","sequence":3,"orders_p":[{successor}]}}"#
    ));
    assert!(review_open(&h));
    assert_eq!(h.e.store().order("one").unwrap().price, 69100.);
    eprintln!(
        "review P3c: stale after split replace = {}, socket unchanged = {}",
        h.e.store().loaded().orders_stale,
        h.socket() == socket
    );
}

/// Review P4: a versionless cancel on the LIVE incremental stream ends a known order and leaves a
/// current list; a versionless working copy in a reconnect snapshot cannot cover a known version.
#[test]
fn review_versionless_cancellation() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{}]}}"#,
        at_version(ORDER, 2)
    ));
    let versionless = ORDER.replace(r#","transactTimeNs":1700000000000000001"#, "");
    let cancel = versionless.replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(r#"{{"type":"incremental","timestamp":1700000000000000009,"sequence":2,"orders_p":[{cancel}]}}"#));
    assert!(!review_open(&h), "the live stream's cancel applies");
    assert!(!h.e.store().loaded().orders_stale);

    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{}]}}"#,
        at_version(ORDER, 2)
    ));
    review_reconnect(&mut h);
    let moved = versionless.replace("69000", "68000");
    h.message(&format!(
        r#"{{"type":"snapshot","timestamp":1700000000000000009,"sequence":1,"orders_p":[{moved}]}}"#
    ));
    assert!(
        h.e.store().loaded().orders_stale,
        "a versionless copy cannot outrank a known version"
    );
    assert_eq!(h.e.store().order("one").unwrap().price, 69000.);
}

/// Review P5: a FILLED row of unreadable type, in a reconnect snapshot and on the live stream.
#[test]
fn review_filled_rows_with_unreadable_type() {
    let filled = at_version(ORDER, 2)
        .replace("Limit", "FutureKind")
        .replace(r#""ordStatus":"New""#, r#""ordStatus":"Filled""#);
    // reconnect snapshot
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    review_reconnect(&mut h);
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{filled}]}}"#
    ));
    assert!(
        h.e.store().loaded().orders_stale || !review_open(&h),
        "a current list cannot keep an order its snapshot reports filled"
    );
    // live stream
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{filled}]}}"#
    ));
    assert!(
        h.e.store().loaded().orders_stale || !review_open(&h),
        "a current list cannot keep an order a frame reports filled"
    );
}

/// Review P6: a NEW working order the SDK cannot read, arriving on the live incremental stream
/// (not a snapshot). The snapshot contract treats such a row as "can still rest" and holds the
/// list stale; the incremental path must not leave a current list that omits it, or Auto SL may
/// place a second protective stop beside it.
#[test]
fn review_unreadable_working_order_on_the_live_stream_cannot_leave_a_current_list() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    assert!(!h.e.store().loaded().orders_stale);
    let unreadable = at_version(ORDER, 2)
        .replace("one", "unread-stop")
        .replace("Limit", "Stop")
        .replace("New", "UntriggeredV2");
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{unreadable}]}}"#
    ));
    assert!(
        h.e.store().loaded().orders_stale || h.e.store().order("unread-stop").is_some(),
        "a current list omits a working order the stream reported"
    );
}

/// Review B (#4482 option b): sets the unreadable-only hold on a fresh reconnect snapshot.
fn review_b_hold(h: &mut Harness) -> SocketId {
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    review_reconnect(h);
    let unreadable = snapshot(1)
        .replace("one", "unread-stop")
        .replace("Limit", "Stop")
        .replace("New", "UntriggeredV2");
    h.message(&unreadable);
    assert!(h.e.store().loaded().orders_stale);
    assert_eq!(
        h.unreadable,
        [("orders.unreadable", "unread-stop".to_owned())]
    );
    h.socket()
}

/// Review B1: a socket that DIES while the hold is on still reconnects, and the next snapshot
/// (the order gone) makes the list current and clears the notice.
#[test]
fn review_b_a_dead_socket_under_the_unreadable_hold_still_reconnects() {
    let mut h = Harness::new();
    let held = review_b_hold(&mut h);
    let until = h.now + 30_000.;
    keep_alive(&mut h, until);
    assert_eq!(h.socket(), held);
    h.event(Event::WsClosed {
        socket: held,
        code: 1006,
    });
    let until = h.now + 15_000.;
    h.advance(until);
    assert_ne!(
        h.socket(),
        held,
        "a dead socket is reconnected despite the hold"
    );
    h.open();
    h.message(AUTHED);
    h.message(r#"{"type":"snapshot","sequence":1,"orders_p":[]}"#);
    assert!(
        !h.e.store().loaded().orders_stale,
        "the gone order no longer holds the list"
    );
    assert_eq!(
        h.unreadable.last().unwrap(),
        &("orders.readable", "unread-stop".to_owned())
    );
    assert_eq!(
        h.unreadable
            .iter()
            .filter(|(c, _)| *c == "orders.unreadable")
            .count(),
        1
    );
}

/// Review B2: a SILENT socket (no pongs) under the hold is still replaced by the heartbeat.
#[test]
fn review_b_a_silent_socket_under_the_unreadable_hold_still_reconnects() {
    let mut h = Harness::new();
    let held = review_b_hold(&mut h);
    let until = h.now + 120_000.;
    h.advance(until);
    assert_ne!(
        h.socket(),
        held,
        "a socket answering no pings is replaced despite the hold"
    );
}

/// Review B3: while the hold is on, a second cause of staleness (a working row on a market the
/// catalogue lacks) must re-arm the snapshot retry, not be masked by the hold.
#[test]
fn review_b_a_second_stale_cause_under_the_hold_is_not_masked() {
    let mut h = Harness::new();
    let held = review_b_hold(&mut h);
    let unlisted = at_version(ORDER, 3)
        .replace("\"one\"", "\"other\"")
        .replace("BTCUSDT", "ZZZUSDT");
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{unlisted}]}}"#
    ));
    let until = h.now + 30_000.;
    keep_alive(&mut h, until);
    assert_ne!(
        h.socket(),
        held,
        "the uncatalogued working row re-arms the refresh"
    );
}

/// Review B4: a stream that never delivers the unreadable order's end (missed terminal row) keeps
/// the socket for the hold, then the 15-minute backstop refreshes it once; the new snapshot
/// listing the order again holds the list without telling the user a second time.
#[test]
fn review_b_a_missed_terminal_row_is_refreshed_by_the_backstop() {
    let mut h = Harness::new();
    let held = review_b_hold(&mut h);
    let until = h.now + 600_000.;
    keep_alive(&mut h, until);
    assert_eq!(h.socket(), held, "no refresh for ten minutes");
    assert!(h.e.store().loaded().orders_stale);
    let until = h.now + 360_000.;
    keep_alive(&mut h, until);
    assert_ne!(h.socket(), held, "the backstop refreshes the stream");
    h.open();
    h.message(AUTHED);
    let unreadable = snapshot(1)
        .replace("one", "unread-stop")
        .replace("Limit", "Stop")
        .replace("New", "UntriggeredV2");
    h.message(&unreadable);
    assert!(h.e.store().loaded().orders_stale);
    assert_eq!(h.unreadable.len(), 1, "told once, never repeated");
}

/// TEAL-992: BTCUSDT alone is held; `loaded.ordersStale` still says stale to older readers.
fn assert_only_btc_is_held(h: &Harness) {
    let store = h.e.store();
    assert!(store.loaded().orders_stale);
    assert!(!store.orders_stale_everywhere());
    assert!(store.orders_stale_for("BTCUSDT"));
    assert!(!store.orders_stale_for("ETHUSDT"));
}

fn on_eth(row: &str, id: &str) -> String {
    row.replace("BTCUSDT", "ETHUSDT").replace("one", id)
}

/// TEAL-992: a pushed working order it can't read holds its own symbol; one naming a market it
/// does not know holds the account.
#[test]
fn a_pushed_unreadable_order_holds_only_the_symbol_it_names() {
    for symbol in ["BTCUSDT", "OTHERUSDT"] {
        let mut h = Harness::new();
        h.open();
        h.message(AUTHED);
        h.message(&snapshot(1));
        let row = unreadable_working(2).replace("BTCUSDT", symbol);
        h.message(&format!(
            r#"{{"type":"incremental","sequence":2,"orders_p":[{row}]}}"#
        ));
        if symbol == "BTCUSDT" {
            assert_only_btc_is_held(&h);
        } else {
            assert!(h.e.store().orders_stale_everywhere());
        }
    }
}

/// TEAL-992: the snapshot after a reconnect ends the account's gap for every symbol but the one
/// with an order it can't read. That order keeps its last known rows; one it leaves out is gone.
#[test]
fn a_reconnect_snapshot_covers_every_symbol_but_the_unreadable_one() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    let (gone, kept) = (on_eth(ORDER, "eth-gone"), on_eth(ORDER, "eth-kept"));
    let known = ORDER.replace("one", "unread-stop");
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{ORDER},{known},{gone},{kept}]}}"#
    ));
    assert!(!h.e.store().loaded().orders_stale);
    h.event(Event::WsClosed {
        socket: h.socket(),
        code: 1006,
    });
    assert!(
        h.e.store().orders_stale_everywhere(),
        "the gap is everyone's"
    );
    h.advance(h.now + 10_000.);
    h.open();
    h.message(AUTHED);
    let unread = unreadable_working(2);
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{unread},{kept}]}}"#
    ));
    assert_only_btc_is_held(&h);
    let store = h.e.store();
    assert!(store.order("eth-gone").is_none(), "proven gone");
    assert!(store.order("eth-kept").is_some());
    assert!(
        store.order("one").is_none(),
        "gone from the held symbol too"
    );
    assert!(
        store.order("unread-stop").is_some(),
        "still working: its last known row still counts"
    );
}

/// TEAL-992: with two symbols held, the one whose order ends is released on its own.
#[test]
fn an_ended_unreadable_order_releases_its_symbol_while_another_is_held() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    h.message(&snapshot(1));
    let eth = on_eth(&at_version(ORDER, 2), "eth-stop")
        .replace("Limit", "Stop")
        .replace("New", "UntriggeredV2");
    let btc = unreadable_working(2);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{btc},{eth}]}}"#
    ));
    assert!(!h.e.store().orders_stale_everywhere());
    assert_eq!(h.e.store().orders_stale_symbols().len(), 2);
    let ended = on_eth(&at_version(ORDER, 3), "eth-stop")
        .replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":3,"orders_p":[{ended}]}}"#
    ));
    assert_only_btc_is_held(&h);
}

/// TEAL-992: an ETH stop cancelled while disconnected must not come back as current. The snapshot
/// holds both symbols, then ETH's unreadable order ends while BTC stays held.
#[test]
fn a_released_symbol_keeps_no_order_cancelled_during_the_disconnect() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    let stop = on_eth(ORDER, "eth-stop")
        .replace("Limit", "Stop")
        .replace("New", "Untriggered");
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{stop}]}}"#
    ));
    assert!(h.e.store().order("eth-stop").is_some());
    h.event(Event::WsClosed {
        socket: h.socket(),
        code: 1006,
    });
    h.advance(h.now + 10_000.);
    h.open();
    h.message(AUTHED);
    let btc = unreadable_working(2);
    let eth = on_eth(&at_version(ORDER, 2), "eth-unread")
        .replace("Limit", "Stop")
        .replace("New", "UntriggeredV2");
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{btc},{eth}]}}"#
    ));
    assert_eq!(h.e.store().orders_stale_symbols().len(), 2);
    let ended = on_eth(&at_version(ORDER, 3), "eth-unread")
        .replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{ended}]}}"#
    ));
    assert_only_btc_is_held(&h);
    assert!(
        h.e.store().order("eth-stop").is_none(),
        "a current list must not show a stop that is gone"
    );
}

/// TEAL-992: a kept order read again ends the attached legs its new row no longer has, so its symbol
/// is not released with a stop removed while it could not be read.
#[test]
fn an_order_read_again_ends_the_legs_it_no_longer_has() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    let with_stop = ORDER.replace(r#""priceRp""#, r#""stopLossRp":"60000","priceRp""#);
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{with_stop}]}}"#
    ));
    let open_leg = |h: &Harness| {
        let leg = h.e.store().order("one__stop_loss");
        leg.is_some_and(|leg| leg.status == OrderStatus::Open)
    };
    assert!(open_leg(&h));
    h.event(Event::WsClosed {
        socket: h.socket(),
        code: 1006,
    });
    h.advance(h.now + 10_000.);
    h.open();
    h.message(AUTHED);
    let unread = at_version(ORDER, 2).replace("New", "NewV2");
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{unread}]}}"#
    ));
    assert_only_btc_is_held(&h);
    assert!(open_leg(&h), "kept with its order while it can't be read");
    let read = at_version(ORDER, 3).replace(
        r#""priceRp""#,
        r#""stopLossRp":"0","takeProfitRp":"0","priceRp""#,
    );
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{read}]}}"#
    ));
    assert!(h.e.store().order("one").is_some());
    assert!(!open_leg(&h));
}

/// TEAL-992: only 32 unreadable orders are told. The 33rd, alone on its symbol, still holds it
/// once one of the others ends, until a snapshot leaves it out.
#[test]
fn an_unreadable_order_past_the_told_limit_still_holds_its_symbol() {
    let mut h = Harness::new();
    h.open();
    h.message(AUTHED);
    let mut rows: Vec<String> = (0..32)
        .map(|n| unreadable_working(2).replace("unread-stop", &format!("btc-{n}")))
        .collect();
    let eth = on_eth(&at_version(ORDER, 2), "eth-unread")
        .replace("Limit", "Stop")
        .replace("New", "UntriggeredV2");
    rows.push(eth);
    let rows = rows.join(",");
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{rows}]}}"#
    ));
    assert_eq!(h.unreadable.len(), 32);
    let ended = at_version(ORDER, 3)
        .replace("one", "btc-0")
        .replace(r#""ordStatus":"New""#, r#""ordStatus":"Canceled""#);
    h.message(&format!(
        r#"{{"type":"incremental","sequence":2,"orders_p":[{ended}]}}"#
    ));
    assert!(
        h.e.store().orders_stale_for("ETHUSDT"),
        "its order still rests, told or not"
    );
    h.event(Event::WsClosed {
        socket: h.socket(),
        code: 1006,
    });
    h.advance(h.now + 10_000.);
    h.open();
    h.message(AUTHED);
    let btc = unreadable_working(4).replace("unread-stop", "btc-1");
    h.message(&format!(
        r#"{{"type":"snapshot","sequence":1,"orders_p":[{btc}]}}"#
    ));
    assert_only_btc_is_held(&h);
}
