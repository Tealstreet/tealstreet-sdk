//! Drives a Binance engine through scripted responses and frames.
#![allow(dead_code)]
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Notice, PublicFeedPolicy, RequestId, Response,
    SocketId, TimerId,
};
use safe_cex_venue_binance::BinanceFutures;
mod config;
#[allow(unused_imports)]
pub use config::keyed;
pub use config::{Options, engine};
use safe_cex_engine::signing::{
    Algorithm, Capability, KeyRef, Provider, SignError, SignFuture, SignRequest, SignResult, Signer,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The fixture's local signer, made to defer while `hold` is set: each signature
/// is then a parked `Action::Sign` that the test delivers in the order it chooses.
struct Gated {
    inner: Provider,
    hold: Arc<AtomicBool>,
}
impl Signer for Gated {
    fn sign(&self, request: SignRequest) -> SignFuture {
        self.inner.sign(request)
    }
    fn immediate(&self) -> bool {
        !self.hold.load(Ordering::SeqCst)
    }
    fn sign_ready(&self, request: &SignRequest) -> Option<Result<SignResult, SignError>> {
        if self.hold.load(Ordering::SeqCst) {
            None
        } else {
            self.inner.sign_ready(request)
        }
    }
    fn can_sign(&self, key: &KeyRef, algorithm: Algorithm) -> Capability {
        self.inner.can_sign(key, algorithm)
    }
}

pub struct Deferred {
    inner: Provider,
    hold: Arc<AtomicBool>,
    /// Parked signatures in arrival order: (attempt, work).
    pub parked: Vec<(RequestId, SignRequest)>,
}

pub const EXCHANGE_INFO: &str = r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","marginAsset":"USDT","contractType":"PERPETUAL","filters":[{"filterType":"MIN_NOTIONAL","notional":"0.15"},{"filterType":"PRICE_FILTER","tickSize":"0.10"},{"filterType":"LOT_SIZE","stepSize":"0.001","minQty":"0.001","maxQty":"1000"},{"filterType":"MARKET_LOT_SIZE","stepSize":"0.001","minQty":"0.001","maxQty":"120"}]}]}"#;
pub const DAILY: &str = r#"[{"symbol":"BTCUSDT","lastPrice":"100","priceChangePercent":"1","volume":"2","quoteVolume":"3"}]"#;
pub const BOOK_TICKERS: &str = r#"[{"symbol":"BTCUSDT","bidPrice":"99.9","askPrice":"100.1"}]"#;
pub const PREMIUM: &str = r#"[{"symbol":"BTCUSDT","markPrice":"100","indexPrice":"100","lastFundingRate":"0.0001","nextFundingTime":1700000000000}]"#;

/// Exact wire quantities from a single placement or an ordered native batch.
pub fn quantities(request: &HttpRequest) -> Vec<f64> {
    let (name, value) = request
        .url
        .split_once('?')
        .unwrap()
        .1
        .split('&')
        .find_map(|part| {
            let (name, value) = part.split_once('=')?;
            matches!(name, "quantity" | "batchOrders").then_some((name, value))
        })
        .unwrap();
    let mut decoded = Vec::new();
    let mut at = 0;
    while at < value.len() {
        if value.as_bytes()[at] == b'%' {
            decoded.push(u8::from_str_radix(&value[at + 1..at + 3], 16).unwrap());
            at += 3;
        } else {
            decoded.push(value.as_bytes()[at]);
            at += 1;
        }
    }
    let text = String::from_utf8(decoded).unwrap();
    if name == "quantity" {
        vec![text.parse().unwrap()]
    } else {
        serde_json::from_str::<Vec<serde_json::Value>>(&text)
            .unwrap()
            .iter()
            .map(|row| row["quantity"].as_str().unwrap().parse().unwrap())
            .collect()
    }
}

pub struct Harness {
    /// The latest body answered per path, to repeat for the first open's position read.
    answered: Vec<(String, String)>,
    pub engine: Engine<BinanceFutures>,
    pub now: f64,
    pub requests: Vec<HttpRequest>,
    pub sockets: Vec<(SocketId, String)>,
    pub sent: Vec<(SocketId, String)>,
    pub closed: Vec<SocketId>,
    pub timers: Vec<(TimerId, f64)>,
    pub done: Vec<(u32, Result<String, String>)>,
    /// Structured detail of failed commands.
    pub failures: Vec<(u32, safe_cex_engine::VenueError)>,
    /// Startup failures a test expects; any other panics.
    pub expect_startup_failure: bool,
    pub startup_failures: Vec<safe_cex_engine::VenueError>,
    pub logs: Vec<String>,
    /// Logs at `Level::Error`, also present in `logs`.
    pub errors: Vec<String>,
    pub command_errors: Vec<(u32, String)>,
    pub events: Vec<safe_cex_engine::log::LogEvent>,
    pub command_notices: Vec<(u32, &'static str)>,
    pub progress: Vec<(u32, Vec<safe_cex_engine::OrderIdentityReceipt>)>,
    pub progress_at_request: Vec<(RequestId, usize)>,
    pub deferred: Option<Deferred>,
    /// `Notice::OrderTriggered`: (symbol, order id, its algo's identities).
    pub triggered: Vec<(String, String, Vec<String>)>,
    /// `Notice::OrderNativeId`: (symbol, client-keyed order id, native id).
    pub native_ids: Vec<(String, String, String)>,
    /// `Notice::PlacementNativeId`: (command, symbol, client id, native id).
    pub placement_native_ids: Vec<(u32, String, String, String)>,
}

impl Harness {
    /// A public-data engine with markets and tickers loaded and sockets open.
    pub fn new() -> Self {
        let mut harness = Self::started(Options {
            public_data_only: true,
            ..Options::default()
        });
        harness.load_public();
        harness.event(Event::Command(Command::SubscribeOrderBook {
            symbol: "BTCUSDT".into(),
        }));
        harness
    }

    pub fn started(options: Options) -> Self {
        Self::started_with_policy(options, PublicFeedPolicy::Direct)
    }

    pub fn started_with_policy(options: Options, policy: PublicFeedPolicy) -> Self {
        let mut engine = engine(options);
        engine.set_public_feed_policy(policy).unwrap();
        Self::from_engine(engine)
    }

    /// `started`, with signing that defers on `hold_signatures(true)`.
    pub fn started_deferred(options: Options) -> Self {
        let (venue, inner) = options.build();
        let hold = Arc::new(AtomicBool::new(false));
        let mut engine = safe_cex_engine::test_support::seeded_engine(venue);
        engine
            .set_signer(Some(Arc::new(Gated {
                inner: inner.clone(),
                hold: hold.clone(),
            })))
            .unwrap();
        engine
            .set_public_feed_policy(PublicFeedPolicy::Direct)
            .unwrap();
        Self::build(
            engine,
            Some(Deferred {
                inner,
                hold,
                parked: Vec::new(),
            }),
        )
    }

    pub fn from_engine(engine: Engine<BinanceFutures>) -> Self {
        Self::build(engine, None)
    }

    fn build(engine: Engine<BinanceFutures>, deferred: Option<Deferred>) -> Self {
        let mut harness = Self {
            engine,
            now: 1_000.0,
            requests: Vec::new(),
            sockets: Vec::new(),
            sent: Vec::new(),
            closed: Vec::new(),
            timers: Vec::new(),
            answered: Vec::new(),
            done: Vec::new(),
            failures: Vec::new(),
            expect_startup_failure: false,
            startup_failures: Vec::new(),
            logs: Vec::new(),
            errors: Vec::new(),
            command_errors: Vec::new(),
            command_notices: Vec::new(),
            events: Vec::new(),
            progress: Vec::new(),
            progress_at_request: Vec::new(),
            deferred,
            triggered: Vec::new(),
            native_ids: Vec::new(),
            placement_native_ids: Vec::new(),
        };
        harness.engine.start(harness.now);
        harness.collect();
        harness
    }

    pub fn load_public(&mut self) {
        self.respond("/fapi/v1/exchangeInfo", 200, EXCHANGE_INFO);
        self.respond("/fapi/v1/ticker/24hr", 200, DAILY);
        self.respond("/fapi/v1/ticker/bookTicker", 200, BOOK_TICKERS);
        self.respond("/fapi/v1/premiumIndex", 200, PREMIUM);
        for path in ["/public/ws", "/market/ws"] {
            let socket = self.socket(path).expect("socket connects after tickers");
            self.event(Event::WsOpened { socket });
        }
    }

    pub fn hold_signatures(&mut self, hold: bool) {
        let deferred = self.deferred.as_ref().expect("a deferred-signing harness");
        deferred.hold.store(hold, Ordering::SeqCst);
    }

    /// Delivers the parked signature of the request whose path contains `path`.
    pub fn sign(&mut self, path: &str) {
        let deferred = self.deferred.as_mut().expect("a deferred-signing harness");
        let index = deferred
            .parked
            .iter()
            .position(|(_, work)| work.context.path.contains(path))
            .unwrap_or_else(|| panic!("no parked signature for {path}"));
        let (attempt, work) = deferred.parked.remove(index);
        let result = deferred.inner.sign_ready(&work).expect("local signer");
        self.event(Event::Signed { attempt, result });
    }

    /// Prepares every managed route at once and parks each `Action::Sign`.
    fn deferred_actions(&mut self) -> Vec<Action> {
        use safe_cex_engine::request_context::{Claim, HttpAction, Prepared};
        let now = self.now;
        self.engine.prepare_dispatch(now);
        let mut queue: std::collections::VecDeque<_> = self.engine.drain_actions().collect();
        let mut actions = Vec::new();
        while let Some(action) = queue.pop_front() {
            match action {
                Action::ManagedHttp(action) => match *action {
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } => {
                        if self.engine.http_preparation_pending(preparation) {
                            let id = request.id.0;
                            let prepared = Prepared {
                                id,
                                expires_at: None,
                            };
                            self.engine.http_prepared(now, preparation, prepared);
                        }
                    }
                    HttpAction::Bind {
                        permit, request, ..
                    } => match self.engine.claim_http(now, permit) {
                        Ok(Claim::Released(_)) => actions.push(Action::Http(request)),
                        Ok(Claim::WaitUntil(_)) => panic!("delayed fixture pacing is unsupported"),
                        Err(_) => {}
                    },
                    HttpAction::BindGroup { .. } => {
                        panic!("grouped binds are unsupported by the deferred fixture")
                    }
                    HttpAction::Cancel { .. } => {}
                },
                Action::Sign { attempt, work, .. } => {
                    let deferred = self.deferred.as_mut().expect("checked by caller");
                    deferred.parked.push((attempt, work));
                }
                action => actions.push(action),
            }
            for action in self
                .engine
                .drain_actions()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                queue.push_front(action);
            }
        }
        actions
    }

    pub fn collect(&mut self) {
        let actions = if self.deferred.is_some() {
            self.deferred_actions()
        } else {
            safe_cex_engine::test_support::prepared_actions(&mut self.engine, self.now)
        };
        for action in actions {
            match action {
                Action::RetireAddressSetup { .. } => {
                    panic!("address setup is unsupported in the binance test harness")
                }
                Action::ManagedHttp(_) => {
                    panic!("managed HTTP preparation is not configured in this harness yet")
                }
                Action::BoundedHttp { .. } => panic!("Binance uses managed cleanup HTTP"),
                Action::Sign { .. } | Action::SignedOutbound { .. } => {
                    panic!("delegated signing is unsupported in the binance test harness")
                }
                Action::Http(request) => {
                    self.progress_at_request
                        .push((request.id, self.progress.len()));
                    self.requests.push(request);
                }
                Action::WsConnect { headers, .. } if !headers.is_empty() => {
                    panic!("Binance authenticates sockets with listen keys")
                }
                Action::WsConnect { socket, url, .. } => self.sockets.push((socket, url)),
                Action::WsSend { socket, text } => self.sent.push((socket, text)),
                Action::WsClose { socket } => self.closed.push(socket),
                Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => self.timers.retain(|(t, _)| *t != timer),
                Action::Notice(Notice::AccountAuth { .. } | Notice::BackgroundRead { .. }) => {}
                Action::Notice(Notice::OrderNativeId {
                    symbol,
                    order_id,
                    native_id,
                    ..
                }) => self.native_ids.push((symbol, order_id, native_id)),
                Action::Notice(Notice::PlacementNativeId {
                    command,
                    symbol,
                    client_order_id,
                    native_id,
                }) => self
                    .placement_native_ids
                    .push((command, symbol, client_order_id, native_id)),
                Action::Notice(Notice::OrderTriggered {
                    symbol,
                    order_id,
                    by,
                }) => self.triggered.push((symbol, order_id, by)),
                Action::Notice(Notice::CommandProgress { command, receipts }) => {
                    self.progress.push((command, receipts))
                }
                Action::Notice(Notice::CommandError { command, message }) => {
                    self.logs.push(message.clone());
                    self.command_errors.push((command, message));
                    self.command_notices.push((command, "error"));
                }
                Action::Notice(Notice::CommandDone { command, result }) => {
                    self.command_notices.push((command, "done"));
                    self.done.push((command, Ok(result)))
                }
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    self.command_notices.push((command, "failed"));
                    self.done.push((command, Err(error.legacy_text())));
                    self.failures.push((command, error));
                }
                Action::Notice(Notice::StartupFailed { error, .. }) => {
                    assert!(
                        self.expect_startup_failure,
                        "unexpected Binance startup failure: {error}"
                    );
                    self.startup_failures.push(error);
                }
                // The rig's public socket stays silent, so this notice is true here.
                Action::Notice(Notice::Event(event))
                    if event.code == safe_cex_engine::log::code::PUBLIC_FEED_UNAVAILABLE => {}
                Action::Notice(Notice::Event(event)) => {
                    if event.code == safe_cex_engine::log::code::HISTORY_INCOMPLETE {
                        for (key, value) in &event.fields {
                            if *key == "command"
                                && let safe_cex_engine::Value::Num(command) = value
                            {
                                self.command_notices.push((*command as u32, "incomplete"));
                            }
                        }
                    }
                    self.events.push(event.clone());
                    if event.level == safe_cex_engine::Level::Error {
                        self.errors.push(event.message.clone());
                    }
                    self.logs.push(event.message);
                }
                Action::Notice(Notice::Deactivate) => {
                    panic!("unexpected Binance account deactivation")
                }
            }
        }
    }

    pub fn event(&mut self, event: Event<'_>) {
        self.engine.handle(self.now, event);
        self.collect();
    }

    /// The most recent socket whose URL contains `path`.
    pub fn socket(&self, path: &str) -> Option<SocketId> {
        self.sockets
            .iter()
            .rev()
            .find(|(_, url)| url.contains(path))
            .map(|(socket, _)| *socket)
    }

    pub fn url_of(&self, socket: SocketId) -> &str {
        &self.sockets.iter().find(|(s, _)| *s == socket).unwrap().1
    }

    pub fn has_request(&self, path: &str) -> bool {
        self.requests.iter().any(|r| r.url.contains(path))
    }

    /// Nothing is replayed: an unproven write only starts the fence's open-orders reconcile.
    pub fn only_reconcile_reads(&self) -> bool {
        self.requests.iter().all(|r| {
            r.method == safe_cex_engine::Method::Get
                && (r.url.contains("openOrders") || r.url.contains("openAlgoOrders"))
        })
    }
    pub fn take(&mut self, path: &str) -> HttpRequest {
        let index = self
            .requests
            .iter()
            .position(|r| r.url.contains(path))
            .unwrap_or_else(|| panic!("no request for {path}; have {:?}", self.paths()));
        self.requests.remove(index)
    }

    pub fn paths(&self) -> Vec<String> {
        self.requests
            .iter()
            .map(|r| format!("{} {}", r.method.as_str(), r.url))
            .collect()
    }

    pub fn reply(&mut self, request: RequestId, status: u16, headers: &str, body: &str) {
        self.event(Event::HttpResponse {
            request,
            response: Response {
                status,
                headers,
                body,
            },
        });
    }

    pub fn respond(&mut self, path: &str, status: u16, body: &str) {
        self.answered.push((path.to_owned(), body.to_owned()));
        let request = self.take(path).id;
        self.reply(request, status, "", body);
    }

    pub fn answered_count(&self, fragment: &str) -> usize {
        self.answered
            .iter()
            .filter(|(path, _)| path.contains(fragment))
            .count()
    }

    /// A private open re-reads positions and orders; startup answers each with what it
    /// answered before.
    pub fn answer_open_reads(&mut self) {
        for fragment in [
            "ositionRisk",
            "symbolConfig",
            "/openOrders",
            "/openAlgoOrders",
        ] {
            let answer = self
                .answered
                .iter()
                .rev()
                .find(|(path, _)| path.contains(fragment))
                .cloned();
            if let Some((path, body)) = answer
                && self.has_request(&path)
            {
                self.respond(&path, 200, &body);
            }
        }
    }

    /// Makes the order list due as a trader's next order event does, with one that is no
    /// order of the store's.
    pub fn order_read_due(&mut self) {
        let row = r#""i":99,"c":"poke","s":"POKE","S":"BUY","o":"POKE","x":"NEW","X":"NEW","p":"1","q":"1","l":"0","z":"0","L":"0""#;
        if self.socket("ws-api/v3").is_some() {
            let event =
                format!(r#"{{"subscriptionId":0,"event":{{"e":"executionReport",{row}}}}}"#);
            self.message("ws-api/v3", &event);
        } else {
            let mut paths = ["/private/ws", "/pm/ws", "/ws/"].into_iter();
            let path = paths.find(|path| self.socket(path).is_some()).unwrap();
            self.message(
                path,
                &format!(r#"{{"e":"ORDER_TRADE_UPDATE","o":{{{row}}}}}"#),
            );
        }
        self.advance(10_000.0);
    }

    pub fn message(&mut self, path: &str, text: &str) {
        let socket = self.socket(path).unwrap();
        self.event(Event::WsMessage { socket, text });
    }

    pub fn diff(&mut self, first: u64, last: u64, previous: u64, bid: &str) {
        let text = format!(
            r#"{{"e":"depthUpdate","E":1,"T":1,"s":"BTCUSDT","U":{first},"u":{last},"pu":{previous},"b":[["{bid}","1"]],"a":[]}}"#
        );
        self.message("/public/ws", &text);
    }

    pub fn snapshot_requests(&self) -> usize {
        self.requests
            .iter()
            .filter(|r| r.url.contains("/fapi/v1/depth"))
            .count()
    }

    pub fn best_bid(&self) -> Option<f64> {
        self.engine.book("BTCUSDT").and_then(|book| book.best_bid())
    }

    /// Answer the targeted PM algo query, separately from the DELETE acknowledgement.
    pub fn pm_cancel_proof(&mut self, native: u64, client: &str, symbol: &str) {
        let query = self.take("/papi/v1/um/algo/algoOrder");
        assert_eq!(query.method, safe_cex_engine::Method::Get);
        assert!(query.url.contains(&format!("algoId={native}")));
        self.reply(
            query.id,
            200,
            "",
            &serde_json::json!({
                "algoId": native, "clientAlgoId": client, "symbol": symbol,
                "algoStatus": "CANCELED", "actualOrderId": "", "actualPrice": "0", "triggerTime": 0,
            })
            .to_string(),
        );
    }

    /// Move the clock forward, firing every timer that comes due.
    pub fn advance(&mut self, ms: f64) {
        let until = self.now + ms;
        loop {
            self.timers.sort_by(|a, b| a.1.total_cmp(&b.1));
            let Some(&(timer, at)) = self.timers.first() else {
                break;
            };
            if at > until {
                break;
            }
            self.timers.remove(0);
            self.now = self.now.max(at);
            self.event(Event::TimerFired { timer });
        }
        self.now = until;
    }

    /// Answers the status read of an order a cancel found gone (TEAL-1262). `path` and
    /// `named` pick the read; `ids` is the row's `(orderId, clientOrderId)`.
    #[allow(dead_code)]
    pub fn answer_gone(
        &mut self,
        path: &str,
        named: &str,
        symbol: &str,
        ids: (&str, &str),
        status: &str,
    ) {
        let read = self.take(path);
        assert_eq!(read.method, safe_cex_engine::Method::Get, "{}", read.url);
        assert!(read.url.contains(named), "{}", read.url);
        let filled = if status == "FILLED" { "7" } else { "0" };
        let (native, client) = ids;
        let row = format!(
            r#"{{"symbol":"{symbol}","orderId":{native},"clientOrderId":"{client}","origQty":"7","executedQty":"{filled}","status":"{status}","side":"BUY","positionSide":"BOTH","time":1}}"#
        );
        self.reply(read.id, 200, "", &row);
    }
    pub fn result(&self, command: u32) -> Option<&Result<String, String>> {
        self.done
            .iter()
            .find(|(c, _)| *c == command)
            .map(|(_, r)| r)
    }
}

/// A failed-read retry delay lies in the engine's jittered `[0.75, 1.0] * nominal`.
pub fn jittered(actual: f64, nominal: f64) -> bool {
    (0.75 * nominal..=nominal).contains(&actual)
}
