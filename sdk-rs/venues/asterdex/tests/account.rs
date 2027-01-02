// Rule 5 (Sam, 2026-11-20): display pins move; outcome and no-resend assertions stay.
//! Official Aster V3 account, positionRisk and user-data payload contracts.
//! https://github.com/asterdex/api-docs/blob/master/V3(Recommended)/EN/aster-finance-futures-api-v3.md
use safe_cex_engine::model::{OrderStatus, PositionSide};
use safe_cex_engine::{Action, Engine, Event, HttpRequest, Notice, Response, SocketId, TimerId};
#[path = "../../../algos/enforced-risk/tests/support/hedge_closer.rs"]
mod hedge_closer;
mod support;
use safe_cex_venue_asterdex::AsterDex;
use serde_json::{Value, json};
use support::Options;

/// Native cadence of the venue's recurring account poll; policy scales it.
const POLL_MS: f64 = 3_000.0;

const MARKETS: &str = r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","pricePrecision":2,"quantityPrecision":3,"filters":[{"filterType":"LOT_SIZE","minQty":"0.001","maxQty":"1000"}]}]}"#;
const BALANCE: &str = r#"{"totalWalletBalance":"1000","availableBalance":"800","totalInitialMargin":"100","totalOpenOrderInitialMargin":"20","totalUnrealizedProfit":"5"}"#;
const POSITION: &str = r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"1","entryPrice":"100","unRealizedProfit":"5","liquidationPrice":"20","notional":"100","leverage":"10","marginType":"cross"}]"#;
struct H {
    engine: Engine<AsterDex>,
    now: f64,
    requests: Vec<HttpRequest>,
    sockets: Vec<(SocketId, String)>,
    timers: Vec<(TimerId, f64)>,
    done: Vec<(u32, Result<String, String>)>,
    failures: Vec<safe_cex_engine::VenueError>,
    logs: Vec<String>,
    errors: Vec<String>,
    closed: Vec<SocketId>,
    /// Held for the test: V3 nonces come from one process-wide sequence per wallet,
    /// so parallel tests on the shared fixture wallet would stale each other's nonces.
    _wallet: Option<std::sync::MutexGuard<'static, ()>>,
}
static V3_WALLET: std::sync::Mutex<()> = std::sync::Mutex::new(());
impl H {
    fn new() -> Self {
        let mut h = Self::pending_mode();
        h.reply("/positionSide/dual", r#"{"dualSidePosition":false}"#);
        h
    }
    fn pending_mode() -> Self {
        Self::pending_mode_with_orders("[]")
    }
    fn pending_mode_with_orders(open_orders: &str) -> Self {
        Self::options_with_orders(
            Options {
                key: Some("documented-key".into()),
                secret: Some("synthetic-secret".into()),
                ..Default::default()
            },
            open_orders,
        )
    }
    fn options_with_orders(options: Options, open_orders: &str) -> Self {
        let mut h = Self::bare(options);
        h.engine.start(h.now);
        h.collect();
        h.reply("/time", r#"{"serverTime":1700000000000}"#);
        h.reply("/exchangeInfo", MARKETS);
        h.reply("/leverageBracket", "[]");
        h.reply("/ticker/24hr",r#"[{"symbol":"BTCUSDT","lastPrice":"100","priceChangePercent":"0","volume":"1","quoteVolume":"100"}]"#);
        h.reply("/openInterest", "[]");
        h.reply("/account", BALANCE);
        h.reply("/positionRisk", POSITION);
        h.reply("/openOrders", open_orders);
        h.reply("/listenKey", r#"{"listenKey":"private-contract"}"#);
        let socket = h.socket();
        h.event(Event::WsOpened { socket });
        h.reply("/openOrders", open_orders);
        h.reply("/positionRisk", POSITION);
        h
    }
    /// Streaming, with the first `/account` read still out.
    fn unread_balance() -> Self {
        Self::unread_balance_on(MARKETS)
    }
    fn unread_balance_on(markets: &str) -> Self {
        let mut h = Self::bare(Options {
            key: Some("documented-key".into()),
            secret: Some("synthetic-secret".into()),
            ..Default::default()
        });
        h.engine.start(h.now);
        h.collect();
        h.reply("/time", r#"{"serverTime":1700000000000}"#);
        h.reply("/exchangeInfo", markets);
        h.reply("/listenKey", r#"{"listenKey":"private-contract"}"#);
        let socket = h.socket();
        h.event(Event::WsOpened { socket });
        h
    }
    /// Startup answered by path in whatever order it asks: V3 startup's request
    /// order is not fixed, so a scripted sequence can find a read not yet issued.
    fn settled(options: Options, open_orders: &str) -> Self {
        let mut h = Self::bare(options);
        h.engine.start(h.now);
        h.collect();
        // The catalogue answers first: rows of an unknown market are dropped.
        let answers = [
            ("/time", r#"{"serverTime":1700000000000}"#),
            ("/exchangeInfo", MARKETS),
            (
                "/ticker/24hr",
                r#"[{"symbol":"BTCUSDT","lastPrice":"100","priceChangePercent":"0","volume":"1","quoteVolume":"100"}]"#,
            ),
            ("/account", BALANCE),
            ("/positionRisk", POSITION),
            ("/openOrders", open_orders),
            ("/listenKey", r#"{"listenKey":"private-contract"}"#),
            ("/positionSide/dual", r#"{"dualSidePosition":false}"#),
        ];
        let answer = |request: &HttpRequest| {
            let path = request.url.split('?').next().unwrap();
            answers
                .iter()
                .position(|(suffix, _)| path.ends_with(suffix))
                .map_or((answers.len(), "[]"), |at| (at, answers[at].1))
        };
        let mut opened = Vec::new();
        for _ in 0..32 {
            let mut pending = std::mem::take(&mut h.requests);
            pending.sort_by_key(|request| answer(request).0);
            for request in pending {
                let body = answer(&request).1;
                h.respond(request, body);
            }
            let fresh: Vec<_> = h
                .sockets
                .iter()
                .filter(|(id, url)| url.contains("/ws/") && !opened.contains(id))
                .map(|(id, _)| *id)
                .collect();
            for socket in fresh {
                opened.push(socket);
                h.event(Event::WsOpened { socket });
            }
            if h.requests.is_empty() {
                break;
            }
        }
        assert!(
            h.requests.is_empty() && h.engine.store().loaded().orders,
            "startup never settled"
        );
        h
    }
    fn bare(options: Options) -> Self {
        let wallet = options.application_id.is_some().then(|| {
            V3_WALLET
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        });
        Self {
            engine: support::engine(options),
            now: 1700000000000.0,
            requests: vec![],
            sockets: vec![],
            timers: vec![],
            done: vec![],
            failures: vec![],
            logs: vec![],
            errors: vec![],
            closed: vec![],
            _wallet: wallet,
        }
    }
    /// The latest private socket: a reconnect opens a new one.
    fn socket(&self) -> SocketId {
        self.sockets
            .iter()
            .rev()
            .find(|(_, u)| u.contains("/ws/"))
            .unwrap()
            .0
    }
    fn collect(&mut self) {
        for action in support::drain(&mut self.engine, self.now).into_iter() {
            match action {
                Action::Http(r) => self.requests.push(r),
                Action::Notice(Notice::CommandDone { command, result }) => {
                    self.done.push((command, Ok(result)))
                }
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    self.failures.push(error.clone());
                    self.done.push((command, Err(error.legacy_text())))
                }
                Action::WsConnect { socket, url, .. } => self.sockets.push((socket, url)),
                Action::WsClose { socket } => self.closed.push(socket),
                Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => self.timers.retain(|(t, _)| *t != timer),
                // The rig's public socket stays silent, so this notice is true here.
                Action::Notice(Notice::Event(event))
                    if event.code == safe_cex_engine::log::code::PUBLIC_FEED_UNAVAILABLE => {}
                Action::Notice(Notice::Event(safe_cex_engine::LogEvent {
                    level, message, ..
                })) => {
                    if level == safe_cex_engine::Level::Error {
                        self.errors.push(message.clone());
                    }
                    self.logs.push(message)
                }
                _ => {}
            }
        }
    }
    fn event(&mut self, event: Event<'_>) {
        self.engine.handle(self.now, event);
        self.collect();
    }
    fn take(&mut self, suffix: &str) -> HttpRequest {
        let i = self
            .requests
            .iter()
            .position(|r| r.url.split('?').next().unwrap().ends_with(suffix))
            .unwrap_or_else(|| panic!("missing{suffix}: {:?}", self.requests));
        self.requests.remove(i)
    }
    fn respond(&mut self, r: HttpRequest, body: &str) {
        self.event(Event::HttpResponse {
            request: r.id,
            response: Response {
                status: 200,
                headers: "",
                body,
            },
        });
    }
    fn respond_status(&mut self, r: HttpRequest, status: u16, body: &str) {
        self.event(Event::HttpResponse {
            request: r.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        });
    }
    fn reply(&mut self, path: &str, body: &str) {
        let r = self.take(path);
        self.respond(r, body);
    }
    fn ws(&mut self, value: Value) {
        let text = value.to_string();
        self.event(Event::WsMessage {
            socket: self.socket(),
            text: &text,
        });
    }
    fn fire_after(&mut self, delay: f64) {
        // A live stream answers its pings: a pong lands inside every idle window.
        let until = self.now + delay;
        while self.now + 15_000.0 < until {
            self.now += 15_000.0;
            self.ws(json!({"id":42,"result":[]}));
        }
        self.now = until;
        self.ws(json!({"id":42,"result":[]}));
        let due = self
            .timers
            .iter()
            .filter(|(_, at)| *at <= self.now)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for timer in due {
            self.timers.retain(|(id, _)| *id != timer);
            self.event(Event::TimerFired { timer });
        }
    }
}
fn account(time: Value, amount: &str, side: &str) -> Value {
    json!({"e":"ACCOUNT_UPDATE","E":time,"a":{"B":[{"a":"USDT","wb":"1010","cw":"900"}],"P":[{"s":"BTCUSDT","pa":amount,"ep":"101","up":"7","ps":side,"cr":"3"}]}})
}
fn order(time: f64, status: &str, filled: &str, trade: u64) -> Value {
    json!({"e":"ORDER_TRADE_UPDATE","E":time,"o":{"i":123,"s":"BTCUSDT","S":"BUY","ot":"LIMIT","X":status,"p":"100","q":"2","z":filled,"l":"0.5","L":"102","ap":"101","t":trade,"f":"GTC","c":"native-only"}})
}

#[test]
fn startup_uses_v4_account_and_preserves_zero_position_settings() {
    let mut h = H::new();
    assert_eq!(h.engine.store().balance().used, 120.0);
    assert_eq!(h.engine.store().positions()[0].side, PositionSide::Long);
    h.fire_after(27000.0);
    h.reply("/positionRisk",r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"0","entryPrice":"0","unRealizedProfit":"0","liquidationPrice":"0","notional":"0","leverage":"25","marginType":"isolated"}]"#);
    assert!(h.engine.store().positions().is_empty());
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 25.0);
}
#[test]
fn account_event_requires_numeric_strictly_increasing_time_atomically() {
    let mut h = H::new();
    h.ws(account(json!(10), "1", "BOTH"));
    let balance = h.engine.store().balance().clone();
    for bad in [
        account(json!("11"), "2", "BOTH"),
        account(json!(10), "2", "BOTH"),
        account(json!(9), "2", "BOTH"),
        account(json!(10.5), "2", "BOTH"),
    ] {
        h.ws(bad);
        assert_eq!(*h.engine.store().balance(), balance);
        assert_eq!(h.engine.store().positions()[0].contracts, 1.0);
    }
    let mut malformed = account(json!(11), "2", "BOTH");
    malformed["a"]["B"][0]["cw"] = json!(true);
    h.ws(malformed);
    h.ws(account(json!(11), "2", "BOTH"));
    assert_eq!(h.engine.store().positions()[0].contracts, 2.0);
}
#[test]
fn one_way_flip_updates_side_and_hedge_close_preserves_other_leg() {
    let mut h = H::new();
    h.ws(account(json!(10), "-2", "BOTH"));
    assert_eq!(h.engine.store().positions()[0].side, PositionSide::Short);
    h.ws(account(json!(11), "1", "LONG"));
    h.ws(account(json!(12), "-1", "SHORT"));
    h.ws(account(json!(13), "0", "LONG"));
    assert!(
        h.engine
            .store()
            .positions()
            .iter()
            .any(|p| p.id == "BTCUSDT:short")
    );
    assert!(
        !h.engine
            .store()
            .positions()
            .iter()
            .any(|p| p.id == "BTCUSDT:long")
    );
}
#[test]
fn stale_rest_cannot_overwrite_newer_positions_or_balance() {
    let mut h = H::new();
    h.fire_after(27000.0);
    let balance = h.take("/account");
    let positions = h.take("/positionRisk");
    h.ws(account(json!(10), "-2", "BOTH"));
    h.respond(balance, BALANCE);
    h.respond(positions, POSITION);
    assert_eq!(h.engine.store().balance().total, 1010.0);
    assert_eq!(h.engine.store().positions()[0].side, PositionSide::Short);
    assert_eq!(h.engine.store().positions()[0].contracts, 2.0);
}
/// TEAL-1133: a push carries only what changed, so the first full read loads the balance.
#[test]
fn a_push_before_the_first_read_loads_no_balance() {
    let mut position_only = account(json!(10), "1", "BOTH");
    position_only["a"]["B"] = json!([]);
    let legacy =
        json!({"e":"outboundAccountPosition","E":10,"B":[{"a":"USDT","f":"900","l":"110"}]});
    for push in [position_only, account(json!(10), "1", "BOTH"), legacy] {
        let mut h = H::unread_balance();
        let read = h.take("/account");
        h.ws(push.clone());
        assert!(!h.engine.store().loaded().balance, "{push}");
        // The read predates the push, so it is asked again.
        h.respond(read, BALANCE);
        assert!(!h.engine.store().loaded().balance, "{push}");
        h.fire_after(1_000.0);
        h.reply("/account", BALANCE);
        assert!(h.engine.store().loaded().balance);
        assert_eq!(h.engine.store().balance().total, 1000.0);
        assert_eq!(h.engine.store().balance().upnl, 5.0);
    }
}
#[test]
fn authoritative_balance_between_events_does_not_double_count_usdt() {
    let mut h = H::new();
    h.ws(account(json!(10), "1", "BOTH"));
    h.fire_after(27000.0);
    h.reply("/account",r#"{"totalWalletBalance":"1200","availableBalance":"1000","totalInitialMargin":"100","totalOpenOrderInitialMargin":"20","totalUnrealizedProfit":"7"}"#);
    h.ws(account(json!(11), "1", "BOTH"));
    assert_eq!(h.engine.store().balance().total, 1010.0);
    assert_eq!(h.engine.store().balance().free, 900.0);
}
#[test]
fn non_usdt_and_known_multiasset_preserve_root_until_authoritative_read() {
    let mut h = H::new();
    let mut frame = account(json!(10), "1", "BOTH");
    frame["a"]["B"] = json!([{"a":"BTC","wb":"0.1","cw":"0.08"}]);
    h.ws(frame);
    assert_eq!(h.engine.store().balance().total, 1000.0);
    h.ws(account(json!(11), "1", "BOTH"));
    assert_eq!(h.engine.store().balance().total, 1000.0);
    h.fire_after(1000.0);
    h.reply("/account",r#"{"totalWalletBalance":"5000","availableBalance":"4000","totalInitialMargin":"500","totalOpenOrderInitialMargin":"100","totalUnrealizedProfit":"15"}"#);
    assert_eq!(h.engine.store().balance().total, 5000.0);
}
fn row<'a>(h: &'a H, currency: &str) -> &'a safe_cex_engine::model::Balance {
    let rows = h.engine.store().currency_balances().unwrap();
    let row = rows.iter().find(|row| row.currency == currency);
    &row.unwrap_or_else(|| panic!("no {currency}: {rows:?}"))
        .balance
}
const TWO_MARKETS: &str = r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","pricePrecision":2,"quantityPrecision":3,"filters":[{"filterType":"LOT_SIZE","minQty":"0.001","maxQty":"1000"}]},{"symbol":"ETHUSD1","status":"TRADING","baseAsset":"ETH","quoteAsset":"USD1","pricePrecision":2,"quantityPrecision":3,"filters":[{"filterType":"LOT_SIZE","minQty":"0.001","maxQty":"1000"}]}]}"#;
const TWO_ASSETS: &str = r#"{"totalWalletBalance":"1500","availableBalance":"1300","totalInitialMargin":"100","totalOpenOrderInitialMargin":"20","totalUnrealizedProfit":"25","assets":[{"asset":"USDT","walletBalance":"1000","unrealizedProfit":"5","availableBalance":"800","initialMargin":"120"},{"asset":"USD1","walletBalance":"500","unrealizedProfit":"20","availableBalance":"480","initialMargin":"10"}]}"#;
fn leg(symbol: &str, upnl: &str) -> Value {
    json!({"symbol":symbol,"positionSide":"BOTH","positionAmt":"1","entryPrice":"100","unRealizedProfit":upnl,"liquidationPrice":"20","notional":"100","leverage":"10","marginType":"cross"})
}
/// USDT and USD1 collateral, each with a position; `positions` answers the position read.
fn two_assets(positions: Option<Value>) -> H {
    let mut h = H::unread_balance_on(TWO_MARKETS);
    h.reply("/account", TWO_ASSETS);
    if let Some(positions) = positions {
        for _ in 0..2 {
            if h.requests.iter().any(|r| r.url.contains("/positionRisk")) {
                h.reply("/positionRisk", &positions.to_string());
            }
        }
    }
    h
}
fn push(time: u64, balances: Value, positions: Value) -> Value {
    json!({"e":"ACCOUNT_UPDATE","E":time,"a":{"B":balances,"P":positions}})
}
fn moved(symbol: &str, upnl: &str) -> Value {
    json!({"s":symbol,"pa":"1","ep":"100","up":upnl,"ps":"BOTH","cr":"0"})
}

/// TEAL-1270: on a USDT-only account the USDT row is the account's own balance, through
/// pushes, a price move seen only by the position poll, and the next full read.
#[test]
fn the_usdt_row_is_the_account_total_after_a_push() {
    let mut h = H::new();
    assert_eq!(h.engine.store().balance().upnl, 5.0);
    h.ws(account(json!(10), "1", "BOTH"));
    assert_eq!(h.engine.store().balance().upnl, 7.0);
    assert_eq!(row(&h, "USDT"), h.engine.store().balance());

    h.fire_after(27000.0);
    let late = h.take("/account");
    h.reply("/positionRisk", &json!([leg("BTCUSDT", "50")]).to_string());
    h.ws(push(11, json!([]), json!([moved("BTCUSDT", "51")])));
    assert_eq!(h.engine.store().balance().upnl, 51.0);
    assert_eq!(row(&h, "USDT"), h.engine.store().balance());

    h.respond(late, BALANCE);
    h.fire_after(1000.0);
    h.reply("/account", BALANCE);
    assert_eq!(h.engine.store().balance().total, 1000.0);
    assert_eq!(row(&h, "USDT"), h.engine.store().balance());

    h.ws(json!({"e":"outboundAccountPosition","B":[{"a":"USDT","f":"950","l":"50"}]}));
    assert_eq!(row(&h, "USDT"), h.engine.store().balance());
}

/// A push names only the currencies whose wallet moved. The others keep their wallet, and
/// each row carries the whole PnL of its own positions.
#[test]
fn a_push_moves_only_what_it_carries() {
    let mut h = two_assets(Some(json!([leg("BTCUSDT", "5"), leg("ETHUSD1", "20")])));
    h.ws(push(
        10,
        json!([{"a":"USDT","wb":"1010","cw":"900"},{"a":"USD1","wb":"500","cw":"490"}]),
        json!([moved("BTCUSDT", "7")]),
    ));
    let usd1 = row(&h, "USD1").clone();
    assert_eq!((row(&h, "USDT").total, row(&h, "USDT").upnl), (1010.0, 7.0));
    assert_eq!((usd1.total, usd1.upnl), (500.0, 20.0));
    // USD1 is left out: a fee paid in USDT.
    h.ws(push(
        11,
        json!([{"a":"USDT","wb":"1009","cw":"899"}]),
        json!([]),
    ));
    assert_eq!((row(&h, "USDT").total, row(&h, "USDT").upnl), (1009.0, 7.0));
    assert_eq!(row(&h, "USD1"), &usd1);
    // Its position moves while its wallet does not.
    h.ws(push(12, json!([]), json!([moved("ETHUSD1", "30")])));
    assert_eq!((row(&h, "USD1").total, row(&h, "USD1").upnl), (500.0, 30.0));
    assert_eq!(row(&h, "USDT").upnl, 7.0);
    // The account's own total waits for the full read, which refreshes both rows.
    assert_eq!(h.engine.store().balance().total, 1500.0);
    h.fire_after(1000.0);
    h.reply("/account", TWO_ASSETS);
    assert_eq!((row(&h, "USDT").total, row(&h, "USDT").upnl), (1000.0, 5.0));
    assert_eq!((row(&h, "USDT").free, row(&h, "USDT").used), (800.0, 120.0));
    assert_eq!((row(&h, "USD1").total, row(&h, "USD1").upnl), (500.0, 20.0));
}

/// Without a clean position list the stored positions may miss some, so the PnL stays the
/// last full read's.
#[test]
fn a_push_without_a_clean_position_list_keeps_the_read_pnl() {
    let unmapped = json!([leg("BTCUSDT", "5"), {"symbol":"ETHUSD1","positionAmt":"1"}]);
    for positions in [None, Some(unmapped)] {
        let mut h = two_assets(positions);
        h.ws(push(
            10,
            json!([{"a":"USD1","wb":"510","cw":"490"}]),
            json!([moved("BTCUSDT", "7")]),
        ));
        assert_eq!((row(&h, "USD1").total, row(&h, "USD1").upnl), (510.0, 20.0));
    }
}
#[test]
fn order_terminal_and_cumulative_guards_survive_stale_ws_and_rest() {
    let mut h = H::new();
    h.ws(order(10.0, "PARTIALLY_FILLED", "0.5", 1));
    assert_eq!(h.engine.store().order("123").unwrap().filled, 0.5);
    h.ws(order(9.0, "NEW", "0", 2));
    assert_eq!(h.engine.store().order("123").unwrap().filled, 0.5);
    h.ws(order(11.0, "FILLED", "2", 3));
    h.ws(order(12.0, "CANCELED", "2", 4));
    assert_eq!(
        h.engine.store().order("123").unwrap().status,
        OrderStatus::Closed
    );
}
#[test]
fn unidentifiable_position_row_keeps_stored_positions_while_valid_rows_commit() {
    let mut h = H::new();
    h.fire_after(27000.0);
    h.reply("/positionRisk",r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"0","entryPrice":"0","unRealizedProfit":"0","liquidationPrice":"0","notional":"0","leverage":"25"}, {"positionAmt":"1"}]"#);
    assert_eq!(h.engine.store().positions()[0].contracts, 1.0);
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 25.0);
}
#[test]
fn legacy_execution_and_balance_remain_supported() {
    let mut h = H::new();
    h.ws(json!({"e":"executionReport","E":10,"i":123,"s":"BTCUSDT","S":"BUY","o":"LIMIT","X":"NEW","p":"100","q":"2","z":"0","f":"GTC"}));
    assert!(h.engine.store().order("123").is_some());
    h.ws(json!({"e":"outboundAccountPosition","B":[{"a":"USDT","f":"950","l":"50"}]}));
    assert_eq!(h.engine.store().balance().free, 950.0);
    assert_eq!(h.engine.store().balance().used, 50.0);
}

fn fill_rows(h: &mut H) -> Vec<(f64, f64)> {
    let Some(frame) = h.engine.take_frame(h.now) else {
        return vec![];
    };
    let mut at = 16;
    while at + 8 <= frame.len() {
        let kind = u16::from_le_bytes(frame[at..at + 2].try_into().unwrap());
        let len = u32::from_le_bytes(frame[at + 4..at + 8].try_into().unwrap()) as usize;
        let payload = at + 8;
        if kind == 11 {
            let n = u32::from_le_bytes(frame[payload..payload + 4].try_into().unwrap()) as usize;
            let start = (payload + 4 + 12 * n + 7) & !7;
            return (0..n)
                .map(|i| {
                    let a = start + i * 16;
                    (
                        f64::from_le_bytes(frame[a..a + 8].try_into().unwrap()),
                        f64::from_le_bytes(frame[a + 8..a + 16].try_into().unwrap()),
                    )
                })
                .collect();
        }
        at = payload + len;
    }
    vec![]
}
#[test]
fn fills_are_per_execution_with_last_price_and_duplicate_suppression() {
    let mut h = H::new();
    let _ = fill_rows(&mut h);
    h.ws(order(10.0, "PARTIALLY_FILLED", "0.5", 1));
    h.ws(order(10.0, "PARTIALLY_FILLED", "0.5", 1));
    h.ws(order(11.0, "PARTIALLY_FILLED", "1", 2));
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5), (102.0, 0.5)]);
}

#[test]
fn unique_native_executions_survive_reordered_state_and_invalid_price_retries() {
    for last_status in ["PARTIALLY_FILLED", "FILLED"] {
        let mut h = H::new();
        let _ = fill_rows(&mut h);
        for (id, status) in [(901, "NEW"), (902, "CANCELED")] {
            let mut non_execution = order(10.0, status, "0.5", 101);
            non_execution["o"]["i"] = json!(id);
            h.ws(non_execution);
        }
        assert!(fill_rows(&mut h).is_empty());
        let latest = order(12.0, last_status, "1", 102);
        let earlier = order(11.0, "PARTIALLY_FILLED", "0.5", 101);
        h.ws(latest.clone());
        let mut bad_price = earlier.clone();
        bad_price["o"]["L"] = json!("0");
        bad_price["o"]["ap"] = json!("0");
        h.ws(bad_price);
        h.ws(earlier.clone());
        h.ws(latest);
        h.ws(earlier);
        assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5), (102.0, 0.5)]);
        let final_order = h.engine.store().order("123").unwrap();
        assert_eq!(final_order.filled, 1.0);
        assert_eq!(final_order.last_update, 12.0);
        assert_eq!(
            final_order.status,
            if last_status == "FILLED" {
                OrderStatus::Closed
            } else {
                OrderStatus::Open
            }
        );
    }
}

