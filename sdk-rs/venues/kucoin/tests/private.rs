//! Fixtures follow KuCoin Classic Futures documented account and private-order examples.
//! https://www.kucoin.com/docs-new/3470090w0 (Orders)
//! https://www.kucoin.com/docs-new/rest/futures-trading/orders/get-order-list
#[path = "private/entry_stops.rs"]
mod entry_stops;
mod support;
use safe_cex_engine::model::{MarginType, OrderSide, OrderType, PositionMode, TimeInForce};
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Method, Response, SocketChannel, SocketId,
};
use safe_cex_venue_kucoin::Kucoin;
use support::credentials::Options;
use support::jittered;
/// Native cadence of the venue's recurring account poll; policy scales it.
const POLL_MS: f64 = 500.0;

const MARKET: &str = r#"{"code":"200000","data":[{"symbol":"XBTUSDTM","baseCurrency":"XBT","quoteCurrency":"USDT","settleCurrency":"USDT","status":"Open","lotSize":1,"tickSize":0.1,"multiplier":0.001,"maxOrderQty":100000,"maxLeverage":100}]}"#;
const TICKERS: &str = r#"{"code":"200000","data":[{"symbol":"XBTUSDTM","price":"100","bestBidPrice":"99","bestAskPrice":"101"}]}"#;
const EMPTY: &str =
    r#"{"code":"200000","data":{"currentPage":1,"totalPage":1,"totalNum":0,"items":[]}}"#;
const ORDER: &str = r#"{"id":"5cdfc138b21023a909e5ad55","symbol":"XBTUSDTM","type":"limit","status":"open","side":"buy","price":"90","size":10,"filledSize":2,"createdAt":1610000000000}"#;
const POSITION: &str = r#"{"symbol":"XBTUSDTM","currentQty":10,"avgEntryPrice":"90","markPrice":"100","leverage":"10","unrealisedPnl":"0.1","liquidationPrice":"70","marginMode":"CROSS","positionSide":"BOTH","positionMode":0,"currentTimestamp":1610000000000}"#;
struct Harness {
    engine: Engine<Kucoin>,
    actions: Vec<Action>,
    failures: Vec<safe_cex_engine::VenueError>,
    now: f64,
    socket: SocketId,
}

