mod support;
use safe_cex_engine::model::{MarginType, OrderSide, OrderStatus, OrderType};
use safe_cex_engine::wire::{section, sections};
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Method, Notice, Response, SocketChannel, SocketId,
};
use safe_cex_venue_bitrue::Bitrue;
use support::Options;
/// Native cadence of the venue's recurring account poll; policy scales it.
const POLL_MS: f64 = 2_000.0;

const MARKET: &str = r#"[{"symbol":"E-BTC-USDT","pricePrecision":1,"multiplier":10,"minOrderVolume":1,"maxMarketVolume":10000,"status":1}]"#;
const EMPTY: &str = r#"{"code":"0","data":{"account":[{"marginCoin":"USDT","totalEquity":100,"accountNormal":80,"accountLock":5,"totalPositionNormal":7,"sumOpenRealizedAmount":2,"positionVos":[]}]}}"#;
const POSITION: &str = r#"{"code":"0","data":{"account":[{"marginCoin":"USDT","totalEquity":100,"accountNormal":80,"accountLock":5,"totalPositionNormal":7,"sumOpenRealizedAmount":2,"positionVos":[{"contractName":"E-BTC-USDT","positions":[{"side":"BUY","volume":2,"openPrice":100,"leverageLevel":25,"positionType":2,"positionBalance":200,"forceLiquidationPrice":50}]}]}]}}"#;
const ORDER: &str = r#"{"code":"0","data":[{"orderId":2334151155877155281,"clientOrderId":"caller","type":"LIMIT","side":"BUY","status":"NEW","action":"OPEN","price":100,"origQty":100,"executedQty":0,"transactTime":1}]}"#;
struct Harness {
    e: Engine<Bitrue>,
    pending: Vec<HttpRequest>,
    actions: Vec<Action>,
    private: SocketId,
    /// The stream's opening asks for the account again, behind the read already out.
    opening_read: bool,
    /// It also reads the first market's orders again, whose list went out before it.
    opening_orders: bool,
    /// Requests with this in their path stay unanswered.
    held: Option<&'static str>,
    /// When the simulated stream last pinged.
    pinged: f64,
    reopened: i32,
    now: f64,
    order_z: u32,
}
impl Harness {
    fn new() -> Self {
        Self::with_market(MARKET)
    }
    fn with_market(market: &str) -> Self {
        Self::build(market, true)
    }
    /// `streaming`: the key's signer can open the account stream.
    fn build(market: &str, streaming: bool) -> Self {
        Self::start_at(0.0, market, streaming, streaming)
    }
    fn start_at(now: f64, market: &str, streaming: bool, open: bool) -> Self {
        let mut e = support::engine(Options {
            key: Some("key".into()),
            secret: Some("secret".into()),
            ..Options::default()
        });
        if !streaming {
            let policy = safe_cex_engine::signing_policy::PrivateFeedPolicy::RestOnly;
            e.set_private_feed_policy(policy).unwrap();
        }
        e.start(now);
        let mut h = Self {
            e,
            pending: vec![],
            actions: vec![],
            private: SocketId(0),
            opening_read: true,
            opening_orders: true,
            held: None,
            pinged: 0.0,
            reopened: 0,
            now,
            order_z: 0,
        };
        h.collect();
        h.reply("/contracts", market);
        if !open {
            assert!(streaming || !h.pending.iter().any(|r| r.url.contains("listenKey")));
            h.opening_read = false;
            h.opening_orders = false;
            return h;
        }
        h.reply(
            "listenKey",
            r#"{"code":200,"data":{"listenKey":"futures-key"}}"#,
        );
        h.private = h
            .actions
            .iter()
            .find_map(|a| match a {
                Action::WsConnect {
                    socket,
                    url,
                    channel,
                    ..
                } if url.contains("fapiws.bitrue.com") => {
                    assert_eq!(url, "wss://fapiws.bitrue.com/stream?listenKey=futures-key");
                    assert_eq!(channel.as_ref(), Some(&SocketChannel::Private));
                    Some(*socket)
                }
                _ => None,
            })
            .unwrap();
        // The engine takes nothing from a connection its host has not opened.
        h.e.handle(now, Event::WsOpened { socket: h.private });
        h.collect();
        h
    }
    fn collect(&mut self) {
        for a in safe_cex_engine::test_support::prepared_actions(&mut self.e, self.now).into_iter()
        {
            if let Action::Http(r) = a {
                self.pending.push(r)
            } else {
                self.actions.push(a)
            }
        }
    }
    fn take(&mut self, path: &str) -> HttpRequest {
        let i = self
            .pending
            .iter()
            .position(|r| r.url.contains(path))
            .unwrap_or_else(|| panic!("missing {path}: {:?}", self.pending));
        self.pending.remove(i)
    }
    fn respond(&mut self, r: HttpRequest, body: &str) {
        self.respond_with(200, r, body);
    }
    fn respond_with(&mut self, status: u16, r: HttpRequest, body: &str) {
        self.e.handle(
            self.now,
            Event::HttpResponse {
                request: r.id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        self.collect();
    }
    fn reply(&mut self, path: &str, body: &str) {
        let r = self.take(path);
        self.respond(r, body);
        if path.starts_with("/openOrders") && std::mem::take(&mut self.opening_orders) {
            let again = self.now + 200.0;
            let armed = |a: &Action| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == again);
            if self.actions.iter().any(armed) {
                self.fire_at(again);
                let r = self.take(path);
                self.respond(r, body);
            }
        }
        if path == "/account" && std::mem::take(&mut self.opening_read) {
            let r = self.take(path);
            self.respond(r, body);
        }
    }
    /// Drops the private stream; its backoff, a new listen key and a new socket follow.
    fn reopen(&mut self) {
        let socket = self.private;
        self.e
            .handle(self.now, Event::WsClosed { socket, code: 1006 });
        self.collect();
        self.fire_retry(1_000.0 * 2_f64.powi(self.reopened));
        self.reopened += 1;
        self.reply(
            "listenKey",
            r#"{"code":200,"data":{"listenKey":"next-key"}}"#,
        );
        self.private = self
            .actions
            .iter()
            .rev()
            .find_map(|a| match a {
                Action::WsConnect { socket, url, .. } if url.ends_with("next-key") => Some(*socket),
                _ => None,
            })
            .expect("a new private socket");
        assert_ne!(self.private, socket);
        self.e.handle(
            self.now,
            Event::WsOpened {
                socket: self.private,
            },
        );
        self.collect();
    }
    fn seed(&mut self) {
        self.reply("/account", EMPTY);
        self.reply("/openOrders", ORDER);
    }
    fn ws(&mut self, text: &str) {
        self.now += 1.0;
        self.e.handle(
            self.now,
            Event::WsMessage {
                socket: self.private,
                text,
            },
        );
        self.collect();
    }
    fn order(&mut self, z: u32, status: &str, kind: &str, price: u32) {
        let last = z.saturating_sub(self.order_z).max(1).min(z);
        self.order_z = self.order_z.max(z);
        self.ws(&format!(r#"{{"e":"ORDER_TRADE_UPDATE","E":{},"o":{{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"{kind}","x":"TRADE","X":"{status}","q":"100","z":"{z}","l":"{last}","p":"100","ap":"101","L":"{price}"}}}}"#,self.now+1.0));
    }
    fn fire_at(&mut self, at: f64) {
        // Bitrue's pings keep a stream alive that would otherwise count as silent.
        while at - self.now > 5_100.0 {
            self.now += 5_000.0;
            self.ws(r#"{"event":"ping","ts":"1"}"#);
        }
        let i = self
            .actions
            .iter()
            .rposition(|a| matches!(a,Action::SetTimer{at_ms,..} if *at_ms==at))
            .unwrap_or_else(|| panic!("no timer at {at}: {:?}", self.actions));
        let Action::SetTimer { timer, .. } = self.actions.remove(i) else {
            unreachable!()
        };
        self.now = at;
        self.e.handle(at, Event::TimerFired { timer });
        self.collect();
    }
    fn private_retry(&mut self, nominal: f64) {
        // Follow the supervisor's actual jittered retry rather than the retired
        // fixed listen-key retry schedule. Account polling timers stay separate.
        self.fire_retry(nominal);
    }
    /// Fires the newest timer jittered from `nominal` after now; returns its delay.
    fn fire_retry(&mut self, nominal: f64) -> f64 {
        let at = self
            .actions
            .iter()
            .rev()
            .find_map(|action| match action {
                Action::SetTimer { at_ms, .. } if jittered(*at_ms - self.now, nominal) => {
                    Some(*at_ms)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no retry jittered from {nominal}: {:?}", self.actions));
        let delay = at - self.now;
        self.fire_at(at);
        delay
    }
    fn fills(&mut self) -> Vec<(f64, f64)> {
        let Some(frame) = self.e.take_frame(self.now) else {
            return vec![];
        };
        let Some((_, p)) = sections(frame).find(|(kind, _)| *kind == section::FILLS) else {
            return vec![];
        };
        let n = u32::from_le_bytes(p[..4].try_into().unwrap()) as usize;
        let start = (4 + n * 12 + 7) & !7;
        (0..n)
            .map(|i| {
                let at = start + i * 16;
                (
                    f64::from_le_bytes(p[at..at + 8].try_into().unwrap()),
                    f64::from_le_bytes(p[at + 8..at + 16].try_into().unwrap()),
                )
            })
            .collect()
    }
}

/// Retry delays are jittered into `[0.75, 1.0] * nominal`.
fn jittered(actual: f64, nominal: f64) -> bool {
    (0.75 * nominal..=nominal).contains(&actual)
}

#[test]
fn futures_listen_key_subscriptions_ping_timestamp_and_keepalive() {
    let mut h = Harness::new();
    h.seed();
    h.e.handle(0.0, Event::WsOpened { socket: h.private });
    h.collect();
    let sent: Vec<_> = h
        .actions
        .iter()
        .filter_map(|a| match a {
            Action::WsSend { socket, text } if *socket == h.private => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|t| t.contains("user_")));
    h.ws(r#"{"event":"ping","ts":"1635221621062"}"#);
    assert!(h.actions.iter().any(
        |a| matches!(a,Action::WsSend{text,..}if text==r#"{"event":"pong","ts":"1635221621062"}"#)
    ));
    h.fire_at(1_800_000.0);
    let r = h.take("listenKey/futures-key");
    assert_eq!(r.method, Method::Put);
    assert!(r.url.starts_with("https://fapiws-auth.bitrue.com/"));
}
#[test]
fn private_socket_watchdog_recovers_without_a_spot_fallback() {
    let mut h = Harness::new();
    let old = h.private;
    h.e.handle(h.now, Event::WsOpened { socket: old });
    h.collect();
    for at in [5000.0, 10_000.0, 15_000.0, 20_000.0] {
        h.fire_at(at);
    }
    assert!(
        h.actions
            .iter()
            .any(|a| matches!(a,Action::WsClose{socket}if *socket==old))
    );
    let at = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { at_ms, .. } if *at_ms > h.now && *at_ms <= h.now + 1000.0 => {
                Some(*at_ms)
            }
            _ => None,
        })
        .unwrap();
    h.fire_at(at);
    let r = h.take("listenKey");
    assert_eq!(
        r.url,
        "https://fapiws-auth.bitrue.com/user_stream/api/v1/listenKey"
    );
    assert_eq!(r.method, Method::Post);
    h.respond(r, r#"{"code":200,"data":{"listenKey":"replacement-key"}}"#);
    assert!(h.actions.iter().any(|action| matches!(
        action,
        Action::WsConnect { socket, url, channel: Some(SocketChannel::Private), .. }
            if *socket != old && url == "wss://fapiws.bitrue.com/stream?listenKey=replacement-key"
    )));
}
#[test]
fn account_positions_and_settings_are_authoritative_and_missing_schema_is_not_empty() {
    let mut h = Harness::new();
    h.reply("/account", POSITION);
    assert_eq!(h.e.store().positions()[0].contracts, 2.0);
    assert_eq!(h.e.store().positions()[0].liquidation_price, 50.0);
    let setting = h.e.store().setting("E-BTC-USDT").unwrap();
    assert_eq!(setting.leverage, 25.0);
    assert_eq!(setting.margin_type, Some(MarginType::Isolated));
    assert!(!h.e.store().hedged());
    assert_eq!(h.e.store().balance().used, 20.0);
    // The look for trades of orders not seen yet comes first, then the poll.
    h.fire_at(2_000.0);
    h.fire_at(2_000.0);
    h.reply("/account",r#"{"code":"0","data":{"account":[{"marginCoin":"USDT","totalEquity":0,"accountNormal":0}]}}"#);
    assert_eq!(h.e.store().positions().len(), 1);
    assert_eq!(h.e.store().balance().total, 100.0);
    h.fire_at(4_000.0);
    h.reply("/account", EMPTY);
    assert!(h.e.store().positions().is_empty());
}
#[test]
fn a_newer_balance_event_invalidates_an_older_account_snapshot() {
    let mut h = Harness::new();
    // Answered one by one here.
    h.opening_read = false;
    h.ws(r#"{"e":"ACCOUNT_UPDATE"}"#);
    h.reply("/account", POSITION);
    assert!(h.e.store().positions().is_empty());
    h.reply("/account", EMPTY);
    assert_eq!(h.e.store().balance().total, 100.0);
    assert!(h.e.store().positions().is_empty());
}
#[test]
fn steady_balance_events_cannot_starve_the_account_snapshot() {
    let mut h = Harness::new();
    // Answered one by one here.
    h.opening_read = false;
    for _ in 0..2 {
        h.ws(r#"{"e":"ACCOUNT_UPDATE"}"#);
        h.reply("/account", POSITION);
        assert!(h.e.store().positions().is_empty());
    }
    h.ws(r#"{"e":"ACCOUNT_UPDATE"}"#);
    h.reply("/account", POSITION);
    assert_eq!(h.e.store().positions().len(), 1);
    // The stale commit is re-read at once.
    h.reply("/account", EMPTY);
    assert!(h.e.store().positions().is_empty());
}
#[test]
fn market_fills_have_stable_units_exact_ids_execution_prices_and_no_replays() {
    let mut h = Harness::new();
    h.seed();
    h.order(2, "PART_FILLED", "MARKET", 111);
    h.order(4, "PART_FILLED", "MARKET", 112);
    h.order(4, "PART_FILLED", "MARKET", 112);
    h.order(3, "PART_FILLED", "MARKET", 110);
    h.order(10, "FILLED", "MARKET", 113);
    h.order(10, "FILLED", "MARKET", 113);
    assert_eq!(h.fills(), vec![(111.0, 20.0), (112.0, 20.0), (113.0, 60.0)]);
    let order = &h.e.store().orders()[0];
    assert_eq!(order.id, "2334151155877155281");
    assert_eq!(order.filled, 100.0);
    assert_eq!(order.remaining, 0.0);
    assert_eq!(order.status, OrderStatus::Closed);
    assert_eq!(order.kind, OrderType::Market);
}
#[test]
fn partial_regressions_and_late_open_events_cannot_reopen_terminal_orders() {
    let mut h = Harness::new();
    h.seed();
    h.order(4, "PART_FILLED", "LIMIT", 111);
    h.order(2, "PART_FILLED", "LIMIT", 110);
    assert_eq!(h.e.store().orders()[0].filled, 40.0);
    assert_eq!(h.e.store().orders()[0].remaining, 60.0);
    h.order(4, "CANCELED", "LIMIT", 111);
    h.order(3, "NEW", "LIMIT", 111);
    assert_eq!(h.e.store().orders()[0].status, OrderStatus::Canceled);
    h.order(10, "FILLED", "LIMIT", 112);
    h.order(10, "CANCELED", "LIMIT", 112);
    assert_eq!(h.e.store().orders()[0].status, OrderStatus::Closed);
}
#[test]
fn an_inflight_order_snapshot_cannot_undo_stream_fills_and_reconciliation_cannot_resurrect() {
    let mut h = Harness::new();
    h.reply("/account", EMPTY);
    h.order(4, "PART_FILLED", "LIMIT", 111);
    h.reply("/openOrders", ORDER);
    assert_eq!(h.e.store().orders()[0].filled, 40.0);
    let retry = h.now + 500.0;
    h.fire_at(retry);
    h.reply("/openOrders", r#"{"code":"0","data":[]}"#);
    assert!(h.e.store().orders().is_empty());
    h.order(2, "PART_FILLED", "LIMIT", 111);
    assert!(h.e.store().orders().is_empty());
    h.order(10, "FILLED", "LIMIT", 112);
    h.reply("/openOrders", r#"{"code":"0","data":[]}"#);
    h.order(4, "NEW", "LIMIT", 111);
    assert!(h.e.store().orders().is_empty());
}
#[test]
fn terminal_status_survives_empty_reconciliation_without_losing_closed_precedence() {
    for initial_status in ["FILLED", "CANCELED"] {
        let mut h = Harness::new();
        h.seed();
        h.order(10, initial_status, "LIMIT", 111);
        h.reply("/openOrders", r#"{"code":"0","data":[]}"#);
        assert!(h.e.store().orders().is_empty());
        h.order(10, "CANCELED", "LIMIT", 111);
        if initial_status == "FILLED" {
            assert!(h.e.store().orders().is_empty());
        } else {
            assert_eq!(h.e.store().orders()[0].status, OrderStatus::Canceled);
        }
        h.order(10, "FILLED", "LIMIT", 111);
        assert_eq!(h.e.store().orders()[0].status, OrderStatus::Closed);
        h.order(10, "CANCELED", "LIMIT", 111);
        assert_eq!(h.e.store().orders()[0].status, OrderStatus::Closed);
        assert_eq!(h.fills(), vec![(111.0, 100.0)]);
    }
}
#[test]
fn progress_time_and_amount_survive_an_empty_authoritative_snapshot() {
    let mut h = Harness::new();
    h.seed();
    let event = |time, amount| {
        format!(
            r#"{{"e":"ORDER_TRADE_UPDATE","E":{time},"o":{{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"{amount}","z":"4","l":"4","L":"111"}}}}"#
        )
    };
    h.ws(&event(100, 100));
    h.reply("/openOrders", r#"{"code":"0","data":[]}"#);
    assert!(h.e.store().orders().is_empty());
    h.ws(&event(50, 100));
    assert!(h.e.store().orders().is_empty());
    h.ws(&event(101, 80));
    let order = &h.e.store().orders()[0];
    assert_eq!(order.last_update, 101.0);
    assert_eq!(order.amount, 100.0);
    assert_eq!(order.filled, 40.0);
    assert_eq!(order.remaining, 60.0);
    assert_eq!(h.fills(), vec![(111.0, 40.0)]);
}
impl Harness {
    /// Reopens the private stream, which re-reads the account and open orders; returns its logs.
    fn reread(&mut self, account: Option<&str>, orders: Option<&str>) -> Vec<String> {
        self.actions.clear();
        self.reopen();
        if let Some(body) = account {
            self.reply("/account", body);
        }
        if let Some(body) = orders {
            self.reply("/openOrders", body);
        }
        self.actions
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::Event(event)) => Some(event.message.clone()),
                _ => None,
            })
            .collect()
    }
}
#[test]
fn one_malformed_order_row_keeps_its_stored_copy_while_valid_peers_commit() {
    let order = |id: &str, side: &str, price: u32| {
        format!(
            r#"{{"orderId":"{id}","type":"LIMIT","side":"{side}","status":"NEW","action":"OPEN","price":{price},"origQty":100,"executedQty":0,"transactTime":1}}"#
        )
    };
    let list = |rows: &[String]| format!(r#"{{"code":"0","data":[{}]}}"#, rows.join(","));
    let mut h = Harness::new();
    h.reply("/account", EMPTY);
    h.reply(
        "/openOrders",
        &list(&[order("a", "BUY", 100), order("b", "SELL", 120)]),
    );
    let stored = h.e.store().order("b").unwrap().clone();
    let snapshot = list(&[order("a", "BUY", 101), order("b", "HOLD", 999)]);
    for round in 0..2 {
        let logs = h.reread(None, Some(&snapshot));
        assert_eq!(h.e.store().order("a").unwrap().price, 101.0);
        assert_eq!(h.e.store().order("b"), Some(&stored));
        let skips: Vec<_> = logs.iter().filter(|l| l.contains("skipped")).collect();
        let expected: &[&str] = if round == 0 {
            &["Bitrue skipped malformed order row b"]
        } else {
            &[]
        };
        assert_eq!(skips, expected, "{logs:?}");
        assert!(!logs.iter().any(|l| l.contains("HOLD") || l.contains("999")));
    }
    h.reread(None, Some(&list(&[order("a", "BUY", 101)])));
    let ids: Vec<_> = h.e.store().orders().iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["a"]);
}
#[test]
fn a_malformed_child_without_an_id_keeps_the_cached_protective_child() {
    let child = |id: &str| {
        format!(
            r#"{{{id}"type":"MARKET","conditionOrder":true,"triggerType":1,"triggerPrice":90,"triggerPriceType":1,"side":"BUY","status":"NEW","action":"OPEN","origQty":100,"executedQty":0}}"#
        )
    };
    let tree = |children: &str| {
        format!(
            r#"{{"code":"0","data":[{{"orderId":"parent","type":"LIMIT","side":"BUY","status":"NEW","action":"OPEN","price":100,"origQty":100,"executedQty":0,"childOrders":[{children}]}}]}}"#
        )
    };
    let mut h = Harness::new();
    h.reply("/account", EMPTY);
    h.reply("/openOrders", &tree(&child(r#""orderId":"child","#)));
    let stored = h.e.store().order("child").unwrap().clone();
    assert_eq!(stored.parent_id.as_deref(), Some("parent"));
    let malformed = child("").replace(r#""side":"BUY""#, r#""side":"HOLD""#);
    let logs = h.reread(None, Some(&tree(&malformed)));
    assert_eq!(h.e.store().order("child"), Some(&stored));
    assert!(h.e.store().order("parent").is_some());
    assert!(
        logs.iter()
            .any(|l| l.contains("Bitrue skipped malformed order row parent")),
        "{logs:?}"
    );
}
#[test]
fn one_malformed_position_row_keeps_its_stored_copy_while_valid_peers_commit() {
    let markets = MARKET.trim_end_matches(']').to_owned()
        + r#",{"symbol":"E-ETH-USDT","pricePrecision":1,"multiplier":1,"minOrderVolume":1,"maxMarketVolume":10000,"status":1}]"#;
    let group = |contract: &str, side: &str, volume: u32| {
        format!(
            r#"{{"contractName":"{contract}","positions":[{{"side":"{side}","volume":{volume},"openPrice":100,"leverageLevel":25,"positionType":2,"positionBalance":200}}]}}"#
        )
    };
    let account = |groups: &[String]| {
        format!(
            r#"{{"code":"0","data":{{"account":[{{"marginCoin":"USDT","totalEquity":100,"accountNormal":80,"accountLock":5,"totalPositionNormal":7,"sumOpenRealizedAmount":2,"positionVos":[{}]}}]}}}}"#,
            groups.join(",")
        )
    };
    let mut h = Harness::with_market(&markets);
    h.reply(
        "/account",
        &account(&[
            group("E-BTC-USDT", "BUY", 2),
            group("E-ETH-USDT", "SELL", 3),
        ]),
    );
    let eth = h.e.store().position("E-ETH-USDT").unwrap().clone();
    let snapshot = account(&[
        group("E-BTC-USDT", "BUY", 4),
        group("E-ETH-USDT", "HOLD", 9),
    ]);
    for round in 0..2 {
        let logs = h.reread(Some(&snapshot), None);
        assert_eq!(h.e.store().position("E-BTC-USDT").unwrap().contracts, 4.0);
        assert_eq!(h.e.store().position("E-ETH-USDT"), Some(&eth));
        assert_eq!(h.e.store().balance().total, 100.0);
        let skips: Vec<_> = logs.iter().filter(|l| l.contains("skipped")).collect();
        let expected: &[&str] = if round == 0 {
            &["Bitrue skipped malformed position row E-ETH-USDT"]
        } else {
            &[]
        };
        assert_eq!(skips, expected, "{logs:?}");
        assert!(!logs.iter().any(|l| l.contains("HOLD")));
    }
    h.reread(Some(&account(&[group("E-BTC-USDT", "BUY", 4)])), None);
    let ids: Vec<_> =
        h.e.store()
            .positions()
            .iter()
            .map(|p| p.id.as_str())
            .collect();
    assert_eq!(ids, ["E-BTC-USDT"]);
}
#[test]
fn conditional_type_and_atomic_attached_children_preserve_native_identity() {
    let mut h = Harness::new();
    h.reply("/account", EMPTY);
    h.reply("/openOrders",r#"{"code":"0","data":[{"orderId":"parent","clientOrderId":"parent-client","type":"LIMIT","side":"BUY","status":"NEW","action":"OPEN","price":100,"origQty":100,"executedQty":0,"childOrders":[{"orderId":2334151155877155282,"clientOrderId":2334151155877155283,"type":"MARKET","conditionOrder":true,"triggerType":1,"triggerPrice":90,"side":"BUY","status":"NEW","action":"OPEN","origQty":100,"executedQty":0}]}]}"#);
    let rows = h.e.store().orders();
    assert_eq!(rows.len(), 2);
    let child = &rows[1];
    assert_eq!(child.id, "2334151155877155282");
    assert_eq!(child.parent_id.as_deref(), Some("parent"));
    assert_eq!(child.kind, OrderType::StopLoss);
    assert_eq!(child.side, OrderSide::Sell);
    assert!(child.reduce_only);
    assert_eq!(child.amount, 100.0);
    assert_eq!(rows[0].stop_loss, Some(90.0));
}
#[test]
fn fetch_leverage_reads_account_metadata_without_any_order_or_leverage_probe() {
    let mut h = Harness::new();
    h.seed();
    h.now = 1.0;
    h.e.handle(
        1.0,
        Event::Command(Command::FetchLeverage {
            command: 88,
            symbol: "E-BTC-USDT".into(),
        }),
    );
    h.collect();
    h.reply("/account", POSITION);
    h.fire_at(h.now);
    assert!(h.actions.iter().any(|a|matches!(a,Action::Notice(Notice::CommandDone{command,result})if *command==88&&result.contains("\"buyLeverage\":25.0"))));
    assert!(h.pending.iter().all(|r| r.method == Method::Get));
}

#[test]
fn cumulative_average_fallback_recovers_execution_price_without_replaying() {
    for first in [r#""ap":"100""#, r#""ap":"0","l":"1","L":"100""#] {
        let mut h = Harness::new();
        h.seed();
        for (z, average) in [(1, 100), (3, 120), (3, 120)] {
            let fields = if z == 1 {
                first.to_owned()
            } else {
                format!("\"ap\":\"{average}\"")
            };
            h.ws(&format!(r#"{{"e":"ORDER_TRADE_UPDATE","o":{{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"{z}","p":"99",{fields}}}}}"#));
        }
        assert_eq!(h.fills(), vec![(100.0, 10.0), (130.0, 20.0)]);
    }
}

#[test]
fn private_deltas_preserve_authoritative_child_parent_direction_and_reference() {
    let mut h = Harness::new();
    h.reply("/account", EMPTY);
    h.reply("/openOrders", r#"{"code":"0","data":[{"orderId":"parent","type":"LIMIT","side":"BUY","status":"NEW","action":"OPEN","price":100,"origQty":100,"executedQty":0,"childOrders":[{"orderId":"child","type":"MARKET","conditionOrder":true,"triggerType":1,"triggerPrice":90,"triggerPriceType":1,"side":"BUY","status":"NEW","action":"OPEN","origQty":100,"executedQty":0}]}]}"#);
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":"child","S":"BUY","o":"MARKET","x":"NEW","X":"NEW","q":"100","z":"0","p":"0"}}"#);
    let child =
        h.e.store()
            .orders()
            .iter()
            .find(|o| o.id == "child")
            .unwrap();
    assert_eq!(child.parent_id.as_deref(), Some("parent"));
    assert_eq!(child.kind, OrderType::StopLoss);
    assert_eq!(child.side, OrderSide::Sell);
    assert_eq!(child.price, 90.0);
    assert!(child.reduce_only);
    assert_eq!(
        child.trigger_type,
        Some(safe_cex_engine::model::StopTriggerType::LastPrice)
    );
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":"child","S":"BUY","o":"LIMIT","x":"NEW","X":"NEW","q":"100","z":"0","p":"101","conditionOrder":true,"triggerType":2,"triggerPrice":95,"triggerPriceType":2}}"#);
    let child =
        h.e.store()
            .orders()
            .iter()
            .find(|o| o.id == "child")
            .unwrap();
    assert_eq!(child.kind, OrderType::StopLoss);
    assert_eq!(child.side, OrderSide::Sell);
    assert_eq!(child.parent_id.as_deref(), Some("parent"));
    assert!(child.reduce_only);
    assert_eq!(child.price, 95.0);
    assert_eq!(
        child.trigger_type,
        Some(safe_cex_engine::model::StopTriggerType::MarkPrice)
    );
}

#[test]
fn a_fill_priced_from_running_averages_has_no_binary_noise() {
    let mut h = Harness::new();
    h.seed();
    for (z, average) in [(41, "60321.4132"), (42, "60321.420028571428571429")] {
        h.ws(&format!(r#"{{"e":"ORDER_TRADE_UPDATE","o":{{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"9000","z":"{z}","p":"99","ap":"{average}"}}}}"#));
    }
    assert_eq!(h.fills(), [(60321.4132, 410.0), (60321.7, 10.0)]);
}

#[test]
fn quantity_an_order_read_showed_first_is_announced_with_the_next_execution() {
    let mut h = Harness::new();
    h.seed();
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"1","ap":"100"}}"#);
    h.reply("/openOrders", r#"{"code":"0","data":[{"orderId":2334151155877155281,"type":"LIMIT","side":"BUY","status":"PART_FILLED","action":"OPEN","price":100,"origQty":100,"executedQty":30,"avgPrice":110}]}"#);
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"4","ap":"115"}}"#);
    // 4 * 115 - 1 * 100: the order read showed two of these three first, and announced none.
    assert_eq!(h.fills(), vec![(100.0, 10.0), (120.0, 30.0)]);
}

#[test]
fn overflowing_average_cannot_replace_a_trusted_rest_quote_basis() {
    let mut h = Harness::new();
    h.seed();
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"1","ap":"100"}}"#);
    assert_eq!(h.fills(), [(100.0, 10.0)]);
    h.reply("/openOrders", r#"{"code":"0","data":[{"orderId":2334151155877155281,"type":"LIMIT","side":"BUY","status":"PART_FILLED","action":"OPEN","price":100,"origQty":100,"executedQty":30,"avgPrice":110}]}"#);
    assert_eq!(h.e.store().orders()[0].filled, 30.0);
    // Every input is finite, but 30 * 1e308 is not a usable quote anchor.
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"3","ap":"1e308"}}"#);
    h.no_trades_found();
    assert_eq!(h.fills(), [(0.0, 20.0)], "announced, without a price");
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"4","ap":"115"}}"#);
    assert_eq!(
        h.fills(),
        [(130.0, 10.0)],
        "the valid suffix keeps its trusted REST quote basis"
    );
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"4","ap":"115"}}"#);
    assert!(h.fills().is_empty());
}

#[test]
fn corrected_quote_at_a_delivered_endpoint_prices_the_next_suffix_once() {
    let mut h = Harness::new();
    h.seed();
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"1","l":"1","L":"100","ap":"1e308"}}"#);
    assert_eq!(
        h.fills(),
        [(100.0, 10.0)],
        "uniform execution evidence is independently valid"
    );
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"1","ap":"100"}}"#);
    assert!(
        h.fills().is_empty(),
        "quote correction cannot replay quantity"
    );
    let next = r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"2","ap":"110"}}"#;
    h.ws(next);
    assert_eq!(
        h.fills(),
        [(120.0, 10.0)],
        "the exact corrected endpoint proves the new suffix VWAP"
    );
    h.ws(next);
    assert!(h.fills().is_empty());
    assert_eq!(h.e.store().orders()[0].filled, 20.0);
}

const LOG_SECRET: &str = "audit-private-stream-secret";
const SIGNED_STREAM_URL: &str =
    "wss://fapiws.bitrue.com/stream?listenKey=futures-key&signature=audit-private-stream-signature";
fn assert_stream_notices_are_safe(h: &Harness) {
    for action in &h.actions {
        if let Action::Notice(notice) = action {
            // Debug covers every notice field, including structured venue errors.
            let text = format!("{notice:?}");
            for secret in [
                LOG_SECRET,
                SIGNED_STREAM_URL,
                "futures-key",
                "audit-private-stream-signature",
            ] {
                assert!(!text.contains(secret), "private data escaped in {notice:?}");
            }
        }
    }
}
#[test]
fn private_subscription_rejection_and_followup_failures_never_log_echoed_credentials() {
    for event in [
        "user_account_update",
        "user_order_update",
        "user_balance_update",
    ] {
        let mut h = Harness::new();
        h.seed();
        h.e.handle(h.now, Event::WsOpened { socket: h.private });
        h.collect();
        let rejected = serde_json::json!({"event":event,"status":"error","code":401,"apiKey":LOG_SECRET,"listenKey":"futures-key","url":SIGNED_STREAM_URL}).to_string();
        h.ws(&rejected);
        assert_stream_notices_are_safe(&h);
        assert!(h.actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { message, .. })) if message.contains("private subscription failed") && message.contains(event) && message.contains("code 401"))));
        h.private_retry(1_000.0);
        let request = h.take("listenKey");
        h.respond(
            request,
            &serde_json::json!({"code":401,"msg":format!("{LOG_SECRET} {SIGNED_STREAM_URL}")})
                .to_string(),
        );
        assert_stream_notices_are_safe(&h);
        // The listen key's own backoff: the stream itself failed once.
        h.private_retry(1_000.0);
        let request = h.take("listenKey");
        h.e.handle(
            h.now,
            Event::HttpFailed {
                request: request.id,
                error: SIGNED_STREAM_URL,
            },
        );
        h.collect();
        assert_stream_notices_are_safe(&h);
        assert!(h.actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { message, .. })) if message.contains("private stream") && message.contains("code 401"))));
    }
}
#[test]
fn an_untrusted_subscription_code_and_rejected_private_reads_are_not_echoed() {
    let mut h = Harness::new();
    let snapshot = h.take("/account");
    h.respond(
        snapshot,
        &serde_json::json!({"code":401,"msg":format!("{LOG_SECRET} {SIGNED_STREAM_URL}")})
            .to_string(),
    );
    let orders = h.take("/openOrders");
    h.e.handle(
        h.now,
        Event::HttpFailed {
            request: orders.id,
            error: SIGNED_STREAM_URL,
        },
    );
    h.collect();
    h.ws(&serde_json::json!({"event":"user_account_update","status":"error","code":SIGNED_STREAM_URL,"apiKey":LOG_SECRET}).to_string());
    assert_stream_notices_are_safe(&h);
    assert!(h.actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { message, .. })) if message.contains("account read failed") && message.contains("code 401"))));
}
#[test]
fn rest_ahead_of_delayed_stream_execution_does_not_consume_the_fill() {
    let mut h = Harness::new();
    h.seed();
    h.order(1, "PART_FILLED", "LIMIT", 110);
    assert_eq!(h.fills(), [(110.0, 10.0)]);
    h.reply(
        "/openOrders",
        &ORDER.replace("\"executedQty\":0", "\"executedQty\":20"),
    );
    assert_eq!(h.e.store().orders()[0].filled, 20.0);
    h.order(2, "PART_FILLED", "LIMIT", 112);
    h.order(2, "PART_FILLED", "LIMIT", 112);
    assert_eq!(h.fills(), [(112.0, 10.0)]);
    assert_eq!(h.e.store().orders()[0].filled, 20.0);
}