#[test]
fn delayed_native_executions_survive_rest_or_cancel_ack_progress_without_reopening() {
    for canceled in [false, true] {
        let mut h = H::new();
        let _ = fill_rows(&mut h);
        h.ws(order(10.0, "NEW", "0", 0));
        if canceled {
            h.event(Event::Command(safe_cex_engine::Command::CancelOrders {
                command: 10,
                ids: vec!["123".into()],
            }));
            h.reply(
                "/order",
                r#"{"orderId":123,"status":"CANCELED","executedQty":"1"}"#,
            );
        } else {
            h.fire_after(10_000.0);
            h.reply("/openOrders", r#"[{"symbol":"BTCUSDT","orderId":123,"price":"100","origQty":"2","executedQty":"1","status":"PARTIALLY_FILLED","side":"BUY","type":"LIMIT","time":20}]"#);
        }
        for event in [
            order(11.0, "PARTIALLY_FILLED", "0.5", 101),
            order(12.0, "PARTIALLY_FILLED", "1", 102),
        ] {
            h.ws(event.clone());
            h.ws(event);
        }
        assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5), (102.0, 0.5)]);
        let final_order = h.engine.store().order("123").unwrap();
        assert_eq!(final_order.filled, 1.0);
        assert_eq!(
            final_order.status,
            if canceled {
                OrderStatus::Canceled
            } else {
                OrderStatus::Open
            }
        );
    }
}

#[test]
fn successful_mode_write_fences_startup_read_and_controls_subsequent_order_policy() {
    for hedged in [true, false] {
        let mut h = H::pending_mode();
        let stale_mode = h.take("/positionSide/dual");
        h.engine.store_mut().set_hedged(!hedged);
        h.event(Event::Command(safe_cex_engine::Command::SetPositionMode {
            command: 20,
            hedged,
            symbol: None,
        }));
        h.reply("/positionSide/dual", "{}");
        assert_eq!(h.engine.store().hedged(), hedged);
        h.respond(
            stale_mode,
            if hedged {
                r#"{"dualSidePosition":false}"#
            } else {
                r#"{"dualSidePosition":true}"#
            },
        );
        assert_eq!(h.engine.store().hedged(), hedged);
        h.event(Event::Command(safe_cex_engine::Command::PlaceOrders {
            command: 21,
            orders: vec![
                serde_json::from_value(json!({
                    "symbol":"BTCUSDT", "type":"market", "side":"buy", "amount":1,
                    "reduceOnly":true
                }))
                .unwrap(),
            ],
        }));
        let order = h.take("/order");
        assert_eq!(order.url.contains("positionSide=SHORT"), hedged);
        assert_eq!(order.url.contains("reduceOnly=true"), !hedged);
    }
}
// AGT-83: the native trade id `t` is the fill identity; the cumulative path keeps the order id.
#[test]
fn trade_id_is_the_fill_identity_and_equal_partials_stay_distinct() {
    let mut h = H::new();
    let _ = fill_rows(&mut h);
    h.ws(order(10.0, "PARTIALLY_FILLED", "0.5", 1));
    h.ws(order(11.0, "PARTIALLY_FILLED", "1", 2));
    let mut idless = order(12.0, "PARTIALLY_FILLED", "1.5", 3);
    idless["o"].as_object_mut().unwrap().remove("t");
    h.ws(idless);
    let identities: Vec<_> = safe_cex_engine::wire::fills(h.engine.take_frame(h.now).unwrap())
        .unwrap()
        .into_iter()
        .map(|fill| (fill.id, fill.order_id, fill.amount))
        .collect();
    // The frame writes the order id where `Fill.id` is None (`fill_output::event_id`).
    assert_eq!(
        identities,
        ["1", "2", "123"].map(|id| (Some(id.to_owned()), "123".to_owned(), 0.5))
    );
}

// A trade id of 0 is a non-trade update: no execution id, so the cumulative path delivers it.
#[test]
fn zero_trade_id_is_not_a_fill_identity() {
    let mut h = H::new();
    let _ = fill_rows(&mut h);
    h.ws(order(10.0, "PARTIALLY_FILLED", "0.5", 0));
    let identities: Vec<_> = safe_cex_engine::wire::fills(h.engine.take_frame(h.now).unwrap())
        .unwrap()
        .into_iter()
        .map(|fill| (fill.id, fill.order_id, fill.amount))
        .collect();
    assert_eq!(
        identities,
        vec![(Some("123".to_owned()), "123".to_owned(), 0.5)]
    );
}

#[test]
fn fill_without_execution_id_uses_cumulative_progress() {
    let mut h = H::new();
    let mut a = order(10.0, "PARTIALLY_FILLED", "0.5", 1);
    a["o"].as_object_mut().unwrap().remove("t");
    h.ws(a.clone());
    h.ws(a);
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
}

fn cumulative_adoption_event(time: f64, cumulative: &str, last: &str) -> Value {
    let mut event = order(time, "PARTIALLY_FILLED", cumulative, 1);
    event["o"].as_object_mut().unwrap().remove("t");
    event["o"]["l"] = json!(last);
    event
}

#[test]
fn cumulative_adoption_caps_last_and_preserves_full_blind_gap_observations() {
    let mut h = H::new();
    let _ = fill_rows(&mut h);
    for (time, cumulative, last) in [
        (10.0, "0.25", "1"),
        (11.0, "1.25", "0.125"),
        (12.0, "1.25", "1"),
        (13.0, "0.5", "1"),
        (14.0, "1.5", "1"),
    ] {
        h.ws(cumulative_adoption_event(time, cumulative, last));
    }
    assert_eq!(
        fill_rows(&mut h),
        vec![(102.0, 0.25), (102.0, 0.125), (102.0, 0.25)]
    );
}