/// Records a failure and renders it as the plain text the host shows.
fn plain(action: Action, failures: &mut Vec<safe_cex_engine::VenueError>) -> Action {
    match action {
        Action::Notice(safe_cex_engine::Notice::CommandFailed { command, error }) => {
            failures.push(error.clone());
            Action::Notice(safe_cex_engine::Notice::CommandFailed { command, error })
        }
        action => action,
    }
}
impl Harness {
    fn new() -> Self {
        Self::with_markets(MARKET)
    }
    fn with_markets(markets: &str) -> Self {
        Self::with_engine(
            markets,
            support::credentials::engine(
                Options {
                    key: Some("key".into()),
                    secret: Some("secret".into()),
                    passphrase: Some("passphrase".into()),
                    ..Default::default()
                },
                Kucoin::new,
            ),
        )
    }
    fn with_engine(markets: &str, engine: Engine<Kucoin>) -> Self {
        let mut h = Self {
            engine,
            actions: vec![],
            failures: vec![],
            now: 1610000000000.0,
            socket: SocketId(0),
        };
        h.engine.start(h.now);
        h.collect();
        h.reply("/contracts/active", markets);
        h.reply("/allTickers", TICKERS);
        h.reply("/bullet-private",r#"{"code":"200000","data":{"token":"private-token","instanceServers":[{"endpoint":"wss://example.test/private","pingInterval":18000,"pingTimeout":10000}]}}"#);
        h.socket = h
            .actions
            .iter()
            .find_map(|a| match a {
                Action::WsConnect {
                    binary,
                    public_topics,
                    socket,
                    url,
                    headers,
                    channel,
                    context,
                } if url.contains("/private?") => {
                    assert!(!binary, "KuCoin sockets use the text protocol");
                    assert!(
                        !public_topics,
                        "KuCoin private feeds do not carry public topics"
                    );
                    assert!(
                        headers.is_empty(),
                        "KuCoin authenticates with a bullet token"
                    );
                    assert_eq!(*channel, Some(SocketChannel::Private));
                    assert_eq!(
                        context.as_ref().expect("routing feed context").feed,
                        "private"
                    );
                    Some(*socket)
                }
                _ => None,
            })
            .unwrap();
        h.event(Event::WsOpened { socket: h.socket });
        h.event(Event::WsMessage {
            socket: h.socket,
            text: r#"{"type":"welcome"}"#,
        });
        h
    }
    fn collect(&mut self) {
        for action in
            safe_cex_engine::test_support::prepared_actions(&mut self.engine, self.now).into_iter()
        {
            let action = plain(action, &mut self.failures);
            self.actions.push(action);
        }
    }
    fn event(&mut self, event: Event<'_>) {
        self.engine.handle(self.now, event);
        self.collect();
    }
    fn http(&mut self, path: &str) -> HttpRequest {
        let i = self
            .actions
            .iter()
            .position(|a| matches!(a,Action::Http(r)if r.url.contains(path)))
            .unwrap_or_else(|| panic!("missing {path}: {:?}", self.actions));
        match self.actions.remove(i) {
            Action::Http(r) => r,
            _ => unreachable!(),
        }
    }
    fn respond(&mut self, request: &HttpRequest, status: u16, body: &str) {
        self.event(Event::HttpResponse {
            request: request.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        });
    }
    fn reply(&mut self, path: &str, body: &str) {
        let r = self.http(path);
        self.respond(&r, 200, body);
    }
    fn ws(&mut self, topic: &str, data: &str) {
        let text = format!(r#"{{"type":"message","topic":"{topic}","data":{data}}}"#);
        self.event(Event::WsMessage {
            socket: self.socket,
            text: &text,
        });
    }
    fn page(rows: &str, total: u32) -> String {
        format!(
            r#"{{"code":"200000","data":{{"currentPage":1,"totalPage":{total},"totalNum":1,"items":[{rows}]}}}}"#
        )
    }
    fn ready(&mut self) {
        self.reply(
            "/positions",
            &format!(r#"{{"code":"200000","data":[{POSITION}]}}"#),
        );
        self.reply("/account-overview",r#"{"code":"200000","data":{"availableBalance":"950","orderMargin":"50","accountEquity":"1010","unrealisedPNL":"10"}}"#);
        self.reply(
            "/getPositionMode",
            r#"{"code":"200000","data":{"positionMode":0}}"#,
        );
        self.reply("/orders?", &Self::page(ORDER, 1));
        self.reply("/stopOrders?", EMPTY);
    }
    fn poll(&mut self) {
        let i = self
            .actions
            .iter()
            .position(|a| matches!(a,Action::SetTimer{at_ms,..}if *at_ms==self.now+500.0))
            .unwrap();
        let Action::SetTimer { timer, at_ms } = self.actions.remove(i) else {
            unreachable!()
        };
        self.now = at_ms;
        self.event(Event::TimerFired { timer });
    }
    fn pace(&mut self) {
        self.advance(20.0);
    }
    /// KuCoin's live band, read before a limit amend's cancel, admits its replacement.
    fn in_band(&mut self) {
        let band = self.http("/api/v1/contracts/XBTUSDTM");
        self.respond(
            &band,
            200,
            r#"{"code":"200000","data":{"symbol":"XBTUSDTM","buyLimit":1000000,"sellLimit":0.1}}"#,
        );
        if self
            .actions
            .iter()
            .any(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == self.now + 20.0))
        {
            self.pace();
        }
    }
    fn advance(&mut self, delay: f64) {
        let i = self
            .actions
            .iter()
            .position(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == self.now + delay))
            .unwrap();
        let Action::SetTimer { timer, at_ms } = self.actions.remove(i) else {
            unreachable!()
        };
        self.now = at_ms;
        self.event(Event::TimerFired { timer });
    }
    fn fill_rows(&mut self) -> Vec<(f64, f64)> {
        let Some(frame) = self.engine.take_frame(self.now) else {
            return vec![];
        };
        let Some((_, bytes)) = safe_cex_engine::wire::sections(frame).find(|(kind, _)| *kind == 11)
        else {
            return vec![];
        };
        let count = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        let offset = (4 + 12 * count).div_ceil(8) * 8;
        (0..count)
            .map(|i| {
                let at = offset + 16 * i;
                (
                    f64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()),
                    f64::from_le_bytes(bytes[at + 8..at + 16].try_into().unwrap()),
                )
            })
            .collect()
    }
}
#[test]
fn native_contracts_become_base_and_zero_rows_only_populate_settings() {
    let mut h = Harness::new();
    h.ready();
    let p = &h.engine.store().positions()[0];
    assert_eq!((p.contracts, p.notional, p.leverage), (0.01, 1.0, 10.0));
    assert_eq!(p.id, "BTCUSDT");
    assert_eq!(p.position_mode, Some(PositionMode::Oneway));
    let o = &h.engine.store().orders()[0];
    assert_eq!((o.amount, o.filled, o.remaining), (0.01, 0.002, 0.008));
    assert_eq!(o.extra.as_ref().unwrap().remaining_native, Some(8.0));
    assert_eq!(
        (
            h.engine.store().balance().free,
            h.engine.store().balance().upnl
        ),
        (950.0, 10.0)
    );
    h.poll();
    h.reply(
        "/positions",
        &format!(
            r#"{{"code":"200000","data":[{}]}}"#,
            POSITION
                .replace("\"currentQty\":10", "\"currentQty\":0")
                .replace("1610000000000", "1610000000500")
        ),
    );
    assert!(h.engine.store().positions().is_empty());
    let s = h.engine.store().setting("BTCUSDT").unwrap();
    assert_eq!((s.leverage, s.margin_type), (10.0, Some(MarginType::Cross)));
}
#[test]
fn fills_use_incremental_lots_and_execution_price_once() {
    let mut h = Harness::new();
    h.ready();
    h.engine.take_frame(h.now);
    let matched = r#"{"orderId":"5cdfc138b21023a909e5ad55","symbol":"XBTUSDTM","type":"match","orderType":"limit","status":"match","side":"buy","price":"90","size":10,"filledSize":3,"remainSize":7,"matchSize":1,"matchPrice":"89.5","tradeId":"1794175373644","ts":1610000000001000000}"#;
    h.ws("/contractMarket/tradeOrders", matched);
    assert_eq!(h.fill_rows(), vec![(89.5, 0.001)]);
    h.ws("/contractMarket/tradeOrders", matched);
    assert!(h.fill_rows().is_empty());
    let terminal = matched
        .replace("\"type\":\"match\"", "\"type\":\"filled\"")
        .replace("\"matchSize\":1,", "")
        .replace("\"remainSize\":7", "\"remainSize\":0");
    h.ws("/contractMarket/tradeOrders", &terminal);
    assert!(h.fill_rows().is_empty());
    assert!(h.engine.store().orders().is_empty());
}
// AGT-83: the native tradeId is the fill identity; a row without one keeps the order id.
#[test]
fn trade_id_is_the_fill_identity_and_equal_partials_stay_distinct() {
    let mut h = Harness::new();
    h.ready();
    h.engine.take_frame(h.now);
    let matched = r#"{"orderId":"5cdfc138b21023a909e5ad55","symbol":"XBTUSDTM","type":"match","orderType":"limit","status":"match","side":"buy","price":"90","size":10,"filledSize":3,"remainSize":7,"matchSize":1,"matchPrice":"89.5","tradeId":"t1","ts":1610000000001000000}"#;
    h.ws("/contractMarket/tradeOrders", matched);
    h.ws(
        "/contractMarket/tradeOrders",
        &matched
            .replace("\"filledSize\":3", "\"filledSize\":4")
            .replace("\"t1\"", "\"t2\""),
    );
    h.ws(
        "/contractMarket/tradeOrders",
        &matched
            .replace("\"filledSize\":3", "\"filledSize\":5")
            .replace(r#""tradeId":"t1","#, ""),
    );
    let identities: Vec<_> = safe_cex_engine::wire::fills(h.engine.take_frame(h.now).unwrap())
        .unwrap()
        .into_iter()
        .map(|fill| (fill.id, fill.order_id, fill.amount))
        .collect();
    let order = "5cdfc138b21023a909e5ad55";
    // The frame writes the order id where `Fill.id` is None (`fill_output::event_id`).
    assert_eq!(
        identities,
        ["t1", "t2", order].map(|id| (Some(id.to_owned()), order.to_owned(), 0.001))
    );
}
#[test]
fn inflight_and_cached_snapshots_cannot_resurrect_terminal_orders() {
    let mut h = Harness::new();
    h.ready();
    h.poll();
    let inflight = h.http("/orders?");
    h.ws(
        "/contractMarket/tradeOrders",
        &ORDER
            .replace("\"id\":", "\"orderId\":")
            .replace("\"type\":\"limit\"", "\"type\":\"canceled\"")
            .replace("\"status\":\"open\"", "\"status\":\"canceled\""),
    );
    h.respond(&inflight, 200, &Harness::page(ORDER, 1));
    assert!(h.engine.store().orders().is_empty());
    h.reply("/positions", r#"{"code":"200000","data":[]}"#);
    h.reply("/stopOrders?", EMPTY);
    h.poll();
    h.reply("/orders?", &Harness::page(ORDER, 1));
    assert!(h.engine.store().orders().is_empty());
}
#[test]
fn failed_stop_book_preserves_its_orders_and_virtual_parent_closure_removes_legs() {
    let mut h = Harness::new();
    h.ready();
    let stop = r#"{"orderId":"protect","symbol":"XBTUSDTM","type":"open","orderType":"market","status":"open","side":"sell","stop":"down","stopPrice":"80","stopPriceType":"MP","size":10,"reduceOnly":true}"#;
    h.ws("/contractMarket/advancedOrders", stop);
    h.poll();
    h.reply("/orders?", EMPTY);
    for _ in 0..3 {
        h.reply("/stopOrders?", r#"{"code":"429000","msg":"rate limit"}"#);
    }
    assert_eq!(
        h.engine.store().order("protect").unwrap().kind,
        OrderType::StopLoss
    );
    let attached = ORDER.replace(
        "\"createdAt\"",
        "\"triggerStopDownPrice\":80,\"triggerStopUpPrice\":120,\"createdAt\"",
    );
    h.ws("/contractMarket/tradeOrders", &attached);
    assert!(
        h.engine
            .store()
            .order("5cdfc138b21023a909e5ad55__stop_loss")
            .is_some()
    );
    h.ws(
        "/contractMarket/tradeOrders",
        &ORDER.replace("\"type\":\"limit\"", "\"type\":\"canceled\""),
    );
    assert!(
        h.engine
            .store()
            .order("5cdfc138b21023a909e5ad55__stop_loss")
            .is_none()
    );
}
#[test]
fn multi_page_normal_book_commits_only_after_complete_success() {
    let mut h = Harness::new();
    h.ready();
    h.poll();
    h.reply(
        "/orders?",
        &Harness::page(&ORDER.replace("ad55", "ad56"), 2),
    );
    assert!(h.engine.store().order("5cdfc138b21023a909e5ad55").is_some());
    h.reply("currentPage=2",r#"{"code":"200000","data":{"currentPage":2,"totalPage":2,"totalNum":2,"items":[{"id":"next","symbol":"XBTUSDTM","type":"limit","side":"sell","size":1,"price":"110"}]}}"#);
    assert!(h.engine.store().order("next").is_some());
    assert!(h.engine.store().order("5cdfc138b21023a909e5ad55").is_none());
}
#[test]
fn standalone_stop_direction_accounts_for_side_and_keeps_trigger_basis() {
    let mut h = Harness::new();
    h.ready();
    let stop = r#"{"orderId":"short-protect","symbol":"XBTUSDTM","type":"open","orderType":"market","status":"open","side":"buy","stop":"up","stopPrice":"120","stopPriceType":"MP","closeOrder":true}"#;
    h.ws("/contractMarket/advancedOrders", stop);
    let o = h.engine.store().order("short-protect").unwrap();
    assert_eq!(
        (o.kind, o.side, o.close),
        (OrderType::StopLoss, OrderSide::Buy, Some(true))
    );
    assert_eq!(
        o.trigger_type,
        Some(safe_cex_engine::model::StopTriggerType::MarkPrice)
    );
}
#[test]
fn an_account_read_the_ip_whitelist_refuses_is_a_named_auth_failure() {
    let mut h = Harness::new();
    h.ready();
    h.poll();
    let body = r#"{"code":"400006","msg":"The requested IP address is not in the API whitelist"}"#;
    for _ in 0..3 {
        let r = h.http("/positions");
        h.respond(&r, 400, body);
    }
    assert!(
        h.actions.iter().any(|a| matches!(
            a,
            Action::Notice(safe_cex_engine::Notice::Event(event))
                if event.code == "auth.rejected"
                    && event.level == safe_cex_engine::Level::Error
                    && event.message.contains("not in the API whitelist")
                    && event.message.ends_with(safe_cex_engine::error::IP_WHITELIST_HINT)
        )),
        "{:?}",
        h.actions
    );
}

/// The last read failure the engine reported, as its code and closed `kind` field.
fn read_failure_notice(actions: &[Action]) -> Option<(&'static str, Option<String>)> {
    actions.iter().rev().find_map(|a| match a {
        Action::Notice(safe_cex_engine::Notice::Event(event))
            if event.code == "auth.rejected" || event.code == "request.failed" =>
        {
            let kind = event
                .fields
                .iter()
                .find(|(name, _)| *name == "kind")
                .and_then(|(_, value)| value.as_str().map(str::to_owned));
            Some((event.code, kind))
        }
        _ => None,
    })
}
#[test]
fn an_account_read_refusing_the_key_is_a_classified_auth_failure() {
    // KuCoin common errors (https://www.kucoin.com/docs-new/errors): 400003 the key does not
    // exist, 400004 its passphrase is wrong, 400007 it lacks the permission.
    for (code, kind) in [
        ("400003", "authInvalid"),
        ("400004", "authInvalid"),
        ("400007", "authPermission"),
    ] {
        for status in [400, 401] {
            let mut h = Harness::new();
            h.ready();
            h.poll();
            let body = format!(r#"{{"code":"{code}","msg":"Invalid KC-API-PASSPHRASE."}}"#);
            for _ in 0..3 {
                let r = h.http("/positions");
                h.respond(&r, status, &body);
            }
            assert_eq!(
                read_failure_notice(&h.actions),
                Some(("auth.rejected", Some(kind.to_owned()))),
                "{code} at HTTP {status}: {:?}",
                h.actions
            );
        }
    }
}
#[test]
fn an_account_read_our_request_or_clock_failed_stays_a_failed_read() {
    // A missing header or a signature refusal can be our own request; each is sent as often as
    // `account_result` retries it. 400002 (timestamp) first resyncs the clock and replays (clock.rs).
    for (code, attempts) in [("400001", 3), ("400005", 2)] {
        let mut h = Harness::new();
        h.ready();
        h.poll();
        let body = format!(r#"{{"code":"{code}","msg":"refused"}}"#);
        for _ in 0..attempts {
            let r = h.http("/positions");
            h.respond(&r, 400, &body);
        }
        assert_eq!(
            read_failure_notice(&h.actions),
            Some(("request.failed", None)),
            "{code}: {:?}",
            h.actions
        );
    }
}

/// The CLI confirms a fill's size by this date: nothing else can on KuCoin (TEAL-1450). It is one poll old,
/// as the orders of the poll before landed after its positions.
#[test]
fn every_positions_poll_moves_the_date_on_to_the_poll_before() {
    let mut h = Harness::new();
    h.ready();
    for _ in 0..3 {
        let before = h.now;
        h.poll();
        assert_eq!(h.now, before + 500.0);
        h.reply(
            "/positions",
            &format!(r#"{{"code":"200000","data":[{POSITION}]}}"#),
        );
        h.reply("/orders?", &Harness::page(ORDER, 1));
        h.reply("/stopOrders?", EMPTY);
        assert_eq!(h.engine.store().positions_requested_at(), Some(before));
    }
}

#[test]
fn failed_positions_snapshot_never_becomes_empty() {
    let mut h = Harness::new();
    h.ready();
    h.poll();
    for _ in 0..3 {
        h.reply("/positions", r#"{"code":"429000","msg":"rate limit"}"#);
    }
    assert_eq!(h.engine.store().positions().len(), 1);
}

#[test]
fn closed_positions_reject_late_stream_rows_and_cached_rest_keeps_reopened_exposure() {
    let mut h = Harness::new();
    h.ready();
    h.now += 1000.0;
    let closed = POSITION
        .replace("\"currentQty\":10", "\"currentQty\":0")
        .replace("1610000000000", "1610000001000");
    h.ws("/contract/positionAll", &closed);
    assert!(h.engine.store().positions().is_empty());
    h.ws("/contract/positionAll", POSITION);
    assert!(h.engine.store().positions().is_empty());
    h.now += 1000.0;
    let reopened = POSITION
        .replace("\"currentQty\":10", "\"currentQty\":20")
        .replace("1610000000000", "1610000002000");
    h.ws("/contract/positionAll", &reopened);
    assert_eq!(h.engine.store().positions()[0].contracts, 0.02);
    let (i, timer) = h
        .actions
        .iter()
        .enumerate()
        .find_map(|(i, a)| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == 1610000000500.0 => Some((i, *timer)),
            _ => None,
        })
        .unwrap();
    h.actions.remove(i);
    h.event(Event::TimerFired { timer });
    h.reply(
        "/positions",
        &format!(r#"{{"code":"200000","data":[{POSITION}]}}"#),
    );
    assert_eq!(h.engine.store().positions()[0].contracts, 0.02);
    assert_eq!(
        h.engine.store().positions()[0].last_update,
        Some(1610000002000.0)
    );
}
#[test]
fn late_mode_snapshot_does_not_rewind_newer_private_position_mode() {
    let mut h = Harness::new();
    h.ws(
        "/contract/positionAll",
        &POSITION
            .replace("\"positionSide\":\"BOTH\"", "\"positionSide\":\"LONG\"")
            .replace("\"positionMode\":0", "\"positionMode\":1"),
    );
    assert!(h.engine.store().hedged());
    h.reply(
        "/getPositionMode",
        r#"{"code":"200000","data":{"positionMode":0}}"#,
    );
    assert!(h.engine.store().hedged());
}

#[test]
fn incomplete_page_census_cannot_replace_existing_open_orders() {
    let mut h = Harness::new();
    h.ready();
    h.poll();
    h.reply(
        "/orders?",
        &Harness::page(&ORDER.replace("ad55", "ad56"), 1)
            .replace("\"totalNum\":1", "\"totalNum\":2"),
    );
    assert!(h.engine.store().order("5cdfc138b21023a909e5ad55").is_some());
    assert!(h.engine.store().order("5cdfc138b21023a909e5ad56").is_none());
}

#[test]
fn documented_partial_position_change_preserves_risk_and_settings() {
    // https://www.kucoin.com/en-au/docs-new/3470093w0 isolated position.change.
    let mut h = Harness::new();
    h.ready();
    let before = h.engine.store().positions()[0].clone();
    let partial = r#"{"symbol":"XBTUSDTM","currentQty":20,"currentTimestamp":1610000000500,"crossMode":true,"changeReason":"positionChange","unrealisedPnl":"0.2"}"#;
    h.ws("/contract/positionAll", partial);
    let after = &h.engine.store().positions()[0];
    assert_eq!(
        (after.entry_price, after.leverage, after.liquidation_price),
        (
            before.entry_price,
            before.leverage,
            before.liquidation_price
        )
    );
    assert_eq!(
        (after.contracts, after.notional, after.unrealized_pnl),
        (0.02, 2.0, 0.2)
    );
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 10.0);
    h.ws("/contract/positionAll",r#"{"symbol":"ETHUSDTM","currentQty":2,"currentTimestamp":1610000000500,"crossMode":false,"changeReason":"positionChange"}"#);
    assert!(
        h.engine
            .store()
            .positions()
            .iter()
            .all(|p| p.symbol != "ETHUSDT")
    );
}

#[test]
fn decimal_contract_multipliers_do_not_leak_binary_lot_noise() {
    let mut h = Harness::new();
    h.ready();
    let mut market = h.engine.store().markets()[0].clone();
    market.contract_size = Some(0.1);
    h.engine.store_mut().set_markets(vec![market]);
    h.ws("/contractMarket/tradeOrders",r#"{"orderId":"decimal-lots","symbol":"XBTUSDTM","type":"match","orderType":"limit","status":"match","side":"buy","size":7,"filledSize":3,"remainSize":4,"matchSize":3,"matchPrice":"90","tradeId":"decimal-fill"}"#);
    let o = h.engine.store().order("decimal-lots").unwrap();
    assert_eq!((o.amount, o.filled, o.remaining), (0.7, 0.3, 0.4));
    assert_eq!(h.fill_rows(), vec![(90.0, 0.3)]);
}

#[test]
fn documented_partial_order_events_preserve_safety_fields_through_amend() {
    for tif in [
        TimeInForce::PostOnly,
        TimeInForce::ImmediateOrCancel,
        TimeInForce::FillOrKill,
    ] {
        let mut h = Harness::new();
        h.ready();
        let id = "5cdfc138b21023a909e5ad55";
        h.engine.store_mut().update_order(id, |order| {
            order.reduce_only = true;
            order.close = Some(false);
            order.time_in_force = Some(tif);
            order.client_order_id = Some("caller-id".into());
        });
        h.now += 1.0;
        h.ws("/contractMarket/tradeOrders", r#"{"orderId":"5cdfc138b21023a909e5ad55","symbol":"XBTUSDTM","orderType":"limit","side":"buy","type":"match","status":"open","size":"10","filledSize":"3","remainSize":"7","price":"90","matchPrice":"90","matchSize":"1","tradeId":"trade-3","ts":1610000000001000000}"#);
        let order = h.engine.store().order(id).unwrap();
        assert!(order.reduce_only);
        assert_eq!(order.close, Some(false));
        assert_eq!(order.time_in_force, Some(tif));
        assert_eq!(order.client_order_id.as_deref(), Some("caller-id"));
        assert_eq!((order.filled, order.remaining), (0.003, 0.007));
        h.event(Event::Command(Command::AmendOrder {
            command: 1,
            id: id.into(),
            price: Some(91.0),
            amount: None,
        }));
        h.in_band();
        h.reply(
            &format!("/orders/{id}"),
            r#"{"code":"200000","data":{"cancelledOrderIds":["5cdfc138b21023a909e5ad55"]}}"#,
        );
        h.pace();
        h.reply(&format!("/orders/{id}"), r#"{"code":"200000","data":{"id":"5cdfc138b21023a909e5ad55","isActive":false,"cancelExist":true,"size":10,"filledSize":3}}"#);
        h.pace();
        let body = h.http("/api/v1/orders").body.unwrap();
        assert!(body.contains(r#""reduceOnly":true"#), "{body}");
        assert!(body.contains(r#""size":"7""#), "{body}");
        let expected = match tif {
            TimeInForce::PostOnly => r#""postOnly":true"#,
            TimeInForce::ImmediateOrCancel => r#""timeInForce":"IOC""#,
            _ => r#""timeInForce":"FOK""#,
        };
        assert!(body.contains(expected), "{body}");
        assert_eq!(h.fill_rows(), vec![(90.0, 0.001)]);
    }
}

#[test]
fn unknown_partial_order_requires_rest_metadata_before_amending() {
    let mut h = Harness::new();
    h.ready();
    h.ws("/contractMarket/tradeOrders", r#"{"orderId":"unknown","symbol":"XBTUSDTM","side":"sell","type":"open","status":"open","size":"10","filledSize":"0","remainSize":"10","price":"100","ts":1610000000001000000}"#);
    h.event(Event::Command(Command::AmendOrder {
        command: 9,
        id: "unknown".into(),
        price: Some(101.0),
        amount: None,
    }));
    assert!(h.actions.iter().any(|action| matches!(action, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 9, error }) if error.legacy_text().contains("metadata unavailable"))));
    assert!(!h.actions.iter().any(|action| matches!(action, Action::Http(request) if request.method == safe_cex_engine::Method::Delete)));
    h.poll();
    h.reply("/orders?", &Harness::page(r#"{"id":"unknown","symbol":"XBTUSDTM","type":"limit","side":"sell","size":10,"filledSize":0,"price":"100","reduceOnly":true,"closeOrder":false,"timeInForce":"GTC","postOnly":true}"#, 1));
    h.event(Event::Command(Command::AmendOrder {
        command: 10,
        id: "unknown".into(),
        price: Some(101.0),
        amount: None,
    }));
    h.in_band();
    assert_eq!(
        h.http("/orders/unknown").method,
        safe_cex_engine::Method::Delete
    );
}

#[test]
fn full_position_stop_keeps_close_flag_after_documented_partial_event() {
    let mut h = Harness::new();
    h.ready();
    h.poll();
    h.reply("/stopOrders?", &Harness::page(r#"{"id":"full-stop","symbol":"XBTUSDTM","type":"market","side":"sell","stop":"down","stopPrice":"80","stopPriceType":"MP","size":0,"filledSize":0,"closeOrder":true,"reduceOnly":true}"#, 1));
    h.reply("/orders?", &Harness::page(ORDER, 1));
    h.reply(
        "/positions",
        &format!(r#"{{"code":"200000","data":[{POSITION}]}}"#),
    );
    h.ws("/contractMarket/advancedOrders", r#"{"orderId":"full-stop","symbol":"XBTUSDTM","orderType":"stop","side":"sell","stop":"down","stopPrice":"80","stopPriceType":"MP","size":0,"type":"open","ts":1610000000500000000}"#);
    assert_eq!(
        h.engine.store().order("full-stop").unwrap().close,
        Some(true)
    );
    h.reply("/bullet-public", r#"{"code":"200000","data":{"token":"public-token","instanceServers":[{"endpoint":"wss://example.test/public","pingInterval":18000,"pingTimeout":10000}]}}"#);
    let socket = h
        .actions
        .iter()
        .find_map(|a| match a {
            Action::WsConnect { socket, url, .. } if url.contains("/public?") => Some(*socket),
            _ => None,
        })
        .unwrap();
    h.event(Event::WsOpened { socket });
    h.event(Event::WsMessage {
        socket,
        text: r#"{"type":"welcome"}"#,
    });
    h.event(Event::WsMessage { socket, text: r#"{"type":"message","topic":"/contract/instrument:XBTUSDTM","data":{"markPrice":100}}"# });
    h.event(Event::Command(Command::AmendOrder {
        command: 1,
        id: "full-stop".into(),
        price: Some(81.0),
        amount: None,
    }));
    h.pace();
    // the new stop is placed before the old one is cancelled
    let body = h.http("/api/v1/orders").body.unwrap();
    assert!(body.contains(r#""closeOrder":true"#), "{body}");
    assert!(body.contains(r#""reduceOnly":true"#), "{body}");
    assert!(!body.contains(r#""size""#), "{body}");
}

#[test]
fn documented_settings_events_update_flat_symbols_and_fence_pending_metadata() {
    let mut h = Harness::new();
    h.ready();
    h.engine.store_mut().set_positions(vec![]);
    h.ws(
        "/contract/crossLeverage",
        r#"{"XBTUSDTM":{"leverage":"51"}}"#,
    );
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 51.0);
    h.event(Event::Command(Command::PlaceOrders {
        command: 1,
        orders: vec![
            serde_json::from_str(
                r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":90}"#,
            )
            .unwrap(),
        ],
    }));
    let request = h.http("/api/v1/orders");
    assert!(
        request
            .body
            .as_deref()
            .unwrap()
            .contains(r#""leverage":51"#)
    );
    h.respond(
        &request,
        200,
        r#"{"code":"200000","data":{"orderId":"created"}}"#,
    );
    h.pace();
    h.engine
        .store_mut()
        .update_setting("BTCUSDT", |setting| setting.leverage = f64::NAN);
    h.event(Event::Command(Command::PlaceOrders {
        command: 2,
        orders: vec![
            serde_json::from_str(
                r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":90}"#,
            )
            .unwrap(),
        ],
    }));
    let stale = h.http("getMarginMode");
    h.ws("/contract/marginMode", r#"{"XBTUSDTM":"ISOLATED"}"#);
    h.respond(
        &stale,
        200,
        r#"{"code":"200000","data":{"marginMode":"CROSS"}}"#,
    );
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().margin_type,
        Some(MarginType::Isolated)
    );
    h.reply(
        "getMarginMode",
        r#"{"code":"200000","data":{"marginMode":"ISOLATED"}}"#,
    );
    h.pace();
    let body = h.http("/api/v1/orders").body.unwrap();
    assert!(body.contains(r#""marginMode":"ISOLATED""#), "{body}");
    assert!(body.contains(r#""leverage":1"#), "{body}");
}

#[test]
fn triggered_limit_stop_can_migrate_after_stop_snapshot_absence() {
    let mut h = Harness::new();
    h.ready();
    h.poll();
    let stop = r#"{"id":"migrating","symbol":"XBTUSDTM","type":"limit","side":"sell","stop":"down","stopPrice":"80","price":"79","size":10,"filledSize":0}"#;
    h.reply("/stopOrders?", &Harness::page(stop, 1));
    h.reply("/orders?", EMPTY);
    h.reply("/positions", r#"{"code":"200000","data":[]}"#);
    h.poll();
    h.reply("/stopOrders?", EMPTY);
    let active = stop.replace(r#""stop":"down""#, r#""stop":"""#);
    h.reply("/orders?", &Harness::page(&active, 1));
    assert!(h.engine.store().order("migrating").is_none());
    h.reply("/positions", r#"{"code":"200000","data":[]}"#);
    h.poll();
    h.reply("/orders?", &Harness::page(&active, 1));
    assert_eq!(
        h.engine.store().order("migrating").unwrap().kind,
        OrderType::Limit
    );
    h.reply("/stopOrders?", EMPTY);
    assert!(h.engine.store().order("migrating").is_some());
}

#[test]
fn successful_own_placement_hydrates_partial_events_on_either_side_of_the_response() {
    for stream_first in [false, true] {
        let mut h = Harness::new();
        h.ready();
        h.event(Event::Command(Command::PlaceOrders { command: 1, orders: vec![serde_json::from_str(r#"{"symbol":"BTCUSDT","type":"limit","side":"sell","amount":10,"price":100,"reduceOnly":true,"timeInForce":"PostOnly","clientOrderId":"caller-id"}"#).unwrap()] }));
        let placement = h.http("/api/v1/orders");
        let partial = r#"{"orderId":"own","symbol":"XBTUSDTM","side":"sell","orderType":"limit","type":"match","status":"open","size":10,"filledSize":1,"remainSize":9,"price":"100","matchSize":1,"matchPrice":"100","tradeId":"own-trade","ts":1610000000001000000}"#;
        if stream_first {
            h.ws("/contractMarket/tradeOrders", partial);
        }
        h.respond(
            &placement,
            200,
            r#"{"code":"200000","data":{"orderId":"own"}}"#,
        );
        if !stream_first {
            h.ws("/contractMarket/tradeOrders", partial);
        }
        h.pace();
        let order = h.engine.store().order("own").unwrap();
        assert!(order.reduce_only);
        assert_eq!(order.close, Some(false));
        assert_eq!(order.time_in_force, Some(TimeInForce::PostOnly));
        assert_eq!(order.client_order_id.as_deref(), Some("caller-id"));
        assert_eq!((order.filled, order.remaining), (0.001, 0.009));
        h.event(Event::Command(Command::AmendOrder {
            command: 2,
            id: "own".into(),
            price: Some(101.0),
            amount: None,
        }));
        h.in_band();
        assert_eq!(
            h.http("/orders/own").method,
            safe_cex_engine::Method::Delete
        );
        assert_eq!(h.fill_rows(), vec![(100.0, 0.001)]);
    }
}

#[test]
fn leverage_stream_fences_an_inflight_flat_symbol_leverage_read() {
    let mut h = Harness::new();
    h.ready();
    h.engine.store_mut().set_positions(vec![]);
    h.engine
        .store_mut()
        .update_setting("BTCUSDT", |setting| setting.leverage = f64::NAN);
    h.event(Event::Command(Command::PlaceOrders {
        command: 1,
        orders: vec![
            serde_json::from_str(
                r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":90}"#,
            )
            .unwrap(),
        ],
    }));
    h.reply(
        "getMarginMode",
        r#"{"code":"200000","data":{"marginMode":"CROSS"}}"#,
    );
    let stale = h.http("getCrossUserLeverage");
    h.ws(
        "/contract/crossLeverage",
        r#"{"XBTUSDTM":{"leverage":"51"}}"#,
    );
    h.respond(&stale, 200, r#"{"code":"200000","data":{"leverage":5}}"#);
    h.pace();
    let body = h.http("/api/v1/orders").body.unwrap();
    assert!(body.contains(r#""leverage":51"#), "{body}");
}

fn amend_own_bracket(reconcile: bool) {
    let mut h = Harness::new();
    h.ready();
    h.event(Event::Command(Command::PlaceOrders { command: 1, orders: vec![serde_json::from_str(r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":10,"price":100,"stopLoss":90,"takeProfit":110,"slTriggerType":"mark_price","tpTriggerType":"mark_price"}"#).unwrap()] }));
    h.reply(
        "/api/v1/st-orders",
        r#"{"code":"200000","data":{"orderId":"own-bracket"}}"#,
    );
    h.ws("/contractMarket/tradeOrders", r#"{"orderId":"own-bracket","symbol":"XBTUSDTM","side":"buy","orderType":"limit","type":"open","status":"open","size":10,"filledSize":1,"remainSize":9,"price":"100","ts":1610000000001000000}"#);
    h.pace();
    if reconcile {
        let index = h.actions.iter().position(|action| matches!(action, Action::SetTimer { at_ms, .. } if *at_ms == 1610000000500.0)).unwrap();
        let Action::SetTimer { timer, at_ms } = h.actions.remove(index) else {
            unreachable!()
        };
        h.now = at_ms;
        h.event(Event::TimerFired { timer });
        h.reply("/positions", r#"{"code":"200000","data":[]}"#);
        h.reply("/orders?", &Harness::page(r#"{"id":"own-bracket","symbol":"XBTUSDTM","type":"limit","side":"buy","size":10,"filledSize":1,"price":"100","createdAt":1610000000000,"reduceOnly":false,"closeOrder":false,"timeInForce":"GTC","postOnly":false}"#, 1));
        h.reply("/stopOrders?", EMPTY);
    }
    h.event(Event::Command(Command::AmendOrder {
        command: 2,
        id: "own-bracket".into(),
        price: Some(101.0),
        amount: None,
    }));
    h.in_band();
    h.reply(
        "/orders/own-bracket",
        r#"{"code":"200000","data":{"cancelledOrderIds":["own-bracket"]}}"#,
    );
    h.pace();
    h.reply("/orders/own-bracket", r#"{"code":"200000","data":{"id":"own-bracket","isActive":false,"cancelExist":true,"size":10,"filledSize":1}}"#);
    h.pace();
    let body = h.http("/api/v1/st-orders").body.unwrap();
    for expected in [
        r#""size":"9""#,
        r#""triggerStopDownPrice":"90""#,
        r#""triggerStopUpPrice":"110""#,
        r#""stopPriceType":"MP""#,
    ] {
        assert!(body.contains(expected), "{body}");
    }
}

#[test]
fn own_bracket_amend_before_reconciliation_retains_both_protections() {
    amend_own_bracket(false);
}

#[test]
fn own_bracket_amend_after_delayed_rest_retains_both_protections() {
    amend_own_bracket(true);
}

#[test]
fn cancellation_proof_cannot_lag_newer_open_or_terminal_stream_fills() {
    for terminal in [false, true] {
        let mut h = Harness::new();
        h.ready();
        let id = "5cdfc138b21023a909e5ad55";
        h.event(Event::Command(Command::AmendOrder {
            command: 1,
            id: id.into(),
            price: Some(91.0),
            amount: None,
        }));
        h.in_band();
        h.reply(
            &format!("/orders/{id}"),
            r#"{"code":"200000","data":{"cancelledOrderIds":["5cdfc138b21023a909e5ad55"]}}"#,
        );
        h.pace();
        let stale = h.http(&format!("/orders/{id}"));
        let event = if terminal { "canceled" } else { "match" };
        h.ws("/contractMarket/tradeOrders", &format!(r#"{{"orderId":"{id}","symbol":"XBTUSDTM","side":"buy","orderType":"limit","type":"{event}","status":"open","size":10,"filledSize":6,"remainSize":4,"price":"90","ts":1610000000021000000}}"#));
        if terminal {
            assert!(h.engine.store().order(id).is_none());
        }
        h.respond(&stale, 200, &format!(r#"{{"code":"200000","data":{{"id":"{id}","isActive":false,"cancelExist":true,"size":10,"filledSize":4}}}}"#));
        assert!(!h.actions.iter().any(|action| matches!(action, Action::Http(request) if request.method == safe_cex_engine::Method::Post && request.url.contains("/api/v1/orders"))));
        h.advance(100.0);
        h.reply(&format!("/orders/{id}"), &format!(r#"{{"code":"200000","data":{{"id":"{id}","isActive":false,"cancelExist":true,"size":10,"filledSize":6}}}}"#));
        h.pace();
        let body = h.http("/api/v1/orders").body.unwrap();
        assert!(body.contains(r#""size":"4""#), "{body}");
    }
}

#[test]
fn newer_terminal_fills_after_confirmation_abort_the_queued_replacement() {
    let mut h = Harness::new();
    h.ready();
    let id = "5cdfc138b21023a909e5ad55";
    h.event(Event::Command(Command::AmendOrder {
        command: 1,
        id: id.into(),
        price: Some(91.0),
        amount: None,
    }));
    h.in_band();
    h.reply(
        &format!("/orders/{id}"),
        r#"{"code":"200000","data":{"cancelledOrderIds":["5cdfc138b21023a909e5ad55"]}}"#,
    );
    h.pace();
    h.reply(&format!("/orders/{id}"), &format!(r#"{{"code":"200000","data":{{"id":"{id}","isActive":false,"cancelExist":true,"size":10,"filledSize":4}}}}"#));
    h.ws("/contractMarket/tradeOrders", &format!(r#"{{"orderId":"{id}","symbol":"XBTUSDTM","side":"buy","orderType":"limit","type":"canceled","size":10,"filledSize":6,"remainSize":0,"price":"90","ts":1610000000021000000}}"#));
    h.pace();
    assert!(!h.actions.iter().any(|action| matches!(action, Action::Http(request) if request.method == safe_cex_engine::Method::Post && request.url.contains("/api/v1/orders"))));
    h.pace();
    assert!(h.actions.iter().any(|action| matches!(action, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 1, error }) if error.legacy_text().contains("newer fills"))));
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
            scale: 500.0 / POLL_MS,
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
    assert_eq!(fast[0].1, now + 501.0);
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
    engine.handle(now + 501.0, Event::TimerFired { timer: fast[0].0 });
    assert!(!engine.drain_actions().any(|a| matches!(a, Action::Http(_))));
    engine.handle(
        now + 90_000.0,
        Event::PollScaleChanged {
            scale: 500.0 / POLL_MS,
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
    assert_eq!(resumed[0].1, now + 90_500.0);
    engine.handle(
        now + 90_500.0,
        Event::TimerFired {
            timer: resumed[0].0,
        },
    );
    let reads: Vec<_> = support::actions(engine)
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
    let completed_at = now + 90_501.0;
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
    let mut h = Harness::new();
    h.ready();
    let now = h.now;
    let engine = &mut h.engine;
    let (now, mut reads) = policy_poll_read(engine, now, "/positions");
    for _ in 0..12 {
        if reads.is_empty() {
            break;
        }
        for r in reads {
            let body = if r.url.contains("/positions") {
                r#"{"code":"200000","data":[]}"#
            } else if r.url.contains("account-overview") {
                r#"{"code":"200000","data":{"availableBalance":"950","orderMargin":"50","accountEquity":"1010","unrealisedPNL":"10"}}"#
            } else {
                EMPTY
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

#[test]
fn urgent_repair_replaces_parked_poll_without_orphan_registration() {
    let mut h = Harness::new();
    h.ready();
    h.event(Event::PollScaleChanged {
        scale: f64::INFINITY,
    });
    h.actions.clear();
    h.ws("/contract/position:XBTUSDTM", POSITION);
    h.advance(500.0);
    let reads: Vec<_> = h
        .actions
        .drain(..)
        .filter_map(|a| match a {
            Action::Http(r) => Some(r),
            _ => None,
        })
        .collect();
    assert!(reads.iter().any(|r| r.url.contains("/positions")));
    for r in reads {
        let body = if r.url.contains("/positions") {
            r#"{"code":"200000","data":[]}"#
        } else {
            EMPTY
        };
        h.respond(&r, 200, body);
    }
    h.actions.clear();
    h.event(Event::PollScaleChanged {
        scale: 1_000.0 / POLL_MS,
    });
    let times: Vec<_> = h
        .actions
        .iter()
        .filter_map(|a| match a {
            Action::SetTimer { at_ms, .. } => Some(*at_ms),
            _ => None,
        })
        .collect();
    assert_eq!(times, vec![h.now + 1_000.0]);
}
// ETHUSDCM is deliberately filtered (USDC-settled); BADUSDTM is malformed (numeric status).
const PARTIAL_MARKETS: &str = r#"{"code":"200000","data":[{"symbol":"XBTUSDTM","baseCurrency":"XBT","quoteCurrency":"USDT","settleCurrency":"USDT","status":"Open","lotSize":1,"tickSize":0.1,"multiplier":0.001,"maxOrderQty":100000,"maxLeverage":100},{"symbol":"ETHUSDCM","baseCurrency":"ETH","quoteCurrency":"USDC","settleCurrency":"USDC","status":"Open","lotSize":1,"tickSize":0.01,"multiplier":0.01,"maxOrderQty":100000,"maxLeverage":100},{"symbol":"BADUSDTM","baseCurrency":"BAD","quoteCurrency":"USDT","settleCurrency":"USDT","status":1,"lotSize":1,"tickSize":0.01,"multiplier":1,"maxOrderQty":100000,"maxLeverage":100}]}"#;

#[test]
fn owned_position_outside_partial_catalogue_never_guesses_lot_multiplier() {
    // A filtered market's position is skipped and the rest commits; a malformed one holds.
    for (symbol, held) in [
        ("ETHUSDCM", false),
        ("MISSINGUSDTM", false),
        ("BADUSDTM", true),
    ] {
        let mut h = Harness::with_markets(PARTIAL_MARKETS);
        h.reply(
            "/positions",
            &format!(
                r#"{{"code":"200000","data":[{}]}}"#,
                POSITION.replace("XBTUSDTM", symbol)
            ),
        );
        assert_eq!(h.engine.store().loaded().positions, !held, "{symbol}");
        h.ws(
            &format!("/contract/position:{symbol}"),
            &POSITION.replace("XBTUSDTM", symbol),
        );
        assert!(h.engine.store().positions().is_empty(), "{symbol}");
        let needle = if held {
            "owned position market unavailable".to_owned()
        } else {
            format!("Skipping KuCoin position on uncatalogued market {symbol}")
        };
        assert!(h.actions.iter().any(|action| matches!(action,
            Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { message, .. })) if message.contains(&needle))), "{symbol}");
    }
}

#[test]
fn owned_position_and_order_on_filtered_market_are_skipped_and_the_account_loads() {
    let mut h = Harness::with_markets(PARTIAL_MARKETS);
    let filtered = POSITION.replace("XBTUSDTM", "ETHUSDCM");
    h.reply(
        "/positions",
        &format!(r#"{{"code":"200000","data":[{POSITION},{filtered}]}}"#),
    );
    h.reply("/account-overview",r#"{"code":"200000","data":{"availableBalance":"950","orderMargin":"50","accountEquity":"1010","unrealisedPNL":"10"}}"#);
    h.reply(
        "/getPositionMode",
        r#"{"code":"200000","data":{"positionMode":0}}"#,
    );
    let filtered_order = ORDER
        .replace("XBTUSDTM", "ETHUSDCM")
        .replace("5cdfc138b21023a909e5ad55", "filtered-order");
    h.reply(
        "/orders?",
        &format!(
            r#"{{"code":"200000","data":{{"currentPage":1,"totalPage":1,"totalNum":2,"items":[{ORDER},{filtered_order}]}}}}"#
        ),
    );
    h.reply("/stopOrders?", EMPTY);
    let store = h.engine.store();
    let loaded = store.loaded();
    assert!(loaded.positions && loaded.balance && loaded.orders);
    assert_eq!(store.positions_complete_except().join(","), "ETHUSDCM");
    assert_eq!(store.balance().total, 1010.0);
    assert_eq!(store.positions().len(), 1);
    assert_eq!(store.positions()[0].symbol, "BTCUSDT");
    assert_eq!(store.orders().len(), 1);
    assert_eq!(store.orders()[0].id, "5cdfc138b21023a909e5ad55");
    assert!(h.actions.iter().any(|action| matches!(action,
        Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { message, .. })) if message.contains("Skipping KuCoin order on uncatalogued market ETHUSDC"))));
}

#[test]
fn unknown_working_order_rejects_unknown_lot_sizing_but_terminal_rows_do_not() {
    for (symbol, status, loaded) in [
        ("BADUSDTM", "open", false),
        ("BADUSDTM", "canceled", true),
        ("ETHUSDCM", "open", true),
        ("MISSINGUSDTM", "open", true),
    ] {
        let mut h = Harness::with_markets(PARTIAL_MARKETS);
        let order = ORDER.replace("XBTUSDTM", symbol).replace("open", status);
        h.reply("/orders?", &Harness::page(&order, 1));
        h.reply("/stopOrders?", EMPTY);
        assert_eq!(
            h.engine.store().loaded().orders,
            loaded,
            "{symbol} {status}"
        );
        assert!(h.engine.store().orders().is_empty(), "{symbol} {status}");
        if !loaded {
            h.ws("/contractMarket/tradeOrders", &order);
            assert!(h.engine.store().orders().is_empty());
            h.reply("/orders?", &Harness::page(ORDER, 1));
            assert!(h.engine.store().loaded().orders);
            assert_eq!(h.engine.store().orders()[0].amount, 0.01);
        }
    }
}

#[test]
fn partial_catalogue_commits_then_rereads_without_a_second_account_start() {
    let mut h = Harness::with_markets(PARTIAL_MARKETS);
    assert!(h.engine.store().market("BADUSDT").is_none());
    h.ready();
    let i = h
        .actions
        .iter()
        .position(|a| {
            matches!(a, Action::SetTimer { at_ms, .. } if jittered(*at_ms - 1610000000000.0, 1000.0))
        })
        .expect("partial catalogue retry");
    let Action::SetTimer { timer, at_ms } = h.actions.remove(i) else {
        unreachable!()
    };
    h.actions.clear();
    h.now = at_ms;
    h.event(Event::TimerFired { timer });
    h.reply(
        "/contracts/active",
        &PARTIAL_MARKETS.replace(r#""status":1"#, r#""status":"Open""#),
    );
    assert!(
        h.engine.store().market("BADUSDT").is_some(),
        "repaired market"
    );
    assert!(h.engine.store().market("BTCUSDT").is_some());
    assert!(
        !h.actions.iter().any(|a| matches!(
            a,
            Action::Http(_) | Action::WsConnect { .. } | Action::SetTimer { .. }
        )),
        "no ticker reseed, account restart or further retry: {:?}",
        h.actions
    );
    assert!(h.engine.store().loaded().positions);
    assert_eq!(h.engine.store().positions().len(), 1);
}

#[test]
fn unknown_terminal_execution_never_guesses_fill_size_or_removes_another_symbol_order() {
    let mut h = Harness::new();
    h.ready();
    let before = h.engine.store().orders().to_vec();
    h.fill_rows();
    h.ws("/contractMarket/tradeOrders", r#"{"id":"5cdfc138b21023a909e5ad55","symbol":"MISSINGUSDTM","type":"filled","status":"done","side":"buy","size":10,"filledSize":10,"matchSize":10,"matchPrice":100,"tradeId":"unmapped-execution"}"#);
    assert_eq!(h.engine.store().orders(), before);
    assert!(h.fill_rows().is_empty());
    assert!(h.actions.iter().any(|action| matches!(action,
        Action::Notice(safe_cex_engine::Notice::Event(safe_cex_engine::LogEvent { message, .. })) if message.contains("market unavailable"))));
}

#[test]
fn account_reconciliation_starts_without_the_private_socket() {
    let mut h = Harness {
        engine: support::credentials::engine(
            Options {
                key: Some("key".into()),
                secret: Some("secret".into()),
                passphrase: Some("passphrase".into()),
                ..Default::default()
            },
            Kucoin::new,
        ),
        actions: vec![],
        failures: vec![],
        now: 1610000000000.0,
        socket: SocketId(0),
    };
    h.engine.start(h.now);
    h.collect();
    h.reply("/contracts/active", MARKET);
    h.reply("/allTickers", TICKERS);
    let bullet = h.http("/bullet-private");
    h.respond(&bullet, 503, "unavailable");
    h.ready();
    assert!(h.engine.store().loaded().positions);
    assert!(h.engine.store().loaded().orders);
}

#[test]
fn unmappable_order_row_does_not_freeze_the_order_snapshot() {
    let mut h = Harness::new();
    h.reply(
        "/positions",
        &format!(r#"{{"code":"200000","data":[{POSITION}]}}"#),
    );
    h.reply("/account-overview",r#"{"code":"200000","data":{"availableBalance":"950","orderMargin":"50","accountEquity":"1010","unrealisedPNL":"10"}}"#);
    h.reply(
        "/getPositionMode",
        r#"{"code":"200000","data":{"positionMode":0}}"#,
    );
    let site = ORDER
        .replace("5cdfc138b21023a909e5ad55", "site-twap")
        .replace("\"size\":10", "\"size\":\"lots\"");
    h.reply(
        "/orders?",
        &format!(
            r#"{{"code":"200000","data":{{"currentPage":1,"totalPage":1,"totalNum":2,"items":[{ORDER},{site}]}}}}"#
        ),
    );
    h.reply("/stopOrders?", EMPTY);
    assert!(h.engine.store().loaded().orders);
    assert!(h.engine.store().order("5cdfc138b21023a909e5ad55").is_some());
    assert!(h.engine.store().order("site-twap").is_none());
}

#[test]
fn unmappable_position_row_does_not_block_the_position_snapshot() {
    let mut h = Harness::new();
    let bad = POSITION.replace("\"currentQty\":10", "\"currentQty\":\"lots\"");
    h.reply(
        "/positions",
        &format!(r#"{{"code":"200000","data":[{bad}]}}"#),
    );
    assert!(h.engine.store().loaded().positions);
}

#[test]
fn unmappable_parent_row_keeps_its_attached_protection_legs() {
    let mut h = Harness::new();
    let attached = ORDER.replace(
        "\"createdAt\"",
        "\"triggerStopDownPrice\":80,\"triggerStopUpPrice\":120,\"createdAt\"",
    );
    h.reply(
        "/positions",
        &format!(r#"{{"code":"200000","data":[{POSITION}]}}"#),
    );
    h.reply("/account-overview",r#"{"code":"200000","data":{"availableBalance":"950","orderMargin":"50","accountEquity":"1010","unrealisedPNL":"10"}}"#);
    h.reply(
        "/getPositionMode",
        r#"{"code":"200000","data":{"positionMode":0}}"#,
    );
    h.reply("/orders?", &Harness::page(&attached, 1));
    h.reply("/stopOrders?", EMPTY);
    let ids = [
        "5cdfc138b21023a909e5ad55",
        "5cdfc138b21023a909e5ad55__stop_loss",
        "5cdfc138b21023a909e5ad55__take_profit",
    ];
    let before: Vec<_> = ids
        .iter()
        .map(|id| h.engine.store().order(id).cloned().expect("seeded order"))
        .collect();
    h.poll();
    h.reply(
        "/orders?",
        &Harness::page(&attached.replace("\"size\":10", "\"size\":\"lots\""), 1),
    );
    h.reply("/stopOrders?", EMPTY);
    let after: Vec<_> = ids
        .iter()
        .map(|id| h.engine.store().order(id).cloned())
        .collect();
    assert_eq!(after, before.into_iter().map(Some).collect::<Vec<_>>());
}

#[test]
fn unmappable_position_row_keeps_the_stored_position() {
    let mut h = Harness::new();
    h.ready();
    let before = h.engine.store().positions().to_vec();
    assert_eq!(before.len(), 1);
    h.poll();
    let bad = POSITION.replace("\"currentQty\":10", "\"currentQty\":\"lots\"");
    h.reply(
        "/positions",
        &format!(r#"{{"code":"200000","data":[{bad}]}}"#),
    );
    assert_eq!(h.engine.store().positions(), before.as_slice());
}

#[test]
fn position_row_without_a_symbol_no_longer_discards_the_position_snapshot() {
    let mut h = Harness::new();
    h.ready();
    let before = h.engine.store().positions()[0].contracts;
    h.poll();
    let grown = POSITION
        .replace("\"currentQty\":10", "\"currentQty\":20")
        .replace("1610000000000", "1610000001000");
    h.reply(
        "/positions",
        &format!(r#"{{"code":"200000","data":[{{"currentQty":"lots"}},{grown}]}}"#),
    );
    let positions = h.engine.store().positions();
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].contracts, before * 2.0);
}

#[test]
fn rejected_position_row_logs_an_error_only_when_no_stored_copy_is_kept() {
    use safe_cex_engine::Level;
    let mut h = Harness::new();
    h.ready();
    let poll = |h: &mut Harness, rows: &str| {
        h.poll();
        let read = h.http("/positions");
        let start = h.actions.len();
        h.respond(
            &read,
            200,
            &format!(r#"{{"code":"200000","data":[{rows}]}}"#),
        );
        let levels: Vec<_> = h.actions[start..]
            .iter()
            .filter_map(|a| match a {
                Action::Notice(safe_cex_engine::Notice::Event(event))
                    if event.message.contains("KuCoin skipped") =>
                {
                    Some(event.level)
                }
                _ => None,
            })
            .collect();
        h.reply("/orders?", &Harness::page(ORDER, 1));
        h.reply("/stopOrders?", EMPTY);
        if h.actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("/account-overview")))
        {
            h.reply("/account-overview",r#"{"code":"200000","data":{"availableBalance":"950","orderMargin":"50","accountEquity":"1010","unrealisedPNL":"10"}}"#);
        }
        levels
    };
    let unnamed = r#"{"currentQty":"lots"}"#;
    let bad = POSITION.replace("\"currentQty\":10", "\"currentQty\":\"lots\"");
    assert_eq!(
        poll(&mut h, &format!("{unnamed},{POSITION}")),
        [Level::Warn]
    );
    assert_eq!(poll(&mut h, ""), []);
    assert!(h.engine.store().positions().is_empty());
    assert_eq!(poll(&mut h, unnamed), [Level::Error]);
    assert_eq!(poll(&mut h, &bad), [Level::Error]);
    assert_eq!(poll(&mut h, &bad), []);
}

#[test]
fn a_match_without_match_price_is_not_known_and_never_the_order_price() {
    let mut h = Harness::new();
    h.ready();
    h.engine.take_frame(h.now);
    let matched = r#"{"orderId":"5cdfc138b21023a909e5ad55","symbol":"XBTUSDTM","type":"match","orderType":"limit","status":"match","side":"buy","price":"90","size":10,"filledSize":3,"remainSize":7,"matchSize":1,"tradeId":"1794175373645","ts":1610000000001000000}"#;
    h.ws("/contractMarket/tradeOrders", matched);
    assert_eq!(h.fill_rows(), vec![(0.0, 0.001)]);
}

#[test]
fn a_balance_row_missing_secondary_fields_still_updates_the_balance() {
    let mut h = Harness::new();
    h.reply(
        "/positions",
        &format!(r#"{{"code":"200000","data":[{POSITION}]}}"#),
    );
    h.reply(
        "/account-overview",
        r#"{"code":"200000","data":{"availableBalance":"1950","accountEquity":"2010"}}"#,
    );
    h.reply(
        "/getPositionMode",
        r#"{"code":"200000","data":{"positionMode":0}}"#,
    );
    h.reply("/orders?", &Harness::page(ORDER, 1));
    h.reply("/stopOrders?", EMPTY);
    assert!(h.engine.store().loaded().balance);
    assert_eq!(h.engine.store().balance().total, 2010.0);
}

#[test]
fn a_refused_key_ends_the_start_with_the_reason() {
    let mut h = Harness::new();
    let body = r#"{"code":"400003","msg":"KC-API-KEY not exists"}"#;
    let mut failed = 0;
    for _ in 0..24 {
        let requests: Vec<_> = std::mem::take(&mut h.actions)
            .into_iter()
            .filter_map(|a| match a {
                Action::Http(r) => Some(r),
                Action::Notice(safe_cex_engine::Notice::StartupFailed { .. }) => {
                    failed += 1;
                    None
                }
                _ => None,
            })
            .collect();
        for r in &requests {
            h.respond(r, 200, body);
        }
    }
    assert_eq!(failed, 1);
}

fn private_read_notice(h: &Harness, path: &str) -> safe_cex_engine::LogEvent {
    h.actions
        .iter()
        .rev()
        .find_map(|action| match action {
            Action::Notice(safe_cex_engine::Notice::Event(event))
                if matches!(event.code, "request.failed" | "auth.rejected")
                    && event.message.starts_with("KuCoin private read failed:")
                    && event.message.contains(path) =>
            {
                Some(event.clone())
            }
            _ => None,
        })
        .expect("terminal private read diagnostic")
}

#[test]
fn private_read_http_refusals_keep_status_code_message_and_source_without_data() {
    for (path, status, native_code, attempts) in [
        ("/orders?", 401, "400004", 3),
        ("/stopOrders?", 401, "400004", 3),
        ("/account-overview?", 401, "400004", 3),
        ("/getPositionMode", 401, "400004", 3),
        ("/account-overview?", 200, "400005", 2),
    ] {
        let mut h = Harness::new();
        let body = format!(
            r#"{{"code":"{native_code}","msg":"Invalid KC-API-PASSPHRASE","data":{{"secret":"response-data-must-not-escape"}}}}"#
        );
        for _ in 0..attempts {
            let request = h.http(path);
            assert!(
                request
                    .headers
                    .contains(&("KC-API-KEY-VERSION", "2".into()))
            );
            h.respond(&request, status, &body);
        }
        let event = private_read_notice(&h, path);
        assert!(
            event
                .message
                .contains(&format!("source=http signError=false HTTP={status}")),
            "{}",
            event.message
        );
        assert!(event.message.contains(native_code));
        assert!(event.message.contains("Invalid KC-API-PASSPHRASE"));
        assert!(event.fields.contains(&("venueCode", native_code.into())));
        assert!(
            event
                .fields
                .contains(&("venueMessage", "Invalid KC-API-PASSPHRASE".into()))
        );
        assert!(!format!("{event:?}").contains("response-data-must-not-escape"));
    }
}

#[test]
fn malformed_http_and_transport_failure_diagnostics_are_distinct_and_do_not_dump_text() {
    for transport in [false, true] {
        let mut h = Harness::new();
        for _ in 0..3 {
            let request = h.http("/account-overview?");
            if transport {
                h.event(Event::HttpFailed {
                    request: request.id,
                    error: "transport-with-sensitive-sentinel",
                });
            } else {
                h.respond(&request, 503, "<html>body-with-sensitive-sentinel</html>");
            }
        }
        let event = private_read_notice(&h, "/account-overview?");
        assert!(
            event.message.contains(if transport {
                "source=transport signError=false HTTP=none"
            } else {
                "source=http signError=false HTTP=503"
            }),
            "{}",
            event.message
        );
        assert!(event.message.contains("code=none msg=none"));
        assert!(!format!("{event:?}").contains("sensitive-sentinel"));
    }
}

#[test]
fn local_signing_refusal_reports_a_sign_error_and_sends_no_private_read() {
    use safe_cex_engine::signing::{
        Capability, KeyRef, SignError, SignFuture, SignRequest, SignResult, Signer,
    };
    struct RefuseRead(safe_cex_crypto::signer::LocalSigner);
    impl Signer for RefuseRead {
        fn sign(&self, request: SignRequest) -> SignFuture {
            self.0.sign(request)
        }
        fn can_sign(
            &self,
            key: &KeyRef,
            algorithm: safe_cex_engine::signing::Algorithm,
        ) -> Capability {
            self.0.can_sign(key, algorithm)
        }
        fn sign_ready(&self, request: &SignRequest) -> Option<Result<SignResult, SignError>> {
            Some(if request.context.path.contains("account-overview") {
                Err(SignError::Refused)
            } else {
                self.0.sign_now(request)
            })
        }
    }
    let (options, provider, identities) = Options {
        key: Some("key".into()),
        secret: Some("secret".into()),
        passphrase: Some("passphrase".into()),
        ..Default::default()
    }
    .prepare();
    let mut engine = safe_cex_engine::test_support::seeded_engine(Kucoin::new(options));
    engine.set_identities(identities).unwrap();
    engine
        .set_signer(Some(std::sync::Arc::new(RefuseRead(provider))))
        .unwrap();
    let h = Harness::with_engine(MARKET, engine);
    let event = private_read_notice(&h, "/account-overview?");
    assert!(
        event
            .message
            .contains("source=signing signError=true HTTP=none"),
        "{}",
        event.message
    );
    assert!(
        event
            .message
            .contains("Signing provider refused the request")
    );
    assert!(event.message.contains("code=none msg=none"));
    assert!(!h.actions.iter().any(
        |action| matches!(action, Action::Http(request) if request.url.contains("account-overview"))
    ));
}

#[test]
fn native_stop_limit_rows_keep_limit_price_across_sparse_stop_events() {
    let mut h = Harness::new();
    h.ready();
    let row = r#"{"orderId":"stop-limit","symbol":"XBTUSDTM","type":"open","orderType":"limit","status":"open","side":"sell","stop":"down","stopPrice":"80","price":"79","stopPriceType":"MP","size":10,"filledSize":0,"reduceOnly":true,"closeOrder":false,"postOnly":false,"timeInForce":"GTC"}"#;
    h.ws("/contractMarket/advancedOrders", row);
    let original = h.engine.store().order("stop-limit").unwrap();
    assert_eq!(original.kind, OrderType::StopLoss);
    assert_eq!(original.price, 80.0);
    assert_eq!(
        original.extra.as_ref().unwrap().conditional_order_price,
        Some(79.0)
    );
    h.ws("/contractMarket/advancedOrders", r#"{"orderId":"stop-limit","symbol":"XBTUSDTM","type":"open","orderType":"stop","side":"sell","stop":"down","stopPrice":"80","stopPriceType":"MP","size":10,"ts":1610000000500000000}"#);
    let sparse = h.engine.store().order("stop-limit").unwrap();
    assert_eq!(
        sparse.extra.as_ref().unwrap().conditional_order_price,
        Some(79.0)
    );
    assert_eq!(sparse.close, Some(false));
}

#[test]
fn native_stop_limit_rest_rows_keep_a_separate_limit_price() {
    let mut h = Harness::new();
    h.ready();
    h.poll();
    h.reply("/stopOrders?", &Harness::page(r#"{"id":"rest-limit","symbol":"XBTUSDTM","type":"limit","status":"open","side":"sell","stop":"down","stopPrice":"80","price":"79","stopPriceType":"MP","size":10,"filledSize":0,"reduceOnly":true,"closeOrder":false,"postOnly":false,"timeInForce":"GTC"}"#, 1));
    h.reply("/orders?", EMPTY);
    h.reply(
        "/positions",
        &format!(r#"{{"code":"200000","data":[{POSITION}]}}"#),
    );
    let order = h.engine.store().order("rest-limit").unwrap();
    assert_eq!(order.kind, OrderType::StopLoss);
    assert_eq!(order.price, 80.0);
    assert_eq!(
        order.extra.as_ref().unwrap().conditional_order_price,
        Some(79.0)
    );
}

#[test]
fn newer_fills_voiding_a_400005_resend_after_a_released_replacement_is_unknown() {
    let mut h = Harness::new();
    h.ready();
    let id = "5cdfc138b21023a909e5ad55";
    h.event(Event::Command(Command::AmendOrder {
        command: 1,
        id: id.into(),
        price: Some(91.0),
        amount: None,
    }));
    h.in_band();
    h.reply(
        &format!("/orders/{id}"),
        r#"{"code":"200000","data":{"cancelledOrderIds":["5cdfc138b21023a909e5ad55"]}}"#,
    );
    h.pace();
    h.reply(&format!("/orders/{id}"), &format!(r#"{{"code":"200000","data":{{"id":"{id}","isActive":false,"cancelExist":true,"size":10,"filledSize":4}}}}"#));
    h.pace();
    let place = h.http("/api/v1/orders");
    h.ws("/contractMarket/tradeOrders", &format!(r#"{{"orderId":"{id}","symbol":"XBTUSDTM","side":"buy","orderType":"limit","type":"canceled","size":10,"filledSize":6,"remainSize":0,"price":"90","ts":1610000000021000000}}"#));
    let before = h.actions.len();
    h.respond(
        &place,
        200,
        r#"{"code":"400005","msg":"Invalid KC-API-SIGN"}"#,
    );
    h.pace();
    assert!(
        !h.actions[before..]
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.method == safe_cex_engine::Method::Post))
    );
    // then: one CommandFailed with Outcome::Unknown, and one order.outcome_unknown event whose request = place.id
    let failed: Vec<_> = h.actions[before..]
        .iter()
        .filter_map(|a| match a {
            Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 1, error }) => {
                Some(error)
            }
            _ => None,
        })
        .collect();
    assert_eq!(failed.len(), 1, "{:?}", h.actions);
    assert_eq!(failed[0].outcome, Some(safe_cex_engine::Outcome::Unknown));
    let events: Vec<_> = h.actions[before..]
        .iter()
        .filter_map(|a| match a {
            Action::Notice(safe_cex_engine::Notice::Event(event))
                if event.code == "order.outcome_unknown" =>
            {
                Some(event)
            }
            _ => None,
        })
        .collect();
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        events[0]
            .fields
            .contains(&("request", place.id.0.to_string().into())),
        "{:?}",
        events[0].fields
    );
}

const REVIEW_ID: &str = "5cdfc138b21023a909e5ad55";
fn review_amend_until_confirm(h: &mut Harness) -> HttpRequest {
    h.ready();
    h.event(Event::Command(Command::AmendOrder {
        command: 1,
        id: REVIEW_ID.into(),
        price: Some(91.0),
        amount: None,
    }));
    h.in_band();
    h.reply(
        &format!("/orders/{REVIEW_ID}"),
        r#"{"code":"200000","data":{"cancelledOrderIds":["5cdfc138b21023a909e5ad55"]}}"#,
    );
    h.pace();
    h.http(&format!("/orders/{REVIEW_ID}"))
}
fn review_confirm(h: &mut Harness, confirm: &HttpRequest) {
    h.respond(confirm, 200, r#"{"code":"200000","data":{"id":"5cdfc138b21023a909e5ad55","isActive":false,"cancelExist":true,"size":10,"filledSize":2}}"#);
}
fn review_late_fill(h: &mut Harness) {
    h.ws("/contractMarket/tradeOrders", r#"{"orderId":"5cdfc138b21023a909e5ad55","symbol":"XBTUSDTM","orderType":"limit","side":"buy","type":"match","status":"done","size":"10","filledSize":"3","remainSize":"0","price":"90","matchPrice":"90","matchSize":"1","tradeId":"late-3","ts":1610000000001000000}"#);
}
fn review_events(h: &Harness) -> Vec<safe_cex_engine::LogEvent> {
    h.actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(safe_cex_engine::Notice::Event(e))
                if e.code == "order.outcome_unknown" =>
            {
                Some(e.clone())
            }
            _ => None,
        })
        .collect()
}
fn review_terminal(h: &Harness) -> safe_cex_engine::VenueError {
    h.actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 1, error }) => {
                Some(error.clone())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no terminal: {:?}", h.actions))
}
fn review_writes(h: &Harness) -> usize {
    h.actions
        .iter()
        .filter(|a| matches!(a, Action::Http(r) if r.url.contains("/api/v1/orders") && r.method == safe_cex_engine::Method::Post))
        .count()
}

#[test]
fn review_newer_fills_void_the_400005_resend_is_unknown_once() {
    for status in [200u16, 400] {
        let mut h = Harness::new();
        let confirm = review_amend_until_confirm(&mut h);
        review_confirm(&mut h, &confirm);
        h.pace();
        let first = h.http("/api/v1/orders");
        review_late_fill(&mut h);
        h.respond(
            &first,
            status,
            r#"{"code":"400005","msg":"Invalid KC-API-SIGN"}"#,
        );
        assert_eq!(
            review_writes(&h),
            0,
            "{status}: the voided resend never sends"
        );
        h.pace();
        let error = review_terminal(&h);
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{status}: {error:?}"
        );
        assert!(
            error.message.contains("Check your open orders"),
            "{error:?}"
        );
        let events = review_events(&h);
        assert_eq!(events.len(), 1, "{status}: {events:?}");
        let keys: Vec<_> = events[0].fields.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, ["command", "outcome", "request", "status"]);
        assert!(
            events[0]
                .fields
                .contains(&("request", first.id.0.to_string().into()))
        );
        assert!(events[0].fields.contains(&("status", status.into())));
    }
}

#[test]
fn review_newer_fills_before_any_release_stay_silent() {
    let mut h = Harness::new();
    let confirm = review_amend_until_confirm(&mut h);
    review_confirm(&mut h, &confirm);
    review_late_fill(&mut h);
    h.pace();
    assert_eq!(review_writes(&h), 0, "{:?}", h.actions);
    h.pace();
    let error = review_terminal(&h);
    assert_ne!(
        error.outcome,
        Some(safe_cex_engine::Outcome::Unknown),
        "{error:?}"
    );
    assert!(review_events(&h).is_empty());
}

#[test]
fn review_lost_resend_is_unknown_without_a_kucoin_event() {
    let mut h = Harness::new();
    let confirm = review_amend_until_confirm(&mut h);
    review_confirm(&mut h, &confirm);
    h.pace();
    let first = h.http("/api/v1/orders");
    h.respond(
        &first,
        400,
        r#"{"code":"400005","msg":"Invalid KC-API-SIGN"}"#,
    );
    let second = h.http("/api/v1/orders");
    h.event(Event::HttpFailed {
        request: second.id,
        error: "connection reset",
    });
    h.pace();
    let error = review_terminal(&h);
    assert_eq!(
        error.outcome,
        Some(safe_cex_engine::Outcome::Unknown),
        "{error:?}"
    );
    // A released resend lost in transport is the transport's Unknown, not an unsent resend:
    // the engine-sealed hook reports it once, for the resend and with no status.
    let events = review_events(&h);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        events[0]
            .fields
            .contains(&("request", second.id.0.to_string().into())),
        "{events:?}"
    );
    assert!(
        !events[0].fields.iter().any(|(key, _)| *key == "status"),
        "{events:?}"
    );
}

/// The live event of 2026-12-23 with a synthetic ID and size: no reason, no reduce-only flag.
fn market_order_event(event: &str, filled: u32) -> String {
    format!(
        r#"{{"symbol":"XBTUSDTM","orderType":"market","orderId":"own","marginMode":"CROSS","type":"{event}","price":"0","allCanceledSize":"{0}","tradeType":"trade","side":"sell","canceledSize":"{0}","positionSide":"BOTH","size":"6","filledSize":"{filled}","remainSize":"0","clientOid":"caller-id","status":"done","ts":1610000000001000000}}"#,
        6 - filled
    )
}

fn order_rejections(actions: &[Action]) -> Vec<String> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(safe_cex_engine::Notice::Event(event))
                if event.code == safe_cex_engine::log::code::ORDER_REJECTED =>
            {
                let reason = if event.message.contains("reduce-only") {
                    "largerThanPosition"
                } else if event.message.contains("post-only") {
                    "postOnly"
                } else {
                    "other"
                };
                let reason = ("exchangeCancel", reason.into());
                assert!(event.fields.contains(&reason), "{event:?}");
                Some(event.message.to_string())
            }
            _ => None,
        })
        .collect()
}

fn market_close_notices(order: &str, event: &str, stream_first: bool) -> Vec<String> {
    let mut h = Harness::new();
    h.ready();
    h.event(Event::Command(Command::PlaceOrders {
        command: 1,
        orders: vec![serde_json::from_str(order).unwrap()],
    }));
    let placement = h.http("/api/v1/orders");
    let reply = r#"{"code":"200000","data":{"orderId":"own"}}"#;
    if stream_first {
        h.ws("/contractMarket/tradeOrders", event);
        h.respond(&placement, 200, reply);
    } else {
        h.respond(&placement, 200, reply);
        h.ws("/contractMarket/tradeOrders", event);
    }
    // A replayed terminal event must not repeat the message.
    h.ws("/contractMarket/tradeOrders", event);
    h.pace();
    assert!(h.engine.store().order("own").is_none());
    order_rejections(&h.actions)
}

const MARKET_CLOSE: &str = r#"{"symbol":"BTCUSDT","type":"market","side":"sell","amount":6,"reduceOnly":true,"clientOrderId":"caller-id"}"#;

#[test]
fn an_unfilled_cancel_of_a_reduce_only_market_close_is_reported_once() {
    for stream_first in [false, true] {
        let notices = market_close_notices(
            MARKET_CLOSE,
            &market_order_event("canceled", 0),
            stream_first,
        );
        assert_eq!(
            notices,
            [
                "KuCoin cancelled your BTCUSDT reduce-only market sell without filling it, so it did not close anything. KuCoin does this when the order is larger than the open position. Check the position size and try again."
            ]
        );
    }
}

#[test]
fn other_order_endings_do_not_report_a_cancelled_close() {
    for (order, event) in [
        (MARKET_CLOSE, market_order_event("filled", 6)),
        (MARKET_CLOSE, market_order_event("canceled", 2)),
        (
            MARKET_CLOSE,
            market_order_event("canceled", 0).replace("caller-id", "placed-elsewhere"),
        ),
    ] {
        for stream_first in [false, true] {
            assert_eq!(
                market_close_notices(order, &event, stream_first),
                Vec::<String>::new(),
                "{order} {event}"
            );
        }
    }
}

#[test]
fn a_replayed_cancel_of_a_repeated_client_order_id_is_reported_once() {
    let mut h = Harness::new();
    h.ready();
    for command in [1, 2] {
        h.event(Event::Command(Command::PlaceOrders {
            command,
            orders: vec![serde_json::from_str(MARKET_CLOSE).unwrap()],
        }));
        let placement = h.http("/api/v1/orders");
        h.respond(
            &placement,
            200,
            r#"{"code":"200000","data":{"orderId":"own"}}"#,
        );
        h.pace();
    }
    for _ in 0..3 {
        h.ws(
            "/contractMarket/tradeOrders",
            &market_order_event("canceled", 0),
        );
    }
    assert_eq!(order_rejections(&h.actions).len(), 1);
}

fn resting_stop_row(size: u32) -> String {
    format!(
        r#"{{"id":"own-stop","symbol":"XBTUSDTM","type":"market","status":"open","side":"sell","stop":"down","stopPrice":"80","stopPriceType":"MP","size":{size},"filledSize":0,"closeOrder":false,"reduceOnly":true}}"#
    )
}

/// The live events of 2027-01-01 with a synthetic ID and sizes: no reason, no reduce-only flag.
fn stop_event(event: &str, size: u32) -> String {
    format!(
        r#"{{"createdAt":1610000000000,"marginMode":"CROSS","orderId":"own-stop","orderType":"stop","side":"sell","size":{size},"stop":"down","stopPrice":"80","stopPriceType":"MP","symbol":"XBTUSDTM","triggerSuccess":true,"ts":1610000001000000000,"type":"{event}"}}"#
    )
}

fn fired_order_event(event: &str, size: u32, filled: u32) -> String {
    format!(
        r#"{{"symbol":"XBTUSDTM","orderType":"market","orderId":"own-stop","marginMode":"CROSS","type":"{event}","price":"0","tradeType":"trade","side":"sell","canceledSize":"{}","positionSide":"BOTH","size":"{size}","filledSize":"{filled}","remainSize":"0","status":"done","ts":1610000001001000000}}"#,
        size - filled
    )
}

fn stop_notices(h: &Harness) -> Vec<&safe_cex_engine::LogEvent> {
    h.actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(safe_cex_engine::Notice::Event(event))
                if event.code == safe_cex_engine::log::code::STOP_CANCELLED_ON_FIRING =>
            {
                Some(event)
            }
            _ => None,
        })
        .collect()
}

/// A long of 10 lots and a resting stop for `size` of them.
fn with_resting_stop(size: u32) -> Harness {
    let mut h = Harness::new();
    h.ready();
    h.poll();
    h.reply("/stopOrders?", &Harness::page(&resting_stop_row(size), 1));
    h.reply("/orders?", &Harness::page(ORDER, 1));
    h.reply(
        "/positions",
        &format!(r#"{{"code":"200000","data":[{POSITION}]}}"#),
    );
    assert!(h.engine.store().order("own-stop").is_some());
    h
}

/// TEAL-1543: the position stays open without its stop, so the trader is told.
#[test]
fn a_stop_cancelled_as_it_fires_is_reported_once() {
    let mut h = with_resting_stop(20);
    h.ws(
        "/contractMarket/advancedOrders",
        &stop_event("triggered", 20),
    );
    for _ in 0..2 {
        h.ws(
            "/contractMarket/tradeOrders",
            &fired_order_event("canceled", 20, 0),
        );
    }
    let notices = stop_notices(&h);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(
        notices[0].message,
        "Your BTCUSDT stop loss was triggered, but KuCoin cancelled it (it was larger than the open position). Your position of 0.01 BTC is still open without this stop loss. Check your position and its stop."
    );
    for field in [
        ("orderId", "own-stop".into()),
        ("reduceOnly", true.into()),
        ("fired", true.into()),
    ] {
        assert!(notices[0].fields.contains(&field), "{:?}", notices[0]);
    }
    assert!(h.engine.store().order("own-stop").is_none());
}

/// The size is named only from a list that is whole and up to date.
#[test]
fn a_cancelled_take_profit_on_an_incomplete_list_names_no_size() {
    let mut h = Harness::new();
    h.ready();
    h.poll();
    let row = resting_stop_row(20).replace(r#""stop":"down""#, r#""stop":"up""#);
    h.reply("/stopOrders?", &Harness::page(&row, 1));
    h.reply("/orders?", &Harness::page(ORDER, 1));
    h.reply("/positions", &positions(POSITION));
    h.engine.store_mut().invalidate_positions();
    let up = |event: String| event.replace(r#""stop":"down""#, r#""stop":"up""#);
    h.ws(
        "/contractMarket/advancedOrders",
        &up(stop_event("triggered", 20)),
    );
    h.ws(
        "/contractMarket/tradeOrders",
        &fired_order_event("canceled", 20, 0),
    );
    let notices = stop_notices(&h);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(
        notices[0].message,
        "Your BTCUSDT take profit was triggered, but KuCoin cancelled it (it was larger than the open position). Your position may still be open. Check your position and its stop."
    );
}

#[test]
fn a_stop_that_filled_or_was_cancelled_before_it_fired_is_not_reported() {
    let mut filled = with_resting_stop(10);
    filled.ws(
        "/contractMarket/advancedOrders",
        &stop_event("triggered", 10),
    );
    filled.ws(
        "/contractMarket/tradeOrders",
        &fired_order_event("filled", 10, 10),
    );
    let mut cancelled = with_resting_stop(10);
    cancelled.ws("/contractMarket/advancedOrders", &stop_event("cancel", 10));
    let mut flat = with_resting_stop(10);
    flat.engine.store_mut().set_positions(vec![]);
    flat.ws(
        "/contractMarket/advancedOrders",
        &stop_event("triggered", 10),
    );
    flat.ws(
        "/contractMarket/tradeOrders",
        &fired_order_event("canceled", 10, 0),
    );
    for h in [&filled, &cancelled, &flat] {
        assert!(stop_notices(h).is_empty(), "{:?}", stop_notices(h));
        assert!(h.engine.store().order("own-stop").is_none());
    }
}

/// The message needs the engine that places the close to also receive KuCoin's order events.
/// Before adding KuCoin to `FRAME_FED_VENUES`, whose page engine places and opens no socket,
/// move the TEAL-1092 record to where the events arrive.
#[test]
fn the_engine_that_places_a_close_owns_the_private_stream() {
    assert!(!safe_cex_venues::frame_fed_supported("kucoin"));
}

/// KuCoin refuses a post-only order that would trade, and a reduce-only limit larger than the
/// position, by cancelling them as their first event.
#[test]
fn an_order_whose_first_event_is_an_unfilled_cancel_was_refused() {
    let limit = MARKET_CLOSE.replace("\"type\":\"market\"", "\"type\":\"limit\",\"price\":100");
    let opening = |order: &str| order.replace("\"reduceOnly\":true", "\"reduceOnly\":false");
    let post_only = opening(&limit).replace("}", ",\"timeInForce\":\"PostOnly\"}");
    let post_only_message = format!(
        "KuCoin cancelled your BTCUSDT post-only sell: {}",
        safe_cex_engine::error::POST_ONLY_REFUSED
    );
    for (order, message) in [
        (post_only, post_only_message.as_str()),
        (
            limit.clone(),
            "KuCoin cancelled your BTCUSDT reduce-only limit sell without filling it, so it did not close anything. KuCoin does this when the order is larger than the open position. Check the position size and try again.",
        ),
        (
            opening(MARKET_CLOSE),
            "KuCoin cancelled your BTCUSDT market sell without filling it.",
        ),
    ] {
        for stream_first in [false, true] {
            assert_eq!(
                market_close_notices(&order, &market_order_event("canceled", 0), stream_first),
                [message]
            );
        }
    }
}

#[test]
fn an_order_that_opened_is_accepted_once_and_its_later_cancel_is_no_refusal() {
    let limit = MARKET_CLOSE.replace("\"type\":\"market\"", "\"type\":\"limit\",\"price\":100");
    let mut h = Harness::new();
    h.ready();
    h.event(Event::Command(Command::PlaceOrders {
        command: 1,
        orders: vec![serde_json::from_str(&limit).unwrap()],
    }));
    let placement = h.http("/api/v1/orders");
    h.respond(
        &placement,
        200,
        r#"{"code":"200000","data":{"orderId":"own"}}"#,
    );
    for event in ["open", "update", "canceled"] {
        h.ws("/contractMarket/tradeOrders", &market_order_event(event, 0));
    }
    let accepted = h
        .actions
        .iter()
        .filter(|action| {
            matches!(action, Action::Notice(safe_cex_engine::Notice::Event(event))
                if event.code == safe_cex_engine::log::code::ORDER_ACCEPTED
                    && event.fields == [("orderId", "own".into())])
        })
        .count();
    assert_eq!(accepted, 1);
    assert_eq!(order_rejections(&h.actions), Vec::<String>::new());
}

/// TEAL-1258: the list says which symbol it misses, and that nothing else is missing.
#[test]
fn an_unreadable_row_is_named_only_on_an_unlisted_market() {
    for (row, missing) in [
        (r#"{"symbol":"ETHUSDCM","currentQty":{}}"#, "ETHUSDCM"),
        (r#"{"symbol":"XBTUSDTM","currentQty":{}}"#, ""),
        (r#"{"currentQty":{}}"#, ""),
    ] {
        let mut h = Harness::with_markets(PARTIAL_MARKETS);
        h.reply(
            "/positions",
            &format!(r#"{{"code":"200000","data":[{row}]}}"#),
        );
        let store = h.engine.store();
        assert!(
            store.loaded().positions && !store.positions_complete(),
            "{row}"
        );
        assert_eq!(store.positions_complete_except().join(","), missing);
    }
}

/// KuCoin's row of 2027-01-01 for a stop that rests for the whole position, with synthetic IDs.
const WHOLE_STOP: &str = r#"{"id":"whole-stop","symbol":"XBTUSDTM","type":"market","side":"sell","price":"0","size":0,"value":"0","dealValue":"0","dealSize":0,"stp":null,"stop":"down","stopPriceType":"TP","stopTriggered":false,"stopPrice":"80","timeInForce":"GTC","postOnly":false,"hidden":false,"iceberg":false,"leverage":"3","forceHold":false,"closeOrder":true,"visibleSize":0,"clientOid":"own","remark":null,"tags":"","isActive":false,"cancelExist":false,"createdAt":1610000000000,"updatedAt":1610000000000,"endAt":null,"orderTime":1610000000000000000,"settleCurrency":"USDT","marginMode":"CROSS","avgDealPrice":null,"positionSide":"BOTH","filledValue":"0","filledSize":0,"status":"done","reduceOnly":true}"#;

fn whole_stop_event(event: &str) -> String {
    format!(
        r#"{{"createdAt":1610000000000,"marginMode":"CROSS","orderId":"whole-stop","orderType":"stop","side":"sell","stop":"down","stopPrice":"80","stopPriceType":"TP","symbol":"XBTUSDTM","ts":1610000001000000000,"type":"{event}"}}"#
    )
}

fn read_orders(h: &mut Harness, orders: &str, stops: &str) {
    h.poll();
    h.reply("/stopOrders?", stops);
    h.reply("/orders?", orders);
    h.reply(
        "/positions",
        &format!(r#"{{"code":"200000","data":[{POSITION}]}}"#),
    );
}

fn with_whole_stop() -> Harness {
    let mut h = Harness::new();
    h.ready();
    read_orders(&mut h, EMPTY, &Harness::page(WHOLE_STOP, 1));
    assert_whole_stop_rests(&h);
    h
}

fn assert_whole_stop_rests(h: &Harness) {
    let stop = h.engine.store().order("whole-stop").expect("still listed");
    assert_eq!(stop.status, safe_cex_engine::model::OrderStatus::Open);
    assert_eq!(stop.kind, OrderType::StopLoss);
    assert_eq!((stop.price, stop.amount), (80.0, 0.0));
    assert_eq!((stop.reduce_only, stop.close), (true, Some(true)));
}

/// TEAL-1543: KuCoin lists such a stop as `done` while it rests.
#[test]
fn a_resting_whole_position_stop_stays_in_the_open_orders() {
    let mut h = Harness::new();
    h.ready();
    h.ws("/contractMarket/advancedOrders", &whole_stop_event("open"));
    assert!(h.engine.store().order("whole-stop").is_some());
    for _ in 0..2 {
        read_orders(&mut h, EMPTY, &Harness::page(WHOLE_STOP, 1));
        assert_whole_stop_rests(&h);
    }
    let socket = h.socket;
    h.event(Event::WsClosed { socket, code: 1006 });
    read_orders(&mut h, EMPTY, &Harness::page(WHOLE_STOP, 1));
    assert_whole_stop_rests(&h);
}

#[test]
fn a_whole_position_stop_that_ended_leaves_the_open_orders() {
    for (from, to) in [
        (r#""cancelExist":false"#, r#""cancelExist":true"#),
        (r#""stopTriggered":false"#, r#""stopTriggered":true"#),
    ] {
        let ended = WHOLE_STOP.replace(from, to);
        assert_ne!(ended, WHOLE_STOP);
        let mut h = with_whole_stop();
        read_orders(&mut h, EMPTY, &Harness::page(&ended, 1));
        assert!(h.engine.store().order("whole-stop").is_none(), "{to}");
    }
    // The same row among the plain orders is one that ended.
    let mut plain = with_whole_stop();
    read_orders(&mut plain, &Harness::page(WHOLE_STOP, 1), EMPTY);
    assert!(plain.engine.store().order("whole-stop").is_none());

    // So is one the live stream reports as done or cancelled, also if a late list still has it.
    for event in [
        WHOLE_STOP.replace(r#""id""#, r#""orderId""#),
        whole_stop_event("cancel"),
    ] {
        let mut h = with_whole_stop();
        h.ws("/contractMarket/advancedOrders", &event);
        assert!(h.engine.store().order("whole-stop").is_none(), "{event}");
        read_orders(&mut h, EMPTY, &Harness::page(WHOLE_STOP, 1));
        assert!(h.engine.store().order("whole-stop").is_none(), "{event}");
    }
}

const NO_POSITION: &str = r#"{"code":"200000","data":[]}"#;
const STOP_PLACED: &str = r#"{"code":"200000","data":{"orderId":"own-stop"}}"#;
const WHOLE_LONG_STOP: &str = r#"{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":10,"price":80,"reduceOnly":true}"#;

fn positions(row: &str) -> String {
    format!(r#"{{"code":"200000","data":[{row}]}}"#)
}

fn short_position() -> String {
    positions(
        &POSITION
            .replace(r#""currentQty":10"#, r#""currentQty":-10"#)
            .replace("1610000000000", "1610000100000"),
    )
}

fn hedged_long() -> String {
    positions(
        &POSITION
            .replace(r#""positionMode":0"#, r#""positionMode":1"#)
            .replace("BOTH", "LONG"),
    )
}

/// The stop this engine placed, as KuCoin lists it, and one with the same side from KuCoin's site.
fn both_stops(client_id: &str) -> String {
    let own = WHOLE_STOP
        .replace("whole-stop", "own-stop")
        .replace(r#""own""#, &format!(r#""{client_id}""#));
    Harness::page(&format!("{own},{WHOLE_STOP}"), 1).replace(r#""totalNum":1"#, r#""totalNum":2"#)
}

fn requested(h: &Harness, path: &str) -> usize {
    h.actions
        .iter()
        .filter(|action| matches!(action, Action::Http(request) if request.url.contains(path)))
        .count()
}

/// Lets time pass until the engine asks for this path.
fn wait_for_request(h: &mut Harness, path: &str) {
    let start = h.now;
    while requested(h, path) == 0 {
        assert!(h.now - start < 10_000.0, "the account is no longer read");
        let next = h
            .actions
            .iter()
            .enumerate()
            .filter_map(|(index, action)| match action {
                Action::SetTimer { at_ms, .. } => Some((index, *at_ms)),
                _ => None,
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .expect("a timer for the next read");
        let Action::SetTimer { timer, at_ms } = h.actions.remove(next.0) else {
            unreachable!()
        };
        h.now = h.now.max(at_ms);
        h.event(Event::TimerFired { timer });
    }
}

/// Lets time pass until the account is read again, and answers with these positions last.
fn read_account(h: &mut Harness, stops: &str, positions: &str) {
    // without an answer to its pings the account's stream would be closed after 10 s
    let socket = h.socket;
    let text = r#"{"type":"pong"}"#;
    h.event(Event::WsMessage { socket, text });
    wait_for_request(h, "/positions");
    if requested(h, "/account-overview") > 0 {
        h.reply("/account-overview",r#"{"code":"200000","data":{"availableBalance":"950","orderMargin":"50","accountEquity":"1010","unrealisedPNL":"10"}}"#);
    }
    h.reply("/stopOrders?", stops);
    h.reply("/orders?", &Harness::page(ORDER, 1));
    h.reply("/positions", positions);
}

/// Places a stop, and returns what was sent.
fn place_stop(h: &mut Harness, command: u32, order: &str) -> serde_json::Value {
    h.event(Event::Command(Command::PlaceOrders {
        command,
        orders: vec![serde_json::from_str(order).unwrap()],
    }));
    let placement = h.http("/api/v1/orders");
    let body = serde_json::from_str(placement.body.as_deref().unwrap()).unwrap();
    h.respond(&placement, 200, STOP_PLACED);
    h.pace();
    body
}

/// An order can go out before the private stream is subscribed, which then never shows it opening.
#[test]
fn a_listed_order_cancelled_later_is_not_reported_as_refused() {
    for listed in [false, true] {
        let mut h = Harness::new();
        h.ready();
        h.event(Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![serde_json::from_str(r#"{"symbol":"BTCUSDT","type":"limit","price":80,"side":"buy","amount":6,"clientOrderId":"caller-id"}"#).unwrap()],
        }));
        let placement = h.http("/api/v1/orders");
        h.respond(
            &placement,
            200,
            r#"{"code":"200000","data":{"orderId":"own"}}"#,
        );
        h.pace();
        if listed {
            wait_for_request(&mut h, "/orders?");
            h.reply("/stopOrders?", EMPTY);
            let own = ORDER.replace("5cdfc138b21023a909e5ad55", "own").replace(
                r#""filledSize":2"#,
                r#""filledSize":0,"clientOid":"caller-id""#,
            );
            h.reply("/orders?", &Harness::page(&own, 1));
            assert!(h.engine.store().order("own").is_some());
        }
        let event = market_order_event("canceled", 0)
            .replace(r#""side":"sell""#, r#""side":"buy""#)
            .replace(r#""orderType":"market""#, r#""orderType":"limit""#);
        h.ws("/contractMarket/tradeOrders", &event);
        assert!(h.engine.store().order("own").is_none());
        assert_eq!(
            order_rejections(&h.actions).is_empty(),
            listed,
            "{:?}",
            order_rejections(&h.actions)
        );
    }
}

/// An account with a stop this engine placed for all of its position, and the stops as listed.
fn with_own_whole_stop(held: &str) -> (Harness, String) {
    let mut h = Harness::new();
    h.ready();
    read_account(&mut h, EMPTY, held);
    let body = place_stop(&mut h, 1, WHOLE_LONG_STOP);
    assert_eq!(body["closeOrder"], true, "{body}");
    let stops = both_stops(body["clientOid"].as_str().unwrap());
    read_account(&mut h, &stops, held);
    assert!(h.engine.store().order("own-stop").is_some());
    (h, stops)
}

fn side_stop_notices(h: &Harness) -> Vec<&str> {
    h.actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(safe_cex_engine::Notice::Event(event))
                if event.code == safe_cex_engine::log::code::STOP_WITHOUT_POSITION =>
            {
                Some(event.message.as_str())
            }
            _ => None,
        })
        .collect()
}

/// Reads the account until a stop is cancelled, for up to ten reads; how long that took.
fn cancelled_after(h: &mut Harness, stops: &str, positions: &str) -> Option<f64> {
    let start = h.now;
    for _ in 0..10 {
        read_account(h, stops, positions);
        assert_eq!(requested(h, "whole-stop"), 0, "not this engine's stop");
        if requested(h, "own-stop") > 0 {
            return Some(h.now - start);
        }
    }
    None
}

/// The stop goes out while the list still shows the position, and every later list shows `now`.
fn stop_for_a_position_that_went(now: &str) -> (Harness, String) {
    let mut h = Harness::new();
    h.ready();
    let body = place_stop(&mut h, 1, WHOLE_LONG_STOP);
    assert_eq!(body["closeOrder"], true, "{body}");
    let stops = both_stops(body["clientOid"].as_str().unwrap());
    let after = cancelled_after(&mut h, &stops, now).expect("cancelled");
    assert!(after >= 2_000.0, "cancelled after {after} ms");
    (h, stops)
}

/// TEAL-1543: in one-way mode such a stop would close the position that is there when it fires.
#[test]
fn an_own_whole_stop_whose_position_is_gone_is_cancelled_once() {
    for now in [NO_POSITION.to_owned(), short_position()] {
        let (mut h, stops) = stop_for_a_position_that_went(&now);
        let cancel = h.http("own-stop");
        assert!(
            cancel.url.contains("/api/v1/orders/own-stop"),
            "{}",
            cancel.url
        );
        assert!(side_stop_notices(&h).is_empty());
        h.respond(
            &cancel,
            200,
            r#"{"code":"200000","data":{"cancelledOrderIds":["own-stop"]}}"#,
        );
        assert_eq!(
            side_stop_notices(&h),
            [
                "Your BTCUSDT stop loss was cancelled because the position it was for is no longer open."
            ]
        );
        assert!(h.engine.store().order("own-stop").is_none());
        assert!(h.engine.store().order("whole-stop").is_some());
        assert_eq!(cancelled_after(&mut h, &stops, &now), None);
        assert_eq!(side_stop_notices(&h).len(), 1);
    }
}

/// Both rest as KuCoin lists them, size 0 and "done", and neither outlives the position.
#[test]
fn two_own_whole_stops_are_both_open_and_both_cancelled() {
    let mut h = Harness::new();
    h.ready();
    let mut rows = Vec::new();
    for (command, id) in [(1, "own-stop-1"), (2, "own-stop-2")] {
        h.event(Event::Command(Command::PlaceOrders {
            command,
            orders: vec![serde_json::from_str(WHOLE_LONG_STOP).unwrap()],
        }));
        let sent = h.actions.iter().position(|action| {
            matches!(action, Action::Http(request) if request.method == Method::Post
                && request.url.contains("/api/v1/orders"))
        });
        let Action::Http(placement) = h.actions.remove(sent.expect("the stop is sent")) else {
            unreachable!()
        };
        let body: serde_json::Value =
            serde_json::from_str(placement.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["closeOrder"], true, "{body}");
        h.respond(&placement, 200, &STOP_PLACED.replace("own-stop", id));
        h.pace();
        let client = format!(r#""{}""#, body["clientOid"].as_str().unwrap());
        rows.push(
            WHOLE_STOP
                .replace("whole-stop", id)
                .replace(r#""own""#, &client),
        );
    }
    let stops = Harness::page(&rows.join(","), 1).replace(r#""totalNum":1"#, r#""totalNum":2"#);
    read_account(&mut h, &stops, NO_POSITION);
    for id in ["own-stop-1", "own-stop-2"] {
        assert!(h.engine.store().order(id).is_some(), "{id} is open");
    }
    cancelled_after(&mut h, &stops, NO_POSITION).expect("cancelled");
    for id in ["own-stop-1", "own-stop-2"] {
        let cancel = h.http(&format!("/api/v1/orders/{id}"));
        assert_eq!(cancel.method, Method::Delete);
        let done = format!(r#"{{"code":"200000","data":{{"cancelledOrderIds":["{id}"]}}}}"#);
        h.respond(&cancel, 200, &done);
        assert!(h.engine.store().order(id).is_none(), "{id} is gone");
    }
    assert_eq!(side_stop_notices(&h).len(), 2);
}

const CANCELLED: &str = r#"{"code":"200000","data":{"cancelledOrderIds":["own-stop"]}}"#;

/// A cancel by order ID can be repeated, so it is until KuCoin confirms it. The trader hears of it once.
#[test]
fn a_cancel_that_kucoin_does_not_confirm_is_told_once_and_sent_again() {
    for status in [0, 400, 429, 500] {
        let (mut h, stops) = stop_for_a_position_that_went(NO_POSITION);
        for wait in [2_000.0, 4_000.0] {
            let cancel = h.http("own-stop");
            if status == 0 {
                h.event(Event::HttpFailed {
                    request: cancel.id,
                    error: "connection reset",
                });
            } else {
                h.respond(&cancel, status, r#"{"code":"500000","msg":"busy"}"#);
            }
            let notices = side_stop_notices(&h);
            assert_eq!(notices.len(), 1, "{status}: {notices:?}");
            assert!(
                notices[0].contains("It may still be open and could close a position you open"),
                "{notices:?}"
            );
            assert!(h.engine.store().order("own-stop").is_some());
            let after = cancelled_after(&mut h, &stops, NO_POSITION).expect("sent again");
            assert!(after >= wait, "{status}: again after {after} ms");
        }
        let cancel = h.http("own-stop");
        #[cfg(not(target_arch = "wasm32"))]
        assert!(
            !h.engine.http_write_unnamed(cancel.id),
            "a host that guards a command lets the engine's own cancel pass"
        );
        h.respond(&cancel, 200, CANCELLED);
        let notices = side_stop_notices(&h);
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[1].contains("was cancelled because"), "{notices:?}");
        assert_eq!(cancelled_after(&mut h, &stops, NO_POSITION), None);
    }
}

/// A list can still show a position that has just closed, and a stop that waited for its position
/// outlives it too: both are watched for as long as they rest.
#[test]
fn a_whole_stop_stays_watched_while_its_position_is_listed() {
    let held = positions(POSITION);
    let (mut h, stops) = with_own_whole_stop(&held);
    read_account(&mut h, &stops, &held);
    let after = cancelled_after(&mut h, &stops, NO_POSITION).expect("cancelled");
    assert!(after >= 2_000.0, "cancelled after {after} ms");

    let mut h = Harness::new();
    h.ready();
    read_account(&mut h, EMPTY, NO_POSITION);
    let typed = WHOLE_LONG_STOP.replace(r#""amount":10"#, r#""amount":0"#);
    let body = place_stop(&mut h, 1, &typed);
    let stops = both_stops(body["clientOid"].as_str().unwrap());
    assert_eq!(cancelled_after(&mut h, &stops, NO_POSITION), None);
    // opened after the one that `ready` listed had closed
    let opened = held.replace("1610000000000", "1610000001000");
    assert_eq!(cancelled_after(&mut h, &stops, &opened), None);
    assert!(cancelled_after(&mut h, &stops, NO_POSITION).is_some());
}

/// Stops that KuCoin refused are never listed, so they cannot crowd out one that rests.
#[test]
fn refused_stops_do_not_crowd_out_a_resting_one() {
    let held = positions(POSITION);
    let (mut h, stops) = with_own_whole_stop(&held);
    for command in 2..72 {
        h.event(Event::Command(Command::PlaceOrders {
            command,
            orders: vec![serde_json::from_str(WHOLE_LONG_STOP).unwrap()],
        }));
        let placement = h.http("/api/v1/orders");
        let body: serde_json::Value =
            serde_json::from_str(placement.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["closeOrder"], true, "{body}");
        assert!(!stops.contains(body["clientOid"].as_str().unwrap()));
        h.respond(&placement, 200, r#"{"code":"300012","msg":"refused"}"#);
        read_account(&mut h, &stops, &held);
    }
    assert!(cancelled_after(&mut h, &stops, NO_POSITION).is_some());
}

/// Only an order that still is a whole-position stop is cancelled, whatever carries its client ID.
#[test]
fn another_order_with_the_client_id_of_a_whole_stop_is_not_cancelled() {
    let mut h = Harness::new();
    h.ready();
    let body = place_stop(&mut h, 1, WHOLE_LONG_STOP);
    let sized = WHOLE_STOP
        .replace("whole-stop", "own-stop")
        .replace(
            r#""own""#,
            &format!(r#""{}""#, body["clientOid"].as_str().unwrap()),
        )
        .replace(r#""closeOrder":true"#, r#""closeOrder":false"#)
        .replace(r#""size":0"#, r#""size":10"#)
        .replace(r#""status":"done""#, r#""status":"open""#);
    let stops = Harness::page(&sized, 1);
    assert_eq!(cancelled_after(&mut h, &stops, NO_POSITION), None);
    assert!(h.engine.store().order("own-stop").is_some());
}

/// A stop is not judged while an order of the trader is still under way.
#[test]
fn a_whole_stop_waits_for_an_order_under_way() {
    let (mut h, stops) = with_own_whole_stop(&positions(POSITION));
    h.event(Event::Command(Command::PlaceOrders {
        command: 2,
        orders: vec![
            serde_json::from_str(&WHOLE_LONG_STOP.replace(r#""amount":10"#, r#""amount":1"#))
                .unwrap(),
        ],
    }));
    let placement = h.http("/api/v1/orders");
    let start = h.now;
    while h.now < start + 4_000.0 {
        read_account(&mut h, &stops, NO_POSITION);
        assert_eq!(requested(&h, "own-stop"), 0);
    }
    h.respond(
        &placement,
        200,
        r#"{"code":"200000","data":{"orderId":"small"}}"#,
    );
    h.pace();
    assert!(cancelled_after(&mut h, &stops, NO_POSITION).is_some());
}

#[test]
fn a_stop_that_had_already_ended_is_not_reported_as_cancelled() {
    let (mut h, _) = stop_for_a_position_that_went(NO_POSITION);
    for path in ["/api/v1/orders/own-stop", "/api/v1/stopOrders/own-stop"] {
        let cancel = h.http(path);
        h.respond(&cancel, 404, r#"{"code":"404000","msg":"Order not exist"}"#);
    }
    assert!(side_stop_notices(&h).is_empty());
    assert_eq!(requested(&h, "own-stop"), 0);
}

#[test]
fn a_whole_stop_stays_while_its_position_may_be_open() {
    // Its position is open.
    let (mut h, stops) = with_own_whole_stop(&positions(POSITION));
    assert_eq!(
        cancelled_after(&mut h, &stops, &positions(POSITION)),
        None,
        "open"
    );

    // Hedge mode: the stop names its side, so it cannot close the other one.
    let (mut h, stops) = with_own_whole_stop(&hedged_long());
    assert!(h.engine.store().hedged());
    assert_eq!(cancelled_after(&mut h, &stops, NO_POSITION), None, "hedged");

    // A list with a row that could not be read does not say which positions are gone.
    let mut h = Harness::new();
    h.ready();
    let body = place_stop(&mut h, 1, WHOLE_LONG_STOP);
    let stops = both_stops(body["clientOid"].as_str().unwrap());
    assert_eq!(
        cancelled_after(
            &mut h,
            &stops,
            &positions(r#"{"symbol":"ETHUSDCM","currentQty":{}}"#)
        ),
        None,
        "unread"
    );
}

/// A stop placed on a flat coin waits for its position, and goes once the other side opens.
#[test]
fn a_whole_stop_placed_without_a_position_waits_for_one() {
    let mut h = Harness::new();
    h.ready();
    read_account(&mut h, EMPTY, NO_POSITION);
    let typed = WHOLE_LONG_STOP.replace(r#""amount":10"#, r#""amount":0"#);
    let body = place_stop(&mut h, 1, &typed);
    assert_eq!(body["closeOrder"], true, "{body}");
    let stops = both_stops(body["clientOid"].as_str().unwrap());
    assert_eq!(cancelled_after(&mut h, &stops, NO_POSITION), None);
    assert!(cancelled_after(&mut h, &stops, &short_position()).is_some());
}

/// Auto stop loss sends size 0 on purpose, and refusing it could leave the position without a stop.
#[test]
fn a_stop_without_a_size_closes_the_position_on_an_outdated_list_and_goes_with_it() {
    let mut h = Harness::new();
    h.ready();
    let socket = h.socket;
    h.event(Event::WsClosed { socket, code: 1006 });
    assert!(h.engine.store().loaded().positions_stale);
    let typed = WHOLE_LONG_STOP.replace(r#""amount":10"#, r#""amount":0"#);
    let body = place_stop(&mut h, 1, &typed);
    assert_eq!(body["closeOrder"], true, "{body}");
    let stops = both_stops(body["clientOid"].as_str().unwrap());
    assert!(cancelled_after(&mut h, &stops, NO_POSITION).is_some());
    assert!(!h.engine.store().loaded().positions_stale);
}

/// TEAL-1543: a list that may miss a close does not prove what a stop without a size would close.
#[test]
fn a_stop_placed_from_an_outdated_list_keeps_its_size() {
    let mut h = Harness::new();
    h.ready();
    let socket = h.socket;
    h.event(Event::WsClosed { socket, code: 1006 });
    assert!(h.engine.store().loaded().positions_stale);
    let body = place_stop(&mut h, 1, WHOLE_LONG_STOP);
    assert_eq!(body["size"], "10", "{body}");
    assert_ne!(body["closeOrder"], true, "{body}");
    for _ in 0..3 {
        read_account(&mut h, EMPTY, &positions(POSITION));
    }
    assert!(!h.engine.store().loaded().positions_stale);
    let body = place_stop(&mut h, 2, WHOLE_LONG_STOP);
    assert_eq!(body["closeOrder"], true, "{body}");
}