#[test]
fn a_gap_an_order_read_showed_is_priced_by_the_totals_and_late_rows_add_nothing() {
    let mut h = Harness::new();
    h.seed();
    let event = |z, last, price| {
        let average = 95 + z * 5;
        format!(
            r#"{{"e":"ORDER_TRADE_UPDATE","o":{{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"{z}","l":"{last}","L":"{price}","ap":"{average}"}}}}"#
        )
    };
    h.ws(&event(1, 1, 100));
    assert_eq!(h.fills(), [(100.0, 10.0)]);
    h.reply("/openOrders", r#"{"code":"0","data":[{"orderId":2334151155877155281,"type":"LIMIT","side":"BUY","status":"PART_FILLED","action":"OPEN","price":100,"origQty":100,"executedQty":30,"avgPrice":110}]}"#);
    h.ws(&event(3, 1, 120));
    h.ws(&event(3, 1, 120));
    assert_eq!(
        h.fills(),
        [(110.0, 10.0), (120.0, 10.0)],
        "L prices its own quantity, and 3 * 110 - 100 - 120 the one before it"
    );
    h.ws(&event(2, 1, 110));
    h.ws(&event(2, 1, 110));
    h.ws(&event(1, 1, 100));
    assert!(h.fills().is_empty(), "announced exactly once");
    assert_eq!(h.e.store().orders()[0].filled, 30.0);
    h.ws(&event(4, 1, 130));
    assert_eq!(h.fills(), [(130.0, 10.0)]);
}
#[test]
fn an_unusable_last_quantity_still_announces_the_fill_once() {
    for last in ["0", "-1", "999"] {
        let mut h = Harness::new();
        h.seed();
        let event = |last: &str| {
            format!(
                r#"{{"e":"ORDER_TRADE_UPDATE","o":{{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"1","l":"{last}","L":"100"}}}}"#
            )
        };
        h.ws(&event(last));
        // Nothing says that L priced this quantity.
        h.no_trades_found();
        assert_eq!(h.fills(), [(0.0, 10.0)], "{last}");
        h.ws(&event(last));
        h.ws(&event("1"));
        assert!(h.fills().is_empty(), "{last}");
    }
}

#[test]
fn a_fill_whose_earlier_value_is_unknown_takes_the_average_and_the_next_is_exact() {
    let mut h = part_filled_without_an_average();
    h.ws(&averaged("TRADE", 4, "110"));
    h.ws(&averaged("TRADE", 4, "110"));
    assert!(h.fills().is_empty(), "its trades are looked up first");
    h.no_trades_found();
    assert_eq!(h.fills(), [(110.0, 10.0)]);
    // 5 * 112 - 4 * 110
    h.ws(&averaged("TRADE", 5, "112"));
    assert_eq!(h.fills(), [(120.0, 10.0)]);
}

#[test]
fn a_total_that_went_down_stays_refused_however_it_is_repeated() {
    let read = |average: u32| {
        format!(
            r#"{{"code":"0","data":[{{"orderId":2334151155877155281,"type":"LIMIT","side":"BUY","status":"PART_FILLED","action":"OPEN","price":200,"origQty":100,"executedQty":60,"avgPrice":{average}}}]}}"#
        )
    };
    for repeat in ["trade", "amend", "read", "corrected"] {
        let mut h = part_filled_without_an_average();
        h.ws(&averaged("TRADE", 5, "112"));
        h.no_trades_found();
        assert_eq!(h.fills(), [(112.0, 20.0)]);
        // 6 * 50 is less than the 5 * 112 before it, so 50 is no price either.
        h.ws(&averaged("TRADE", 6, "50"));
        h.no_trades_found();
        assert_eq!(h.fills(), [(0.0, 10.0)]);
        match repeat {
            "trade" => h.ws(&averaged("TRADE", 6, "50")),
            "amend" => h.ws(&averaged("NEW", 6, "50")),
            "read" => h.read_orders(&read(50)),
            _ => h.read_orders(&read(400)),
        }
        assert!(h.fills().is_empty(), "{repeat}");
        h.ws(&averaged("TRADE", 7, "100"));
        h.no_trades_found();
        assert_eq!(h.fills(), [(100.0, 10.0)], "{repeat}");
        // Both ends are trusted again: 8 * 101 - 7 * 100.
        h.ws(&averaged("TRADE", 8, "101"));
        assert_eq!(h.fills(), [(108.0, 10.0)], "{repeat}");
    }
}

#[test]
fn every_part_of_an_order_is_announced_once_whatever_shows_it_first() {
    let last = |z: u32, average: u32, price: u32| {
        format!(
            r#"{{"e":"ORDER_TRADE_UPDATE","o":{{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"{z}","l":"1","L":"{price}","ap":"{average}"}}}}"#
        )
    };
    // The frame for z=2 is lost: (3 * 110 - 100 - 120) / 1 prices it.
    let mut h = Harness::new();
    h.seed();
    h.ws(&last(1, 100, 100));
    assert_eq!(h.fills(), [(100.0, 10.0)]);
    h.ws(&last(3, 110, 120));
    assert_eq!(h.fills(), [(110.0, 10.0), (120.0, 10.0)]);
    h.ws(&last(2, 105, 110));
    assert!(h.fills().is_empty(), "late, and already announced");

    // Another kind of update shows z=5 first; the next trade announces both.
    h.ws(&averaged("AMENDMENT", 5, "116"));
    assert!(h.fills().is_empty());
    // 6 * 118 - 3 * 110 - 130 over the two before it.
    h.ws(&last(6, 118, 130));
    assert_eq!(h.fills(), [(124.0, 20.0), (130.0, 10.0)]);

    // An order read shows z=8 first, and its own update never comes.
    h.reply("/openOrders", r#"{"code":"0","data":[{"orderId":2334151155877155281,"type":"LIMIT","side":"BUY","status":"PART_FILLED","action":"OPEN","price":200,"origQty":100,"executedQty":80,"avgPrice":120}]}"#);
    assert!(h.fills().is_empty());
    // The end of the order shows the ninth: 9 * 122 - 6 * 118 over three.
    let end = averaged("CANCEL", 9, "122").replace("PART_FILLED", "CANCELED");
    h.ws(&end);
    h.ws(&end);
    h.ws(&last(9, 122, 131));
    assert_eq!(h.fills(), [(130.0, 30.0)]);
}

#[test]
fn an_order_whose_start_is_unknown_announces_only_what_its_row_proves() {
    let mut h = Harness::new();
    h.reply("/account", EMPTY);
    h.reply("/openOrders", r#"{"code":"0","data":[]}"#);
    // Two contracts may have filled before this session.
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":77,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"3","l":"1","L":"120","ap":"110"}}"#);
    assert_eq!(h.fills(), [(120.0, 10.0)]);
}

#[test]
fn a_first_sighting_announces_nothing_that_may_be_older_than_the_session() {
    let read = |id: &str| {
        format!(
            r#"{{"code":"0","data":[{{"orderId":{id},"type":"LIMIT","side":"BUY","status":"PART_FILLED","action":"OPEN","price":200,"origQty":100,"executedQty":30,"avgPrice":110}}]}}"#
        )
    };
    let id = "2334151155877155281";
    // The stream shows it before the first order read, or a later read does.
    for early in [true, false] {
        for fields in ["", r#","l":"0","L":"120""#, r#","l":"9","L":"120""#] {
            let mut h = Harness::new();
            h.reply("/account", EMPTY);
            if !early {
                h.reply("/openOrders", r#"{"code":"0","data":[]}"#);
                // Another order's trade has the list read again.
                h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":5,"S":"BUY","o":"LIMIT","x":"TRADE","X":"FILLED","q":"10","z":"1","l":"1","L":"90"}}"#);
                assert_eq!(h.fills(), [(90.0, 10.0)]);
                h.reply("/openOrders", &read(id));
                assert_eq!(h.e.store().order(id).unwrap().filled, 30.0);
            }
            let row = averaged("TRADE", 3, "110")
                .replace(r#""ap":"110""#, &format!(r#""ap":"110"{fields}"#));
            h.ws(&row);
            h.ws(&row);
            assert!(h.fills().is_empty(), "early={early} {fields}");
            if early {
                h.reply("/openOrders", &read(id));
                h.ws(&row);
                assert!(h.fills().is_empty(), "early={early} {fields}");
            }
            // It is the starting point: 4 * 115 - 3 * 110.
            h.ws(&averaged("TRADE", 4, "115"));
            assert_eq!(h.fills(), [(130.0, 10.0)], "early={early} {fields}");
        }
    }
    // A usable last quantity without its price: only that much, at the average.
    let mut h = Harness::new();
    h.ws(&averaged("TRADE", 3, "110").replace(r#""ap""#, r#""l":"1","ap""#));
    h.no_trades_found();
    assert_eq!(h.fills(), [(110.0, 10.0)]);
}

/// Three of ten filled before this session, listed without an average.
fn part_filled_without_an_average() -> Harness {
    let mut h = Harness::new();
    h.reply("/account", EMPTY);
    h.reply("/openOrders", r#"{"code":"0","data":[{"orderId":2334151155877155281,"type":"LIMIT","side":"BUY","status":"PART_FILLED","action":"OPEN","price":200,"origQty":100,"executedQty":30}]}"#);
    h
}

impl Harness {
    /// Bitrue lists the order as it is here, and has no trades of it for as long as anyone asks.
    fn no_trades_found(&mut self) {
        let order = self.e.store().orders()[0].clone();
        let list = format!(
            r#"{{"code":"0","data":[{{"orderId":{},"type":"LIMIT","side":"BUY","status":"PART_FILLED","action":"OPEN","price":{},"origQty":{},"executedQty":{}}}]}}"#,
            order.id, order.price, order.amount, order.filled
        );
        self.run(40_000.0, &gap::Venue::listing(list));
    }
    fn read_orders(&mut self, body: &str) {
        self.run(1_000.0, &gap::Venue::listing(body.to_owned()));
        self.ask();
        self.reply("/openOrders", body);
    }
}
fn averaged(kind: &str, z: u32, average: &str) -> String {
    format!(
        r#"{{"e":"ORDER_TRADE_UPDATE","o":{{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"{kind}","X":"PART_FILLED","q":"100","z":"{z}","ap":"{average}"}}}}"#
    )
}

#[test]
fn a_missing_last_quantity_never_prices_a_gap_with_the_last_price() {
    let mut h = Harness::new();
    h.seed();
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"1","l":"1","L":"100","ap":"100"}}"#);
    assert_eq!(h.fills(), [(100.0, 10.0)]);
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"3","L":"120"}}"#);
    h.no_trades_found();
    assert_eq!(
        h.fills(),
        [(0.0, 20.0)],
        "announced, but the last price does not price two executions"
    );
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"3","ap":"110","L":"120"}}"#);
    assert!(
        h.fills().is_empty(),
        "announced once, before its price came"
    );
    h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"PART_FILLED","q":"100","z":"5","ap":"114"}}"#);
    assert_eq!(
        h.fills(),
        [(120.0, 20.0)],
        "two cumulative quotes prove the interval VWAP: 5 * 114 - 3 * 110 over 2"
    );
}