#[test]
fn cumulative_adoption_initial_rest_seed_suppresses_fallback_but_not_native_ids() {
    let mut h = H::pending_mode_with_orders(
        r#"[{"symbol":"BTCUSDT","orderId":123,"price":"100","origQty":"2","executedQty":"0.75","status":"PARTIALLY_FILLED","side":"BUY","type":"LIMIT","time":1}]"#,
    );
    h.reply("/positionSide/dual", r#"{"dualSidePosition":false}"#);
    let _ = fill_rows(&mut h);
    h.ws(cumulative_adoption_event(10.0, "0.75", "0.5"));
    assert!(fill_rows(&mut h).is_empty());
    h.ws(order(11.0, "PARTIALLY_FILLED", "0.75", 7));
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
    h.ws(cumulative_adoption_event(12.0, "1", "0.5"));
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.25)]);
}

#[test]
fn cumulative_adoption_later_rest_read_does_not_replace_live_observation() {
    let mut h = H::new();
    let _ = fill_rows(&mut h);
    h.ws(cumulative_adoption_event(10.0, "0.5", "0.5"));
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
    h.fire_after(10_000.0);
    h.reply(
        "/openOrders",
        r#"[{"symbol":"BTCUSDT","orderId":123,"price":"100","origQty":"2","executedQty":"1.5","status":"PARTIALLY_FILLED","side":"BUY","type":"LIMIT","time":20}]"#,
    );
    h.ws(cumulative_adoption_event(11.0, "1", "1"));
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
}

#[test]
fn cumulative_adoption_direct_ids_and_duplicates_advance_only_observed_progress() {
    let mut h = H::new();
    let _ = fill_rows(&mut h);
    h.ws(order(10.0, "PARTIALLY_FILLED", "0.25", 7));
    h.ws(order(11.0, "PARTIALLY_FILLED", "1.25", 7));
    h.ws(cumulative_adoption_event(12.0, "1.5", "1"));
    let mut late = order(9.0, "PARTIALLY_FILLED", "0.5", 8);
    late["o"]["l"] = json!("1");
    h.ws(late);
    h.ws(cumulative_adoption_event(13.0, "1.75", "1"));
    assert_eq!(
        fill_rows(&mut h),
        vec![(102.0, 0.5), (102.0, 0.25), (102.0, 1.0), (102.0, 0.25)]
    );
}

#[test]
fn cumulative_adoption_unusable_cumulative_does_not_gate_authoritative_direct_ids() {
    for cumulative in ["invalid", "-1"] {
        let mut h = H::new();
        let _ = fill_rows(&mut h);
        h.ws(cumulative_adoption_event(10.0, cumulative, "0.5"));
        assert!(fill_rows(&mut h).is_empty());
        h.ws(order(11.0, "PARTIALLY_FILLED", cumulative, 7));
        assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
        h.ws(cumulative_adoption_event(12.0, "0.5", "0.5"));
        assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
    }
}

#[test]
fn cumulative_adoption_missing_native_last_or_cumulative_cannot_synthesize_a_fill() {
    for missing in ["l", "z"] {
        let mut h = H::new();
        let _ = fill_rows(&mut h);
        let mut event = cumulative_adoption_event(10.0, "0.5", "0.5");
        event["o"].as_object_mut().unwrap().remove(missing);
        h.ws(event);
        assert!(fill_rows(&mut h).is_empty());
        h.ws(cumulative_adoption_event(11.0, "0.5", "0.5"));
        assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
    }
}

#[test]
fn cumulative_adoption_invalid_selected_price_can_retry_without_consuming_progress() {
    let mut h = H::new();
    let _ = fill_rows(&mut h);
    let mut fallback = cumulative_adoption_event(10.0, "0.5", "0.5");
    fallback["o"]["L"] = json!("-1");
    h.ws(fallback);
    assert_eq!(fill_rows(&mut h), vec![(101.0, 0.5)]);
    let mut invalid = cumulative_adoption_event(11.0, "1", "0.5");
    invalid["o"]["L"] = json!("0");
    invalid["o"]["ap"] = json!("0");
    h.ws(invalid);
    assert!(fill_rows(&mut h).is_empty());
    h.ws(cumulative_adoption_event(11.0, "1", "0.5"));
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
}

#[test]
fn cumulative_adoption_legacy_flat_execution_keeps_native_last_requirement() {
    let mut h = H::new();
    let _ = fill_rows(&mut h);
    for (time, cumulative, last) in [
        (10.0, "0.75", "0.5"),
        (11.0, "0.75", "0.5"),
        (12.0, "1.5", "0.25"),
    ] {
        h.ws(json!({"e":"executionReport","E":time,"i":900,"s":"BTCUSDT","S":"BUY","o":"LIMIT","X":"PARTIALLY_FILLED","p":"100","q":"2","z":cumulative,"l":last,"L":"102","f":"GTC"}));
    }
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5), (102.0, 0.25)]);
}

#[test]
fn cumulative_adoption_unknown_order_kind_does_not_hide_native_executions() {
    let mut h = H::new();
    let _ = fill_rows(&mut h);
    for (time, cumulative) in [(10.0, "0.5"), (11.0, "0.5"), (12.0, "1")] {
        let mut event = cumulative_adoption_event(time, cumulative, "0.5");
        event["o"]["i"] = json!(900);
        event["o"]["ot"] = json!("UNKNOWN");
        h.ws(event);
    }
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5), (102.0, 0.5)]);
    assert!(h.engine.store().order("900").is_none());
}

#[test]
fn cumulative_adoption_negative_observations_do_not_evict_a_valid_fill_anchor() {
    let mut h = H::new();
    let _ = fill_rows(&mut h);
    let anchor = cumulative_adoption_event(10.0, "0.5", "0.5");
    h.ws(anchor.clone());
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
    // Exercise the real native ledger bound, not a timing/load measurement.
    for id in 100_000..110_000 {
        let mut invalid = cumulative_adoption_event(11.0, "-1", "0.5");
        invalid["o"]["i"] = json!(id);
        invalid["o"]["ot"] = json!("UNKNOWN");
        h.ws(invalid);
    }
    assert!(fill_rows(&mut h).is_empty());
    h.ws(anchor);
    assert_eq!(
        fill_rows(&mut h),
        vec![],
        "invalid cumulative rows must not make an already delivered fill eligible again"
    );
}

#[test]
fn cumulative_adoption_accepted_quiet_observations_still_apply_native_retention() {
    let mut h = H::new();
    let _ = fill_rows(&mut h);
    let anchor = cumulative_adoption_event(10.0, "0.5", "0.5");
    h.ws(anchor.clone());
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
    for id in 100_000..110_000 {
        let mut quiet = cumulative_adoption_event(11.0, "0", "0.5");
        quiet["o"]["i"] = json!(id);
        quiet["o"]["ot"] = json!("UNKNOWN");
        h.ws(quiet);
    }
    assert!(fill_rows(&mut h).is_empty());
    h.ws(anchor);
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
}

