use safe_cex_engine::{Action, Engine, Event, HttpRequest, Response, SocketId, TimerId};
use safe_cex_venue_blofin::{Blofin, Options};
pub const INSTRUMENT: &str = r#"{"code":"0","data":[{"instId":"BTC-USDT","instType":"SWAP","contractType":"linear","baseCurrency":"BTC","quoteCurrency":"USDT","state":"live","contractValue":"0.001","minSize":"0.1","lotSize":"0.1","tickSize":"0.1","maxLimitSize":"1000","maxMarketSize":"500","maxLeverage":"150"}]}"#;
pub const POSITION: &str = r#"{"instId":"BTC-USDT","instType":"SWAP","positionId":"395624","positionSide":"net","marginMode":"cross","positions":"4","averagePrice":"59965.8","markPrice":"60000","maintenanceMargin":"0.72","unrealizedPnl":"0.5","leverage":"20","liquidationPrice":"26914.9"}"#;
#[allow(dead_code)]
pub fn tpsl_placement_ack(request: &HttpRequest, id: impl ToString) -> String {
    assert!(request.url.ends_with("/order-tpsl"));
    let payload: serde_json::Value =
        serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    let client_order_id = payload["clientOrderId"].as_str().unwrap();
    assert!(!client_order_id.is_empty());
    serde_json::json!({
        "code": "0",
        "data": {"tpslId": id.to_string(), "clientOrderId": client_order_id, "code": "0"}
    })
    .to_string()
}

#[allow(dead_code)]
pub fn batch_placement_ack(request: &HttpRequest, reply: &str) -> String {
    assert!(request.url.ends_with("/batch-orders"));
    let sent: Vec<serde_json::Value> =
        serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    let mut reply: serde_json::Value = serde_json::from_str(reply).unwrap();
    let rows = reply["data"].as_array_mut().unwrap();
    assert_eq!(rows.len(), sent.len());
    for (row, order) in rows.iter_mut().zip(sent) {
        assert!(row.get("clientOrderId").is_none());
        row["clientOrderId"] = order["clientOrderId"].clone();
    }
    reply.to_string()
}