#[test]
fn private_open_flaps_back_off_without_reusing_listen_keys() {
    let mut h = Harness::new();
    h.e.handle(h.now, Event::WsOpened { socket: h.private });
    h.collect();
    for nominal in [1000.0, 2000.0, 4000.0] {
        let old = h.private;
        h.e.handle(
            h.now,
            Event::WsClosed {
                socket: old,
                code: 1006,
            },
        );
        h.collect();
        let (timer, at) = h
            .actions
            .iter()
            .rev()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            })
            .unwrap();
        assert!((nominal * 0.75..=nominal).contains(&(at - h.now)));
        assert!(!h.pending.iter().any(|r| r.url.contains("listenKey")));
        h.now = at;
        h.e.handle(h.now, Event::TimerFired { timer });
        h.collect();
        let request = h.take("listenKey");
        assert_eq!(request.method, Method::Post);
        h.respond(request, r#"{"code":200,"data":{"listenKey":"new-key"}}"#);
        h.private = h
            .actions
            .iter()
            .rev()
            .find_map(|a| match a {
                Action::WsConnect {
                    socket,
                    channel: Some(SocketChannel::Private),
                    ..
                } => Some(*socket),
                _ => None,
            })
            .unwrap();
        assert_ne!(h.private, old);
        h.e.handle(h.now, Event::WsOpened { socket: h.private });
        h.collect();
    }
}

