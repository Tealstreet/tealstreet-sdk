// Rule 5 (Sam, 2026-11-20): display pins move; outcome and no-resend assertions stay.
//! Scripted private payload oracles: BingX-API/api-ai-skills swap-account,
//! swap-ws-account and swap-trade. No credentials or live writes are used.
use safe_cex_engine::model::{MarginType, OrderStatus, PositionMode, PositionSide};
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Level, Method, Notice, RequestId, Response,
    SocketId, TimerId, wire,
};
use safe_cex_venue_bingx::Bingx;
#[path = "../../../algos/enforced-risk/tests/support/hedge_closer.rs"]
mod hedge_closer;
mod support;
use support::Options;

/// Native cadence of the venue's recurring account poll; policy scales it.
const POLL_MS: f64 = 2_000.0;

const KEY: &str = "/openApi/user/auth/userDataStream";
const MODE: &str = "/openApi/swap/v1/positionSide/dual";
const BALANCE: &str = "/openApi/swap/v3/user/balance";
const POSITIONS: &str = "/openApi/swap/v2/user/positions";
const ORDERS: &str = "/openApi/swap/v2/trade/openOrders";
const MARKETS: &str = r#"{"code":0,"data":[{"symbol":"BTC-USDT","asset":"BTC","currency":"USDT","status":1,"quantityPrecision":4,"pricePrecision":1,"tradeMinLimit":"0.0001","maxLongLeverage":125}]}"#;
const DAILY: &str = r#"{"code":0,"data":[{"symbol":"BTC-USDT","lastPrice":"60000","priceChangePercent":"1","volume":"12","quoteVolume":"720000"}]}"#;
const PREMIUM: &str = r#"{"code":0,"data":[{"symbol":"BTC-USDT","markPrice":"60001","indexPrice":"60002","lastFundingRate":"0.01","nextFundingTime":1700000000000}]}"#;
const BALANCES: &str = r#"{"code":0,"data":[{"asset":"USDC","balance":"50","availableMargin":"40","usedMargin":"10","unrealizedProfit":"2"},{"asset":"USDT","balance":"1000","availableMargin":"950","usedMargin":"50","unrealizedProfit":"10"}]}"#;
const POSITION: &str = r#"{"code":0,"data":[{"symbol":"BTC-USDT","positionAmt":"0.1","positionSide":"BOTH","avgPrice":"60000","unrealizedProfit":"10","leverage":20,"isolated":false,"liquidationPrice":50000,"initialMargin":"300"}]}"#;
const OPEN: &str = r#"{"code":0,"data":{"orders":[{"orderId":8389765519993909000,"symbol":"BTC-USDT","type":"LIMIT","side":"BUY","status":"NEW","origQty":"0.2","executedQty":"0","price":"59000","positionSide":"BOTH","timeInForce":"GTC","clientOrderId":"client"}]}}"#;
const ORDER_ID: &str = "8389765519993909000";

struct Harness {
    engine: Engine<Bingx>,
    now: f64,
    requests: Vec<HttpRequest>,
    sockets: Vec<(SocketId, String)>,
    timers: Vec<(TimerId, f64)>,
    sent: Vec<(SocketId, String)>,
    closed: Vec<SocketId>,
    logs: Vec<String>,
    events: Vec<safe_cex_engine::LogEvent>,
    errors: Vec<String>,
    done: Vec<(u32, Result<String, String>)>,
    command_errors: Vec<(u32, String)>,
    failures: Vec<(u32, safe_cex_engine::VenueError)>,
}
impl Harness {
    fn new() -> Self {
        let mut h = Self::unstarted();
        h.respond("/quote/contracts", 200, MARKETS);
        h.respond("/quote/ticker", 200, DAILY);
        h.respond("/quote/premiumIndex", 200, PREMIUM);
        h
    }
    fn unstarted() -> Self {
        Self::unstarted_with_provider(|provider| provider)
    }
    fn unstarted_with_provider(
        wrap: impl FnOnce(safe_cex_engine::signing::Provider) -> safe_cex_engine::signing::Provider,
    ) -> Self {
        Self::unstarted_with_mode(wrap, false)
    }
    fn unstarted_with_mode(
        wrap: impl FnOnce(safe_cex_engine::signing::Provider) -> safe_cex_engine::signing::Provider,
        frame_fed: bool,
    ) -> Self {
        let (venue, provider) = Options {
            key: Some("key".into()),
            secret: Some("secret".into()),
            ..Options::default()
        }
        .build();
        let mut engine = safe_cex_engine::test_support::seeded_engine(venue);
        engine.set_signer(Some(wrap(provider))).unwrap();
        if frame_fed {
            engine.set_frame_fed().unwrap();
        }
        let mut h = Self {
            engine,
            now: 1000.0,
            requests: Vec::new(),
            sockets: Vec::new(),
            timers: Vec::new(),
            sent: Vec::new(),
            closed: Vec::new(),
            logs: Vec::new(),
            events: Vec::new(),
            errors: Vec::new(),
            done: Vec::new(),
            command_errors: Vec::new(),
            failures: Vec::new(),
        };
        h.engine.start(h.now);
        h.collect();
        h
    }
    fn collect(&mut self) {
        for action in safe_cex_engine::test_support::prepared_actions(&mut self.engine, self.now) {
            match action {
                Action::Http(r) => self.requests.push(r),
                Action::WsConnect { socket, url, .. } => self.sockets.push((socket, url)),
                Action::WsSend { socket, text } => self.sent.push((socket, text)),
                Action::WsClose { socket } => self.closed.push(socket),
                Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => self.timers.retain(|(t, _)| *t != timer),
                // The rig's public socket stays silent, so this notice is true here.
                Action::Notice(Notice::Event(event))
                    if event.code == safe_cex_engine::log::code::PUBLIC_FEED_UNAVAILABLE => {}
                Action::Notice(Notice::Event(event)) => {
                    self.events.push(event.clone());
                    if event.level == Level::Error {
                        self.errors.push(event.message.clone());
                    }
                    self.logs.push(event.message);
                }
                Action::Notice(Notice::CommandDone { command, result }) => {
                    self.done.push((command, Ok(result)))
                }
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    self.done.push((command, Err(error.legacy_text())));
                    self.failures.push((command, error));
                }
                Action::Notice(Notice::CommandError { command, message }) => {
                    self.command_errors.push((command, message))
                }
                _ => {}
            }
        }
    }
    fn event(&mut self, event: Event<'_>) {
        self.engine.handle(self.now, event);
        self.collect();
    }
    fn take(&mut self, path: &str) -> HttpRequest {
        let i = self
            .requests
            .iter()
            .position(|r| r.url.contains(path))
            .unwrap_or_else(|| {
                panic!(
                    "missing {path}; have {:?}",
                    self.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
                )
            });
        self.requests.remove(i)
    }
    fn reply(&mut self, id: RequestId, status: u16, body: &str) {
        self.event(Event::HttpResponse {
            request: id,
            response: Response {
                status,
                headers: "",
                body,
            },
        });
    }
    fn respond(&mut self, path: &str, status: u16, body: &str) {
        let r = self.take(path);
        self.reply(r.id, status, body);
    }
    fn private(&self) -> SocketId {
        self.sockets
            .iter()
            .rev()
            .find(|(_, u)| u.contains("listenKey="))
            .unwrap()
            .0
    }
    fn message(&mut self, text: &str) {
        self.now += 1.0;
        self.event(Event::WsMessage {
            socket: self.private(),
            text,
        });
    }
    fn fire_at(&mut self, at: f64) {
        let i = self
            .timers
            .iter()
            // Drive the freshly rearmed native timer when an older managed
            // response deadline shares its timestamp. This harness deliberately
            // leaves unrelated physical deadlines parked; dedicated tests drive them.
            .rposition(|(_, t)| *t == at)
            .unwrap_or_else(|| panic!("no timer at {at}; have {:?}", self.timers));
        let (timer, _) = self.timers.remove(i);
        self.now = at;
        self.event(Event::TimerFired { timer });
    }
    /// Whether a failed-read retry is armed at `sent` plus the engine's
    /// jittered `[0.75, 1.0] * nominal`.
    fn retry_index(&self, sent: f64, nominal: f64) -> Option<usize> {
        self.timers
            .iter()
            .position(|(_, at)| (0.75 * nominal..=nominal).contains(&(at - sent)))
    }
    /// Fires that retry at its nominal due time, never before its jittered one.
    fn fire_retry(&mut self, sent: f64, nominal: f64) {
        let i = self.retry_index(sent, nominal).unwrap_or_else(|| {
            panic!("no {nominal} ms retry after {sent}; have {:?}", self.timers)
        });
        let (timer, _) = self.timers.remove(i);
        self.now = sent + nominal;
        self.event(Event::TimerFired { timer });
    }
    fn fire_latest_due(&mut self, at: f64) {
        let i = self
            .timers
            .iter()
            .rposition(|(_, time)| *time <= at)
            .expect("due private watchdog");
        let (timer, _) = self.timers.remove(i);
        self.now = at;
        self.event(Event::TimerFired { timer });
    }
    fn fire_recovery(&mut self) {
        let (timer, at) = *self.timers.last().expect("recovery timer");
        assert!(at > self.now);
        self.timers.pop();
        self.now = at;
        self.event(Event::TimerFired { timer });
    }
    fn poll_late(&mut self, now: f64) {
        let mut scheduled = 3000.0;
        for offset in [6000.0, 4000.0, 2000.0, 0.0] {
            let i = self
                .timers
                .iter()
                .position(|(_, t)| *t == scheduled)
                .expect("account poll");
            let (timer, _) = self.timers.remove(i);
            self.now = now - offset;
            self.event(Event::TimerFired { timer });
            scheduled = self.now + 2000.0;
        }
    }
    fn ready() -> Self {
        Self::ready_with_orders(OPEN)
    }
    fn ready_with_orders(orders: &str) -> Self {
        Self::finish_ready(Self::new(), orders)
    }
    fn finish_ready(mut h: Self, orders: &str) -> Self {
        h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
        h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
        h.respond(POSITIONS, 200, POSITION);
        h.respond(BALANCE, 200, BALANCES);
        h.respond(ORDERS, 200, orders);
        h.event(Event::WsOpened {
            socket: h.private(),
        });
        h.respond(POSITIONS, 200, POSITION);
        h.respond(BALANCE, 200, BALANCES);
        h.respond(ORDERS, 200, orders);
        h.engine.take_frame(h.now);
        h
    }
    fn fills(&mut self) -> Vec<(f64, f64)> {
        let Some(frame) = self.engine.take_market_frame(self.now) else {
            return Vec::new();
        };
        let Some((_, payload)) =
            wire::sections(frame).find(|(kind, _)| *kind == wire::section::FILLS)
        else {
            return Vec::new();
        };
        let n = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
        let start = (4 + 12 * n + 7) & !7;
        (0..n)
            .map(|i| {
                let off = start + i * 16;
                (
                    f64::from_le_bytes(payload[off..off + 8].try_into().unwrap()),
                    f64::from_le_bytes(payload[off + 8..off + 16].try_into().unwrap()),
                )
            })
            .collect()
    }
}

#[test]
fn rate_limit_envelopes_precede_private_list_decode_and_keep_unblock_delay() {
    use safe_cex_engine::log::Value;
    for path in [BALANCE, POSITIONS, ORDERS] {
        for status in [200, 429] {
            let mut h = Harness::new();
            h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
            let balance = h.engine.store().balance().clone();
            let positions = h.engine.store().positions().to_vec();
            let orders = h.engine.store().orders().to_vec();
            h.events.clear();
            h.logs.clear();
            let body = format!(
                r#"{{"code":100410,"msg":"请稍后重试, unblocked after {:013.0}"}}"#,
                h.now + 90_000.0
            );
            h.respond(path, status, &body);
            let event = h
                .events
                .iter()
                .find(|event| {
                    event.fields.iter().any(|(name, value)| {
                        *name == "kind" && *value == Value::Str("rateLimited".into())
                    })
                })
                .unwrap_or_else(|| panic!("{path} HTTP {status}: {:?}", h.events));
            assert!(
                event
                    .fields
                    .contains(&("retryAfterMs", Value::Num(90_000.0))),
                "{event:?}"
            );
            assert!(
                event
                    .fields
                    .contains(&("venueCode", Value::Str("100410".into())))
            );
            assert!(h.logs.iter().all(|line| !line.contains("expected list")));
            assert_eq!(h.engine.store().balance(), &balance);
            assert_eq!(h.engine.store().positions(), positions);
            assert_eq!(h.engine.store().orders(), orders);
        }
    }
}