pub struct Harness {
    pub e: Engine<Blofin>,
    pub pending: Vec<HttpRequest>,
    /// Every transport request, including ones already answered by the script.
    pub requests: Vec<(safe_cex_engine::Method, String)>,
    pub actions: Vec<Action>,
    /// Structured failures; `actions` holds their legacy `CommandDone` text.
    pub failures: Vec<safe_cex_engine::VenueError>,
    pub private: SocketId,
    pub tick: TimerId,
    /// The latest event time, so `collect` releases managed reads at it.
    pub now: f64,
    /// The construction time `respond` answers at, so managed contexts never
    /// see the clock run backwards behind it.
    pub start: f64,
    /// Leaves the account level and USDC account reads to the test. Otherwise the
    /// account is a normal one whose USDC account is empty.
    pub scripts_usdc: bool,
}
/// The `url` parts of the reads `scripts_usdc` is about.
pub const LEVEL: &str = "account/config";
pub const USDC: &str = "accountType=usdc_contract";
impl Harness {
    pub fn new() -> Self {
        Self::new_at(0.0)
    }
    pub fn new_at(now: f64) -> Self {
        Self::with_instruments_and_broker_at(INSTRUMENT, false, now)
    }
    #[allow(dead_code)] // Used by the trading suite; other suites share this module.
    pub fn with_broker_attribution(broker_attribution: bool) -> Self {
        Self::with_instruments_and_broker_at(INSTRUMENT, broker_attribution, 0.0)
    }
    /// With the account's own BrokerID (TEAL-634).
    #[allow(dead_code)]
    pub fn with_broker_id(broker_attribution: bool, broker_id: &str) -> Self {
        Self::setup(
            INSTRUMENT,
            broker_attribution,
            0.0,
            None,
            false,
            |_| {},
            false,
            Some(broker_id.into()),
        )
    }
    #[allow(dead_code)]
    pub fn with_instruments(instruments: &str) -> Self {
        Self::with_instruments_and_broker_at(instruments, false, 0.0)
    }
    fn with_instruments_and_broker_at(
        instruments: &str,
        broker_attribution: bool,
        now: f64,
    ) -> Self {
        Self::with_entropy(instruments, broker_attribution, now, None)
    }
    #[allow(dead_code)]
    pub fn with_signing_entropy(fill: safe_cex_engine::entropy::Fill) -> Self {
        Self::with_entropy(INSTRUMENT, false, 0.0, Some(fill))
    }
    /// `with_instruments` whose signatures draw from `fill`.
    #[allow(dead_code)]
    pub fn with_instruments_and_signing_entropy(
        instruments: &str,
        fill: safe_cex_engine::entropy::Fill,
    ) -> Self {
        Self::with_entropy(instruments, false, 0.0, Some(fill))
    }
    /// Trusted setup with the venue's refs adjusted, e.g. a missing passphrase ref.
    #[allow(dead_code)]
    pub fn with_identities(adjust: impl FnOnce(&mut safe_cex_engine::signing::Identities)) -> Self {
        Self::build(INSTRUMENT, false, 0.0, None, false, adjust)
    }
    /// A configured Secondary serves signed GETs beside the Primary.
    #[allow(dead_code)]
    pub fn with_secondary() -> Self {
        Self::build(INSTRUMENT, false, 0.0, None, true, |_| {})
    }
    fn with_entropy(
        instruments: &str,
        broker_attribution: bool,
        now: f64,
        fill: Option<safe_cex_engine::entropy::Fill>,
    ) -> Self {
        Self::build(instruments, broker_attribution, now, fill, false, |_| {})
    }
    /// A frame-fed engine (`safe_cex_engine::frame_fed`) after its only startup
    /// request, the public instrument read.
    #[allow(dead_code)]
    pub fn frame_fed() -> Self {
        Self::setup(INSTRUMENT, false, 0.0, None, false, |_| {}, true, None)
    }
    fn build(
        instruments: &str,
        broker_attribution: bool,
        now: f64,
        fill: Option<safe_cex_engine::entropy::Fill>,
        secondary: bool,
        adjust: impl FnOnce(&mut safe_cex_engine::signing::Identities),
    ) -> Self {
        Self::setup(
            instruments,
            broker_attribution,
            now,
            fill,
            secondary,
            adjust,
            false,
            None,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn setup(
        instruments: &str,
        broker_attribution: bool,
        now: f64,
        fill: Option<safe_cex_engine::entropy::Fill>,
        secondary: bool,
        adjust: impl FnOnce(&mut safe_cex_engine::signing::Identities),
        frame_fed: bool,
        broker_id: Option<String>,
    ) -> Self {
        // Trusted setup registers the same opaque refs the venue holds.
        let setup = if secondary {
            r#"{"primary":{"key":"key","secret":"secret","passphrase":"pass"},"secondary":{"key":"read-key","secret":"read-secret","passphrase":"read-pass"}}"#
        } else {
            r#"{"primary":{"key":"key","secret":"secret","passphrase":"pass"}}"#
        };
        let (signer, mut identities) =
            safe_cex_crypto::signer::LocalSigner::from_json(setup.into()).unwrap();
        adjust(&mut identities);
        let mut e = safe_cex_engine::test_support::seeded_engine(Blofin::new(Options {
            broker_attribution,
            broker_id,
            identities: identities.clone(),
            ..Options::default()
        }));
        e.set_signer(Some(std::sync::Arc::new(signer))).unwrap();
        e.set_identities(identities).unwrap();
        if let Some(fill) = fill {
            e.set_signing_entropy(fill).unwrap();
        }
        if frame_fed {
            e.set_frame_fed().unwrap();
        }
        e.start(now);
        let mut h = Self {
            e,
            pending: vec![],
            requests: vec![],
            actions: vec![],
            failures: vec![],
            private: SocketId(0),
            tick: TimerId(0),
            now,
            start: now,
            scripts_usdc: false,
        };
        h.collect_at(now);
        let instrument_request = h.take("instruments");
        h.respond_at(instrument_request, instruments, now);
        if frame_fed {
            return h;
        }
        let tickers = h.take("tickers");
        h.respond_at(tickers,r#"{"code":"0","data":[{"instId":"BTC-USDT","last":"60000","open24h":"59000","bidPrice":"59999","askPrice":"60001","volCurrency24h":"1","vol24h":"60000"}]}"#,now);
        h.private = h
            .actions
            .iter()
            .find_map(|a| match a {
                Action::WsConnect { socket, url, .. } if url.ends_with("/private") => Some(*socket),
                _ => None,
            })
            // Identities decide private startup; without a usable Primary there is none.
            .unwrap_or(SocketId(0));
        h.tick = h
            .actions
            .iter()
            .rev()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms == now + 10_000.0 => Some(*timer),
                _ => None,
            })
            // The account tick exists only with private startup.
            .unwrap_or(TimerId(0));
        h
    }
    /// Handle an event at `now`; a later `collect` releases at that time.
    #[allow(dead_code)]
    pub fn handle(&mut self, now: f64, event: Event<'_>) {
        self.now = now;
        self.e.handle(now, event);
    }
    pub fn collect(&mut self) {
        let now = self.now;
        self.collect_at(now);
    }
    pub fn collect_at(&mut self, now: f64) {
        self.now = now;
        let actions = safe_cex_engine::test_support::prepared_actions(&mut self.e, now);
        self.collect_actions(actions);
        while !self.scripts_usdc
            && let Some(i) = self
                .pending
                .iter()
                .position(|r| r.url.contains(LEVEL) || r.url.contains(USDC))
        {
            let request = self.pending.remove(i);
            let body = if request.url.contains(LEVEL) {
                r#"{"code":"0","data":{"accountLevel":"0"}}"#
            } else {
                r#"{"code":"0","data":[]}"#
            };
            self.respond_at(request, body, now);
        }
    }
    /// Records actions a caller already released (e.g. with routing intents).
    pub fn collect_actions(&mut self, actions: Vec<Action>) {
        let mut receipts = Vec::new();
        for a in actions {
            if let Action::Http(r) = a {
                let payload = r
                    .body
                    .as_deref()
                    .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok());
                let rows: Vec<_> = payload
                    .as_ref()
                    .map(|value| {
                        value
                            .as_array()
                            .map_or_else(|| vec![value], |rows| rows.iter().collect())
                    })
                    .unwrap_or_default();
                let expected: Vec<_> = rows
                    .into_iter()
                    .filter_map(|row| {
                        Some(safe_cex_engine::OrderIdentityReceipt {
                            symbol: self
                                .e
                                .store()
                                .market_by_id(row["instId"].as_str()?)?
                                .symbol
                                .clone(),
                            kind: safe_cex_engine::OrderIdentityKind::ClientOrderId,
                            identity: row["clientOrderId"].as_str()?.into(),
                        })
                    })
                    .collect();
                assert_eq!(
                    std::mem::take(&mut receipts),
                    expected,
                    "receipt must precede the exact outgoing native identities: {}",
                    r.url
                );
                self.requests.push((r.method, r.url.clone()));
                self.pending.push(r);
            } else {
                if let Action::Notice(safe_cex_engine::Notice::CommandProgress {
                    receipts: actual,
                    ..
                }) = &a
                {
                    receipts.extend(actual.clone());
                }
                let a = match a {
                    Action::Notice(safe_cex_engine::Notice::CommandFailed { command, error }) => {
                        self.failures.push(error.clone());
                        Action::Notice(safe_cex_engine::Notice::CommandFailed {
                            command,
                            error: error.clone(),
                        })
                    }
                    a => a,
                };
                self.actions.push(a);
            }
        }
    }
    /// Answers the reads a cancel or an attached leg's edit starts with (`filled_part_stop.rs`):
    /// these suites' entries have nothing filled there. Each answer goes through `reply`.
    pub fn cover_reads_with(&mut self, mut reply: impl FnMut(&mut Self, HttpRequest, &str)) {
        let listed = |r: &HttpRequest| r.url.contains("orders-pending?instId=");
        let Some(index) = self.pending.iter().position(listed) else {
            return;
        };
        let read = self.pending.remove(index);
        reply(self, read, r#"{"code":"0","data":[]}"#);
        let gone = |r: &HttpRequest| r.url.contains("order-detail?");
        while let Some(index) = self.pending.iter().position(gone) {
            let read = self.pending.remove(index);
            let id = read.url.rsplit('=').next().unwrap();
            let row = format!(
                r#"{{"code":"0","data":{{"instId":"BTC-USDT","orderId":"{id}","orderCategory":"normal","orderType":"limit","side":"buy","size":"10","filledSize":"0","price":"60000","state":"live"}}}}"#
            );
            reply(self, read, &row);
        }
    }
    pub fn cover_reads(&mut self) {
        self.cover_reads_with(|h, read, body| h.respond(read, body));
    }
    pub fn take(&mut self, path: &str) -> HttpRequest {
        if path == "cancel-batch-orders" {
            self.cover_reads();
        }
        let i = self
            .pending
            .iter()
            .position(|r| r.url.contains(path))
            .unwrap_or_else(|| panic!("missing {path}; pending {:?}", self.pending));
        self.pending.remove(i)
    }
    pub fn reply(&mut self, path: &str, body: &str) {
        let r = self.take(path);
        self.respond(r, body);
    }
    #[allow(dead_code)]
    pub fn reply_batch(&mut self, body: &str) {
        let request = self.take("batch-orders");
        self.respond_batch(request, body);
    }
    #[allow(dead_code)]
    pub fn respond_batch(&mut self, request: HttpRequest, body: &str) {
        let reply = batch_placement_ack(&request, body);
        self.respond(request, &reply);
    }
    pub fn respond(&mut self, r: HttpRequest, body: &str) {
        let now = self.now.max(self.start);
        self.respond_at(r, body, now);
    }
    #[allow(dead_code)]
    pub fn accept_tpsl(&mut self, request: HttpRequest, id: impl ToString) {
        let ack = tpsl_placement_ack(&request, id);
        self.respond(request, &ack);
    }
    pub fn respond_at(&mut self, r: HttpRequest, body: &str, now: f64) {
        self.respond_status_at(r, 200, body, now);
    }
    #[allow(dead_code)]
    pub fn respond_status(&mut self, r: HttpRequest, status: u16, body: &str) {
        let now = self.now.max(self.start);
        self.respond_status_at(r, status, body, now);
    }
    fn respond_status_at(&mut self, r: HttpRequest, status: u16, body: &str, now: f64) {
        self.e.handle(
            now,
            Event::HttpResponse {
                request: r.id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        self.collect_at(now);
    }
    /// Explicit lifecycle setup for fixtures that exercise private stream rows.
    #[allow(dead_code)]
    pub fn open_private(&mut self) {
        let now = self.now;
        self.handle(
            now,
            Event::WsOpened {
                socket: self.private,
            },
        );
        self.collect();
        self.handle(
            now,
            Event::WsMessage {
                socket: self.private,
                text: r#"{"event":"login","code":"0"}"#,
            },
        );
        self.collect();
    }
    /// Reconnect through the exact emitted backoff; the caller supplies its ACK.
    #[allow(dead_code)]
    pub fn reconnect_private(&mut self) {
        let begin = self.actions.len();
        self.handle(
            self.now,
            Event::WsClosed {
                socket: self.private,
                code: 1006,
            },
        );
        self.collect();
        let (timer, at) = self.actions[begin..]
            .iter()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms }
                    if *at_ms > self.now && *at_ms <= self.now + 1000. =>
                {
                    Some((*timer, *at_ms))
                }
                _ => None,
            })
            .expect("actual private backoff");
        let begin = self.actions.len();
        self.handle(at, Event::TimerFired { timer });
        self.collect();
        self.private = self.actions[begin..]
            .iter()
            .find_map(|a| match a {
                Action::WsConnect { socket, url, .. } if url.ends_with("/private") => Some(*socket),
                _ => None,
            })
            .expect("actual replacement private connection");
        self.handle(
            at,
            Event::WsOpened {
                socket: self.private,
            },
        );
        self.collect();
    }
    pub fn modes(&mut self) {
        self.reply(
            "margin-mode",
            r#"{"code":"0","data":{"marginMode":"cross"}}"#,
        );
        self.reply(
            "position-mode",
            r#"{"code":"0","data":{"positionMode":"net_mode"}}"#,
        );
    }
    pub fn seed(&mut self) {
        self.modes();
        self.reply(
            "account/positions",
            &format!("{{\"code\":\"0\",\"data\":[{POSITION}]}}"),
        );
        self.reply(
            "balances",
            r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#,
        );
        for path in [
            "orders-pending",
            "orders-tpsl-pending",
            "orders-algo-pending",
        ] {
            self.reply(path, r#"{"code":"0","data":[]}"#);
        }
    }
    #[allow(dead_code)]
    pub fn ws(&mut self, text: &str) {
        self.now = self.now.max(1.0);
        self.e.handle(
            self.now,
            Event::WsMessage {
                socket: self.private,
                text,
            },
        );
        self.collect();
    }
}