#[test]
fn currency_balances_keep_both_coins_and_failed_snapshots_preserve_them() {
    let mut h = Harness::new();
    h.reply("/account", r#"{"code":"0","data":{"account":[{"marginCoin":"USDT","totalEquity":100,"accountNormal":80,"accountLock":5,"sumOpenRealizedAmount":2,"positionVos":[]},{"marginCoin":"USDC","totalEquity":30,"accountNormal":20,"accountLock":3,"sumOpenRealizedAmount":4,"positionVos":[]}]}}"#);
    let coins = h.e.store().currency_balances().unwrap().to_vec();
    assert_eq!(coins.len(), 2);
    assert_eq!(coins[0].currency, "USDC");
    assert_eq!(coins[0].balance.total, 30.0);
    assert_eq!(coins[0].balance.used, 10.0);
    // Per-currency UPnL is the venue's sumOpenRealizedAmount, as TS publishes it.
    assert_eq!(coins[0].balance.upnl, 4.0);
    assert_eq!(coins[1].currency, "USDT");
    assert_eq!(h.e.store().balance().total, 100.0);
    h.fire_at(2_000.0);
    h.reply("/account", r#"{"code":"0","data":{"account":[{"marginCoin":"USDC","totalEquity":0,"accountNormal":0,"positionVos":null}]}}"#);
    assert_eq!(h.e.store().currency_balances().unwrap(), coins.as_slice());
    assert_eq!(h.e.store().balance().total, 100.0);
    h.fire_at(4_000.0);
    h.reply("/account", EMPTY);
    assert_eq!(h.e.store().currency_balances().unwrap().len(), 1);
    assert_eq!(h.e.store().currency_balances().unwrap()[0].currency, "USDT");
}

#[test]
fn leverage_less_flat_symbol_keeps_margin_and_can_accept_explicit_leverage() {
    let mut h = Harness::new();
    h.reply("/account", r#"{"code":"0","data":{"account":[{"marginCoin":"USDT","totalEquity":100,"accountNormal":80,"positionVos":[{"contractName":"E-BTC-USDT","positions":[{"side":"BUY","volume":0,"openPrice":0,"positionType":2}]}]}]}}"#);
    assert!(h.e.store().loaded().balance);
    let setting = h.e.store().setting("E-BTC-USDT").unwrap();
    assert_eq!(setting.leverage, 0.0);
    assert_eq!(setting.margin_type, Some(MarginType::Isolated));
    h.e.handle(
        h.now,
        Event::Command(Command::SetLeverage {
            command: 55,
            symbol: "E-BTC-USDT".into(),
            leverage: 8.0,
            side: None,
        }),
    );
    h.collect();
    h.reply("/level_edit", r#"{"code":"0","data":{}}"#);
    let setting = h.e.store().setting("E-BTC-USDT").unwrap();
    assert_eq!(setting.leverage, 8.0);
    assert_eq!(setting.margin_type, Some(MarginType::Isolated));
    h.reply("/account", r#"{"code":"0","data":{"account":[{"marginCoin":"USDT","totalEquity":100,"accountNormal":80,"positionVos":[{"contractName":"E-BTC-USDT","positions":[{"side":"BUY","volume":0,"openPrice":0,"leverageLevel":0,"positionType":2}]}]}]}}"#);
    assert_eq!(h.e.store().setting("E-BTC-USDT").unwrap().leverage, 8.0);
}

#[test]
fn failed_symbol_finishes_initial_order_sweep_and_retries_without_clearing_known_orders() {
    let markets = MARKET.trim_end_matches(']').to_owned()
        + r#",{"symbol":"E-ETH-USDT","pricePrecision":1,"multiplier":1,"minOrderVolume":1,"maxMarketVolume":10000,"status":1}]"#;
    let mut h = Harness::with_market(&markets);
    h.reply("/account", EMPTY);
    h.reply("/openOrders?contractName=E-BTC-USDT", ORDER);
    assert!(!h.e.store().loaded().orders);
    h.fire_at(400.0);
    h.reply(
        "/openOrders?contractName=E-ETH-USDT",
        r#"{"code":"-1","msg":"symbol unavailable"}"#,
    );
    assert!(h.e.store().loaded().orders);
    assert_eq!(h.e.store().orders().len(), 1);
    assert!(h.actions.iter().any(|a| matches!(
        a,
        Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent {
            level: safe_cex_engine::Level::Error,
            ..
        }))
    )));
    h.fire_retry(500.0);
    assert!(
        h.pending
            .iter()
            .any(|r| r.url.contains("/openOrders?contractName=E-ETH-USDT"))
    );
    assert!(h.e.store().loaded().orders);
}

#[test]
fn a_persistently_failing_symbol_backs_off_to_a_cap_and_resets_on_success() {
    const ETH: &str = "/openOrders?contractName=E-ETH-USDT";
    const BTC: &str = "/openOrders?contractName=E-BTC-USDT";
    const FAILED: &str = r#"{"code":"-1","msg":"symbol unavailable"}"#;
    let markets = MARKET.trim_end_matches(']').to_owned()
        + r#",{"symbol":"E-ETH-USDT","pricePrecision":1,"multiplier":1,"minOrderVolume":1,"maxMarketVolume":10000,"status":1}]"#;
    let mut h = Harness::with_market(&markets);
    h.reply("/account", EMPTY);
    h.reply(BTC, ORDER);
    h.fire_at(400.0);
    h.reply(ETH, FAILED);
    for delay in [
        500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0, 30_000.0, 30_000.0,
    ] {
        h.fire_retry(delay);
        h.reply(ETH, FAILED);
    }
    assert_eq!(h.e.store().orders().len(), 1);
    let errors = |h: &Harness| {
        h.actions
            .iter()
            .filter(|a| {
                matches!(a, Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { level: safe_cex_engine::Level::Error, message, .. })) if message.contains("E-ETH-USDT"))
            })
            .count()
    };
    assert_eq!(errors(&h), 1);

    // BTC keeps its normal cadence while ETH waits out its backoff.
    h.order(1, "NEW", "LIMIT", 100);
    h.reply(BTC, ORDER);
    assert!(!h.pending.iter().any(|r| r.url.contains(ETH)));

    h.fire_retry(30_000.0);
    h.reply(ETH, r#"{"code":"0","data":[]}"#);
    assert!(h.actions.iter().any(|a| matches!(
        a,
        Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { level: safe_cex_engine::Level::Info, message, .. })) if message.contains("E-ETH-USDT recovered")
    )));

    // A fresh failure after recovery starts again from the initial delay.
    h.reopen();
    h.reply("/account", EMPTY);
    h.reply(BTC, ORDER);
    h.fire_at(h.now + 200.0);
    h.reply(ETH, FAILED);
    h.fire_retry(500.0);
    assert!(h.pending.iter().any(|r| r.url.contains(ETH)));
    assert_eq!(errors(&h), 2);
}

#[test]
fn failed_symbol_order_read_retries_are_jittered() {
    const ETH: &str = "/openOrders?contractName=E-ETH-USDT";
    const FAILED: &str = r#"{"code":"-1","msg":"symbol unavailable"}"#;
    let markets = MARKET.trim_end_matches(']').to_owned()
        + r#",{"symbol":"E-ETH-USDT","pricePrecision":1,"multiplier":1,"minOrderVolume":1,"maxMarketVolume":10000,"status":1}]"#;
    let mut h = Harness::with_market(&markets);
    h.reply("/account", EMPTY);
    h.reply("/openOrders?contractName=E-BTC-USDT", ORDER);
    h.fire_at(400.0);
    h.reply(ETH, FAILED);
    let nominal = [500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0];
    let mut delays = Vec::new();
    for nominal in nominal {
        delays.push(h.fire_retry(nominal));
        h.reply(ETH, FAILED);
    }
    assert!(
        delays
            .iter()
            .zip(nominal)
            .any(|(delay, nominal)| *delay < nominal),
        "failed order reads must not retry in lockstep: {delays:?}"
    );
}

#[test]
fn documented_symbol_brackets_update_limits_without_guessing_account_leverage() {
    let mut h = Harness::new();
    h.reply("/account", EMPTY);
    for (data, expected) in [
        (
            r#"{"contractName":"E-BTC-USDT","brackets":[{"initialLeverage":"125"},{"initialLeverage":50}]}"#,
            125.0,
        ),
        (
            r#"[{"contractName":"E-ETH-USDT","brackets":[{"initialLeverage":100}]},{"contractName":"E-BTC-USDT","brackets":[{"initialLeverage":75}]}]"#,
            75.0,
        ),
    ] {
        h.e.handle(
            h.now,
            Event::Command(Command::FetchMaxLeverage {
                command: 51,
                symbol: "E-BTC-USDT".into(),
            }),
        );
        h.collect();
        h.reply(
            "/leverageBracket?contractName=E-BTC-USDT",
            &format!(r#"{{"code":"0","data":{data}}}"#),
        );
        assert_eq!(
            h.e.store()
                .market("E-BTC-USDT")
                .unwrap()
                .limits
                .leverage
                .max,
            expected
        );
        assert!(h.e.store().setting("E-BTC-USDT").is_none());
        assert!(h.actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 51, result: v }) if v.parse::<f64>().ok() == Some(expected))));
    }
    for malformed in [
        r#"{"code":"0","data":{"contractName":"E-ETH-USDT","brackets":[{"initialLeverage":125}]}}"#,
        r#"{"code":"0","data":{"contractName":"E-BTC-USDT","brackets":[{"initialLeverage":0}]}}"#,
        r#"{"code":"0","data":{"contractName":"E-BTC-USDT","brackets":[{"initialLeverage":50},{}]}}"#,
        r#"{"code":"0","data":{"contractName":"E-BTC-USDT","brackets":null}}"#,
        r#"{"code":"0","data":{"contractName":"E-BTC-USDT","brackets":[]}}"#,
        r#"{"code":"0","data":{"contractName":"E-BTC-USDT","brackets":[{"initialLeverage":126}]}}"#,
        r#"{"code":"0","data":{"contractName":"E-BTC-USDT","brackets":[{"initialLeverage":5.5}]}}"#,
        r#"{"code":"-1","msg":"denied"}"#,
    ] {
        h.e.handle(
            h.now,
            Event::Command(Command::FetchMaxLeverage {
                command: 52,
                symbol: "E-BTC-USDT".into(),
            }),
        );
        h.collect();
        h.reply("/leverageBracket?contractName=E-BTC-USDT", malformed);
        assert_eq!(
            h.e.store()
                .market("E-BTC-USDT")
                .unwrap()
                .limits
                .leverage
                .max,
            75.0
        );
        assert!(
            h.actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 52, .. })))
        );
    }
    h.e.handle(
        h.now,
        Event::Command(Command::SetLeverage {
            command: 53,
            symbol: "E-BTC-USDT".into(),
            leverage: 76.0,
            side: None,
        }),
    );
    h.collect();
    assert!(!h.pending.iter().any(|r| r.url.ends_with("/level_edit")));
}

#[test]
fn failed_bracket_transport_reports_error_and_retains_market_bound() {
    let mut h = Harness::new();
    h.e.handle(
        h.now,
        Event::Command(Command::FetchMaxLeverage {
            command: 61,
            symbol: "E-BTC-USDT".into(),
        }),
    );
    h.collect();
    for _ in 0..4 {
        let request = h.take("/leverageBracket");
        h.e.handle(
            h.now,
            Event::HttpFailed {
                request: request.id,
                error: "connection lost",
            },
        );
        h.collect();
    }
    assert_eq!(
        h.e.store()
            .market("E-BTC-USDT")
            .unwrap()
            .limits
            .leverage
            .max,
        100.0
    );
    assert!(
        h.actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 61, .. })))
    );
}

#[test]
fn leverage_bracket_failures_never_echo_private_transport_or_response_diagnostics() {
    for transport_failure in [true, false] {
        let mut h = Harness::new();
        h.seed();
        let before =
            h.e.store()
                .market("E-BTC-USDT")
                .unwrap()
                .limits
                .leverage
                .max;
        h.e.handle(
            h.now,
            Event::Command(Command::FetchMaxLeverage {
                command: 62,
                symbol: "E-BTC-USDT".into(),
            }),
        );
        h.collect();
        if transport_failure {
            let error = format!("provider rejected {LOG_SECRET} at {SIGNED_STREAM_URL}");
            // The safe GET retries three times before the terminal account error.
            for _ in 0..4 {
                let request = h.take("/leverageBracket?contractName=E-BTC-USDT");
                h.e.handle(
                    h.now,
                    Event::HttpFailed {
                        request: request.id,
                        error: &error,
                    },
                );
                h.collect();
                assert_stream_notices_are_safe(&h);
            }
        } else {
            let request = h.take("/leverageBracket?contractName=E-BTC-USDT");
            let body = serde_json::json!({
                "code": 401,
                "msg": format!("{LOG_SECRET} {SIGNED_STREAM_URL}"),
                "apiKey": LOG_SECRET,
            })
            .to_string();
            h.e.handle(
                h.now,
                Event::HttpResponse {
                    request: request.id,
                    response: Response {
                        status: 403,
                        headers: "",
                        body: &body,
                    },
                },
            );
            h.collect();
        }
        assert_stream_notices_are_safe(&h);
        let completions = h
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::Notice(Notice::CommandFailed { command: 62, error }) => {
                    Some(error.legacy_text())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            completions[0],
            if transport_failure {
                "Bitrue leverage bracket read failed"
            } else {
                "Bitrue leverage bracket read failed (code 401)"
            }
        );
        assert!(
            !h.pending
                .iter()
                .any(|request| request.url.contains("/leverageBracket"))
        );
        assert_eq!(
            h.e.store()
                .market("E-BTC-USDT")
                .unwrap()
                .limits
                .leverage
                .max,
            before
        );
    }
}

#[test]
fn shared_leverage_snapshot_failures_report_each_owner_before_done_without_broadcast_log() {
    for malformed in [false, true] {
        let mut h = Harness::new();
        h.seed();
        for command in [91, 92] {
            h.e.handle(
                h.now,
                Event::Command(Command::FetchLeverage {
                    command,
                    symbol: "E-BTC-USDT".into(),
                }),
            );
            h.collect();
        }
        let snapshot = h.take("/account");
        h.actions.clear();
        if malformed {
            h.respond(snapshot, r#"{"code":"0","data":{"account":[]}}"#);
        } else {
            exhaust_snapshot_transport(&mut h, snapshot);
        }
        h.fire_at(h.now);
        let expected = if malformed {
            "Malformed Bitrue account snapshot; retaining previous state"
        } else {
            "Bitrue account read failed"
        };
        let errors: Vec<_> = h
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::CommandError { command, message }) => {
                    Some((*command, message.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(errors, [(91, expected), (92, expected)]);
        for owner in [91, 92] {
            let error=h.actions.iter().position(|a| matches!(a,Action::Notice(Notice::CommandError{command,..}) if *command==owner)).unwrap();
            let done=h.actions.iter().position(|a| matches!(a,Action::Notice(Notice::CommandFailed{command,..}) if *command==owner)).unwrap();
            assert!(error < done);
        }
        assert!(
            !h.actions
                .iter()
                .any(|a| matches!(a,Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { message, .. })) if message==expected))
        );
    }
}

#[test]
fn background_snapshot_failures_keep_ordinary_diagnostics_without_command_ownership() {
    for malformed in [false, true] {
        let mut h = Harness::new();
        let snapshot = h.take("/account");
        h.actions.clear();
        if malformed {
            h.respond(snapshot, r#"{"code":"0","data":{"account":[]}}"#);
        } else {
            exhaust_snapshot_transport(&mut h, snapshot);
        }
        assert!(
            !h.actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandError { .. })))
        );
        let expected = if malformed {
            "Malformed Bitrue account snapshot; retaining previous state"
        } else {
            "Bitrue account read failed"
        };
        assert_eq!(h.actions.iter().filter(|a| matches!(a,Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { level: safe_cex_engine::Level::Error, message, .. })) if message==expected)).count(),1);
    }
}