#[test]
fn native_fill_delivered_after_local_cancel_ack_is_not_lost() {
    let mut h = H::new();
    h.ws(order(10.0, "NEW", "0", 0));
    h.event(Event::Command(safe_cex_engine::Command::CancelOrders {
        command: 10,
        ids: vec!["123".into()],
    }));
    h.reply("/order", r#"{"orderId":123,"status":"CANCELED"}"#);
    h.ws(order(11.0, "FILLED", "2", 3));
    assert_eq!(
        h.engine.store().order("123").unwrap().status,
        OrderStatus::Closed
    );
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
}

#[test]
fn unknown_cancel_fences_snapshots_and_open_events_without_hiding_late_fills() {
    let mut h = H::new();
    let _ = fill_rows(&mut h);
    h.fire_after(75_000.0);
    let stale_orders = h.take("/openOrders");
    assert!(h.engine.store().order("9001").is_none());
    h.event(Event::Command(
        safe_cex_engine::Command::CancelOrdersWithSymbols {
            command: 30,
            orders: vec![safe_cex_engine::model::CancelOrderRef {
                id: "9001".into(),
                symbol: "BTCUSDT".into(),
            }],
            own_orders: false,
        },
    ));
    // Live Aster cancel replies carry the order's row with its clientOrderId; a reply
    // that can't rule out a bracket link names possible legs (TEAL-181).
    h.reply(
        "/order",
        r#"{"orderId":9001,"symbol":"BTCUSDT","status":"CANCELED","clientOrderId":"nY8xKfiVBYYj8btuDRYRQj","price":"100","origQty":"2","executedQty":"0","type":"LIMIT","side":"BUY"}"#,
    );
    assert!(
        h.done
            .iter()
            .any(|(id, result)| *id == 30 && result.is_ok())
    );
    assert!(h.engine.store().order("9001").is_none());
    let snapshot = r#"[{"symbol":"BTCUSDT","orderId":9001,"price":"100","origQty":"2","executedQty":"0","status":"NEW","side":"BUY","type":"LIMIT","time":10}]"#;
    h.respond(stale_orders, snapshot);
    assert!(h.engine.store().order("9001").is_none());
    let mut delayed_new = order(10.0, "NEW", "0", 0);
    delayed_new["o"]["i"] = json!(9001);
    h.ws(delayed_new);
    assert!(h.engine.store().order("9001").is_none());
    h.fire_after(1_000.0);
    h.reply("/openOrders", snapshot);
    assert!(h.engine.store().order("9001").is_none());
    let mut delayed_fill = order(11.0, "FILLED", "2", 501);
    delayed_fill["o"]["i"] = json!(9001);
    h.ws(delayed_fill.clone());
    h.ws(delayed_fill);
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
    let final_order = h.engine.store().order("9001").unwrap();
    assert_eq!(final_order.status, OrderStatus::Closed);
    assert_eq!(final_order.filled, 2.0);
}

#[test]
fn negative_used_balance_is_rejected_before_advancing_event_time() {
    let mut h = H::new();
    let mut invalid = account(json!(10), "2", "BOTH");
    invalid["a"]["B"][0]["cw"] = json!("1011");
    h.ws(invalid);
    assert_eq!(h.engine.store().balance().total, 1000.0);
    h.ws(account(json!(10), "2", "BOTH"));
    assert_eq!(h.engine.store().positions()[0].contracts, 2.0);
    let currencies = h.engine.store().currency_balances().unwrap();
    let usdt = currencies.iter().find(|c| c.currency == "USDT").unwrap();
    assert_eq!(usdt.balance.free, 900.0);
    assert_eq!(usdt.balance.used, 110.0);
    h.ws(json!({"e":"outboundAccountPosition","B":[{"a":"USDT","f":"999","l":"-1"}]}));
    assert_eq!(h.engine.store().balance().free, 900.0);
}
#[test]
fn rest_nonzero_collateral_flags_multiasset_but_zero_buckets_do_not() {
    for (amount, expected) in [("1", 5000.0), ("0", 1010.0)] {
        let mut h = H::new();
        h.fire_after(27000.0);
        let mut response: Value = serde_json::from_str(BALANCE).unwrap();
        response["totalWalletBalance"] = json!("5000");
        response["assets"] =
            json!([{"asset":"BTC","walletBalance":amount},{"asset":"USDT","walletBalance":"1000"}]);
        h.reply("/account", &response.to_string());
        h.ws(account(json!(10), "1", "BOTH"));
        assert_eq!(h.engine.store().balance().total, expected);
    }
}

#[test]
fn account_identity_read_preserves_alias_and_never_falls_back_to_the_key() {
    let mut h = H::new();
    let result = |h: &mut H, command, body| {
        h.event(Event::Command(safe_cex_engine::Command::FetchAccount {
            command,
        }));
        h.reply("/account", body);
        h.done
            .iter()
            .find(|(id, _)| *id == command)
            .unwrap()
            .1
            .clone()
    };
    let output: Value =
        serde_json::from_str(&result(&mut h, 20, r#"{"accountAlias":"owner-alias"}"#).unwrap())
            .unwrap();
    assert_eq!(output, json!({"userId":"owner-alias"}));
    // V1 without an alias or stableId fails typed; tests/admission.rs covers the fallbacks.
    let error = result(&mut h, 21, "{}").unwrap_err();
    assert!(!error.contains("documented-key"), "{error}");
}
#[test]
fn leverage_metadata_command_completes_from_native_settings() {
    let mut h = H::new();
    h.event(Event::Command(safe_cex_engine::Command::FetchLeverage {
        command: 22,
        symbol: "BTCUSDT".into(),
    }));
    let output: Value = serde_json::from_str(
        h.done
            .iter()
            .find(|(id, _)| *id == 22)
            .unwrap()
            .1
            .as_ref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(output, json!({"buyLeverage":10,"sellLeverage":10}));
}

// Drive the actual account loop through slow/fast updates, a parked stale callback,
// and a resumed read. Other timers are deliberately not fired.
fn policy_poll_read<V: safe_cex_engine::Venue>(
    engine: &mut safe_cex_engine::Engine<V>,
    now: f64,
    endpoint: &str,
) -> (f64, Vec<safe_cex_engine::HttpRequest>) {
    use safe_cex_engine::{Action, Event};
    safe_cex_engine::test_support::prepared_actions(engine, now)
        .into_iter()
        .for_each(drop);
    engine.handle(
        now,
        Event::PollScaleChanged {
            scale: 60_000.0 / POLL_MS,
        },
    );
    let slow: Vec<_> = safe_cex_engine::test_support::prepared_actions(engine, now)
        .into_iter()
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
    let fast: Vec<_> = safe_cex_engine::test_support::prepared_actions(engine, now + 1.0)
        .into_iter()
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
    let paused: Vec<_> = safe_cex_engine::test_support::prepared_actions(engine, now + 2.0)
        .into_iter()
        .collect();
    assert!(
        paused
            .iter()
            .any(|a| matches!(a, Action::ClearTimer { timer } if *timer == fast[0].0))
    );
    assert!(!paused.iter().any(|a| matches!(a, Action::SetTimer { .. })));
    engine.handle(now + 1_501.0, Event::TimerFired { timer: fast[0].0 });
    assert!(
        !safe_cex_engine::test_support::prepared_actions(engine, now + 1_501.0)
            .into_iter()
            .any(|a| matches!(a, Action::Http(_)))
    );
    engine.handle(
        now + 90_000.0,
        Event::PollScaleChanged {
            scale: 1_500.0 / POLL_MS,
        },
    );
    let resumed: Vec<_> = safe_cex_engine::test_support::prepared_actions(engine, now + 90_000.0)
        .into_iter()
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
        !safe_cex_engine::test_support::prepared_actions(engine, completed_at)
            .into_iter()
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
    safe_cex_engine::test_support::prepared_actions(engine, now)
        .into_iter()
        .for_each(drop);
    engine.handle(
        now,
        Event::PollScaleChanged {
            scale: 30_000.0 / POLL_MS,
        },
    );
    let times: Vec<_> = safe_cex_engine::test_support::prepared_actions(engine, now)
        .into_iter()
        .filter_map(|a| match a {
            Action::SetTimer { at_ms, .. } => Some(at_ms),
            _ => None,
        })
        .collect();
    assert_eq!(times, vec![now + 30_000.0]);
}

#[test]
fn recurring_account_poll_obeys_live_policy_and_completion() {
    let mut h = H::new();
    let now = h.now;
    let engine = &mut h.engine;
    let (now, mut reads) = policy_poll_read(engine, now, "/account");
    for _ in 0..12 {
        if reads.is_empty() {
            break;
        }
        for r in reads {
            let body = if r.url.contains("/account") {
                BALANCE
            } else if r.url.contains("positionRisk") {
                POSITION
            } else {
                "[]"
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
        reads = safe_cex_engine::test_support::prepared_actions(engine, now)
            .into_iter()
            .filter_map(|a| match a {
                safe_cex_engine::Action::Http(r) => Some(r),
                _ => None,
            })
            .collect();
    }
    assert!(reads.is_empty(), "account cycle must complete");
    policy_poll_after_completion(engine, now);
}
fn place(h: &mut H, command: u32, order: Value) {
    h.event(Event::Command(safe_cex_engine::Command::PlaceOrders {
        command,
        orders: vec![serde_json::from_value(order).unwrap()],
    }));
}
fn result(h: &H, command: u32) -> &Result<String, String> {
    &h.done.iter().find(|(c, _)| *c == command).unwrap().1
}
#[test]
fn failed_position_mode_read_retries_and_holds_placement_until_loaded() {
    let mut h = H::pending_mode();
    h.reply("/positionSide/dual", r#"{"code":-1000,"msg":"busy"}"#);
    assert!(
        h.logs
            .iter()
            .any(|l| l.contains("position mode couldn’t be loaded"))
    );
    let reduce =
        json!({"symbol":"BTCUSDT","type":"market","side":"buy","amount":1,"reduceOnly":true});
    place(&mut h, 30, reduce.clone());
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
    assert!(
        result(&h, 30)
            .as_ref()
            .unwrap_err()
            .contains("position mode is still loading")
    );
    h.fire_after(1_000.0);
    h.reply("/positionSide/dual", r#"{"dualSidePosition":true}"#);
    assert!(h.engine.store().hedged());
    place(&mut h, 31, reduce);
    assert!(h.take("/order").url.contains("positionSide=SHORT"));
}
#[test]
fn position_mode_read_retries_are_jittered_below_their_nominal_backoff() {
    let mut h = H::pending_mode();
    let mut delays = vec![];
    for nominal in [1_000.0, 2_000.0, 4_000.0, 8_000.0] {
        // A managed read clears its own deadline timer, so select new timers by id.
        let before: Vec<_> = h.timers.iter().map(|(id, _)| *id).collect();
        h.reply("/positionSide/dual", r#"{"code":-1000,"msg":"busy"}"#);
        let added: Vec<_> = h
            .timers
            .iter()
            .filter(|(id, _)| !before.contains(id))
            .copied()
            .collect();
        assert_eq!(added.len(), 1, "one mode retry timer: {added:?}");
        let (timer, at) = added[0];
        let delay = at - h.now;
        assert!(
            (0.75 * nominal..=nominal).contains(&delay),
            "{delay} outside jittered {nominal}"
        );
        delays.push((delay, nominal));
        h.timers.retain(|(id, _)| *id != timer);
        h.now = at;
        h.event(Event::TimerFired { timer });
    }
    assert!(delays.iter().any(|(delay, nominal)| delay < nominal));
}

fn signature_refusal_stops_mode_retries(options: Options) {
    let v3 = options.application_id.is_some();
    let mut h = H::options_with_orders(options, "[]");
    h.reply(
        "/positionSide/dual",
        r#"{"code":-1000,"msg":"Signature check failed"}"#,
    );
    if v3 {
        h.reply("/time", r#"{"serverTime":1700000120000}"#);
        h.reply(
            "/positionSide/dual",
            r#"{"code":-1000,"msg":"Signature check failed"}"#,
        );
    }
    assert_eq!(
        h.errors
            .iter()
            .filter(|message| message.contains(if v3 {
                "Check your device clock and API wallet"
            } else {
                "Aster API key signature rejected: re-create the key (V3)"
            }))
            .count(),
        1,
        "one actionable credential error: {:?}",
        h.errors
    );
    assert!(!h.logs.iter().any(|message| message.contains("retrying in")));
    h.fire_after(120_000.0);
    assert!(
        !h.requests
            .iter()
            .any(|request| request.url.contains("/positionSide/dual?")),
        "a terminal signature rejection must not poll again"
    );
    place(
        &mut h,
        303,
        json!({"symbol":"BTCUSDT","type":"market","side":"buy","amount":1,"reduceOnly":true}),
    );
    assert!(
        !h.requests
            .iter()
            .any(|request| request.url.contains("/order?"))
    );
    assert!(
        result(&h, 303).is_err(),
        "unknown position mode must still hold placement"
    );
}

#[test]
fn v1_position_mode_signature_refusal_stops_retrying() {
    signature_refusal_stops_mode_retries(Options {
        key: Some("documented-key".into()),
        secret: Some("synthetic-secret".into()),
        ..Default::default()
    });
}

#[test]
fn v3_position_mode_signature_refusal_stops_retrying() {
    signature_refusal_stops_mode_retries(Options::v3_wallet());
}
#[test]
fn unmapped_liquidation_order_type_still_delivers_its_fill() {
    let mut h = H::new();
    let _ = fill_rows(&mut h);
    let mut liquidation = order(10.0, "FILLED", "2", 77);
    liquidation["o"]["i"] = json!(555);
    liquidation["o"]["ot"] = json!("LIQUIDATION");
    liquidation["o"]["o"] = json!("LIQUIDATION");
    h.ws(liquidation);
    assert_eq!(fill_rows(&mut h), vec![(102.0, 0.5)]);
    assert!(h.engine.store().order("555").is_none());
}
#[test]
fn malformed_open_order_row_is_skipped_and_keeps_known_copy() {
    let mut h = H::new();
    h.ws(order(10.0, "NEW", "0", 1));
    assert!(h.engine.store().order("123").is_some());
    h.fire_after(10_000.0);
    h.reply(
        "/openOrders",
        r#"[{"orderId":200,"symbol":"BTCUSDT","type":"LIMIT","side":"SELL","price":"110","origQty":"1","executedQty":"0","status":"NEW","timeInForce":"GTC","reduceOnly":false,"closePosition":false},
            {"orderId":123,"symbol":"BTCUSDT","type":"LIMIT","side":"BUY","price":"100","origQty":"bad","executedQty":"0","status":"NEW","reduceOnly":false,"closePosition":false}]"#,
    );
    assert!(h.engine.store().order("200").is_some());
    assert_eq!(
        h.engine.store().order("123").unwrap().status,
        OrderStatus::Open
    );
    assert!(
        h.logs
            .iter()
            .any(|l| l == "Aster skipped malformed open order row 123")
    );
}
#[test]
fn an_explicit_null_order_status_is_malformed_but_an_omitted_one_is_new() {
    let mut h = H::new();
    h.ws(order(10.0, "NEW", "0", 1));
    h.fire_after(10_000.0);
    h.reply(
        "/openOrders",
        r#"[{"orderId":300,"symbol":"BTCUSDT","type":"LIMIT","side":"SELL","price":"110","origQty":"1","executedQty":"0","status":null,"timeInForce":"GTC","reduceOnly":false,"closePosition":false},
            {"orderId":301,"symbol":"BTCUSDT","type":"LIMIT","side":"SELL","price":"111","origQty":"1","executedQty":"0","timeInForce":"GTC","reduceOnly":false,"closePosition":false}]"#,
    );
    assert!(h.engine.store().order("300").is_none());
    assert!(
        h.logs
            .iter()
            .any(|l| l == "Aster skipped malformed open order row 300"),
        "{:?}",
        h.logs
    );
    assert_eq!(
        h.engine.store().order("301").map(|o| o.status),
        Some(OrderStatus::Open)
    );
}
#[test]
fn malformed_position_row_is_skipped_and_keeps_known_symbol() {
    let mut h = H::new();
    h.fire_after(27000.0);
    h.reply("/positionRisk",r#"[{"symbol":"ETHUSDT","positionSide":"BOTH","positionAmt":"2","entryPrice":"10","unRealizedProfit":"0","liquidationPrice":"0","notional":"20","leverage":"5"},
        {"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"3","entryPrice":"bad","unRealizedProfit":"0","liquidationPrice":"0","notional":"0","leverage":"25"}]"#);
    let store = h.engine.store();
    assert_eq!(store.position("ETHUSDT").unwrap().contracts, 2.0);
    assert_eq!(store.position("BTCUSDT").unwrap().contracts, 1.0);
}
#[test]
fn flat_position_row_with_a_bad_field_still_closes_the_position() {
    let mut h = H::new();
    h.fire_after(27000.0);
    h.reply("/positionRisk",r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"0","entryPrice":"bad","unRealizedProfit":"0","liquidationPrice":"0","notional":"0","leverage":"25"}]"#);
    assert!(h.engine.store().position("BTCUSDT").is_none());
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 25.0);
}
#[test]
fn hedge_malformed_leg_keeps_only_that_leg_without_duplicating_or_reviving_others() {
    let leg = |side: &str, amount: &str, entry: &str| {
        format!(
            r#"{{"symbol":"BTCUSDT","positionSide":"{side}","positionAmt":"{amount}","entryPrice":"{entry}","unRealizedProfit":"0","liquidationPrice":"0","notional":"0","leverage":"5"}}"#
        )
    };
    for (long_amount, expected_long) in [("3", Some(3.0)), ("0", None)] {
        let mut h = H::pending_mode();
        h.reply("/positionSide/dual", r#"{"dualSidePosition":true}"#);
        h.ws(account(json!(10), "1", "LONG"));
        h.ws(account(json!(11), "-2", "SHORT"));
        h.fire_after(27000.0);
        h.reply(
            "/positionRisk",
            &format!(
                "[{},{}]",
                leg("LONG", long_amount, "100"),
                leg("SHORT", "-5", "bad")
            ),
        );
        let positions = h.engine.store().positions();
        assert_eq!(
            positions.iter().filter(|p| p.id == "BTCUSDT:long").count(),
            usize::from(expected_long.is_some())
        );
        assert_eq!(
            positions
                .iter()
                .find(|p| p.id == "BTCUSDT:long")
                .map(|p| p.contracts),
            expected_long
        );
        assert_eq!(
            h.engine
                .store()
                .position("BTCUSDT:short")
                .unwrap()
                .contracts,
            2.0
        );
        assert!(h.engine.store().position("BTCUSDT").is_none());
    }
}
#[test]
fn malformed_row_cannot_reopen_a_locally_canceled_order() {
    let mut h = H::new();
    h.ws(order(10.0, "NEW", "0", 1));
    h.event(Event::Command(safe_cex_engine::Command::CancelOrders {
        command: 50,
        ids: vec!["123".into()],
    }));
    h.reply(
        "/order",
        r#"{"orderId":123,"status":"CANCELED","executedQty":"0"}"#,
    );
    h.fire_after(10_000.0);
    h.reply(
        "/openOrders",
        r#"[{"orderId":123,"symbol":"BTCUSDT","type":"LIMIT","side":"BUY","price":"100","origQty":"bad","executedQty":"0","status":"NEW","reduceOnly":false,"closePosition":false}]"#,
    );
    assert_eq!(
        h.engine.store().order("123").unwrap().status,
        OrderStatus::Canceled
    );
}
/// A hedge long leg's market stop, from the REST row that proves its native flags.
fn hedged_stop(position_side: Option<&str>) -> H {
    let side = position_side.map_or(String::new(), |s| format!(r#","positionSide":"{s}""#));
    let mut h = H::pending_mode_with_orders(&format!(
        r#"[{{"orderId":992,"symbol":"BTCUSDT","type":"STOP_MARKET","side":"SELL","price":"0","stopPrice":"90","origQty":"1","executedQty":"0","reduceOnly":false,"closePosition":false,"workingType":"MARK_PRICE","priceProtect":false,"status":"NEW"{side}}}]"#
    ));
    h.reply("/positionSide/dual", r#"{"dualSidePosition":true}"#);
    h.engine.store_mut().update_ticker("BTCUSDT", |t| {
        t.last = 100.0;
        t.mark = 100.0;
    });
    h
}
#[test]
fn hedge_amend_keeps_the_order_rows_position_side() {
    // Hedge rows report reduceOnly=false: the replacement keeps the row's leg.
    let mut h = hedged_stop(Some("LONG"));
    h.event(Event::Command(safe_cex_engine::Command::AmendOrder {
        command: 40,
        id: "992".into(),
        price: Some(95.0),
        amount: None,
    }));
    let cancel = h.take("/order");
    h.respond(
        cancel,
        r#"{"orderId":992,"status":"CANCELED","executedQty":"0"}"#,
    );
    let replacement = h.take("/order");
    assert!(replacement.url.contains("side=SELL"), "{}", replacement.url);
    assert!(
        replacement.url.contains("positionSide=LONG"),
        "{}",
        replacement.url
    );

    let mut h = hedged_stop(None);
    h.event(Event::Command(safe_cex_engine::Command::AmendOrder {
        command: 41,
        id: "992".into(),
        price: Some(95.0),
        amount: None,
    }));
    assert!(
        result(&h, 41)
            .as_ref()
            .unwrap_err()
            .contains("no known hedge position side")
    );
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
}

#[test]
fn an_amend_whose_cancel_answer_is_unreadable_posts_no_replacement() {
    for body in ["<html>ok</html>", "{}"] {
        let mut h = guarded_stop();
        amend_guarded_stop(&mut h, 105.0);
        let cancel = h.take("/order");
        h.respond(cancel, body);
        assert!(
            result(&h, 991).as_ref().unwrap_err().contains("unreadable"),
            "{body}"
        );
        assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
    }
}

#[test]
fn rest_ahead_of_stream_does_not_consume_no_id_execution() {
    let mut h = H::new();
    // A genuine reconnect: the new epoch's open refreshes orders.
    h.event(Event::WsClosed {
        socket: h.socket(),
        code: 1006,
    });
    let (timer, at) = *h.timers.last().unwrap();
    h.now = at;
    h.event(Event::TimerFired { timer });
    h.reply("/listenKey", r#"{"listenKey":"private-contract"}"#);
    h.event(Event::WsOpened { socket: h.socket() });
    h.reply("/openOrders", r#"[{"symbol":"BTCUSDT","orderId":123,"price":"100","origQty":"2","executedQty":"0.5","status":"PARTIALLY_FILLED","side":"BUY","type":"LIMIT","time":10}]"#);
    assert_eq!(h.engine.store().order("123").unwrap().filled, 0.5);
    let mut event = order(11.0, "PARTIALLY_FILLED", "0.5", 1);
    event["o"].as_object_mut().unwrap().remove("t");
    h.ws(event.clone());
    h.ws(event);
    assert_eq!(fill_rows(&mut h), [(102.0, 0.5)]);
    assert_eq!(h.engine.store().order("123").unwrap().filled, 0.5);
}

#[test]
fn retired_keepalive_failure_cannot_close_the_replacement_private_socket() {
    let mut h = H::new();
    let old = h.socket();
    let (timer, at) = *h
        .timers
        .iter()
        .find(|(_, at)| *at == h.now + 1_800_000.0)
        .unwrap();
    h.now = at;
    h.event(Event::TimerFired { timer });
    if h.requests.iter().any(|r| r.url.ends_with("/time")) {
        h.reply("/time", &format!(r#"{{"serverTime":{}}}"#, h.now));
    }
    let keepalive = h.take("/listenKey");
    h.event(Event::WsClosed {
        socket: old,
        code: 1006,
    });
    let (timer, at) = *h.timers.last().unwrap();
    assert!((750.0..=1000.0).contains(&(at - h.now)));
    h.now = at;
    h.event(Event::TimerFired { timer });
    h.reply("/listenKey", r#"{"listenKey":"replacement"}"#);
    let replacement = h.sockets.last().unwrap().0;
    assert_ne!(replacement, old);
    h.event(Event::WsOpened {
        socket: replacement,
    });
    h.respond(
        keepalive,
        r#"{"code":-1125,"msg":"old listen key expired"}"#,
    );
    assert!(!h.closed.contains(&replacement));
    assert!(!h.requests.iter().any(|r| r.url.ends_with("/listenKey")));
}

#[test]
fn late_listen_key_response_after_connect_deadline_does_not_replace_the_new_session() {
    let mut h = H::new();
    h.event(Event::WsClosed {
        socket: h.socket(),
        code: 1006,
    });
    let (timer, at) = *h.timers.last().unwrap();
    h.now = at;
    let armed: Vec<_> = h.timers.iter().map(|(id, _)| *id).collect();
    h.event(Event::TimerFired { timer });
    let old = h.take("/listenKey");
    // The reconnect arms the supervisor's connect watchdog first; the
    // create's engine session bound (20 s) is due later.
    let (timer, _) = *h
        .timers
        .iter()
        .filter(|(id, _)| !armed.contains(id))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap();
    h.now += 10_000.0;
    h.event(Event::TimerFired { timer });
    let count = h.sockets.len();
    h.respond(old, r#"{"listenKey":"late-retired"}"#);
    assert_eq!(h.sockets.len(), count);
    let (timer, at) = *h.timers.last().unwrap();
    assert!((1500.0..=2000.0).contains(&(at - h.now)));
    h.now = at;
    h.event(Event::TimerFired { timer });
    assert_eq!(h.take("/listenKey").method, safe_cex_engine::Method::Post);
}
#[test]
fn one_malformed_row_keeps_its_stored_copy_while_valid_peers_commit() {
    let leg = |side: &str, amount: &str, entry: &str| {
        format!(
            r#"{{"symbol":"BTCUSDT","positionSide":"{side}","positionAmt":"{amount}","entryPrice":"{entry}","unRealizedProfit":"0","liquidationPrice":"0","notional":"0","leverage":"5"}}"#
        )
    };
    let order = |id: u64, price: &str, qty: &str| {
        format!(
            r#"{{"orderId":{id},"symbol":"BTCUSDT","type":"LIMIT","side":"SELL","price":"{price}","origQty":"{qty}","executedQty":"0","status":"NEW","timeInForce":"GTC","reduceOnly":false,"closePosition":false}}"#
        )
    };
    let read = |h: &mut H, positions: &[String], orders: &[String]| {
        h.fire_after(75_000.0);
        h.reply("/positionRisk", &format!("[{}]", positions.join(",")));
        h.reply("/openOrders", &format!("[{}]", orders.join(",")));
    };
    let mut h = H::pending_mode();
    h.reply("/positionSide/dual", r#"{"dualSidePosition":true}"#);
    read(
        &mut h,
        &[leg("LONG", "1", "100"), leg("SHORT", "-2", "100")],
        &[order(123, "100", "1"), order(200, "110", "1")],
    );
    assert_eq!(h.engine.store().positions().len(), 2);
    assert_eq!(h.engine.store().orders().len(), 2);
    h.logs.clear();

    // The identity-less row protects every stored row but no longer withholds valid peers.
    read(
        &mut h,
        &[
            leg("LONG", "3", "100"),
            leg("SHORT", "-5", "bad"),
            r#"{"positionAmt":"1"}"#.into(),
        ],
        &[order(123, "100", "bad"), order(200, "111", "1")],
    );
    let store = h.engine.store();
    assert_eq!(store.position("BTCUSDT:long").unwrap().contracts, 3.0);
    assert_eq!(store.position("BTCUSDT:short").unwrap().contracts, 2.0);
    assert_eq!(store.order("200").unwrap().price, 111.0);
    assert_eq!(store.order("123").unwrap().amount, 1.0);
    for message in [
        "Aster skipped malformed position row BTCUSDT:short",
        "Aster skipped malformed position row without a symbol",
        "Aster skipped malformed open order row 123",
    ] {
        assert!(h.logs.iter().any(|l| l == message), "{message}");
    }
    assert!(!h.logs.iter().any(|l| l.contains("bad")));

    read(
        &mut h,
        &[leg("LONG", "3", "100")],
        &[order(200, "111", "1")],
    );
    let store = h.engine.store();
    assert!(store.position("BTCUSDT:short").is_none());
    assert_eq!(store.positions().len(), 1);
    assert!(store.order("123").is_none());
    assert_eq!(store.orders().len(), 1);
}
#[test]
fn rejected_position_row_is_told_to_the_user_in_plain_words() {
    let read = |h: &mut H, positions: &str| {
        h.fire_after(75_000.0);
        h.reply("/positionRisk", positions);
        h.reply("/openOrders", "[]");
    };
    let mut h = H::new();
    read(
        &mut h,
        r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"bad"}]"#,
    );
    assert_eq!(h.engine.store().positions().len(), 1);
    let told = |h: &H| {
        let events = h.engine.unreadable_events();
        events.into_iter().map(|e| e.message).collect::<Vec<_>>()
    };
    assert_eq!(
        told(&h),
        [
            "Your BTCUSDT position can't be read right now, so what you see here may be out of date. Check it on the exchange."
        ]
    );
    read(&mut h, "[]");
    assert!(h.engine.store().positions().is_empty());
    assert!(told(&h).is_empty());

    read(
        &mut h,
        r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"bad"},{"positionAmt":"1"}]"#,
    );
    assert!(h.engine.store().positions().is_empty());
    assert_eq!(
        told(&h),
        [
            "Your BTCUSDT position can't be read right now, so it isn't shown here. Check it on the exchange.",
            "One of your positions can't be read right now. Check your positions on the exchange.",
        ]
    );
    assert!(h.errors.is_empty(), "{:?}", h.errors);
}
#[test]
fn a_repeated_position_skip_logs_once_until_the_row_maps_again() {
    let read = |h: &mut H, positions: &str| {
        h.fire_after(75_000.0);
        // The periodic clock re-sync gates signed reads.
        if h.requests.iter().any(|r| r.url.contains("/time")) {
            let time = format!(r#"{{"serverTime":{}}}"#, h.now);
            h.reply("/time", &time);
        }
        h.reply("/positionRisk", positions);
        h.reply("/openOrders", "[]");
    };
    let bad = r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"bad"}]"#;
    let mut h = H::new();
    read(&mut h, "[]");
    read(&mut h, bad);
    let count = |h: &H| {
        let message = "Aster skipped malformed position row BTCUSDT";
        h.logs.iter().filter(|m| *m == message).count()
    };
    assert_eq!(count(&h), 1);
    // The same skip on the next poll is not reported again.
    read(&mut h, bad);
    assert_eq!(count(&h), 1);

    // Once the row maps, a recurrence is reported again.
    read(&mut h, POSITION);
    assert_eq!(h.engine.store().positions().len(), 1);
    read(&mut h, "[]");
    read(&mut h, bad);
    assert_eq!(count(&h), 2);
}

#[test]
fn explicit_flat_event_without_entry_or_cumulative_pnl_closes_only_reported_leg() {
    let mut h = H::new();
    h.engine.store_mut().set_positions(vec![]);
    h.ws(account(json!(10), "1", "LONG"));
    h.ws(account(json!(11), "-1", "SHORT"));
    let mut close = account(json!(12), "0", "LONG");
    close["a"]["P"][0].as_object_mut().unwrap().remove("ep");
    close["a"]["P"][0].as_object_mut().unwrap().remove("cr");
    h.ws(close);
    assert_eq!(h.engine.store().positions().len(), 1);
    assert_eq!(h.engine.store().positions()[0].side, PositionSide::Short);
    assert_eq!(h.engine.store().balance().total, 1010.0);
}

#[test]
fn missing_or_malformed_entry_never_flattens_unproven_exposure() {
    for amount in [Some("1"), Some("bad"), None, Some("0")] {
        let mut h = H::new();
        let before = h.engine.store().positions().to_vec();
        let mut event = account(json!(10), amount.unwrap_or("0"), "BOTH");
        if amount.is_none() {
            event["a"]["P"][0].as_object_mut().unwrap().remove("pa");
        }
        if amount == Some("0") {
            event["a"]["P"][0]["ep"] = json!("bad");
        } else {
            event["a"]["P"][0].as_object_mut().unwrap().remove("ep");
        }
        h.ws(event);
        assert_eq!(h.engine.store().positions(), before);
        // Rejected payloads cannot consume the event timestamp.
        h.ws(account(json!(10), "2", "BOTH"));
        assert_eq!(h.engine.store().positions()[0].contracts, 2.0);
    }
}

#[test]
fn present_null_or_non_string_flat_entry_is_rejected() {
    for entry in [Value::Null, json!(0), json!(true), json!(""), json!("bad")] {
        let mut h = H::new();
        let before = h.engine.store().positions().to_vec();
        let mut event = account(json!(10), "0", "BOTH");
        event["a"]["P"][0]["ep"] = entry;
        h.ws(event);
        assert_eq!(h.engine.store().positions(), before);
        h.ws(account(json!(10), "2", "BOTH"));
        assert_eq!(h.engine.store().positions()[0].contracts, 2.0);
    }
}

// Drive the native poll, including its protocol-clock gate, without changing
// the mapping/publication ordering under test.
fn reporter_begin_positions(h: &mut H) {
    h.fire_after(75_000.0);
    if h.requests.iter().any(|r| r.url.contains("/time")) {
        h.reply("/time", &format!(r#"{{"serverTime":{}}}"#, h.now));
    }
}
fn reporter_positions(h: &mut H, rows: &str) {
    reporter_begin_positions(h);
    h.reply("/positionRisk", rows);
    h.reply("/openOrders", "[]");
}
#[test]
fn reporter_zero_quantity_does_not_rearm_a_key_in_a_rejected_read() {
    let mut h = H::new();
    let bad = r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"bad"},{}]"#;
    let message = "Aster skipped malformed position row BTCUSDT";
    reporter_positions(&mut h, bad);
    assert_eq!(h.logs.iter().filter(|m| *m == message).count(), 1);
    let zero = POSITION.replace(r#""positionAmt":"1""#, r#""positionAmt":"0""#);
    reporter_positions(&mut h, &format!("[{},{{}}]", &zero[1..zero.len() - 1]));
    reporter_positions(&mut h, bad);
    assert_eq!(h.logs.iter().filter(|m| *m == message).count(), 1);
    assert_eq!(
        h.logs
            .iter()
            .filter(|m| m.contains("without a symbol"))
            .count(),
        1
    );
    reporter_positions(&mut h, "[]");
    reporter_positions(&mut h, bad);
    assert_eq!(h.logs.iter().filter(|m| *m == message).count(), 2);
    assert_eq!(
        h.logs
            .iter()
            .filter(|m| m.contains("without a symbol"))
            .count(),
        2
    );
}
#[test]
fn reporter_mapped_key_rearms_before_stale_read_rejection_but_anonymous_key_does_not() {
    let mut h = H::new();
    let bad = r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"bad"},{}]"#;
    reporter_positions(&mut h, bad);
    reporter_begin_positions(&mut h);
    h.ws(account(json!(10), "3", "BOTH"));
    h.reply(
        "/positionRisk",
        &format!("[{},{{}}]", &POSITION[1..POSITION.len() - 1]),
    );
    h.reply("/openOrders", "[]");
    assert_eq!(h.engine.store().positions()[0].contracts, 3.0);
    reporter_positions(&mut h, bad);
    assert_eq!(
        h.logs
            .iter()
            .filter(|m| m.as_str() == "Aster skipped malformed position row BTCUSDT")
            .count(),
        2
    );
    assert_eq!(
        h.logs
            .iter()
            .filter(|m| m.contains("without a symbol"))
            .count(),
        1
    );
}
#[test]
fn reporter_once_does_not_upgrade_a_remembered_warning_after_its_stored_copy_disappears() {
    let mut h = H::new();
    let bad = r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"bad"}]"#;
    reporter_positions(&mut h, bad);
    assert!(h.errors.is_empty());
    // Independent store mutation is not a clean native read and must not rearm.
    h.engine.store_mut().set_positions(vec![]);
    reporter_positions(&mut h, bad);
    let count = |h: &H, text: &str| h.logs.iter().filter(|m| *m == text).count();
    assert_eq!(count(&h, "Aster skipped malformed position row BTCUSDT"), 1);
    reporter_positions(
        &mut h,
        r#"[{"symbol":"BTCUSDT","positionSide":"SHORT","positionAmt":"bad"}]"#,
    );
    assert_eq!(
        count(&h, "Aster skipped malformed position row BTCUSDT:short"),
        1
    );
    assert!(h.errors.is_empty());
}

#[test]
fn a_refused_key_ends_the_start_with_the_reason() {
    for refused in [
        r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action"}"#,
        // daxx's start: the venue's own words, under a code the read did not recognise.
        r#"{"code":-1000,"msg":"Ip not in whitelist"}"#,
    ] {
        a_refused_key_ends_the_start_with(refused);
    }
}

fn a_refused_key_ends_the_start_with(refused: &str) {
    let mut e = support::engine(Options {
        key: Some("documented-key".into()),
        secret: Some("synthetic-secret".into()),
        ..Default::default()
    });
    let now = 1700000000000.0;
    e.start(now);
    let mut failures = vec![];
    for _ in 0..16 {
        let actions: Vec<_> = support::drain(&mut e, now).into_iter().collect();
        if actions.is_empty() {
            break;
        }
        for action in actions {
            match action {
                Action::Http(r) => {
                    let body = if r.url.contains("/time") {
                        r#"{"serverTime":1700000000000}"#
                    } else if r.url.contains("/exchangeInfo") {
                        MARKETS
                    } else if r.url.contains("/leverageBracket")
                        || r.url.contains("/ticker/24hr")
                        || r.url.contains("/openInterest")
                    {
                        "[]"
                    } else {
                        refused
                    };
                    e.handle(
                        now,
                        Event::HttpResponse {
                            request: r.id,
                            response: safe_cex_engine::Response {
                                status: if body == refused { 401 } else { 200 },
                                headers: "",
                                body,
                            },
                        },
                    );
                }
                Action::Notice(Notice::StartupFailed { error, .. }) => failures.push(error),
                _ => {}
            }
        }
    }
    assert_eq!(failures.len(), 1, "{failures:?}");
    let words = serde_json::from_str::<serde_json::Value>(refused).unwrap();
    assert!(failures[0].message.contains(words["msg"].as_str().unwrap()));
}

fn guarded_stop() -> H {
    let mut h = H::pending_mode_with_orders(
        r#"[{"orderId":991,"symbol":"BTCUSDT","type":"STOP_MARKET","side":"BUY","price":"0","stopPrice":"110","origQty":"2","executedQty":"0","reduceOnly":true,"closePosition":false,"workingType":"MARK_PRICE","priceProtect":true,"clientOrderId":"original-stop","positionSide":"BOTH","status":"NEW"}]"#,
    );
    h.reply("/positionSide/dual", r#"{"dualSidePosition":false}"#);
    h.engine.store_mut().update_ticker("BTCUSDT", |t| {
        t.last = 90.0;
        t.mark = 100.0;
    });
    h
}
fn amend_guarded_stop(h: &mut H, price: f64) {
    h.event(Event::Command(safe_cex_engine::Command::AmendOrder {
        command: 991,
        id: "991".into(),
        price: Some(price),
        amount: None,
    }));
}
#[test]
fn protective_amend_wrong_side_and_stale_mark_never_cancel() {
    for stale in [false, true] {
        let mut h = guarded_stop();
        if stale {
            h.now += 5001.0;
        }
        amend_guarded_stop(&mut h, if stale { 105.0 } else { 95.0 });
        assert!(
            !h.requests.iter().any(|r| r.url.contains("/order?")),
            "{:?}",
            h.requests
        );
        assert_eq!(
            h.engine.store().order("991").unwrap().status,
            OrderStatus::Open
        );
        assert!(result(&h, 991).is_err());
    }
}
#[test]
fn protective_amend_refusal_restores_exact_original_stop_once() {
    let mut h = guarded_stop();
    amend_guarded_stop(&mut h, 105.0);
    let cancel = h.take("/order");
    assert_eq!(cancel.method, safe_cex_engine::Method::Delete);
    h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
    let replacement = h.take("/order");
    assert!(replacement.url.contains("stopPrice=105"));
    h.respond(
        replacement,
        r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
    );
    let restore = h.take("/order");
    for parameter in [
        "side=BUY",
        "type=STOP_MARKET",
        "quantity=2",
        "reduceOnly=true",
        "stopPrice=110",
        "workingType=MARK_PRICE",
        "priceProtect=TRUE",
        "newClientOrderId=original-stop",
    ] {
        assert!(
            restore.url.contains(parameter),
            "{parameter}: {}",
            restore.url
        );
    }
    h.respond(restore, r#"{"orderId":992}"#);
    assert!(result(&h, 991).as_ref().unwrap_err().contains("put back"));
    assert_eq!(
        h.failures.last().unwrap().protection,
        Some(safe_cex_engine::error::Protection::Restored)
    );
    use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
    let rows = h.failures.last().unwrap().elements.as_ref().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(
        matches!(&rows[0].result, ElementResult::Applied { effect: AppliedEffect::Cancel, target_order_id: Some(id), .. } if id == "991")
    );
    assert!(
        matches!(&rows[1].result, ElementResult::NotSent { error: Some(e) } if e.outcome == Some(safe_cex_engine::Outcome::Rejected))
    );
    assert!(
        matches!(&rows[2].result, ElementResult::Placed { order_ids } if order_ids == &["992"])
    );
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
}
const RATE_LIMITED: &str = r#"{"code":-1003,"msg":"Too many requests."}"#;

/// The ambiguous leg may have placed protection; an earlier refusal remains true.
fn assert_unknown_stop(h: &H) {
    let error = result(h, 991).as_ref().unwrap_err();
    // Native detail sits between what happened and the single action (#3726).
    assert!(
        (error.contains("wasn’t confirmed")
            || error.contains("The exchange reply didn’t confirm this change."))
            && error.matches("Check your open orders").count() == 1,
        "{error}"
    );
    let words = error.to_ascii_lowercase();
    assert!(!words.contains("unprotected"), "{error}");
    assert_eq!(
        h.failures.last().unwrap().outcome,
        Some(safe_cex_engine::Outcome::Unknown)
    );
    assert_eq!(h.failures.last().unwrap().protection, None);
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
}

fn assert_unknown_replacement(h: &H) {
    assert_unknown_stop(h);
    let error = result(h, 991).as_ref().unwrap_err();
    assert!(!error.contains("refused"), "{error}");
}

fn assert_unknown_put_back(h: &H) {
    assert_unknown_stop(h);
    let error = result(h, 991).as_ref().unwrap_err();
    assert!(!error.to_ascii_lowercase().contains("no stop"), "{error}");
}
#[test]
fn protective_amend_rate_limited_restore_is_unknown_not_unprotected() {
    for body in [RATE_LIMITED, ""] {
        let mut h = guarded_stop();
        amend_guarded_stop(&mut h, 105.0);
        let cancel = h.take("/order");
        h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
        let replacement = h.take("/order");
        h.respond(
            replacement,
            r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
        );
        let restore = h.take("/order");
        assert!(restore.url.contains("stopPrice=110"));
        h.respond_status(restore, 429, body);
        assert_unknown_put_back(&h);
    }
}
#[test]
fn protective_amend_rate_limited_replacement_is_unknown_and_never_put_back() {
    for body in [RATE_LIMITED, ""] {
        let mut h = guarded_stop();
        amend_guarded_stop(&mut h, 105.0);
        let cancel = h.take("/order");
        h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
        let replacement = h.take("/order");
        h.respond_status(replacement, 429, body);
        assert_unknown_replacement(&h);
    }
}
#[test]
fn protective_amend_restore_refusal_is_visible_and_never_retries() {
    let mut h = guarded_stop();
    amend_guarded_stop(&mut h, 105.0);
    let cancel = h.take("/order");
    h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
    for _ in 0..2 {
        let request = h.take("/order");
        assert_eq!(request.method, safe_cex_engine::Method::Post);
        assert!(request.url.contains("type=STOP_MARKET"));
        h.respond(
            request,
            r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
        );
    }
    assert_eq!(
        h.failures.last().unwrap().protection,
        Some(safe_cex_engine::error::Protection::Unprotected)
    );
    let error = result(&h, 991).as_ref().unwrap_err();
    assert!(
        error.contains("BTCUSDT") && error.contains("no stop"),
        "{error}"
    );
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
}

#[test]
fn protective_amend_final_claim_rechecks_price_and_unwinds_before_a_followup() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    for stale in [false, true] {
        let mut h = guarded_stop();
        h.engine.handle(
            h.now,
            Event::Command(safe_cex_engine::Command::AmendOrder {
                command: 991,
                id: "991".into(),
                price: Some(105.0),
                amount: None,
            }),
        );
        h.engine.prepare_dispatch(h.now);
        let queued: Vec<_> = h.engine.drain_actions().collect();
        let preparation = queued
            .into_iter()
            .find_map(|action| match action {
                Action::ManagedHttp(action) => match *action {
                    HttpAction::Prepare { preparation, .. } => Some(preparation),
                    _ => None,
                },
                _ => None,
            })
            .expect("cancel preparation");
        if stale {
            h.now += 5001.0;
        } else {
            h.engine
                .store_mut()
                .update_ticker("BTCUSDT", |t| t.mark = 106.0);
        }
        h.engine.http_prepared(
            h.now,
            preparation,
            Prepared {
                id: 991,
                expires_at: None,
            },
        );
        let bind = h
            .engine
            .drain_actions()
            .find_map(|action| match action {
                Action::ManagedHttp(action) => match *action {
                    HttpAction::Bind { permit, .. } => Some(permit),
                    _ => None,
                },
                _ => None,
            })
            .expect("cancel bind");
        assert!(h.engine.claim_http(h.now, bind).is_err());
        h.collect();
        assert_eq!(
            h.engine.store().order("991").unwrap().status,
            OrderStatus::Open
        );
        assert_eq!(
            h.failures.last().unwrap().outcome,
            Some(safe_cex_engine::Outcome::NotSent)
        );
        assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
        h.ws(json!({"id":42,"result":[]}));
        h.engine
            .store_mut()
            .update_ticker("BTCUSDT", |t| t.mark = 99.0);
        h.event(Event::Command(safe_cex_engine::Command::AmendOrder {
            command: 992,
            id: "991".into(),
            price: Some(105.0),
            amount: None,
        }));
        assert!(
            h.requests.iter().any(|r| r.url.contains("/order?")),
            "followup stale={stale}: {:?} {:?}",
            h.done,
            h.requests
        );
        let cancel = h.take("/order");
        h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
        let replacement = h.take("/order");
        h.respond(replacement, r#"{"orderId":992}"#);
        assert!(result(&h, 992).is_ok());
    }
}

#[test]
fn protective_amend_uses_native_contract_reference_and_preserves_close_all_on_restore() {
    let mut h = guarded_stop();
    h.ws(json!({"e":"ORDER_TRADE_UPDATE","E":h.now,"o":{"i":991,"s":"BTCUSDT","S":"BUY","o":"STOP_MARKET","ot":"STOP_MARKET","X":"NEW","p":"0","sp":"110","q":"0","z":"0","R":false,"cp":true,"wt":"CONTRACT_PRICE","pP":false,"c":"close-all","ps":"SHORT"}}));
    // Last=90, mark=100: a BUY stop at95 is valid only for CONTRACT_PRICE.
    amend_guarded_stop(&mut h, 95.0);
    let cancel = h.take("/order");
    h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
    let replacement = h.take("/order");
    assert!(replacement.url.contains("workingType=CONTRACT_PRICE"));
    h.respond(
        replacement,
        r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
    );
    let restore = h.take("/order");
    for field in [
        "closePosition=true",
        "positionSide=SHORT",
        "workingType=CONTRACT_PRICE",
        "priceProtect=FALSE",
        "stopPrice=110",
        "newClientOrderId=close-all",
    ] {
        assert!(restore.url.contains(field), "{field}: {}", restore.url);
    }
    assert!(!restore.url.contains("quantity=") && !restore.url.contains("reduceOnly="));
    h.respond(restore, r#"{"orderId":992}"#);
    assert_eq!(
        h.failures.last().unwrap().protection,
        Some(safe_cex_engine::error::Protection::Restored)
    );
}

#[test]
fn protective_amend_v3_valid_path_and_restore_keep_native_signing() {
    for refused in [false, true] {
        let mut h = H::settled(
            Options::v3_wallet(),
            r#"[{"orderId":991,"symbol":"BTCUSDT","type":"TAKE_PROFIT_MARKET","side":"SELL","price":"0","stopPrice":"110","origQty":"2","executedQty":"0","reduceOnly":true,"closePosition":false,"workingType":"MARK_PRICE","priceProtect":false,"clientOrderId":"original-tp","status":"NEW"}]"#,
        );
        h.engine
            .store_mut()
            .update_ticker("BTCUSDT", |t| t.mark = 100.0);
        amend_guarded_stop(&mut h, 105.0);
        let cancel = h.take("/order");
        assert!(cancel.url.contains("/fapi/v3/order?"));
        h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
        let replace = h.take("/order");
        assert!(
            replace.url.contains("type=TAKE_PROFIT_MARKET")
                && replace.url.contains("stopPrice=105")
        );
        if refused {
            h.respond(
                replace,
                r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
            );
            let restore = h.take("/order");
            for field in [
                "/fapi/v3/order?",
                "type=TAKE_PROFIT_MARKET",
                "stopPrice=110",
                "workingType=MARK_PRICE",
                "newClientOrderId=original-tp",
                "signature=",
            ] {
                assert!(restore.url.contains(field), "{field}: {}", restore.url);
            }
            h.respond(restore, r#"{"orderId":992}"#);
            assert_eq!(
                h.failures.last().unwrap().protection,
                Some(safe_cex_engine::error::Protection::Restored)
            );
        } else {
            h.respond(replace, r#"{"orderId":992}"#);
            assert!(result(&h, 991).is_ok());
        }
    }
}

#[test]
fn protective_amend_unknown_replacement_never_sends_another_stop() {
    let mut h = guarded_stop();
    amend_guarded_stop(&mut h, 105.0);
    let cancel = h.take("/order");
    h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
    let replacement = h.take("/order");
    h.respond(replacement,r#"{"code":-1007,"msg":"Timeout waiting for response from backend server. Send status unknown; execution status unknown."}"#);
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
    let error = h.failures.last().unwrap();
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(error.protection, None);
    assert!(error.message.contains("BTCUSDT"));
}
#[test]
fn protective_amend_missing_native_flags_refuses_before_cancel() {
    let mut h = guarded_stop();
    // An incomplete native update cannot authorize guessed restore parameters.
    h.ws(json!({"e":"ORDER_TRADE_UPDATE","E":h.now,"o":{"i":991,"s":"BTCUSDT","S":"BUY","o":"STOP_MARKET","ot":"STOP_MARKET","X":"NEW","p":"0","sp":"110","q":"2","z":"0","wt":"MARK_PRICE","pP":true,"c":"original-stop"}}));
    amend_guarded_stop(&mut h, 105.0);
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
    assert_eq!(
        h.engine.store().order("991").unwrap().status,
        OrderStatus::Open
    );
    assert_eq!(
        h.failures.last().unwrap().outcome,
        Some(safe_cex_engine::Outcome::NotSent)
    );
}
#[test]
fn protective_amend_ws_omitted_price_protect_retains_only_the_same_native_orders_flag() {
    let mut h = guarded_stop();
    h.ws(json!({"e":"ORDER_TRADE_UPDATE","E":h.now+1.0,"o":{"i":991,"s":"BTCUSDT","S":"BUY","o":"STOP_MARKET","ot":"STOP_MARKET","X":"NEW","p":"0","sp":"110","q":"2","z":"0","R":true,"cp":false,"wt":"MARK_PRICE","c":"original-stop","ps":"BOTH"}}));
    amend_guarded_stop(&mut h, 105.0);
    let cancel = h.take("/order");
    h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
    let replacement = h.take("/order");
    h.respond(
        replacement,
        r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
    );
    let restore = h.take("/order");
    assert!(restore.url.contains("priceProtect=TRUE"));
}

#[test]
fn protective_amend_checks_the_rounded_wire_trigger_and_size_only_edits() {
    for size_only in [false, true] {
        let mut h = guarded_stop();
        h.engine.store_mut().update_ticker("BTCUSDT", |t| {
            t.mark = if size_only { 111.0 } else { 100.002 }
        });
        h.event(Event::Command(safe_cex_engine::Command::AmendOrder {
            command: 991,
            id: "991".into(),
            price: (!size_only).then_some(100.004),
            amount: size_only.then_some(1.0),
        }));
        assert_eq!(
            h.engine.store().order("991").unwrap().status,
            OrderStatus::Open
        );
        assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
        assert_eq!(
            h.failures.last().unwrap().outcome,
            Some(safe_cex_engine::Outcome::NotSent)
        );
    }
}

/// A put-back the engine seals on a 408 or 5xx says its outcome is unknown,
/// never the replacement's refusal and never to re-place a second stop.
#[test]
fn protective_amend_restore_sealed_on_a_5xx_says_its_outcome_is_unknown() {
    for status in [408, 503] {
        let mut h = guarded_stop();
        amend_guarded_stop(&mut h, 105.0);
        let cancel = h.take("/order");
        h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
        let replacement = h.take("/order");
        h.respond(
            replacement,
            r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
        );
        let restore = h.take("/order");
        assert_eq!(restore.method, safe_cex_engine::Method::Post);
        h.respond_status(restore, status, "");
        let error = h.failures.last().unwrap().clone();
        assert!(
            error.message.contains("confirm")
                && error
                    .message
                    .replace("Check your open orders", "Check Open Orders")
                    .contains("Check Open Orders")
                && !error.message.contains("immediately trigger"),
            "{status}: {}",
            error.message
        );
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{status}"
        );
        assert_eq!(error.protection, None, "{status}");
        assert!(
            !h.requests
                .iter()
                .any(|r| r.method == safe_cex_engine::Method::Post),
            "{status}: never resent"
        );
    }
}

fn guarded_row(row: &str) -> H {
    let mut h = H::pending_mode_with_orders(&format!("[{row}]"));
    h.reply("/positionSide/dual", r#"{"dualSidePosition":false}"#);
    h.engine.store_mut().update_ticker("BTCUSDT", |t| {
        t.last = 90.0;
        t.mark = 100.0;
    });
    h
}

// STOP and TAKE_PROFIT rest a limit; the replacement placed only market stops, so an
// edit silently turned a stop-limit into a stop-market. They are refused before any cancel.
#[test]
fn a_limit_stop_edit_is_refused_before_any_cancel() {
    for (kind, stop) in [("STOP", "110"), ("TAKE_PROFIT", "80")] {
        let mut h = guarded_row(&format!(
            r#"{{"orderId":991,"symbol":"BTCUSDT","type":"{kind}","side":"BUY","price":"111","stopPrice":"{stop}","origQty":"2","executedQty":"0","reduceOnly":true,"closePosition":false,"workingType":"MARK_PRICE","priceProtect":false,"timeInForce":"GTC","clientOrderId":"limit-stop","positionSide":"BOTH","status":"NEW"}}"#
        ));
        amend_guarded_stop(&mut h, if kind == "STOP" { 105.0 } else { 85.0 });
        assert!(
            !h.requests.iter().any(|r| r.url.contains("/order")),
            "{kind}: {:?}",
            h.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
        );
        let error = result(&h, 991).as_ref().unwrap_err();
        assert!(
            error.contains("stop-limit was not changed"),
            "{kind}: {error}"
        );
        assert_eq!(
            h.engine.store().order("991").unwrap().status,
            OrderStatus::Open
        );
    }
}

// An undocumented code may have placed the replacement: unknown, never a refusal that
// puts the old stop back beside it.
#[test]
fn an_unlisted_code_on_the_replacement_is_unknown_and_never_put_back() {
    let mut h = guarded_stop();
    amend_guarded_stop(&mut h, 105.0);
    let cancel = h.take("/order");
    h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
    let replacement = h.take("/order");
    h.respond(
        replacement,
        r#"{"code":-9999,"msg":"Internal processing issue."}"#,
    );
    assert_unknown_replacement(&h);
}

#[test]
fn the_replacement_keeps_the_originals_price_protection() {
    for protect in [true, false] {
        let mut h = guarded_row(&format!(
            r#"{{"orderId":991,"symbol":"BTCUSDT","type":"STOP_MARKET","side":"BUY","price":"0","stopPrice":"110","origQty":"2","executedQty":"0","reduceOnly":true,"closePosition":false,"workingType":"MARK_PRICE","priceProtect":{protect},"clientOrderId":"original-stop","positionSide":"BOTH","status":"NEW"}}"#
        ));
        amend_guarded_stop(&mut h, 105.0);
        let cancel = h.take("/order");
        h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
        let replacement = h.take("/order");
        let expected = if protect {
            "priceProtect=TRUE"
        } else {
            "priceProtect=FALSE"
        };
        assert!(replacement.url.contains(expected), "{}", replacement.url);
    }
}

// -1015 TOO_MANY_ORDERS is a documented rate limit: on a stop's replacement it may have
// placed the order, so it is unknown and never put back, whatever the HTTP status.
#[test]
fn a_too_many_orders_replacement_is_unknown_and_never_put_back() {
    let mut h = guarded_stop();
    amend_guarded_stop(&mut h, 105.0);
    let cancel = h.take("/order");
    h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
    let replacement = h.take("/order");
    h.respond_status(
        replacement,
        400,
        r#"{"code":-1015,"msg":"Too many new orders."}"#,
    );
    assert_unknown_replacement(&h);
}

// The put-back is a protective write too: an undocumented code on it is unknown, and
// nothing is sent again.
#[test]
fn an_unlisted_code_on_the_put_back_is_unknown_and_never_resent() {
    let mut h = guarded_stop();
    amend_guarded_stop(&mut h, 105.0);
    let cancel = h.take("/order");
    h.respond(cancel, r#"{"orderId":991,"status":"CANCELED"}"#);
    let replacement = h.take("/order");
    h.respond(
        replacement,
        r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
    );
    let restore = h.take("/order");
    assert!(restore.url.contains("stopPrice=110"));
    h.respond(
        restore,
        r#"{"code":-9999,"msg":"Internal processing issue."}"#,
    );
    assert_eq!(
        h.failures.last().unwrap().outcome,
        Some(safe_cex_engine::Outcome::Unknown)
    );
    assert_eq!(h.failures.last().unwrap().protection, None);
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
}

// Aster V3 `PUT /fapi/v3/order` modifies a resting LIMIT order in place; a refused
// modification "will be rejected and the original order will remain" (Sentry
// TEALSTREET-NEXT-ENF: a cancel-replace lost the order to the PERCENT_PRICE band).
const RESTING_LIMIT: &str = r#"[{"orderId":123,"symbol":"BTCUSDT","type":"LIMIT","side":"BUY","price":"100","origQty":"2","executedQty":"0.5","reduceOnly":false,"timeInForce":"GTC","clientOrderId":"resting","status":"PARTIALLY_FILLED"}]"#;

fn resting_limit_v3() -> H {
    let h = H::settled(Options::v3_wallet(), RESTING_LIMIT);
    assert!(h.engine.store().order("123").is_some());
    h
}

fn amend_resting(h: &mut H, price: Option<f64>, amount: Option<f64>) {
    h.event(Event::Command(safe_cex_engine::Command::AmendOrder {
        command: 60,
        id: "123".into(),
        price,
        amount,
    }));
}

fn query_value<'a>(url: &'a str, key: &str) -> Option<&'a str> {
    url.split_once('?')?
        .1
        .split('&')
        .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
}

#[test]
fn v3_limit_amend_modifies_in_place_and_never_cancels() {
    let mut h = resting_limit_v3();
    amend_resting(&mut h, Some(105.0), None);
    let writes: Vec<_> = h
        .requests
        .iter()
        .filter(|r| r.method != safe_cex_engine::Method::Get)
        .collect();
    assert_eq!(writes.len(), 1, "{writes:?}");
    let modify = writes[0];
    assert_eq!(modify.method, safe_cex_engine::Method::Put);
    assert!(modify.url.contains("/fapi/v3/order?"), "{}", modify.url);
    for (key, value) in [
        ("symbol", "BTCUSDT"),
        ("orderId", "123"),
        ("side", "BUY"),
        // Aster's quantity is the order's whole size, fills included.
        ("quantity", "2"),
        ("price", "105"),
    ] {
        assert_eq!(query_value(&modify.url, key), Some(value), "{}", modify.url);
    }
    let modify = h.take("/order");
    h.respond(
        modify,
        r#"{"orderId":123,"symbol":"BTCUSDT","status":"PARTIALLY_FILLED","price":"105","origQty":"2","executedQty":"0.5","type":"LIMIT","side":"BUY","updateTime":1700000000001}"#,
    );
    assert_eq!(
        h.done.last().map(|(c, r)| (*c, r.clone())),
        Some((60, Ok("[\"123\"]".to_owned())))
    );
    let order = h.engine.store().order("123").unwrap();
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.price, 105.0);
}

/// Aster retired the V1 order routes (TEAL-245): only V3's native modify keeps a
/// refused move resting, so a V1 limit amend sends nothing, never a cancel.
#[test]
fn v1_limit_amend_is_refused_before_any_write() {
    let mut h = H::settled(
        Options {
            key: Some("documented-key".into()),
            secret: Some("synthetic-secret".into()),
            ..Default::default()
        },
        RESTING_LIMIT,
    );
    assert!(h.engine.store().order("123").is_some());
    amend_resting(&mut h, Some(105.0), None);
    assert!(
        h.requests
            .iter()
            .all(|r| r.method == safe_cex_engine::Method::Get),
        "{:?}",
        h.requests
    );
    let error = h.failures.last().unwrap();
    assert!(
        error.message.contains("order was not changed") && error.message.contains("V3"),
        "{error:?}"
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert_eq!(
        h.engine.store().order("123").unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn v3_limit_amend_sends_the_requested_total_size() {
    let mut h = resting_limit_v3();
    amend_resting(&mut h, None, Some(3.0));
    let modify = h.take("/order");
    assert_eq!(modify.method, safe_cex_engine::Method::Put);
    assert_eq!(query_value(&modify.url, "quantity"), Some("3"));
    assert_eq!(query_value(&modify.url, "price"), Some("100"));
}

#[test]
fn v3_limit_amend_refused_by_the_price_band_leaves_the_order_resting() {
    let mut h = resting_limit_v3();
    amend_resting(&mut h, Some(130.0), None);
    let modify = h.take("/order");
    h.respond(
        modify,
        r#"{"code":-4016,"msg":"Limit price can't be higher than 110.000000."}"#,
    );
    let error = h.failures.last().unwrap();
    assert_eq!(
        error.message,
        "Your BTCUSDT order was not changed: Limit price can't be higher than 110.000000."
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert_eq!(error.protection, None);
    assert!(!error.message.contains("cancelled"), "{error:?}");
    let order = h.engine.store().order("123").unwrap();
    assert_eq!((order.status, order.price), (OrderStatus::Open, 100.0));
    assert!(
        !h.requests
            .iter()
            .any(|r| r.method != safe_cex_engine::Method::Get),
        "{:?}",
        h.requests
    );
}

/// TEALSTREET-NEXT-FH4: a small move rounded back onto the order's own price, and Aster
/// refuses a modify that changes nothing.
#[test]
fn v3_limit_amend_that_changes_nothing_is_done_when_aster_refuses_it() {
    const REFUSED: &str = r#"{"code":-2033,"msg":"invalid order modification."}"#;
    for (price, amount) in [(Some(100.0), None), (None, Some(2.0))] {
        let mut h = resting_limit_v3();
        amend_resting(&mut h, price, amount);
        let modify = h.take("/order");
        assert_eq!(query_value(&modify.url, "price"), Some("100"));
        assert_eq!(query_value(&modify.url, "quantity"), Some("2"));
        h.respond_status(modify, 400, REFUSED);
        assert_eq!(
            h.done.last().map(|(c, r)| (*c, r.clone())),
            Some((60, Ok("[\"123\"]".to_owned())))
        );
        let order = h.engine.store().order("123").unwrap();
        assert_eq!(
            (order.status, order.price, order.amount),
            (OrderStatus::Open, 100.0, 2.0)
        );
        no_write_after_the_modify(&h);
    }

    // The same answer to a real change is still a refusal.
    let mut h = resting_limit_v3();
    amend_resting(&mut h, Some(105.0), None);
    let modify = h.take("/order");
    h.respond_status(modify, 400, REFUSED);
    let error = h.failures.last().unwrap();
    assert_eq!(
        error.message,
        "Your BTCUSDT order was not changed: invalid order modification."
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert_eq!(error.venue_code.as_deref(), Some("-2033"));
}

#[test]
fn v3_limit_amend_without_a_reply_is_unknown_and_never_resent() {
    let mut h = resting_limit_v3();
    amend_resting(&mut h, Some(105.0), None);
    let modify = h.take("/order");
    h.respond_status(modify, 502, "Bad Gateway");
    let error = h.failures.last().unwrap();
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(error.message.matches("Check your open orders").count(), 1);
    assert!(
        !h.requests
            .iter()
            .any(|r| r.method != safe_cex_engine::Method::Get),
        "{:?}",
        h.requests
    );
}

fn no_write_after_the_modify(h: &H) {
    assert!(
        !h.requests
            .iter()
            .any(|r| r.method != safe_cex_engine::Method::Get),
        "{:?}",
        h.requests
    );
}

// A 200 that does not name this order and its state proves nothing: Unknown, never resent.
#[test]
fn v3_limit_amend_with_an_unproven_answer_is_unknown_and_never_resent() {
    for body in [
        "not json",
        r#"{"symbol":"BTCUSDT"}"#,
        r#"{"orderId":123,"symbol":"BTCUSDT"}"#,
        r#"{"orderId":124,"symbol":"BTCUSDT","status":"NEW","price":"105","origQty":"2","executedQty":"0.5"}"#,
    ] {
        let mut h = resting_limit_v3();
        amend_resting(&mut h, Some(105.0), None);
        let modify = h.take("/order");
        h.respond(modify, body);
        let error = h.failures.last().unwrap();
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{body}: {error:?}"
        );
        assert_eq!(
            error.message.matches("Check your open orders").count(),
            1,
            "{body}: {error:?}"
        );
        assert!(!error.message.contains("not changed"), "{body}: {error:?}");
        // The journal never records an unproven modify as applied.
        let rows = error.elements.as_ref().expect("the modify's result");
        assert!(
            matches!(
                rows[0].result,
                safe_cex_engine::write_plan::ElementResult::Unknown { .. }
            ),
            "{body}: {:?}",
            rows[0].result
        );
        assert_eq!(
            h.engine.store().order("123").unwrap().price,
            100.0,
            "{body}"
        );
        no_write_after_the_modify(&h);
    }
}

#[test]
fn v3_limit_amend_that_ends_the_order_says_so() {
    for (status, state) in [
        ("CANCELED", "was cancelled"),
        ("EXPIRED", "expired"),
        ("REJECTED", "was rejected"),
    ] {
        let mut h = resting_limit_v3();
        amend_resting(&mut h, Some(105.0), None);
        let modify = h.take("/order");
        h.respond(
            modify,
            &format!(
                r#"{{"orderId":123,"symbol":"BTCUSDT","status":"{status}","price":"105","origQty":"2","executedQty":"0.5","type":"LIMIT","side":"BUY"}}"#
            ),
        );
        let error = h.failures.last().unwrap();
        assert_eq!(
            error.message,
            format!("Your BTCUSDT order {state} instead of moving"),
            "{status}"
        );
        assert_eq!(error.outcome, None, "{status}");
        assert_eq!(
            h.engine.store().order("123").map(|o| o.status),
            Some(OrderStatus::Canceled),
            "{status}"
        );
        // The journal records the order's end, not an unknown write.
        let rows = error.elements.as_ref().expect("the modify's result");
        assert_eq!(rows.len(), 1, "{status}");
        assert!(
            matches!(
                &rows[0].result,
                safe_cex_engine::write_plan::ElementResult::Applied {
                    effect: safe_cex_engine::write_plan::AppliedEffect::Cancel,
                    target_order_id: Some(id),
                    ..
                } if id == "123"
            ),
            "{status}: {:?}",
            rows[0].result
        );
        no_write_after_the_modify(&h);
    }
}

// Aster may answer a modify at or under the filled size by ending the order.
#[test]
fn v3_limit_amend_to_the_filled_size_is_refused_before_any_modify() {
    for amount in [0.5, 0.4] {
        let mut h = resting_limit_v3();
        amend_resting(&mut h, None, Some(amount));
        let error = h.failures.last().unwrap();
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::NotSent),
            "{amount}"
        );
        assert!(
            error
                .message
                .starts_with("Your BTCUSDT order was not changed"),
            "{error:?}"
        );
        no_write_after_the_modify(&h);
    }
}

#[test]
fn malformed_account_update_revokes_completeness() {
    let mut h = H::new();
    assert!(h.engine.store().positions_complete());
    h.ws(serde_json::json!({"e":"ACCOUNT_UPDATE","a":{"P":"bad"}}));
    assert!(!h.engine.store().positions_complete());
}

/// TEAL-181: a cascade leg whose cancel reply doesn't prove it ended stays live, so
/// later stream frames and snapshots keep reporting it.
#[test]
fn an_unproven_cascade_leg_cancel_keeps_the_leg_live_for_stream_and_snapshots() {
    const STEM: &str = "tslk0123456789abcdef01234567";
    let mut h = H::new();
    h.ws(json!({"e":"ORDER_TRADE_UPDATE","E":10,"o":{"i":100,"s":"BTCUSDT","S":"BUY","o":"LIMIT","ot":"LIMIT","X":"NEW","p":"100","q":"1","z":"0","f":"GTC","c":format!("{STEM}es")}}));
    let leg = |time: u64, stop: &str| json!({"e":"ORDER_TRADE_UPDATE","E":time,"o":{"i":101,"s":"BTCUSDT","S":"SELL","o":"STOP_MARKET","ot":"STOP_MARKET","X":"NEW","p":"0","sp":stop,"q":"1","z":"0","R":true,"wt":"MARK_PRICE","c":format!("{STEM}s")}});
    h.ws(leg(11, "90"));
    assert!(h.engine.store().order("101").is_some());
    h.event(Event::Command(safe_cex_engine::Command::CancelOrders {
        command: 40,
        ids: vec!["100".into()],
    }));
    h.reply(
        "/order",
        &json!({"orderId":100,"symbol":"BTCUSDT","status":"CANCELED","clientOrderId":format!("{STEM}es"),"price":"100","origQty":"1","executedQty":"0","type":"LIMIT","side":"BUY","reduceOnly":false,"positionSide":"BOTH"}).to_string(),
    );
    let live = json!({"orderId":101,"symbol":"BTCUSDT","status":"NEW","clientOrderId":format!("{STEM}s"),"price":"0","stopPrice":"90","origQty":"1","executedQty":"0","type":"STOP_MARKET","side":"SELL","reduceOnly":true,"positionSide":"BOTH","workingType":"MARK_PRICE","time":11});
    h.reply("/order", &live.to_string());
    h.reply("/order", "{}");
    let (_, result) = h.done.iter().find(|(id, _)| *id == 40).unwrap();
    let message = result.as_ref().unwrap_err();
    assert!(message.contains("may still be open"), "{message}");
    let row = |h: &H| h.engine.store().order("101").map(|o| (o.status, o.price));
    assert_eq!(row(&h), Some((OrderStatus::Open, 90.0)));
    h.ws(leg(12, "95"));
    assert_eq!(row(&h), Some((OrderStatus::Open, 95.0)));
    // The startup snapshot predates the stream frames; the fresh one follows it.
    let mut later = live.clone();
    later["stopPrice"] = json!("85");
    later["time"] = json!(13);
    h.fire_after(10_000.0);
    h.reply("/openOrders", &format!("[{later}]"));
    h.fire_after(1_000.0);
    h.reply("/openOrders", &format!("[{later}]"));
    assert_eq!(row(&h), Some((OrderStatus::Open, 85.0)));
}

#[test]
fn a_leg_the_caller_cancelled_unproven_is_shown_again_once_the_cascade_finds_it_live() {
    const STEM: &str = "tslk0123456789abcdef01234567";
    let mut h = H::new();
    h.ws(json!({"e":"ORDER_TRADE_UPDATE","E":10,"o":{"i":100,"s":"BTCUSDT","S":"BUY","o":"LIMIT","ot":"LIMIT","X":"NEW","p":"100","q":"1","z":"0","f":"GTC","c":format!("{STEM}es")}}));
    let leg = |time: u64, stop: &str| json!({"e":"ORDER_TRADE_UPDATE","E":time,"o":{"i":101,"s":"BTCUSDT","S":"SELL","o":"STOP_MARKET","ot":"STOP_MARKET","X":"NEW","p":"0","sp":stop,"q":"1","z":"0","R":true,"wt":"MARK_PRICE","c":format!("{STEM}s")}});
    h.ws(leg(11, "90"));
    h.event(Event::Command(safe_cex_engine::Command::CancelOrders {
        command: 40,
        ids: vec!["100".into(), "101".into()],
    }));
    h.reply(
        "/order",
        &json!({"orderId":100,"symbol":"BTCUSDT","status":"CANCELED","clientOrderId":format!("{STEM}es"),"price":"100","origQty":"1","executedQty":"0","type":"LIMIT","side":"BUY","reduceOnly":false,"positionSide":"BOTH"}).to_string(),
    );
    // The caller's own cancel of 101 answers without its row, then the cascade reads it live.
    h.reply("/order", "{}");
    let live = json!({"orderId":101,"symbol":"BTCUSDT","status":"NEW","clientOrderId":format!("{STEM}s"),"price":"0","stopPrice":"90","origQty":"1","executedQty":"0","type":"STOP_MARKET","side":"SELL","reduceOnly":true,"positionSide":"BOTH","workingType":"MARK_PRICE","time":11});
    h.reply("/order", &live.to_string());
    h.reply("/order", "{}");
    let (_, result) = h.done.iter().find(|(id, _)| *id == 40).unwrap();
    let message = result.as_ref().unwrap_err();
    assert!(message.contains("may still be open"), "{message}");
    let status = |h: &H| h.engine.store().order("101").map(|o| o.status);
    assert_eq!(status(&h), Some(OrderStatus::Open));
    // Later stream frames and snapshots reach it again.
    let row = |h: &H| h.engine.store().order("101").map(|o| (o.status, o.price));
    h.ws(leg(12, "95"));
    assert_eq!(row(&h), Some((OrderStatus::Open, 95.0)));
    // The startup snapshot predates the stream frames; the fresh one follows it.
    let mut later = live.clone();
    later["stopPrice"] = json!("85");
    later["time"] = json!(13);
    h.fire_after(10_000.0);
    h.reply("/openOrders", &format!("[{later}]"));
    h.fire_after(1_000.0);
    h.reply("/openOrders", &format!("[{later}]"));
    assert_eq!(row(&h), Some((OrderStatus::Open, 85.0)));
}

/// The caller's own cancel of leg 101 answers without its row, and the cascade's
/// read of the leg proves nothing: the leg stays reachable and that cancel Unknown.
fn an_unproven_own_leg_cancel_survives_an_unreadable_leg(status: u16, body: &str) {
    use safe_cex_engine::write_plan::ElementResult;
    const STEM: &str = "tslk0123456789abcdef01234567";
    let mut h = H::new();
    h.ws(json!({"e":"ORDER_TRADE_UPDATE","E":10,"o":{"i":100,"s":"BTCUSDT","S":"BUY","o":"LIMIT","ot":"LIMIT","X":"NEW","p":"100","q":"1","z":"0","f":"GTC","c":format!("{STEM}es")}}));
    let leg = |time: u64, stop: &str| json!({"e":"ORDER_TRADE_UPDATE","E":time,"o":{"i":101,"s":"BTCUSDT","S":"SELL","o":"STOP_MARKET","ot":"STOP_MARKET","X":"NEW","p":"0","sp":stop,"q":"1","z":"0","R":true,"wt":"MARK_PRICE","c":format!("{STEM}s")}});
    h.ws(leg(11, "90"));
    h.event(Event::Command(safe_cex_engine::Command::CancelOrders {
        command: 40,
        ids: vec!["100".into(), "101".into()],
    }));
    h.reply(
        "/order",
        &json!({"orderId":100,"symbol":"BTCUSDT","status":"CANCELED","clientOrderId":format!("{STEM}es"),"price":"100","origQty":"1","executedQty":"0","type":"LIMIT","side":"BUY","reduceOnly":false,"positionSide":"BOTH"}).to_string(),
    );
    // The caller's own cancel of 101 answers without its row; the leg read proves nothing.
    h.reply("/order", "{}");
    let read = h.take("/order");
    h.respond_status(read, status, body);
    assert!(h.requests.iter().all(|r| !r.url.contains("/order?")));
    let error = h
        .failures
        .last()
        .expect("the command fails visibly")
        .clone();
    assert!(
        error.message.contains("may still be open"),
        "{}",
        error.message
    );
    let row = |h: &H| h.engine.store().order("101").map(|o| (o.status, o.price));
    assert_eq!(row(&h).map(|(status, _)| status), Some(OrderStatus::Open));
    // Later stream frames and snapshots reach it.
    h.ws(leg(12, "95"));
    assert_eq!(row(&h), Some((OrderStatus::Open, 95.0)));
    let later = json!({"orderId":101,"symbol":"BTCUSDT","status":"NEW","clientOrderId":format!("{STEM}s"),"price":"0","stopPrice":"85","origQty":"1","executedQty":"0","type":"STOP_MARKET","side":"SELL","reduceOnly":true,"positionSide":"BOTH","workingType":"MARK_PRICE","time":13});
    h.fire_after(10_000.0);
    h.reply("/openOrders", &format!("[{later}]"));
    assert_eq!(row(&h), Some((OrderStatus::Open, 85.0)));
    // The caller's own cancel of 101 is no longer reported applied.
    let rows = error.elements.as_ref().expect("each cancel's result");
    assert!(
        matches!(rows[0].result, ElementResult::Applied { .. }),
        "{:?}",
        rows[0].result
    );
    assert!(
        matches!(rows[1].result, ElementResult::Unknown { .. }),
        "{:?}",
        rows[1].result
    );
}

#[test]
fn a_leg_the_caller_cancelled_unproven_stays_reachable_when_its_read_is_lost() {
    an_unproven_own_leg_cancel_survives_an_unreadable_leg(502, "Bad Gateway");
}

#[test]
fn a_leg_the_caller_cancelled_unproven_stays_reachable_when_aster_has_no_record() {
    an_unproven_own_leg_cancel_survives_an_unreadable_leg(
        400,
        r#"{"code":-2013,"msg":"Order does not exist."}"#,
    );
}

/// The caller's own cancel of leg 101 answers without its row and Aster's stream
/// then reports 101 cancelled, before or after that reply: a cascade read that
/// proves nothing doesn't show the venue-cancelled leg open again.
fn a_venue_cancelled_leg_stays_cancelled_after_an_unreadable_leg(
    frame_first: bool,
    status: u16,
    body: &str,
) {
    const STEM: &str = "tslk0123456789abcdef01234567";
    let mut h = H::new();
    h.ws(json!({"e":"ORDER_TRADE_UPDATE","E":10,"o":{"i":100,"s":"BTCUSDT","S":"BUY","o":"LIMIT","ot":"LIMIT","X":"NEW","p":"100","q":"1","z":"0","f":"GTC","c":format!("{STEM}es")}}));
    let leg = |time: u64, state: &str| json!({"e":"ORDER_TRADE_UPDATE","E":time,"o":{"i":101,"s":"BTCUSDT","S":"SELL","o":"STOP_MARKET","ot":"STOP_MARKET","X":state,"p":"0","sp":"90","q":"1","z":"0","R":true,"wt":"MARK_PRICE","c":format!("{STEM}s")}});
    h.ws(leg(11, "NEW"));
    h.event(Event::Command(safe_cex_engine::Command::CancelOrders {
        command: 40,
        ids: vec!["100".into(), "101".into()],
    }));
    h.reply(
        "/order",
        &json!({"orderId":100,"symbol":"BTCUSDT","status":"CANCELED","clientOrderId":format!("{STEM}es"),"price":"100","origQty":"1","executedQty":"0","type":"LIMIT","side":"BUY","reduceOnly":false,"positionSide":"BOTH"}).to_string(),
    );
    if frame_first {
        h.ws(leg(12, "CANCELED"));
        h.reply("/order", "{}");
    } else {
        h.reply("/order", "{}");
        h.ws(leg(12, "CANCELED"));
    }
    let status_of = |h: &H| h.engine.store().order("101").map(|o| o.status);
    assert_eq!(status_of(&h), Some(OrderStatus::Canceled));
    let read = h.take("/order");
    h.respond_status(read, status, body);
    let (_, result) = h.done.iter().find(|(id, _)| *id == 40).unwrap();
    let message = result.as_ref().unwrap_err();
    assert!(message.contains("may still be open"), "{message}");
    assert_eq!(status_of(&h), Some(OrderStatus::Canceled));
}

#[test]
fn a_venue_cancelled_leg_stays_cancelled_when_its_read_is_lost() {
    for frame_first in [false, true] {
        a_venue_cancelled_leg_stays_cancelled_after_an_unreadable_leg(
            frame_first,
            502,
            "Bad Gateway",
        );
    }
}

#[test]
fn a_venue_cancelled_leg_stays_cancelled_when_aster_has_no_record() {
    for frame_first in [false, true] {
        a_venue_cancelled_leg_stays_cancelled_after_an_unreadable_leg(
            frame_first,
            400,
            r#"{"code":-2013,"msg":"Order does not exist."}"#,
        );
    }
}

const READ_TOKEN: &str = "01234567-89ab-4def-8123-456789abcdef-000000000001";
const COVER_LIMIT: &str = r#"{"orderId":200,"symbol":"BTCUSDT","type":"LIMIT","side":"SELL","price":"110","origQty":"1","executedQty":"0","status":"NEW","timeInForce":"GTC","reduceOnly":false,"closePosition":false}"#;
const COVER_STOP: &str = r#"{"orderId":992,"symbol":"BTCUSDT","type":"STOP_MARKET","side":"SELL","price":"0","stopPrice":"90","origQty":"1","executedQty":"0","reduceOnly":true,"closePosition":false,"workingType":"MARK_PRICE","priceProtect":false,"status":"NEW"}"#;

/// Asks for a causal read of BTCUSDT; only a read released after this can answer.
fn ask_for_cover(h: &mut H) {
    h.event(Event::Command(safe_cex_engine::Command::Venue {
        command: 900,
        action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
            symbols: Some(vec!["BTCUSDT".into()]),
            token: READ_TOKEN.into(),
        },
    }));
    assert!(h.failures.is_empty(), "{:?}", h.failures);
}
fn covered(h: &mut H) -> bool {
    use safe_cex_engine::wire::{section, sections};
    sections(h.engine.snapshot_frame(h.now)).any(|(kind, _)| kind == section::ORDERS_READ_TOKEN)
}

/// One `openOrders` answer lists limits and conditional orders alike.
#[test]
fn a_complete_orders_read_with_its_stops_answers_a_causal_ask() {
    let mut h = H::new();
    assert!(!covered(&mut h));
    ask_for_cover(&mut h);
    assert!(!covered(&mut h), "nothing answered yet");
    h.reply("/openOrders", &format!("[{COVER_LIMIT},{COVER_STOP}]"));
    assert!(covered(&mut h));
    let stop = h.engine.store().order("992").unwrap();
    assert_eq!(
        (stop.kind, stop.price),
        (safe_cex_engine::model::OrderType::StopLoss, 90.0)
    );
    assert!(h.engine.store().order("200").is_some());
}
#[test]
fn a_read_released_before_the_ask_does_not_answer_it() {
    let mut h = H::new();
    h.ws(order(10.0, "NEW", "0", 0));
    h.fire_after(10_000.0);
    let earlier = h.take("/openOrders");
    ask_for_cover(&mut h);
    h.respond(earlier, "[]");
    assert!(!covered(&mut h));
    h.reply("/openOrders", "[]");
    assert!(covered(&mut h));
}
#[test]
fn a_failed_or_partly_unreadable_orders_read_never_covers() {
    let unreadable = format!(
        "[{COVER_LIMIT},{}]",
        COVER_STOP.replace(r#""origQty":"1""#, r#""origQty":"bad""#)
    );
    for (status, body) in [
        (503, "Service Unavailable"),
        (200, r#"{"code":-1000,"msg":"unknown"}"#),
        (200, unreadable.as_str()),
    ] {
        let mut h = H::new();
        ask_for_cover(&mut h);
        let read = h.take("/openOrders");
        h.respond_status(read, status, body);
        assert!(!covered(&mut h), "{status} {body}");
    }
}
#[test]
fn an_order_placed_after_the_read_started_leaves_it_without_a_cover() {
    let mut h = H::new();
    ask_for_cover(&mut h);
    let read = h.take("/openOrders");
    h.ws(order(10.0, "NEW", "0", 0));
    h.respond(read, "[]");
    assert!(!covered(&mut h));
    assert!(h.engine.store().order("123").is_some(), "the order stays");
    h.fire_after(10_000.0);
    h.reply(
        "/openOrders",
        r#"[{"symbol":"BTCUSDT","orderId":123,"price":"100","origQty":"2","executedQty":"0","status":"NEW","side":"BUY","type":"LIMIT","time":10}]"#,
    );
    assert!(covered(&mut h), "the next read covers it");
    assert!(h.engine.store().order("123").is_some());
}
/// Aster can still list an order whose end it already reported: that list proves nothing.
#[test]
fn a_list_that_still_holds_an_ended_order_never_covers() {
    let mut h = H::new();
    h.ws(order(10.0, "NEW", "0", 0));
    h.ws(order(11.0, "CANCELED", "0", 0));
    ask_for_cover(&mut h);
    h.reply(
        "/openOrders",
        r#"[{"symbol":"BTCUSDT","orderId":123,"price":"100","origQty":"2","executedQty":"0","status":"NEW","side":"BUY","type":"LIMIT","time":10}]"#,
    );
    assert!(!covered(&mut h));
}
/// The cover speaks only for carried markets; an unreadable row naming none might be on one.
#[test]
fn an_uncarried_market_leaves_the_carried_ones_covered_and_an_unnamed_one_does_not() {
    let unreadable = COVER_STOP.replace(r#""origQty":"1""#, r#""origQty":"bad""#);
    for (symbol, proves) in [("GONEUSDT", true), ("", false)] {
        let mut h = H::new();
        ask_for_cover(&mut h);
        let other = unreadable.replace("BTCUSDT", symbol);
        h.reply("/openOrders", &format!("[{COVER_LIMIT},{other}]"));
        assert_eq!(covered(&mut h), proves, "{symbol}");
        assert!(h.engine.store().order("200").is_some());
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
fn named_leg(h: &H, id: &str) -> Option<PositionSide> {
    let order = h.engine.store().order(id).unwrap_or_else(|| panic!("{id}"));
    order.extra.as_ref().and_then(|extra| extra.position_side)
}

#[test]
fn a_hedge_closer_names_its_leg_and_does_not_block_the_other_legs_stop() {
    let price = |side: &str| if side == "SELL" { "60500" } else { "59500" };
    let mut listed = Vec::new();
    for (i, (side, leg, _)) in LEG_CASES.into_iter().enumerate() {
        for (id, kind, limit, trigger) in [
            (700 + i, "LIMIT", price(side), "0"),
            (720 + i, "STOP_MARKET", "0", "58000"),
        ] {
            let mut row = json!({"orderId":id,"symbol":"BTCUSDT","type":kind,"side":side,"price":limit,"stopPrice":trigger,"origQty":"0.05","executedQty":"0","reduceOnly":false,"closePosition":false,"workingType":"MARK_PRICE","timeInForce":"GTC","status":"NEW"});
            if let Some(leg) = leg {
                row["positionSide"] = leg.into();
            }
            listed.push(row);
        }
    }
    let mut h = H::pending_mode_with_orders(&Value::from(listed).to_string());
    h.reply("/positionSide/dual", r#"{"dualSidePosition":true}"#);
    for (i, (side, leg, _)) in LEG_CASES.into_iter().enumerate() {
        for (id, kind, limit, trigger) in [
            (740 + i, "LIMIT", price(side), "0"),
            (760 + i, "STOP_MARKET", "0", "58000"),
        ] {
            let mut row = json!({"i":id,"s":"BTCUSDT","S":side,"o":kind,"ot":kind,"x":"NEW","X":"NEW","p":limit,"sp":trigger,"q":"0.05","z":"0","l":"0","L":"0","ap":"0","t":0,"R":false,"cp":false,"f":"GTC","c":"closer","wt":"MARK_PRICE"});
            if let Some(leg) = leg {
                row["ps"] = leg.into();
            }
            h.ws(json!({"e":"ORDER_TRADE_UPDATE","E":1700000000500_u64,"T":1700000000500_u64,"o":row}));
        }
    }
    for (i, (_, _, expected)) in LEG_CASES.into_iter().enumerate() {
        for base in [700, 720, 740, 760] {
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
}