#[test]
fn an_unknown_placement_requires_a_fresh_order_read_before_retrying() {
    let mut h = Harness::ready_with_orders(r#"{"code":0,"data":[]}"#);
    for at in [3000., 5000., 7000.] {
        h.fire_at(at);
        if h.requests.iter().any(|r| r.url.contains(POSITIONS)) {
            h.respond(POSITIONS, 200, POSITION);
        }
        if h.requests.iter().any(|r| r.url.contains(BALANCE)) {
            h.respond(BALANCE, 200, BALANCES);
        }
    }
    let stale = h.take(ORDERS);
    let place = |command| Command::PlaceOrders {
        command,
        orders: vec![
            serde_json::from_value(serde_json::json!({
                "symbol":"BTCUSDT", "type":"limit", "side":"buy",
                "amount":0.01, "price":60000
            }))
            .unwrap(),
        ],
    };
    h.now += 1.;
    h.event(Event::Command(place(700)));
    let first = h.take("/openApi/swap/v2/trade/order");
    h.reply(first.id, 503, "Service Unavailable");
    assert!(
        h.failures
            .iter()
            .any(|(id, error)| *id == 700
                && error.outcome == Some(safe_cex_engine::Outcome::Unknown))
    );
    let refused = |h: &mut Harness, id| {
        h.now += 1.;
        h.event(Event::Command(place(id)));
        assert!(
            h.requests.iter().all(
                |r| r.method != Method::Post || !r.url.contains("/openApi/swap/v2/trade/order")
            ),
            "no retry POST while uncertain"
        );
        assert!(h.failures.iter().any(|(command, error)| *command == id
            && error.outcome == Some(safe_cex_engine::Outcome::NotSent)
            && error.message.contains("confirm")));
    };
    refused(&mut h, 701);
    let fresh = h.take(ORDERS);
    assert_ne!(fresh.id, stale.id);
    for at in [7001. + 1000., 7001. + 3000.] {
        h.fire_at(at);
        assert!(
            h.requests.iter().all(|r| !r.url.contains(ORDERS)),
            "engine re-asks join the held fresh Primary read"
        );
    }
    h.reply(stale.id, 200, r#"{"code":0,"data":[]}"#);
    refused(&mut h, 702);
    h.reply(fresh.id, 200, r#"{"code":0,"data":[]}"#);
    h.now += 1.;
    h.event(Event::Command(place(703)));
    assert_eq!(
        h.requests
            .iter()
            .filter(|r| r.method == Method::Post && r.url.contains("/openApi/swap/v2/trade/order"))
            .count(),
        1
    );
}

#[test]
fn a_degraded_open_order_snapshot_does_not_clear_a_placement_fence() {
    let mut h = Harness::ready_with_orders(r#"{"code":0,"data":[]}"#);
    let place = |command| Command::PlaceOrders {
        command,
        orders: vec![
            serde_json::from_value(serde_json::json!({
                "symbol":"BTCUSDT", "type":"limit", "side":"buy",
                "amount":0.01, "price":60000
            }))
            .unwrap(),
        ],
    };
    h.now += 1.;
    h.event(Event::Command(place(700)));
    let first = h.take("/openApi/swap/v2/trade/order");
    h.reply(first.id, 503, "Service Unavailable");
    assert!(
        h.failures
            .iter()
            .any(|(id, error)| *id == 700
                && error.outcome == Some(safe_cex_engine::Outcome::Unknown))
    );
    let fresh = h.take(ORDERS);
    let assert_refused =
        |h: &mut Harness, id| {
            h.now += 1.;
            h.event(Event::Command(place(id)));
            assert!(h.failures.iter().any(|(command, error)| *command == id
                && error.outcome == Some(safe_cex_engine::Outcome::NotSent)
                && error.message.contains("confirm")));
            assert!(h.requests.iter().all(
                |r| r.method != Method::Post || !r.url.contains("/openApi/swap/v2/trade/order")
            ));
        };
    assert_refused(&mut h, 701);
    h.reply(
        fresh.id,
        200,
        r#"{"code":0,"data":{"orders":[{"orderId":77,"symbol":"BTC-USDT","type":"LIMIT","side":"BUY","origQty":"0.2","executedQty":"0","price":"NaN","positionSide":"BOTH"}]}}"#,
    );
    let order = h
        .engine
        .store()
        .order("77")
        .expect("degraded row stays visible");
    assert_eq!((order.symbol.as_str(), order.amount), ("BTCUSDT", 0.2));
    assert!(
        h.logs
            .iter()
            .any(|log| log.contains("row 77") && log.contains("price"))
    );
    assert_refused(&mut h, 702);
}

#[test]
fn private_startup_preserves_big_ids_unsigned_key_and_primary_balance() {
    let mut h = Harness::new();
    let key = h.take(KEY);
    assert_eq!(key.method, Method::Post);
    assert!(!key.url.contains("signature"));
    assert_eq!(key.body, None);
    assert!(
        key.headers
            .iter()
            .any(|(k, v)| *k == "X-BX-APIKEY" && v == "key")
    );
    let mode = h.take(MODE);
    assert!(mode.url.contains("signature="));
    assert!(mode.url.contains("timestamp=1000"));
    let h = Harness::ready();
    let store = h.engine.store();
    assert!(store.loaded().balance && store.loaded().positions && store.loaded().orders);
    assert_eq!(store.balance().total, 1000.0);
    assert_eq!(store.balance().free, 950.0);
    assert_eq!(store.orders()[0].id, ORDER_ID);
    let p = &store.positions()[0];
    assert_eq!(p.id, "BTCUSDT");
    assert_eq!(p.contracts, 0.1);
    assert_eq!(p.leverage, 20.0);
    assert_eq!(p.margin_type, Some(MarginType::Cross));
    assert_eq!(p.position_mode, Some(PositionMode::Oneway));
    assert_eq!(p.margin_size, Some(300.0));
}

#[test]
fn position_mode_accepts_documented_bool_and_ts_string_variants() {
    let mut h = Harness::new();
    h.respond(
        MODE,
        200,
        r#"{"code":0,"data":{"dualSidePosition":"true"}}"#,
    );
    h.respond(POSITIONS,200,r#"{"code":0,"data":[{"symbol":"BTC-USDT","positionAmt":"0.1","positionSide":"SHORT","avgPrice":"60000","unrealizedProfit":"10","leverage":"20","isolated":true,"liquidationPrice":"70000","initialMargin":"300"}]}"#);
    assert!(h.engine.store().hedged());
    let p = &h.engine.store().positions()[0];
    assert_eq!(p.id, "BTCUSDT:short");
    assert_eq!(p.side, PositionSide::Short);
}

#[test]
fn every_partial_execution_is_emitted_once_including_repeated_terminal_events() {
    let mut h = Harness::ready();
    let partial = r#"{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","z":"0.05","l":"0.05","L":"59001","ap":"59001"}}"#;
    h.message(partial);
    assert_eq!(h.fills(), [(59001.0, 0.05)]);
    h.message(partial);
    assert!(h.fills().is_empty());
    let terminal = r#"{"e":"TRADE_UPDATE","E":1002,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"FILLED","q":"0.2","z":"0.2","l":"0.15","L":"59002","ap":"59001.75"}}"#;
    h.message(terminal);
    let fills = h.fills();
    assert_eq!(fills.len(), 1);
    assert!((fills[0].1 - 0.15).abs() < 1e-12);
    assert_eq!(fills[0].0, 59002.0);
    h.message(terminal);
    assert!(h.fills().is_empty());
    assert_eq!(
        h.engine.store().order(ORDER_ID).unwrap().status,
        OrderStatus::Closed
    );
    h.message(partial);
    assert!(h.fills().is_empty());
    assert_eq!(
        h.engine.store().order(ORDER_ID).unwrap().status,
        OrderStatus::Closed
    );
}

// AGT-83: a last-fill row's trade id `t` is the fill identity; an idless row keeps the order id.
#[test]
fn trade_id_is_the_fill_identity_and_equal_partials_stay_distinct() {
    let mut h = Harness::ready();
    for (time, filled, trade) in [
        (1001, "0.05", r#","t":"t1""#),
        (1002, "0.1", r#","t":"t2""#),
        (1003, "0.15", ""),
    ] {
        h.message(&format!(
            r#"{{"e":"ORDER_TRADE_UPDATE","E":{time},"o":{{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","z":"{filled}","l":"0.05","L":"59001","ap":"59001"{trade}}}}}"#
        ));
    }
    let identities: Vec<_> = wire::fills(h.engine.take_frame(h.now).unwrap())
        .unwrap()
        .into_iter()
        .map(|fill| (fill.id, fill.order_id, (fill.amount * 1e6).round()))
        .collect();
    // The frame writes the order id where `Fill.id` is None (`fill_output::event_id`).
    assert_eq!(
        identities,
        ["t1", "t2", ORDER_ID].map(|id| (Some(id.to_owned()), ORDER_ID.to_owned(), 50_000.0))
    );
}

#[test]
fn expired_key_closes_stale_socket_and_recovery_is_single_owner() {
    let mut h = Harness::ready();
    let old = h.private();
    h.message(r#"{"e":"listenKeyExpired"}"#);
    assert_eq!(h.closed, [old]);
    h.fire_recovery();
    let key = h.take(KEY);
    h.event(Event::WsClosed {
        socket: old,
        code: 1000,
    });
    assert!(!h.requests.iter().any(|r| r.url.contains(KEY)));
    h.reply(key.id, 200, r#"{"code":0,"data":{"listenKey":"key-two"}}"#);
    let new = h.private();
    assert_ne!(old, new);
    h.event(Event::WsMessage {
        socket: old,
        text: r#"{"e":"listenKeyExpired"}"#,
    });
    assert_eq!(h.private(), new);
    assert!(!h.requests.iter().any(|r| r.url.contains(KEY)));
}

#[test]
fn transient_key_failure_retries_and_keepalive_expiry_rebuilds() {
    let mut h = Harness::new();
    h.respond(KEY, 500, r#"{"code":100500,"msg":"busy"}"#);
    h.fire_at(31000.0);
    h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
    h.event(Event::WsOpened {
        socket: h.private(),
    });
    h.fire_at(1_831_000.0);
    let put = h.take(KEY);
    assert_eq!(put.method, Method::Put);
    assert!(put.url.contains("listenKey=key-one"));
    assert!(!put.url.contains("signature"));
    h.reply(
        put.id,
        404,
        r#"{"code":100001,"msg":"listen key does not exist"}"#,
    );
    assert!(
        !h.requests
            .iter()
            .any(|r| r.method == Method::Post && r.url.contains(KEY))
    );
    h.fire_recovery();
    assert!(
        h.requests
            .iter()
            .any(|r| r.method == Method::Post && r.url.contains(KEY))
    );
}

#[test]
fn stale_keepalive_response_cannot_install_timer_for_replaced_key() {
    let mut h = Harness::ready();
    h.fire_at(1_801_000.0);
    let put = h.take(KEY);
    h.message(r#"{"e":"listenKeyExpired"}"#);
    h.fire_recovery();
    let key = h.take(KEY);
    h.reply(put.id, 200, r#"{"code":0}"#);
    assert!(!h.timers.iter().any(|(_, at)| *at == h.now + 1_800_000.0));
    h.reply(key.id, 200, r#"{"listenKey":"replacement"}"#);
    assert!(
        h.sockets
            .last()
            .unwrap()
            .1
            .ends_with("listenKey=replacement")
    );
}

#[test]
fn private_watchdog_recovers_a_silent_connection_and_replies_to_ping() {
    let mut h = Harness::ready();
    h.message("Ping");
    assert!(h.sent.iter().any(|(_, s)| s == "Pong"));
    h.fire_latest_due(16000.0);
    h.fire_latest_due(31000.0);
    h.fire_latest_due(46000.0); // Last receive was at 1001.
    assert!(h.requests.iter().all(|r| !r.url.contains(KEY)));
    h.fire_latest_due(61000.0);
    h.fire_recovery();
    assert!(h.requests.iter().any(|r| r.url.contains(KEY)));
    assert_eq!(h.closed.len(), 1);
}

#[test]
fn stale_rest_positions_cannot_restore_a_closed_position() {
    let mut h = Harness::ready();
    h.fire_at(3000.0);
    let positions = h.take(POSITIONS);
    h.message(r#"{"e":"ACCOUNT_UPDATE","a":{"P":[{"s":"BTC-USDT","pa":"0","ep":"60000","up":"0","ps":"BOTH","mt":"cross"}]}}"#);
    assert!(h.engine.store().positions().is_empty());
    h.reply(positions.id, 200, POSITION);
    assert!(h.engine.store().positions().is_empty());
}

#[test]
fn stale_rest_orders_cannot_resurrect_a_terminal_order() {
    let mut h = Harness::ready();
    h.poll_late(26000.0);
    let orders = h.take(ORDERS);
    h.message(r#"{"e":"ORDER_TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"CANCELED","q":"0.2","z":"0"}}"#);
    h.reply(orders.id, 200, OPEN);
    assert_eq!(
        h.engine.store().order(ORDER_ID).unwrap().status,
        OrderStatus::Canceled
    );
    h.respond(ORDERS, 200, OPEN);
    assert!(h.engine.store().orders().is_empty());
}

#[test]
fn orders_snapshot_crossing_the_store_write_fence_does_not_publish() {
    let mut h = Harness::ready();
    h.poll_late(26000.0);
    let read = h.take(ORDERS);
    h.engine.store_mut().invalidate_order_snapshots();
    h.reply(read.id, 200, r#"{"code":0,"data":[]}"#);
    assert!(
        h.engine.store().order(ORDER_ID).is_some(),
        "a read issued before the Store write fence must not clear current orders"
    );
    let fresh = h.take(ORDERS);
    h.reply(fresh.id, 200, r#"{"code":0,"data":[]}"#);
    assert!(h.engine.store().orders().is_empty());
}

#[test]
fn accepted_cancel_keeps_its_order_state_when_an_older_read_arrives() {
    let mut h = Harness::ready();
    h.poll_late(26000.0);
    let read = h.take(ORDERS);
    h.event(Event::Command(Command::CancelOrders {
        command: 991,
        ids: vec![ORDER_ID.into()],
    }));
    h.respond("/trade/order", 200, r#"{"code":0,"data":{}}"#);
    assert_eq!(
        h.engine.store().order(ORDER_ID).unwrap().status,
        OrderStatus::Canceled
    );
    h.reply(read.id, 200, OPEN);
    assert_eq!(
        h.engine.store().order(ORDER_ID).unwrap().status,
        OrderStatus::Canceled
    );
    assert_eq!(
        h.done
            .iter()
            .filter(|(id, result)| *id == 991 && result.is_ok())
            .count(),
        1
    );
}

#[test]
fn a_nineteen_digit_trigger_id_reaches_its_cancel_exactly() {
    // TEALSTREET-NEXT-EH0: 19-digit trigger ids sit above 2^53; this one has no
    // exact f64, so any float hop between the venue row and the cancel would show.
    const TRIGGER_ID: &str = "1995023456789012345";
    let mut h = Harness::ready_with_orders(&format!(
        r#"{{"code":0,"data":{{"orders":[{{"orderId":{TRIGGER_ID},"symbol":"BTC-USDT","type":"TRIGGER_MARKET","side":"SELL","status":"NEW","origQty":"0.1","executedQty":"0","price":"0","stopPrice":"55000","positionSide":"BOTH","workingType":"MARK_PRICE","reduceOnly":true}}]}}}}"#
    ));
    assert!(h.engine.store().order(TRIGGER_ID).is_some());
    h.event(Event::Command(Command::CancelOrders {
        command: 993,
        ids: vec![TRIGGER_ID.into()],
    }));
    let cancel = h.take("/trade/order");
    assert_eq!(cancel.method, safe_cex_engine::Method::Delete);
    let (path, query) = cancel.url.split_once('?').expect("signed query");
    assert!(path.ends_with("/openApi/swap/v2/trade/order"));
    let names: Vec<_> = query
        .split('&')
        .map(|pair| pair.split_once('=').expect("query pair"))
        .collect();
    assert_eq!(
        names.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        ["orderId", "symbol", "timestamp", "signature"]
    );
    assert_eq!(names[0].1, TRIGGER_ID);
    assert_eq!(names[1].1, "BTC-USDT");
    assert!(names[2].1.bytes().all(|b| b.is_ascii_digit()));
    assert_eq!(cancel.body, None);
    h.reply(
        cancel.id,
        200,
        r#"{"code":109400,"msg":"Invalid parameters, err: The request you constructed does not meet the requirements","data":{}}"#,
    );
    assert!(
        h.requests.iter().all(|r| !r.url.contains("/trade/order?")),
        "a generic 109400 is not resent"
    );
    let (_, error) = h.failures.iter().find(|(id, _)| *id == 993).unwrap();
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::InvalidInput));
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert_eq!(
        h.engine.store().order(TRIGGER_ID).unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn a_placed_trigger_cancels_by_the_exact_numeric_id_its_ack_carried() {
    const TRIGGER_ID: &str = "1995023456789012345";
    const FLAT: &str = r#"{"code":0,"data":[]}"#;
    const NONE: &str = r#"{"code":0,"data":{"orders":[]}}"#;
    let mut h = Harness::new();
    h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
    h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
    h.respond(POSITIONS, 200, FLAT);
    h.respond(BALANCE, 200, BALANCES);
    h.respond(ORDERS, 200, NONE);
    h.event(Event::WsOpened {
        socket: h.private(),
    });
    h.respond(POSITIONS, 200, FLAT);
    h.respond(BALANCE, 200, BALANCES);
    h.respond(ORDERS, 200, NONE);
    h.event(Event::Command(Command::PlaceOrders {
        command: 994,
        orders: vec![
            serde_json::from_value(serde_json::json!({
                "symbol":"BTCUSDT", "type":"stop_market", "side":"sell",
                "amount":0.1, "price":55000
            }))
            .unwrap(),
        ],
    }));
    let place = h.take("/openApi/swap/v2/trade/order");
    assert!(
        place
            .body
            .as_deref()
            .is_some_and(|b| b.contains(r#""type":"TRIGGER_MARKET""#)),
        "{:?}",
        place.body
    );
    h.reply(
        place.id,
        200,
        &format!(
            r#"{{"code":0,"msg":"","data":{{"order":{{"symbol":"BTC-USDT","orderId":{TRIGGER_ID},"side":"SELL","positionSide":"BOTH","type":"TRIGGER_MARKET","quantity":0.1,"stopPrice":55000,"workingType":"MARK_PRICE","reduceOnly":true,"status":"NEW"}}}}}}"#
        ),
    );
    let placed = h
        .done
        .iter()
        .find(|(id, _)| *id == 994)
        .and_then(|(_, r)| r.as_ref().ok())
        .unwrap_or_else(|| panic!("{:?}", h.done));
    // The caller cancels by the id the place command returns, so pin that parse too.
    let returned: Vec<String> = serde_json::from_str(placed).unwrap();
    assert_eq!(returned, [TRIGGER_ID]);
    assert!(
        h.engine.store().order(&returned[0]).is_some(),
        "{:?}",
        h.engine.store().orders()
    );
    h.event(Event::Command(Command::CancelOrders {
        command: 995,
        ids: returned,
    }));
    let cancel = h.take("/trade/order");
    assert_eq!(cancel.method, safe_cex_engine::Method::Delete);
    let query = cancel.url.split_once('?').expect("signed query").1;
    assert!(
        query.starts_with(&format!("orderId={TRIGGER_ID}&symbol=BTC-USDT&timestamp=")),
        "{query}"
    );
}

#[test]
fn a_socket_trigger_cancels_by_the_exact_numeric_id_its_frame_carried() {
    const TRIGGER_ID: &str = "1995023456789012347";
    let mut h = Harness::ready();
    h.message(&format!(
        r#"{{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{{"i":{TRIGGER_ID},"s":"BTC-USDT","o":"TRIGGER_MARKET","S":"SELL","X":"NEW","q":"0.1","z":"0","p":"0","sp":"55000","ps":"BOTH","wt":"MARK_PRICE","ro":true}}}}"#
    ));
    assert!(
        h.engine.store().order(TRIGGER_ID).is_some(),
        "{:?}",
        h.engine.store().orders()
    );
    h.event(Event::Command(Command::CancelOrders {
        command: 996,
        ids: vec![TRIGGER_ID.into()],
    }));
    let cancel = h.take("/trade/order");
    let query = cancel.url.split_once('?').expect("signed query").1;
    assert!(
        query.starts_with(&format!("orderId={TRIGGER_ID}&symbol=BTC-USDT&timestamp=")),
        "{query}"
    );
}

#[test]
fn an_uncrossed_orders_snapshot_still_publishes() {
    let mut h = Harness::ready();
    h.poll_late(26000.0);
    let read = h.take(ORDERS);
    h.reply(read.id, 200, r#"{"code":0,"data":[]}"#);
    assert!(h.engine.store().orders().is_empty());
}

#[test]
fn a_full_store_replacement_after_a_reads_release_refuses_that_read() {
    // Read covers (docs/plans/RUST_FRAME_FED_READ_COVER.md §4.1): rows replaced
    // after a read went out are newer than it, so it may not overwrite them.
    // This replaces the earlier rule that a sibling publication left the read
    // valid; BingX's own only full replacement is a keyless startup, with no read.
    let mut h = Harness::ready();
    h.poll_late(26000.0);
    let read = h.take(ORDERS);
    h.engine.store_mut().set_orders(Vec::new());
    h.reply(read.id, 200, OPEN);
    assert!(h.engine.store().order(ORDER_ID).is_none());
}

#[test]
fn an_incomplete_new_read_keeps_the_clean_witness_for_an_older_stale_response() {
    let mut h = Harness::ready();
    h.poll_late(9000.0);
    let old = h.take(ORDERS);
    h.now += 1.;
    h.event(Event::Command(Command::CancelOrders {
        command: 992,
        ids: vec![ORDER_ID.into()],
    }));
    h.respond(
        "/trade/order",
        200,
        r#"{"code":80016,"msg":"order not exist"}"#,
    );
    h.respond(ORDERS, 200, OPEN);
    for at in [11000., 13000., 15000., 17000.] {
        h.fire_at(at);
    }
    let incomplete = h.take(ORDERS);
    h.reply(
        incomplete.id,
        200,
        r#"{"code":0,"data":{"orders":[{"orderId":8389765519993909000}]}}"#,
    );
    assert!(h.engine.store().order(ORDER_ID).is_some());
    h.reply(old.id, 200, r#"{"code":0,"data":[]}"#);
    assert!(h.engine.store().order(ORDER_ID).is_some());
    assert!(
        h.requests
            .iter()
            .all(|request| !request.url.contains(ORDERS)),
        "a clean current snapshot still suppresses a redundant read after an incomplete successor"
    );
}

#[test]
fn http_200_error_envelopes_and_malformed_snapshots_preserve_state() {
    let mut h = Harness::ready();
    h.poll_late(26000.0);
    h.respond(
        POSITIONS,
        200,
        r#"{"data":[],"code":100004,"msg":"denied"}"#,
    );
    h.respond(
        ORDERS,
        200,
        r#"{"code":100004,"msg":"denied","data":{"orders":[]}}"#,
    );
    h.respond(BALANCE, 200, r#"{"code":100004,"msg":"denied","data":[]}"#);
    assert_eq!(h.engine.store().positions().len(), 1);
    assert_eq!(h.engine.store().orders().len(), 1);
    assert_eq!(h.engine.store().balance().total, 1000.0);
    h.fire_at(28000.0);
    h.respond(
        POSITIONS,
        200,
        r#"{"code":0,"data":[{"symbol":"BTC-USDT"}]}"#,
    );
    assert_eq!(h.engine.store().positions().len(), 1);
}

#[test]
fn position_packets_insert_new_rows_and_config_updates_preserve_side_settings() {
    let mut h = Harness::ready();
    h.message(r#"{"e":"ACCOUNT_UPDATE","a":{"P":[{"s":"BTC-USDT","pa":"-0.3","ep":"62000","up":"7","ps":"BOTH","mt":"isolated"}]}}"#);
    let p = &h.engine.store().positions()[0];
    assert_eq!(p.side, PositionSide::Short);
    assert_eq!(p.contracts, 0.3);
    assert_eq!(p.margin_type, Some(MarginType::Isolated));
    h.message(r#"{"e":"ACCOUNT_CONFIG_UPDATE","ac":{"s":"BTC-USDT","l":25,"S":15,"mt":"cross"}}"#);
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 25.0);
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().buy_leverage,
        Some(25.0)
    );
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().sell_leverage,
        Some(15.0)
    );
    assert_eq!(h.engine.store().positions()[0].leverage, 15.0);
    h.engine.store_mut().set_hedged(true);
    h.message(r#"{"e":"ACCOUNT_CONFIG_UPDATE","ac":{"s":"BTC-USDT","l":30}}"#);
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().buy_leverage,
        Some(30.0)
    );
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().sell_leverage,
        Some(15.0)
    );
    assert_eq!(h.engine.store().positions()[0].leverage, 15.0);
}

#[test]
fn hedge_position_snapshots_preserve_both_leverage_rails_in_either_order() {
    for rows in [
        r#"[{"symbol":"BTC-USDT","positionAmt":"-0.1","positionSide":"SHORT","avgPrice":"60000","unrealizedProfit":"0","leverage":7,"isolated":true,"liquidationPrice":0},{"symbol":"BTC-USDT","positionAmt":"0.1","positionSide":"LONG","avgPrice":"60000","unrealizedProfit":"0","leverage":5,"isolated":true,"liquidationPrice":0}]"#,
        r#"[{"symbol":"BTC-USDT","positionAmt":"0.1","positionSide":"LONG","avgPrice":"60000","unrealizedProfit":"0","leverage":5,"isolated":true,"liquidationPrice":0},{"symbol":"BTC-USDT","positionAmt":"-0.1","positionSide":"SHORT","avgPrice":"60000","unrealizedProfit":"0","leverage":7,"isolated":true,"liquidationPrice":0}]"#,
    ] {
        let mut h = Harness::ready();
        h.engine.store_mut().set_hedged(true);
        h.fire_at(3000.0);
        h.respond(POSITIONS, 200, &format!(r#"{{"code":0,"data":{rows}}}"#));
        let setting = h.engine.store().setting("BTCUSDT").unwrap();
        assert_eq!(setting.leverage, 5.0);
        assert_eq!(setting.buy_leverage, Some(5.0));
        assert_eq!(setting.sell_leverage, Some(7.0));
    }
}

#[test]
fn hedge_snapshot_does_not_erase_the_configured_flat_opposite_leg() {
    let mut h = Harness::ready();
    h.engine.store_mut().set_hedged(true);
    h.engine.store_mut().update_setting("BTCUSDT", |s| {
        s.leverage = 2.0;
        s.buy_leverage = Some(2.0);
        s.sell_leverage = Some(7.0);
    });
    h.fire_at(3000.0);
    h.respond(POSITIONS, 200, r#"{"code":0,"data":[{"symbol":"BTC-USDT","positionAmt":"0.1","positionSide":"LONG","avgPrice":"60000","unrealizedProfit":"0","leverage":5,"isolated":true,"liquidationPrice":0}]}"#);
    let setting = h.engine.store().setting("BTCUSDT").unwrap();
    assert_eq!(setting.leverage, 5.0);
    assert_eq!(setting.buy_leverage, Some(5.0));
    assert_eq!(setting.sell_leverage, Some(7.0));
}

#[test]
fn flat_snapshot_is_authoritative_but_missing_data_is_not() {
    let mut h = Harness::ready();
    h.fire_at(3000.0);
    h.respond(POSITIONS, 200, r#"{"code":0,"data":[]}"#);
    assert!(h.engine.store().positions().is_empty());
    h.fire_at(5000.0);
    h.respond(POSITIONS, 200, r#"{"code":0,"msg":"missing"}"#);
    assert!(h.logs.iter().any(|s| s.contains("expected list")));
}

#[test]
fn startup_partial_snapshot_seeds_fill_baseline() {
    let partial = OPEN
        .replace("\"executedQty\":\"0\"", "\"executedQty\":\"0.05\"")
        .replace("\"status\":\"NEW\"", "\"status\":\"PARTIALLY_FILLED\"");
    let mut h = Harness::ready_with_orders(&partial);
    h.message(r#"{"e":"ORDER_TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","z":"0.1","l":"0.05","L":"59002"}}"#);
    let fills = h.fills();
    assert_eq!(fills.len(), 1);
    assert!((fills[0].1 - 0.05).abs() < 1e-12);
}

#[test]
fn reconnect_snapshot_does_not_replay_historical_gap_at_new_execution_price() {
    let partial = OPEN
        .replace("\"executedQty\":\"0\"", "\"executedQty\":\"0.05\"")
        .replace("\"status\":\"NEW\"", "\"status\":\"PARTIALLY_FILLED\"");
    let mut h = Harness::ready_with_orders(&partial);
    h.event(Event::WsClosed {
        socket: h.private(),
        code: 1006,
    });
    h.fire_recovery();
    h.respond(KEY, 200, r#"{"listenKey":"reconnected"}"#);
    h.event(Event::WsOpened {
        socket: h.private(),
    });
    let after_gap = partial.replace("\"executedQty\":\"0.05\"", "\"executedQty\":\"0.15\"");
    h.respond(ORDERS, 200, &after_gap);
    h.message(r#"{"e":"ORDER_TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"FILLED","q":"0.2","z":"0.2","l":"0.05","L":"59003"}}"#);
    let fills = h.fills();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].0, 59003.0);
    assert!((fills[0].1 - 0.05).abs() < 1e-12);
}

#[test]
fn reconnect_execution_before_snapshot_uses_only_last_execution_quantity() {
    let partial = OPEN.replace("\"executedQty\":\"0\"", "\"executedQty\":\"0.05\"");
    let mut h = Harness::ready_with_orders(&partial);
    h.message(r#"{"e":"ORDER_TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"FILLED","q":"0.2","z":"0.2","l":"0.05","L":"59003"}}"#);
    let fills = h.fills();
    assert_eq!(fills.len(), 1);
    assert!((fills[0].1 - 0.05).abs() < 1e-12);
}

#[test]
fn liquidation_execution_emits_fill_even_without_an_ordinary_order_type() {
    let mut h = Harness::ready();
    let liquidation = r#"{"e":"ORDER_TRADE_UPDATE","o":{"i":8389765519993909001,"s":"BTC-USDT","o":"LIQUIDATION","S":"SELL","X":"FILLED","q":"0.1","z":"0.1","l":"0.1","L":"50000"}}"#;
    h.message(liquidation);
    assert_eq!(h.fills(), [(50000.0, 0.1)]);
    h.message(liquidation);
    assert!(h.fills().is_empty());
}

#[test]
fn position_poll_is_two_seconds_with_orders_and_balance_offset_by_four_seconds() {
    let mut h = Harness::ready();
    h.fire_at(3000.0);
    assert!(h.requests.iter().any(|r| r.url.contains(POSITIONS)));
    assert!(
        !h.requests
            .iter()
            .any(|r| r.url.contains(ORDERS) || r.url.contains(BALANCE))
    );
    h.respond(POSITIONS, 200, POSITION);
    h.fire_at(5000.0);
    assert!(h.requests.iter().any(|r| r.url.contains(ORDERS)));
    assert!(!h.requests.iter().any(|r| r.url.contains(BALANCE)));
    h.respond(ORDERS, 200, OPEN);
    h.respond(POSITIONS, 200, POSITION);
    h.fire_at(7000.0);
    h.respond(POSITIONS, 200, POSITION);
    h.fire_at(9000.0);
    assert!(h.requests.iter().any(|r| r.url.contains(BALANCE)));
    assert!(!h.requests.iter().any(|r| r.url.contains(ORDERS)));
}

#[test]
fn terminal_without_cumulative_quantity_keeps_replay_protection() {
    let mut h = Harness::ready();
    let terminal = r#"{"e":"ORDER_TRADE_UPDATE","E":1002,"o":{"i":8389765519993909001,"s":"BTC-USDT","o":"MARKET","S":"BUY","X":"FILLED","q":"0.2","l":"0.2","L":"59002"}}"#;
    h.message(terminal);
    assert_eq!(h.fills(), [(59002.0, 0.2)]);
    h.message(terminal);
    assert!(h.fills().is_empty());
}

#[test]
fn cumulative_and_non_cumulative_copies_share_execution_identity() {
    for cumulative_first in [true, false] {
        let mut h = Harness::ready();
        let event = |kind: &str, cumulative: bool| {
            format!(
                r#"{{"e":"{kind}","E":1001,"o":{{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","p":"59000","t":"execution-one","T":1001,"l":"0.05","L":"59001"{}}}}}"#,
                if cumulative { r#", "z":"0.05""# } else { "" }
            )
        };
        h.message(&event("ORDER_TRADE_UPDATE", cumulative_first));
        assert_eq!(h.fills(), [(59001.0, 0.05)]);
        h.message(&event("TRADE_UPDATE", !cumulative_first));
        assert!(h.fills().is_empty());
        h.message(&event("TRADE_UPDATE", false).replace("\"T\":1001", "\"T\":1002"));
        assert!(h.fills().is_empty());
        let order = h.engine.store().order(ORDER_ID).unwrap();
        assert_eq!(order.filled, 0.05);
        assert!((order.remaining - 0.15).abs() < 1e-12);
    }
}

#[test]
fn a_partial_without_cumulative_size_updates_the_live_order_without_amend_proof() {
    let mut h = Harness::ready();
    h.message(r#"{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","p":"59000","t":"partial-one","T":1001,"l":"0.05","L":"59001","ps":"BOTH","f":"GTC"}}"#);
    assert_eq!(h.fills(), [(59001.0, 0.05)]);
    let order = h.engine.store().order(ORDER_ID).unwrap();
    assert_eq!(order.filled, 0.05);
    assert!((order.remaining - 0.15).abs() < 1e-12);
    h.event(Event::Command(safe_cex_engine::Command::AmendOrder {
        command: 42,
        id: ORDER_ID.into(),
        price: None,
        amount: Some(0.3),
    }));
    assert!(!h.requests.iter().any(|r| r.url.contains("/trade/amend")));
}

#[test]
fn mixed_partial_and_terminal_replays_keep_quantities_monotonic() {
    let mut h = Harness::ready();
    h.message(r#"{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","t":"partial-one","T":1001,"l":"0.05","L":"59001"}}"#);
    assert_eq!(h.fills(), [(59001.0, 0.05)]);
    let terminal = r#"{"e":"TRADE_UPDATE","E":1002,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"FILLED","q":"0.2","t":"terminal-one","T":1002,"l":"0.15","L":"59002"}}"#;
    h.message(terminal);
    assert_eq!(h.fills(), [(59002.0, 0.15)]);
    let order = h.engine.store().order(ORDER_ID).unwrap();
    assert_eq!(order.status, OrderStatus::Closed);
    assert_eq!(order.filled, 0.2);
    assert_eq!(order.remaining, 0.0);
    h.message(&terminal.replace("\"l\":\"0.15\"", "\"z\":\"0.2\",\"l\":\"0.15\""));
    assert!(h.fills().is_empty());
    h.message(r#"{"e":"TRADE_UPDATE","E":1003,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","z":"0.05","t":"partial-one","T":1001,"l":"0.05","L":"59001"}}"#);
    assert!(h.fills().is_empty());
    assert_eq!(h.engine.store().order(ORDER_ID).unwrap().filled, 0.2);
    assert_eq!(
        h.engine.store().order(ORDER_ID).unwrap().status,
        OrderStatus::Closed
    );
    h.engine.store_mut().set_orders(Vec::new());
    h.message(terminal);
    assert!(h.fills().is_empty());
    h.message(&terminal.replace("\"l\":\"0.15\"", "\"z\":\"0.2\",\"l\":\"0.15\""));
    assert!(h.fills().is_empty());
    assert!(h.engine.store().orders().is_empty());
}

#[test]
fn snapshot_started_before_a_non_cumulative_partial_cannot_roll_it_back() {
    let mut h = Harness::ready();
    h.fire_at(3000.0);
    h.respond(POSITIONS, 200, POSITION);
    h.fire_at(5000.0);
    let snapshot = h.take(ORDERS);
    h.message(r#"{"e":"ORDER_TRADE_UPDATE","E":5001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","t":"partial-one","T":5001,"l":"0.05","L":"59001"}}"#);
    assert_eq!(h.fills(), [(59001.0, 0.05)]);
    h.reply(snapshot.id, 200, OPEN);
    assert_eq!(h.engine.store().order(ORDER_ID).unwrap().filled, 0.05);
    assert!(h.requests.iter().any(|r| r.url.contains(ORDERS)));
}

#[test]
fn cumulative_growth_distinguishes_equal_fills_in_the_same_millisecond_without_trade_ids() {
    let mut h = Harness::ready();
    let partial = r#"{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","p":"59000","T":1001,"z":"0.05","l":"0.05","L":"59001"}}"#;
    h.message(partial);
    assert_eq!(h.fills(), [(59001.0, 0.05)]);
    h.message(&partial.replace("\"z\":\"0.05\"", "\"z\":\"0.1\""));
    assert_eq!(h.fills(), [(59001.0, 0.05)]);
    let order = h.engine.store().order(ORDER_ID).unwrap();
    assert_eq!(order.filled, 0.1);
    assert_eq!(order.remaining, 0.1);
    h.message(&partial.replace("\"z\":\"0.05\",", ""));
    assert!(h.fills().is_empty());
    assert_eq!(h.engine.store().order(ORDER_ID).unwrap().filled, 0.1);
}

#[test]
fn a_terminal_without_cumulative_size_accepts_a_unique_late_native_execution() {
    let mut h = Harness::ready();
    let terminal = r#"{"e":"ORDER_TRADE_UPDATE","E":1002,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"FILLED","q":"0.2","t":"second","T":1002,"l":"0.1","L":"59002"}}"#;
    h.message(terminal);
    assert_eq!(h.fills(), [(59002.0, 0.1)]);
    let order = h.engine.store().order(ORDER_ID).unwrap();
    assert_eq!(order.status, OrderStatus::Closed);
    assert_eq!(order.filled, 0.2);
    assert_eq!(order.remaining, 0.0);
    let partial = r#"{"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","t":"first","T":1001,"l":"0.1","L":"59001"}}"#;
    h.message(partial);
    assert_eq!(h.fills(), [(59001.0, 0.1)]);
    h.message(partial);
    assert!(h.fills().is_empty());
    h.message(terminal);
    assert!(h.fills().is_empty());
    assert_eq!(
        h.engine.store().order(ORDER_ID).unwrap().status,
        OrderStatus::Closed
    );
    assert_eq!(h.engine.store().order(ORDER_ID).unwrap().filled, 0.2);
}

#[test]
fn terminal_tombstones_suppress_unidentified_and_rest_covered_late_executions() {
    let terminal = r#"{"e":"ORDER_TRADE_UPDATE","E":1002,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"FILLED","q":"0.2","t":"second","T":1002,"l":"0.05","L":"59002"}}"#;
    let partial = r#"{"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","T":1001,"l":"0.05","L":"59001"}}"#;
    let mut h = Harness::ready();
    h.message(terminal);
    assert_eq!(h.fills(), [(59002.0, 0.05)]);
    h.message(partial);
    assert!(h.fills().is_empty());
    let snapshot = OPEN.replace("\"executedQty\":\"0\"", "\"executedQty\":\"0.05\"");
    let mut h = Harness::ready_with_orders(&snapshot);
    h.message(terminal);
    assert_eq!(h.fills(), [(59002.0, 0.05)]);
    h.message(&partial.replace("\"T\":1001", "\"t\":\"historical-first\",\"T\":1001"));
    assert!(h.fills().is_empty());
    assert_eq!(h.engine.store().order(ORDER_ID).unwrap().filled, 0.2);
    assert_eq!(h.engine.store().order(ORDER_ID).unwrap().remaining, 0.0);
}

// Drive the actual account loop through slow/fast updates, a parked stale callback,
// and a resumed read. Other timers are deliberately not fired.
fn policy_poll_read<V: safe_cex_engine::Venue>(
    engine: &mut safe_cex_engine::Engine<V>,
    now: f64,
    endpoint: &str,
) -> (f64, Vec<safe_cex_engine::HttpRequest>) {
    use safe_cex_engine::{Action, Event};
    engine.drain_actions().for_each(drop);
    engine.handle(
        now,
        Event::PollScaleChanged {
            scale: 60_000.0 / POLL_MS,
        },
    );
    let slow: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            Action::Http(_) => panic!("policy updates must not issue account reads"),
            _ => None,
        })
        .collect();
    assert_eq!(slow.len(), 1, "exactly one recurring account poll");
    assert_eq!(slow[0].1, now + 60_000.0);
    engine.handle(
        now + 1.0,
        Event::PollScaleChanged {
            scale: 1_500.0 / POLL_MS,
        },
    );
    let fast: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(fast.len(), 1);
    assert_eq!(fast[0].1, now + 1_501.0);
    engine.handle(
        now + 2.0,
        Event::PollScaleChanged {
            scale: f64::INFINITY,
        },
    );
    let paused: Vec<_> = engine.drain_actions().collect();
    assert!(
        paused
            .iter()
            .any(|a| matches!(a, Action::ClearTimer { timer } if *timer == fast[0].0))
    );
    assert!(!paused.iter().any(|a| matches!(a, Action::SetTimer { .. })));
    engine.handle(now + 1_501.0, Event::TimerFired { timer: fast[0].0 });
    assert!(!engine.drain_actions().any(|a| matches!(a, Action::Http(_))));
    engine.handle(
        now + 90_000.0,
        Event::PollScaleChanged {
            scale: 1_500.0 / POLL_MS,
        },
    );
    let resumed: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(resumed.len(), 1);
    assert_eq!(resumed[0].1, now + 91_500.0);
    engine.handle(
        now + 91_500.0,
        Event::TimerFired {
            timer: resumed[0].0,
        },
    );
    let reads: Vec<_> = safe_cex_engine::test_support::prepared_actions(engine, now + 91_500.0)
        .into_iter()
        .filter_map(|a| match a {
            Action::Http(request) => Some(request),
            _ => None,
        })
        .collect();
    assert!(
        reads.iter().any(|r| r.url.contains(endpoint)),
        "actual resumed account HTTP: {reads:?}"
    );
    let completed_at = now + 91_501.0;
    engine.handle(
        completed_at,
        Event::PollScaleChanged {
            scale: f64::INFINITY,
        },
    );
    assert!(
        !engine
            .drain_actions()
            .any(|a| matches!(a, Action::SetTimer { .. }))
    );
    (completed_at, reads)
}

fn policy_poll_after_completion<V: safe_cex_engine::Venue>(
    engine: &mut safe_cex_engine::Engine<V>,
    now: f64,
) {
    use safe_cex_engine::{Action, Event};
    // A response may schedule an ordinary repair/deadline, but the parked poll
    // itself must still be registered and adopt this newest policy.
    engine.drain_actions().for_each(drop);
    engine.handle(
        now,
        Event::PollScaleChanged {
            scale: 30_000.0 / POLL_MS,
        },
    );
    let times: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::SetTimer { at_ms, .. } => Some(at_ms),
            _ => None,
        })
        .collect();
    assert_eq!(times, vec![now + 30_000.0]);
}

#[test]
fn recurring_account_poll_obeys_live_policy_and_completion() {
    let mut h = Harness::ready();
    let now = h.now;
    let engine = &mut h.engine;
    let (now, mut reads) = policy_poll_read(engine, now, "positions");
    for _ in 0..12 {
        if reads.is_empty() {
            break;
        }
        for r in reads {
            let body = if r.url.contains("balance") {
                BALANCES
            } else if r.url.contains("positions") {
                POSITION
            } else {
                r#"{"code":0,"data":{"orders":[]}}"#
            };
            engine.handle(
                now,
                safe_cex_engine::Event::HttpResponse {
                    request: r.id,
                    response: safe_cex_engine::Response {
                        status: 200,
                        headers: "",
                        body,
                    },
                },
            );
        }
        reads = engine
            .drain_actions()
            .filter_map(|a| match a {
                safe_cex_engine::Action::Http(r) => Some(r),
                _ => None,
            })
            .collect();
    }
    assert!(reads.is_empty(), "account cycle must complete");
    policy_poll_after_completion(engine, now);
}
// ETH-USDT is a malformed contract row (identity only); MISSING-USDT is not listed at all.
const PARTIAL_MARKETS: &str = r#"{"code":0,"data":[{"symbol":"BTC-USDT","asset":"BTC","currency":"USDT","status":1,"quantityPrecision":4,"pricePrecision":1,"tradeMinLimit":"0.0001","maxLongLeverage":125},{"symbol":"ETH-USDT","asset":"ETH"}]}"#;
const BOTH_MARKETS: &str = r#"{"code":0,"data":[{"symbol":"ETH-USDT","asset":"ETH","currency":"USDT","status":1,"quantityPrecision":3,"pricePrecision":2,"tradeMinLimit":"0.001","maxLongLeverage":100},{"symbol":"BTC-USDT","asset":"BTC","currency":"USDT","status":1,"quantityPrecision":4,"pricePrecision":1,"tradeMinLimit":"0.0001","maxLongLeverage":125}]}"#;

fn with_markets(markets: &str) -> Harness {
    let mut h = Harness::unstarted();
    h.respond("/quote/contracts", 200, markets);
    h.respond("/quote/ticker", 200, DAILY);
    h.respond("/quote/premiumIndex", 200, PREMIUM);
    h
}
// Prepends a copy of the body's only row on another market.
fn two_rows(body: &str, symbol: &str, id: &str) -> String {
    let open = body.find('[').unwrap() + 1;
    let close = body.rfind(']').unwrap();
    let extra = body[open..close]
        .replace("BTC-USDT", symbol)
        .replace(ORDER_ID, id)
        .replace("\"client\"", "\"other\"");
    body.replacen('[', &format!("[{extra},"), 1)
}

#[test]
fn owned_position_and_order_on_uncatalogued_market_are_skipped_and_the_snapshot_commits() {
    let mut h = Harness::new();
    h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
    h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
    h.respond(
        POSITIONS,
        200,
        &two_rows(POSITION, "MISSING-USDT", ORDER_ID),
    );
    h.respond(BALANCE, 200, BALANCES);
    h.respond(ORDERS, 200, &two_rows(OPEN, "MISSING-USDT", "77"));
    let store = h.engine.store();
    let loaded = store.loaded();
    assert!(loaded.positions && loaded.balance && loaded.orders);
    assert_eq!(store.balance().total, 1000.0);
    assert_eq!(store.positions().len(), 1);
    assert_eq!(store.positions()[0].symbol, "BTCUSDT");
    assert_eq!(store.orders().len(), 1);
    assert_eq!(store.orders()[0].id, ORDER_ID);
    for kind in ["position", "order"] {
        let needle = format!("Skipping BingX {kind} on uncatalogued market MISSINGUSDT");
        assert!(h.logs.iter().any(|log| log.contains(&needle)), "{kind}");
    }
}

#[test]
fn a_position_on_a_malformed_market_is_skipped_and_the_rest_show() {
    let mut h = with_markets(PARTIAL_MARKETS);
    h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
    h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
    h.respond(POSITIONS, 200, POSITION);
    h.respond(BALANCE, 200, BALANCES);
    h.respond(ORDERS, 200, OPEN);
    assert_eq!(h.engine.store().positions()[0].contracts, 0.1);
    h.fire_at(3000.0);
    let changed = POSITION.replace("\"0.1\"", "\"0.4\"");
    h.respond(POSITIONS, 200, &two_rows(&changed, "ETH-USDT", ORDER_ID));
    assert_eq!(h.engine.store().positions().len(), 1);
    assert_eq!(h.engine.store().positions()[0].contracts, 0.4);
    assert!(
        h.logs
            .iter()
            .any(|log| log.contains("Skipping BingX position on unreadable market ETHUSDT")),
        "{:?}",
        h.logs
    );
}

#[test]
fn a_working_order_on_a_malformed_market_is_skipped_and_the_snapshot_loads() {
    for (symbol, status, loaded) in [
        ("ETH-USDT", "NEW", true),
        ("ETH-USDT", "FILLED", true),
        ("MISSING-USDT", "NEW", true),
    ] {
        let mut h = with_markets(PARTIAL_MARKETS);
        h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
        h.respond(
            ORDERS,
            200,
            &OPEN.replace("BTC-USDT", symbol).replace("NEW", status),
        );
        assert_eq!(
            h.engine.store().loaded().orders,
            loaded,
            "{symbol} {status}"
        );
    }
}

#[test]
fn partial_catalogue_commits_then_rereads_without_a_second_account_start() {
    let mut h = with_markets(PARTIAL_MARKETS);
    assert!(h.engine.store().market("BTCUSDT").is_some());
    assert!(h.engine.store().market("ETHUSDT").is_none());
    h.take(KEY);
    h.take(MODE);
    h.requests.clear();
    let sockets = h.sockets.len();
    h.fire_retry(1000.0, 1000.0);
    h.respond("/quote/contracts", 200, BOTH_MARKETS);
    assert!(
        h.engine.store().market("ETHUSDT").is_some(),
        "repaired market"
    );
    assert!(h.engine.store().market("BTCUSDT").is_some());
    assert!(
        h.requests.is_empty(),
        "no ticker reseed or account restart: {:?}",
        h.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
    assert_eq!(h.sockets.len(), sockets);
    // BTC moved from market row 0 to 1; live ticks must still reach its seeded ticker.
    let public = h
        .sockets
        .iter()
        .find(|(_, url)| !url.contains("listenKey="))
        .unwrap()
        .0;
    h.event(Event::WsOpened { socket: public });
    h.event(Event::WsMessage {
        socket: public,
        text: r#"{"dataType":"market.contracts","data":{"contracts":[{"symbol":"BTC-USDT","tradePrice":"61000","fairPrice":"61001","indexPrice":"61002","fundingRate":"0.01"}]}}"#,
    });
    assert_eq!(h.engine.store().ticker("BTCUSDT").unwrap().last, 61000.0);
}

#[test]
fn polling_ahead_of_stream_preserves_each_delayed_execution_once() {
    let mut h = Harness::ready();
    h.fire_at(3000.0);
    h.fire_at(5000.0);
    h.respond(
        ORDERS,
        200,
        &OPEN.replace("\"executedQty\":\"0\"", "\"executedQty\":\"0.05\""),
    );
    assert_eq!(h.engine.store().order(ORDER_ID).unwrap().filled, 0.05);
    let event = r#"{"e":"ORDER_TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","z":"0.05","l":"0.05","L":"59002","t":"late-1"}}"#;
    h.message(event);
    h.message(event);
    assert_eq!(h.fills(), [(59002.0, 0.05)]);
    assert_eq!(h.engine.store().order(ORDER_ID).unwrap().filled, 0.05);
}

#[test]
fn malformed_market_ticker_and_funding_rows_are_skipped_and_private_start_proceeds() {
    let mut h = Harness::unstarted();
    h.respond(
        "/quote/contracts",
        200,
        r#"{"code":0,"data":[{"symbol":"ETH-USDT","asset":"ETH"},{"symbol":"BTC-USDT","asset":"BTC","currency":"USDT","status":1,"quantityPrecision":4,"pricePrecision":1,"tradeMinLimit":"0.0001","maxLongLeverage":125}]}"#,
    );
    assert_eq!(h.engine.store().markets().len(), 1);
    assert!(
        h.logs
            .iter()
            .any(|l| l.contains("skipped 1 malformed market row(s): ETH-USDT"))
    );
    h.respond(
        "/quote/ticker",
        200,
        r#"{"code":0,"data":[{"symbol":"BTC-USDT","lastPrice":"60000","priceChangePercent":"1","volume":"12","quoteVolume":"720000"},{"symbol":"BTC-USDT","lastPrice":null}]}"#,
    );
    h.respond(
        "/quote/premiumIndex",
        200,
        r#"{"code":0,"data":[{"symbol":"BTC-USDT","markPrice":"bad"}]}"#,
    );
    let ticker = &h.engine.store().tickers()[0];
    assert_eq!((ticker.symbol.as_str(), ticker.last), ("BTCUSDT", 60000.0));
    assert!(
        h.logs
            .iter()
            .any(|l| l.contains("malformed funding row(s): BTC-USDT"))
    );
    h.take(KEY);
    h.take(MODE);
}

#[test]
fn a_failed_funding_read_starts_the_private_side_and_its_retry_fills_funding() {
    let mut h = Harness::unstarted();
    h.respond("/quote/contracts", 200, MARKETS);
    h.respond("/quote/ticker", 200, DAILY);
    h.respond(
        "/quote/premiumIndex",
        200,
        r#"{"code":100500,"msg":"busy"}"#,
    );
    let ticker = &h.engine.store().tickers()[0];
    assert_eq!((ticker.last, ticker.funding_rate), (60000.0, 0.0));
    h.take(KEY);
    h.fire_retry(1000.0, 1000.0);
    h.respond("/quote/premiumIndex", 200, PREMIUM);
    let ticker = &h.engine.store().tickers()[0];
    assert_eq!((ticker.mark, ticker.funding_rate), (60001.0, 0.0001));
    assert_eq!(h.engine.store().tickers().len(), 1);
}

#[test]
fn one_malformed_position_row_is_skipped_and_never_closes_its_known_position() {
    let mut h = Harness::ready();
    h.fire_at(3000.0);
    h.respond(
        POSITIONS,
        200,
        r#"{"code":0,"data":[{"symbol":"ETH-USDT"},{"symbol":"BTC-USDT","positionAmt":"0.2","positionSide":"BOTH","avgPrice":"60000","unrealizedProfit":"10","leverage":20,"isolated":false,"liquidationPrice":50000}]}"#,
    );
    assert_eq!(h.engine.store().positions()[0].contracts, 0.2);
    assert!(
        h.logs
            .iter()
            .any(|l| l.contains("skipped malformed position row ETHUSDT"))
    );
    for snapshot in [
        r#"{"code":0,"data":[{"symbol":"BTC-USDT","positionAmt":"0.3","leverage":0}]}"#,
        r#"{"code":0,"data":[42]}"#,
    ] {
        h.fire_at(h.now + 2000.0);
        h.respond(POSITIONS, 200, snapshot);
        assert_eq!(h.engine.store().positions().len(), 1);
        assert_eq!(h.engine.store().positions()[0].contracts, 0.2);
    }
}

#[test]
fn malformed_optional_open_order_fields_do_not_hide_a_cancellable_order() {
    for field in [
        "price",
        "stopPrice",
        "executedQty",
        "lastQuantity",
        "lastPrice",
        "avgPrice",
        "reduceOnly",
        "closePosition",
        "postOnly",
        "clientOrderId",
        "timeInForce",
        "workingType",
        "positionSide",
        "tradeId",
        "time",
        "type",
        "status",
    ] {
        let mut h = Harness::ready();
        h.poll_late(26000.0);
        let mut body: serde_json::Value = serde_json::from_str(OPEN).unwrap();
        let row = &mut body["data"]["orders"][0];
        row["orderId"] = serde_json::json!(77);
        row[field] = serde_json::json!({"private-field-marker": true});
        h.respond(ORDERS, 200, &body.to_string());
        let order = h
            .engine
            .store()
            .order("77")
            .unwrap_or_else(|| panic!("{field} hid the order"));
        assert_eq!(order.symbol, "BTCUSDT");
        assert_eq!(order.amount, 0.2);
        assert_eq!(order.status, OrderStatus::Open);
        assert!(
            h.logs
                .iter()
                .any(|log| log.contains("row 77") && log.contains(field)),
            "missing {field} diagnostic: {:?}",
            h.logs
        );
        assert!(
            !h.logs
                .iter()
                .any(|log| log.contains("private-field-marker"))
        );
        h.event(Event::Command(Command::CancelOrders {
            command: 87,
            ids: vec!["77".into()],
        }));
        let cancel = h.take("/trade/order");
        assert_eq!(cancel.method, Method::Delete);
        assert!(cancel.url.contains("orderId=77"));
        assert!(cancel.url.contains("symbol=BTC-USDT"));
    }
}

#[test]
fn multiple_optional_failures_preserve_the_exact_large_order_identity() {
    let mut h = Harness::ready();
    h.poll_late(26000.0);
    h.respond(ORDERS, 200, r#"{"code":0,"data":{"orders":[{"orderId":2117802140764430336,"symbol":"BTC-USDT","type":"LIMIT","side":"BUY","origQty":"0.2","price":"NaN","timeInForce":17,"executedQty":{}}]}}"#);
    let id = "2117802140764430336";
    let order = h
        .engine
        .store()
        .order(id)
        .expect("large identity stays exact");
    assert_eq!(
        (order.amount, order.filled, order.remaining),
        (0.2, 0.0, 0.2)
    );
    let message = h.logs.iter().find(|log| log.contains(id)).unwrap();
    for field in ["price", "timeInForce", "executedQty"] {
        assert!(message.contains(field));
    }
    assert!(!message.contains("NaN"));
    h.event(Event::Command(Command::CancelOrders {
        command: 89,
        ids: vec![id.into()],
    }));
    assert!(
        h.take("/trade/order")
            .url
            .contains(&format!("orderId={id}"))
    );
}

#[test]
fn malformed_quantities_are_not_repaired_even_for_full_position_rows() {
    for quantity in [r#""NaN""#, "null", "-1", r#""""#, "{}"] {
        let mut h = Harness::ready();
        h.poll_late(26000.0);
        h.respond(ORDERS, 200, &format!(r#"{{"code":0,"data":{{"orders":[{{"orderId":77,"symbol":"BTC-USDT","type":"LIMIT","side":"BUY","origQty":{quantity},"price":{{}}}}]}}}}"#));
        assert!(
            h.engine.store().order("77").is_none(),
            "invalid quantity {quantity} published"
        );
        assert!(h.logs.iter().any(|log| log.contains("origQty")));
    }
    let mut h = Harness::ready();
    h.poll_late(26000.0);
    h.respond(ORDERS, 200, r#"{"code":0,"data":{"orders":[{"orderId":77,"symbol":"BTC-USDT","type":"STOP_MARKET","side":"SELL","origQty":"NaN","closePosition":true,"price":{}}]}}"#);
    assert!(h.engine.store().order("77").is_none());
    assert!(h.logs.iter().any(|log| log.contains("origQty")));
}

#[test]
fn degraded_open_order_metadata_does_not_authorize_an_amendment() {
    let mut h = Harness::ready();
    h.poll_late(26000.0);
    let body = OPEN.replace("\"timeInForce\":\"GTC\"", "\"timeInForce\":{}");
    h.respond(ORDERS, 200, &body);
    assert!(h.engine.store().order(ORDER_ID).is_some());
    h.event(Event::Command(Command::AmendOrder {
        command: 88,
        id: ORDER_ID.into(),
        price: Some(58000.0),
        amount: None,
    }));
    assert!(h.failures.iter().any(|(command, _)| *command == 88));
    assert!(!h.requests.iter().any(|r| r.method == Method::Post
        || r.method == Method::Delete
        || r.method == Method::Put));
}

#[test]
fn required_open_order_fields_still_refuse_the_row_and_name_the_field() {
    for field in ["orderId", "symbol", "side", "origQty"] {
        let mut h = Harness::ready();
        h.poll_late(26000.0);
        let mut body: serde_json::Value = serde_json::from_str(OPEN).unwrap();
        let good = body["data"]["orders"][0].clone();
        let row = &mut body["data"]["orders"][0];
        row["orderId"] = serde_json::json!(77);
        row[field] = serde_json::json!({"private-field-marker": true});
        body["data"]["orders"].as_array_mut().unwrap().push(good);
        h.respond(ORDERS, 200, &body.to_string());
        assert!(
            h.engine.store().order("77").is_none(),
            "invalid {field} published"
        );
        assert!(h.engine.store().order(ORDER_ID).is_some());
        assert!(
            h.logs
                .iter()
                .any(|log| log.contains("skipped malformed open order") && log.contains(field)),
            "missing {field} diagnostic: {:?}",
            h.logs
        );
        assert!(
            !h.logs
                .iter()
                .any(|log| log.contains("private-field-marker"))
        );
    }
}

#[test]
fn one_malformed_order_row_is_skipped_and_keeps_only_the_order_it_names() {
    let mut h = Harness::ready();
    h.poll_late(26000.0);
    h.respond(
        ORDERS,
        200,
        r#"{"code":0,"data":{"orders":[{"orderId":8389765519993909000,"symbol":"BTC-USDT","type":"LIMIT"},{"orderId":77,"symbol":"BTC-USDT","type":"LIMIT","side":"SELL","status":"NEW","origQty":"0.1","executedQty":"0","price":"61000","positionSide":"BOTH","timeInForce":"GTC"}]}}"#,
    );
    assert!(h.engine.store().order(ORDER_ID).is_some());
    assert_eq!(h.engine.store().order("77").unwrap().price, 61000.0);
    assert!(
        h.logs
            .iter()
            .any(|l| l.contains(&format!("skipped malformed open order row {ORDER_ID}")))
    );
    h.fire_at(28000.0);
    h.fire_at(30000.0);
    h.respond(
        ORDERS,
        200,
        r#"{"code":0,"data":{"orders":[{"orderId":77,"symbol":"BTC-USDT"}]}}"#,
    );
    assert!(h.engine.store().order(ORDER_ID).is_none());
    assert!(h.engine.store().order("77").is_some());
}

#[test]
fn signature_rejection_is_re_signed_and_resent_exactly_once() {
    let mut h = Harness::new();
    let rejected = r#"{"code":100001,"msg":"Signature verification failed"}"#;
    let first = h.take(MODE);
    h.now += 5.0;
    h.reply(first.id, 200, rejected);
    let second = h.take(MODE);
    assert_ne!(first.url, second.url);
    assert!(second.url.contains("timestamp=1005"));
    h.reply(second.id, 200, rejected);
    assert!(!h.requests.iter().any(|r| r.url.contains(MODE)));
    assert!(h.logs.iter().any(|l| l.contains("private request failed")));

    // Streamed reads and writes take the same single resend.
    h.respond(ORDERS, 200, rejected);
    h.respond(ORDERS, 200, OPEN);
    assert!(h.engine.store().order(ORDER_ID).is_some());
    h.event(Event::Command(Command::CancelOrders {
        command: 9,
        ids: vec![ORDER_ID.into()],
    }));
    h.respond("/trade/order", 200, rejected);
    h.respond("/trade/order", 200, r#"{"code":0,"data":{}}"#);
    assert_eq!(
        h.engine.store().order(ORDER_ID).unwrap().status,
        OrderStatus::Canceled
    );

    // Other venue errors are never resent.
    h.respond(BALANCE, 200, r#"{"code":100004,"msg":"denied","data":[]}"#);
    assert!(!h.requests.iter().any(|r| r.url.contains(BALANCE)));
}

const SERVER_TIME: &str = "/openApi/swap/v2/server/time";
const TIMESTAMP_REFUSED: &str = r#"{"code":109400,"msg":"timestamp is invalid","data":{}}"#;
const PLACE: &str = "/openApi/swap/v2/trade/order";
/// BingX's own text for 100421 (TEALSTREET-NEXT-ENE/F6H), whose code also marks cancel-only markets.
const TIMESTAMP_MISMATCH: &str = r#"{"code":100421,"msg":"Null timestamp or timestamp mismatch, try to  run our sample code  from the link https://bingx-api.github.io/docs/","data":{}}"#;
const RESENT: &str =
    "BingX refused a request timestamp; re-signing and resending it once at clock offset +0 ms";
const RESYNCED: &str = "BingX server clock read after a timestamp refusal: offset now +3005 ms";

fn place_one(h: &mut Harness, command: u32) -> HttpRequest {
    h.now += 1.0;
    h.event(Event::Command(Command::PlaceOrders {
        command,
        orders: vec![
            serde_json::from_value(serde_json::json!({
                "symbol":"BTCUSDT", "type":"limit", "side":"buy",
                "amount":0.01, "price":60000
            }))
            .unwrap(),
        ],
    }));
    h.take(PLACE)
}
fn stamp(request: &HttpRequest) -> f64 {
    match &request.body {
        Some(body) => serde_json::from_str::<serde_json::Value>(body).unwrap()["timestamp"]
            .as_f64()
            .unwrap(),
        None => request
            .url
            .split(['?', '&'])
            .find_map(|pair| pair.strip_prefix("timestamp="))
            .unwrap()
            .parse()
            .unwrap(),
    }
}
fn sends(h: &Harness, path: &str) -> usize {
    h.requests.iter().filter(|r| r.url.contains(path)).count()
}
fn count(h: &Harness, line: &str) -> usize {
    h.logs.iter().filter(|l| *l == line).count()
}
/// Answers the one server-time read 10 ms after it left, 3 s ahead of the host.
fn answer_server_time(h: &mut Harness) {
    let read = h.take(SERVER_TIME);
    assert_eq!(read.method, Method::Get);
    assert!(
        !read.url.contains("signature="),
        "the clock read is unsigned"
    );
    assert!(read.headers.iter().all(|(name, _)| *name != "X-BX-APIKEY"));
    assert_eq!(sends(h, SERVER_TIME), 0, "one clock read at a time");
    h.now += 10.0;
    let body = format!(
        r#"{{"code":0,"msg":"","data":{{"serverTime":{}}}}}"#,
        h.now + 3_000.0
    );
    h.reply(read.id, 200, &body);
}

#[test]
fn a_timestamp_refused_order_resends_once_freshly_stamped_then_the_clock_resyncs() {
    let mut h = Harness::ready_with_orders(r#"{"code":0,"data":[]}"#);
    let first = place_one(&mut h, 800);
    // The request sat past BingX's 5 s window before it arrived.
    h.now += 6_000.0;
    h.reply(first.id, 200, TIMESTAMP_REFUSED);
    let second = h.take(PLACE);
    assert_eq!(stamp(&second), h.now, "re-signed on a fresh stamp");
    assert_eq!(count(&h, RESENT), 1);
    answer_server_time(&mut h);
    assert_eq!(count(&h, RESYNCED), 1);
    h.reply(
        second.id,
        200,
        r#"{"code":0,"data":{"order":{"orderId":"91","status":"NEW"}}}"#,
    );
    assert!(
        h.done.iter().any(|(id, r)| *id == 800 && r.is_ok()),
        "{:?}",
        h.done
    );
    assert_eq!(sends(&h, PLACE), 0, "exactly one resend");
    assert_eq!(sends(&h, SERVER_TIME), 0);

    // The measured offset applies to every later stamp on this account.
    let next = place_one(&mut h, 801);
    assert_eq!(stamp(&next), h.now + 3_005.0);
}

#[test]
fn a_second_timestamp_refusal_surfaces_without_a_third_send() {
    let mut h = Harness::ready_with_orders(r#"{"code":0,"data":[]}"#);
    let first = place_one(&mut h, 802);
    h.reply(first.id, 200, TIMESTAMP_REFUSED);
    let second = h.take(PLACE);
    h.reply(second.id, 200, TIMESTAMP_REFUSED);
    let (_, error) = h
        .failures
        .iter()
        .find(|(id, _)| *id == 802)
        .expect("surfaced");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::InvalidInput));
    assert!(error.message.contains("timestamp is invalid"));
    assert_eq!(sends(&h, PLACE), 0, "no third send");
    assert_eq!(count(&h, RESENT), 1, "only the first refusal resends");
    answer_server_time(&mut h);
    assert_eq!(
        sends(&h, SERVER_TIME),
        0,
        "one clock read for both refusals"
    );
}

#[test]
fn a_109400_without_timestamp_text_is_refused_without_a_resend() {
    let mut h = Harness::ready_with_orders(r#"{"code":0,"data":[]}"#);
    let first = place_one(&mut h, 803);
    h.reply(
        first.id,
        200,
        r#"{"code":109400,"msg":"invalid symbol","data":{}}"#,
    );
    let (_, error) = h
        .failures
        .iter()
        .find(|(id, _)| *id == 803)
        .expect("surfaced");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert_eq!(sends(&h, PLACE) + sends(&h, SERVER_TIME), 0);

    let mut h = Harness::new();
    let mode = h.take(MODE);
    h.reply(mode.id, 200, r#"{"code":109400,"msg":"invalid symbol"}"#);
    assert_eq!(sends(&h, MODE) + sends(&h, SERVER_TIME), 0);
}

#[test]
fn timestamp_refused_reads_resend_once_and_share_one_clock_read() {
    let mut h = Harness::new();
    let mode = h.take(MODE);
    let orders = h.take(ORDERS);
    h.now += 6_000.0;
    h.reply(mode.id, 200, TIMESTAMP_REFUSED);
    // A streamed read refused the same way joins the in-flight clock read.
    h.reply(orders.id, 200, TIMESTAMP_REFUSED);
    assert_eq!(count(&h, RESENT), 2);
    // Both resends wait for BingX's clock, then sign on it (TEALSTREET-NEXT-F7T).
    assert_eq!(sends(&h, MODE) + sends(&h, ORDERS), 0);
    answer_server_time(&mut h);
    let mode = h.take(MODE);
    let orders = h.take(ORDERS);
    assert_eq!(
        (stamp(&mode), stamp(&orders)),
        (h.now + 3_005.0, h.now + 3_005.0)
    );

    // A second refusal surfaces as today: no third send, no further clock read.
    h.reply(mode.id, 200, TIMESTAMP_REFUSED);
    assert_eq!(sends(&h, MODE), 0);
    assert!(h.logs.iter().any(|l| l.contains("private request failed")));
    h.reply(orders.id, 200, OPEN);
    assert!(h.engine.store().order(ORDER_ID).is_some());
    answer_server_time(&mut h);
    assert_eq!(sends(&h, SERVER_TIME), 0);
}

#[test]
fn a_failed_clock_read_keeps_the_existing_offset() {
    let mut h = Harness::new();
    let mode = h.take(MODE);
    h.reply(mode.id, 200, TIMESTAMP_REFUSED);
    let read = h.take(SERVER_TIME);
    h.reply(read.id, 503, "unavailable");
    assert!(
        h.logs
            .iter()
            .any(|l| l.contains("failed (HTTP 503: unavailable); keeping offset +0 ms"))
    );
    let mode = h.take(MODE);
    assert_eq!(stamp(&mode), h.now);
    h.reply(
        mode.id,
        200,
        r#"{"code":0,"data":{"dualSidePosition":false}}"#,
    );
    assert_eq!(sends(&h, MODE) + sends(&h, SERVER_TIME), 0);
}

#[test]
fn a_timestamp_refused_metadata_read_resends_once() {
    let mut h = Harness::ready();
    let first = metadata(&mut h, 920);
    h.now += 6_000.0;
    h.reply(first.id, 200, TIMESTAMP_REFUSED);
    let second = h.take("/trade/leverage");
    assert_eq!(stamp(&second), h.now);
    assert_eq!(count(&h, RESENT), 1);
    h.reply(second.id, 200, TIMESTAMP_REFUSED);
    assert!(h.done.iter().any(|(id, r)| *id == 920 && r.is_err()));
    assert_eq!(sends(&h, "/trade/leverage"), 0);
    answer_server_time(&mut h);
    assert_eq!(sends(&h, SERVER_TIME), 0);
}

#[test]
fn a_timestamp_mismatch_refused_read_resends_once_and_resyncs_the_clock() {
    let mut h = Harness::new();
    let mode = h.take(MODE);
    h.reply(mode.id, 200, TIMESTAMP_MISMATCH);
    assert_eq!(count(&h, RESENT), 1);
    assert_eq!(sends(&h, MODE), 0, "the resend waits for BingX's clock");
    answer_server_time(&mut h);
    assert_eq!(count(&h, RESYNCED), 1);
    let mode = h.take(MODE);
    assert_eq!(stamp(&mode), h.now + 3_005.0, "re-signed on BingX's clock");
    h.reply(mode.id, 200, TIMESTAMP_MISMATCH);
    assert_eq!(sends(&h, MODE), 0, "no third send");
    assert!(h.logs.iter().any(|l| l.contains("private request failed")));
}

#[test]
fn a_timestamp_mismatch_refused_order_resends_once_and_recalibrates_later_stamps() {
    let mut h = Harness::ready_with_orders(r#"{"code":0,"data":[]}"#);
    let first = place_one(&mut h, 804);
    h.now += 6_000.0;
    h.reply(first.id, 200, TIMESTAMP_MISMATCH);
    let second = h.take(PLACE);
    assert_eq!(stamp(&second), h.now, "re-signed on a fresh stamp");
    answer_server_time(&mut h);
    h.reply(second.id, 200, TIMESTAMP_MISMATCH);
    let (_, error) = h
        .failures
        .iter()
        .find(|(id, _)| *id == 804)
        .expect("surfaced");
    // Refused at BingX's gateway before any processing: definitely not placed.
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::InvalidInput));
    assert_eq!(sends(&h, PLACE), 0, "exactly one resend");

    // Later requests stamp on BingX's clock, so recurring refusals stop.
    let next = place_one(&mut h, 805);
    assert_eq!(stamp(&next), h.now + 3_005.0);
}

#[test]
fn a_final_timestamp_refusal_names_the_clock_its_resend_was_signed_on() {
    let failed = |h: &Harness| {
        h.events
            .iter()
            .filter(|e| e.message.contains("private request failed"))
            .map(|e| (e.level, e.message.clone()))
            .collect::<Vec<_>>()
    };
    let mut h = Harness::new();
    let mode = h.take(MODE);
    let orders = h.take(ORDERS);
    h.reply(mode.id, 200, TIMESTAMP_MISMATCH);
    // The resend waits for BingX's clock, so it signs on the measured offset.
    answer_server_time(&mut h);
    let mode = h.take(MODE);
    h.reply(mode.id, 200, TIMESTAMP_MISMATCH);
    let reported = failed(&h);
    assert_eq!(reported.len(), 1, "{:?}", h.logs);
    assert!(
        reported[0]
            .1
            .ends_with(" (resent at signing clock offset +3005 ms, measured against BingX)"),
        "{}",
        reported[0].1
    );

    // A failed clock read releases the held resend on the offset it had.
    h.reply(orders.id, 200, TIMESTAMP_MISMATCH);
    assert_eq!(sends(&h, ORDERS), 0);
    let read = h.take(SERVER_TIME);
    h.reply(read.id, 503, "unavailable");
    let orders = h.take(ORDERS);
    h.reply(orders.id, 200, TIMESTAMP_MISMATCH);
    let reported = failed(&h);
    assert!(
        reported[1]
            .1
            .ends_with(" (resent at signing clock offset +3005 ms, measured against BingX)"),
        "{}",
        reported[1].1
    );

    // Other refusals keep their message unchanged.
    let balance = h.take(BALANCE);
    h.reply(
        balance.id,
        200,
        r#"{"code":100004,"msg":"denied","data":[]}"#,
    );
    assert_eq!(
        failed(&h).last().unwrap().1,
        "BingX private request failed: denied (100004) (balance read)"
    );
    answer_server_time(&mut h);
}

#[test]
fn a_100421_without_timestamp_text_is_not_a_clock_refusal() {
    let mut h = Harness::new();
    let mode = h.take(MODE);
    h.reply(
        mode.id,
        200,
        r#"{"code":100421,"msg":"This pair is currently restricted from API trading","data":{}}"#,
    );
    assert_eq!(sends(&h, MODE) + sends(&h, SERVER_TIME), 0);
}

#[test]
fn account_rows_on_a_market_skipped_at_startup_are_reported_once_as_errors() {
    let mut h = Harness::unstarted();
    h.respond(
        "/quote/contracts",
        200,
        r#"{"code":0,"data":[{"symbol":"ETH-USDT","asset":"ETH"},{"symbol":"BTC-USDT","asset":"BTC","currency":"USDT","status":1,"quantityPrecision":4,"pricePrecision":1,"tradeMinLimit":"0.0001","maxLongLeverage":125}]}"#,
    );
    h.respond("/quote/ticker", 200, DAILY);
    h.respond("/quote/premiumIndex", 200, PREMIUM);
    h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
    h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
    let eth = r#"{"code":0,"data":[{"symbol":"ETH-USDT","positionAmt":"1","positionSide":"BOTH","avgPrice":"3000","unrealizedProfit":"0","leverage":5,"isolated":false,"liquidationPrice":0}]}"#;
    h.respond(POSITIONS, 200, eth);
    h.respond(
        ORDERS,
        200,
        r#"{"code":0,"data":{"orders":[{"orderId":5,"symbol":"ETH-USDT","type":"LIMIT","side":"BUY","status":"NEW","origQty":"1","executedQty":"0","price":"2900","positionSide":"BOTH","timeInForce":"GTC"}]}}"#,
    );
    h.fire_at(3000.0);
    h.respond(POSITIONS, 200, eth);
    let errors: Vec<_> = h
        .logs
        .iter()
        .filter(|l| l.contains("ETHUSDT is hidden"))
        .collect();
    assert_eq!(errors.len(), 1, "{:?}", h.logs);
}

#[test]
fn a_malformed_daily_row_still_gets_a_ticker_slot_for_funding_and_stream_updates() {
    let mut h = Harness::unstarted();
    h.respond("/quote/contracts", 200, MARKETS);
    h.respond(
        "/quote/ticker",
        200,
        r#"{"code":0,"data":[{"symbol":"BTC-USDT","lastPrice":null}]}"#,
    );
    h.respond("/quote/premiumIndex", 200, PREMIUM);
    h.take(KEY);
    let ticker = &h.engine.store().tickers()[0];
    assert_eq!(
        (ticker.symbol.as_str(), ticker.mark, ticker.funding_rate),
        ("BTCUSDT", 60001.0, 0.0001)
    );
}

#[test]
fn flat_rows_close_even_with_zero_leverage_and_hedge_skips_keep_only_their_side() {
    let mut h = Harness::ready();
    h.fire_at(3000.0);
    h.respond(
        POSITIONS,
        200,
        r#"{"code":0,"data":[{"symbol":"BTC-USDT","positionAmt":"0","positionSide":"BOTH","avgPrice":"0","unrealizedProfit":"0","leverage":0,"isolated":false,"liquidationPrice":0}]}"#,
    );
    assert!(h.engine.store().positions().is_empty());

    h.engine.store_mut().set_hedged(true);
    h.fire_at(5000.0);
    h.respond(
        POSITIONS,
        200,
        r#"{"code":0,"data":[{"symbol":"BTC-USDT","positionAmt":"0.1","positionSide":"LONG","avgPrice":"60000","unrealizedProfit":"0","leverage":5,"isolated":false,"liquidationPrice":0},{"symbol":"BTC-USDT","positionAmt":"-0.2","positionSide":"SHORT","avgPrice":"60000","unrealizedProfit":"0","leverage":5,"isolated":false,"liquidationPrice":0}]}"#,
    );
    assert_eq!(h.engine.store().positions().len(), 2);
    // The malformed long row keeps the long; the short, absent, closes.
    h.fire_at(7000.0);
    h.respond(
        POSITIONS,
        200,
        r#"{"code":0,"data":[{"symbol":"BTC-USDT","positionSide":"LONG","positionAmt":"bad"}]}"#,
    );
    let positions = h.engine.store().positions();
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].side, PositionSide::Long);
}

#[test]
fn a_persistent_unidentifiable_order_row_keeps_known_orders_and_logs_once() {
    let mut h = Harness::ready();
    let mut at = 26000.0;
    h.poll_late(at);
    let unidentified = "skipped malformed open order row without an id";
    for _ in 0..3 {
        h.respond(ORDERS, 200, r#"{"code":0,"data":{"orders":[42]}}"#);
        assert!(h.engine.store().order(ORDER_ID).is_some());
        for _ in 0..4 {
            at += 2000.0;
            h.fire_at(at);
        }
    }
    let count = |logs: &[String]| logs.iter().filter(|l| l.contains(unidentified)).count();
    assert_eq!(count(&h.logs), 1, "{:?}", h.logs);
    assert!(h.errors.is_empty(), "{:?}", h.errors);
    // A clean snapshot re-arms it; with nothing stored to keep it is an error.
    h.respond(ORDERS, 200, r#"{"code":0,"data":{"orders":[]}}"#);
    assert!(h.engine.store().order(ORDER_ID).is_none());
    for _ in 0..4 {
        at += 2000.0;
        h.fire_at(at);
    }
    h.respond(ORDERS, 200, r#"{"code":0,"data":{"orders":[42]}}"#);
    assert_eq!(count(&h.logs), 2, "{:?}", h.logs);
    assert_eq!(count(&h.errors), 1, "{:?}", h.errors);
}

#[test]
fn a_rejected_position_row_logs_once_until_it_maps_or_a_snapshot_is_clean() {
    let mut h = Harness::ready();
    let bad_btc = r#"{"symbol":"BTC-USDT"}"#;
    let bad_eth = r#"{"symbol":"ETH-USDT"}"#;
    let good_btc = r#"{"symbol":"BTC-USDT","positionAmt":"0.1","positionSide":"BOTH","avgPrice":"60000","unrealizedProfit":"10","leverage":20,"isolated":false,"liquidationPrice":50000}"#;
    let mut at = 1000.0;
    let mut poll = |h: &mut Harness, rows: &[&str]| {
        at += 2000.0;
        h.fire_at(at);
        h.respond(
            POSITIONS,
            200,
            &format!(r#"{{"code":0,"data":[{}]}}"#, rows.join(",")),
        );
    };
    let count = |logs: &[String], id: &str| {
        let line = format!("skipped malformed position row {id}");
        logs.iter().filter(|l| l.contains(&line)).count()
    };
    poll(&mut h, &[bad_btc, bad_eth]);
    poll(&mut h, &[bad_btc, bad_eth]);
    assert_eq!(count(&h.logs, "BTCUSDT"), 1, "{:?}", h.logs);
    assert_eq!(count(&h.logs, "ETHUSDT"), 1, "{:?}", h.logs);
    assert_eq!(h.engine.store().positions()[0].contracts, 0.1);
    // The user hears of both in plain words: the stored BTC copy is kept, ETH is not shown.
    let told: Vec<_> = (h.engine.unreadable_events().into_iter())
        .map(|event| event.message)
        .collect();
    assert_eq!(
        told,
        [
            "Your BTCUSDT position can't be read right now, so what you see here may be out of date. Check it on the exchange.",
            "Your ETHUSDT position can't be read right now, so it isn't shown here. Check it on the exchange.",
        ]
    );

    // BTC maps again, re-arming only its own log.
    poll(&mut h, &[good_btc, bad_eth]);
    poll(&mut h, &[bad_btc, bad_eth]);
    assert_eq!(count(&h.logs, "BTCUSDT"), 2, "{:?}", h.logs);
    assert_eq!(count(&h.logs, "ETHUSDT"), 1, "{:?}", h.logs);

    // A clean snapshot re-arms every position log.
    poll(&mut h, &[good_btc]);
    poll(&mut h, &[good_btc, bad_eth]);
    assert_eq!(count(&h.logs, "ETHUSDT"), 2, "{:?}", h.logs);

    // BTC drops out while ETH stays rejected; its malformed return has no copy left.
    poll(&mut h, &[bad_btc, bad_eth]);
    poll(&mut h, &[bad_eth]);
    assert!(h.engine.store().positions().is_empty());
    poll(&mut h, &[bad_btc, bad_eth]);
    assert_eq!(count(&h.logs, "BTCUSDT"), 4, "{:?}", h.logs);
    assert!(h.errors.iter().all(|l| !l.contains("position row")));
}

#[test]
fn a_position_skipped_on_a_stale_snapshot_is_told_once_a_read_commits_without_it() {
    let mut h = Harness::ready();
    let bad_btc = r#"{"code":0,"data":[{"symbol":"BTC-USDT"}]}"#;
    h.fire_at(3000.0);
    let positions = h.take(POSITIONS);
    h.message(r#"{"e":"ACCOUNT_UPDATE","a":{"P":[{"s":"BTC-USDT","pa":"0","ep":"60000","up":"0","ps":"BOTH","mt":"cross"}]}}"#);
    h.reply(positions.id, 200, bad_btc);
    let skipped = |logs: &[String]| {
        logs.iter()
            .filter(|l| l.contains("skipped malformed position row BTCUSDT"))
            .count()
    };
    assert_eq!(skipped(&h.logs), 1, "{:?}", h.logs);
    assert!(h.engine.unreadable_events().is_empty());
    // The repair read commits with no BTC copy left.
    h.fire_recovery();
    h.respond(POSITIONS, 200, bad_btc);
    assert!(h.engine.store().positions().is_empty());
    let told = h.engine.unreadable_events();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(
        told[0].message,
        "Your BTCUSDT position can't be read right now, so it isn't shown here. Check it on the exchange."
    );
}

#[test]
fn timed_out_key_acquisition_is_fenced_and_retried_after_backoff() {
    let mut h = Harness::new();
    let old = h.take(KEY);
    // Resolve peer requests so the remaining 20s deadline belongs to the key.
    h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
    h.respond(POSITIONS, 200, POSITION);
    h.respond(BALANCE, 200, BALANCES);
    h.respond(ORDERS, 200, OPEN);
    let deadlines: Vec<_> = h
        .timers
        .iter()
        .copied()
        .filter(|(_, at)| *at == h.now + 20_000.)
        .collect();
    assert_eq!(deadlines.len(), 1, "one actual key HTTP deadline");
    let (timer, at) = deadlines[0];
    h.now = at;
    h.event(Event::TimerFired { timer });
    let sockets = h.sockets.len();
    h.reply(old.id, 200, r#"{"listenKey":"late-retired"}"#);
    assert_eq!(h.sockets.len(), sockets);
    assert!(!h.requests.iter().any(|r| r.url.contains(KEY)));
    h.fire_recovery();
    assert_eq!(h.take(KEY).method, Method::Post);
}

#[test]
fn refresh_that_omits_a_held_market_keeps_it_with_its_position_and_order() {
    let mut h = with_markets(PARTIAL_MARKETS);
    h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
    h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
    h.respond(POSITIONS, 200, POSITION);
    h.respond(BALANCE, 200, BALANCES);
    h.respond(ORDERS, 200, OPEN);
    let listed = h.engine.store().market("BTCUSDT").cloned().unwrap();
    h.fire_retry(1000.0, 1000.0);
    // BTC-USDT drops out of the list while ETH-USDT stays malformed.
    h.respond(
        "/quote/contracts",
        200,
        r#"{"code":0,"data":[{"symbol":"SOL-USDT","asset":"SOL","currency":"USDT","status":1,"quantityPrecision":0,"pricePrecision":2,"tradeMinLimit":"1","maxLongLeverage":50},{"symbol":"ETH-USDT","asset":"ETH"}]}"#,
    );
    assert_eq!(h.engine.store().market("BTCUSDT"), Some(&listed));
    assert!(h.engine.store().market("SOLUSDT").is_some());
    h.fire_at(3000.0);
    h.respond(POSITIONS, 200, POSITION);
    if h.requests.iter().any(|r| r.url.contains(ORDERS)) {
        h.respond(ORDERS, 200, OPEN);
    }
    let store = h.engine.store();
    assert!(store.loaded().positions && store.loaded().orders);
    assert_eq!(store.positions().len(), 1);
    assert_eq!(store.positions()[0].symbol, "BTCUSDT");
    assert!(store.order(ORDER_ID).is_some());
}

#[test]
fn persistently_malformed_catalogue_stops_rereading_after_five_refreshes() {
    let mut h = with_markets(PARTIAL_MARKETS);
    let (mut sent, mut delay) = (1000.0, 1000.0);
    for _ in 0..5 {
        h.fire_retry(sent, delay);
        h.respond("/quote/contracts", 200, PARTIAL_MARKETS);
        sent += delay;
        delay *= 2.0;
    }
    assert!(h.retry_index(sent, 30_000.0).is_none(), "no sixth re-read");
    assert!(h.logs.iter().any(|log| log.contains("stops re-reading")));
    assert!(h.engine.store().market("BTCUSDT").is_some());
}

#[test]
fn balance_updates_faster_than_the_balance_read_cannot_starve_the_balance() {
    let mut h = Harness::ready();
    let update = r#"{"e":"ACCOUNT_UPDATE","a":{"B":[{"a":"USDT","wb":"1"}]}}"#;
    h.message(update);
    let mut read = h.take(BALANCE);
    for step in 1..=3u32 {
        h.message(update);
        let body = BALANCES.replace(r#""1000""#, &format!(r#""{}""#, 2000 + step));
        h.reply(read.id, 200, &body);
        let expected = if step <= 2 { 1000.0 } else { 2003.0 };
        assert_eq!(h.engine.store().balance().total, expected, "step {step}");
        read = h.take(BALANCE);
    }
}

#[test]
fn position_events_faster_than_the_mode_read_cannot_starve_mode_and_positions() {
    let mut h = Harness::new();
    h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
    h.event(Event::WsOpened {
        socket: h.private(),
    });
    let mut read = h.take(MODE);
    for step in 1..=3 {
        h.message(r#"{"e":"ACCOUNT_CONFIG_UPDATE","ac":{"s":"BTC-USDT","l":10}}"#);
        h.reply(
            read.id,
            200,
            r#"{"code":0,"data":{"dualSidePosition":true}}"#,
        );
        let positions = h.requests.iter().any(|r| r.url.contains(POSITIONS));
        assert_eq!(h.engine.store().hedged(), step == 3, "step {step}");
        assert_eq!(positions, step == 3, "step {step}");
        read = h.take(MODE);
    }
    // Once known (for example just set by a command), only a current read may change the mode.
    for step in 1..=3 {
        h.message(r#"{"e":"ACCOUNT_CONFIG_UPDATE","ac":{"s":"BTC-USDT","l":10}}"#);
        h.reply(
            read.id,
            200,
            r#"{"code":0,"data":{"dualSidePosition":false}}"#,
        );
        assert!(h.engine.store().hedged(), "stale step {step}");
        read = h.take(MODE);
    }
}

const LEVERAGE: &str = "/openApi/swap/v2/trade/leverage";
const MARGIN: &str = "/openApi/swap/v2/trade/marginType";
const FRESH_RAILS: &str = r#"{"code":0,"msg":"","data":{"longLeverage":8,"shortLeverage":"12","maxLongLeverage":125,"maxShortLeverage":125}}"#;

fn assert_fresh_rails(h: &Harness, command: u32, buy: f64, sell: f64) {
    assert_eq!(h.done.len(), 1);
    let (id, result) = &h.done[0];
    assert_eq!(*id, command);
    let json: serde_json::Value =
        serde_json::from_str(result.as_ref().expect("successful read")).unwrap();
    assert_eq!(json["buyLeverage"].as_f64(), Some(buy));
    assert_eq!(json["sellLeverage"].as_f64(), Some(sell));
}

fn fetch_leverage(h: &mut Harness, command: u32, symbol: &str) {
    h.event(Event::Command(Command::FetchLeverage {
        command,
        symbol: symbol.into(),
    }));
}

#[test]
fn leverage_read_is_a_fresh_signed_get_returning_both_rails() {
    let mut h = Harness::ready();
    fetch_leverage(&mut h, 7, "BTCUSDT");
    let r = h.take(LEVERAGE);
    assert_eq!(r.method, Method::Get);
    assert!(r.url.contains("symbol=BTC-USDT"), "{}", r.url);
    assert!(r.url.contains("signature="), "{}", r.url);
    h.reply(r.id, 200, FRESH_RAILS);
    assert!(
        h.done.is_empty(),
        "rails alone cannot commit partial metadata"
    );
    let margin = h.take("/trade/marginType");
    assert_eq!(margin.method, Method::Get);
    h.reply(margin.id, 200, ISOLATED);
    assert_fresh_rails(&h, 7, 8.0, 12.0);
    let setting = h.engine.store().setting("BTCUSDT").unwrap();
    assert_eq!(setting.buy_leverage, Some(8.0));
    assert_eq!(setting.sell_leverage, Some(12.0));
    assert!(h.command_errors.is_empty());
}

#[test]
fn leverage_read_failures_report_once_and_keep_settings() {
    let mut h = Harness::ready();
    let before = h.engine.store().setting("BTCUSDT");
    for (command, status, body) in [
        (8, 200, r#"{"code":109400,"msg":"symbol not exist"}"#),
        (
            9,
            200,
            r#"{"code":0,"data":{"longLeverage":0,"shortLeverage":5}}"#,
        ),
        (10, 200, r#"{"code":0,"data":{}}"#),
        (11, 503, "unavailable"),
    ] {
        fetch_leverage(&mut h, command, "BTCUSDT");
        let r = h.take(LEVERAGE);
        h.reply(r.id, status, body);
        let (done, result) = h.done.pop().expect("completed");
        assert_eq!(done, command);
        let error = result.expect_err(body);
        assert!(!error.is_empty());
        assert!(h.command_errors.is_empty());
    }
    assert!(h.done.is_empty() && h.command_errors.is_empty());
    assert_eq!(h.engine.store().setting("BTCUSDT"), before);
}

#[test]
fn both_metadata_read_legs_preserve_rate_limit_kind_and_unblock_delay() {
    for margin in [false, true] {
        let mut h = Harness::ready();
        let before = h.engine.store().setting("BTCUSDT");
        let request = if margin {
            margin_stage(&mut h, 99)
        } else {
            metadata(&mut h, 99)
        };
        let body = format!(
            r#"{{"code":100410,"msg":"请稍后重试; unblocked after {:013.0}"}}"#,
            h.now + 90_000.0
        );
        h.reply(request.id, 200, &body);
        let error = &h
            .failures
            .iter()
            .find(|(id, _)| *id == 99)
            .expect("one caller failure")
            .1;
        assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::RateLimited));
        assert_eq!(error.retry_after_ms, Some(90_000.0));
        assert_eq!(error.venue_code.as_deref(), Some("100410"));
        assert!(error.message.contains("请稍后重试"));
        assert_eq!(h.engine.store().setting("BTCUSDT"), before);
    }
}

#[test]
fn a_config_update_during_the_read_wins_over_its_snapshot() {
    let mut h = Harness::ready();
    fetch_leverage(&mut h, 12, "BTCUSDT");
    let r = h.take(LEVERAGE);
    h.message(r#"{"e":"ACCOUNT_CONFIG_UPDATE","ac":{"s":"BTC-USDT","l":30,"S":25}}"#);
    h.reply(r.id, 200, FRESH_RAILS);
    // The read answers newer cached rails without publishing its stale snapshot.
    assert_eq!(metadata_rails(&h, 12), (30.0, 25.0));
    assert!(
        !h.requests
            .iter()
            .any(|request| request.url.contains("/trade/marginType"))
    );
    let setting = h.engine.store().setting("BTCUSDT").unwrap();
    assert_eq!(setting.buy_leverage, Some(30.0));
    assert_eq!(setting.sell_leverage, Some(25.0));
}

#[test]
fn leverage_read_needs_a_known_market() {
    let mut h = Harness::ready();
    fetch_leverage(&mut h, 13, "ETHUSDT");
    assert_eq!(h.done, [(13, Err("Unknown BingX market".into()))]);
    assert!(!h.requests.iter().any(|r| r.url.contains(LEVERAGE)));
}

#[test]
fn unrelated_position_activity_during_the_read_does_not_drop_it() {
    let mut h = Harness::ready();
    fetch_leverage(&mut h, 14, "BTCUSDT");
    let r = h.take(LEVERAGE);
    h.message(r#"{"e":"ACCOUNT_UPDATE","a":{"P":[{"s":"BTC-USDT","pa":"0.2","ep":"60000","up":"1","ps":"BOTH","mt":"cross"}]}}"#);
    h.reply(r.id, 200, FRESH_RAILS);
    let margin = h.take("/trade/marginType");
    h.reply(margin.id, 200, ISOLATED);
    assert_fresh_rails(&h, 14, 8.0, 12.0);
    let setting = h.engine.store().setting("BTCUSDT").unwrap();
    assert_eq!(setting.buy_leverage, Some(8.0));
    assert_eq!(setting.sell_leverage, Some(12.0));
}

#[test]
fn repeated_explicit_leverage_reads_request_a_new_atomic_pair_despite_cached_rails() {
    let mut h = Harness::ready();
    for command in [21, 22] {
        fetch_leverage(&mut h, command, "BTCUSDT");
        let leverage = h.take(LEVERAGE);
        assert_eq!(leverage.method, Method::Get);
        h.reply(leverage.id, 200, FRESH_RAILS);
        let margin = h.take("/trade/marginType");
        h.reply(margin.id, 200, ISOLATED);
        assert_fresh_rails(&h, command, 8.0, 12.0);
        h.done.clear();
    }
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().margin_type,
        Some(MarginType::Isolated)
    );
}

#[test]
fn a_market_without_a_positive_step_is_skipped_and_the_rest_show() {
    let markets = PARTIAL_MARKETS.replace(
        r#"{"symbol":"ETH-USDT","asset":"ETH"}"#,
        r#"{"symbol":"ETH-USDT","asset":"ETH","currency":"USDT","status":1,"quantityPrecision":400,"pricePrecision":2,"tradeMinLimit":"0.001","maxLongLeverage":100}"#,
    );
    let mut h = with_markets(&markets);
    assert!(h.engine.store().market("ETHUSDT").is_none());
    h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
    h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
    h.respond(POSITIONS, 200, POSITION);
    h.respond(BALANCE, 200, BALANCES);
    h.respond(ORDERS, 200, OPEN);
    h.fire_at(3000.0);
    let changed = POSITION.replace("\"0.1\"", "\"0.4\"");
    h.respond(POSITIONS, 200, &two_rows(&changed, "ETH-USDT", ORDER_ID));
    assert_eq!(h.engine.store().positions()[0].contracts, 0.4);
    assert!(
        h.logs
            .iter()
            .any(|log| log.contains("Skipping BingX position on unreadable market ETHUSDT"))
    );
}

#[test]
fn metadata_reads_flat_symbol_leverage_and_margin_without_a_position() {
    let mut h = Harness::ready();
    h.engine.store_mut().set_positions(vec![]);
    h.event(Event::Command(Command::FetchLeverage {
        command: 901,
        symbol: "BTCUSDT".into(),
    }));
    let leverage = h.take("/trade/leverage");
    assert_eq!(leverage.method, Method::Get);
    assert!(leverage.url.contains("symbol=BTC-USDT"));
    assert!(leverage.url.contains("signature="));
    h.reply(
        leverage.id,
        200,
        r#"{"code":0,"data":{"longLeverage":12,"shortLeverage":"34"}}"#,
    );
    let margin = h.take("/trade/marginType");
    assert_eq!(margin.method, Method::Get);
    h.engine.handle(
        h.now,
        Event::HttpResponse {
            request: margin.id,
            response: Response {
                status: 200,
                headers: "",
                body: r#"{"code":0,"data":{"marginType":"ISOLATED"}}"#,
            },
        },
    );
    let out = h.engine.drain_actions().collect::<Vec<_>>();
    assert!(out.iter().any(|a| matches!(a, Action::Notice(Notice::CommandDone { command:901, result:json }) if serde_json::from_str::<serde_json::Value>(json).unwrap() == serde_json::json!({"buyLeverage":12,"sellLeverage":34}))));
    let setting = h.engine.store().setting("BTCUSDT").unwrap();
    assert_eq!(setting.buy_leverage, Some(12.0));
    assert_eq!(setting.sell_leverage, Some(34.0));
    assert_eq!(setting.margin_type, Some(MarginType::Isolated));
    assert!(h.engine.store().positions().is_empty());
}

#[test]
fn malformed_position_update_keeps_valid_peers_and_requests_repair() {
    let mut h = Harness::ready();
    let skipped = h.engine.health().rows_skipped;
    h.message(r#"{"e":"ACCOUNT_UPDATE","a":{"P":[{"s":"BTC-USDT","ps":"BOTH","pa":"broken","ep":"60000"},{"s":"BTC-USDT","ps":"BOTH","pa":"0.2","ep":"60010","up":"12"}]}}"#);
    assert_eq!(h.engine.store().positions()[0].contracts, 0.2);
    assert_eq!(h.engine.store().positions()[0].entry_price, 60010.0);
    assert_eq!(h.engine.health().rows_skipped, skipped + 1);
    let at = h
        .timers
        .iter()
        .filter(|(_, at)| *at > h.now && *at < h.now + 750.0)
        .map(|(_, at)| *at)
        .min_by(f64::total_cmp)
        .expect("repair timer");
    h.fire_at(at);
    assert!(h.requests.iter().any(|r| r.url.contains(POSITIONS)));
}

const RAILS: &str = r#"{"code":0,"data":{"longLeverage":12,"shortLeverage":34}}"#;
const ISOLATED: &str = r#"{"code":0,"data":{"marginType":"ISOLATED"}}"#;

fn joined_metadata(h: &mut Harness, first: u32, second: u32) -> HttpRequest {
    fetch_leverage(h, first, "BTCUSDT");
    fetch_leverage(h, second, "BTCUSDT");
    assert_eq!(
        h.requests
            .iter()
            .filter(|request| request.url.contains(LEVERAGE))
            .count(),
        1,
        "same-revision metadata callers share one leverage leg"
    );
    h.take(LEVERAGE)
}

#[test]
fn metadata_owner_coalesces_each_native_leg_and_completes_both_callers() {
    let mut h = Harness::ready();
    let read = joined_metadata(&mut h, 950, 951);
    h.reply(read.id, 200, FRESH_RAILS);
    assert!(
        h.done.is_empty(),
        "leverage alone cannot finish either owner"
    );
    assert_eq!(
        h.requests
            .iter()
            .filter(|request| request.url.contains("/trade/marginType"))
            .count(),
        1,
        "the joined group shares one margin leg too"
    );
    let margin = h.take("/trade/marginType");
    h.reply(margin.id, 200, ISOLATED);
    for command in [950, 951] {
        assert_eq!(metadata_rails(&h, command), (8.0, 12.0));
    }
    assert_eq!(h.done.len(), 2);
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().margin_type,
        Some(MarginType::Isolated)
    );
}

#[test]
fn metadata_owner_fails_both_joined_callers_and_keeps_good_settings() {
    let mut h = Harness::ready();
    let before = h.engine.store().setting("BTCUSDT");
    let read = joined_metadata(&mut h, 952, 953);
    h.reply(read.id, 503, "unavailable");
    for command in [952, 953] {
        failed_metadata(&h, command);
    }
    assert_eq!(h.done.len(), 2);
    assert_eq!(h.engine.store().setting("BTCUSDT"), before);
    assert!(!h.requests.iter().any(|request| {
        request.url.contains(LEVERAGE) || request.url.contains("/trade/marginType")
    }));
}

fn metadata(h: &mut Harness, command: u32) -> HttpRequest {
    h.event(Event::Command(Command::FetchLeverage {
        command,
        symbol: "BTCUSDT".into(),
    }));
    h.take("/trade/leverage")
}
fn margin_stage(h: &mut Harness, command: u32) -> HttpRequest {
    let read = metadata(h, command);
    h.reply(read.id, 200, RAILS);
    h.take("/trade/marginType")
}
fn failed_metadata(h: &Harness, command: u32) {
    assert_eq!(h.done.iter().filter(|(id, _)| *id == command).count(), 1);
    assert!(
        h.done
            .iter()
            .any(|(id, result)| *id == command && result.is_err())
    );
}

fn metadata_rails(h: &Harness, command: u32) -> (f64, f64) {
    let results = h
        .done
        .iter()
        .filter(|(id, _)| *id == command)
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 1, "read settles once");
    let value: serde_json::Value = serde_json::from_str(
        results[0]
            .1
            .as_ref()
            .expect("settings overlap still returns leverage"),
    )
    .unwrap();
    assert!(!h.command_errors.iter().any(|(id, _)| *id == command));
    (
        value["buyLeverage"].as_f64().unwrap(),
        value["sellLeverage"].as_f64().unwrap(),
    )
}

#[test]
fn metadata_race_with_newer_settings_returns_current_rails_without_publication() {
    for margin in [false, true] {
        let mut h = Harness::ready();
        let read = if margin {
            margin_stage(&mut h, 920)
        } else {
            metadata(&mut h, 920)
        };
        h.message(r#"{"e":"ACCOUNT_CONFIG_UPDATE","ac":{"s":"BTC-USDT","l":25}}"#);
        let newer = h.engine.store().setting("BTCUSDT").unwrap();
        h.reply(
            read.id,
            200,
            if margin {
                r#"{"code":0,"data":{"marginType":"UNKNOWN"}}"#
            } else {
                RAILS
            },
        );
        assert_eq!(metadata_rails(&h, 920), (25.0, 25.0));
        assert_eq!(h.engine.store().setting("BTCUSDT"), Some(newer));
        assert!(
            !h.requests
                .iter()
                .any(|r| r.url.contains("/trade/marginType"))
        );
    }
}

#[test]
fn metadata_read_started_during_any_pending_write_never_publishes() {
    for kind in 0..3 {
        for finish_before_data in [false, true] {
            let mut h = Harness::ready();
            if kind == 2 {
                h.engine.store_mut().set_positions(Vec::new());
                h.engine.store_mut().set_orders(Vec::new());
            }
            let before = h.engine.store().setting("BTCUSDT").unwrap();
            let (command, path) = match kind {
                0 => (
                    Command::SetLeverage {
                        command: 947,
                        symbol: "BTCUSDT".into(),
                        leverage: 25.,
                        side: None,
                    },
                    "/trade/leverage",
                ),
                1 => (
                    Command::SetMarginType {
                        command: 947,
                        symbol: "BTCUSDT".into(),
                        isolated: true,
                    },
                    "/trade/marginType",
                ),
                _ => (
                    Command::SetPositionMode {
                        command: 947,
                        symbol: None,
                        hedged: true,
                    },
                    "/positionSide/dual",
                ),
            };
            h.event(Event::Command(command));
            let write = h.take(path);
            assert!(h.engine.store().metadata_write_pending("BTCUSDT"));
            let read = metadata(&mut h, 948);
            assert_eq!(read.method, Method::Get);
            if finish_before_data {
                h.event(Event::HttpFailed {
                    request: write.id,
                    error: "scripted write failure",
                });
                assert!(!h.engine.store().metadata_write_pending("BTCUSDT"));
            }
            h.reply(read.id, 200, RAILS);
            if h.requests
                .iter()
                .any(|request| request.url.contains("/trade/marginType"))
            {
                let margin = h.take("/trade/marginType");
                h.reply(margin.id, 200, ISOLATED);
            }
            if !finish_before_data {
                h.event(Event::HttpFailed {
                    request: write.id,
                    error: "scripted write failure",
                });
            }
            assert!(!h.engine.store().metadata_write_pending("BTCUSDT"));
            assert_eq!(
                h.engine.store().setting("BTCUSDT"),
                Some(before),
                "a read issued during pending write {kind} must stay nonpublishing after write retirement"
            );
            assert_eq!(
                metadata_rails(&h, 948),
                (before.buy_leverage.unwrap(), before.sell_leverage.unwrap())
            );
            assert_eq!(h.done.iter().filter(|(id, _)| *id == 948).count(), 1);
            assert!(
                !h.requests
                    .iter()
                    .any(|r| r.url.contains("/trade/marginType"))
            );
        }
    }
}

#[test]
fn metadata_race_with_pending_write_returns_cached_rails_or_read_fallback() {
    for (buy, sell, expected) in [
        (Some(20.0), Some(20.0), (20.0, 20.0)),
        (None, None, (12.0, 34.0)),
        (Some(47.0), None, (47.0, 34.0)),
        (None, Some(53.0), (12.0, 53.0)),
    ] {
        for failed_write in [false, true] {
            let mut h = Harness::ready();
            h.engine.store_mut().update_setting("BTCUSDT", |setting| {
                setting.buy_leverage = buy;
                setting.sell_leverage = sell;
            });
            h.event(Event::Command(Command::SetLeverage {
                command: 921,
                symbol: "BTCUSDT".into(),
                leverage: 25.0,
                side: None,
            }));
            let write = h.take("/trade/leverage");
            assert_eq!(write.method, Method::Post);
            let before = h.engine.store().setting("BTCUSDT").unwrap();
            let read = metadata(&mut h, 922);
            assert_eq!(read.method, Method::Get);
            if failed_write {
                h.event(Event::HttpFailed {
                    request: write.id,
                    error: "scripted write failure",
                });
            }
            h.reply(read.id, 200, RAILS);
            assert_eq!(metadata_rails(&h, 922), expected);
            assert_eq!(h.engine.store().setting("BTCUSDT"), Some(before));
            assert!(
                !h.requests
                    .iter()
                    .any(|r| r.url.contains("/trade/marginType"))
            );
            assert!(!h.requests.iter().any(|r| r.method != Method::Get));
        }
    }
}

#[test]
fn superseded_metadata_still_rejects_invalid_native_leverage_responses() {
    for (status, body) in [
        (503, "{}"),
        (200, r#"{"code":109400,"msg":"invalid symbol"}"#),
        (200, r#"{"code":0,"data":{}}"#),
        (
            200,
            r#"{"code":0,"data":{"longLeverage":0,"shortLeverage":34}}"#,
        ),
    ] {
        let mut h = Harness::ready();
        let read = metadata(&mut h, 923);
        h.message(r#"{"e":"ACCOUNT_CONFIG_UPDATE","ac":{"s":"BTC-USDT","l":25}}"#);
        let newer = h.engine.store().setting("BTCUSDT");
        h.reply(read.id, status, body);
        failed_metadata(&h, 923);
        assert_eq!(h.engine.store().setting("BTCUSDT"), newer);
    }
}
#[test]
fn metadata_failures_never_publish_partial_or_guessed_settings() {
    for (status, body) in [
        (503, "{}"),
        (200, r#"{"code":0,"data":{"marginType":"UNKNOWN"}}"#),
        (200, r#"{"code":0,"data":{}}"#),
    ] {
        let mut h = Harness::ready();
        let old = h.engine.store().setting("BTCUSDT").unwrap();
        let read = margin_stage(&mut h, 902);
        assert_eq!(
            h.engine.store().setting("BTCUSDT").unwrap().leverage,
            old.leverage
        );
        h.reply(read.id, status, body);
        failed_metadata(&h, 902);
        let setting = h.engine.store().setting("BTCUSDT").unwrap();
        assert_eq!(setting.buy_leverage, old.buy_leverage);
        assert_eq!(setting.sell_leverage, old.sell_leverage);
        assert_eq!(setting.margin_type, old.margin_type);
    }
    for body in [
        r#"{"code":0,"data":{"longLeverage":0,"shortLeverage":34}}"#,
        r#"{"code":0,"data":{"longLeverage":"NaN","shortLeverage":34}}"#,
        r#"{"code":0,"data":{"longLeverage":12}}"#,
    ] {
        let mut h = Harness::ready();
        let read = metadata(&mut h, 903);
        h.reply(read.id, 200, body);
        failed_metadata(&h, 903);
        assert!(
            !h.requests
                .iter()
                .any(|r| r.url.contains("/trade/marginType"))
        );
    }
    let mut h = Harness::ready();
    let read = metadata(&mut h, 904);
    h.event(Event::HttpFailed {
        request: read.id,
        error: "scripted failure",
    });
    failed_metadata(&h, 904);
}
#[test]
fn newer_settings_writes_and_snapshots_fence_metadata() {
    for change in 0..4 {
        let mut h = Harness::ready();
        let read = margin_stage(&mut h, 905);
        match change {
            0 => h.event(Event::Command(Command::SetLeverage {
                command: 906,
                symbol: "BTCUSDT".into(),
                leverage: 25.0,
                side: None,
            })),
            1 => h.event(Event::Command(Command::SetMarginType {
                command: 906,
                symbol: "BTCUSDT".into(),
                isolated: true,
            })),
            2 => h.event(Event::Command(Command::SetPositionMode {
                command: 906,
                symbol: None,
                hedged: true,
            })),
            _ => {
                h.message(r#"{"e":"ACCOUNT_CONFIG_UPDATE","ac":{"s":"BTC-USDT","l":25}}"#);
            }
        }
        let newer = h.engine.store().setting("BTCUSDT").unwrap();
        h.reply(read.id, 200, ISOLATED);
        assert_eq!(
            metadata_rails(&h, 905),
            (newer.buy_leverage.unwrap(), newer.sell_leverage.unwrap())
        );
        assert_eq!(h.engine.store().setting("BTCUSDT"), Some(newer));
        assert_ne!(
            h.engine.store().setting("BTCUSDT").unwrap().buy_leverage,
            Some(12.0)
        );
    }
    let mut h = Harness::ready();
    h.now += POLL_MS;
    let poll = h.timers.iter().find(|(_, at)| *at == 3000.0).unwrap().0;
    h.event(Event::TimerFired { timer: poll });
    let snapshot = h.take(POSITIONS);
    let read = margin_stage(&mut h, 907);
    h.reply(snapshot.id, 200, POSITION);
    h.reply(read.id, 200, ISOLATED);
    assert_eq!(metadata_rails(&h, 907), (20.0, 20.0));
}
#[test]
fn metadata_pending_write_is_sticky_and_eligible_queries_coalesce() {
    let mut h = Harness::ready();
    h.event(Event::Command(Command::SetLeverage {
        command: 908,
        symbol: "BTCUSDT".into(),
        leverage: 25.0,
        side: None,
    }));
    let write = h.take("/trade/leverage");
    h.event(Event::Command(Command::FetchLeverage {
        command: 909,
        symbol: "BTCUSDT".into(),
    }));
    let read = h.take("/trade/leverage");
    h.reply(read.id, 200, RAILS);
    assert_eq!(metadata_rails(&h, 909), (20.0, 20.0));
    assert!(!h.requests.iter().any(|r| r.url.contains("/trade/leverage")));
    h.reply(write.id, 200, r#"{"code":0,"data":{}}"#);
    let first = margin_stage(&mut h, 910);
    fetch_leverage(&mut h, 911, "BTCUSDT");
    assert!(
        !h.requests
            .iter()
            .any(|r| r.url.contains("/trade/leverage") || r.url.contains("/trade/marginType"))
    );
    h.reply(first.id, 200, ISOLATED);
    assert_eq!(metadata_rails(&h, 910), (12.0, 34.0));
    assert!(h.done.iter().any(|(id, r)| *id == 911 && r.is_ok()));
}
#[test]
fn malformed_only_updates_repair_and_balance_only_updates_stay_quiet() {
    for source in ["P", "p", "B"] {
        let mut h = Harness::ready();
        let skipped = h.engine.health().rows_skipped;
        h.message(&format!(r#"{{"e":"ACCOUNT_UPDATE","a":{{"{source}":[{{"s":"BTC-USDT","ps":"BOTH","pa":"bad"}}]}}}}"#));
        assert_eq!(h.engine.health().rows_skipped, skipped + 1);
        assert_eq!(h.engine.store().positions()[0].contracts, 0.1);
        assert!(
            h.timers
                .iter()
                .any(|(_, at)| *at > h.now && *at < h.now + 750.0)
        );
    }
    let mut h = Harness::ready();
    let skipped = h.engine.health().rows_skipped;
    h.message(r#"{"e":"ACCOUNT_UPDATE","a":{"B":[{"a":"USDT","wb":"bad"}]}}"#);
    assert_eq!(h.engine.health().rows_skipped, skipped);
    assert!(
        !h.timers
            .iter()
            .any(|(_, at)| *at > h.now && *at < h.now + 750.0)
    );
}

#[test]
fn a_rejected_row_on_another_market_releases_the_fence() {
    let mut h = Harness::ready_with_orders(r#"{"code":0,"data":[]}"#);
    let place = |command| Command::PlaceOrders {
        command,
        orders: vec![
            serde_json::from_value(serde_json::json!({
                "symbol":"BTCUSDT", "type":"limit", "side":"buy",
                "amount":0.01, "price":60000
            }))
            .unwrap(),
        ],
    };
    h.now += 1.;
    h.event(Event::Command(place(700)));
    let first = h.take("/openApi/swap/v2/trade/order");
    h.reply(first.id, 503, "Service Unavailable");
    let fresh = h.take(ORDERS);
    h.reply(
        fresh.id,
        200,
        r#"{"code":0,"data":[{"orderId":"77","symbol":"ETH-USDT"}]}"#,
    );
    h.now += 1.;
    h.event(Event::Command(place(701)));
    h.take("/openApi/swap/v2/trade/order");
}

#[test]
fn metadata_commit_fences_older_positions_and_signature_retries_keep_the_fence() {
    let mut h = Harness::ready();
    let poll = h.timers.iter().find(|(_, at)| *at == 3000.0).unwrap().0;
    h.now = 3000.0;
    h.event(Event::TimerFired { timer: poll });
    let snapshot = h.take(POSITIONS);
    let read = margin_stage(&mut h, 912);
    h.reply(read.id, 200, ISOLATED);
    assert!(h.done.iter().any(|(id, r)| *id == 912 && r.is_ok()));
    h.reply(snapshot.id, 200, POSITION);
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().buy_leverage,
        Some(12.0)
    );
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().margin_type,
        Some(MarginType::Isolated)
    );

    for stage in [0, 1] {
        let mut h = Harness::ready();
        let read = if stage == 0 {
            metadata(&mut h, 913)
        } else {
            margin_stage(&mut h, 913)
        };
        h.reply(
            read.id,
            200,
            r#"{"code":100001,"msg":"signature mismatch"}"#,
        );
        let path = if stage == 0 {
            "/trade/leverage"
        } else {
            "/trade/marginType"
        };
        let retry = h.take(path);
        h.message(r#"{"e":"ACCOUNT_CONFIG_UPDATE","ac":{"s":"BTC-USDT","l":50}}"#);
        h.reply(retry.id, 200, if stage == 0 { RAILS } else { ISOLATED });
        assert_eq!(metadata_rails(&h, 913), (50.0, 50.0));
        assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 50.0);
        assert!(!h.requests.iter().any(|r| r.url.contains(path)));
    }
}
#[test]
fn position_source_precedence_and_mixed_balance_fallback_apply_once() {
    let mut h = Harness::ready();
    h.message(r#"{"e":"ACCOUNT_UPDATE","a":{"P":[{"s":"BTC-USDT","pa":"0.2","ep":60000,"ps":"BOTH"}],"B":[{"s":"BTC-USDT","pa":"0.3","ps":"BOTH"}],"p":[{"s":"BTC-USDT","pa":"0.4","ps":"BOTH"}]}}"#);
    assert_eq!(h.engine.store().positions()[0].contracts, 0.2);
    let skipped = h.engine.health().rows_skipped;
    h.message(r#"{"e":"ACCOUNT_UPDATE","a":{"B":[{"a":"USDT","wb":"bad"},{"s":"BTC-USDT","pa":"0.5","ps":"BOTH"}]}}"#);
    assert_eq!(h.engine.store().positions()[0].contracts, 0.5);
    assert_eq!(h.engine.health().rows_skipped, skipped);
}

#[test]
fn independent_symbol_metadata_and_empty_poll_do_not_invalidate_each_other() {
    let mut h = Harness::ready();
    let mut other = h.engine.store().market("BTCUSDT").unwrap().clone();
    other.id = "ETH-USDT".into();
    other.symbol = "ETHUSDT".into();
    other.base = "ETH".into();
    let first = h.engine.store().market("BTCUSDT").unwrap().clone();
    h.engine.store_mut().set_markets(vec![first, other]);
    let one = margin_stage(&mut h, 914);
    h.event(Event::Command(Command::FetchLeverage {
        command: 915,
        symbol: "ETHUSDT".into(),
    }));
    let two = h.take("/trade/leverage");
    assert!(two.url.contains("symbol=ETH-USDT"));
    h.reply(two.id, 200, RAILS);
    let two = h.take("/trade/marginType");
    assert!(two.url.contains("symbol=ETH-USDT"));
    h.reply(one.id, 200, ISOLATED);
    h.reply(two.id, 200, ISOLATED);
    for id in [914, 915] {
        assert!(h.done.iter().any(|(c, r)| *c == id && r.is_ok()));
    }

    let mut h = Harness::ready();
    let poll = h.timers.iter().find(|(_, at)| *at == 3000.0).unwrap().0;
    h.now = 3000.0;
    h.event(Event::TimerFired { timer: poll });
    let snapshot = h.take(POSITIONS);
    let read = margin_stage(&mut h, 916);
    h.reply(snapshot.id, 200, r#"{"code":0,"data":[]}"#);
    h.reply(read.id, 200, ISOLATED);
    assert!(h.done.iter().any(|(id, r)| *id == 916 && r.is_ok()));
}

#[test]
fn metadata_preflight_emits_one_not_sent_failure_on_the_new_completion_api() {
    let mut h = Harness::ready();
    h.engine.handle(
        h.now,
        Event::Command(Command::FetchLeverage {
            command: 917,
            symbol: "MISSING".into(),
        }),
    );
    let out = h.engine.drain_actions().collect::<Vec<_>>();
    assert_eq!(out.len(), 1);
    assert!(
        matches!(&out[0],Action::Notice(Notice::CommandFailed {command:917,error}) if error.outcome==Some(safe_cex_engine::Outcome::NotSent))
    );
}

const SIGNATURE_MISMATCH: &str = r#"{"code":100001,"msg":"signature mismatch"}"#;
/// Signed query bytes, without the per-attempt timestamp and signature.
fn native_query(r: &HttpRequest) -> String {
    let (path, query) = r.url.split_once('?').unwrap_or((&r.url, ""));
    let kept = query
        .split('&')
        .filter(|p| !p.starts_with("timestamp=") && !p.starts_with("signature="))
        .collect::<Vec<_>>()
        .join("&");
    format!("{path}?{kept}")
}

#[test]
fn plan_metadata_keeps_one_fresh_signature_retry_per_read_and_native_bytes() {
    let mut h = Harness::ready();
    let first = metadata(&mut h, 930);
    h.reply(first.id, 200, SIGNATURE_MISMATCH);
    let retry = h.take("/trade/leverage");
    assert_eq!(native_query(&retry), native_query(&first));
    assert_eq!((retry.method, &retry.body), (first.method, &first.body));
    assert_ne!(retry.id, first.id, "a fresh physical attempt");
    h.reply(retry.id, 200, RAILS);
    let margin = h.take("/trade/marginType");
    h.reply(margin.id, 200, SIGNATURE_MISMATCH);
    let margin_retry = h.take("/trade/marginType");
    assert_eq!(native_query(&margin_retry), native_query(&margin));
    h.reply(margin_retry.id, 200, ISOLATED);
    assert_eq!(metadata_rails(&h, 930), (12.0, 34.0));
    let setting = h.engine.store().setting("BTCUSDT").unwrap();
    assert_eq!(
        (
            setting.buy_leverage,
            setting.sell_leverage,
            setting.margin_type
        ),
        (Some(12.0), Some(34.0), Some(MarginType::Isolated))
    );
    assert!(
        !h.requests
            .iter()
            .any(|r| r.url.contains("/trade/leverage") || r.url.contains("/trade/marginType"))
    );
}

#[test]
fn a_second_signature_rejection_fails_the_plan_without_a_third_attempt() {
    for margin in [false, true] {
        let mut h = Harness::ready();
        let before = h.engine.store().setting("BTCUSDT");
        let (read, path) = if margin {
            (margin_stage(&mut h, 931), "/trade/marginType")
        } else {
            (metadata(&mut h, 931), "/trade/leverage")
        };
        h.reply(read.id, 200, SIGNATURE_MISMATCH);
        let retry = h.take(path);
        h.reply(retry.id, 200, SIGNATURE_MISMATCH);
        failed_metadata(&h, 931);
        assert!(!h.requests.iter().any(|r| r.url.contains(path)));
        assert_eq!(h.engine.store().setting("BTCUSDT"), before);
    }
}

#[test]
fn a_signature_retry_gets_a_fresh_native_window_after_the_first_attempt_deadline() {
    let mut h = Harness::ready();
    let start = h.now;
    let first = metadata(&mut h, 932);
    h.now = start + 15_000.0;
    h.reply(first.id, 200, SIGNATURE_MISMATCH);
    let retry = h.take("/trade/leverage");
    // Past the first attempt's 20s window, inside the retry's own fresh one.
    h.now = start + 25_000.0;
    h.reply(retry.id, 200, RAILS);
    let margin = h.take("/trade/marginType");
    h.reply(margin.id, 200, ISOLATED);
    assert_eq!(metadata_rails(&h, 932), (12.0, 34.0));
}

#[test]
fn a_silent_metadata_read_times_out_the_plan_once() {
    let mut h = Harness::ready();
    let before = h.engine.store().setting("BTCUSDT");
    let start = h.now;
    let _read = metadata(&mut h, 933);
    let due: Vec<_> = h
        .timers
        .iter()
        .filter(|(_, at)| *at <= start + 20_000.0)
        .cloned()
        .collect();
    h.now = start + 20_000.0;
    for (timer, _) in due {
        h.event(Event::TimerFired { timer });
    }
    failed_metadata(&h, 933);
    assert_eq!(h.engine.store().setting("BTCUSDT"), before);
}

#[test]
fn metadata_plan_entry_duplicate_unknown_market_cannot_fail_an_active_owner() {
    let mut h = Harness::ready();
    let _first = metadata(&mut h, 940);
    h.engine.handle(
        h.now,
        Event::Command(Command::FetchLeverage {
            command: 940,
            symbol: "MISSING".into(),
        }),
    );
    let out = h.engine.drain_actions().collect::<Vec<_>>();
    assert!(
        !out.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandFailed { command: 940, .. })
                | Action::Notice(Notice::CommandDone { command: 940, .. })
        )),
        "a duplicate entry cannot numerically terminate the active metadata owner"
    );
}

#[test]
fn metadata_plan_entry_requires_prepare_before_native_http_release() {
    let mut h = Harness::ready();
    h.engine.handle(
        h.now,
        Event::Command(Command::FetchLeverage {
            command: 941,
            symbol: "BTCUSDT".into(),
        }),
    );
    let out = h.engine.drain_actions().collect::<Vec<_>>();
    assert!(
        !out.iter().any(|action| matches!(action, Action::Http(_))),
        "metadata cannot release legacy HTTP before managed preparation"
    );
    assert!(
        out.iter().any(|action| matches!(
            action,
            Action::ManagedHttp(action)
                if matches!(action.as_ref(), safe_cex_engine::request_context::HttpAction::Prepare { .. })
        )),
        "the metadata owner must issue a real managed preparation"
    );
}

#[test]
fn metadata_plan_entry_distinct_unknown_market_keeps_native_refusal() {
    let mut h = Harness::ready();
    h.engine.handle(
        h.now,
        Event::Command(Command::FetchLeverage {
            command: 942,
            symbol: "MISSING".into(),
        }),
    );
    let out = h.engine.drain_actions().collect::<Vec<_>>();
    assert_eq!(
        out.iter()
            .filter(|action| matches!(
                action,
                Action::Notice(Notice::CommandFailed { command: 942, error })
                    if error.legacy_text() == "Unknown BingX market"
            ))
            .count(),
        1
    );
    assert!(!out.iter().any(|action| matches!(action, Action::Http(_))));
}

#[test]
fn metadata_plan_entry_native_pair_keeps_the_rails_result() {
    let mut h = Harness::ready();
    let margin = margin_stage(&mut h, 943);
    h.reply(margin.id, 200, ISOLATED);
    assert_eq!(metadata_rails(&h, 943), (12.0, 34.0));
    assert_eq!(h.done.iter().filter(|(id, _)| *id == 943).count(), 1);
}

#[test]
fn metadata_write_provider_refusal_releases_pending_owner_before_next_read() {
    struct Refusing {
        inner: safe_cex_engine::signing::Provider,
        refuse: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl safe_cex_engine::signing::Signer for Refusing {
        fn immediate(&self) -> bool {
            true
        }
        fn sign(
            &self,
            request: safe_cex_engine::signing::SignRequest,
        ) -> safe_cex_engine::signing::SignFuture {
            self.inner.sign(request)
        }
        fn sign_ready(
            &self,
            request: &safe_cex_engine::signing::SignRequest,
        ) -> Option<Result<safe_cex_engine::signing::SignResult, safe_cex_engine::signing::SignError>>
        {
            if self.refuse.load(std::sync::atomic::Ordering::SeqCst) {
                Some(Err(safe_cex_engine::signing::SignError::Refused))
            } else {
                self.inner.sign_ready(request)
            }
        }
    }
    for margin in [false, true] {
        let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = refuse.clone();
        let mut h = Harness::unstarted_with_provider(|inner| {
            std::sync::Arc::new(Refusing {
                inner,
                refuse: flag,
            })
        });
        h.respond("/quote/contracts", 200, MARKETS);
        h.respond("/quote/ticker", 200, DAILY);
        h.respond("/quote/premiumIndex", 200, PREMIUM);
        let mut h = Harness::finish_ready(h, OPEN);
        refuse.store(true, std::sync::atomic::Ordering::SeqCst);
        let requests = h.requests.len();
        let auth_failures = h.engine.health().auth_failures;
        h.event(Event::Command(if margin {
            Command::SetMarginType {
                command: 944,
                symbol: "BTCUSDT".into(),
                isolated: true,
            }
        } else {
            Command::SetLeverage {
                command: 944,
                symbol: "BTCUSDT".into(),
                leverage: 25.0,
                side: None,
            }
        }));
        assert_eq!(
            h.done
                .iter()
                .filter(|(id, result)| *id == 944 && result.is_err())
                .count(),
            1
        );
        assert_eq!(
            h.requests.len(),
            requests,
            "provider refusal releases no HTTP"
        );
        let failures = h
            .failures
            .iter()
            .filter(|(id, _)| *id == 944)
            .collect::<Vec<_>>();
        assert_eq!(failures.len(), 1);
        let mut actual = failures[0].1.clone();
        let expected = safe_cex_engine::signing::SignError::Refused.venue_error();
        let elements = actual.elements.take().expect("unsent setting outcome");
        assert_eq!(elements.len(), 1);
        assert!(matches!(&elements[0].result,
            safe_cex_engine::write_plan::ElementResult::NotSent { error: Some(error) }
            if error.as_ref() == &expected));
        assert_eq!(actual, expected);
        assert_eq!(
            h.engine.health().auth_failures,
            auth_failures,
            "provider refusal emits neither auth.rejected nor deactivation"
        );
        assert!(!h.engine.store().metadata_write_pending("BTCUSDT"));
        refuse.store(false, std::sync::atomic::Ordering::SeqCst);
        let read = margin_stage(&mut h, 945);
        let mut normal = Harness::ready();
        let expected = margin_stage(&mut normal, 946);
        assert_eq!(
            (&read.url, &read.headers, &read.body),
            (&expected.url, &expected.headers, &expected.body),
            "refusal-off delegates to the unchanged native signing recipe"
        );
        h.reply(read.id, 200, ISOLATED);
        assert_eq!(metadata_rails(&h, 945), (12.0, 34.0));
        let setting = h.engine.store().setting("BTCUSDT").unwrap();
        assert_eq!(
            (setting.buy_leverage, setting.sell_leverage),
            (Some(12.0), Some(34.0))
        );
        assert!(!h.engine.store().metadata_write_pending("BTCUSDT"));
        assert_eq!(h.done.iter().filter(|(id, _)| *id == 944).count(), 1);
    }
}

mod metadata_entry_capacity {
    use super::*;
    use safe_cex_engine::Venue;
    use safe_cex_engine::request_context::{
        CommandEntryError, Context, Error, Operation, Policy, PreflightPolicy, PreflightPurpose,
        RetryPolicy,
    };

    struct Probe {
        native: Bingx,
        markets: Vec<safe_cex_engine::model::Market>,
        roots: Vec<Context>,
        release: Option<TimerId>,
        admission: Option<Result<(), CommandEntryError>>,
    }
    fn policy() -> Policy {
        Policy {
            operation: Operation::Read,
            credential: None,
            timeout_ms: 20_000,
            pacing: None,
            retry: RetryPolicy::Never,
        }
    }
    impl Venue for Probe {
        type Pending = safe_cex_venue_bingx::Pending;
        fn capabilities(&self) -> safe_cex_engine::Capabilities {
            self.native.capabilities()
        }

        fn start(&mut self, cx: &mut safe_cex_engine::Cx<'_, Self::Pending>) {
            // Only pre-admission metadata refusals run here; native startup I/O
            // is outside this fixture, which supplies the ready market catalogue.
            cx.store.set_markets(self.markets.clone());
            self.release = Some(cx.set_timer(1001.));
        }
        fn on_command(
            &mut self,
            cx: &mut safe_cex_engine::Cx<'_, Self::Pending>,
            command: Command,
        ) {
            if let Command::FetchAccount { command: id } = command {
                if (1000..1256).contains(&id) {
                    self.roots.push(cx.admit_http_command(policy()).unwrap());
                    return;
                }
                for root in &self.roots {
                    cx.validate_read_root_context(root).unwrap();
                    cx.validate_http_context(root).unwrap();
                }
                let result = cx.begin_preflight(PreflightPolicy {
                    purpose: PreflightPurpose::ReadOnly,
                    read_credential: None,
                    write_credential: None,
                });
                self.admission = Some(result.as_ref().map(|_| ()).map_err(|e| *e));
                if let Ok(preflight) = result {
                    cx.done_preflight(&preflight, "admission-control".into())
                        .unwrap();
                }
            } else {
                self.native.on_command(cx, command);
            }
        }
        fn on_timer(&mut self, cx: &mut safe_cex_engine::Cx<'_, Self::Pending>, timer: TimerId) {
            assert_eq!(self.release.take(), Some(timer));
            cx.done_context(&self.roots.pop().unwrap(), "released-one-owner".into())
                .unwrap();
        }
        fn on_response(
            &mut self,
            _: &mut safe_cex_engine::Cx<'_, Self::Pending>,
            _: Self::Pending,
            _: Response<'_>,
        ) {
            panic!("entry proof releases no HTTP");
        }
        fn on_request_failed(
            &mut self,
            _: &mut safe_cex_engine::Cx<'_, Self::Pending>,
            _: Self::Pending,
            _: &str,
        ) {
            panic!("entry proof has no transport");
        }
        fn on_open(&mut self, _: &mut safe_cex_engine::Cx<'_, Self::Pending>, _: SocketId) {}
        fn on_close(
            &mut self,
            _: &mut safe_cex_engine::Cx<'_, Self::Pending>,
            _: SocketId,
            _: u16,
        ) {
        }
        fn on_message(
            &mut self,
            _: &mut safe_cex_engine::Cx<'_, Self::Pending>,
            _: SocketId,
            _: &str,
        ) {
        }
        fn book(&self, _: &str) -> Option<&safe_cex_engine::book::Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &safe_cex_engine::book::Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }
    fn failed(actions: &[Action], id: u32) -> safe_cex_engine::VenueError {
        let terminals = actions.iter().filter(|a| matches!(a,
            Action::Notice(Notice::CommandDone { command, .. } | Notice::CommandFailed { command, .. }) if *command == id
        )).collect::<Vec<_>>();
        assert_eq!(terminals.len(), 1, "one correlated terminal");
        match terminals[0] {
            Action::Notice(Notice::CommandFailed { error, .. }) => error.clone(),
            other => panic!("expected failure, got {other:?}"),
        }
    }
    fn no_native_effects(actions: &[Action]) {
        assert!(!actions.iter().any(|action| matches!(action,
            Action::Http(_) | Action::Sign { .. } | Action::ManagedHttp(_) | Action::Notice(Notice::Deactivate)
        ) || matches!(action,
            Action::Notice(Notice::Event(event)) if event.code == safe_cex_engine::log::code::AUTH_REJECTED
        )));
    }
    fn check(missing_key: bool) {
        let markets = Harness::ready().engine.store().markets().to_vec();
        let (native, provider) = Options {
            key: (!missing_key).then(|| "key".into()),
            secret: (!missing_key).then(|| "secret".into()),
            ..Options::default()
        }
        .build();
        let mut engine = safe_cex_engine::test_support::seeded_engine(Probe {
            native,
            markets,
            roots: Vec::new(),
            release: None,
            admission: None,
        });
        engine.set_signer(Some(provider)).unwrap();
        engine.start(1000.);
        for id in 1000..1256 {
            engine.handle(1000., Event::Command(Command::FetchAccount { command: id }));
            no_native_effects(&engine.drain_actions().collect::<Vec<_>>());
        }
        assert_eq!(engine.venue().roots.len(), 256);
        no_native_effects(&engine.drain_actions().collect::<Vec<_>>());
        engine.handle(
            1000.,
            Event::Command(Command::FetchAccount { command: 976 }),
        );
        assert_eq!(
            engine.venue().admission,
            Some(Err(CommandEntryError::Rejected(Error::Capacity)))
        );
        let actions = engine.drain_actions().collect::<Vec<_>>();
        no_native_effects(&actions);
        let capacity = failed(&actions, 976);
        assert_eq!(
            capacity.outcome, None,
            "Read admission does not invent a write outcome"
        );
        let symbol = if missing_key { "BTCUSDT" } else { "MISSING" };
        engine.handle(
            1000.,
            Event::Command(Command::FetchLeverage {
                command: 977,
                symbol: symbol.into(),
            }),
        );
        let actions = engine.drain_actions().collect::<Vec<_>>();
        no_native_effects(&actions);
        let exhausted = failed(&actions, 977);
        let timer = engine.venue().release.unwrap();
        engine.handle(1001., Event::TimerFired { timer });
        assert_eq!(engine.venue().roots.len(), 255);
        no_native_effects(&engine.drain_actions().collect::<Vec<_>>());
        engine.handle(
            1001.,
            Event::Command(Command::FetchAccount { command: 978 }),
        );
        assert_eq!(engine.venue().admission, Some(Ok(())));
        let actions = engine.drain_actions().collect::<Vec<_>>();
        no_native_effects(&actions);
        assert_eq!(actions.iter().filter(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 978, result }) if result == "admission-control")).count(), 1);
        engine.handle(
            1001.,
            Event::Command(Command::FetchLeverage {
                command: 979,
                symbol: symbol.into(),
            }),
        );
        let actions = engine.drain_actions().collect::<Vec<_>>();
        no_native_effects(&actions);
        let native = failed(&actions, 979);
        assert_eq!(
            native.legacy_text(),
            if missing_key {
                "BingX metadata requires credentials"
            } else {
                "Unknown BingX market"
            }
        );
        assert_eq!(engine.health().auth_failures, 0);
        assert_eq!(
            exhausted, capacity,
            "metadata pre-admission refusal must not bypass genuine engine capacity"
        );
    }
    #[test]
    fn unknown_market_cannot_bypass_entry_capacity() {
        check(false);
    }
    #[test]
    fn missing_key_cannot_bypass_entry_capacity() {
        check(true);
    }
}

fn retired_metadata_token(margin: bool) {
    let mut h = Harness::ready();
    let before = h.engine.store().setting("BTCUSDT");
    let packet = if margin {
        margin_stage(&mut h, 980)
    } else {
        metadata(&mut h, 980)
    };
    let live = h.engine.store().metadata_executions();
    assert_eq!(live.len(), 1);
    h.engine.store_mut().retire_metadata_work(&live[0].0);
    assert!(h.engine.store().metadata_executions().is_empty());
    h.reply(packet.id, 200, if margin { ISOLATED } else { RAILS });
    assert_eq!(h.engine.store().setting("BTCUSDT"), before);
    assert!(
        !h.requests
            .iter()
            .any(|r| r.url.contains("/trade/marginType"))
    );
    let terminal = h
        .done
        .iter()
        .filter(|(id, _)| *id == 980)
        .cloned()
        .collect::<Vec<_>>();
    let failure = h
        .failures
        .iter()
        .filter(|(id, _)| *id == 980)
        .cloned()
        .collect::<Vec<_>>();
    let fresh = margin_stage(&mut h, 981);
    h.reply(fresh.id, 200, ISOLATED);
    assert_eq!(metadata_rails(&h, 981), (12.0, 34.0));
    assert_eq!(
        terminal.len(),
        1,
        "missing Store custody cannot strand a live Plan"
    );
    assert!(terminal[0].1.is_err());
    assert_eq!(failure.len(), 1);
    assert_eq!(
        failure[0].1.kind,
        Some(safe_cex_engine::ErrorKind::Internal)
    );
    h.reply(packet.id, 200, ISOLATED);
    assert_eq!(h.done.iter().filter(|(id, _)| *id == 980).count(), 1);
}
#[test]
fn retired_metadata_token_rejects_current_settings_fallback_once() {
    retired_metadata_token(false);
}
#[test]
fn retired_metadata_token_rejects_final_margin_publication_once() {
    retired_metadata_token(true);
}

#[test]
fn refresh_settings_re_reads_the_position_mode_and_positions_and_writes_nothing() {
    let mut h = Harness::ready();
    h.requests.clear();
    h.event(Event::Command(Command::Venue {
        command: 60,
        action: safe_cex_engine::VenueAction::RefreshSettings { symbol: None },
    }));
    assert!(
        h.done
            .iter()
            .any(|(command, result)| *command == 60 && result.is_ok())
    );
    assert_eq!(
        h.requests.len(),
        1,
        "{:?}",
        h.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
    assert_eq!(h.requests[0].method, Method::Get);
    h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
    assert_eq!(h.requests.len(), 1);
    assert_eq!(h.requests[0].method, Method::Get);
    h.respond(POSITIONS, 200, POSITION);
    assert!(
        h.requests.is_empty(),
        "{:?}",
        h.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
}

#[test]
fn refresh_settings_for_a_flat_symbol_re_reads_its_leverage_and_margin_type() {
    let mut h = Harness::ready();
    h.requests.clear();
    h.event(Event::Command(Command::Venue {
        command: 61,
        action: safe_cex_engine::VenueAction::RefreshSettings {
            symbol: Some("BTCUSDT".into()),
        },
    }));
    assert!(
        h.done
            .iter()
            .any(|(command, result)| *command == 61 && result.is_ok())
    );
    let urls = h.requests.iter().map(|r| r.url.clone()).collect::<Vec<_>>();
    assert_eq!(urls.len(), 3, "{urls:?}");
    assert!(urls[0].contains(MODE), "{urls:?}");
    assert!(
        urls[1].contains(LEVERAGE) && urls[1].contains("symbol=BTC-USDT"),
        "{urls:?}"
    );
    assert!(
        urls[2].contains(MARGIN) && urls[2].contains("symbol=BTC-USDT"),
        "{urls:?}"
    );
    assert!(h.requests.iter().all(|r| r.method == Method::Get));
    h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
    h.respond(POSITIONS, 200, r#"{"code":0,"data":[]}"#);
    assert!(h.engine.store().positions().is_empty());
    h.respond(MARGIN, 200, ISOLATED);
    h.respond(LEVERAGE, 200, RAILS);
    let setting = h.engine.store().setting("BTCUSDT").unwrap();
    assert_eq!(setting.leverage, 12.0);
    assert_eq!(setting.buy_leverage, Some(12.0));
    assert_eq!(setting.sell_leverage, Some(34.0));
    assert_eq!(setting.margin_type, Some(MarginType::Isolated));
    assert!(
        h.requests.is_empty(),
        "{:?}",
        h.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
}

#[test]
fn a_failed_settings_refresh_leg_keeps_the_other_field() {
    let mut h = Harness::ready();
    h.requests.clear();
    h.event(Event::Command(Command::Venue {
        command: 62,
        action: safe_cex_engine::VenueAction::RefreshSettings {
            symbol: Some("BTCUSDT".into()),
        },
    }));
    h.respond(LEVERAGE, 200, r#"{"code":0,"data":{"longLeverage":"bad"}}"#);
    h.respond(MARGIN, 200, ISOLATED);
    let setting = h.engine.store().setting("BTCUSDT").unwrap();
    assert_eq!(setting.leverage, 20.0);
    assert_eq!(setting.margin_type, Some(MarginType::Isolated));
}

// BX2: real rows send "" for what does not apply; the row must still show.
#[test]
fn an_open_order_with_blank_fields_shows() {
    let mut h = Harness::ready();
    h.poll_late(26000.0);
    let read = h.take(ORDERS);
    h.reply(
        read.id,
        200,
        r#"{"code":0,"data":{"orders":[{"orderId":77,"symbol":"BTC-USDT","type":"LIMIT","side":"BUY","status":"NEW","origQty":"1","price":"60000","stopPrice":"","executedQty":"","closePosition":"","takeProfit":"","stopLoss":"","positionSide":"LONG"}]}}"#,
    );
    assert!(h.engine.store().order("77").is_some());
}

// BX6: a null list is an empty one.
#[test]
fn a_null_order_list_is_empty_not_a_failure() {
    let mut h = Harness::ready();
    h.poll_late(26000.0);
    let read = h.take(ORDERS);
    h.reply(read.id, 200, r#"{"code":0,"data":{"orders":null}}"#);
    assert!(
        h.logs.iter().all(|s| !s.contains("expected list")),
        "{:?}",
        h.logs
    );
    assert!(h.engine.store().loaded().orders);
}

// BX7: an unreadable order event may be a fill.
#[test]
fn an_unreadable_order_event_re_reads_orders() {
    let mut h = Harness::ready();
    h.message(
        r#"{"e":"ORDER_TRADE_UPDATE","o":{"i":1,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"FILLED","z":"not a number"}}"#,
    );
    assert!(
        h.requests.iter().any(|r| r.url.contains(ORDERS)),
        "{:?}",
        h.logs
    );
}

const SHORT_ROW: &str = r#"{"code":0,"data":[{"symbol":"BTC-USDT","positionAmt":"0.2","positionSide":"SHORT","avgPrice":"60000","unrealizedProfit":"10","leverage":20,"isolated":false,"liquidationPrice":70000,"initialMargin":"300"}]}"#;

/// The user switched mode on BingX's site: the row is believed, and the mode is read again.
#[test]
fn a_row_from_the_other_position_mode_keeps_its_side_and_rereads_the_mode() {
    let mut h = Harness::ready();
    h.fire_at(3000.0);
    h.respond(POSITIONS, 200, SHORT_ROW);
    let p = &h.engine.store().positions()[0];
    assert_eq!(p.side, PositionSide::Short);
    assert_eq!(p.id, "BTCUSDT:short");
    h.fire_at(5000.0);
    assert!(h.requests.iter().any(|r| r.url.contains(MODE)));
    h.respond(
        MODE,
        200,
        r#"{"code":0,"data":{"dualSidePosition":"true"}}"#,
    );
    assert!(h.engine.store().hedged());
}

#[test]
fn a_one_way_short_row_on_a_stale_hedged_account_is_short() {
    let mut h = Harness::new();
    h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
    h.respond(
        MODE,
        200,
        r#"{"code":0,"data":{"dualSidePosition":"true"}}"#,
    );
    h.respond(
        POSITIONS,
        200,
        r#"{"code":0,"data":[{"symbol":"BTC-USDT","positionAmt":"-0.1","positionSide":"BOTH","avgPrice":"60000","unrealizedProfit":"10","leverage":20,"isolated":false,"liquidationPrice":70000,"initialMargin":"300"}]}"#,
    );
    let p = &h.engine.store().positions()[0];
    assert_eq!(p.side, PositionSide::Short);
    assert_eq!(p.id, "BTCUSDT");
}

/// A new account may hold no balance row; it must still finish loading.
#[test]
fn an_empty_balance_list_still_loads_the_account() {
    let mut h = Harness::new();
    h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
    h.respond(BALANCE, 200, r#"{"code":0,"data":[]}"#);
    assert!(h.engine.store().loaded().balance);
}

/// BingX documents tradeMinLimit as deprecated: its absence must not empty the market list.
#[test]
fn a_contract_without_the_deprecated_minimum_still_lists() {
    let mut h = Harness::unstarted();
    h.respond(
        "/quote/contracts",
        200,
        &MARKETS.replace(r#""tradeMinLimit":"0.0001","#, ""),
    );
    assert_eq!(h.engine.store().markets().len(), 1);
}

/// A known answer through the real signing provider, not the test oracle.
#[test]
fn the_balance_read_is_signed_over_exactly_the_query_it_sends() {
    let h = Harness::new();
    let request = h
        .requests
        .iter()
        .find(|r| r.url.contains(BALANCE))
        .expect("balance read");
    eprintln!("URL {} {:?}", request.url, request.body);
    let query = request.url.split_once('?').expect("query").1;
    let (signed, signature) = query.rsplit_once("&signature=").expect("signature last");
    assert!(signed.starts_with("timestamp="), "{query}");
    assert!(!signed.contains('&') && !signature.contains('&'), "{query}");
    let expected =
        safe_cex_crypto::hmac_sha256(b"secret", signed.as_bytes(), safe_cex_crypto::Encoding::Hex);
    assert_eq!(signature, expected);
}

/// As legacy: a held position with no leverage still shows, its margin unknown.
#[test]
fn a_position_with_leverage_zero_is_shown() {
    let mut h = Harness::new();
    h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
    h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
    h.respond(
        POSITIONS,
        200,
        &POSITION.replace("\"leverage\":20", "\"leverage\":0"),
    );
    let positions = h.engine.store().positions();
    assert_eq!(positions.len(), 1, "{:?}", h.logs);
    assert_eq!(positions[0].contracts, 0.1);
}

/// A gateway's HTML error is a failed HTTP status, not a malformed BingX envelope.
#[test]
fn a_non_json_error_page_reports_its_http_status() {
    let mut h = Harness::new();
    h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
    h.respond(MODE, 502, "<html><body>502 Bad Gateway</body></html>");
    let text = format!("{:?}", (&h.logs, &h.errors));
    assert!(text.contains("HTTP 502"), "{text}");
    assert!(
        !text.contains("malformed BingX response envelope"),
        "{text}"
    );
}

/// A 200 whose body is not BingX's envelope says which read it was and what came back.
#[test]
fn a_malformed_success_names_its_read() {
    let mut h = Harness::new();
    h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
    h.respond(MODE, 200, "upstream timeout");
    let text = format!("{:?}", (&h.logs, &h.errors));
    assert!(text.contains("malformed BingX response envelope"), "{text}");
    assert!(text.contains("position mode"), "{text}");
}

/// The account read cover in the source's snapshot, if any.
fn account_cover(h: &mut Harness) -> Option<f64> {
    let frame = h.engine.snapshot_frame(h.now).to_vec();
    wire::sections(&frame)
        .find(|(kind, _)| *kind == wire::section::ORDERS_READ)
        .map(|(_, payload)| f64::from_le_bytes(payload[8..16].try_into().unwrap()))
        .filter(|cover| !cover.is_nan())
}

/// Read covers (docs/plans/RUST_FRAME_FED_READ_COVER.md step 1d): a complete
/// open-orders read sends its send time directly after ORDERS.
#[test]
fn a_complete_open_orders_read_sends_its_cover_beside_orders() {
    let mut h = Harness::ready();
    let startup = account_cover(&mut h).unwrap();
    h.poll_late(26000.0);
    let read = h.take(ORDERS);
    let polled = h.now;
    h.now += 3000.0;
    h.reply(read.id, 200, OPEN);
    let frame = h.engine.snapshot_frame(h.now).to_vec();
    let kinds: Vec<u16> = wire::sections(&frame).map(|(kind, _)| kind).collect();
    let orders = kinds
        .iter()
        .position(|kind| *kind == wire::section::ORDERS)
        .unwrap();
    assert_eq!(kinds[orders + 1], wire::section::ORDERS_READ, "{kinds:?}");
    let cover = account_cover(&mut h).unwrap();
    assert!(
        cover > startup && cover <= polled,
        "its send ({cover}), not its landing ({})",
        h.now
    );
}

/// H10: the user stream reports a new order after the read's release; the read
/// lacks it, keeps the row, and proves no newer cover.
#[test]
fn a_stream_order_after_the_reads_release_leaves_its_cover_where_it_was() {
    let mut h = Harness::ready();
    let before = account_cover(&mut h);
    h.poll_late(26000.0);
    let read = h.take(ORDERS);
    h.message(r#"{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{"i":4242,"s":"BTC-USDT","o":"LIMIT","S":"SELL","X":"NEW","q":"0.1","z":"0","p":"61000"}}"#);
    h.reply(read.id, 200, OPEN);
    assert!(
        h.engine.store().order("4242").is_some(),
        "the stream row stays"
    );
    assert_eq!(account_cover(&mut h), before);
}

/// An open order of a type BingX cannot map exactly (it is kept as a
/// conditional and reported) proves no newer cover; the healthy row publishes.
#[test]
fn an_open_order_of_an_unknown_type_proves_no_newer_cover() {
    let mut h = Harness::ready();
    let before = account_cover(&mut h);
    h.poll_late(26000.0);
    let read = h.take(ORDERS);
    h.reply(
        read.id,
        200,
        &OPEN.replace(r#"{"code":0,"data":{"orders":["#, r#"{"code":0,"data":{"orders":[{"orderId":77,"symbol":"BTC-USDT","type":"NOT_A_TYPE","side":"BUY","status":"NEW","origQty":"0.1","executedQty":"0","price":"1"},"#),
    );
    assert!(h.engine.store().order(ORDER_ID).is_some());
    assert_eq!(account_cover(&mut h), before);
}

#[test]
fn unidentified_row_cannot_advance_cover() {
    let mut h = Harness::ready();
    let before = account_cover(&mut h);
    h.poll_late(26000.);
    let read = h.take(ORDERS);
    h.reply(
        read.id,
        200,
        r#"{"code":0,"data":{"orders":[{"broken":true}]}}"#,
    );
    assert!(h.engine.store().order(ORDER_ID).is_some());
    assert_eq!(account_cover(&mut h), before);
}
#[test]
fn named_malformed_row_cannot_advance_cover() {
    let mut h = Harness::ready();
    let before = account_cover(&mut h);
    h.poll_late(26000.);
    let read = h.take(ORDERS);
    h.reply(
        read.id,
        200,
        &OPEN.replace(r#""origQty":"0.2""#, r#""origQty":"NaN""#),
    );
    assert_eq!(h.engine.store().order(ORDER_ID).unwrap().amount, 0.2);
    assert_eq!(account_cover(&mut h), before);
}
#[test]
fn same_clock_stream_then_old_read_keeps_classification() {
    let mut h = Harness::ready();
    let before = account_cover(&mut h);
    h.poll_late(26000.);
    let read = h.take(ORDERS);
    h.event(Event::WsMessage { socket: h.private(), text: r#"{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{"i":4242,"s":"BTC-USDT","o":"STOP_MARKET","S":"SELL","X":"NEW","q":"0.1","z":"0","p":"0","sp":"58000","R":true}}"# });
    let old = h.engine.store().order("4242").unwrap().clone();
    assert_eq!(old.kind, safe_cex_engine::model::OrderType::StopLoss);
    let before_frame = h.engine.snapshot_frame(h.now).to_vec();
    let before_meta = wire::sections(&before_frame)
        .find(|(k, _)| *k == wire::section::VENUE_STATE)
        .unwrap()
        .1
        .to_vec();
    h.reply(read.id, 200, OPEN);
    let after_frame = h.engine.snapshot_frame(h.now).to_vec();
    let after_meta = wire::sections(&after_frame)
        .find(|(k, _)| *k == wire::section::VENUE_STATE)
        .unwrap()
        .1
        .to_vec();
    assert_eq!(
        after_meta, before_meta,
        "refused rows retain their native classification too"
    );
    assert_eq!(h.engine.store().order("4242"), Some(&old));
    assert_eq!(account_cover(&mut h), before);
}
#[test]
fn old_delivery_after_fresh_commit_is_inert() {
    let mut h = Harness::ready();
    h.poll_late(26000.);
    let read = h.take(ORDERS);
    h.reply(read.id, 200, &OPEN.replace("59000", "59001"));
    assert_eq!(h.engine.store().order(ORDER_ID).unwrap().price, 59001.);
    let cover = account_cover(&mut h);
    h.reply(read.id, 200, OPEN);
    assert_eq!(h.engine.store().order(ORDER_ID).unwrap().price, 59001.);
    assert_eq!(account_cover(&mut h), cover);
}

#[test]
fn keepalive_recovery_does_not_taint_a_later_local_deadline() {
    let mut h = Harness::ready();
    h.fire_at(1_801_000.);
    let put = h.take(KEY);
    assert_eq!(put.method, Method::Put);
    h.reply(
        put.id,
        200,
        r#"{"code":100410,"msg":"listen key expired; 请稍后重试"}"#,
    );
    h.fire_recovery();
    let key = h.take(KEY);
    assert_eq!(key.method, Method::Post);
    h.events.clear();
    h.fire_at(h.now + 20_000.);
    let bad: Vec<_> = h
        .events
        .iter()
        .filter(|e| {
            e.fields.iter().any(|(k, v)| {
                *k == "kind" && *v == safe_cex_engine::Value::Str("rateLimited".into())
            })
        })
        .collect();
    assert!(
        bad.is_empty(),
        "local timeout inherited a prior response: {bad:?}"
    );
}

#[test]
fn keepalive_rate_evidence_cannot_mask_a_later_provider_refusal() {
    struct Refusing {
        inner: safe_cex_engine::signing::Provider,
        refuse: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl safe_cex_engine::signing::Signer for Refusing {
        fn immediate(&self) -> bool {
            true
        }
        fn sign(
            &self,
            request: safe_cex_engine::signing::SignRequest,
        ) -> safe_cex_engine::signing::SignFuture {
            self.inner.sign(request)
        }
        fn sign_ready(
            &self,
            request: &safe_cex_engine::signing::SignRequest,
        ) -> Option<Result<safe_cex_engine::signing::SignResult, safe_cex_engine::signing::SignError>>
        {
            if self.refuse.load(std::sync::atomic::Ordering::SeqCst) {
                Some(Err(safe_cex_engine::signing::SignError::Refused))
            } else {
                self.inner.sign_ready(request)
            }
        }
    }

    for expired in [false, true] {
        let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = refuse.clone();
        let mut h = Harness::unstarted_with_provider(|inner| {
            std::sync::Arc::new(Refusing {
                inner,
                refuse: flag,
            })
        });
        h.respond("/quote/contracts", 200, MARKETS);
        h.respond("/quote/ticker", 200, DAILY);
        h.respond("/quote/premiumIndex", 200, PREMIUM);
        let mut h = Harness::finish_ready(h, OPEN);
        h.fire_at(1_801_000.);
        let put = h.take(KEY);
        let message = if expired {
            "listen key expired; 请稍后重试"
        } else {
            "请稍后重试"
        };
        h.reply(
            put.id,
            200,
            &format!(r#"{{"code":100410,"msg":"{message}"}}"#),
        );
        refuse.store(true, std::sync::atomic::Ordering::SeqCst);
        h.event(Event::Command(Command::Venue {
            command: 999,
            action: safe_cex_engine::VenueAction::ReadPositions,
        }));
        let error = &h
            .failures
            .iter()
            .find(|(id, _)| *id == 999)
            .expect("provider refusal")
            .1;
        assert_ne!(
            error.kind,
            Some(safe_cex_engine::ErrorKind::RateLimited),
            "expired={expired}: {error:?}"
        );
        assert_eq!(error.venue_code, None, "expired={expired}: {error:?}");
        assert_eq!(error.retry_after_ms, None, "expired={expired}: {error:?}");
        assert!(
            error.message.contains(
                &safe_cex_engine::signing::SignError::Refused
                    .venue_error()
                    .message
            ),
            "{error:?}"
        );
        assert_eq!(
            error,
            &safe_cex_engine::signing::SignError::Refused.venue_error()
        );
        assert_eq!(h.failures.iter().filter(|(id, _)| *id == 999).count(), 1);
    }
}

#[test]
fn protective_references_keep_the_real_field_receipt_through_seed_and_live_updates() {
    for (working_type, live_last, allowed) in [
        ("CONTRACT_PRICE", None, false),
        ("MARK_PRICE", None, true),
        ("CONTRACT_PRICE", Some(false), false),
        ("CONTRACT_PRICE", Some(true), true),
        ("MARK_PRICE", Some(false), true),
    ] {
        let orders = serde_json::json!({"code":0,"data":{"orders":[{
            "orderId":ORDER_ID,"symbol":"BTC-USDT","type":"STOP_MARKET","side":"SELL",
            "status":"NEW","origQty":"0.1","executedQty":"0","stopPrice":"59000",
            "positionSide":"BOTH","reduceOnly":true,"workingType":working_type
        }]}})
        .to_string();
        let mut h = Harness::unstarted();
        h.respond("/quote/contracts", 200, MARKETS);
        h.respond("/quote/ticker", 200, DAILY);
        if live_last.is_none() {
            h.now += 5001.;
        }
        h.respond("/quote/premiumIndex", 200, PREMIUM);
        let mut h = Harness::finish_ready(h, &orders);
        if let Some(last_present) = live_last {
            h.now += 5001.;
            let public = h
                .sockets
                .iter()
                .find(|(_, u)| !u.contains("listenKey="))
                .unwrap()
                .0;
            h.event(Event::WsOpened { socket: public });
            let mut row = serde_json::json!({"symbol":"BTC-USDT","fairPrice":"60001","indexPrice":"60002","fundingRate":"0.01"});
            if last_present {
                row["tradePrice"] = "60000".into();
            }
            h.event(Event::WsMessage {
                socket: public,
                text:
                    &serde_json::json!({"dataType":"market.contracts","data":{"contracts":[row]}})
                        .to_string(),
            });
        }
        h.event(Event::Command(Command::AmendOrder {
            command: 304,
            id: ORDER_ID.into(),
            price: Some(59100.),
            amount: None,
        }));
        assert_eq!(
            h.requests
                .iter()
                .any(|r| r.method == Method::Delete && r.url.contains("/trade/order?")),
            allowed,
            "{working_type}/{live_last:?}: {:?}",
            h.failures
        );
        if allowed {
            assert!(
                !h.requests
                    .iter()
                    .any(|r| r.url.contains("/quote/ticker")
                        || r.url.contains("/quote/premiumIndex")),
                "fresh native proof needs no read"
            );
        }
        if !allowed {
            let read = h.take("/quote/ticker");
            h.reply(
                read.id,
                200,
                r#"{"code":0,"data":[{"symbol":"BTC-USDT","time":6001}]}"#,
            );
            let error = &h.failures.iter().find(|(id, _)| *id == 304).unwrap().1;
            assert!(error.message.contains("reference stale"), "{error:?}");
            assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
            assert_eq!(
                h.engine.store().order(ORDER_ID).unwrap().status,
                OrderStatus::Open
            );
        }
    }
}

#[test]
fn a_refused_premium_envelope_cannot_renew_a_protective_reference() {
    let orders = serde_json::json!({"code":0,"data":{"orders":[{
        "orderId":ORDER_ID,"symbol":"BTC-USDT","type":"STOP_MARKET","side":"SELL",
        "status":"NEW","origQty":"0.1","executedQty":"0","stopPrice":"59000",
        "positionSide":"BOTH","reduceOnly":true,"workingType":"MARK_PRICE"
    }]}})
    .to_string();
    let mut h = Harness::unstarted();
    h.respond("/quote/contracts", 200, MARKETS);
    h.respond("/quote/ticker", 200, DAILY);
    h.now += 5001.;
    h.respond(
        "/quote/premiumIndex",
        200,
        &PREMIUM.replacen("\"code\":0", "\"code\":100410", 1),
    );
    let mut h = Harness::finish_ready(h, &orders);
    h.event(Event::Command(Command::AmendOrder {
        command: 305,
        id: ORDER_ID.into(),
        price: Some(59100.),
        amount: None,
    }));
    assert!(
        !h.requests
            .iter()
            .any(|r| r.method == Method::Delete && r.url.contains("/trade/order?"))
    );
    let read = h.take("/quote/premiumIndex");
    h.reply(
        read.id,
        200,
        &PREMIUM.replacen("\"code\":0", "\"code\":100410", 1),
    );
    let error = &h.failures.iter().find(|(id, _)| *id == 305).unwrap().1;
    assert!(error.message.contains("reference stale"), "{error:?}");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
}

#[test]
fn review_stream_stop_omission_refuses_edit_without_native_provenance() {
    let orders = serde_json::json!({"code":0,"data":{"orders":[{
        "orderId":ORDER_ID,"symbol":"BTC-USDT","type":"STOP_MARKET","side":"SELL",
        "status":"NEW","origQty":"0.1","executedQty":"0","stopPrice":"59000",
        "positionSide":"BOTH","reduceOnly":true,"closePosition":false,"workingType":"CONTRACT_PRICE",
        "stopGuaranteed":false,"priceProtect":true,"positionId":8389765519993909001_u64
    }]}}).to_string();
    let mut h = Harness::ready_with_orders(&orders);
    h.message(r#"{"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"STOP_MARKET","S":"SELL","X":"NEW","q":"0.1","z":"0","sp":"59000","p":"0","ps":"BOTH","wt":"CONTRACT_PRICE"}}"#);
    h.requests.clear();
    h.event(Event::Command(Command::AmendOrder {
        command: 301,
        id: ORDER_ID.into(),
        price: Some(59100.0),
        amount: None,
    }));
    finish_protection_price_reads(&mut h);
    assert!(
        h.requests
            .iter()
            .all(|request| request.method == Method::Get)
    );
    assert!(
        h.failures.iter().any(|(command, error)| *command == 301
            && error.outcome == Some(safe_cex_engine::Outcome::NotSent)
            && error.message.contains("protection is unconfirmed")),
        "{:?}",
        h.failures
    );
}

#[test]
fn native_stop_snapshot_supplies_exact_replacement_parameters_and_frame_provenance() {
    use safe_cex_engine::{Venue, error::Protection};
    let orders = serde_json::json!({"code":0,"data":{"orders":[{
        "orderId":ORDER_ID,"symbol":"BTC-USDT","type":"STOP_MARKET","side":"SELL",
        "status":"NEW","origQty":"0.1","executedQty":"0","stopPrice":"59000",
        "positionSide":"BOTH","reduceOnly":true,"closePosition":false,"workingType":"CONTRACT_PRICE",
        "stopGuaranteed":false,"priceProtect":true,"positionId":8389765519993909001_u64
    }]}}).to_string();
    let mut h = Harness::ready_with_orders(&orders);
    let state = h.engine.venue().export_venue_state().unwrap();
    assert_eq!(state[0], 6);
    assert!(String::from_utf8_lossy(&state).contains("8389765519993909001"));
    let mut source = safe_cex_engine::Store::default();
    source.set_markets(h.engine.store().markets().to_vec());
    source.set_tickers(h.engine.store().tickers().to_vec());
    source.set_orders(h.engine.store().orders().to_vec());
    source.set_positions(h.engine.store().positions().to_vec());
    let pending = source.take_pending();
    let mut writer = wire::FrameWriter::new(Vec::new(), h.now);
    source.write(&pending, &mut writer);
    writer.venue_state(&state);
    let frame = writer.finish();
    let mut destination = support::engine(Options {
        key: Some("key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    destination.set_frame_fed().unwrap();
    destination.start(h.now);
    let contracts = safe_cex_engine::test_support::prepared_actions(&mut destination, h.now)
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) => Some(r),
            _ => None,
        })
        .unwrap();
    destination.handle(
        h.now,
        Event::HttpResponse {
            request: contracts.id,
            response: Response {
                status: 200,
                headers: "",
                body: MARKETS,
            },
        },
    );
    safe_cex_engine::test_support::prepared_actions(&mut destination, h.now);
    destination.apply_frame(h.now, &frame, true).unwrap();
    destination.handle(
        h.now,
        Event::Command(Command::AmendOrder {
            command: 302,
            id: ORDER_ID.into(),
            price: Some(59100.),
            amount: None,
        }),
    );
    let outgoing = safe_cex_engine::test_support::prepared_actions(&mut destination, h.now);
    assert!(
        outgoing.iter().all(|a| !matches!(a,
        Action::Http(r) if r.method != Method::Get)),
        "a frame cannot authorize a destructive leg: {outgoing:?}"
    );
    let reference = outgoing
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/quote/ticker") => Some(r),
            _ => None,
        })
        .expect("missing receipt requires one public read");
    destination.handle(
        h.now,
        Event::HttpFailed {
            request: reference.id,
            error: "offline",
        },
    );
    let failed = safe_cex_engine::test_support::prepared_actions(&mut destination, h.now);
    assert!(
        failed.iter().any(|a| matches!(a,
        Action::Notice(Notice::CommandFailed { error, .. })
            if error.outcome == Some(safe_cex_engine::Outcome::NotSent)
                && error.message.contains("reference stale"))),
        "{failed:?}"
    );

    h.event(Event::Command(Command::AmendOrder {
        command: 301,
        id: ORDER_ID.into(),
        price: Some(59100.),
        amount: None,
    }));
    // Cancel, confirm, place (#3828): the exact native original rides the replacement.
    let cancel = h.take("/trade/order?");
    assert_eq!(cancel.method, Method::Delete);
    h.reply(cancel.id,200,&serde_json::json!({"code":0,"data":{"orderId":ORDER_ID,"status":"CANCELED","executedQty":"0"}}).to_string());
    let edit = h.take("/trade/order");
    assert_eq!(edit.method, Method::Post);
    let body: serde_json::Value = serde_json::from_str(edit.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["stopPrice"].as_f64(), Some(59100.));
    assert_eq!(body["quantity"].as_f64(), Some(0.1));
    assert_eq!(body["positionId"].as_u64(), Some(8389765519993909001));
    assert_eq!(body["reduceOnly"], true);
    // BingX types both flags as strings and refuses a JSON boolean (EK1).
    assert_eq!(body["priceProtect"], "true");
    // A disabled guarantee is BingX's default and placement never sends it; its replay
    // drew 109400 after the cancel landed (TEALSTREET-NEXT-EK1), so it is left out.
    assert!(body.get("stopGuaranteed").is_none(), "{body}");
    assert_eq!(body["workingType"], "CONTRACT_PRICE");
    h.reply(
        edit.id,
        200,
        r#"{"code":110411,"msg":"would immediately trigger"}"#,
    );
    // EK1: this pinned "no put-back" after #3828. A DEFINITE refusal now puts the
    // original back once at its old trigger; an unclear one still puts nothing back.
    let restore = h.take("/trade/order");
    assert_eq!(restore.method, Method::Post);
    let body: serde_json::Value = serde_json::from_str(restore.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["stopPrice"].as_f64(), Some(59000.));
    assert_eq!(body["positionId"].as_u64(), Some(8389765519993909001));
    assert_eq!(body["priceProtect"], "true");
    h.reply(
        restore.id,
        200,
        r#"{"code":0,"data":{"order":{"orderId":"8389765519993909002","symbol":"BTC-USDT","side":"SELL","type":"STOP_MARKET","status":"NEW"}}}"#,
    );
    let error = &h
        .failures
        .iter()
        .find(|(command, _)| *command == 301)
        .unwrap()
        .1;
    assert_eq!(error.protection, Some(Protection::Restored), "{error:?}");
    // Its cancel, refusal and put-back are all known, so the engine gives no single outcome.
    assert_eq!(error.outcome, None, "{error:?}");
    assert!(
        error.message.contains("was put back as a new order"),
        "{error:?}"
    );
}

#[test]
fn trigger_market_keeps_native_guarantee_flags_on_its_replacement() {
    let orders = serde_json::json!({"code":0,"data":{"orders":[{
        "orderId":ORDER_ID,"symbol":"BTC-USDT","type":"TRIGGER_MARKET","side":"SELL",
        "status":"NEW","origQty":"0.1","executedQty":"0","stopPrice":"59000",
        "positionSide":"BOTH","reduceOnly":true,"workingType":"CONTRACT_PRICE","stopGuaranteed":true
    }]}})
    .to_string();
    let mut h = Harness::ready_with_orders(&orders);
    h.event(Event::Command(Command::AmendOrder {
        command: 303,
        id: ORDER_ID.into(),
        price: Some(59100.),
        amount: None,
    }));
    let cancel = h.take("/trade/order");
    assert_eq!(cancel.method, Method::Delete);
    h.reply(cancel.id,200,&serde_json::json!({"code":0,"data":{"orderId":ORDER_ID,"status":"CANCELED","executedQty":"0"}}).to_string());
    let replacement = h.take("/trade/order");
    assert_eq!(replacement.method, Method::Post);
    let body: serde_json::Value =
        serde_json::from_str(replacement.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["type"], "TRIGGER_MARKET");
    assert_eq!(body["stopGuaranteed"], "true");
    assert_eq!(body["workingType"], "CONTRACT_PRICE");
    assert_eq!(body["reduceOnly"], true);
    h.reply(
        replacement.id,
        200,
        r#"{"code":110411,"msg":"would trigger"}"#,
    );
    // EK1: a definite refusal puts the original back once (was: none, #3828). When
    // that is refused too the position is unprotected and nothing more is sent.
    let restore = h.take("/trade/order");
    let body: serde_json::Value = serde_json::from_str(restore.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["stopPrice"].as_f64(), Some(59000.));
    assert_eq!(body["stopGuaranteed"], "true");
    h.reply(restore.id, 200, r#"{"code":110411,"msg":"would trigger"}"#);
    let error = &h.failures.iter().find(|(c, _)| *c == 303).unwrap().1;
    assert_eq!(
        error.protection,
        Some(safe_cex_engine::error::Protection::Unprotected)
    );
    assert!(
        error.message.contains("putting it back failed too"),
        "{error:?}"
    );
    assert!(
        !h.requests
            .iter()
            .any(|r| r.method == Method::Post && r.url.ends_with("/trade/order"))
    );
}

#[path = "account/leftover_stop.rs"]
mod leftover_stop;
#[path = "account/protective_reference.rs"]
mod protective_reference;

/// TEAL-179: a BingX client ID never changes, and a bracket entry's link lives in
/// it, so a stream update or snapshot row that omits the field keeps the known one.
#[test]
fn an_update_without_a_client_id_keeps_the_known_one() {
    let mut h = Harness::ready();
    assert_eq!(
        h.engine
            .store()
            .order(ORDER_ID)
            .unwrap()
            .client_order_id
            .as_deref(),
        Some("client")
    );
    h.message(r#"{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"NEW","q":"0.2","z":"0","p":"59000","ps":"BOTH"}}"#);
    assert_eq!(
        h.engine
            .store()
            .order(ORDER_ID)
            .unwrap()
            .client_order_id
            .as_deref(),
        Some("client")
    );
    // Claude FINDINGS on 122f49eb: an empty client ID doesn't overwrite it either.
    h.message(r#"{"e":"ORDER_TRADE_UPDATE","E":1002,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"NEW","q":"0.2","z":"0","p":"59000","ps":"BOTH","c":""}}"#);
    assert_eq!(
        h.engine
            .store()
            .order(ORDER_ID)
            .unwrap()
            .client_order_id
            .as_deref(),
        Some("client")
    );
    h.poll_late(26000.0);
    h.respond(
        ORDERS,
        200,
        &OPEN.replace(r#","clientOrderId":"client""#, ""),
    );
    assert_eq!(
        h.engine
            .store()
            .order(ORDER_ID)
            .unwrap()
            .client_order_id
            .as_deref(),
        Some("client")
    );
}

/// CodeRabbit on 63bab11d: the amendment metadata copy keeps the client ID the
/// store restored, so an update omitting it still allows an exact amendment.
#[test]
fn an_update_without_a_client_id_still_allows_an_amendment() {
    for stream in [true, false] {
        let mut h = Harness::ready();
        if stream {
            h.message(r#"{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"NEW","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
        } else {
            h.poll_late(26000.0);
            h.respond(
                ORDERS,
                200,
                &OPEN.replace(r#","clientOrderId":"client""#, ""),
            );
        }
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: None,
            amount: Some(0.3),
        }));
        assert!(
            !h.failures.iter().any(|(command, _)| *command == 89),
            "stream {stream}: {:?}",
            h.failures
        );
        assert!(
            h.requests.iter().any(|r| r.url.contains("/trade/amend")),
            "stream {stream}"
        );
    }
}

#[test]
fn malformed_position_envelope_revokes_completeness() {
    let mut h = Harness::ready();
    assert!(h.engine.store().positions_complete());
    h.message(r#"{"e":"ACCOUNT_UPDATE","a":{"P":"bad"}}"#);
    assert!(!h.engine.store().positions_complete());
}

#[test]
fn completeness_review_zero_size_residual_value_is_not_flat() {
    for symbol in ["BTC-USDT", "UNKNOWN-USDT"] {
        let mut h = Harness::new();
        h.respond(KEY, 200, r#"{"listenKey":"key-one"}"#);
        h.respond(MODE, 200, r#"{"code":0,"data":{"dualSidePosition":false}}"#);
        let row = POSITION
            .replace("BTC-USDT", symbol)
            .replace(r#""positionAmt":"0.1""#, r#""positionAmt":"0""#)
            .replace(r#""unrealizedProfit":"10""#, r#""unrealizedProfit":"20""#);
        h.respond(POSITIONS, 200, &row);
        assert!(!h.engine.store().positions_complete(), "{symbol}");
        let missing = if symbol == "BTC-USDT" { "" } else { symbol };
        assert_eq!(
            h.engine.store().positions_complete_except().join(","),
            missing
        );
        if symbol == "BTC-USDT" {
            let position = &h.engine.store().positions()[0];
            assert_eq!((position.contracts, position.notional), (0.0, 20.0));
        }
    }
}

#[test]
fn sparse_stream_cannot_authorize_replacing_a_rest_protected_entry() {
    for sparse in [false, true] {
        let protected = OPEN.replace(
            "\"timeInForce\":\"GTC\"",
            "\"timeInForce\":\"GTC\",\"stopLoss\":{\"stopPrice\":58000}",
        );
        let mut h = Harness::ready_with_orders(&protected);
        if sparse {
            h.message(r#"{"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"NEW","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
        }
        h.requests.clear();
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(58500.0),
            amount: None,
        }));
        finish_protection_price_reads(&mut h);
        assert!(
            !h.requests
                .iter()
                .any(|r| r.url.contains("/trade/cancelReplace")
                    || (r.method == Method::Delete && r.url.contains("/trade/order"))),
            "sparse={sparse}: {:?}",
            h.requests
        );
        assert!(
            h.failures.iter().any(|(id, _)| *id == 89),
            "{sparse}: failures={:?} requests={:?}",
            h.failures,
            h.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
        );
        assert!(h.engine.store().order(ORDER_ID).is_some());
    }
}

#[test]
fn atomic_replace_with_late_unknown_keeps_accepted_identity_and_warns_about_protection() {
    use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
    let mut h = Harness::ready();
    h.requests.clear();
    h.event(Event::Command(Command::AmendOrder {
        command: 89,
        id: ORDER_ID.into(),
        price: Some(58500.0),
        amount: None,
    }));
    finish_protection_price_reads(&mut h);
    let replacement = h.take("/trade/cancelReplace");
    h.message(r#"{"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"NEW","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
    h.reply(replacement.id, 200, r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"replacement"}}"#);
    let error = &h
        .failures
        .iter()
        .find(|(command, _)| *command == 89)
        .expect("accepted replacement must warn about attachment uncertainty")
        .1;
    assert!(error.message.starts_with("Order replaced."), "{error:?}");
    assert!(
        error
            .message
            .contains("because an update during the change could not show its TP/SL;"),
        "{error:?}"
    );
    assert!(
        error.message.contains("protection") && error.message.contains("TP/SL"),
        "{error:?}"
    );
    assert!(error.presents);
    assert_eq!(error.protection, None);
    assert!(
        error
            .partial
            .as_ref()
            .is_some_and(|partial| partial.order_ids.iter().any(|id| id == "replacement")),
        "{error:?}"
    );
    assert!(
        matches!(error.elements.as_ref().unwrap().0.as_slice(), [cancel, placed]
        if matches!(&cancel.result, ElementResult::Applied { effect: AppliedEffect::Cancel, target_order_id: Some(id), .. } if id == ORDER_ID)
        && matches!(&placed.result, ElementResult::Placed { order_ids } if order_ids == &["replacement"])),
        "{error:?}"
    );
    assert!(
        !h.requests
            .iter()
            .any(|request| request.method == Method::Post
                && request.url.contains("/trade/cancelReplace"))
    );
}

#[test]
fn atomic_replace_with_late_unknown_and_lost_response_warns_without_inventing_a_placement() {
    use safe_cex_engine::write_plan::ElementResult;
    let mut h = Harness::ready();
    h.requests.clear();
    h.event(Event::Command(Command::AmendOrder {
        command: 89,
        id: ORDER_ID.into(),
        price: Some(58500.0),
        amount: None,
    }));
    finish_protection_price_reads(&mut h);
    let replacement = h.take("/trade/cancelReplace");
    h.message(r#"{"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"NEW","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
    h.event(Event::HttpFailed {
        request: replacement.id,
        error: "response lost after dispatch",
    });
    let error = &h
        .failures
        .iter()
        .find(|(command, _)| *command == 89)
        .expect("lost replacement response must warn about attachment uncertainty")
        .1;
    assert_eq!(
        error.outcome,
        Some(safe_cex_engine::Outcome::Unknown),
        "{error:?}"
    );
    assert!(error.message.contains("may still be open"), "{error:?}");
    assert!(
        error.message.contains("protection") && error.message.contains("TP/SL"),
        "{error:?}"
    );
    assert!(
        error
            .partial
            .as_ref()
            .is_none_or(|partial| partial.order_ids.is_empty()),
        "{error:?}"
    );
    assert!(
        error
            .elements
            .as_ref()
            .unwrap()
            .iter()
            .all(|row| matches!(row.result, ElementResult::Unknown { .. })),
        "{error:?}"
    );
    assert!(
        !h.requests
            .iter()
            .any(|request| request.method == Method::Post
                && request.url.contains("/trade/cancelReplace"))
    );
}

fn complete_source_link_after_sent_cancel(after_bind: bool) {
    use safe_cex_engine::request_context::{Claim, HttpAction, Prepared};
    use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
    for filled in [false, true] {
        let orders = serde_json::json!({"code":0,"data":{"orders":[{
            "orderId":ORDER_ID,"symbol":"BTC-USDT","type":"STOP_MARKET","side":"SELL",
            "status":"NEW","origQty":"0.1","executedQty":"0","stopPrice":"59000",
            "positionSide":"BOTH","reduceOnly":true,"closePosition":false,"workingType":"MARK_PRICE"
        }]}})
        .to_string();
        let mut h = Harness::ready_with_orders(&orders);
        h.requests.clear();
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(59100.0),
            amount: None,
        }));
        let cancel = h.take("/trade/order?");
        assert_eq!(cancel.method, Method::Delete);
        let late = serde_json::json!({"e":"TRADE_UPDATE","E":h.now + 1.0,"o":{
            "i":8389765519993909000_u64,"s":"BTC-USDT","S":"SELL","o":"STOP_MARKET",
            "X":if filled && after_bind {"CANCELED"} else if filled {"PARTIALLY_FILLED"} else {"NEW"},
            "q":"0.1","z":if filled {"0.01"} else {"0"},
            "sp":"59000","p":"0","L":"59000","ps":"BOTH","wt":"MARK_PRICE","R":true,"cp":false,
            "li":"8389765519993909001"
        }}).to_string();
        if !after_bind {
            h.message(&late);
            assert_eq!(
                h.engine
                    .store()
                    .order(ORDER_ID)
                    .unwrap()
                    .parent_id
                    .as_deref(),
                Some("8389765519993909001")
            );
            assert_eq!(
                h.engine.store().order(ORDER_ID).unwrap().filled,
                if filled { 0.01 } else { 0.0 }
            );
        }
        let cancel_ack = serde_json::json!({"code":0,"data":{
            "orderId":ORDER_ID,"status":"CANCELED","executedQty":"0"
        }})
        .to_string();
        let replacement = if after_bind {
            h.engine.handle(
                h.now,
                Event::HttpResponse {
                    request: cancel.id,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: &cancel_ack,
                    },
                },
            );
            let (preparation, request) = h
                .engine
                .drain_actions()
                .find_map(|action| match action {
                    Action::ManagedHttp(action) => match *action {
                        HttpAction::Prepare {
                            preparation,
                            request,
                            ..
                        } if request.method == Method::Post
                            && request.url.contains("/trade/order") =>
                        {
                            Some((preparation, request))
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .expect("replacement prepared after accepted cancellation");
            h.engine.http_prepared(
                h.now,
                preparation,
                Prepared {
                    id: request.id.0,
                    expires_at: None,
                },
            );
            let (permit, bound) = h
                .engine
                .drain_actions()
                .find_map(|action| match action {
                    Action::ManagedHttp(action) => match *action {
                        HttpAction::Bind {
                            permit, request, ..
                        } => Some((permit, request)),
                        _ => None,
                    },
                    _ => None,
                })
                .expect("replacement bound before late linkage");
            h.message(&late);
            assert_eq!(
                h.engine.store().order(ORDER_ID).unwrap().filled,
                if filled { 0.01 } else { 0.0 }
            );
            let claim = h.engine.claim_http(h.now, permit);
            if filled {
                assert!(claim.is_err(), "new fill must still veto the replacement");
                h.collect();
                assert!(
                    !h.requests
                        .iter()
                        .any(|request| request.method == Method::Post
                            && request.url.contains("/trade/order"))
                );
                continue;
            }
            assert!(
                matches!(claim, Ok(Claim::Released(_))),
                "parent metadata alone cannot veto a captured replacement: {claim:?}"
            );
            bound
        } else {
            h.reply(cancel.id, 200, &cancel_ack);
            let replacement = h
                .requests
                .iter()
                .find(|request| {
                    request.method == Method::Post && request.url.contains("/trade/order")
                })
                .cloned();
            if filled {
                assert!(
                    replacement.is_none(),
                    "contradictory fill cannot authorize a replacement"
                );
                assert!(h.failures.iter().any(|(command, _)| *command == 89));
                continue;
            }
            replacement.unwrap_or_else(|| {
                panic!(
                    "parent metadata alone invalidated accepted cancellation: {:?}",
                    h.failures
                )
            })
        };
        let body: serde_json::Value =
            serde_json::from_str(replacement.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["stopPrice"], 59100.0);
        assert_eq!(body["reduceOnly"], true);
        assert_eq!(body["workingType"], "MARK_PRICE");
        h.reply(
            replacement.id,
            200,
            r#"{"code":0,"data":{"order":{"orderId":"9003","status":"NEW"}}}"#,
        );
        let error = &h
            .failures
            .iter()
            .find(|(command, _)| *command == 89)
            .expect("accepted replacement must retain its attachment warning")
            .1;
        assert!(error.message.starts_with("Order replaced."), "{error:?}");
        assert!(
            error
                .message
                .contains("because TP/SL was seen on the order during the change;"),
            "{error:?}"
        );
        assert!(
            error.message.contains("protection") && error.message.contains("TP/SL"),
            "{error:?}"
        );
        assert!(
            error
                .partial
                .as_ref()
                .is_some_and(|partial| partial.order_ids.iter().any(|id| id == "9003")),
            "{error:?}"
        );
        assert!(
            matches!(error.elements.as_ref().unwrap().0.as_slice(), [cancel, placed]
            if matches!(&cancel.result, ElementResult::Applied { effect: AppliedEffect::Cancel, target_order_id: Some(id), .. } if id == ORDER_ID)
            && matches!(&placed.result, ElementResult::Placed { order_ids } if order_ids == &["9003"])),
            "{error:?}"
        );
    }
}

#[test]
fn complete_source_parent_link_before_cancel_ack_preserves_replacement_but_not_fills() {
    complete_source_link_after_sent_cancel(false);
}

#[test]
fn complete_source_parent_link_after_replacement_bind_preserves_claim_but_not_fills() {
    complete_source_link_after_sent_cancel(true);
}

fn finish_protection_price_reads(h: &mut Harness) {
    for _ in 0..3 {
        if h.requests.iter().any(|r| r.url.contains("/tradingRules")) {
            h.respond("/tradingRules", 200, r#"{"code":0,"data":{"buyMinPrice":"0.5","buyMaxPrice":"1.5","sellMinPrice":"0.5","sellMaxPrice":"1.5"}}"#);
        } else if h
            .requests
            .iter()
            .any(|r| r.url.contains("/quote/premiumIndex"))
        {
            h.respond("/quote/premiumIndex", 200, r#"{"code":0,"data":{"symbol":"BTC-USDT","markPrice":"60001","indexPrice":"60002","lastFundingRate":"0.01","nextFundingTime":1700000000000}}"#);
        } else if h.requests.iter().any(|r| r.url.contains("/quote/ticker")) {
            h.respond("/quote/ticker", 200, r#"{"code":0,"data":{"symbol":"BTC-USDT","lastPrice":"60000","priceChangePercent":"1","volume":"12","quoteVolume":"720000"}}"#);
        } else {
            break;
        }
    }
}

#[test]
fn stream_parent_link_is_retained_and_refuses_child_replacement() {
    let mut h = Harness::ready_with_orders(r#"{"code":0,"data":{"orders":[]}}"#);
    h.message(r#"{"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"STOP_MARKET","S":"SELL","X":"NEW","q":"0.1","z":"0","sp":"59000","p":"0","ps":"BOTH","wt":"MARK_PRICE","R":true,"li":"8389765519993909001"}}"#);
    assert_eq!(
        h.engine
            .store()
            .order(ORDER_ID)
            .unwrap()
            .parent_id
            .as_deref(),
        Some("8389765519993909001")
    );
    h.message(r#"{"e":"TRADE_UPDATE","E":1002,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"STOP_MARKET","S":"SELL","X":"NEW","q":"0.1","z":"0","sp":"59000","p":"0","ps":"BOTH","wt":"MARK_PRICE"}}"#);
    assert!(h.engine.store().order(ORDER_ID).unwrap().reduce_only);
    assert_eq!(
        h.engine
            .store()
            .order(ORDER_ID)
            .unwrap()
            .parent_id
            .as_deref(),
        Some("8389765519993909001")
    );
    h.requests.clear();
    h.event(Event::Command(Command::AmendOrder {
        command: 89,
        id: ORDER_ID.into(),
        price: Some(58500.0),
        amount: None,
    }));
    assert!(h.requests.is_empty());
    assert!(
        h.failures
            .iter()
            .any(|(id, error)| *id == 89 && error.message.contains("linked"))
    );
}

#[test]
fn complete_stream_omission_keeps_rest_confirmed_absence_before_and_during_price_replace() {
    for before in [true, false] {
        let mut h = Harness::ready();
        h.requests.clear();
        let update = r#"{"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"NEW","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#;
        if before {
            h.message(update);
        }
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(58500.0),
            amount: None,
        }));
        finish_protection_price_reads(&mut h);
        let replacement = h.take("/trade/cancelReplace");
        if !before {
            h.message(update);
        }
        h.reply(replacement.id, 200, r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"replacement"}}"#);
        assert!(
            !h.failures.iter().any(|(command, _)| *command == 89),
            "before={before}: {:?}",
            h.failures
        );
    }
}

#[test]
fn ws_only_unknown_protection_refuses_price_but_native_quantity_amend_is_safe() {
    for price in [false, true] {
        let mut h = Harness::ready_with_orders(r#"{"code":0,"data":{"orders":[]}}"#);
        h.message(r#"{"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"NEW","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
        h.requests.clear();
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: price.then_some(58500.0),
            amount: (!price).then_some(0.3),
        }));
        if price {
            assert!(h.requests.is_empty());
            assert!(
                h.failures
                    .iter()
                    .any(|(id, error)| *id == 89 && error.message.contains("unconfirmed"))
            );
        } else {
            assert!(h.requests.iter().any(|r| r.url.contains("/trade/amend")));
        }
    }
}

#[test]
fn late_incomplete_link_evidence_during_price_preflight_prevents_replacement() {
    for linked in [false, true] {
        let mut h = Harness::ready();
        h.requests.clear();
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(58500.0),
            amount: None,
        }));
        assert!(h.requests.iter().any(|r| r.url.contains("/tradingRules")));
        if linked {
            h.message(r#"{"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","li":"8389765519993909001"}}"#);
        }
        finish_protection_price_reads(&mut h);
        assert_eq!(
            h.requests
                .iter()
                .any(|r| r.url.contains("/trade/cancelReplace")),
            !linked
        );
        if linked {
            assert!(
                h.failures
                    .iter()
                    .any(|(id, error)| *id == 89 && error.message.contains("protection"))
            );
        }
    }
}

#[test]
fn sparse_stream_retains_rest_reduce_only_and_close_position_flags() {
    let orders = OPEN.replace(
        "\"timeInForce\":\"GTC\"",
        "\"timeInForce\":\"GTC\",\"reduceOnly\":true,\"closePosition\":true",
    );
    let mut h = Harness::ready_with_orders(&orders);
    h.message(r#"{"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"NEW","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
    let row = h.engine.store().order(ORDER_ID).unwrap();
    assert!(row.reduce_only);
    assert_eq!(row.close, Some(true));
}

#[test]
fn late_unknown_or_linked_evidence_vetoes_a_bound_cancel_replace() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    for linked in [false, true] {
        let mut h = Harness::ready();
        h.requests.clear();
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(58500.0),
            amount: None,
        }));
        h.respond("/tradingRules", 200, r#"{"code":0,"data":{"buyMinPrice":"0.5","buyMaxPrice":"1.5","sellMinPrice":"0.5","sellMaxPrice":"1.5"}}"#);
        let premium = h.take("/quote/premiumIndex");
        h.engine.handle(h.now, Event::HttpResponse { request:premium.id, response:Response {status:200,headers:"",body:r#"{"code":0,"data":{"symbol":"BTC-USDT","markPrice":"60001","indexPrice":"60002","lastFundingRate":"0.01","nextFundingTime":1700000000000}}"#} });
        let (preparation, request) = h
            .engine
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } if request.url.contains("/trade/cancelReplace") => {
                        Some((preparation, request))
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("destructive replacement prepared");
        h.engine.http_prepared(
            h.now,
            preparation,
            Prepared {
                id: request.id.0,
                expires_at: None,
            },
        );
        let permit = h
            .engine
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    HttpAction::Bind { permit, .. } => Some(permit),
                    _ => None,
                },
                _ => None,
            })
            .expect("signed replacement bound");
        let mut row = serde_json::json!({"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000_u64,"s":"BTC-USDT","S":"BUY"}});
        if linked {
            row["o"]["li"] = "8389765519993909001".into();
        }
        h.message(&row.to_string());
        assert!(
            h.engine.claim_http(h.now, permit).is_err(),
            "linked={linked}"
        );
        h.collect();
        assert!(
            !h.requests
                .iter()
                .any(|r| r.url.contains("/trade/cancelReplace"))
        );
        assert!(h.failures.iter().any(
            |(id, error)| *id == 89 && error.outcome == Some(safe_cex_engine::Outcome::NotSent)
        ));
        assert!(h.engine.store().order(ORDER_ID).is_some());
    }
}

#[test]
fn late_protection_after_cancel_preserves_replacement_refusal_and_warns_about_attachments() {
    use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
    for linked in [false, true] {
        let orders = serde_json::json!({"code":0,"data":{"orders":[{
            "orderId":ORDER_ID,"symbol":"BTC-USDT","type":"STOP_MARKET","side":"SELL",
            "status":"NEW","origQty":"0.1","executedQty":"0","stopPrice":"59000",
            "positionSide":"BOTH","reduceOnly":true,"closePosition":false,"workingType":"MARK_PRICE"
        }]}})
        .to_string();
        let mut h = Harness::ready_with_orders(&orders);
        h.requests.clear();
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(59100.0),
            amount: None,
        }));
        let cancel = h.take("/trade/order?");
        assert_eq!(cancel.method, Method::Delete);
        let mut row = serde_json::json!({"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000_u64,"s":"BTC-USDT","S":"SELL","o":"STOP_MARKET","X":"NEW","z":"0","sp":"59000","ps":"BOTH","wt":"MARK_PRICE"}});
        if linked {
            row["o"]["i"] = 8389765519993909001_u64.into();
            row["o"]["li"] = ORDER_ID.into();
        }
        h.message(&row.to_string());
        h.reply(cancel.id,200,&serde_json::json!({"code":0,"data":{"orderId":ORDER_ID,"status":"CANCELED","executedQty":"0"}}).to_string());
        let replacement = h.take("/trade/order");
        assert_eq!(replacement.method, Method::Post);
        h.reply(
            replacement.id,
            200,
            r#"{"code":110411,"msg":"would immediately trigger"}"#,
        );
        let error = &h.failures.iter().find(|(id, _)| *id == 89).unwrap().1;
        assert_eq!(error.protection, None, "{error:?}");
        assert!(error.message.contains("Attached protection"), "{error:?}");
        assert!(
            error.message.contains("Check open orders and TP/SL"),
            "{error:?}"
        );
        let elements = error
            .elements
            .as_ref()
            .expect("issued cancellation and refused successor");
        assert!(
            matches!(&elements[0].result, ElementResult::Applied { effect:AppliedEffect::Cancel, target_order_id:Some(id), .. } if id==ORDER_ID)
        );
        assert!(matches!(&elements[1].result, ElementResult::NotSent { .. }));
    }
}

#[test]
fn rejected_financial_progress_cannot_let_an_older_rest_read_clear_unknown_protection() {
    for quantity in ["-1", "not-a-number"] {
        for fresh in [false, true] {
            let mut h = Harness::ready();
            h.poll_late(26000.0);
            let stale = h.take(ORDERS);
            let row = serde_json::json!({"e":"TRADE_UPDATE","E":26001,"o":{"i":8389765519993909000_u64,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","z":quantity,"p":"59000","ps":"BOTH","f":"GTC"}});
            h.message(&row.to_string());
            assert_eq!(h.engine.store().order(ORDER_ID).unwrap().filled, 0.0);
            h.reply(stale.id, 200, OPEN);
            if fresh {
                h.respond(ORDERS, 200, OPEN);
            }
            h.requests.clear();
            h.event(Event::Command(Command::AmendOrder {
                command: 89,
                id: ORDER_ID.into(),
                price: Some(58500.0),
                amount: None,
            }));
            finish_protection_price_reads(&mut h);
            assert_eq!(
                h.requests
                    .iter()
                    .any(|r| r.url.contains("/trade/cancelReplace")),
                fresh,
                "quantity={quantity} fresh={fresh}: {:?}",
                h.failures
            );
        }
    }
}

fn rejected_execution_price_protection(before_dispatch: bool, status: &str, filled: &str) {
    let mut h = Harness::ready();
    h.requests.clear();
    let kind = if status == "PARTIALLY_FILLED" {
        "MARKET"
    } else {
        "LIMIT"
    };
    let update = serde_json::json!({"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000_u64,"s":"BTC-USDT","o":kind,"S":"BUY","X":status,"q":"0.2","z":filled,"p":"0","ps":"BOTH","f":"GTC"}}).to_string();
    if before_dispatch {
        h.message(&update);
    }
    h.event(Event::Command(Command::AmendOrder {
        command: 89,
        id: ORDER_ID.into(),
        price: Some(58500.0),
        amount: None,
    }));
    finish_protection_price_reads(&mut h);
    if !before_dispatch {
        let replacement = h.take("/trade/cancelReplace");
        h.message(&update);
        h.reply(replacement.id, 200, r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"replacement"}}"#);
    }
    if before_dispatch {
        assert_eq!(h.engine.store().order(ORDER_ID).unwrap().filled, 0.0);
        assert!(
            !h.requests
                .iter()
                .any(|request| request.url.contains("/trade/cancelReplace"))
        );
    }
    let error = &h
        .failures
        .iter()
        .find(|(command, _)| *command == 89)
        .expect("rejected execution price must retain protection uncertainty")
        .1;
    if before_dispatch {
        assert!(
            error.message.contains("protection is unconfirmed"),
            "{error:?}"
        );
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    } else {
        assert!(error.message.starts_with("Order replaced."), "{error:?}");
        assert!(
            error.message.contains("protection") && error.message.contains("TP/SL"),
            "{error:?}"
        );
        assert!(
            error
                .partial
                .as_ref()
                .is_some_and(|partial| partial.order_ids.iter().any(|id| id == "replacement")),
            "{error:?}"
        );
    }
}

/// A fill without a price moves the order like any other: it is part-filled now, so an edit is refused.
#[test]
fn a_part_fill_holds_an_edit_back_whether_or_not_it_had_a_price() {
    for price in ["0", "58900"] {
        let mut h = Harness::ready();
        h.requests.clear();
        let update = serde_json::json!({"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000_u64,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"PARTIALLY_FILLED","q":"0.2","z":"0.1","p":"59000","ap":price,"ps":"BOTH","f":"GTC"}});
        h.message(&update.to_string());
        assert_eq!(h.engine.store().order(ORDER_ID).unwrap().filled, 0.1);
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(58500.0),
            amount: None,
        }));
        finish_protection_price_reads(&mut h);
        let sent = |r: &HttpRequest| r.url.contains("/trade/cancelReplace");
        assert!(!h.requests.iter().any(sent), "{price}");
        let (_, error) = h.failures.iter().find(|(id, _)| *id == 89).unwrap();
        assert!(
            error.message.contains("exactly reconciled unfilled order"),
            "{price}: {}",
            error.message
        );
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    }
}

#[test]
fn rejected_execution_price_preserves_protection_warning_after_dispatch() {
    rejected_execution_price_protection(false, "PARTIALLY_FILLED", "0.1");
}

#[test]
fn review_zero_price_limit_update_fences_before_and_after_dispatch() {
    for before in [true, false] {
        rejected_execution_price_protection(before, "NEW", "0");
    }
}

#[test]
fn a_sent_cancel_with_late_protection_keeps_its_captured_stop_replacement() {
    use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
    for linked in [true, false] {
        let orders = serde_json::json!({"code":0,"data":{"orders":[{
            "orderId":ORDER_ID,"symbol":"BTC-USDT","type":"STOP_MARKET","side":"SELL",
            "status":"NEW","origQty":"0.1","executedQty":"0","stopPrice":"59000",
            "positionSide":"BOTH","reduceOnly":true,"closePosition":false,"workingType":"MARK_PRICE"
        }]}})
        .to_string();
        let mut h = Harness::ready_with_orders(&orders);
        h.requests.clear();
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(59100.0),
            amount: None,
        }));
        let cancel = h.take("/trade/order?");
        assert_eq!(cancel.method, Method::Delete);
        let mut row = serde_json::json!({"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909000_u64,"s":"BTC-USDT","S":"SELL","o":"STOP_MARKET","X":"NEW","z":"0","sp":"59000","ps":"BOTH","wt":"MARK_PRICE"}});
        if linked {
            row["o"]["i"] = 8389765519993909001_u64.into();
            row["o"]["li"] = ORDER_ID.into();
        }
        h.message(&row.to_string());
        h.reply(
            cancel.id,
            200,
            &serde_json::json!({"code":0,"data":{
                "orderId":ORDER_ID,"status":"CANCELED","executedQty":"0"
            }})
            .to_string(),
        );
        let replacement = h
            .requests
            .iter()
            .find(|request| request.method == Method::Post && request.url.contains("/trade/order"))
            .cloned()
            .unwrap_or_else(|| {
                panic!(
                    "linked={linked}: sent cancel lost its replacement: {:?}",
                    h.failures
                )
            });
        let body: serde_json::Value =
            serde_json::from_str(replacement.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["stopPrice"], 59100.0);
        assert_eq!(body["reduceOnly"], true);
        assert_eq!(body["workingType"], "MARK_PRICE");
        h.reply(
            replacement.id,
            200,
            r#"{"code":0,"data":{"order":{"orderId":"9002","status":"NEW"}}}"#,
        );
        let error = &h
            .failures
            .iter()
            .find(|(command, _)| *command == 89)
            .expect("accepted replacement must warn about unconfirmed native protection")
            .1;
        assert!(error.message.starts_with("Order replaced."), "{error:?}");
        assert!(
            error.message.contains("protection") && error.message.contains("TP/SL"),
            "{error:?}"
        );
        assert_eq!(error.protection, None);
        assert!(
            error
                .partial
                .as_ref()
                .is_some_and(|partial| partial.order_ids.iter().any(|id| id == "9002")),
            "{error:?}"
        );
        let rows = &error
            .elements
            .as_ref()
            .expect("known cancellation and placement")
            .0;
        assert!(
            matches!(rows.as_slice(), [cancel, placed]
            if matches!(&cancel.result, ElementResult::Applied { effect: AppliedEffect::Cancel, target_order_id: Some(id), .. } if id == ORDER_ID)
            && matches!(&placed.result, ElementResult::Placed { order_ids } if order_ids == &["9002"])),
            "{error:?}"
        );
    }
}

#[test]
fn terminal_stream_orders_retire_unknown_protection_without_erasing_open_or_linked_fences() {
    use safe_cex_engine::Venue;
    let mut h = Harness::ready();
    h.message(r#"{"e":"TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"NEW","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
    let before = h.engine.venue().export_venue_state().unwrap();
    for id in 7000..7100 {
        h.message(
            &serde_json::json!({"e":"TRADE_UPDATE","o":{
                "i":id,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"CANCELED",
                "q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"
            }})
            .to_string(),
        );
    }
    assert_eq!(
        h.engine.venue().export_venue_state().unwrap(),
        before,
        "terminal-only IDs must not accumulate while the open unknown source stays fenced"
    );
    h.message(r#"{"e":"TRADE_UPDATE","o":{"i":7100,"li":"retired-linked-parent","s":"BTC-USDT","o":"STOP_MARKET","S":"SELL","X":"CANCELED","q":"0.2","z":"0","sp":"58000","ps":"BOTH"}}"#);
    let state = h.engine.venue().export_venue_state().unwrap();
    // The closed leg has no edit left to fence; the entry it named keeps its fence.
    for (id, fenced) in [
        (ORDER_ID, true),
        ("7100", false),
        ("retired-linked-parent", true),
    ] {
        assert_eq!(
            state.windows(id.len()).any(|bytes| bytes == id.as_bytes()),
            fenced,
            "{id}"
        );
    }
}

#[test]
fn terminal_unknown_protection_survives_an_active_amend_then_retires_after_settlement() {
    use safe_cex_engine::Venue;
    let mut h = Harness::ready();
    h.requests.clear();
    h.event(Event::Command(Command::AmendOrder {
        command: 89,
        id: ORDER_ID.into(),
        price: Some(58500.0),
        amount: None,
    }));
    finish_protection_price_reads(&mut h);
    let replacement = h.take("/trade/cancelReplace");
    h.message(r#"{"e":"TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"CANCELED","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
    assert!(
        h.engine
            .venue()
            .export_venue_state()
            .unwrap()
            .windows(ORDER_ID.len())
            .any(|bytes| bytes == ORDER_ID.as_bytes()),
        "active source must stay fenced"
    );
    h.reply(replacement.id, 200, r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"replacement"}}"#);
    let error = &h.failures.iter().find(|(id, _)| *id == 89).unwrap().1;
    assert!(
        error.message.starts_with("Order replaced.") && error.message.contains("TP/SL"),
        "{error:?}"
    );
    assert!(
        !h.engine
            .venue()
            .export_venue_state()
            .unwrap()
            .windows(ORDER_ID.len())
            .any(|bytes| bytes == ORDER_ID.as_bytes()),
        "settled terminal source must retire its unknown fence"
    );
}

/// FG0/FFZ: the stream drops the cancelled order's row before the reply. The order carried no
/// TP/SL when the move was sent, so the message says what became of it and nothing about TP/SL.
#[test]
fn a_replacement_bingx_declined_says_the_order_is_gone_when_the_stream_dropped_it_first() {
    const LIMIT: &str = "The number of your pending orders has reached the upper limit";
    for (reply, expected, reason) in [
        (
            serde_json::json!({"code":0,"data":{"cancelResult":"true","replaceResult":"false","replaceMsg":LIMIT}}),
            "Your BTCUSDT order was cancelled and its replacement was declined: The number of your pending orders has reached the upper limit",
            Some(LIMIT),
        ),
        (
            serde_json::json!({"code":0,"data":{"cancelResult":"true"}}),
            "Your BTCUSDT order was cancelled, but its replacement wasn’t confirmed. Check your open orders before trying again.",
            None,
        ),
        (
            serde_json::json!({"code":101419,"msg":LIMIT}),
            "Your BTCUSDT order may have been cancelled without a replacement. Check your open orders before trying again.",
            Some(LIMIT),
        ),
    ] {
        let mut h = Harness::ready();
        h.requests.clear();
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(58500.0),
            amount: None,
        }));
        finish_protection_price_reads(&mut h);
        let replacement = h.take("/trade/cancelReplace");
        h.message(r#"{"e":"TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"CANCELED","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
        h.reply(replacement.id, 200, &reply.to_string());
        let error = &h.failures.iter().find(|(id, _)| *id == 89).unwrap().1;
        assert_eq!(error.message, expected, "{reply}");
        // Declined: the cancel took effect, so the whole command is neither Rejected nor Unknown.
        let declined = expected.contains("declined");
        let unknown = (!declined).then_some(safe_cex_engine::Outcome::Unknown);
        assert_eq!(error.outcome, unknown, "{reply}");
        assert_eq!(error.venue_message.as_deref(), reason, "{reply}: {error:?}");
        assert!(
            !h.requests.iter().any(|r| r.method == Method::Post),
            "{reply}: no resend and no put-back"
        );
    }
}

/// TP/SL seen on the order during the move is still named, beside what BingX said of the order.
#[test]
fn a_declined_replacement_still_names_protection_seen_during_the_move() {
    for (result, expected) in [
        (
            "FAILED",
            "Your BTCUSDT order was cancelled and its replacement was declined. ",
        ),
        (
            "",
            "Your BTCUSDT order was cancelled, but its replacement wasn’t confirmed. ",
        ),
    ] {
        let mut h = Harness::ready();
        h.requests.clear();
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(58500.0),
            amount: None,
        }));
        finish_protection_price_reads(&mut h);
        let replacement = h.take("/trade/cancelReplace");
        h.message(&serde_json::json!({"e":"TRADE_UPDATE","E":1001,"o":{"i":8389765519993909001_u64,"li":ORDER_ID,"s":"BTC-USDT","S":"SELL","o":"STOP_MARKET","X":"NEW","z":"0","sp":"50000","ps":"BOTH","wt":"MARK_PRICE"}}).to_string());
        h.reply(replacement.id, 200, &serde_json::json!({"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":result}}).to_string());
        let error = &h.failures.iter().find(|(id, _)| *id == 89).unwrap().1;
        assert_eq!(
            error.message,
            format!(
                "{expected}Attached protection could not be confirmed. Check open orders and TP/SL before placing another order."
            )
        );
    }
}

/// The reason is a diagnostic: an odd one never changes what an accepted reply proves.
#[test]
fn an_unreadable_replacement_reason_does_not_unprove_an_accepted_replacement() {
    for reason in [
        serde_json::json!(null),
        serde_json::json!(7),
        serde_json::json!({"text":"x"}),
    ] {
        let mut h = Harness::ready();
        h.requests.clear();
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(58500.0),
            amount: None,
        }));
        finish_protection_price_reads(&mut h);
        let replacement = h.take("/trade/cancelReplace");
        let reply = serde_json::json!({"code":0,"data":{
            "cancelResult":"true","cancelMsg":reason,"replaceResult":"true","replaceMsg":reason,
            "newOrderId":"replacement"
        }});
        h.reply(replacement.id, 200, &reply.to_string());
        assert!(
            !h.failures.iter().any(|(id, _)| *id == 89),
            "{reply}: {:?}",
            h.failures
        );
    }
}

#[test]
fn sparse_terminal_and_suppressed_open_replays_do_not_recreate_unknown_fences() {
    use safe_cex_engine::Venue;
    for replay in [false, true] {
        let mut h = Harness::ready();
        let before = h.engine.venue().export_venue_state().unwrap();
        for id in 7200..7300 {
            let mut row = serde_json::json!({"e":"TRADE_UPDATE","o":{
                "i":id,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"CANCELED",
                "q":"0.2","z":"0","p":"59000","f":"GTC"
            }});
            if replay {
                row["o"]["ps"] = "BOTH".into();
            }
            h.message(&row.to_string());
            if replay {
                row["o"]["X"] = "NEW".into();
                h.message(&row.to_string());
            }
        }
        let after = h.engine.venue().export_venue_state().unwrap();
        assert_eq!(
            after.len(),
            before.len(),
            "replay={replay}: retired unknown IDs accumulated"
        );
        assert_eq!(after, before, "replay={replay}");
    }
}

#[test]
fn frame_fed_terminal_source_retirement_preserves_active_replacement_protection_warning() {
    use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
    for prior_unknown in [false, true] {
        for sparse in [false, true] {
            for lost_reply in [false, true] {
                let mut source = Harness::ready();
                let mut page = Harness::unstarted_with_mode(|provider| provider, true);
                page.respond("/quote/contracts", 200, MARKETS);
                let frame = source.engine.snapshot_frame(source.now).to_vec();
                page.engine.apply_frame(page.now, &frame, true).unwrap();
                page.collect();
                page.requests.clear();
                page.event(Event::Command(Command::AmendOrder {
                    command: 89,
                    id: ORDER_ID.into(),
                    price: Some(58500.0),
                    amount: None,
                }));
                assert!(
                    page.failures.is_empty(),
                    "page amend setup: {:?} {:?}",
                    page.failures,
                    page.command_errors
                );
                finish_protection_price_reads(&mut page);
                let replacement = page.take("/trade/cancelReplace");
                let mut row = serde_json::json!({"e":"TRADE_UPDATE","o":{
                    "i":8389765519993909000_u64,"s":"BTC-USDT","o":"LIMIT","S":"BUY",
                    "X":"NEW","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"
                }});
                if prior_unknown {
                    // Without its size the open row cannot rule TP/SL out.
                    let mut unsized_row = row.clone();
                    unsized_row["o"].as_object_mut().unwrap().remove("q");
                    source.message(&unsized_row.to_string());
                    let frame = source.engine.snapshot_frame(source.now).to_vec();
                    page.engine.apply_frame(page.now, &frame, true).unwrap();
                    page.collect();
                }
                row["o"]["X"] = "CANCELED".into();
                if sparse {
                    row["o"].as_object_mut().unwrap().remove("ps");
                }
                source.message(&row.to_string());
                let frame = source.engine.snapshot_frame(source.now).to_vec();
                page.engine.apply_frame(page.now, &frame, true).unwrap();
                page.collect();
                if lost_reply {
                    page.event(Event::HttpFailed {
                        request: replacement.id,
                        error: "reply lost",
                    });
                } else {
                    page.reply(replacement.id, 200, r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"replacement"}}"#);
                    // The bare omission is re-read once (TEAL-510); a TP/SL on the
                    // original keeps the warning.
                    if !prior_unknown {
                        let read = page.take("/trade/order?");
                        page.reply(read.id, 200, &query_row(r#""takeProfit":{"type":"TAKE_PROFIT_MARKET","quantity":0.2,"stopPrice":61000,"price":0,"workingType":"MARK_PRICE"}"#));
                        // TP/SL there earns the new order one read (TEAL-1261).
                        let moved = page.take("orderId=replacement");
                        page.reply(moved.id, 500, "{}");
                    }
                }
                let error = &page.failures.iter().find(|(id, _)| *id == 89)
                    .unwrap_or_else(|| panic!("warning lost: prior_unknown={prior_unknown} sparse={sparse} lost_reply={lost_reply}: {:?}", page.done)).1;
                // A row that only left, with no replacement known, says nothing about TP/SL.
                assert_eq!(
                    error.message.contains("TP/SL"),
                    prior_unknown || !lost_reply,
                    "prior_unknown={prior_unknown} sparse={sparse} lost_reply={lost_reply}: {}",
                    error.message
                );
                assert!(error.message.to_lowercase().contains("check"), "{error:?}");
                let rows = &error.elements.as_ref().unwrap().0;
                if lost_reply {
                    // Both wordings are ones the web app keeps on screen.
                    assert!(
                        if prior_unknown {
                            error.message.contains("may still be open")
                        } else {
                            error.message == safe_cex_engine::error::UNCONFIRMED_ORDER
                        },
                        "{}",
                        error.message
                    );
                    assert!(
                        rows.iter()
                            .all(|row| matches!(row.result, ElementResult::Unknown { .. }))
                    );
                } else {
                    assert!(error.message.starts_with("Order replaced."), "{error:?}");
                    assert!(matches!(rows.as_slice(), [cancel, placed]
                        if matches!(&cancel.result, ElementResult::Applied { effect: AppliedEffect::Cancel, target_order_id: Some(id), .. } if id == ORDER_ID)
                        && matches!(&placed.result, ElementResult::Placed { order_ids } if order_ids == &["replacement"])));
                }
            }
        }
    }
}

/// A BingX Query Order reply for the replaced order, with `extra` fields.
fn query_row(extra: &str) -> String {
    format!(
        r#"{{"code":0,"data":{{"order":{{"orderId":8389765519993909000,"symbol":"BTC-USDT","type":"LIMIT","side":"BUY","status":"CANCELLED","origQty":"0.2","executedQty":"0","price":"59000","positionSide":"BOTH","timeInForce":"GTC","clientOrderId":"client"{}{extra}}}}}}}"#,
        if extra.is_empty() { "" } else { "," }
    )
}

/// TEAL-510: a page-engine replace whose source row the stream only omitted is
/// settled by one read of the original order. Only a clean row clears the warning.
#[test]
fn frame_fed_omitted_source_reread_settles_replacement_warning() {
    enum Read {
        Clean(&'static str),
        Linked(&'static str),
        Other(u16, &'static str),
        Lost,
        Late,
    }
    let zero = r#""takeProfit":{"type":"","quantity":0,"stopPrice":0,"price":0,"workingType":""},"stopLoss":{"type":"","quantity":0,"stopPrice":0,"price":0,"workingType":""}"#;
    for read in [
        Read::Clean(""),
        Read::Clean(zero),
        Read::Linked(
            r#""stopLoss":{"type":"STOP_MARKET","quantity":0.2,"stopPrice":57000,"price":0,"workingType":"MARK_PRICE"}"#,
        ),
        Read::Linked(r#""parentOrderId":"8389765519993909001""#),
        Read::Other(200, r#"{"code":80016,"msg":"order not exist"}"#),
        Read::Other(
            200,
            r#"{"code":0,"data":{"order":{"orderId":1,"symbol":"BTC-USDT"}}}"#,
        ),
        Read::Other(500, "{}"),
        Read::Other(503, "{}"),
        Read::Other(429, "{}"),
        Read::Other(404, "{}"),
        Read::Lost,
        Read::Late,
    ] {
        let mut source = Harness::ready();
        let mut page = Harness::unstarted_with_mode(|provider| provider, true);
        page.respond("/quote/contracts", 200, MARKETS);
        let frame = source.engine.snapshot_frame(source.now).to_vec();
        page.engine.apply_frame(page.now, &frame, true).unwrap();
        page.collect();
        page.requests.clear();
        page.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(58500.0),
            amount: None,
        }));
        finish_protection_price_reads(&mut page);
        let replacement = page.take("/trade/cancelReplace");
        source.message(r#"{"e":"TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"CANCELED","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
        let frame = source.engine.snapshot_frame(source.now).to_vec();
        page.engine.apply_frame(page.now, &frame, true).unwrap();
        page.collect();
        page.reply(replacement.id, 200, r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"replacement"}}"#);
        assert!(
            page.failures.is_empty() && page.done.is_empty(),
            "settled before its read"
        );
        let request = page.take("/trade/order?");
        assert!(
            request.url.contains("orderId=8389765519993909000")
                && request.url.contains("signature="),
            "{}",
            request.url
        );
        match read {
            Read::Clean(extra) | Read::Linked(extra) => {
                page.reply(request.id, 200, &query_row(extra));
                // Only TP/SL, not a bare parent link, earns the new order a read (TEAL-1261).
                if extra.contains("STOP_MARKET") {
                    let moved = page.take("orderId=replacement");
                    page.reply(moved.id, 500, "{}");
                }
            }
            Read::Other(status, body) => page.reply(request.id, status, body),
            Read::Lost => page.event(Event::HttpFailed {
                request: request.id,
                error: "reply lost",
            }),
            Read::Late => {
                let due = page.now + 5_000.0;
                page.fire_at(due);
            }
        }
        if let Read::Clean(_) = read {
            assert!(page.failures.is_empty(), "{:?}", page.failures);
            assert!(
                page.done
                    .iter()
                    .any(|(id, result)| *id == 89 && result.as_deref() == Ok(r#"["replacement"]"#)),
                "{:?}",
                page.done
            );
        } else {
            let error = &page
                .failures
                .iter()
                .find(|(id, _)| *id == 89)
                .unwrap_or_else(|| panic!("warning lost: {:?}", page.done))
                .1;
            assert!(
                error.message.starts_with("Order replaced.") && error.message.contains("TP/SL"),
                "{error:?}"
            );
            let cause = match read {
                Read::Linked(_) => "the BingX re-read did not show the order free of TP/SL",
                Read::Other(429, _) => "BingX asked the re-read to slow down",
                Read::Other(500 | 503, _) => "BingX failed the re-read on its side",
                Read::Other(404, _) => "BingX rejected the re-read",
                Read::Other(_, body) if body.contains("80016") => {
                    "BingX refused the re-read with code 80016"
                }
                Read::Other(..) => "the BingX re-read did not show the order free of TP/SL",
                Read::Lost => "the BingX re-read failed",
                Read::Late => "the BingX re-read did not answer in time",
                Read::Clean(_) => unreachable!(),
            };
            // F94: the warning names its cause before its action.
            assert!(
                error
                    .message
                    .ends_with(&format!(" because {cause}; check TP/SL.")),
                "{error:?}"
            );
        }
        assert!(
            page.requests.is_empty(),
            "{:?}",
            page.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
        );
    }
}

const NO_LEG: &str = r#"{"type":"","quantity":0,"stopPrice":0,"price":0,"workingType":""}"#;
const STOP_LEG: &str = r#"{"type":"STOP_MARKET","quantity":0.2,"stopPrice":57000,"price":0,"workingType":"MARK_PRICE"}"#;
const TAKE_LEG: &str = r#"{"type":"TAKE_PROFIT_MARKET","quantity":0.2,"stopPrice":61000,"price":0,"workingType":"MARK_PRICE"}"#;
const GONE: &str =
    "Order replaced. This order no longer has its TP/SL; add them again if you still want them.";
const SEEN: &str = "Order replaced. Attached protection could not be confirmed because TP/SL was seen on the order during the change; check TP/SL.";

/// The moved order's own Query Order reply, as BingX documents its empty TP/SL fields.
fn moved_row(id: u64, extra: &str) -> String {
    format!(
        r#"{{"code":0,"data":{{"order":{{"orderId":{id},"symbol":"BTC-USDT","type":"LIMIT","side":"BUY","status":"NEW","origQty":"0.2","executedQty":"0","price":"58500","positionSide":"BOTH","timeInForce":"GTC"{}{extra}}}}}}}"#,
        if extra.is_empty() { "" } else { "," }
    )
}
fn legs(stop: &str, take: &str) -> String {
    format!(r#""stopLoss":{stop},"takeProfit":{take}"#)
}
/// Settles command 89: its warning, or `None` when it succeeded with the new order's ID.
fn moved_warning(h: &Harness) -> Option<String> {
    if let Some((_, error)) = h.failures.iter().find(|(id, _)| *id == 89) {
        // Both steps are settled facts; only their TP/SL is in doubt.
        assert_eq!((error.outcome, error.protection), (None, None));
        assert!(
            error
                .partial
                .as_ref()
                .is_some_and(|partial| partial.order_ids == ["7102"]),
            "{error:?}"
        );
        return Some(error.message.clone());
    }
    assert!(
        h.done
            .iter()
            .any(|(id, result)| *id == 89 && result.as_deref() == Ok(r#"["7102"]"#)),
        "unsettled: {:?}",
        h.done
    );
    None
}

/// TEAL-1261: TP/SL seen on the old order after the move was sent. The new order is read once.
#[test]
fn a_replacement_checks_the_new_order_when_tp_sl_were_seen_on_the_old_one() {
    enum Read {
        Reply(u16, String),
        Lost,
        Late,
        /// TP/SL naming the new order arrives while its row says it has none.
        Contradicted,
        /// The old order's TP/SL order is still open.
        StillOpen,
        /// The entry was placed here with separate TP/SL orders.
        OwnBracket,
    }
    const ONLY_STOP: &str = "Order replaced. Attached protection could not be confirmed because BingX shows only a stop loss on the new order; check TP/SL.";
    const ONLY_TAKE: &str = "Order replaced. Attached protection could not be confirmed because BingX shows only a take profit on the new order; check TP/SL.";
    let ok = |extra: &str| Read::Reply(200, moved_row(7102, extra));
    for (case, read, expected) in [
        ("both", ok(&legs(STOP_LEG, TAKE_LEG)), None),
        ("gone", ok(&legs(NO_LEG, NO_LEG)), Some(GONE)),
        ("stop only", ok(&legs(STOP_LEG, NO_LEG)), Some(ONLY_STOP)),
        ("take only", ok(&legs(NO_LEG, TAKE_LEG)), Some(ONLY_TAKE)),
        ("fields missing", ok(""), Some(SEEN)),
        (
            "one field missing",
            ok(&format!(r#""stopLoss":{NO_LEG}"#)),
            Some(SEEN),
        ),
        (
            "fields blank",
            ok(r#""stopLoss":"","takeProfit":"""#),
            Some(SEEN),
        ),
        (
            "another order",
            Read::Reply(200, moved_row(7103, &legs(NO_LEG, NO_LEG))),
            Some(SEEN),
        ),
        (
            "not found",
            Read::Reply(200, r#"{"code":109421,"msg":"order not exist"}"#.into()),
            Some(SEEN),
        ),
        ("rate limit", Read::Reply(429, "{}".into()), Some(SEEN)),
        ("server", Read::Reply(503, "{}".into()), Some(SEEN)),
        ("lost", Read::Lost, Some(SEEN)),
        ("late", Read::Late, Some(SEEN)),
        ("contradicted", Read::Contradicted, Some(SEEN)),
        ("still open", Read::StillOpen, Some(SEEN)),
        ("own bracket", Read::OwnBracket, Some(SEEN)),
    ] {
        let mut h = if matches!(read, Read::OwnBracket) {
            let link = format!("tslk{}eb", "0a".repeat(16));
            let orders = OPEN.replace("\"client\"", &format!("\"{link}\""));
            assert!(orders.contains(&link));
            Harness::ready_with_orders(&orders)
        } else {
            Harness::ready()
        };
        h.requests.clear();
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(58500.0),
            amount: None,
        }));
        finish_protection_price_reads(&mut h);
        let replacement = h.take("/trade/cancelReplace");
        let state = if matches!(read, Read::StillOpen) {
            "NEW"
        } else {
            "CANCELED"
        };
        h.message(&r#"{"e":"TRADE_UPDATE","E":1001,"o":{"i":7101,"li":"8389765519993909000","s":"BTC-USDT","o":"STOP_MARKET","S":"SELL","X":"CANCELED","q":"0.2","z":"0","sp":"58000","ps":"BOTH"}}"#.replace("CANCELED", state));
        h.reply(replacement.id, 200, r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"7102"}}"#);
        assert!(
            h.failures.is_empty() && h.done.iter().all(|(id, _)| *id != 89),
            "{case}: settled before its read"
        );
        let request = h.take("/trade/order?");
        assert_eq!(request.method, Method::Get);
        assert!(
            request.url.contains("orderId=7102") && request.url.contains("signature="),
            "{case}: {}",
            request.url
        );
        match read {
            Read::Reply(status, body) => h.reply(request.id, status, &body),
            Read::Lost => h.event(Event::HttpFailed {
                request: request.id,
                error: "reply lost",
            }),
            Read::Late => {
                let due = h.now + 5_000.0;
                h.fire_at(due);
            }
            Read::StillOpen | Read::OwnBracket => {
                h.reply(request.id, 200, &moved_row(7102, &legs(NO_LEG, NO_LEG)));
            }
            Read::Contradicted => {
                h.message(r#"{"e":"TRADE_UPDATE","E":1002,"o":{"i":7104,"li":"7102","s":"BTC-USDT","o":"STOP_MARKET","S":"SELL","X":"NEW","q":"0.2","z":"0","sp":"57000","ps":"BOTH"}}"#);
                h.reply(request.id, 200, &moved_row(7102, &legs(NO_LEG, NO_LEG)));
            }
        }
        assert_eq!(moved_warning(&h).as_deref(), expected, "{case}");
        assert!(
            !h.requests
                .iter()
                .any(|r| r.method != Method::Get || r.url.contains("orderId=")),
            "{case}: one read, no write"
        );
    }
}

/// A TP/SL order whose cancel is unanswered may outlive it, so the move cannot call it gone.
#[test]
fn a_replacement_does_not_call_tp_sl_gone_while_their_cancel_is_unanswered() {
    let mut h = Harness::ready();
    h.requests.clear();
    h.event(Event::Command(Command::AmendOrder {
        command: 89,
        id: ORDER_ID.into(),
        price: Some(58500.0),
        amount: None,
    }));
    finish_protection_price_reads(&mut h);
    let replacement = h.take("/trade/cancelReplace");
    h.message(r#"{"e":"TRADE_UPDATE","E":1001,"o":{"i":7101,"li":"8389765519993909000","s":"BTC-USDT","o":"STOP_MARKET","S":"SELL","X":"NEW","q":"0.2","z":"0","sp":"58000","ps":"BOTH"}}"#);
    // The host's mark for a cancel, which the engine sends only once the move has settled.
    assert!(
        h.engine
            .store_mut()
            .set_order_status("7101", OrderStatus::Canceling)
    );
    h.reply(replacement.id, 200, r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"7102"}}"#);
    let moved = h.take("orderId=7102");
    h.reply(moved.id, 200, &moved_row(7102, &legs(NO_LEG, NO_LEG)));
    let warning = moved_warning(&h);
    h.event(Event::Command(Command::CancelOrders {
        command: 90,
        ids: vec!["7101".into()],
    }));
    let cancel = h.take("orderId=7101");
    assert_eq!(cancel.method, Method::Delete);
    h.reply(
        cancel.id,
        200,
        r#"{"code":101400,"msg":"not allowed","data":{}}"#,
    );
    assert!(h.failures.iter().any(|(id, _)| *id == 90));
    let stop = h.engine.store().order("7101").expect("the stop is live");
    assert!(!matches!(
        stop.status,
        OrderStatus::Closed | OrderStatus::Canceled
    ));
    assert_eq!(warning.as_deref(), Some(SEEN));
}

/// The page only sees the old row vanish; its re-read shows TP/SL, so the new order is read too.
#[test]
fn a_reread_that_shows_tp_sl_on_the_old_order_checks_the_new_one() {
    for (row, expected) in [
        (legs(NO_LEG, NO_LEG), Some(GONE)),
        (legs(STOP_LEG, TAKE_LEG), None),
    ] {
        let mut source = Harness::ready();
        let mut page = Harness::unstarted_with_mode(|provider| provider, true);
        page.respond("/quote/contracts", 200, MARKETS);
        let frame = source.engine.snapshot_frame(source.now).to_vec();
        page.engine.apply_frame(page.now, &frame, true).unwrap();
        page.collect();
        page.requests.clear();
        page.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(58500.0),
            amount: None,
        }));
        finish_protection_price_reads(&mut page);
        let replacement = page.take("/trade/cancelReplace");
        source.message(r#"{"e":"TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"CANCELED","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
        let frame = source.engine.snapshot_frame(source.now).to_vec();
        page.engine.apply_frame(page.now, &frame, true).unwrap();
        page.collect();
        page.reply(replacement.id, 200, r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"7102"}}"#);
        let old = page.take("/trade/order?");
        assert!(old.url.contains("orderId=8389765519993909000"));
        page.reply(old.id, 200, &query_row(&legs(STOP_LEG, NO_LEG)));
        let moved = page.take("/trade/order?");
        assert!(moved.url.contains("orderId=7102"), "{}", moved.url);
        page.reply(moved.id, 200, &moved_row(7102, &row));
        assert_eq!(moved_warning(&page).as_deref(), expected);
        assert!(page.requests.is_empty());
    }
}

/// TEALSTREET-NEXT-F8G: closing limits and stops move by cancel then place, not
/// `cancelReplace`; their bare source omission earns the same one read (TEAL-510).
#[test]
fn frame_fed_cancel_then_place_omitted_source_reread_settles_replacement_warning() {
    let closing = r#""type":"LIMIT","side":"SELL","origQty":"0.1","executedQty":"0","price":"61000","positionSide":"BOTH","timeInForce":"GTC","clientOrderId":"client","reduceOnly":true"#;
    let stop = r#""type":"STOP_MARKET","side":"SELL","origQty":"0.1","executedQty":"0","price":"0","stopPrice":"59000","positionSide":"BOTH","workingType":"MARK_PRICE","reduceOnly":true"#;
    // TEALSTREET-NEXT-F94: BingX sends `positionID` and `stopGuaranteed` on every
    // stop row, and the re-read row is CANCELLED, sized or full-position (quantity 0).
    let live_stop = r#""type":"STOP_MARKET","side":"SELL","origQty":"0.1","executedQty":"0","price":"0","stopPrice":"59000","positionSide":"BOTH","workingType":"MARK_PRICE","reduceOnly":true,"positionID":0,"stopGuaranteed":"false","takeProfit":{"type":"","quantity":0,"stopPrice":0,"price":0,"workingType":""},"stopLoss":{"type":"","quantity":0,"stopPrice":0,"price":0,"workingType":""}"#;
    let full_stop = r#""type":"STOP_MARKET","side":"SELL","origQty":"0","executedQty":"0","price":"0","stopPrice":"59000","positionSide":"BOTH","workingType":"MARK_PRICE","closePosition":true,"reduceOnly":false,"positionID":0,"stopGuaranteed":"false","takeProfit":{"type":"","quantity":0,"stopPrice":0,"price":0,"workingType":""},"stopLoss":{"type":"","quantity":0,"stopPrice":0,"price":0,"workingType":""}"#;
    let linked = r#""stopLoss":{"type":"STOP_MARKET","quantity":0.1,"stopPrice":57000,"price":0,"workingType":"MARK_PRICE"}"#;
    let stop_stream = r#""o":"STOP_MARKET","p":"0","sp":"59000","wt":"MARK_PRICE""#;
    for (fields, stream, price) in [
        (closing, r#""o":"LIMIT","p":"61000","f":"GTC""#, 61500.0),
        (stop, stop_stream, 58500.0),
        (live_stop, stop_stream, 58500.0),
        (
            full_stop,
            r#""o":"STOP_MARKET","p":"0","sp":"59000","wt":"MARK_PRICE","cp":true"#,
            58500.0,
        ),
    ] {
        let row = |status: &str, extra: &str| {
            format!(
                r#"{{"orderId":8389765519993909000,"symbol":"BTC-USDT","status":"{status}",{fields}{}{extra}}}"#,
                if extra.is_empty() { "" } else { "," }
            )
        };
        let query = |extra: &str| {
            format!(
                r#"{{"code":0,"data":{{"order":{}}}}}"#,
                row("CANCELLED", extra)
            )
        };
        for protected in [false, true] {
            let mut source = Harness::ready_with_orders(&format!(
                r#"{{"code":0,"data":{{"orders":[{}]}}}}"#,
                row("NEW", "")
            ));
            let mut page = Harness::unstarted_with_mode(|provider| provider, true);
            page.respond("/quote/contracts", 200, MARKETS);
            let frame = source.engine.snapshot_frame(source.now).to_vec();
            page.engine.apply_frame(page.now, &frame, true).unwrap();
            page.collect();
            page.requests.clear();
            page.event(Event::Command(Command::AmendOrder {
                command: 89,
                id: ORDER_ID.into(),
                price: Some(price),
                amount: None,
            }));
            if fields != closing {
                page.respond("/quote/premiumIndex", 200, PREMIUM);
            }
            finish_protection_price_reads(&mut page);
            assert!(
                page.failures.is_empty(),
                "{:?}",
                page.failures
                    .iter()
                    .map(|(_, e)| &e.message)
                    .collect::<Vec<_>>()
            );
            let cancel = page
                .requests
                .iter()
                .position(|request| request.method == Method::Delete)
                .map(|i| page.requests.remove(i))
                .unwrap_or_else(|| {
                    panic!(
                        "{:?}",
                        page.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
                    )
                });
            source.message(&format!(r#"{{"e":"TRADE_UPDATE","o":{{"i":8389765519993909000,"s":"BTC-USDT","S":"SELL","X":"CANCELED","q":"0.1","z":"0","ps":"BOTH","R":true,{stream}}}}}"#));
            let frame = source.engine.snapshot_frame(source.now).to_vec();
            page.engine.apply_frame(page.now, &frame, true).unwrap();
            page.collect();
            page.reply(cancel.id, 200, &query(""));
            let place = page.take("/trade/order");
            assert_eq!(place.method, Method::Post);
            page.reply(place.id, 200, r#"{"code":0,"data":{"order":{"orderId":"777","symbol":"BTC-USDT","side":"SELL","type":"LIMIT","status":"NEW"}}}"#);
            assert!(
                page.failures.is_empty() && page.done.is_empty(),
                "settled before its read: {:?}",
                page.failures
                    .iter()
                    .map(|(_, e)| &e.message)
                    .collect::<Vec<_>>()
            );
            let request = page.take("/trade/order?");
            assert!(
                request.method == Method::Get
                    && request.url.contains("orderId=8389765519993909000"),
                "{}",
                request.url
            );
            page.reply(request.id, 200, &query(if protected { linked } else { "" }));
            if protected && fields == closing {
                let moved = page.take("orderId=777");
                page.reply(moved.id, 500, "{}");
            }
            if protected {
                let error = &page
                    .failures
                    .iter()
                    .find(|(id, _)| *id == 89)
                    .unwrap_or_else(|| panic!("warning lost: {:?}", page.done))
                    .1;
                assert!(
                    error.message.starts_with("Order replaced.") && error.message.contains("TP/SL"),
                    "{error:?}"
                );
            } else {
                assert!(page.failures.is_empty(), "{:?}", page.failures);
                assert!(
                    page.done
                        .iter()
                        .any(|(id, result)| *id == 89 && result.as_deref() == Ok(r#"["777"]"#)),
                    "{:?}",
                    page.done
                );
            }
            assert!(
                page.requests.is_empty(),
                "{:?}",
                page.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
            );
        }
    }
}

const STOP_CANCELLED: &str =
    r#"{"code":0,"data":{"orderId":"8389765519993909000","status":"CANCELED","executedQty":"0"}}"#;
const WOULD_TRIGGER: &str = r#"{"code":110411,"msg":"would immediately trigger"}"#;
const PUT_BACK: &str = r#"{"code":0,"data":{"order":{"orderId":"778","symbol":"BTC-USDT","side":"SELL","type":"STOP_MARKET","status":"NEW"}}}"#;

/// A moved stop whose cancel landed; returns its replacement, not yet answered.
fn stop_awaiting_replacement(h: &mut Harness) -> HttpRequest {
    h.requests.clear();
    h.event(Event::Command(Command::AmendOrder {
        command: 89,
        id: ORDER_ID.into(),
        price: Some(59100.0),
        amount: None,
    }));
    let cancel = h.take("/trade/order?");
    h.reply(cancel.id, 200, STOP_CANCELLED);
    h.take("/trade/order")
}

/// EK1: a TP/SL link seen once the put-back is queued stops it; seen once it is sent, the
/// result keeps the TP/SL warning instead of calling the stop unchanged.
#[test]
fn a_link_seen_during_the_put_back_stops_it_or_keeps_the_warning() {
    let orders = serde_json::json!({"code":0,"data":{"orders":[{
        "orderId":ORDER_ID,"symbol":"BTC-USDT","type":"STOP_MARKET","side":"SELL",
        "status":"NEW","origQty":"0.1","executedQty":"0","stopPrice":"59000",
        "positionSide":"BOTH","reduceOnly":true,"closePosition":false,"workingType":"MARK_PRICE"
    }]}})
    .to_string();
    let linked = serde_json::json!({"e":"TRADE_UPDATE","E":1001,"o":{
        "i":8389765519993909001_u64,"li":ORDER_ID,"s":"BTC-USDT","S":"SELL","o":"STOP_MARKET",
        "X":"NEW","z":"0","sp":"59000","ps":"BOTH","wt":"MARK_PRICE"
    }})
    .to_string();
    for sent in [false, true] {
        let mut h = Harness::ready_with_orders(&orders);
        let replacement = stop_awaiting_replacement(&mut h);
        if sent {
            h.reply(replacement.id, 200, WOULD_TRIGGER);
            let restore = h.take("/trade/order");
            h.message(&linked);
            h.reply(restore.id, 200, PUT_BACK);
        } else {
            // Queued by the refusal, not yet released: the link arrives in between.
            let (now, socket) = (h.now, h.private());
            h.engine.handle(
                now,
                Event::HttpResponse {
                    request: replacement.id,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: WOULD_TRIGGER,
                    },
                },
            );
            h.engine.handle(
                now,
                Event::WsMessage {
                    socket,
                    text: &linked,
                },
            );
            h.collect();
            assert!(
                !h.requests.iter().any(|r| r.method == Method::Post),
                "the put-back went out"
            );
        }
        let error = &h.failures.iter().find(|(id, _)| *id == 89).unwrap().1;
        assert_eq!(error.protection, None, "sent={sent}: {error:?}");
        assert!(
            error
                .message
                .contains("Attached protection could not be confirmed")
                && error.message.contains("TP/SL")
                && !error.message.contains("unchanged"),
            "sent={sent}: {error:?}"
        );
        assert_eq!(
            error.message.contains("was put back as a new order"),
            sent,
            "{error:?}"
        );
    }
}

/// EK1 on a page engine: the stream drops the cancelled stop's row, before the refusal or
/// after the put-back went out. One read of that stop settles its TP/SL (TEAL-510).
#[test]
fn frame_fed_put_back_reads_an_omitted_source_once() {
    use safe_cex_engine::error::Protection;
    enum Read {
        Clean,
        Linked,
        Lost,
        Late,
    }
    let row = |status: &str, extra: &str| {
        format!(
            r#"{{"orderId":8389765519993909000,"symbol":"BTC-USDT","status":"{status}","type":"STOP_MARKET","side":"SELL","origQty":"0.1","executedQty":"0","price":"0","stopPrice":"59000","positionSide":"BOTH","workingType":"MARK_PRICE","reduceOnly":true{extra}}}"#
        )
    };
    let query = |extra: &str| {
        format!(
            r#"{{"code":0,"data":{{"order":{}}}}}"#,
            row("CANCELLED", extra)
        )
    };
    for before_refusal in [true, false] {
        for read in [Read::Clean, Read::Linked, Read::Lost, Read::Late] {
            let mut source = Harness::ready_with_orders(&format!(
                r#"{{"code":0,"data":{{"orders":[{}]}}}}"#,
                row("NEW", "")
            ));
            let mut page = Harness::unstarted_with_mode(|provider| provider, true);
            page.respond("/quote/contracts", 200, MARKETS);
            let frame = source.engine.snapshot_frame(source.now).to_vec();
            page.engine.apply_frame(page.now, &frame, true).unwrap();
            page.collect();
            page.requests.clear();
            page.event(Event::Command(Command::AmendOrder {
                command: 89,
                id: ORDER_ID.into(),
                price: Some(58500.0),
                amount: None,
            }));
            page.respond("/quote/premiumIndex", 200, PREMIUM);
            finish_protection_price_reads(&mut page);
            let cancel = page.take("/trade/order?");
            page.reply(cancel.id, 200, &query(""));
            let replacement = page.take("/trade/order");
            source.message(r#"{"e":"TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","S":"SELL","X":"CANCELED","q":"0.1","z":"0","ps":"BOTH","R":true,"o":"STOP_MARKET","p":"0","sp":"59000","wt":"MARK_PRICE"}}"#);
            let omitted = source.engine.snapshot_frame(source.now).to_vec();
            if before_refusal {
                page.engine.apply_frame(page.now, &omitted, true).unwrap();
                page.collect();
                page.reply(replacement.id, 200, WOULD_TRIGGER);
            } else {
                page.reply(replacement.id, 200, WOULD_TRIGGER);
                let restore = page.take("/trade/order");
                page.engine.apply_frame(page.now, &omitted, true).unwrap();
                page.collect();
                page.reply(restore.id, 200, PUT_BACK);
            }
            assert!(page.failures.is_empty(), "settled before its read");
            let request = page.take("/trade/order?");
            assert_eq!(request.method, Method::Get);
            match read {
                Read::Clean => page.reply(request.id, 200, &query("")),
                Read::Linked => page.reply(
                    request.id,
                    200,
                    &query(r#","stopLoss":{"type":"STOP_MARKET","quantity":0.1,"stopPrice":57000,"price":0,"workingType":"MARK_PRICE"}"#),
                ),
                Read::Lost => page.event(Event::HttpFailed {
                    request: request.id,
                    error: "reply lost",
                }),
                Read::Late => {
                    let due = page.now + 5_000.0;
                    page.fire_at(due);
                }
            }
            let clean = matches!(read, Read::Clean);
            if clean && before_refusal {
                let restore = page.take("/trade/order");
                assert_eq!(restore.method, Method::Post);
                assert!(restore.body.as_deref().unwrap().contains("59000"));
                page.reply(restore.id, 200, PUT_BACK);
            }
            assert!(
                page.requests.is_empty(),
                "{:?}",
                page.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
            );
            let error = &page.failures.iter().find(|(id, _)| *id == 89).unwrap().1;
            assert_eq!(
                error.message.contains("was put back as a new order"),
                clean || !before_refusal,
                "{error:?}"
            );
            assert!(!error.message.contains("Order replaced"), "{error:?}");
            if clean {
                assert_eq!(error.protection, Some(Protection::Restored), "{error:?}");
                assert!(error.message.contains("is unchanged"), "{error:?}");
            } else {
                assert_eq!(error.protection, None, "{error:?}");
                assert!(
                    error
                        .message
                        .contains("Attached protection could not be confirmed")
                        && error.message.contains("Check open orders and TP/SL"),
                    "{error:?}"
                );
                assert_eq!(
                    error.message.contains("was not placed"),
                    before_refusal,
                    "{error:?}"
                );
            }
        }
    }
}

/// BingX's `li` names the entry a take profit or stop belongs to, not TP/SL on that order, and
/// a moved one first shows it on the row that closes it. Read here directly or from a data source.
#[test]
fn moving_a_take_profit_that_belongs_to_an_entry_never_warns_about_its_own_link() {
    const TP: &str = r#""orderId":8389765519993909000,"symbol":"BTC-USDT","type":"TAKE_PROFIT_MARKET","side":"SELL","origQty":"0.1","executedQty":"0","price":"0","stopPrice":"61000","positionSide":"BOTH","workingType":"MARK_PRICE","reduceOnly":true"#;
    const CLOSED: &str = r#"{"e":"TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","S":"SELL","o":"TAKE_PROFIT_MARKET","X":"CANCELED","q":"0.1","z":"0","p":"0","sp":"61000","ps":"BOTH","wt":"MARK_PRICE","R":true,"li":"8389765519993909001"}}"#;
    let orders = format!(r#"{{"code":0,"data":{{"orders":[{{{TP},"status":"NEW"}}]}}}}"#);
    let row = |extra: &str| {
        format!(r#"{{"code":0,"data":{{"order":{{{TP},"status":"CANCELLED"{extra}}}}}}}"#)
    };
    let parent = r#","parentOrderId":"8389765519993909001""#;
    let nested = r#","stopLoss":{"type":"STOP_MARKET","quantity":0.1,"stopPrice":57000,"price":0,"workingType":"MARK_PRICE"}"#;
    for (framed, reread, warns) in [
        (false, "", false),
        (true, "", false),
        (true, parent, false),
        (true, nested, true),
    ] {
        let mut source = Harness::ready_with_orders(&orders);
        let mut page = if framed {
            let mut page = Harness::unstarted_with_mode(|provider| provider, true);
            page.respond("/quote/contracts", 200, MARKETS);
            let frame = source.engine.snapshot_frame(source.now).to_vec();
            page.engine.apply_frame(page.now, &frame, true).unwrap();
            page.collect();
            page
        } else {
            Harness::ready_with_orders(&orders)
        };
        page.requests.clear();
        page.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(61500.0),
            amount: None,
        }));
        if framed {
            page.respond("/quote/premiumIndex", 200, PREMIUM);
            finish_protection_price_reads(&mut page);
        }
        let cancel = page
            .requests
            .iter()
            .position(|request| request.method == Method::Delete)
            .map(|i| page.requests.remove(i))
            .expect("the take profit is cancelled first");
        if framed {
            source.message(CLOSED);
            let frame = source.engine.snapshot_frame(source.now).to_vec();
            page.engine.apply_frame(page.now, &frame, true).unwrap();
            page.collect();
        } else {
            page.message(CLOSED);
        }
        page.reply(cancel.id, 200, &row(""));
        let place = page
            .requests
            .iter()
            .position(|request| request.method == Method::Post)
            .map(|i| page.requests.remove(i))
            .expect("the moved take profit is placed");
        page.reply(place.id, 200, r#"{"code":0,"data":{"order":{"orderId":"777","symbol":"BTC-USDT","side":"SELL","type":"TAKE_PROFIT_MARKET","status":"NEW"}}}"#);
        if framed {
            let read = page.take("/trade/order?");
            assert_eq!(read.method, Method::Get);
            page.reply(read.id, 200, &row(reread));
        }
        let failures: Vec<_> = page.failures.iter().map(|(_, e)| &e.message).collect();
        if warns {
            assert!(
                failures.iter().any(|m| m.contains("check TP/SL")),
                "{failures:?}"
            );
        } else {
            assert!(
                failures.is_empty(),
                "framed={framed} {reread}: {failures:?}"
            );
            assert!(
                page.done
                    .iter()
                    .any(|(id, result)| *id == 89 && result.as_deref() == Ok(r#"["777"]"#)),
                "framed={framed} {reread}: {:?}",
                page.done
            );
        }
    }
}

/// The same link must not stop the put-back either: BingX's `li` is that take profit's own entry.
#[test]
fn a_refused_move_puts_back_a_take_profit_that_belongs_to_an_entry() {
    const TP: &str = r#""orderId":8389765519993909000,"symbol":"BTC-USDT","type":"TAKE_PROFIT_MARKET","side":"SELL","origQty":"0.1","executedQty":"0","price":"0","stopPrice":"61000","positionSide":"BOTH","workingType":"MARK_PRICE","reduceOnly":true"#;
    let mut h = Harness::ready_with_orders(&format!(
        r#"{{"code":0,"data":{{"orders":[{{{TP},"status":"NEW"}}]}}}}"#
    ));
    h.requests.clear();
    h.event(Event::Command(Command::AmendOrder {
        command: 89,
        id: ORDER_ID.into(),
        price: Some(61500.0),
        amount: None,
    }));
    let cancel = h.take("/trade/order?");
    h.message(r#"{"e":"TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","S":"SELL","o":"TAKE_PROFIT_MARKET","X":"CANCELED","q":"0.1","z":"0","p":"0","sp":"61000","ps":"BOTH","wt":"MARK_PRICE","R":true,"li":"8389765519993909001"}}"#);
    h.reply(
        cancel.id,
        200,
        &format!(r#"{{"code":0,"data":{{"order":{{{TP},"status":"CANCELLED"}}}}}}"#),
    );
    let replacement = h.take("/trade/order");
    h.reply(replacement.id, 200, WOULD_TRIGGER);
    let restore = h.take("/trade/order");
    assert_eq!(restore.method, Method::Post);
    assert!(restore.body.as_deref().unwrap().contains("61000"));
    h.reply(restore.id, 200, PUT_BACK);
    let error = &h.failures.iter().find(|(id, _)| *id == 89).unwrap().1;
    assert_eq!(
        error.protection,
        Some(safe_cex_engine::error::Protection::Restored),
        "{error:?}"
    );
    assert!(error.message.contains("is unchanged"), "{error:?}");
}

#[test]
fn malformed_stream_linkage_survives_fresh_rest_omission_before_replacement() {
    for field in ["li", "parentOrderId", "groupId", "takeProfit", "stopLoss"] {
        for malformed in [false, true] {
            let mut h = Harness::ready();
            h.poll_late(26000.0);
            let stale = h.take(ORDERS);
            let mut row = serde_json::json!({"e":"TRADE_UPDATE","E":26001,"o":{
                "i":8389765519993909000_u64,"s":"BTC-USDT","o":"LIMIT","S":"BUY",
                "X":"NEW","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"
            }});
            row["o"][field] = if matches!(field, "takeProfit" | "stopLoss") {
                serde_json::json!({"stopPrice":58000})
            } else {
                "native-link".into()
            };
            if malformed {
                row["o"]["z"] = "not-a-number".into();
            }
            h.message(&row.to_string());
            h.reply(stale.id, 200, OPEN);
            h.respond(ORDERS, 200, OPEN);
            h.requests.clear();
            h.event(Event::Command(Command::AmendOrder {
                command: 89,
                id: ORDER_ID.into(),
                price: Some(58500.0),
                amount: None,
            }));
            finish_protection_price_reads(&mut h);
            assert!(
                h.requests
                    .iter()
                    .all(|request| request.method == Method::Get),
                "{field} malformed={malformed}: destructive replacement escaped"
            );
            assert!(
                h.failures.iter().any(|(id, error)| *id == 89
                    && error.outcome == Some(safe_cex_engine::Outcome::NotSent)
                    && error.message.contains("linked")),
                "{field} malformed={malformed}: {:?}",
                h.failures
            );
        }
    }
}

#[test]
fn malformed_group_links_survive_terminal_retirement_and_suppressed_replay() {
    use safe_cex_engine::Venue;
    for status in ["CANCELED", "NEW"] {
        let mut h = Harness::ready();
        let mut row = serde_json::json!({"e":"TRADE_UPDATE","o":{
            "i":8389765519993909000_u64,"s":"BTC-USDT","o":"LIMIT","S":"BUY",
            "X":"CANCELED","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"
        }});
        h.message(&row.to_string());
        row["o"]["X"] = status.into();
        row["o"]["z"] = "not-a-number".into();
        row["o"]["groupId"] = "native-group".into();
        h.message(&row.to_string());
        let state = h.engine.venue().export_venue_state().unwrap();
        assert_eq!(u32::from_le_bytes(state[2..6].try_into().unwrap()), 0);
        assert!(
            state
                .windows(ORDER_ID.len())
                .any(|bytes| bytes == ORDER_ID.as_bytes()),
            "{status}: terminal unknown cleanup erased a positive native group fence"
        );
    }
}

#[test]
fn readable_rest_protection_survives_degraded_rows_and_fresh_omission() {
    for field in ["groupId", "takeProfit", "stopLoss", "parentOrderId", "li"] {
        for malformed in ["", "executedQty", "origQty", "attachment-peer"] {
            if malformed == "attachment-peer" && !matches!(field, "takeProfit" | "stopLoss") {
                continue;
            }
            let mut orders: serde_json::Value = serde_json::from_str(OPEN).unwrap();
            let row = &mut orders["data"]["orders"][0];
            row[field] = if matches!(field, "takeProfit" | "stopLoss") {
                serde_json::json!({"stopPrice":58000})
            } else {
                "native-link".into()
            };
            if malformed == "attachment-peer" {
                row[field]["quantity"] = "not-a-number".into();
            } else if !malformed.is_empty() {
                row[malformed] = "not-a-number".into();
            }
            let mut h = Harness::ready_with_orders(&orders.to_string());
            h.poll_late(26000.0);
            h.respond(ORDERS, 200, OPEN);
            h.requests.clear();
            h.event(Event::Command(Command::AmendOrder {
                command: 89,
                id: ORDER_ID.into(),
                price: Some(58500.0),
                amount: None,
            }));
            finish_protection_price_reads(&mut h);
            assert!(
                h.requests
                    .iter()
                    .all(|request| request.method == Method::Get),
                "{field}/{malformed}: fresh omission erased readable positive protection"
            );
            assert!(
                h.failures.iter().any(|(id, error)| *id == 89
                    && error.outcome == Some(safe_cex_engine::Outcome::NotSent)
                    && error.message.contains("linked")),
                "{field}/{malformed}: {:?}",
                h.failures
            );
        }
    }
}

#[test]
fn rest_positive_protection_is_retained_even_when_the_financial_row_is_suppressed() {
    use safe_cex_engine::Venue;
    for field in ["groupId", "takeProfit", "stopLoss"] {
        let mut h = Harness::ready();
        h.message(r#"{"e":"TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"CANCELED","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
        let mut orders: serde_json::Value = serde_json::from_str(OPEN).unwrap();
        let row = &mut orders["data"]["orders"][0];
        row[field] = if field == "groupId" {
            "native-group".into()
        } else {
            serde_json::json!({"stopPrice":58000})
        };
        row["executedQty"] = "not-a-number".into();
        h.poll_late(26000.0);
        h.respond(ORDERS, 200, &orders.to_string());
        let state = h.engine.venue().export_venue_state().unwrap();
        assert!(
            state
                .windows(ORDER_ID.len())
                .any(|bytes| bytes == ORDER_ID.as_bytes()),
            "{field}: financial suppression erased readable positive protection"
        );
    }
}

#[test]
fn streamed_rest_protection_is_published_before_snapshot_completion() {
    use safe_cex_engine::Venue;
    for field in ["groupId", "takeProfit", "stopLoss"] {
        let mut h = Harness::ready();
        h.poll_late(26000.0);
        let read = h.take(ORDERS);
        let mut orders: serde_json::Value = serde_json::from_str(OPEN).unwrap();
        let row = &mut orders["data"]["orders"][0];
        row["orderId"] = "9012".into();
        row[field] = if field == "groupId" {
            "native-group".into()
        } else {
            serde_json::json!({"stopPrice":58000})
        };
        row["executedQty"] = "not-a-number".into();
        let body = orders.to_string();
        h.event(Event::HttpStart {
            request: read.id,
            status: 200,
            headers: "",
        });
        h.event(Event::HttpChunk {
            request: read.id,
            data: body.as_bytes(),
        });
        assert!(
            h.engine.store().order("9012").is_none(),
            "financial snapshot is still pending"
        );
        let state = h.engine.venue().export_venue_state().unwrap();
        assert!(
            state.windows(4).any(|bytes| bytes == b"9012"),
            "{field}: known protection must reach write guards before HttpEnd"
        );
        h.event(Event::HttpEnd { request: read.id });
    }
}

#[test]
fn stream_attached_price_survives_an_unreadable_peer_field() {
    for field in ["takeProfit", "stopLoss"] {
        let mut h = Harness::ready();
        h.poll_late(26000.0);
        let stale = h.take(ORDERS);
        let mut row = serde_json::json!({"e":"TRADE_UPDATE","E":26001,"o":{
            "i":8389765519993909000_u64,"s":"BTC-USDT","o":"LIMIT","S":"BUY",
            "X":"NEW","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"
        }});
        row["o"][field] = serde_json::json!({"stopPrice":58000,"quantity":"not-a-number"});
        h.message(&row.to_string());
        h.reply(stale.id, 200, OPEN);
        h.respond(ORDERS, 200, OPEN);
        h.requests.clear();
        h.event(Event::Command(Command::AmendOrder {
            command: 89,
            id: ORDER_ID.into(),
            price: Some(58500.0),
            amount: None,
        }));
        finish_protection_price_reads(&mut h);
        assert!(
            h.requests
                .iter()
                .all(|request| request.method == Method::Get),
            "{field}: unreadable peer erased a readable positive attachment price"
        );
    }
}

#[test]
fn unreadable_rest_attachments_cannot_clear_stream_uncertainty() {
    let mut escaped = Vec::new();
    for field in ["takeProfit", "stopLoss"] {
        for attachment in [
            serde_json::json!({"stopPrice":"not-a-number"}),
            serde_json::json!({"quantity":{}}),
            serde_json::json!({"price":[]}),
            serde_json::json!("not-empty"),
            serde_json::json!([]),
            serde_json::json!(false),
        ] {
            let mut h = Harness::ready();
            h.message(r#"{"e":"TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"NEW","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
            let mut orders: serde_json::Value = serde_json::from_str(OPEN).unwrap();
            orders["data"]["orders"][0][field] = attachment.clone();
            h.poll_late(26000.0);
            h.respond(ORDERS, 200, &orders.to_string());
            h.requests.clear();
            h.event(Event::Command(Command::AmendOrder {
                command: 89,
                id: ORDER_ID.into(),
                price: Some(58500.0),
                amount: None,
            }));
            finish_protection_price_reads(&mut h);
            if h.requests.iter().any(|r| r.method != Method::Get)
                || !h.failures.iter().any(|(id, error)| {
                    *id == 89 && error.outcome == Some(safe_cex_engine::Outcome::NotSent)
                })
            {
                escaped.push(format!("{field}={attachment}: {:?}", h.failures));
            }
        }
    }
    assert!(
        escaped.is_empty(),
        "unreadable attachment released replacement: {escaped:?}"
    );
}

#[test]
fn readable_rest_attachment_absence_clears_stream_uncertainty() {
    for field in ["takeProfit", "stopLoss"] {
        for attachment in [
            serde_json::Value::Null,
            serde_json::json!(""),
            serde_json::json!({}),
            serde_json::json!({"stopPrice":"0","price":0,"quantity":"0"}),
        ] {
            let mut h = Harness::ready();
            h.message(r#"{"e":"TRADE_UPDATE","o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"NEW","q":"0.2","z":"0","p":"59000","ps":"BOTH","f":"GTC"}}"#);
            let mut orders: serde_json::Value = serde_json::from_str(OPEN).unwrap();
            orders["data"]["orders"][0][field] = attachment.clone();
            h.poll_late(26000.0);
            h.respond(ORDERS, 200, &orders.to_string());
            h.requests.clear();
            h.event(Event::Command(Command::AmendOrder {
                command: 89,
                id: ORDER_ID.into(),
                price: Some(58500.0),
                amount: None,
            }));
            finish_protection_price_reads(&mut h);
            assert!(
                h.requests
                    .iter()
                    .any(|r| r.method == Method::Post && r.url.contains("/cancelReplace")),
                "{field}={attachment}: {:?}",
                h.failures
            );
        }
    }
}

/// Native side, `positionSide`, and the leg the row must name (TEAL-487).
const LEG_CASES: [(&str, Option<&str>, Option<PositionSide>); 5] = [
    ("SELL", Some("LONG"), Some(PositionSide::Long)),
    ("BUY", Some("SHORT"), Some(PositionSide::Short)),
    ("SELL", Some("BOTH"), None),
    ("SELL", Some("SIDEWAYS"), None),
    ("SELL", None, None),
];
fn named_leg(h: &Harness, id: &str) -> Option<PositionSide> {
    let order = h.engine.store().order(id).unwrap_or_else(|| panic!("{id}"));
    order.extra.as_ref().and_then(|extra| extra.position_side)
}

#[test]
fn a_hedge_closer_names_its_leg_and_does_not_block_the_other_legs_stop() {
    let price = |side: &str| if side == "SELL" { "60500" } else { "59500" };
    let listed: Vec<String> = LEG_CASES
        .into_iter()
        .enumerate()
        .flat_map(|(i, (side, leg, _))| {
            let leg = leg.map_or(String::new(), |leg| format!(r#","positionSide":"{leg}""#));
            [
                format!(r#"{{"orderId":{},"symbol":"BTC-USDT","type":"LIMIT","side":"{side}","status":"NEW","origQty":"0.05","executedQty":"0","price":"{}","timeInForce":"GTC","reduceOnly":false{leg}}}"#, 700 + i, price(side)),
                format!(r#"{{"orderId":{},"symbol":"BTC-USDT","type":"STOP_MARKET","side":"{side}","status":"NEW","origQty":"0.05","executedQty":"0","price":"0","stopPrice":"58000","workingType":"MARK_PRICE","reduceOnly":false{leg}}}"#, 720 + i),
            ]
        })
        .collect();
    let mut h = Harness::ready_with_orders(&format!(
        r#"{{"code":0,"data":{{"orders":[{}]}}}}"#,
        listed.join(",")
    ));
    let update = |id: usize, side: &str, filled: &str, status: &str, leg: Option<&str>| {
        let leg = leg.map_or(String::new(), |leg| format!(r#","ps":"{leg}""#));
        format!(
            r#"{{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{{"i":{id},"s":"BTC-USDT","o":"LIMIT","S":"{side}","X":"{status}","q":"0.05","z":"{filled}","p":"{}","f":"GTC","ro":false{leg}}}}}"#,
            price(side)
        )
    };
    for (i, (side, leg, _)) in LEG_CASES.into_iter().enumerate() {
        h.message(&update(740 + i, side, "0", "NEW", leg));
    }
    for (i, (_, _, expected)) in LEG_CASES.into_iter().enumerate() {
        for base in [700, 720, 740] {
            assert_eq!(
                named_leg(&h, &(base + i).to_string()),
                expected,
                "{base}+{i}"
            );
        }
    }
    for id in ["700", "740"] {
        hedge_closer::assert_leg_unblocks_the_other_stop(h.engine.store(), id, PositionSide::Long);
    }
    for id in ["701", "741"] {
        hedge_closer::assert_leg_unblocks_the_other_stop(h.engine.store(), id, PositionSide::Short);
    }
    // An update that omits `ps` keeps the leg the order already named; one that says BOTH does not.
    h.message(&update(740, "SELL", "0.01", "PARTIALLY_FILLED", None));
    assert_eq!(h.engine.store().order("740").unwrap().filled, 0.01);
    assert_eq!(named_leg(&h, "740"), Some(PositionSide::Long));
    h.message(&update(
        740,
        "SELL",
        "0.02",
        "PARTIALLY_FILLED",
        Some("BOTH"),
    ));
    assert_eq!(named_leg(&h, "740"), None);
}