fn exhaust_snapshot_transport(h: &mut Harness, mut snapshot: HttpRequest) {
    for attempt in 0..4 {
        h.e.handle(
            h.now,
            Event::HttpFailed {
                request: snapshot.id,
                error: "snapshot transport failed",
            },
        );
        h.collect();
        if attempt < 3 {
            assert!(!h.actions.iter().any(|a| matches!(
                a,
                Action::Notice(
                    Notice::CommandError { .. }
                        | Notice::CommandDone { .. }
                        | Notice::CommandFailed { .. }
                )
            )));
            snapshot = h.take("/account");
        }
    }
}

fn drain<V: safe_cex_engine::Venue>(
    engine: &mut Engine<V>,
    now: f64,
) -> std::vec::IntoIter<Action> {
    safe_cex_engine::test_support::prepared_actions(engine, now).into_iter()
}

// Drive the actual account loop through slow/fast updates, a parked stale callback,
// and a resumed read. Other timers are deliberately not fired.
fn policy_poll_read<V: safe_cex_engine::Venue>(
    engine: &mut safe_cex_engine::Engine<V>,
    now: f64,
    endpoint: &str,
) -> (f64, Vec<safe_cex_engine::HttpRequest>) {
    use safe_cex_engine::{Action, Event};
    drain(engine, now).for_each(drop);
    engine.handle(
        now,
        Event::PollScaleChanged {
            scale: 60_000.0 / POLL_MS,
        },
    );
    let slow: Vec<_> = drain(engine, now)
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
    let fast: Vec<_> = drain(engine, now + 1.0)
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
    let paused: Vec<_> = drain(engine, now + 2.0).collect();
    assert!(
        paused
            .iter()
            .any(|a| matches!(a, Action::ClearTimer { timer } if *timer == fast[0].0))
    );
    assert!(!paused.iter().any(|a| matches!(a, Action::SetTimer { .. })));
    engine.handle(now + 1_501.0, Event::TimerFired { timer: fast[0].0 });
    assert!(!drain(engine, now + 1_501.0).any(|a| matches!(a, Action::Http(_))));
    engine.handle(
        now + 90_000.0,
        Event::PollScaleChanged {
            scale: 1_500.0 / POLL_MS,
        },
    );
    let resumed: Vec<_> = drain(engine, now + 90_000.0)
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
    let reads: Vec<_> = drain(engine, now + 91_500.0)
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
    assert!(!drain(engine, completed_at).any(|a| matches!(a, Action::SetTimer { .. })));
    (completed_at, reads)
}

fn policy_poll_after_completion<V: safe_cex_engine::Venue>(
    engine: &mut safe_cex_engine::Engine<V>,
    now: f64,
) {
    use safe_cex_engine::{Action, Event};
    // A response may schedule an ordinary repair/deadline, but the parked poll
    // itself must still be registered and adopt this newest policy.
    drain(engine, now).for_each(drop);
    engine.handle(
        now,
        Event::PollScaleChanged {
            scale: 30_000.0 / POLL_MS,
        },
    );
    let times: Vec<_> = drain(engine, now)
        .filter_map(|a| match a {
            Action::SetTimer { at_ms, .. } => Some(at_ms),
            _ => None,
        })
        .collect();
    assert_eq!(times, vec![now + 30_000.0]);
}

#[test]
fn recurring_account_poll_obeys_live_policy_and_completion() {
    let mut h = Harness::new();
    h.seed();
    let engine = &mut h.e;
    let (now, mut reads) = policy_poll_read(engine, 0.0, "/account");
    for _ in 0..12 {
        if reads.is_empty() {
            break;
        }
        for r in reads {
            let body = EMPTY;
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
        reads = drain(engine, now)
            .filter_map(|a| match a {
                safe_cex_engine::Action::Http(r) => Some(r),
                _ => None,
            })
            .collect();
    }
    assert!(reads.is_empty(), "account cycle must complete");
    policy_poll_after_completion(engine, now);
}

#[test]
fn uncached_stream_condition_discriminators_precede_execution_kind() {
    use serde_json::json;
    for (execution, trigger, conditional, expected) in [
        ("MARKET", json!(1), true, OrderType::StopLoss),
        ("LIMIT", json!("2"), true, OrderType::TakeProfit),
        ("MARKET", json!(1), false, OrderType::Market),
        ("LIMIT", json!(2), false, OrderType::Limit),
        ("MARKET", json!(3), true, OrderType::Market),
    ] {
        let mut h = Harness::new();
        h.reply("/account", EMPTY);
        h.reply("/openOrders", r#"{"code":"0","data":[]}"#);
        h.ws(&json!({"e":"ORDER_TRADE_UPDATE","o":{
            "s":"E_BTCUSDT","i":"uncached","S":"SELL","o":execution,
            "x":"NEW","X":"NEW","q":"100","z":"0","p":"100",
            "conditionOrder":conditional,"triggerType":trigger,
            "triggerPrice":"90","triggerPriceType":1,"open":"OPEN"
        }})
        .to_string());
        let order =
            h.e.store()
                .orders()
                .iter()
                .find(|o| o.id == "uncached")
                .unwrap();
        assert_eq!(order.kind, expected);
        assert_eq!(
            order.price,
            if matches!(expected, OrderType::StopLoss | OrderType::TakeProfit) {
                90.0
            } else {
                100.0
            }
        );
        assert_eq!(order.amount, 100.0);
        assert_eq!(order.filled, 0.0);
        assert!(
            !order.reduce_only,
            "classification cannot invent closing provenance"
        );
        assert_eq!(order.parent_id, None);
    }
}

#[test]
fn unidentified_malformed_children_keep_cached_protection_while_valid_peers_commit() {
    use serde_json::json;
    for missing in [true, false] {
        let mut h = Harness::new();
        h.reply("/account", EMPTY);
        let mut payload = json!({"code":"0","data":[
            {"orderId":"parent","type":"LIMIT","side":"BUY","status":"NEW",
             "action":"OPEN","price":100,"origQty":100,"executedQty":0,
             "childOrders":[{"orderId":"child","type":"MARKET","conditionOrder":true,
                 "triggerType":1,"triggerPrice":90,"triggerPriceType":1,"side":"BUY",
                 "status":"NEW","action":"OPEN","origQty":100,"executedQty":0}]},
            {"orderId":"peer","type":"LIMIT","side":"SELL","status":"NEW",
             "action":"OPEN","price":120,"origQty":100,"executedQty":0}
        ]});
        h.reply("/openOrders", &payload.to_string());
        let parent = h.e.store().order("parent").unwrap().clone();
        let child = h.e.store().order("child").unwrap().clone();
        assert_eq!(child.parent_id.as_deref(), Some("parent"));
        assert_eq!(child.kind, OrderType::StopLoss);
        assert_eq!(child.side, OrderSide::Sell);
        assert!(child.reduce_only);
        let damaged = payload["data"][0]["childOrders"][0]
            .as_object_mut()
            .unwrap();
        if missing {
            damaged.remove("orderId");
        } else {
            damaged.insert("orderId".into(), json!(""));
        }
        payload["data"][1]["price"] = json!(121);
        h.reread(None, Some(&payload.to_string()));
        assert_eq!(
            h.e.store().order("parent"),
            Some(&parent),
            "missing={missing}"
        );
        assert_eq!(
            h.e.store().order("child"),
            Some(&child),
            "missing={missing}"
        );
        assert_eq!(
            h.e.store().order("peer").unwrap().price,
            121.0,
            "missing={missing}"
        );
    }
}

#[test]
fn a_refused_key_ends_the_start_with_the_reason() {
    let mut h = Harness::new();
    let snapshot = h.take("/account");
    h.respond(snapshot, r#"{"code":-2015,"msg":"Invalid API-key"}"#);
    assert!(h.actions.iter().any(|a| matches!(
        a,
        Action::Notice(safe_cex_engine::Notice::StartupFailed { .. })
    )));
}

/// TEAL-933: a whole pass reads one market at a time, so the held ones are listed first.
#[test]
fn a_reopened_stream_lists_orders_of_held_markets_first() {
    let other = MARKET.replace("E-BTC-USDT", "E-AAA-USDT");
    let both = format!(
        "{},{}",
        other.trim_end_matches(']'),
        MARKET.trim_start_matches('[')
    );
    let mut h = Harness::with_market(&both);
    h.reply("/account", POSITION);
    assert_eq!(h.e.store().positions().len(), 1);
    h.opening_orders = false;
    let first = h.take("/openOrders");
    assert!(first.url.contains("AAA"), "catalogue order: {}", first.url);
    h.respond(first, NONE);
    // The position arrived meanwhile, so its market is next.
    h.fire_at(h.now + 200.0);
    let held = h.take("/openOrders");
    assert!(held.url.contains("BTC"), "{}", held.url);
    h.respond(held, ORDER);
    h.fire_at(h.now + 200.0);
    h.reply("/openOrders", NONE);
    assert!(h.e.store().loaded().orders);

    h.reopen();
    let first = h.take("/openOrders");
    assert!(first.url.contains("BTC"), "{}", first.url);
}

const CONDITIONAL: &str = r#"{"code":"0","data":[{"orderId":"stop","clientOrderId":"stop-client","type":"MARKET","conditionOrder":true,"triggerType":1,"triggerPrice":90,"side":"SELL","status":"NEW","action":"CLOSE","price":0,"origQty":100,"executedQty":0}]}"#;
const NONE: &str = r#"{"code":"0","data":[]}"#;

fn covered(h: &mut Harness) -> bool {
    sections(h.e.snapshot_frame(h.now)).any(|(kind, _)| kind == section::ORDERS_READ_TOKEN)
}
/// A loaded account with a causal ask out for its market.
fn asked() -> Harness {
    let mut h = Harness::new();
    h.reply("/account", EMPTY);
    h.reply("/openOrders", NONE);
    assert!(!covered(&mut h));
    h.ask();
    h
}
impl Harness {
    fn ask(&mut self) {
        self.e.handle(
            self.now,
            Event::Command(safe_cex_engine::Command::Venue {
                command: 900,
                action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
                    symbols: Some(vec!["E-BTC-USDT".into()]),
                    token: "01234567-89ab-4def-8123-456789abcdef-000000000001".into(),
                },
            }),
        );
        self.collect();
    }
}
#[test]
fn a_markets_open_orders_with_its_conditionals_answer_a_causal_ask() {
    let mut h = asked();
    assert!(!covered(&mut h));
    h.reply("/openOrders", CONDITIONAL);
    assert_eq!(h.e.store().order("stop").unwrap().kind, OrderType::StopLoss);
    assert!(covered(&mut h));
}
#[test]
fn a_failed_or_partly_unreadable_order_read_never_covers() {
    let bad = CONDITIONAL.replace(r#""origQty":100"#, r#""origQty":{}"#);
    for body in [r#"{"code":"-1","msg":"unavailable"}"#, "{}", bad.as_str()] {
        let mut h = asked();
        h.reply("/openOrders", body);
        assert!(!covered(&mut h), "{body}");
    }
}
/// The list is behind what the stream already said, so its absences prove nothing either.
#[test]
fn a_list_behind_the_stream_never_covers() {
    let partly = ORDER
        .replace(r#""status":"NEW""#, r#""status":"PART_FILLED""#)
        .replace(r#""executedQty":0"#, r#""executedQty":40"#);
    // The stream counts contracts, ten of the list's units each.
    for (filled, status, current) in [(10, "FILLED", NONE), (4, "PART_FILLED", partly.as_str())] {
        for (body, covers) in [(ORDER, false), (current, true)] {
            let mut h = Harness::new();
            h.reply("/account", EMPTY);
            h.reply("/openOrders", ORDER);
            h.order(filled, status, "LIMIT", 100);
            // The fill's own read, so the next one belongs to the ask.
            h.reply("/openOrders", current);
            h.ask();
            h.reply("/openOrders", body);
            assert_eq!(covered(&mut h), covers, "{status} {body}");
            let live = h.e.store().orders().iter();
            let live: Vec<f64> = live
                .filter(|o| o.status == OrderStatus::Open)
                .map(|o| o.filled)
                .collect();
            let known: &[f64] = if filled == 10 { &[] } else { &[40.0] };
            assert_eq!(live, known, "{status} {body}");
        }
    }
}
#[test]
fn an_order_placed_after_the_read_went_out_is_covered_only_by_the_next_read() {
    let mut h = asked();
    h.order(0, "NEW", "LIMIT", 100);
    h.reply("/openOrders", NONE);
    assert!(!covered(&mut h));
    assert_eq!(h.e.store().orders().len(), 1);
    h.fire_at(h.now + 500.0);
    h.reply("/openOrders", ORDER);
    assert!(covered(&mut h));
}

/// TEAL-1296: a position message the SDK cannot decode is an update it lost.
#[test]
fn an_account_update_has_the_list_read_again_even_when_it_cannot_be_decoded() {
    for event in [
        r#"{"e":"ACCOUNT_UPDATE"}"#,
        r#"{"e":"ACCOUNT_UPDATE","status":1}"#,
    ] {
        let mut h = Harness::new();
        h.seed();
        assert!(h.e.store().positions_complete());
        h.ws(event);
        assert!(!h.e.store().positions_complete(), "{event}");
        h.fire_at(h.now + 350.0);
        h.reply("/account", POSITION);
        assert_eq!(h.e.store().positions().len(), 1);
        assert!(h.e.store().positions_complete(), "{event}");
    }
}

/// TEAL-1447: what happened while the account stream was down.
mod gap {
    use super::*;
    use safe_cex_engine::LogEvent;
    const ID: &str = "2334151155877155281";
    const ACCEPTED: &str = r#"{"code":"0","data":{"orderId":2334151155877155281}}"#;
    const KEY_REFUSED: &str = r#"{"code":503,"msg":"SERVICE_ERROR"}"#;

    /// Bitrue's answers: `list` for BTC's open orders (other markets have none), `order` for one order, `trades` for its trades.
    #[derive(Clone)]
    pub(super) struct Venue {
        list: String,
        order: String,
        trades: String,
        /// Every trade by time: answers `myTrades` page by page, the newest first or the oldest.
        book: Vec<(u64, String)>,
        newest: bool,
        /// The answer to every read of orders and trades instead, as `(status, body)`.
        refused: Option<(u16, &'static str)>,
        account: &'static str,
        key: &'static str,
        /// To a placement or a cancel.
        write: &'static str,
        /// Bitrue's clock against this computer's.
        ahead: f64,
        /// The answer to a read of its clock instead, as `(status, body)`.
        clock: Option<(u16, &'static str)>,
    }
    impl Default for Venue {
        fn default() -> Self {
            Self {
                list: NONE.into(),
                order: r#"{"code":"-2013","msg":"Order does not exist"}"#.into(),
                trades: NONE.into(),
                book: Vec::new(),
                newest: false,
                refused: None,
                account: EMPTY,
                key: r#"{"code":200,"data":{"listenKey":"next-key"}}"#,
                write: ACCEPTED,
                ahead: 0.0,
                clock: None,
            }
        }
    }
    impl Venue {
        pub(super) fn listing(list: String) -> Self {
            Self {
                list,
                ..Self::default()
            }
        }
        /// The order asked for, or one of the book that filled whole.
        fn order(&self, url: &str) -> String {
            let Some((_, id)) = url.split_once("orderId=") else {
                return String::new();
            };
            let id = id.split('&').next().unwrap();
            let own = self.book.iter().filter(|(_, row)| row.contains(id));
            if self.order.contains(id) || own.clone().count() == 0 {
                return self.order.clone();
            }
            let filled: u32 = own
                .map(|(_, row)| {
                    let (_, qty) = row.split_once(r#""qty":"#).unwrap();
                    qty.split(',').next().unwrap().parse::<u32>().unwrap() * 10
                })
                .sum();
            row("FILLED", filled).replace(ID, id)
        }
        fn trades(&self, url: &str) -> String {
            if self.book.is_empty() {
                return self.trades.clone();
            }
            let bound = |name: &str| {
                let (_, rest) = url.split_once(name)?;
                rest.split('&').next()?.parse::<u64>().ok()
            };
            let from = bound("startTime=").unwrap_or(0);
            let to = bound("endTime=").unwrap_or(u64::MAX);
            let mut rows: Vec<_> = (self.book.iter())
                .filter(|(time, _)| (from..=to).contains(time))
                .map(|(_, row)| row.as_str())
                .collect();
            if self.newest {
                rows.reverse();
            }
            rows.truncate(1_000);
            format!(r#"{{"code":"0","data":[{}]}}"#, rows.join(","))
        }
    }
    const DAY: u64 = 1_700_000_000_000;
    fn trade(id: usize, order: &str, side: &str, qty: u32, price: u32, time: u64) -> (u64, String) {
        let amount = qty * 10 * price;
        let row = format!(
            r#"{{"tradeId":{id},"price":{price},"qty":{qty},"amount":{amount},"contractName":"E-BTC-USDT","side":"{side}","fee":"0.1","bidId":{},"askId":{},"ctime":{time}}}"#,
            if side == "BUY" { order } else { "77" },
            if side == "BUY" { "78" } else { order },
        );
        (time, row)
    }
    fn row(status: &str, filled: u32) -> String {
        format!(
            r#"{{"code":"0","data":[{{"orderId":{ID},"contractName":"E-BTC-USDT","type":"LIMIT","side":"BUY","status":"{status}","action":"OPEN","price":100,"origQty":100,"executedQty":{filled}}}]}}"#
        )
    }
    /// The first `count` of [`trades`] moved to before the session, which starts at 0.
    fn before(trades: &str, count: usize) -> String {
        (0..count).fold(trades.to_owned(), |trades, i| {
            let time = 1_678_426_306_000_u64 + i as u64;
            trades.replace(&format!(r#""ctime":{time}"#), r#""ctime":-9"#)
        })
    }
    /// `(contracts, price)` in the order they traded; a contract is ten coins here.
    fn trades(rows: &[(u32, u32)]) -> String {
        let rows: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(i, (qty, price))| {
                let (id, amount, time) = (i + 9, qty * 10 * price, 1_678_426_306_000_u64 + i as u64);
                format!(
                    r#"{{"tradeId":{id},"price":{price},"qty":{qty},"amount":{amount},"contractName":"E-BTC-USDT","side":"BUY","fee":"0.1","bidId":{ID},"askId":77,"ctime":{time}}}"#
                )
            })
            .rev()
            .collect();
        format!(r#"{{"code":"0","data":[{}]}}"#, rows.join(","))
    }
    impl Harness {
        /// Answers every request as `venue` does and fires every timer, for `ms`. Returns the paths.
        pub(super) fn run(&mut self, ms: f64, venue: &Venue) -> Vec<String> {
            let until = self.now + ms;
            self.pinged = self.pinged.max(self.now);
            let mut asked = Vec::new();
            loop {
                let held = self.held;
                let answers = |r: &HttpRequest| !held.is_some_and(|path| r.url.contains(path));
                while let Some(at) = self.pending.iter().position(answers) {
                    let request = self.pending.remove(at);
                    let url = request.url.to_string();
                    let btc = url.contains("E-BTC-USDT");
                    let time = format!(
                        r#"{{"serverTime":{},"timezone":"China Standard Time"}}"#,
                        self.now + venue.ahead
                    );
                    let answer = [
                        (
                            "/v1/time",
                            venue.clock.map_or(time.as_str(), |(_, body)| body),
                        ),
                        ("listenKey", venue.key),
                        ("/openOrders", if btc { &venue.list } else { NONE }),
                        ("/v2/order?", &venue.order(&url)),
                        ("/myTrades", &venue.trades(&url)),
                        ("/v2/order", venue.write),
                        ("/v2/cancel", venue.write),
                        ("/account", venue.account),
                    ];
                    let (_, body) = answer.iter().find(|(path, _)| url.contains(path)).unwrap();
                    let read = ["/openOrders", "/v2/order?", "/myTrades"];
                    let read = read.iter().any(|path| url.contains(path));
                    let clock = venue.clock.filter(|_| url.contains("/v1/time"));
                    asked.push(url);
                    match venue.refused.filter(|_| read).or(clock) {
                        Some((status, body)) => self.respond_with(status, request, body),
                        None => self.respond(request, body),
                    }
                }
                self.open_new_stream();
                if self.pending.iter().any(answers) {
                    continue;
                }
                let cleared: Vec<_> = (self.actions.iter())
                    .filter_map(|a| match a {
                        Action::ClearTimer { timer } => Some(*timer),
                        _ => None,
                    })
                    .collect();
                self.actions.retain(|a| match a {
                    Action::ClearTimer { .. } | Action::WsSend { .. } => false,
                    Action::SetTimer { timer, .. } => !cleared.contains(timer),
                    _ => true,
                });
                let next = self
                    .actions
                    .iter()
                    .enumerate()
                    .filter_map(|(i, a)| match a {
                        Action::SetTimer { timer, at_ms } if *at_ms <= until => {
                            Some((i, *timer, *at_ms))
                        }
                        _ => None,
                    });
                let next = next.min_by(|a, b| a.2.total_cmp(&b.2));
                // Bitrue's pings keep an open stream alive.
                let ping = self.pinged.max(0.0) + 5_000.0;
                if ping <= next.map_or(until, |(_, _, at)| at).min(until) {
                    self.pinged = ping;
                    self.now = self.now.max(ping);
                    let socket = self.private;
                    let text = r#"{"event":"ping","ts":"1"}"#;
                    self.e.handle(self.now, Event::WsMessage { socket, text });
                    self.collect();
                    continue;
                }
                let Some((i, timer, at)) = next else {
                    self.now = until;
                    return asked;
                };
                self.actions.remove(i);
                self.now = self.now.max(at);
                self.e.handle(self.now, Event::TimerFired { timer });
                self.collect();
            }
        }
        fn open_new_stream(&mut self) {
            let new = self.actions.iter().rev().find_map(|a| match a {
                Action::WsConnect { socket, url, .. } if url.contains("listenKey") => Some(*socket),
                _ => None,
            });
            if let Some(socket) = new.filter(|new| *new != self.private) {
                self.private = socket;
                self.e.handle(self.now, Event::WsOpened { socket });
                self.collect();
            }
        }
        fn command(&mut self, command: Command) {
            self.e.handle(self.now, Event::Command(command));
            self.collect();
        }
        fn drop_stream(&mut self) {
            let socket = self.private;
            self.e
                .handle(self.now, Event::WsClosed { socket, code: 1006 });
            self.collect();
        }
        fn announced(&mut self) -> Vec<(f64, f64)> {
            self.fills()
        }
        fn not_known(&self) -> Vec<&LogEvent> {
            let notices = self.actions.iter().filter_map(|a| match a {
                Action::Notice(Notice::Event(event)) => Some(event),
                _ => None,
            });
            notices
                .filter(|event| event.code == "order.partially_filled")
                .collect()
        }
    }
    /// A quiet account with one resting order of ten contracts, its stream up.
    fn resting() -> Harness {
        let mut h = Harness::new();
        h.seed();
        let venue = Venue {
            list: ORDER.into(),
            ..Venue::default()
        };
        h.run(1_000.0, &venue);
        assert_eq!(h.e.store().orders().len(), 1);
        assert!(h.announced().is_empty());
        h
    }

    /// BTC behind `count` other markets.
    fn many_markets(count: usize, streaming: bool) -> Harness {
        let markets: Vec<_> = (0..count)
            .map(|i| MARKET.replace("E-BTC-USDT", &format!("E-A{i:02}-USDT")))
            .map(|market| market.trim_matches(['[', ']']).to_owned())
            .chain([MARKET.trim_matches(['[', ']']).to_owned()])
            .collect();
        Harness::build(&format!("[{}]", markets.join(",")), streaming)
    }

    #[test]
    fn a_whole_fill_in_the_gap_is_announced_once_trade_by_trade() {
        let mut h = resting();
        h.drop_stream();
        let venue = Venue {
            order: row("FILLED", 100),
            trades: trades(&[(4, 101), (6, 103)]),
            ..Venue::default()
        };
        h.run(5_000.0, &venue);
        assert_eq!(h.announced(), [(101.0, 40.0), (103.0, 60.0)]);
        assert!(h.not_known().is_empty());
        // The stream repeats the last trade late.
        h.order_z = 4;
        h.order(10, "FILLED", "LIMIT", 103);
        h.run(20_000.0, &venue);
        assert!(h.announced().is_empty());
        assert!(h.not_known().is_empty());
    }

    #[test]
    fn a_part_fill_in_the_gap_is_announced_once_and_the_order_goes_on() {
        let mut h = resting();
        h.order(2, "PART_FILLED", "LIMIT", 111);
        assert_eq!(h.announced(), [(111.0, 20.0)]);
        h.drop_stream();
        let venue = Venue {
            list: row("PART_FILLED", 50),
            trades: trades(&[(2, 111), (3, 112)]),
            ..Venue::default()
        };
        h.run(5_000.0, &venue);
        assert_eq!(h.announced(), [(112.0, 30.0)]);
        h.run(60_000.0, &venue);
        assert!(h.announced().is_empty(), "read again, not announced again");
        h.order_z = 5;
        h.order(6, "PART_FILLED", "LIMIT", 113);
        assert_eq!(h.announced(), [(113.0, 10.0)]);
        assert_eq!(h.e.store().orders()[0].filled, 60.0);
        assert!(h.not_known().is_empty());
    }

    #[test]
    fn the_stream_and_the_look_up_share_what_each_saw() {
        let mut h = resting();
        h.drop_stream();
        let still_open = Venue {
            list: ORDER.into(),
            ..Venue::default()
        };
        h.run(1_500.0, &still_open);
        // Three contracts traded in the gap; the stream shows only the last seven.
        h.order_z = 3;
        h.order(10, "FILLED", "LIMIT", 104);
        // The totals price the first three exactly: 100 * 101 - 70 * 104, over 30.
        assert_eq!(h.announced(), [(94.0, 30.0), (104.0, 70.0)]);
        let venue = Venue {
            order: row("FILLED", 100),
            trades: trades(&[(3, 101), (7, 104)]),
            ..Venue::default()
        };
        h.run(5_000.0, &venue);
        assert!(h.announced().is_empty(), "an exact price is final");

        // Without a total, the trades price them, one by one.
        let mut h = resting();
        h.drop_stream();
        h.run(1_500.0, &still_open);
        h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"FILLED","q":"100","z":"10","l":"7","L":"104"}}"#);
        assert_eq!(h.announced(), [(104.0, 70.0)]);
        let venue = Venue {
            order: row("FILLED", 100),
            trades: trades(&[(1, 101), (2, 102), (7, 104)]),
            ..Venue::default()
        };
        h.run(5_000.0, &venue);
        assert_eq!(h.announced(), [(101.0, 10.0), (102.0, 20.0)]);
        assert!(h.not_known().is_empty());
    }

    #[test]
    fn a_cancel_in_the_gap_ends_the_order_without_a_fill() {
        let mut h = resting();
        h.drop_stream();
        let venue = Venue {
            order: row("CANCELED", 0),
            ..Venue::default()
        };
        let asked = h.run(3_500.0, &venue);
        assert_eq!(h.e.store().orders()[0].status, OrderStatus::Canceled);
        let looked_up = asked
            .iter()
            .filter(|url| url.contains("/v2/order?"))
            .count();
        assert_eq!(looked_up, 1);
        assert!(h.announced().is_empty() && h.not_known().is_empty());
    }

    #[test]
    fn a_cancel_after_a_part_fill_in_the_gap_announces_the_part() {
        let mut h = resting();
        h.drop_stream();
        let venue = Venue {
            order: row("CANCELED", 30),
            trades: trades(&[(3, 99)]),
            ..Venue::default()
        };
        h.run(5_000.0, &venue);
        assert_eq!(h.announced(), [(99.0, 30.0)]);
        assert!(h.not_known().is_empty());
    }

    #[test]
    fn orders_are_read_at_a_modest_pace_while_the_listen_key_keeps_failing() {
        let mut h = many_markets(40, true);
        h.opening_orders = false;
        let mut venue = Venue {
            list: NONE.into(),
            ..Venue::default()
        };
        h.run(30_000.0, &venue);
        h.order(0, "NEW", "LIMIT", 100);
        h.drop_stream();
        venue.key = KEY_REFUSED;
        venue.list = ORDER.into();
        let asked = h.run(180_000.0, &venue);
        let reads = asked
            .iter()
            .filter(|url| !url.contains("listenKey"))
            .count();
        assert!((265..=275).contains(&reads), "{reads} in three minutes");
        let btc = asked
            .iter()
            .filter(|url| url.contains("E-BTC-USDT"))
            .count();
        assert!(btc >= 85, "the market with an order every 2 seconds: {btc}");
        let others: std::collections::HashSet<_> =
            asked.iter().filter(|url| url.contains("E-A")).collect();
        assert_eq!(others.len(), 40, "and all the others in turn");

        venue.order = row("FILLED", 100);
        venue.trades = trades(&[(10, 100)]);
        venue.list = NONE.into();
        h.run(8_000.0, &venue);
        assert_eq!(h.announced(), [(100.0, 100.0)], "without a stream");
    }
    #[test]
    fn an_order_bitrue_does_not_account_for_is_reported_once_as_not_known() {
        let cases = [
            (
                "no such order",
                Venue::default(),
                "whether it filled is not known",
                vec![],
            ),
            (
                "trades that do not add up",
                Venue {
                    order: row("FILLED", 100),
                    trades: trades(&[(4, 101)]),
                    ..Venue::default()
                },
                "the amount or price is not known",
                vec![(101.0, 40.0)],
            ),
            (
                "a trade whose amount fits neither unit",
                Venue {
                    order: row("FILLED", 100),
                    trades: trades(&[(10, 101)]).replace("10100", "555"),
                    ..Venue::default()
                },
                "the amount or price is not known",
                vec![],
            ),
        ];
        for (case, venue, words, proven) in cases {
            let mut h = resting();
            h.drop_stream();
            h.run(30_000.0, &venue);
            assert!(h.not_known().is_empty(), "{case}: too soon");
            h.run(90_000.0, &venue);
            assert_eq!(h.announced(), proven, "{case}: what its trades prove");
            let [event] = h.not_known()[..] else {
                panic!("{case}: {:?}", h.not_known());
            };
            assert!(event.message.contains(words), "{case}: {}", event.message);
            let id = event.fields.iter().find(|(name, _)| *name == "orderId");
            assert!(format!("{id:?}").contains(ID));
        }
    }

    #[test]
    fn a_limit_or_an_outage_is_waited_out_instead_of_reported() {
        let mut h = resting();
        h.drop_stream();
        let mut venue = Venue {
            order: r#"{"code":"429","msg":"Request frequency exceeds the limit"}"#.into(),
            trades: trades(&[(10, 101)]),
            ..Venue::default()
        };
        let asked = h.run(300_000.0, &venue);
        let looked_up = asked
            .iter()
            .filter(|url| url.contains("/v2/order?"))
            .count();
        assert!((5..=20).contains(&looked_up), "{looked_up} in five minutes");
        assert!(h.not_known().is_empty());
        venue.order = row("FILLED", 100);
        h.run(40_000.0, &venue);
        assert_eq!(h.announced(), [(101.0, 100.0)]);
    }

    #[test]
    fn what_filled_before_this_client_started_is_never_announced() {
        let mut h = Harness::new();
        h.reply("/account", EMPTY);
        h.reply("/openOrders", &row("PART_FILLED", 40));
        h.drop_stream();
        let venue = Venue {
            order: row("FILLED", 100),
            trades: before(&trades(&[(4, 90), (6, 95)]), 1),
            ..Venue::default()
        };
        h.run(6_000.0, &venue);
        assert_eq!(h.announced(), [(95.0, 60.0)]);
    }

    /// A session at `DAY` whose account stream never opens: Bitrue refuses it, or none is wanted.
    fn without_a_stream(refused: bool) -> (Harness, Venue) {
        let mut h = Harness::start_at(DAY as f64, MARKET, refused, false);
        h.pinged = h.now;
        let venue = Venue {
            key: KEY_REFUSED,
            ..Venue::default()
        };
        (h, venue)
    }

    /// An order placed elsewhere that filled whole before any list or event showed it.
    #[test]
    fn without_a_stream_at_all_an_order_never_seen_is_announced_from_the_position_it_moved() {
        for (at_start, refused) in [(true, true), (false, true), (true, false), (false, false)] {
            let (mut h, mut venue) = without_a_stream(refused);
            if !at_start {
                h.run(120_000.0, &venue);
            }
            let at = h.now as u64 + 500;
            venue.book = vec![
                trade(1, "554", "BUY", 3, 90, DAY - 1_000),
                trade(2, "555", "BUY", 4, 101, at),
                trade(3, "555", "BUY", 6, 103, at + 1),
            ];
            venue.account = POSITION;
            h.run(1_000.0, &venue);
            h.run(60_000.0, &venue);
            assert_eq!(
                h.announced(),
                [(101.0, 40.0), (103.0, 60.0)],
                "{at_start} {refused}"
            );
            // Closed again, and nothing is held any more.
            venue
                .book
                .push(trade(4, "556", "SELL", 10, 104, h.now as u64 + 1));
            venue.account = EMPTY;
            let asked = h.run(60_000.0, &venue);
            assert_eq!(h.announced(), [(104.0, 100.0)], "{at_start} {refused}");
            let searched = asked.iter().filter(|url| url.contains("/myTrades"));
            assert!(searched.count() <= 3, "only after a change");
            assert!(h.not_known().is_empty());
        }
    }

    #[test]
    fn a_stream_that_never_comes_back_does_not_hide_an_order_never_seen() {
        let mut h = Harness::new();
        h.seed();
        let mut venue = Venue::listing(ORDER.into());
        h.run(1_000.0, &venue);
        h.drop_stream();
        venue.key = KEY_REFUSED;
        h.run(300_000.0, &venue);
        venue.book = vec![trade(1, "555", "BUY", 10, 101, h.now as u64 + 500)];
        venue.account = POSITION;
        h.run(20_000.0, &venue);
        assert_eq!(h.announced(), [(101.0, 100.0)]);
        h.run(60_000.0, &venue);
        assert!(h.announced().is_empty(), "once");
    }

    #[test]
    fn old_and_new_fills_are_told_apart_by_bitrues_clock() {
        for ahead in [-15_000.0, 0.0, 15_000.0] {
            let (mut h, mut venue) = without_a_stream(true);
            venue.ahead = ahead;
            let start = (DAY as f64 + ahead) as u64;
            venue.book = vec![
                trade(1, "555", "BUY", 4, 101, start - 500),
                trade(2, "555", "BUY", 6, 103, start + 500),
            ];
            venue.account = POSITION;
            h.run(60_000.0, &venue);
            assert_eq!(h.announced(), [(103.0, 60.0)], "{ahead}");
        }
    }

    #[test]
    fn a_clock_that_stays_unreadable_only_delays_the_search() {
        let (mut h, mut venue) = without_a_stream(true);
        venue.clock = Some((200, "{}"));
        venue.book = vec![trade(1, "555", "BUY", 10, 101, DAY + 500)];
        venue.account = POSITION;
        let asked = h.run(180_000.0, &venue);
        assert_eq!(h.announced(), [(101.0, 100.0)]);
        // Five in about 30 s, and one a minute from then on.
        assert_eq!(clock_reads(&asked), 7);
    }

    fn clock_reads(asked: &[String]) -> usize {
        let clock = asked.iter().filter(|url| url.contains("/v1/time"));
        clock.count()
    }
    /// Two orders filled around the start of a session on Bitrue's clock, 15 s ahead of this one.
    fn around_the_start() -> (Harness, Venue) {
        let (h, mut venue) = without_a_stream(true);
        venue.ahead = 15_000.0;
        venue.book = vec![
            trade(1, "555", "BUY", 4, 101, DAY + 14_500),
            trade(2, "556", "BUY", 6, 103, DAY + 15_500),
        ];
        (h, venue)
    }

    #[test]
    fn a_limit_on_reading_the_clock_is_waited_out_and_never_leads_to_this_computers() {
        let (mut h, mut venue) = around_the_start();
        venue.clock = Some((429, "{}"));
        venue.account = POSITION;
        let asked = h.run(600_000.0, &venue);
        // At once, then after 5, 10, 20 and 40 s, and once a minute from then on.
        let reads = clock_reads(&asked);
        assert!((10..=15).contains(&reads), "{reads}");
        assert!(h.announced().is_empty(), "nothing is judged by a guess");
        venue.clock = None;
        h.run(70_000.0, &venue);
        assert_eq!(h.announced(), [(103.0, 60.0)]);
        assert!(h.not_known().is_empty());
    }

    #[test]
    fn a_limit_on_anything_holds_the_clock_back_too() {
        for limited in [false, true] {
            let (mut h, mut venue) = around_the_start();
            venue.clock = Some((200, "{}"));
            venue.account = POSITION;
            // The search waits for the clock, whose second failure is waited out until 36 s.
            assert_eq!(clock_reads(&h.run(33_000.0, &venue)), 2);
            venue.refused = limited.then_some((429, "{}"));
            assert_eq!(clock_reads(&h.run(2_500.0, &venue)), 0);
            let reads = clock_reads(&h.run(1_500.0, &venue));
            assert_eq!(reads, usize::from(!limited));
        }
    }

    /// What this computer's clock already judged stays announced, once. The rest goes by Bitrue's.
    #[test]
    fn bitrues_clock_takes_over_when_it_can_be_read_again() {
        let (mut h, mut venue) = around_the_start();
        venue.clock = Some((200, "{}"));
        venue.account = POSITION;
        h.run(70_000.0, &venue);
        assert_eq!(h.announced(), [(101.0, 40.0), (103.0, 60.0)]);
        venue.clock = None;
        assert_eq!(clock_reads(&h.run(60_000.0, &venue)), 1);
        // An order first seen now: part of it filled before the session, by Bitrue's clock only.
        venue.book.push(trade(3, ID, "BUY", 1, 104, DAY + 14_800));
        venue.book.push(trade(4, ID, "BUY", 3, 105, DAY + 15_800));
        venue.list = row("PART_FILLED", 40);
        let asked = h.run(300_000.0, &venue);
        assert_eq!(h.announced(), [(105.0, 30.0)]);
        assert_eq!(clock_reads(&asked), 0, "read once");
    }

    #[test]
    fn how_an_order_ended_is_asked_without_the_clock_and_its_trades_wait_for_it() {
        for (order, filled) in [("CANCELED", 0), ("FILLED", 100)] {
            let mut h = Harness::new();
            h.held = Some("/v1/time");
            h.seed();
            h.run(1_000.0, &Venue::listing(ORDER.into()));
            h.drop_stream();
            let venue = Venue {
                order: row(order, filled),
                trades: trades(&[(10, 101)]),
                ..Venue::default()
            };
            let asked = h.run(5_000.0, &venue);
            assert!(asked.iter().any(|url| url.contains("/v2/order?")));
            let ended = h.e.store().order(ID).map(|order| order.status);
            let known = (filled == 0).then_some(OrderStatus::Canceled);
            assert_eq!(ended, known, "{order}");
            assert!(!asked.iter().any(|url| url.contains("/myTrades")));
            h.held = None;
            h.run(5_000.0, &venue);
            let fills: &[_] = if filled > 0 { &[(101.0, 100.0)] } else { &[] };
            assert_eq!(h.announced(), fills, "{order}");
        }
    }

    #[test]
    fn a_refused_clock_read_says_nothing_about_the_key() {
        let refusals = [
            (401, "{}"),
            (400, r#"{"code":-2015,"msg":"Invalid API-key"}"#),
        ];
        for clock in refusals {
            let mut h = Harness::new();
            let request = h.take("/v1/time");
            h.respond_with(clock.0, request, clock.1);
            let refused = |a: &Action| format!("{a:?}").contains("refused the API key");
            assert!(!h.actions.iter().any(refused), "{clock:?}");
            // The account read says it.
            let request = h.take("/account");
            h.respond_with(clock.0, request, clock.1);
            assert!(h.actions.iter().any(refused), "{clock:?}");
        }
    }

    #[test]
    fn an_order_placed_while_the_stream_is_down_has_its_fills_announced() {
        let mut h = Harness::new();
        h.seed();
        let mut venue = Venue {
            key: KEY_REFUSED,
            ..Venue::default()
        };
        // Long enough to report the order of `seed` as not known.
        h.run(1_000.0, &venue);
        h.drop_stream();
        h.run(150_000.0, &venue);
        h.actions.clear();
        h.e.store_mut().update_setting("E-BTC-USDT", |setting| {
            setting.leverage = 20.0;
            setting.margin_type = Some(MarginType::Cross);
        });
        venue.trades = trades(&[(1, 100), (1, 102)]).replace(ID, "555");
        venue.order = row("FILLED", 20).replace(ID, "555");
        venue.write = r#"{"code":"0","data":{"orderId":555}}"#;
        let orders =
            r#"[{"symbol":"E-BTC-USDT","type":"limit","side":"buy","amount":20,"price":105}]"#;
        h.command(Command::PlaceOrders {
            command: 7,
            orders: serde_json::from_str(orders).unwrap(),
        });
        h.run(6_000.0, &venue);
        assert_eq!(h.announced(), [(100.0, 10.0), (102.0, 10.0)]);
        assert!(h.not_known().is_empty());
    }

    #[test]
    fn this_clients_cancel_still_announces_what_filled_unseen_before_it() {
        for down in [true, false] {
            let mut h = resting();
            let venue = Venue {
                list: ORDER.into(),
                key: KEY_REFUSED,
                ..Venue::default()
            };
            if down {
                h.drop_stream();
                h.run(3_000.0, &venue);
            }
            h.command(Command::CancelOrders {
                command: 8,
                ids: vec![ID.into()],
            });
            let venue = Venue {
                order: row("CANCELED", 30),
                trades: trades(&[(3, 99)]),
                key: KEY_REFUSED,
                ..Venue::default()
            };
            if !down {
                h.run(500.0, &venue);
                h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"CANCELED","X":"CANCELED","q":"100","z":"3","p":"100"}}"#);
            }
            h.run(6_000.0, &venue);
            assert_eq!(h.announced(), [(99.0, 30.0)], "stream down: {down}");
            assert!(h.not_known().is_empty());
        }
    }

    #[test]
    fn a_failed_first_list_does_not_make_an_old_fill_new() {
        let mut h = Harness::new();
        h.reply("/account", EMPTY);
        h.opening_orders = false;
        h.reply("/openOrders", r#"{"code":"-1","msg":"unavailable"}"#);
        let venue = Venue {
            list: row("PART_FILLED", 40),
            trades: before(&trades(&[(4, 90)]), 1),
            ..Venue::default()
        };
        h.run(20_000.0, &venue);
        assert_eq!(h.e.store().orders()[0].filled, 40.0);
        assert!(h.announced().is_empty());
        h.drop_stream();
        let venue = Venue {
            order: row("FILLED", 100),
            trades: before(&trades(&[(4, 90), (6, 95)]), 1),
            ..Venue::default()
        };
        h.run(8_000.0, &venue);
        assert_eq!(h.announced(), [(95.0, 60.0)]);
    }

    #[test]
    fn an_order_the_list_leaves_out_but_bitrue_calls_open_is_never_not_known() {
        let mut h = resting();
        h.drop_stream();
        let mut venue = Venue {
            order: row("NEW", 0),
            key: KEY_REFUSED,
            ..Venue::default()
        };
        let asked = h.run(600_000.0, &venue);
        assert!(h.not_known().is_empty());
        let looked_up = asked
            .iter()
            .filter(|url| url.contains("/v2/order?"))
            .count();
        assert!(
            (10..=30).contains(&looked_up),
            "ever less often: {looked_up}"
        );
        // Part filled, and still open.
        venue.order = row("PARTIALLY_FILLED", 30);
        venue.trades = trades(&[(3, 99)]);
        h.run(60_000.0, &venue);
        assert_eq!(h.announced(), [(99.0, 30.0)]);
        // The list has it again, and it fills on.
        venue.list = row("PART_FILLED", 50);
        venue.trades = trades(&[(3, 99), (2, 98)]);
        h.run(10_000.0, &venue);
        assert_eq!(h.announced(), [(98.0, 20.0)]);
        assert!(h.not_known().is_empty());
    }

    #[test]
    fn a_list_or_an_event_that_shows_the_order_settles_the_question() {
        for shown_by in ["list", "stream"] {
            let mut h = resting();
            h.drop_stream();
            // One list without it, and look-ups that say it does not exist.
            h.run(4_500.0, &Venue::default());
            let venue = Venue::listing(ORDER.into());
            if shown_by == "stream" {
                h.order(0, "NEW", "LIMIT", 100);
            }
            let asked = h.run(60_000.0, &venue);
            let looked_up = asked
                .iter()
                .filter(|url| url.contains("/v2/order?"))
                .count();
            assert!(looked_up <= 2, "{shown_by}: {looked_up}");
            assert!(h.not_known().is_empty(), "{shown_by}");
        }
    }

    #[test]
    fn a_limit_pauses_every_read_whatever_way_it_is_said() {
        for refused in [
            (429, "{}"),
            (
                418,
                r#"{"code":-1003,"msg":"Request frequency exceeds the limit"}"#,
            ),
            (403, "<html>"),
            (
                200,
                r#"{"code":-1003,"msg":"Request frequency exceeds the limit"}"#,
            ),
        ] {
            let mut h = resting();
            h.drop_stream();
            let mut venue = Venue {
                refused: Some(refused),
                order: row("FILLED", 100),
                trades: trades(&[(10, 101)]),
                key: KEY_REFUSED,
                ..Venue::default()
            };
            let asked = h.run(300_000.0, &venue);
            let reads = asked
                .iter()
                .filter(|url| !url.contains("listenKey"))
                .count();
            assert!(
                (5..=20).contains(&reads),
                "{refused:?}: {reads} in five minutes"
            );
            assert!(h.not_known().is_empty(), "{refused:?}");
            venue.refused = None;
            h.run(90_000.0, &venue);
            assert_eq!(h.announced(), [(101.0, 100.0)], "{refused:?}");
        }
    }

    #[test]
    fn timestamp_key_and_server_errors_are_no_answer_but_not_waited_out_for_ever() {
        for body in [
            r#"{"code":-1021,"msg":"Invalid timestamp"}"#,
            r#"{"code":-2015,"msg":"Invalid API key"}"#,
            r#"{"code":-1001,"msg":"Internal error"}"#,
        ] {
            let mut h = resting();
            h.drop_stream();
            // The order leaves the list just before Bitrue stops answering.
            h.run(1_500.0, &Venue::default());
            let venue = Venue {
                refused: Some((200, body)),
                ..Venue::default()
            };
            h.run(12.0 * 60_000.0, &venue);
            assert!(h.not_known().is_empty(), "{body}: too soon");
            h.run(20.0 * 60_000.0, &venue);
            let orders = h.not_known();
            let orders = orders.iter().filter(|e| e.message.contains(ID));
            assert_eq!(orders.count(), 1, "{body}");
        }
    }

    fn stop(status: &str) -> String {
        format!(
            r#"{{"code":"0","data":[{{"orderId":"stop","contractName":"E-BTC-USDT","type":"MARKET","conditionOrder":true,"triggerType":1,"triggerPrice":90,"side":"SELL","status":"{status}","action":"CLOSE","price":0,"origQty":100,"executedQty":100,"transactTime":1}}]}}"#
        )
    }
    fn with_stop() -> Harness {
        let mut h = Harness::new();
        h.reply("/account", EMPTY);
        h.reply("/openOrders", &stop("NEW"));
        h.run(1_000.0, &Venue::listing(stop("NEW")));
        assert_eq!(h.e.store().orders().len(), 1);
        h.drop_stream();
        h
    }

    #[test]
    fn a_placed_stop_is_followed_by_the_id_it_is_listed_under() {
        let mut h = resting();
        h.e.store_mut().update_setting("E-BTC-USDT", |setting| {
            setting.leverage = 20.0;
            setting.margin_type = Some(MarginType::Cross);
        });
        let listed = ORDER.replace(
            "}]}",
            &format!("}},{}", stop("NEW").split_once('[').unwrap().1),
        );
        let venue = Venue {
            list: listed,
            account: POSITION,
            write: r#"{"code":"0","data":{"orderId":"unreliable-stop-id"}}"#,
            ..Venue::default()
        };
        h.e.store_mut()
            .set_tickers(vec![safe_cex_engine::model::Ticker {
                id: "E-BTC-USDT".into(),
                symbol: "E-BTC-USDT".into(),
                last: 100.0,
                mark: 100.0,
                ..Default::default()
            }]);
        let orders = r#"[{"symbol":"E-BTC-USDT","type":"stop_market","side":"sell","amount":100,"price":90,"reduceOnly":true}]"#;
        h.run(5_000.0, &venue);
        h.command(Command::PlaceOrders {
            command: 7,
            orders: serde_json::from_str(orders).unwrap(),
        });
        let asked = h.run(120_000.0, &venue);
        let failed = h.actions.iter().find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.legacy_text()),
            _ => None,
        });
        assert_eq!(failed, None);
        assert!(asked.iter().any(|url| url.ends_with("/v2/order")), "placed");
        assert!(!asked.iter().any(|url| url.contains("/v2/order?")));
        assert!(h.not_known().is_empty());
        assert_eq!(h.e.store().orders().len(), 2);
    }

    #[test]
    fn a_cancelled_stop_is_cancelled_and_nothing_else() {
        let mut h = with_stop();
        let venue = Venue {
            order: stop("CANCELED"),
            ..Venue::default()
        };
        h.run(3_500.0, &venue);
        assert_eq!(h.e.store().orders()[0].status, OrderStatus::Canceled);
        h.run(120_000.0, &venue);
        assert!(h.announced().is_empty() && h.not_known().is_empty());
    }

    #[test]
    fn a_stop_that_fired_is_settled_by_the_order_it_became() {
        let one = [
            trade(5, "900", "SELL", 4, 89, DAY),
            trade(6, "900", "SELL", 6, 88, DAY),
        ];
        let other_side = trade(7, "901", "BUY", 10, 88, DAY);
        let other_size = trade(8, "902", "SELL", 9, 88, DAY);
        let twin = trade(9, "903", "SELL", 10, 87, DAY);
        for ambiguous in [false, true] {
            let mut h = with_stop();
            let mut book = vec![other_side.clone(), other_size.clone()];
            book.extend(one.clone());
            book.extend(ambiguous.then(|| twin.clone()));
            let venue = Venue {
                order: stop("FILLED"),
                book,
                key: KEY_REFUSED,
                ..Venue::default()
            };
            h.run(60_000.0, &venue);
            if ambiguous {
                assert!(h.announced().is_empty());
                assert!(h.not_known()[0].message.contains("was triggered"));
            } else {
                assert_eq!(h.announced(), [(89.0, 40.0), (88.0, 60.0)]);
                assert!(h.not_known().is_empty());
            }
        }
        // After a reconnect its order is also found by itself.
        let mut h = with_stop();
        let venue = Venue {
            order: stop("FILLED"),
            book: one.to_vec(),
            ..Venue::default()
        };
        h.run(60_000.0, &venue);
        assert_eq!(h.announced(), [(89.0, 40.0), (88.0, 60.0)]);
        assert!(h.not_known().is_empty());
    }

    #[test]
    fn trades_are_read_page_by_page_and_a_cut_off_list_never_counts() {
        for newest in [false, true] {
            let mut h = resting();
            h.drop_stream();
            // The order's ten trades lie among 2,500 of another one.
            let mut book: Vec<_> = (0..2_500)
                .map(|i| trade(i + 100, "555000", "SELL", 1, 100, DAY + i as u64))
                .collect();
            for i in 0..10 {
                let time = DAY + 250 * i as u64;
                book.push(trade(10_000 + i, ID, "BUY", 1, 100 + i as u32, time));
            }
            book.sort_by_key(|(time, _)| *time);
            let venue = Venue {
                order: row("FILLED", 100),
                book,
                newest,
                key: KEY_REFUSED,
                ..Venue::default()
            };
            let asked = h.run(10_000.0, &venue);
            let pages = asked.iter().filter(|url| url.contains("/myTrades")).count();
            assert!((3..=20).contains(&pages), "newest first {newest}: {pages}");
            let expected: Vec<_> = (0..10).map(|i| (100.0 + f64::from(i), 10.0)).collect();
            assert_eq!(h.announced(), expected, "newest first {newest}");
        }
        // A thousand trades in one millisecond: the ones shown add up, but more may exist.
        let mut h = resting();
        h.drop_stream();
        let mut book: Vec<_> = (0..1_200)
            .map(|i| trade(i + 100, "555000", "SELL", 1, 100, DAY))
            .collect();
        book.insert(0, trade(7, ID, "BUY", 10, 100, DAY));
        let venue = Venue {
            order: row("FILLED", 100),
            book,
            key: KEY_REFUSED,
            ..Venue::default()
        };
        h.run(60_000.0, &venue);
        assert!(h.announced().is_empty());
        assert_eq!(h.not_known().len(), 1);
    }

    #[test]
    fn an_order_that_keeps_filling_is_settled_at_what_it_has_now() {
        let mut h = resting();
        h.drop_stream();
        let mut venue = Venue {
            key: KEY_REFUSED,
            ..Venue::default()
        };
        // Its trades show up late, and by then it has filled more.
        for filled in [20, 40, 60] {
            venue.list = row("PART_FILLED", filled);
            h.run(2_000.0, &venue);
        }
        assert!(h.announced().is_empty());
        venue.trades = trades(&[(2, 100), (2, 101), (2, 102)]);
        h.run(10_000.0, &venue);
        assert_eq!(h.announced(), [(100.0, 20.0), (101.0, 20.0), (102.0, 20.0)]);
        assert!(h.not_known().is_empty());
    }

    #[test]
    fn a_trade_the_stream_shows_while_they_are_read_is_announced_once() {
        let mut h = resting();
        h.drop_stream();
        let mut venue = Venue {
            order: row("FILLED", 100),
            trades: trades(&[(4, 101), (6, 103)]),
            ..Venue::default()
        };
        venue.list = row("PART_FILLED", 40);
        h.run(1_900.0, &venue);
        h.order_z = 4;
        h.ws(r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"E_BTCUSDT","i":2334151155877155281,"S":"BUY","o":"LIMIT","x":"TRADE","X":"FILLED","q":"100","z":"10","l":"6","L":"103"}}"#);
        assert_eq!(h.announced(), [(103.0, 60.0)]);
        venue.list = NONE.into();
        h.run(20_000.0, &venue);
        assert_eq!(h.announced(), [(101.0, 40.0)]);
        assert!(h.not_known().is_empty());
    }

    #[test]
    fn some_trades_without_the_rest_never_repeat_what_was_announced() {
        let mut h = resting();
        h.order(4, "PART_FILLED", "LIMIT", 111);
        assert_eq!(h.announced(), [(111.0, 40.0)]);
        h.drop_stream();
        // Only the trade the stream showed, or a later one: nothing says which.
        let venue = Venue {
            order: row("FILLED", 100),
            trades: trades(&[(4, 111)]),
            ..Venue::default()
        };
        h.run(120_000.0, &venue);
        assert!(h.announced().is_empty());
        assert_eq!(h.not_known().len(), 1);
    }

    #[test]
    fn a_reconnect_while_a_read_is_out_changes_nothing() {
        for path in ["/openOrders", "/v2/order?", "/myTrades"] {
            let mut h = resting();
            h.drop_stream();
            let venue = Venue {
                order: row("FILLED", 100),
                trades: trades(&[(4, 101), (6, 103)]),
                ..Venue::default()
            };
            h.held = Some(path);
            h.run(6_000.0, &venue);
            assert!(h.announced().is_empty(), "{path}");
            h.drop_stream();
            h.run(6_000.0, &venue);
            // The list that was out was made before the order filled.
            if path == "/openOrders" {
                h.reply("/openOrders", ORDER);
            }
            h.held = None;
            h.run(30_000.0, &venue);
            assert_eq!(h.announced(), [(101.0, 40.0), (103.0, 60.0)], "{path}");
            assert!(h.not_known().is_empty(), "{path}");
        }
    }

    #[test]
    fn many_orders_that_end_at_once_share_their_trades_and_the_pace() {
        let ids: Vec<_> = (0..30).map(|i| format!("{}", 500_100 + i)).collect();
        let rows: Vec<_> = ids
            .iter()
            .map(|id| format!(r#"{{"orderId":{id},"type":"LIMIT","side":"BUY","status":"NEW","action":"OPEN","price":100,"origQty":10,"executedQty":0,"transactTime":1}}"#))
            .collect();
        let mut h = Harness::new();
        h.reply("/account", EMPTY);
        let list = format!(r#"{{"code":"0","data":[{}]}}"#, rows.join(","));
        h.reply("/openOrders", &list);
        h.run(1_000.0, &Venue::listing(list));
        h.drop_stream();
        let book = (ids.iter().enumerate())
            .map(|(i, id)| trade(i + 1, id, "BUY", 1, 100, DAY + i as u64))
            .collect();
        let venue = Venue {
            book,
            ..Venue::default()
        };
        let asked = h.run(20_000.0, &venue);
        assert_eq!(h.announced().len(), 30);
        let count = |path: &str| asked.iter().filter(|url| url.contains(path)).count();
        assert_eq!(count("/v2/order?"), 30);
        assert!(count("/myTrades") <= 12, "{}", count("/myTrades"));
    }

    #[test]
    fn quantities_in_coins_are_told_from_contracts() {
        let mut h = resting();
        h.drop_stream();
        let venue = Venue {
            order: row("FILLED", 100),
            trades: trades(&[(10, 101)]).replace(r#""qty":10"#, r#""qty":100"#),
            ..Venue::default()
        };
        h.run(5_000.0, &venue);
        assert_eq!(h.announced(), [(101.0, 100.0)]);
    }

    #[test]
    fn what_fills_between_connecting_and_the_first_list_is_announced() {
        // Older than the session with four of ten filled; two more fill as it connects.
        let mut h = Harness::new();
        h.reply("/account", EMPTY);
        let venue = Venue {
            list: row("PART_FILLED", 60),
            trades: before(&trades(&[(4, 90), (2, 95)]), 1),
            ..Venue::default()
        };
        h.run(10_000.0, &venue);
        assert_eq!(h.announced(), [(95.0, 20.0)]);
        h.run(60_000.0, &venue);
        assert!(h.announced().is_empty() && h.not_known().is_empty());
    }

    #[test]
    fn an_order_placed_before_its_markets_first_list_is_announced_from_the_start() {
        let mut h = many_markets(40, true);
        h.e.store_mut().update_setting("E-BTC-USDT", |setting| {
            setting.leverage = 20.0;
            setting.margin_type = Some(MarginType::Cross);
        });
        let orders =
            r#"[{"symbol":"E-BTC-USDT","type":"limit","side":"buy","amount":100,"price":105}]"#;
        h.command(Command::PlaceOrders {
            command: 7,
            orders: serde_json::from_str(orders).unwrap(),
        });
        let venue = Venue {
            list: row("PART_FILLED", 30),
            trades: trades(&[(3, 104)]),
            ..Venue::default()
        };
        let asked = h.run(5_000.0, &venue);
        assert_eq!(h.announced(), [(104.0, 30.0)]);
        let lists: Vec<_> = asked
            .iter()
            .filter(|url| url.contains("/openOrders"))
            .collect();
        let at = lists.iter().position(|url| url.contains("E-BTC-USDT"));
        assert!(
            at.is_some_and(|at| at <= 2),
            "its market comes early: {lists:?}"
        );
    }

    #[test]
    fn after_a_reconnect_trades_of_an_order_never_seen_are_found_where_a_position_is() {
        let mut h = resting();
        h.drop_stream();
        let venue = Venue {
            list: ORDER.into(),
            account: POSITION,
            order: row("FILLED", 20).replace(ID, "4242"),
            book: vec![trade(5, "4242", "BUY", 2, 100, DAY)],
            ..Venue::default()
        };
        h.run(20_000.0, &venue);
        assert_eq!(h.announced(), [(100.0, 20.0)]);
        h.run(60_000.0, &venue);
        h.drop_stream();
        h.run(20_000.0, &venue);
        assert!(h.announced().is_empty() && h.not_known().is_empty());
    }

    impl Harness {
        /// Account reads and open-order reads a minute, when nothing is looked up.
        fn pace(&mut self, venue: &Venue) -> (usize, usize) {
            self.run(60_000.0, venue);
            let asked = self.run(180_000.0, venue);
            let count = |path: &str| asked.iter().filter(|url| url.contains(path)).count();
            assert_eq!(count("/v2/order?") + count("/myTrades"), 0);
            let minute = |path: &str| (count(path) as f64 / 3.0).round() as usize;
            (minute("/v2/account"), minute("/openOrders"))
        }
    }

    #[test]
    fn an_account_without_a_stream_reads_this_often_and_less_when_nothing_is_open() {
        const UNLOCKED: &str = r#"{"code":"0","data":{"account":[{"marginCoin":"USDT","totalEquity":100,"accountNormal":100,"accountLock":0,"positionVos":[]}]}}"#;
        let quiet = Venue {
            key: KEY_REFUSED,
            account: UNLOCKED,
            ..Venue::default()
        };
        // A key whose signer cannot open a stream, and a stream that stays away.
        for streaming in [false, true] {
            let mut h = many_markets(40, streaming);
            if streaming {
                h.drop_stream();
            }
            h.run(30_000.0, &quiet);
            assert_eq!(h.pace(&quiet), (30, 6), "nothing open");
            let elsewhere = Venue {
                account: EMPTY,
                ..quiet.clone()
            };
            assert_eq!(h.pace(&elsewhere), (30, 30), "margin locked by an order");
            let open = Venue {
                list: ORDER.into(),
                ..elsewhere
            };
            h.run(120_000.0, &open);
            assert_eq!(h.pace(&open), (30, 60), "one market with an order");
            let held =
                r#"{"side":"BUY","volume":2,"openPrice":100,"leverageLevel":25,"positionType":2}"#;
            let held: Vec<_> = (0..5)
                .map(|i| format!(r#"{{"contractName":"E-A{i:02}-USDT","positions":[{held}]}}"#))
                .collect();
            let account = EMPTY.replace(
                r#""positionVos":[]"#,
                &format!(r#""positionVos":[{}]"#, held.join(",")),
            );
            let many = Venue {
                account: account.leak(),
                ..open
            };
            assert_eq!(h.pace(&many), (30, 90), "any number of markets");
        }
    }

    #[test]
    fn the_reads_stop_once_the_stream_is_back() {
        let mut h = resting();
        h.drop_stream();
        let venue = Venue::listing(ORDER.into());
        h.run(20_000.0, &venue);
        let asked = h.run(120_000.0, &venue);
        let others = asked.iter().filter(|url| !url.contains("/v2/account"));
        assert_eq!(others.count(), 0);
        assert_eq!(asked.len(), 60);
    }

    #[test]
    fn a_stream_that_shows_everything_causes_no_look_up() {
        let mut h = resting();
        h.order(4, "PART_FILLED", "LIMIT", 111);
        h.order(10, "FILLED", "LIMIT", 112);
        let asked = h.run(30_000.0, &Venue::default());
        assert!(
            !asked
                .iter()
                .any(|url| url.contains("myTrades") || url.contains("/v2/order?"))
        );
        assert_eq!(h.announced(), [(111.0, 40.0), (112.0, 60.0)]);
    }
}
