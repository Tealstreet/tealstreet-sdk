// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
//! Exercise the trading state machine independently of polling and sockets.
#[allow(dead_code)]
#[path = "../src/paths.rs"]
mod paths;
#[allow(dead_code)]
#[path = "../src/sign.rs"]
mod sign;
#[allow(dead_code)]
#[path = "../src/trading.rs"]
mod trading;
#[allow(dead_code)]
#[path = "../src/wire.rs"]
mod wire;

use safe_cex_engine::book::Book;
use safe_cex_engine::model::*;
use safe_cex_engine::{
    Action, Command, Cx, Engine, Event, HttpRequest, Notice, Response, SocketId, TimerId, Venue,
};
use sign::Credentials;
use trading::Trading;

const ENGINE_UNKNOWN_TEXT: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";

#[expect(
    clippy::large_enum_variant,
    reason = "Match the production Trade layout; unrelated native read variants are omitted"
)]
pub enum Pending {
    Trade(trading::Request),
    ProtectiveReference(Box<trading::ReferenceRead>),
    PriceBand(Box<trading::BandRead>),
    PositionMode(Box<trading::ModeRead>),
}
impl Pending {
    fn into_trade(self) -> Option<trading::Request> {
        match self {
            Self::Trade(request) => Some(request),
            _ => None,
        }
    }
}
struct TestVenue {
    trading: Trading,
    initial: Option<(Order, String, String)>,
    credentials: Credentials,
    acknowledgements: Vec<(bool, bool)>,
    admitted_entries: usize,
    original: Option<trading::protection::Original>,
    reconciles: usize,
    band: Option<trading::PriceBand>,
}
impl Venue for TestVenue {
    type Pending = Pending;
    fn unknown_outcome_telemetry() -> Option<safe_cex_engine::UnknownOutcomeTelemetry> {
        Some(trading::engine_unknown_telemetry)
    }
    // As `Bingx`: the bracket links outlive an engine restart (TEAL-501).
    fn export_restart_state(&mut self, store: &safe_cex_engine::Store) -> Option<Vec<u8>> {
        self.trading.export_restart_links(store)
    }
    fn restore_restart_state(
        &mut self,
        _store: &safe_cex_engine::Store,
        state: &[u8],
    ) -> Result<(), safe_cex_engine::restart_state::Refusal> {
        self.trading.restore_restart_links(state)
    }
    fn order_limit(&self) -> Option<safe_cex_engine::OrderLimit> {
        safe_cex_venue_bingx::Bingx::new(Default::default()).order_limit()
    }
    fn restart_link_count(&self) -> Option<u32> {
        Some(self.trading.restart_link_count())
    }
    fn restart_links_dropped(&self) -> Option<u32> {
        Some(self.trading.restart_links_dropped())
    }
    // As `Bingx`: a cancel of several orders is split.
    fn splits_cancels() -> bool {
        true
    }
    fn cancel_group(&self, _: &Order) -> safe_cex_engine::cancel_split::CancelGroup {
        trading::shared_cancel()
    }
    fn cancel_family(&self, order: &Order) -> Option<String> {
        self.trading.bracket_stem(order)
    }
    // As `Bingx`: its native trigger kind decides and it checks the trigger itself.
    fn judges_protective_amend(
        &self,
        _store: &safe_cex_engine::store::Store,
        _order: &Order,
    ) -> bool {
        true
    }
    // The venue's own status read is covered in `managed_trading_plan.rs`.
    fn read_gone_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: safe_cex_engine::gone_order::GoneRead,
    ) {
        cx.gone_order_read(
            read.token,
            Some(safe_cex_engine::gone_order::OrderEnd::Cancelled),
        );
    }
    fn http_release_veto(
        &self,
        store: &safe_cex_engine::Store,
        pending: &Pending,
        release: &safe_cex_engine::request_context::HttpRelease,
    ) -> Result<(), safe_cex_engine::VenueError> {
        match pending {
            Pending::Trade(request) if request.places_order() && take_one(&RELEASE_VETOES) => {
                Err(safe_cex_engine::VenueError::new("vetoed at release")
                    .outcome(safe_cex_engine::Outcome::NotSent))
            }
            Pending::Trade(request) => self.trading.protective_release(store, request, release),
            _ => Ok(()),
        }
    }
    fn start(&mut self, cx: &mut Cx<'_, Pending>) {
        self.trading.set_mode_known(true);
        self.trading.set_min_order_value("BTC-USDT", 2.0);
        cx.store.set_markets(vec![market()]);
        cx.store.set_tickers(vec![Ticker {
            id: "BTC-USDT".into(),
            symbol: "BTCUSDT".into(),
            last: 100.0,
            mark: 100.0,
            ..Ticker::default()
        }]);
        for source in [
            StopTriggerType::LastPrice,
            StopTriggerType::MarkPrice,
            StopTriggerType::IndexPrice,
        ] {
            self.trading
                .observe_reference("BTCUSDT", source, 100.0, cx.now);
        }
        if let Some(band) = self.band.take() {
            self.trading.observe_price_band("BTC-USDT", band, cx.now);
        }
        if let Some((order, raw, status)) = self.initial.take() {
            self.trading
                .observe_order(&order, &raw, "BOTH", Some(false), &status);
            self.trading
                .observe_original(&order.id, self.original.take());
            cx.store.set_orders(vec![order]);
        }
    }
    fn reconcile_uncertain(&mut self, _: &mut Cx<'_, Pending>, _: Option<&[String]>) {
        self.reconciles += 1;
    }
    fn on_open(&mut self, _: &mut Cx<'_, Pending>, _: SocketId) {}
    fn on_message(&mut self, cx: &mut Cx<'_, Pending>, _: SocketId, text: &str) {
        if let Some(state) = text.strip_prefix("venue-state:") {
            let state: Vec<u8> = serde_json::from_str(state).unwrap();
            assert!(self.trading.apply_venue_state(&state, cx.store));
            return;
        }
        if text == "linked:" {
            self.trading.observe_protection_evidence(order().id, true);
            return;
        }
        // As `Bingx::on_frame_ingested`, with a complete order read sent then.
        if let Some(sent) = text.strip_prefix("orders-read:") {
            let sent = sent.parse().unwrap();
            self.trading.observe_restart_links(cx.store, Some(sent));
            return;
        }
        let quotes: Vec<Option<f64>> = serde_json::from_str(text).unwrap();
        let sources = [
            StopTriggerType::LastPrice,
            StopTriggerType::MarkPrice,
            StopTriggerType::IndexPrice,
        ];
        for (source, value) in sources.into_iter().zip(quotes) {
            if let Some(value) = value {
                self.trading
                    .observe_reference("BTCUSDT", source, value, cx.now);
                cx.store.update_ticker("BTCUSDT", |t| match source {
                    StopTriggerType::LastPrice => t.last = value,
                    StopTriggerType::MarkPrice => t.mark = value,
                    StopTriggerType::IndexPrice => t.index = value,
                });
            }
        }
    }
    fn on_close(&mut self, _: &mut Cx<'_, Pending>, _: SocketId, _: u16) {}
    fn on_item(&mut self, cx: &mut Cx<'_, Pending>, pending: &mut Pending, item: &str) {
        if let Pending::ProtectiveReference(read) = pending {
            read.item(cx, item);
        }
    }
    fn on_response(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, response: Response<'_>) {
        let request = match pending {
            Pending::Trade(request) => request,
            Pending::ProtectiveReference(read) => {
                let accepted = serde_json::from_str::<serde_json::Value>(response.body)
                    .ok()
                    .filter(|v| v["code"] == 0 && response.status == 200)
                    .map(|_| ())
                    .ok_or_else(|| "refused public reference".to_string());
                self.trading
                    .reference_response(cx, Some(&self.credentials), *read, accepted);
                return;
            }
            Pending::PriceBand(read) => {
                self.trading
                    .band_response(cx, Some(&self.credentials), *read, response);
                return;
            }
            Pending::PositionMode(read) => {
                self.trading
                    .mode_response(cx, Some(&self.credentials), *read, response);
                return;
            }
        };
        let _ = (request.places_order(), request.changes_settings());
        self.acknowledgements.push((
            request.accepts_placement(response),
            request.reconciles_orders(),
        ));
        self.trading.on_response(
            cx,
            Some(&self.credentials),
            request,
            response,
            // This harness has no REST row decoder; tests/account.rs proves rows.
            |_, _, _| trading::RowProtection::Unclear,
            |_, _| {},
        );
    }
    fn unproven_http_evidence(
        &self,
        pending: &Pending,
        response: Response<'_>,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        let Pending::Trade(request) = pending else {
            return;
        };
        self.trading
            .unproven_evidence(request, response.body, evidence);
    }
    fn capture_http_reconciliation(
        &self,
        pending: &Pending,
    ) -> Result<
        safe_cex_engine::request_context::ReconciliationData,
        safe_cex_engine::request_context::Error,
    > {
        match pending {
            Pending::Trade(request) => request.reconciliation(),
            _ => Err(safe_cex_engine::request_context::Error::Invalid),
        }
    }
    fn on_http_owner_retired_preflight(
        &mut self,
        owner: &safe_cex_engine::request_context::HttpOwnerRetirement,
    ) -> Option<safe_cex_engine::request_context::Preflight> {
        self.trading.retired(owner)
    }
    fn on_http_preflight_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        preflight: &safe_cex_engine::request_context::Preflight,
    ) {
        self.trading
            .mode_waiter_ready(cx, Some(&self.credentials), preflight);
    }
    fn independent_write_plans() -> bool {
        true
    }
    fn independent_write_expired(
        &mut self,
        _cx: &Cx<'_, Pending>,
        owner: safe_cex_engine::request_context::Owner,
        error: safe_cex_engine::VenueError,
    ) -> safe_cex_engine::VenueError {
        self.trading.independent_cleanup_expired(owner, error)
    }

    fn on_http_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        error: safe_cex_engine::VenueError,
    ) {
        match pending {
            Pending::Trade(request) => {
                self.trading
                    .on_sign_failed(cx, Some(&self.credentials), request, error)
            }
            Pending::ProtectiveReference(read) => read.reject(cx, &error.message),
            Pending::PriceBand(read) => read.reject(cx, &error.message),
            Pending::PositionMode(read) => self.trading.mode_failed(cx, &read, &error.message),
        }
    }
    fn on_request_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        match pending {
            Pending::Trade(request) => {
                self.trading
                    .on_failed(cx, Some(&self.credentials), request, error)
            }
            Pending::ProtectiveReference(read) => read.reject(cx, error),
            Pending::PriceBand(read) => read.reject(cx, error),
            Pending::PositionMode(read) => self.trading.mode_failed(cx, &read, error),
        }
    }
    fn on_sign_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        error: safe_cex_engine::VenueError,
    ) {
        match pending {
            Pending::Trade(request) => {
                self.trading
                    .on_sign_failed(cx, Some(&self.credentials), request, error)
            }
            Pending::ProtectiveReference(read) => read.reject(cx, &error.message),
            Pending::PriceBand(read) => read.reject(cx, &error.message),
            Pending::PositionMode(read) => self.trading.mode_failed(cx, &read, &error.message),
        }
    }
    fn on_timer(&mut self, _: &mut Cx<'_, Pending>, _: TimerId) {}
    fn on_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        if matches!(command, Command::FetchLeverage { .. }) {
            use safe_cex_engine::request_context::{Operation, Policy, RetryPolicy, Scope};
            for _ in 0..256 {
                cx.http_context(
                    Scope::Background,
                    Policy {
                        operation: Operation::Read,
                        credential: None,
                        timeout_ms: 20_000,
                        pacing: None,
                        retry: RetryPolicy::Never,
                    },
                )
                .unwrap();
            }
            return;
        }
        // As `Bingx`: the account keeps what a command proved about the mode.
        if let Some(known) = self.trading.take_mode_change() {
            self.trading.set_mode_known(known);
        }
        let entries = &mut self.admitted_entries;
        self.trading
            .command(cx, Some(&self.credentials), command, |_| *entries += 1);
    }
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}
#[path = "trading/after_failure.rs"]
mod after_failure;
#[path = "trading/allocation.rs"]
mod allocation;
#[path = "trading/cancel_several.rs"]
mod cancel_several;
#[path = "trading/entry_cancel_cascade.rs"]
mod entry_cancel_cascade;
#[path = "trading/price_band.rs"]
mod price_band;
#[path = "trading/shape.rs"]
mod shape;
#[path = "trading/unsent_replacement.rs"]
mod unsent_replacement;

thread_local! {
    /// How many of the next placements fail to sign, or are vetoed at release.
    static SIGNING_FAILURES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RELEASE_VETOES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
fn take_one(left: &'static std::thread::LocalKey<std::cell::Cell<usize>>) -> bool {
    let now = left.get();
    left.set(now.saturating_sub(1));
    now > 0
}
/// The local signer, failing as often as `SIGNING_FAILURES` says.
struct TestSigner(safe_cex_crypto::signer::LocalSigner);
impl safe_cex_engine::signing::Signer for TestSigner {
    fn sign(
        &self,
        request: safe_cex_engine::signing::SignRequest,
    ) -> safe_cex_engine::signing::SignFuture {
        self.0.sign(request)
    }
    fn immediate(&self) -> bool {
        self.0.immediate()
    }
    fn sign_ready(
        &self,
        request: &safe_cex_engine::signing::SignRequest,
    ) -> Option<Result<safe_cex_engine::signing::SignResult, safe_cex_engine::signing::SignError>>
    {
        if take_one(&SIGNING_FAILURES) {
            return Some(Err(safe_cex_engine::signing::SignError::Refused));
        }
        self.0.sign_ready(request)
    }
    fn can_sign(
        &self,
        key: &safe_cex_engine::signing::KeyRef,
        algorithm: safe_cex_engine::signing::Algorithm,
    ) -> safe_cex_engine::signing::Capability {
        self.0.can_sign(key, algorithm)
    }
}

struct Harness {
    engine: Engine<TestVenue>,
    requests: Vec<HttpRequest>,
    done: Vec<Result<String, String>>,
    failures: Vec<safe_cex_engine::VenueError>,
    receipted: std::collections::HashSet<String>,
    timers: Vec<(safe_cex_engine::TimerId, f64)>,
    sent: Vec<(safe_cex_engine::Method, String, Option<String>)>,
    now: f64,
}
impl Harness {
    fn new(initial: Option<(Order, &str)>) -> Self {
        Self::with_status(initial, "NEW")
    }
    fn with_status(initial: Option<(Order, &str)>, status: &str) -> Self {
        Self::with_original(initial, status, None)
    }
    fn with_original(
        initial: Option<(Order, &str)>,
        status: &str,
        original: Option<trading::protection::Original>,
    ) -> Self {
        Self::with_band(initial, status, original, Some(btc_band()))
    }
    fn with_band(
        initial: Option<(Order, &str)>,
        status: &str,
        original: Option<trading::protection::Original>,
        band: Option<trading::PriceBand>,
    ) -> Self {
        Self::with_trading(initial, status, original, band, Trading::default())
    }
    fn with_trading(
        initial: Option<(Order, &str)>,
        status: &str,
        original: Option<trading::protection::Original>,
        band: Option<trading::PriceBand>,
        trading: Trading,
    ) -> Self {
        let (local, identities) =
            safe_cex_crypto::signer::LocalSigner::from_setup(safe_cex_crypto::signer::LocalSetup {
                primary: Some(safe_cex_crypto::signer::LocalIdentity {
                    key: safe_cex_crypto::signer::Secret::new("key".into()),
                    secret: safe_cex_crypto::signer::Secret::new("secret".into()),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let mut engine = safe_cex_engine::test_support::seeded_engine(TestVenue {
            trading,
            initial: initial.map(|(o, k)| (o, k.into(), status.into())),
            acknowledgements: Vec::new(),
            admitted_entries: 0,
            original,
            reconciles: 0,
            band,
            credentials: Credentials {
                read: None,
                primary: identities.primary.unwrap(),
            },
        });
        engine
            .set_signer(Some(std::sync::Arc::new(TestSigner(local))))
            .unwrap();
        engine.start(1_000.0);
        let mut h = Self {
            engine,
            requests: Vec::new(),
            done: Vec::new(),
            failures: Vec::new(),
            receipted: Default::default(),
            timers: Vec::new(),
            sent: Vec::new(),
            now: 1_000.,
        };
        h.collect();
        h
    }
    fn collect(&mut self) {
        let mut receipts = Vec::new();
        for action in safe_cex_engine::test_support::prepared_actions(&mut self.engine, self.now) {
            match action {
                Action::Notice(Notice::CommandProgress {
                    receipts: actual, ..
                }) => receipts.extend(actual),
                Action::Http(r) => {
                    let body = r
                        .body
                        .as_deref()
                        .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok());
                    let expected: Vec<_> = body
                        .as_ref()
                        .and_then(|body| body["clientOrderId"].as_str())
                        .map(|id| OrderIdentityReceipt {
                            symbol: body.as_ref().unwrap()["symbol"]
                                .as_str()
                                .unwrap()
                                .replace('-', ""),
                            kind: OrderIdentityKind::ClientOrderId,
                            identity: id.into(),
                        })
                        .into_iter()
                        .collect();
                    // A signature resend repeats an identity already receipted.
                    let resent = receipts.is_empty()
                        && expected
                            .iter()
                            .all(|r| self.receipted.contains(&r.identity));
                    self.receipted
                        .extend(expected.iter().map(|r| r.identity.clone()));
                    assert!(
                        resent || receipts == expected,
                        "receipt must precede the exact outgoing native identity: {}",
                        r.url
                    );
                    receipts.clear();
                    self.sent.push((r.method, r.url.clone(), r.body.clone()));
                    self.requests.push(r);
                }
                Action::Notice(Notice::CommandDone { result, .. }) => self.done.push(Ok(result)),
                Action::Notice(Notice::CommandFailed { error, .. }) => {
                    self.failures.push(error.clone());
                    self.done.push(Err(error.legacy_text()))
                }
                Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => self.timers.retain(|(id, _)| *id != timer),
                _ => {}
            }
        }
    }
    fn command(&mut self, command: Command) {
        self.engine.handle(self.now, Event::Command(command));
        self.collect();
    }
    fn quote(&mut self, last: Option<f64>, mark: Option<f64>) {
        self.quote_all(last, mark, None);
    }
    fn quote_all(&mut self, last: Option<f64>, mark: Option<f64>, index: Option<f64>) {
        self.engine.handle(
            self.now,
            Event::WsMessage {
                socket: SocketId(1),
                text: &serde_json::to_string(&[last, mark, index]).unwrap(),
            },
        );
    }
    fn reply(&mut self, body: &str) {
        self.reply_status(200, body);
    }
    fn reply_status(&mut self, status: u16, body: &str) {
        let id = self.requests.remove(0).id;
        self.now += 1.;
        self.engine.handle(
            self.now,
            Event::HttpResponse {
                request: id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        self.collect();
    }
    fn failed(&mut self) {
        let id = self.requests.remove(0).id;
        self.now += 1.;
        self.engine.handle(
            self.now,
            Event::HttpFailed {
                request: id,
                error: "connection lost",
            },
        );
        self.collect();
    }
    /// Leaves the first request unanswered until the engine's own bound ends it.
    fn timed_out(&mut self) {
        self.requests.remove(0);
        while self.requests.is_empty() && self.done.is_empty() {
            let due = |(at, _): &(usize, _)| self.timers[*at].1;
            let next = (self.timers.iter().enumerate()).min_by(|a, b| due(a).total_cmp(&due(b)));
            let at = next.expect("a bound").0;
            let (timer, at_ms) = self.timers.remove(at);
            self.now = self.now.max(at_ms);
            self.engine.handle(self.now, Event::TimerFired { timer });
            self.collect();
        }
    }
    fn place(&mut self, orders: Vec<PlaceOrderOpts>) {
        self.command(Command::PlaceOrders { command: 1, orders });
    }
    fn body(&self) -> &str {
        self.requests[0].body.as_deref().unwrap()
    }
}
/// BTC-USDT's tradingRules ratios as BingX returned them on 2026-11-30.
fn btc_band() -> trading::PriceBand {
    trading::PriceBand {
        buy_min: 0.2,
        buy_max: 1.1,
        sell_min: 0.9,
        sell_max: 5.0,
    }
}
fn market() -> Market {
    Market {
        id: "BTC-USDT".into(),
        symbol: "BTCUSDT".into(),
        pretty_symbol: None,
        base: "BTC".into(),
        quote: "USDT".into(),
        active: true,
        precision: Precision {
            amount: 0.001,
            price: 0.1,
        },
        limits: Limits {
            amount: MinMax {
                min: 0.001,
                max: 10.0,
            },
            leverage: MinMax {
                min: 1.0,
                max: 100.0,
            },
            price: None,
        },
        contract_size: None,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: Some(true),
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }
}
fn opts() -> PlaceOrderOpts {
    serde_json::from_str(
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":95}"#,
    )
    .unwrap()
}
fn order() -> Order {
    Order {
        id: "9223372036854775806".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 95.0,
        amount: 1.0,
        filled: 0.0,
        remaining: 1.0,
        reduce_only: false,
        close: Some(false),
        client_order_id: Some("original".into()),
        time_in_force: Some(TimeInForce::GoodTillCancel),
        last_update: 1_000.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}
fn position() -> Position {
    Position {
        id: "BTCUSDT:long".into(),
        symbol: "BTCUSDT".into(),
        side: PositionSide::Long,
        entry_price: 100.0,
        notional: 200.0,
        leverage: 10.0,
        margin_type: Some(MarginType::Cross),
        position_mode: Some(PositionMode::Oneway),
        unrealized_pnl: 0.0,
        realized_pnl: None,
        contracts: 2.0,
        liquidation_price: 0.0,
        margin_size: None,
        last_update: None,
    }
}

#[test]
fn bybit_execution_controls_reject_entire_batch_before_writes() {
    for bbo in [true, false] {
        let mut h = Harness::new(None);
        let mut second = opts();
        if bbo {
            second.bybit_bbo = Some(BybitBbo {
                side_type: "Queue".into(),
                level: 1.0,
            });
        } else {
            second.bybit_slippage_tolerance_ticks = Some(2.0);
        }
        h.place(vec![opts(), second]);
        assert!(h.requests.is_empty());
        assert!(h.done[0].as_ref().unwrap_err().contains("Bybit"));
    }
}

#[test]
fn every_order_is_preflighted_before_the_first_write() {
    for invalid in [
        PlaceOrderOpts {
            client_order_id: Some("UPPER".into()),
            ..opts()
        },
        PlaceOrderOpts {
            client_order_id: Some("bracket".into()),
            stop_loss: Some(90.0),
            ..opts()
        },
        PlaceOrderOpts {
            amount: f64::NAN,
            ..opts()
        },
        PlaceOrderOpts {
            client_order_id: Some("oversized".into()),
            amount: 11.0,
            ..opts()
        },
    ] {
        let mut h = Harness::new(None);
        h.place(vec![opts(), invalid]);
        assert!(h.requests.is_empty());
        assert!(h.done[0].is_err());
    }
    let mut h = Harness::new(None);
    let o = PlaceOrderOpts {
        client_order_id: Some("same".into()),
        ..opts()
    };
    h.place(vec![o.clone(), o]);
    assert!(h.requests.is_empty());
    assert!(h.done[0].is_err());
}
#[test]
fn caller_id_is_exact_and_large_ack_id_is_lossless() {
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        client_order_id: Some("caller-ä_001".into()),
        ..opts()
    }]);
    assert!(h.body().contains("\"clientOrderId\":\"caller-ä_001\""));
    h.reply(r#"{"code":0,"data":{"order":{"orderId":9223372036854775806,"orderID":"9223372036854775806"}}}"#);
    assert_eq!(h.done[0].as_ref().unwrap(), "[\"9223372036854775806\"]");
}
#[test]
fn placements_are_sequential_and_an_ambiguous_write_is_never_retried() {
    let mut h = Harness::new(None);
    h.place(vec![opts(), opts()]);
    assert_eq!(h.requests.len(), 1);
    h.reply(r#"{"code":0,"data":{"orderId":1}}"#);
    assert_eq!(h.requests.len(), 1);
    h.failed();
    assert!(h.requests.is_empty());
    assert!(h.done[0].is_err());
}
#[test]
// TEAL-179 changed this pin: legs used to carry no client ID; a single-lot bracket's
// legs now carry its link stem (`entry_cancel_cascade.rs` pins the link itself).
fn brackets_carry_their_link_and_use_opposite_side() {
    let mut h = Harness::new(None);
    h.engine.store_mut().set_hedged(true);
    h.place(vec![PlaceOrderOpts {
        stop_loss: Some(90.0),
        take_profit: Some(110.0),
        ..opts()
    }]);
    assert!(h.body().contains("\"positionSide\":\"LONG\""));
    h.reply(r#"{"code":0,"data":{"orderId":1}}"#);
    for id in [2, 3] {
        assert!(h.body().contains("\"type\":\"TRIGGER_MARKET\""));
        assert!(h.body().contains("\"side\":\"SELL\""));
        assert!(h.body().contains("\"positionSide\":\"LONG\""));
        assert!(h.body().contains("\"clientOrderId\":\"tslk"));
        assert!(!h.body().contains("reduceOnly"));
        h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{id}}}}}"#));
    }
    assert_eq!(h.done[0].as_ref().unwrap(), "[\"1\",\"2\",\"3\"]");
}
#[test]
fn close_market_order_reduces_the_held_position_in_either_mode() {
    // `close` only reduces (engine `order_minimum::closing`); a hedged close sent
    // as LONG opens a second position and BingX answers 101204 for its margin.
    for (hedged, side, native) in [
        (true, OrderSide::Sell, "LONG"),
        (true, OrderSide::Buy, "SHORT"),
        (false, OrderSide::Sell, "BOTH"),
    ] {
        let mut h = Harness::new(None);
        h.engine.store_mut().set_hedged(hedged);
        let mut held = position();
        held.side = if side == OrderSide::Sell {
            PositionSide::Long
        } else {
            PositionSide::Short
        };
        h.engine.store_mut().set_positions(vec![held]);
        h.place(vec![PlaceOrderOpts {
            kind: OrderType::Market,
            side,
            amount: 2.0,
            price: None,
            close: Some(true),
            ..opts()
        }]);
        let body: serde_json::Value = serde_json::from_str(h.body()).expect("payload");
        assert_eq!(body["type"], "MARKET", "{hedged}");
        assert_eq!(body["positionSide"], native, "{hedged} {side:?}");
        assert_eq!(body["quantity"], 2.0);
        assert!(body.get("closePosition").is_none());
        if hedged {
            assert!(body.get("reduceOnly").is_none(), "{body}");
        } else {
            assert_eq!(body["reduceOnly"], true, "{body}");
        }
    }
}
#[test]
fn full_position_stop_has_reconciled_quantity_and_close_flag_without_reduce_only() {
    let mut h = Harness::new(None);
    h.engine.store_mut().set_positions(vec![position()]);
    h.place(vec![PlaceOrderOpts {
        kind: OrderType::StopLoss,
        side: OrderSide::Sell,
        amount: 0.0,
        price: Some(90.0),
        close: Some(true),
        ..opts()
    }]);
    assert!(h.body().contains("\"closePosition\":\"true\""));
    assert!(h.body().contains("\"type\":\"STOP_MARKET\""));
    assert!(h.body().contains("\"quantity\":2"));
    assert!(!h.body().contains("reduceOnly"));
}
#[test]
fn trailing_uses_position_size_and_fractional_callback() {
    let mut h = Harness::new(None);
    h.engine.store_mut().set_positions(vec![position()]);
    h.place(vec![PlaceOrderOpts {
        kind: OrderType::TrailingStopLoss,
        side: OrderSide::Sell,
        price: Some(95.0),
        ..opts()
    }]);
    assert!(h.body().contains("\"symbol\":\"BTC-USDT\""));
    assert!(h.body().contains("\"priceRate\":0.05"));
    assert!(h.body().contains("\"quantity\":2"));
    assert!(!h.body().contains("clientOrderId"));
}
#[test]
fn quantity_amend_keeps_id_and_requires_matching_acknowledgement() {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: None,
        amount: Some(2.0),
    });
    assert!(h.requests[0].url.ends_with("/trade/amend"));
    h.reply(
        r#"{"code":0,"data":{"orderId":"9223372036854775806","symbol":"BTC-USDT","quantity":"2"}}"#,
    );
    // TEAL-215: a DELEGATED receipt settles applied only on the amended order's id.
    assert_eq!(h.done[0].as_ref().unwrap(), r#"["9223372036854775806"]"#);
    assert_eq!(h.engine.store().orders()[0].amount, 1.0);
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: None,
        amount: Some(2.0),
    });
    h.reply(r#"{"code":0,"data":{"orderId":"wrong","symbol":"BTC-USDT","quantity":"2"}}"#);
    assert!(h.done[0].is_err());
}
#[test]
fn partial_fills_and_combined_changes_fail_before_writes() {
    let mut partial = order();
    partial.filled = 0.1;
    partial.remaining = 0.9;
    for (o, price, amount) in [
        (partial, None, Some(2.0)),
        (order(), Some(96.0), Some(2.0)),
        (order(), None, Some(1.0001)),
    ] {
        let mut h = Harness::new(Some((o, "LIMIT")));
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price,
            amount,
        });
        assert!(h.requests.is_empty());
        assert!(h.done[0].is_err());
    }
}
#[test]
fn price_replace_is_atomic_and_uses_successful_new_id() {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    assert!(h.body().contains("\"cancelClientOrderId\":\"original\""));
    assert!(
        h.body()
            .contains("\"cancelReplaceMode\":\"STOP_ON_FAILURE\"")
    );
    assert!(h.body().contains("\"cancelRestrictions\":\"ONLY_NEW\""));
    h.reply(r#"{"code":0,"data":{"cancelResult":"true","replaceResult":"true","newOrderResponse":{"orderId":9223372036854775807}}}"#);
    assert_eq!(h.done[0].as_ref().unwrap(), "[\"9223372036854775807\"]");
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Canceled
    );
    assert!(h.engine.store().order("9223372036854775807").is_none());
}

#[test]
fn unguarded_price_replace_ignores_only_a_blank_order_id_alias() {
    // bingx.native-amend.test.ts's capture carries `orderID: ""` beside the real id.
    for (replacement, accepted) in [
        (r#"{"orderId":"777","orderID":""}"#, true),
        (r#"{"orderId":""}"#, false),
        (r#"{"orderID":""}"#, false),
    ] {
        let mut h = Harness::new(Some((order(), "LIMIT")));
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(96.0),
            amount: None,
        });
        h.reply(&format!(
            r#"{{"code":0,"data":{{"cancelResult":"true","replaceResult":"true","newOrderResponse":{replacement}}}}}"#
        ));
        assert_eq!(h.done[0].is_ok(), accepted, "{replacement}: {:?}", h.done);
        if accepted {
            assert_eq!(h.done[0].as_ref().unwrap(), "[\"777\"]");
        }
    }
}

/// A reduce-only limit is protection: its price move is cancel, confirm, place.
fn closing_limit() -> Harness {
    closing_limit_with(None)
}
fn closing_limit_with(original: Option<trading::protection::Original>) -> Harness {
    let mut o = order();
    o.reduce_only = true;
    let mut h = Harness::with_original(Some((o, "LIMIT")), "NEW", original);
    let mut p = position();
    p.side = PositionSide::Short;
    h.engine.store_mut().set_positions(vec![p]);
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    assert_stop_cancel_request(&h);
    h
}
fn cancel_limit(h: &mut Harness) {
    h.reply(&serde_json::json!({"code":0,"data":{"order":{"orderId":order().id,"symbol":"BTC-USDT","status":"CANCELLED","executedQty":"0"}}}).to_string());
}

#[test]
fn closing_limit_price_move_cancels_confirms_then_places() {
    let mut h = closing_limit();
    cancel_limit(&mut h);
    assert_eq!(h.requests.len(), 1, "{:?}", h.done);
    assert!(h.requests[0].url.ends_with("/trade/order"));
    let wire: serde_json::Value = serde_json::from_str(h.body()).unwrap();
    assert_eq!(wire["type"], "LIMIT");
    assert_eq!(wire["price"], 96.0);
    assert_eq!(wire["reduceOnly"], true);
    assert!(
        wire["clientOrderId"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    for absent in [
        "cancelOrderId",
        "cancelClientOrderId",
        "cancelReplaceMode",
        "cancelRestrictions",
    ] {
        assert!(wire.get(absent).is_none(), "{absent} in {wire}");
    }
    h.reply(r#"{"code":0,"data":{"order":{"orderId":"777","symbol":"BTC-USDT","side":"BUY","type":"LIMIT","status":"NEW"}}}"#);
    assert!(h.requests.is_empty());
    assert_eq!(h.done[0].as_ref().unwrap(), "[\"777\"]");
}

#[test]
fn closing_limit_cancel_refused_or_unconfirmed_places_nothing() {
    // A refused cancel takes whatever the venue table says (an unlisted code is
    // Unknown); an unconfirmed one is always Unknown. Neither places anything.
    for (status, body, unknown) in [
        (200, r#"{"code":109421,"msg":"order not exist"}"#, None),
        (
            200,
            r#"{"code":110411,"msg":"order cannot be cancelled"}"#,
            None,
        ),
        (200, r#"{"code":0,"data":{}}"#, Some(true)),
        (500, r#"{"msg":"upstream"}"#, Some(true)),
    ] {
        let mut h = closing_limit();
        h.reply_status(status, body);
        assert!(
            h.requests.is_empty(),
            "{status}/{body}: nothing placed or resent"
        );
        assert!(h.done[0].is_err(), "{status}/{body}: {:?}", h.done);
        if let Some(unknown) = unknown {
            assert_eq!(
                h.failures[0].outcome == Some(safe_cex_engine::Outcome::Unknown),
                unknown,
                "{status}/{body}: {:?}",
                h.failures
            );
        }
        assert_ne!(
            h.failures[0].protection,
            Some(safe_cex_engine::error::Protection::Unprotected)
        );
    }
}

#[test]
fn closing_limit_placement_failure_after_a_confirmed_cancel_is_visible_and_not_retried() {
    for (status, body, unknown) in [
        (200, r#"{"code":101204,"msg":"insufficient margin"}"#, false),
        (500, r#"{"msg":"upstream"}"#, true),
    ] {
        let mut h = closing_limit();
        cancel_limit(&mut h);
        h.reply_status(status, body);
        assert!(h.requests.is_empty(), "{status}: no put-back, no resend");
        let error = &h.failures[0];
        if unknown {
            assert_eq!(
                error.outcome,
                Some(safe_cex_engine::Outcome::Unknown),
                "{error:?}"
            );
        } else {
            assert_eq!(
                error.protection,
                Some(safe_cex_engine::error::Protection::Unprotected),
                "{error:?}"
            );
            assert!(error.message.contains("re-place protection"), "{error:?}");
        }
    }
}

fn limit_original(flags: serde_json::Value) -> trading::protection::Original {
    let mut raw = serde_json::json!({
        "symbol":"BTC-USDT", "type":"LIMIT", "side":"BUY", "positionSide":"BOTH",
        "quantity":1.0, "price":95.0, "reduceOnly":true, "timeInForce":"GTC",
    });
    raw.as_object_mut()
        .unwrap()
        .extend(flags.as_object().unwrap().clone());
    serde_json::from_value(raw).unwrap()
}

#[test]
fn closing_limit_replacement_carries_the_native_snapshot_flags() {
    let mut h = closing_limit_with(Some(limit_original(serde_json::json!({
        "positionId":8389765519993909001_u64, "priceProtect":true, "stopGuaranteed":false,
    }))));
    cancel_limit(&mut h);
    let wire: serde_json::Value = serde_json::from_str(h.body()).unwrap();
    assert_eq!(wire["positionId"].as_u64(), Some(8389765519993909001));
    // BingX types the flag as a string and refuses a JSON boolean.
    assert_eq!(wire["priceProtect"], "true");
    // EK1: a disabled guarantee is BingX's default and is no longer replayed.
    assert!(wire.get("stopGuaranteed").is_none(), "{wire}");
    assert_eq!(wire["price"], 96.0);
}

#[test]
fn closing_limit_with_an_uncarriable_native_flag_is_refused_before_cancelling() {
    for flags in [
        serde_json::json!({"positionId":1.5}),
        serde_json::json!({"priceProtect":1}),
        serde_json::json!({"stopGuaranteed":1}),
    ] {
        uncarriable_flag_is_refused(flags);
    }
}

fn uncarriable_flag_is_refused(flags: serde_json::Value) {
    let mut o = order();
    o.reduce_only = true;
    let original = limit_original(flags);
    let mut h = Harness::with_original(Some((o, "LIMIT")), "NEW", Some(original));
    let mut p = position();
    p.side = PositionSide::Short;
    h.engine.store_mut().set_positions(vec![p]);
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    assert!(h.requests.is_empty(), "nothing may be cancelled");
    assert_eq!(
        h.failures[0].outcome,
        Some(safe_cex_engine::Outcome::NotSent),
        "{:?}",
        h.failures
    );
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn closing_limit_placement_rate_limit_after_a_confirmed_cancel_is_unknown() {
    // A dispatched write's unclear reply is Unknown (the duplicate-write rule).
    for (status, body) in [
        (200, r#"{"code":100410,"msg":"rate limit"}"#),
        (429, r#"{"code":101204,"msg":"refusal-shaped"}"#),
    ] {
        let mut h = closing_limit();
        cancel_limit(&mut h);
        h.reply_status(status, body);
        assert!(h.requests.is_empty());
        assert_eq!(
            h.failures[0].outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{status}: {:?}",
            h.failures
        );
        assert!(h.failures[0].protection.is_none());
    }
}

fn accept_parity_payload(h: &mut Harness, id: &str) -> serde_json::Value {
    assert_eq!(h.requests.len(), 1);
    let body = serde_json::from_str(h.body()).expect("native payload");
    h.reply(&serde_json::json!({"code":0,"data":{"orderId":id}}).to_string());
    body
}

#[test]
// TS: packages/safe-cex/src/__tests__/reference/bingx/bingx.exchange.ts:1544-1564;1854-1889
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: bingx | perp-max-qty-splitting trading.rs:1425
fn legacy_parity_below_notional_tail_can_follow_accepted_batch_writes() {
    let mut h = Harness::new(None);
    h.place(vec![
        opts(),
        PlaceOrderOpts {
            amount: 11.,
            price: Some(1.),
            ..opts()
        },
    ]);
    accept_parity_payload(&mut h, "prefix");
    assert_eq!(accept_parity_payload(&mut h, "first_lot")["quantity"], 5.);
    assert_eq!(accept_parity_payload(&mut h, "second_lot")["quantity"], 5.);
    let tail: serde_json::Value = serde_json::from_str(h.body()).expect("tail payload");
    assert_eq!(tail["quantity"], 1.);
    assert_eq!(tail["price"], 1.);
    h.reply(r#"{"code":109400,"msg":"minimum notional"}"#);
    assert!(h.requests.is_empty());
    assert_eq!(h.failures[0].outcome, None);
    assert_eq!(
        h.failures[0]
            .partial
            .as_ref()
            .expect("accepted prefix")
            .order_ids,
        ["prefix", "first_lot", "second_lot"]
    );
}

#[test]
// TS: packages/safe-cex/src/__tests__/reference/bingx/bingx.exchange.ts:1485-1542;1854-1889
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: bingx | missing/nonpositive notional reference trading.rs:1387
fn legacy_parity_market_batch_does_not_require_a_positive_last_reference() {
    for last in [None, Some(0.), Some(-1.)] {
        let mut h = Harness::new(None);
        if let Some(last) = last {
            h.quote(Some(last), None);
        } else {
            h.engine.store_mut().set_tickers(vec![]);
        }
        h.place(vec![
            opts(),
            PlaceOrderOpts {
                amount: 11.,
                kind: OrderType::Market,
                price: Some(100.),
                ..opts()
            },
        ]);
        accept_parity_payload(&mut h, "prefix");
        for (id, quantity) in [("first_lot", 5.), ("second_lot", 5.), ("tail", 1.)] {
            let body = accept_parity_payload(&mut h, id);
            assert_eq!(body["type"], "MARKET");
            assert_eq!(body["quantity"], quantity);
            assert!(body.get("price").is_none());
        }
        assert!(h.requests.is_empty());
        assert!(h.failures.is_empty());
        assert!(h.done[0].is_ok());
    }
}

#[test]
// TS: packages/safe-cex/src/__tests__/reference/bingx/bingx.exchange.ts:1485-1487;1544-1564
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: bingx | exact-quantity-conservation and explicit-dust-close minimum policy trading.rs:1387/1425
fn legacy_parity_quantity_normalization_does_not_refuse_raw_off_step_intent() {
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        amount: 1.0004,
        ..opts()
    }]);
    assert_eq!(accept_parity_payload(&mut h, "normalized")["quantity"], 1.);
    assert!(h.requests.is_empty());
    assert!(h.failures.is_empty());
    assert!(h.done[0].is_ok());
}

#[test]
// TS: packages/safe-cex/src/__tests__/reference/bingx/bingx.exchange.ts:1125-1157
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: bingx | ordinary-quantity-amend trading.rs:1540
fn legacy_parity_quantity_amend_has_quantity_bounds_without_notional_gate() {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: None,
        amount: Some(0.01),
    });
    assert_eq!(h.requests.len(), 1);
    assert!(h.requests[0].url.ends_with("/trade/amend"));
    let body: serde_json::Value = serde_json::from_str(h.body()).expect("amend payload");
    assert_eq!(body["quantity"], 0.01);
    h.reply(
        &serde_json::json!({"code":0,"data":{
            "orderId":order().id,"symbol":"BTC-USDT","quantity":"0.01"
        }})
        .to_string(),
    );
    assert!(h.requests.is_empty());
    assert!(h.failures.is_empty());
    assert!(h.done[0].is_ok());
}

#[test]
// TS: packages/safe-cex/src/__tests__/reference/bingx/bingx.exchange.ts:1331-1343;1360-1440
// Replaces `legacy_parity_atomic_replace_does_not_add_new_quantity_or_notional_checks`
// (TEAL-32): STOP_ON_FAILURE may cancel before BingX refuses the replacement, so quantity
// and tradeMinUSDT are now refused notSent first. A price band waits on TEAL-51.
fn atomic_replace_checks_quantity_and_notional_before_sending() {
    for (maximum, price, sent) in [(10., 96., true), (0.5, 96., false), (10., 1.04, false)] {
        let mut h = Harness::new(Some((order(), "LIMIT")));
        let mut native = market();
        native.limits.amount.max = maximum;
        h.engine.store_mut().set_markets(vec![native]);
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(price),
            amount: None,
        });
        if !sent {
            assert!(h.requests.is_empty(), "{maximum} {price}");
            assert_eq!(
                h.failures[0].outcome,
                Some(safe_cex_engine::Outcome::NotSent)
            );
            continue;
        }
        assert_eq!(h.requests.len(), 1);
        assert!(h.requests[0].url.ends_with("/trade/cancelReplace"));
        let body: serde_json::Value = serde_json::from_str(h.body()).expect("replacement payload");
        assert_eq!(body["quantity"], 1.);
        assert_eq!(body["price"], 96.);
        assert_eq!(body["cancelReplaceMode"], "STOP_ON_FAILURE");
        h.reply(r#"{"code":0,"data":{"cancelResult":"true","replaceResult":"true","newOrderResponse":{"orderId":9223372036854775807}}}"#);
        assert!(h.requests.is_empty());
        assert!(h.failures.is_empty());
        assert!(h.done[0].is_ok());
    }
}

#[test]
// TS: packages/safe-cex/src/__tests__/reference/bingx/bingx.exchange.ts:1567-1595;1854-1889
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: bingx | attached-TP-SL children trading.rs:1450
fn legacy_parity_bracket_notional_is_left_to_the_venue_after_entry_placement() {
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        stop_loss: Some(0.1),
        ..opts()
    }]);
    accept_parity_payload(&mut h, "entry");
    let body: serde_json::Value = serde_json::from_str(h.body()).expect("stop payload");
    assert_eq!(body["quantity"], 1.);
    assert_eq!(body["stopPrice"], 0.1);
    assert_eq!(body["reduceOnly"], true);
    h.reply(r#"{"code":109400,"msg":"minimum notional"}"#);
    assert!(h.requests.is_empty());
    assert!(h.done[0].is_err());
    assert_eq!(
        h.failures[0]
            .partial
            .as_ref()
            .expect("entry placed")
            .order_ids,
        ["entry"]
    );
}

#[test]
// TS: packages/safe-cex/src/__tests__/reference/bingx/bingx.exchange.ts:1447-1452;1854-1889
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: bingx | perp-serial-batch trading.rs:1233
fn legacy_parity_price_normalization_does_not_add_a_positive_tick_gate() {
    for tick in [0., f64::NAN] {
        let mut h = Harness::new(None);
        let mut native = market();
        native.precision.price = tick;
        h.engine.store_mut().set_markets(vec![native]);
        h.place(vec![opts(), opts()]);
        for id in ["first", "second"] {
            assert_eq!(accept_parity_payload(&mut h, id)["price"], 95.);
        }
        assert!(h.requests.is_empty());
        assert!(h.failures.is_empty());
        assert!(h.done[0].is_ok());
    }
}

#[test]
// TS: packages/safe-cex/src/__tests__/reference/bingx/bingx.exchange.ts:1451-1452;1854-1889
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: bingx | combined-native-write-count trading.rs:1233
fn legacy_parity_serial_batch_has_no_new_combined_native_write_limit() {
    let mut h = Harness::new(None);
    h.place(vec![
        PlaceOrderOpts {
            amount: 50_000.,
            ..opts()
        },
        PlaceOrderOpts {
            amount: 50_010.,
            ..opts()
        },
    ]);
    assert_eq!(h.requests.len(), 1);
    assert!(h.failures.is_empty());
    h.reply(r#"{"code":109400,"msg":"scripted venue refusal"}"#);
    assert_eq!(h.requests.len(), 1, "legacy continues after refusal");
    h.failed();
    assert!(h.requests.is_empty());
    assert_eq!(
        h.failures[0].outcome,
        Some(safe_cex_engine::Outcome::Unknown)
    );
    assert_eq!(h.failures[0].elements.as_ref().unwrap().len(), 10_001);
}

fn writeplan_split() -> Harness {
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        amount: 21.,
        price: Some(2.),
        ..opts()
    }]);
    accept_parity_payload(&mut h, "accepted-first-lot");
    h
}

fn assert_writeplan_middle_failure(h: &Harness, unknown: bool) {
    use safe_cex_engine::write_plan::ElementResult;
    assert!(
        h.requests.is_empty(),
        "failed lot replayed or suffix dispatched"
    );
    assert_eq!(h.done.len(), 1);
    let elements = h.failures[0].elements.as_ref().expect("per-lot outcomes");
    assert_eq!(elements.len(), 4);
    for (index, element) in elements.iter().enumerate() {
        assert_eq!(element.element.index, index);
        assert!(element.element.client_order_id.is_some());
    }
    assert!(matches!(&elements[0].result,
        ElementResult::Placed { order_ids } if order_ids == &["accepted-first-lot"]));
    if unknown {
        assert!(
            safe_cex_engine::test_support::without_cause(&h.failures[0].message)
                .contains(ENGINE_UNKNOWN_TEXT)
        );
        assert!(matches!(&elements[1].result,
            ElementResult::Unknown { error } if error.outcome == Some(safe_cex_engine::Outcome::Unknown)));
    } else {
        assert!(matches!(&elements[1].result,
            ElementResult::NotSent { error: Some(error) }
                if error.outcome == Some(safe_cex_engine::Outcome::Rejected)));
    }
    for element in &elements[2..] {
        assert!(matches!(
            &element.result,
            ElementResult::NotSent { error: None }
        ));
    }
}

#[test]
fn writeplan_rejected_middle_lot_reports_every_element() {
    let mut h = writeplan_split();
    h.reply(r#"{"code":100400,"msg":"bad quantity"}"#);
    assert_eq!(
        accept_parity_payload(&mut h, "later-lot")["quantity"],
        6.666
    );
    assert_eq!(accept_parity_payload(&mut h, "last-lot")["quantity"], 1.);
    let rows = h.failures[0].elements.as_ref().unwrap();
    assert!(
        matches!(&rows[0].result, safe_cex_engine::write_plan::ElementResult::Placed { order_ids } if order_ids == &["accepted-first-lot"])
    );
    assert!(
        matches!(&rows[1].result, safe_cex_engine::write_plan::ElementResult::NotSent { error: Some(e) } if e.outcome == Some(safe_cex_engine::Outcome::Rejected))
    );
    assert!(
        matches!(&rows[2].result, safe_cex_engine::write_plan::ElementResult::Placed { order_ids } if order_ids == &["later-lot"])
    );
    assert!(
        matches!(&rows[3].result, safe_cex_engine::write_plan::ElementResult::Placed { order_ids } if order_ids == &["last-lot"])
    );
}

#[test]
fn writeplan_lost_middle_lot_reports_unknown_without_a_replay() {
    let mut h = writeplan_split();
    h.failed();
    assert_writeplan_middle_failure(&h, true);
}

#[test]
fn writeplan_gateway_middle_lot_keeps_prefix_and_unsent_suffix() {
    let mut h = writeplan_split();
    h.reply_status(
        500,
        r#"{"code":100001,"msg":"Signature verification failed"}"#,
    );
    assert_writeplan_middle_failure(&h, true);
}

#[test]
fn writeplan_signature_refusal_after_accepted_prefix_never_resends() {
    let mut h = writeplan_split();
    h.reply(r#"{"code":100001,"msg":"Signature verification failed"}"#);
    assert_eq!(
        accept_parity_payload(&mut h, "later-lot")["quantity"],
        6.666
    );
    assert_eq!(accept_parity_payload(&mut h, "last-lot")["quantity"], 1.);
    let rows = h.failures[0].elements.as_ref().unwrap();
    assert!(
        matches!(&rows[1].result, safe_cex_engine::write_plan::ElementResult::NotSent { error: Some(e) } if e.venue_code.as_deref() == Some("100001"))
    );
    assert!(
        matches!(&rows[2].result, safe_cex_engine::write_plan::ElementResult::Placed { order_ids } if order_ids == &["later-lot"])
    );
    assert!(
        matches!(&rows[3].result, safe_cex_engine::write_plan::ElementResult::Placed { order_ids } if order_ids == &["last-lot"])
    );
}

#[test]
fn writeplan_all_valid_control_places_every_lot_once() {
    let mut h = writeplan_split();
    assert_eq!(
        accept_parity_payload(&mut h, "accepted-second-lot")["quantity"],
        6.667
    );
    assert_eq!(
        accept_parity_payload(&mut h, "accepted-third-lot")["quantity"],
        6.666
    );
    assert_eq!(
        accept_parity_payload(&mut h, "accepted-last-lot")["quantity"],
        1.
    );
    assert!(h.requests.is_empty());
    assert!(h.failures.is_empty());
    let ids: Vec<String> =
        serde_json::from_str(h.done[0].as_ref().expect("all lots placed")).expect("native IDs");
    assert_eq!(
        ids,
        [
            "accepted-first-lot",
            "accepted-second-lot",
            "accepted-third-lot",
            "accepted-last-lot"
        ]
    );
}

#[test]
fn writeplan_invalid_final_row_retains_legacy_zero_write_refusal() {
    let mut h = Harness::new(None);
    h.place(vec![
        opts(),
        PlaceOrderOpts {
            price: Some(0.),
            ..opts()
        },
    ]);
    for _ in 0..3 {
        h.collect();
    }
    assert!(h.requests.is_empty());
    assert_eq!(
        h.failures[0].kind,
        Some(safe_cex_engine::ErrorKind::InvalidInput)
    );
    assert_eq!(
        h.failures[0].outcome,
        Some(safe_cex_engine::Outcome::NotSent)
    );
}

#[test]
fn writeplan_independent_cancels_keep_native_continuation_and_applied_targets() {
    use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
    let mut second = order();
    second.id = "second".into();
    let mut h = Harness::new(None);
    h.engine.store_mut().set_orders(vec![order(), second]);
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec![order().id, "second".into()],
    });
    h.reply(r#"{"code":100400,"msg":"scripted refusal"}"#);
    assert_eq!(h.requests.len(), 1);
    h.reply(r#"{"code":0,"data":{"orderId":"second"}}"#);
    assert!(h.requests.is_empty());
    let elements = h.failures[0]
        .elements
        .as_ref()
        .expect("both cancel outcomes");
    assert_eq!(elements.len(), 2);
    assert_eq!(elements[1].element.index, 1);
    assert!(
        matches!(&elements[0].result, ElementResult::NotSent { error: Some(error) }
        if error.outcome == Some(safe_cex_engine::Outcome::Rejected))
    );
    assert!(matches!(&elements[1].result, ElementResult::Applied {
        effect: AppliedEffect::Cancel, target_order_id: Some(id), ..
    } if id == "second"));
    assert!(
        h.failures[0]
            .partial
            .as_ref()
            .is_none_or(|partial| partial.order_ids.is_empty())
    );
}

/// BingX binds a DELETE that declares JSON from its empty body and answers 109400
/// "does not meet the requirements" (TEALSTREET-NEXT-EK1, TEAL-34): only a body
/// carries a Content-Type, as in BingX's reference client and the legacy TS wire.
#[test]
fn a_bodyless_cancel_declares_no_content_type() {
    let content_type = |r: &HttpRequest| {
        r.headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.clone())
    };
    let mut h = Harness::new(None);
    h.engine.store_mut().set_orders(vec![order()]);
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec![order().id],
    });
    let cancel = &h.requests[0];
    assert_eq!(cancel.method, safe_cex_engine::Method::Delete);
    assert!(cancel.url.contains("/openApi/swap/v2/trade/order?"));
    assert!(cancel.body.is_none());
    assert_eq!(content_type(cancel), None, "{:?}", cancel.headers);

    let mut h = Harness::new(None);
    h.place(vec![opts()]);
    let place = &h.requests[0];
    assert_eq!(place.method, safe_cex_engine::Method::Post);
    assert_eq!(content_type(place).as_deref(), Some("application/json"));
}

#[test]
fn writeplan_independent_cancel_keeps_its_initial_proven_refusal_resend() {
    let mut second = order();
    second.id = "second".into();
    let mut h = Harness::new(None);
    h.engine.store_mut().set_orders(vec![order(), second]);
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec![order().id, "second".into()],
    });
    h.reply(r#"{"code":100400,"msg":"first cancel refused"}"#);
    h.reply(r#"{"code":100001,"msg":"Signature verification failed"}"#);
    assert_eq!(
        h.requests.len(),
        1,
        "independent cancel retains its native attempt budget"
    );
    assert_eq!(h.requests[0].method, safe_cex_engine::Method::Delete);
    h.reply(r#"{"code":0,"data":{"orderId":"second"}}"#);
    assert!(h.requests.is_empty());
    let elements = h.failures[0]
        .elements
        .as_ref()
        .expect("both independent cancels");
    assert_eq!(elements.len(), 2);
    assert!(matches!(&elements[1].result,
        safe_cex_engine::write_plan::ElementResult::Applied { target_order_id: Some(id), .. }
        if id == "second"));
}

#[test]
fn writeplan_settings_prefix_is_applied_without_a_fake_created_order_id() {
    use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
    let mut h = shared_hedged_leverage();
    h.reply(r#"{"code":0,"data":{}}"#);
    h.reply(r#"{"code":100400,"msg":"scripted short-side refusal"}"#);
    assert!(h.requests.is_empty());
    let elements = h.failures[0]
        .elements
        .as_ref()
        .expect("both setting outcomes");
    assert_eq!(elements.len(), 2);
    assert!(matches!(&elements[0].result, ElementResult::Applied {
        effect: AppliedEffect::Settings, target_order_id: None, position_key: Some(key)
    } if key.starts_with("BTCUSDT:")));
    assert!(
        matches!(&elements[1].result, ElementResult::NotSent { error: Some(error) }
        if error.outcome == Some(safe_cex_engine::Outcome::Rejected))
    );
    assert!(
        h.failures[0]
            .partial
            .as_ref()
            .is_none_or(|partial| partial.order_ids.is_empty())
    );
}

#[test]
fn writeplan_local_release_veto_settles_pending_cancel_replace_not_sent() {
    use safe_cex_engine::write_plan::ElementResult;
    let mut h = guarded_stop(true);
    h.engine.handle(
        h.now,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(91.),
            amount: None,
        }),
    );
    h.now += 6_000.;
    h.collect();
    assert!(h.requests.is_empty());
    let elements = h.failures[0]
        .elements
        .as_ref()
        .expect("the vetoed cancel and its never-sent placement");
    assert_eq!(elements.len(), 2);
    assert!(
        matches!(&elements[0].result, ElementResult::NotSent { error: Some(error) }
        if error.outcome == Some(safe_cex_engine::Outcome::NotSent)),
        "{elements:?}"
    );
    assert!(
        matches!(&elements[1].result, ElementResult::NotSent { .. }),
        "{elements:?}"
    );
}

#[test]
fn cancel_continues_after_failure_and_marks_only_successes() {
    let mut second = order();
    second.id = "2".into();
    let mut h = Harness::new(None);
    h.engine.store_mut().set_orders(vec![order(), second]);
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec![order().id, "2".into()],
    });
    h.reply(r#"{"code":100400,"msg":"definite refusal"}"#);
    assert_eq!(h.requests.len(), 1);
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Open
    );
    h.reply(r#"{"code":80016,"msg":"order absent"}"#);
    assert_eq!(
        h.engine.store().order("2").unwrap().status,
        OrderStatus::Open
    );
    assert!(h.done[0].is_err());
}
#[test]
fn trigger_replacement_stops_when_cancel_fails() {
    let mut trigger = order();
    trigger.kind = OrderType::StopLoss;
    trigger.trigger_type = Some(StopTriggerType::MarkPrice);
    trigger.side = OrderSide::Sell;
    trigger.price = 90.0;
    trigger.client_order_id = None;
    trigger.time_in_force = None;
    let mut h = Harness::new(Some((trigger, "STOP_MARKET")));
    h.engine.store_mut().set_positions(vec![position()]);
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(91.0),
        amount: None,
    });
    assert_eq!(h.requests.len(), 1);
    h.failed();
    assert!(h.requests.is_empty());
    assert!(h.done[0].is_err());
}
fn shared_hedged_leverage() -> Harness {
    let mut h = Harness::new(None);
    h.engine.store_mut().set_hedged(true);
    h.engine.store_mut().update_setting("BTCUSDT", |s| {
        s.leverage = 5.0;
        s.buy_leverage = Some(5.0);
        s.sell_leverage = Some(7.0);
    });
    h.command(Command::SetLeverage {
        command: 1,
        symbol: "BTCUSDT".into(),
        leverage: 20.0,
        side: None,
    });
    h
}

#[test]
fn shared_hedged_leverage_updates_long_then_short_without_an_open_position() {
    // The shared slider intentionally supplies no side, unlike the legacy refusal.
    let mut h = shared_hedged_leverage();
    assert!(h.engine.store().positions().is_empty());
    assert_eq!(h.requests.len(), 1);
    assert!(
        h.requests[0]
            .url
            .contains("/openApi/swap/v2/trade/leverage")
    );
    assert!(h.body().contains(r#""side":"LONG""#));
    assert!(h.body().contains(r#""leverage":20"#));
    assert!(h.done.is_empty());
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().buy_leverage,
        Some(5.0)
    );
    h.reply(r#"{"code":0,"data":{}}"#);
    assert_eq!(h.requests.len(), 1);
    assert!(h.body().contains(r#""side":"SHORT""#));
    assert!(h.body().contains(r#""leverage":20"#));
    assert!(
        h.done.is_empty(),
        "LONG success alone cannot complete the command"
    );
    let setting = h.engine.store().setting("BTCUSDT").unwrap();
    assert_eq!(setting.buy_leverage, Some(20.0));
    assert_eq!(setting.sell_leverage, Some(7.0));
    assert!(h.engine.store().metadata_write_pending("BTCUSDT"));
    h.reply(r#"{"code":0,"data":{}}"#);
    assert!(h.requests.is_empty());
    assert_eq!(h.done.len(), 1);
    assert!(h.done[0].is_ok());
    let setting = h.engine.store().setting("BTCUSDT").unwrap();
    assert_eq!(setting.buy_leverage, Some(20.0));
    assert_eq!(setting.sell_leverage, Some(20.0));
    assert!(!h.engine.store().metadata_write_pending("BTCUSDT"));
}

#[test]
fn shared_hedged_leverage_long_refusal_never_sends_short() {
    let mut h = shared_hedged_leverage();
    assert_eq!(h.requests.len(), 1);
    h.reply(r#"{"code":80014,"msg":"leverage refused"}"#);
    assert!(h.requests.is_empty());
    assert_eq!(h.done.len(), 1);
    assert!(h.done[0].is_err());
    let setting = h.engine.store().setting("BTCUSDT").unwrap();
    assert_eq!(setting.buy_leverage, Some(5.0));
    assert_eq!(setting.sell_leverage, Some(7.0));
    assert!(!h.engine.store().metadata_write_pending("BTCUSDT"));
}

#[test]
fn shared_hedged_leverage_short_failure_reports_long_success_without_rollback() {
    for failure in [
        Some(r#"{"code":80014,"msg":"SHORT refused"}"#),
        Some("malformed"),
        None,
    ] {
        let mut h = shared_hedged_leverage();
        assert_eq!(h.requests.len(), 1);
        h.reply(r#"{"code":0,"data":{}}"#);
        assert_eq!(h.requests.len(), 1);
        match failure {
            Some(body) => h.reply(body),
            None => h.failed(),
        }
        assert!(h.requests.is_empty(), "no rollback or extra settings write");
        assert_eq!(h.done.len(), 1);
        let message = h.done[0].as_ref().unwrap_err();
        assert!(message.contains("LONG leverage was updated"), "{message}");
        assert!(
            message.contains("SHORT leverage update was not confirmed"),
            "{message}"
        );
        assert_eq!(h.failures.len(), 1);
        let error = &h.failures[0];
        assert!(error.message.contains("LONG leverage was updated"));
        assert!(
            error
                .message
                .contains("SHORT leverage update was not confirmed")
        );
        match failure {
            Some(body) if body != "malformed" => {
                assert_eq!(error.venue_message.as_deref(), Some("SHORT refused"))
            }
            Some(_) => assert!(message.contains("confirm")),
            None => {
                assert!(message.contains("confirm"));
                assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Network));
            }
        }
        let setting = h.engine.store().setting("BTCUSDT").unwrap();
        assert_eq!(setting.buy_leverage, Some(20.0));
        assert_eq!(setting.sell_leverage, Some(7.0));
        assert!(!h.engine.store().metadata_write_pending("BTCUSDT"));
    }
}

#[test]
fn shared_hedged_leverage_rejects_invalid_input_before_either_write() {
    for leverage in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        let mut h = Harness::new(None);
        h.engine.store_mut().set_hedged(true);
        h.command(Command::SetLeverage {
            command: 1,
            symbol: "BTCUSDT".into(),
            leverage,
            side: None,
        });
        assert!(h.requests.is_empty());
        assert_eq!(h.done.len(), 1);
        assert!(h.done[0].is_err());
        assert!(!h.engine.store().metadata_write_pending("BTCUSDT"));
    }
}

#[test]
fn side_leverage_updates_only_the_acknowledged_leg_and_oneway_uses_both() {
    for (hedged, side, native) in [
        (true, PositionSide::Long, "LONG"),
        (true, PositionSide::Short, "SHORT"),
        (false, PositionSide::Short, "BOTH"),
    ] {
        let mut h = Harness::new(None);
        h.engine.store_mut().set_hedged(hedged);
        h.engine.store_mut().update_setting("BTCUSDT", |s| {
            s.leverage = 5.0;
            s.buy_leverage = Some(5.0);
            s.sell_leverage = Some(7.0);
        });
        let mut long = position();
        long.leverage = 5.0;
        long.side = PositionSide::Long;
        let mut short = long.clone();
        short.leverage = 7.0;
        short.side = PositionSide::Short;
        h.engine.store_mut().set_positions(vec![long, short]);
        h.command(Command::SetLeverage {
            command: 1,
            symbol: "BTCUSDT".into(),
            leverage: 20.0,
            side: Some(side),
        });
        assert!(h.body().contains(&format!("\"side\":\"{native}\"")));
        assert!(h.engine.store().metadata_write_pending("BTCUSDT"));
        h.reply(r#"{"code":0,"data":{}}"#);
        assert!(!h.engine.store().metadata_write_pending("BTCUSDT"));
        assert!(h.requests.is_empty());
        let setting = h.engine.store().setting("BTCUSDT").unwrap();
        assert_eq!(
            setting.buy_leverage,
            Some(if !hedged || side == PositionSide::Long {
                20.0
            } else {
                5.0
            })
        );
        assert_eq!(
            setting.sell_leverage,
            Some(if !hedged || side == PositionSide::Short {
                20.0
            } else {
                7.0
            })
        );
        for p in h.engine.store().positions() {
            assert_eq!(
                p.leverage,
                if !hedged || p.side == side {
                    20.0
                } else if p.side == PositionSide::Long {
                    5.0
                } else {
                    7.0
                }
            );
        }
    }
}

#[test]
fn rejected_side_leverage_preserves_both_rails() {
    let mut h = Harness::new(None);
    h.engine.store_mut().set_hedged(true);
    h.engine.store_mut().update_setting("BTCUSDT", |s| {
        s.leverage = 5.0;
        s.buy_leverage = Some(5.0);
        s.sell_leverage = Some(7.0);
    });
    let before = h.engine.store().setting("BTCUSDT");
    h.command(Command::SetLeverage {
        command: 1,
        symbol: "BTCUSDT".into(),
        leverage: 20.0,
        side: Some(PositionSide::Short),
    });
    h.failed();
    assert_eq!(h.engine.store().setting("BTCUSDT"), before);
    assert!(h.done[0].is_err());
}

#[test]
fn an_absent_trigger_is_not_confirmation_to_place_a_replacement() {
    let mut trigger = order();
    trigger.kind = OrderType::StopLoss;
    trigger.trigger_type = Some(StopTriggerType::MarkPrice);
    trigger.side = OrderSide::Sell;
    trigger.price = 90.0;
    trigger.client_order_id = None;
    trigger.time_in_force = None;
    let mut h = Harness::new(Some((trigger, "STOP_MARKET")));
    h.engine.store_mut().set_positions(vec![position()]);
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(91.0),
        amount: None,
    });
    h.reply(r#"{"code":80016,"msg":"order absent"}"#);
    assert!(h.requests.is_empty());
    assert!(h.done[0].is_err());
}

#[test]
fn successful_cancel_with_failed_replacement_marks_old_order_canceled() {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    h.reply(r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"FAILED"}}"#);
    assert!(h.done[0].is_err());
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Canceled
    );
}

#[test]
fn cancel_replace_preserves_numeric_int64_without_a_client_id() {
    let mut o = order();
    o.client_order_id = None;
    let mut h = Harness::new(Some((o, "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    assert!(h.body().contains("\"cancelOrderId\":9223372036854775806"));
    assert!(!h.body().contains("cancelClientOrderId"));
}

#[test]
fn raw_trigger_kind_is_authoritative_even_if_normalized_kind_was_reclassified() {
    let mut o = order();
    o.kind = OrderType::TakeProfit;
    o.trigger_type = Some(StopTriggerType::MarkPrice);
    o.side = OrderSide::Sell;
    o.price = 90.0;
    o.time_in_force = None;
    let mut h = Harness::new(Some((o, "STOP_MARKET")));
    h.engine.store_mut().set_positions(vec![position()]);
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(91.0),
        amount: None,
    });
    cancel_stop(&mut h);
    assert!(h.body().contains("\"type\":\"STOP_MARKET\""));
    assert!(h.body().contains("\"workingType\":\"MARK_PRICE\""));
}

#[test]
fn split_quantities_match_the_independently_rounded_ts_lots() {
    #[derive(serde::Deserialize)]
    struct Quantity {
        quantity: f64,
    }
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        amount: 25.001,
        ..opts()
    }]);
    let mut total = 0.0;
    for (id, expected) in [6.667, 6.667, 6.666, 5.001].into_iter().enumerate() {
        let q: Quantity = serde_json::from_str(h.body()).unwrap();
        assert_eq!(q.quantity, expected);
        total += q.quantity;
        h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{id}}}}}"#));
    }
    assert!((total - 25.001).abs() < 1e-10);
    assert!(h.done[0].is_ok());
}
#[test]
fn every_split_entry_is_receipted_but_trigger_children_still_omit_identity() {
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        amount: 25.,
        stop_loss: Some(90.),
        ..opts()
    }]);
    let mut actual = std::collections::HashSet::new();
    for (index, quantity) in [6.667, 6.667, 6.666, 5., 25.].into_iter().enumerate() {
        let payload: serde_json::Value = serde_json::from_str(h.body()).unwrap();
        assert_eq!(payload["quantity"], quantity);
        if index < 4 {
            assert!(actual.insert(payload["clientOrderId"].as_str().unwrap().to_owned()));
        } else {
            assert!(payload.get("clientOrderId").is_none());
            assert_eq!(payload["type"], "TRIGGER_MARKET");
        }
        // collect() checks the progress-before-HTTP ordering and exact native
        // IDs for every step, including the absence of IDs on trigger wires.
        h.reply(&format!(
            r#"{{"code":0,"data":{{"orderId":"accepted-{index}"}}}}"#
        ));
    }
    assert_eq!(actual.len(), 4);
    assert_eq!(h.sent.len(), 5);
    assert!(h.requests.is_empty());
    let ids: Vec<String> = serde_json::from_str(h.done[0].as_ref().unwrap()).unwrap();
    assert_eq!(
        ids,
        (0..5)
            .map(|index| format!("accepted-{index}"))
            .collect::<Vec<_>>()
    );
}

#[test]
fn overflowing_normalization_is_rejected_before_any_write() {
    for o in [
        PlaceOrderOpts {
            price: Some(f64::MAX),
            ..opts()
        },
        PlaceOrderOpts {
            amount: f64::MAX,
            ..opts()
        },
        PlaceOrderOpts {
            stop_loss: Some(f64::MAX),
            ..opts()
        },
    ] {
        let mut h = Harness::new(None);
        h.place(vec![opts(), o]);
        assert!(h.requests.is_empty());
        assert!(h.done[0].is_err());
    }
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(f64::MAX),
        amount: None,
    });
    assert!(h.requests.is_empty());
    assert!(h.done[0].is_err());
}

#[test]
fn empty_native_client_id_uses_exact_numeric_cancel_id() {
    let mut o = order();
    o.client_order_id = Some(String::new());
    let mut h = Harness::new(Some((o, "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    assert!(h.body().contains("\"cancelOrderId\":9223372036854775806"));
    assert!(!h.body().contains("cancelClientOrderId"));
}

#[test]
fn full_stop_quantity_comes_from_the_position_for_both_stop_families() {
    for kind in [OrderType::StopLoss, OrderType::TakeProfit] {
        let mut h = Harness::new(None);
        h.engine.store_mut().set_positions(vec![position()]);
        h.place(vec![PlaceOrderOpts {
            kind,
            side: OrderSide::Sell,
            amount: 7.0,
            close: Some(true),
            reduce_only: Some(true),
            price: Some(90.0),
            ..opts()
        }]);
        assert!(h.body().contains("\"quantity\":2"));
        assert!(h.body().contains("\"stopPrice\":90"));
        assert!(h.body().contains("\"closePosition\":\"true\""));
        assert!(!h.body().contains("reduceOnly"));
    }
}

#[test]
fn malformed_or_rejected_entry_acknowledgements_never_send_brackets() {
    for body in [
        r#"{"code":0,"data":{"order":{"orderId":"1","orderID":"2","status":"NEW"}}}"#,
        r#"{"code":0,"data":{"orderId":"1","order":{"orderId":"2","status":"NEW"}}}"#,
        r#"{"code":0,"data":{"order":{"orderId":"1","status":"REJECTED"}}}"#,
        r#"{"code":0,"data":{"order":{"orderId":"1","status":"FAILED"}}}"#,
        r#"{"code":0,"data":{"order":{"orderId":" ","status":"NEW"}}}"#,
    ] {
        let mut h = Harness::new(None);
        h.place(vec![PlaceOrderOpts {
            stop_loss: Some(90.0),
            ..opts()
        }]);
        h.reply(body);
        assert!(
            h.requests.is_empty(),
            "invalid acknowledgement sent another write: {body}"
        );
        assert!(h.done[0].is_err());
    }
}

#[test]
fn replacement_acknowledgement_preserves_streamed_partial_and_terminal_rows() {
    for status in [
        OrderStatus::Open,
        OrderStatus::Closed,
        OrderStatus::Canceled,
    ] {
        let mut h = Harness::new(Some((order(), "LIMIT")));
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(96.0),
            amount: None,
        });
        let mut streamed = order();
        streamed.id = "replacement".into();
        streamed.status = status;
        streamed.price = 96.0;
        streamed.filled = if status == OrderStatus::Closed {
            1.0
        } else {
            0.2
        };
        streamed.remaining = 1.0 - streamed.filled;
        streamed.last_update = 1_000.5;
        h.engine.store_mut().upsert_order(streamed.clone());
        h.reply(r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"replacement"}}"#);
        assert!(h.done[0].is_ok());
        assert_eq!(h.engine.store().order("replacement"), Some(&streamed));
    }
}

#[test]
fn replacement_acknowledgements_require_consistent_ids_and_accepted_status() {
    for body in [
        r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"1","newOrderResponse":{"orderId":"2","status":"NEW"}}}"#,
        r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderResponse":{"orderId":"2","orderID":"3"}}}"#,
        r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderResponse":{"orderId":"2","status":"REJECTED"}}}"#,
    ] {
        let mut h = Harness::new(Some((order(), "LIMIT")));
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(96.0),
            amount: None,
        });
        h.reply(body);
        assert!(h.done[0].is_err());
        assert_eq!(h.engine.store().orders().len(), 1);
        assert_eq!(h.engine.store().orders()[0].status, OrderStatus::Canceled);
    }
}

#[test]
fn pending_native_orders_use_the_pending_cancel_restriction() {
    let mut h = Harness::with_status(Some((order(), "LIMIT")), "PENDING");
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    assert!(h.body().contains("\"cancelRestrictions\":\"ONLY_PENDING\""));
    let mut h = Harness::with_status(Some((order(), "LIMIT")), "");
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    assert!(h.requests.is_empty());
    assert!(h.done[0].is_err());
}

#[test]
fn entry_and_bracket_lots_share_the_exact_ts_allocation() {
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        amount: 25.001,
        stop_loss: Some(90.0),
        take_profit: Some(110.0),
        ..opts()
    }]);
    // TS formatCreateOrder splits only the entry; each attached child uses amount.
    let mut total = 0.;
    for (lot, expected) in [6.667, 6.667, 6.666, 5.001].into_iter().enumerate() {
        let body = accept_parity_payload(&mut h, &format!("entry-{lot}"));
        assert_eq!(body["type"], "LIMIT");
        assert_eq!(body["quantity"], expected);
        assert!(body["clientOrderId"].is_string());
        total += body["quantity"].as_f64().unwrap();
    }
    assert!((total - 25.001_f64).abs() < 1e-10);
    for (name, trigger) in [("stop", 90.), ("take-profit", 110.)] {
        let body = accept_parity_payload(&mut h, name);
        assert_eq!(body["type"], "TRIGGER_MARKET");
        assert_eq!(body["quantity"], 25.001);
        assert_eq!(body["stopPrice"], trigger);
        assert_eq!(body["side"], "SELL");
        assert_eq!(body["reduceOnly"], true);
        assert_eq!(body["timeInForce"], "GTC");
        assert!(body.get("clientOrderId").is_none());
    }
    assert_eq!(h.sent.len(), 6);
    assert!(h.requests.is_empty());
    assert!(h.failures.is_empty());
    assert_eq!(h.done.len(), 1);
    let ids: Vec<String> = serde_json::from_str(h.done[0].as_ref().unwrap()).unwrap();
    assert_eq!(
        ids,
        [
            "entry-0",
            "entry-1",
            "entry-2",
            "entry-3",
            "stop",
            "take-profit"
        ]
    );
}

#[test]
fn bracket_failure_text_distinguishes_refused_partial_and_accepted_entry() {
    use safe_cex_engine::write_plan::ElementResult;
    for (amount, accepted_entries, entry_count) in [(1., 0, 1), (1., 1, 1), (11., 1, 3)] {
        let mut h = Harness::new(None);
        h.place(vec![PlaceOrderOpts {
            amount,
            stop_loss: Some(90.),
            take_profit: Some(110.),
            ..opts()
        }]);
        for index in 0..entry_count {
            if index < accepted_entries {
                accept_parity_payload(&mut h, &format!("entry-{index}"));
            } else {
                h.reply(r#"{"code":100400,"msg":"entry refused"}"#);
            }
        }
        accept_parity_payload(&mut h, "stop-only");
        h.failed();
        assert!(h.requests.is_empty());
        assert_eq!(h.failures.len(), 1);
        let error = &h.failures[0];
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
        let rows = error.elements.as_ref().unwrap();
        assert_eq!(rows.len(), entry_count + 2);
        for (index, row) in rows.iter().take(entry_count).enumerate() {
            if index < accepted_entries {
                assert!(matches!(&row.result, ElementResult::Placed { order_ids }
                    if order_ids == &[format!("entry-{index}")]));
            } else {
                assert!(
                    matches!(&row.result, ElementResult::NotSent { error: Some(e) }
                    if e.outcome == Some(safe_cex_engine::Outcome::Rejected))
                );
            }
        }
        assert!(
            matches!(&rows[entry_count].result, ElementResult::Placed { order_ids }
            if order_ids == &["stop-only"])
        );
        assert!(matches!(
            &rows[entry_count + 1].result,
            ElementResult::Unknown { .. }
        ));
        assert!(error.message.contains("confirm"), "{}", error.message);
        if accepted_entries == 0 {
            assert!(!error.message.contains("entry was"), "{}", error.message);
        } else if accepted_entries < entry_count {
            assert!(
                error.message.contains("entry was partially placed"),
                "{}",
                error.message
            );
        } else {
            assert!(
                error.message.contains("entry was placed"),
                "{}",
                error.message
            );
        }
    }
}

#[test]
fn trigger_replacement_requires_a_consistent_cancellation_acknowledgement() {
    for data in [
        r#"{"orderId":"another-order","status":"CANCELED"}"#,
        r#"{"orderId":"9223372036854775806","status":"REJECTED"}"#,
    ] {
        let mut o = order();
        o.kind = OrderType::StopLoss;
        o.trigger_type = Some(StopTriggerType::MarkPrice);
        o.side = OrderSide::Sell;
        o.price = 90.0;
        let mut h = Harness::new(Some((o, "STOP_MARKET")));
        h.engine.store_mut().set_positions(vec![position()]);
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(91.0),
            amount: None,
        });
        h.reply(&format!(r#"{{"code":0,"data":{data}}}"#));
        assert!(h.requests.is_empty());
        assert!(h.done[0].is_err());
    }
}

#[test]
fn replacement_ack_never_recreates_a_terminal_row_removed_by_a_snapshot() {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    let mut terminal = order();
    terminal.id = "replacement".into();
    terminal.status = OrderStatus::Closed;
    terminal.filled = terminal.amount;
    terminal.remaining = 0.0;
    h.engine.store_mut().upsert_order(terminal);
    h.engine.store_mut().set_orders(vec![order()]);
    h.reply(r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"replacement"}}"#);
    assert!(h.done[0].is_ok());
    assert!(h.engine.store().order("replacement").is_none());
    assert_eq!(h.engine.venue().acknowledgements, [(false, true)]);
}

#[test]
fn placement_guard_rejects_contradictory_outer_identity_before_account_hook() {
    for (body, accepted) in [
        (
            r#"{"code":0,"data":{"orderId":"wrong","order":{"orderId":"accepted","symbol":"BTC-USDT","side":"BUY","type":"LIMIT","origQty":"1","price":"95","status":"NEW"}}}"#,
            false,
        ),
        (
            r#"{"code":0,"data":{"orderId":"accepted","order":{"orderId":"accepted","orderID":"accepted","status":"NEW"}}}"#,
            true,
        ),
        (
            r#"{"code":0,"data":{"order":{"orderId":"accepted","status":"REJECTED"}}}"#,
            false,
        ),
        (
            r#"{"code":109400,"data":{"order":{"orderId":"accepted","status":"NEW"}}}"#,
            false,
        ),
    ] {
        let mut h = Harness::new(None);
        h.place(vec![opts()]);
        h.reply(body);
        assert_eq!(h.engine.venue().acknowledgements, [(accepted, false)]);
        assert_eq!(h.done[0].is_ok(), accepted);
    }
}

#[test]
fn last_price_trigger_amendment_rejects_a_crossed_last_even_when_mark_is_safe() {
    let mut trigger = order();
    trigger.kind = OrderType::StopLoss;
    trigger.side = OrderSide::Sell;
    trigger.price = 90.0;
    trigger.trigger_type = Some(StopTriggerType::LastPrice);
    let mut h = Harness::new(Some((trigger, "STOP_MARKET")));
    h.engine.store_mut().set_positions(vec![position()]);
    h.quote(Some(100.0), Some(120.0));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(110.0),
        amount: None,
    });
    assert!(
        h.requests.is_empty(),
        "must not cancel the existing protective stop"
    );
    assert!(
        h.done[0].as_ref().unwrap_err().contains("immediately"),
        "{:?}",
        h.done
    );
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn last_price_trigger_amendment_uses_last_and_preserves_the_native_source() {
    let mut trigger = order();
    trigger.kind = OrderType::StopLoss;
    trigger.side = OrderSide::Sell;
    trigger.price = 90.0;
    trigger.trigger_type = Some(StopTriggerType::LastPrice);
    let mut h = Harness::new(Some((trigger, "STOP_MARKET")));
    h.engine.store_mut().set_positions(vec![position()]);
    h.quote(Some(120.0), Some(100.0));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(110.0),
        amount: None,
    });
    assert_eq!(h.requests[0].method, safe_cex_engine::Method::Delete);
    cancel_stop(&mut h);
    assert!(h.body().contains("\"workingType\":\"CONTRACT_PRICE\""));
}

// TEALSTREET-NEXT-EJ9: a limit trigger placed on BingX itself (STOP, TAKE_PROFIT,
// TRIGGER_LIMIT) maps to a stop/TP the chart lets the user drag. It cannot be
// moved safely, so the refusal must be clear to the user and send nothing.
#[test]
fn limit_trigger_amendment_refuses_clearly_before_any_request() {
    for (native, kind) in [
        ("STOP", OrderType::StopLoss),
        ("TAKE_PROFIT", OrderType::TakeProfit),
        ("TRIGGER_LIMIT", OrderType::StopLoss),
    ] {
        let mut trigger = order();
        trigger.kind = kind;
        trigger.side = OrderSide::Sell;
        trigger.price = 90.0;
        trigger.trigger_type = Some(StopTriggerType::MarkPrice);
        let mut h = Harness::new(Some((trigger, native)));
        h.engine.store_mut().set_positions(vec![position()]);
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(91.0),
            amount: None,
        });
        assert!(h.requests.is_empty(), "{native}: must not cancel the order");
        assert_eq!(
            h.done[0].as_ref().unwrap_err(),
            "BingX can't move a limit stop-loss or take-profit order. Cancel it and place it again.",
            "{native}"
        );
        assert_eq!(
            h.engine.store().order(&order().id).unwrap().status,
            OrderStatus::Open
        );
    }
}

#[test]
fn trigger_amendment_refuses_a_size_change_clearly() {
    let mut trigger = order();
    trigger.kind = OrderType::StopLoss;
    trigger.side = OrderSide::Sell;
    trigger.price = 90.0;
    trigger.trigger_type = Some(StopTriggerType::MarkPrice);
    let mut h = Harness::new(Some((trigger, "STOP_MARKET")));
    h.engine.store_mut().set_positions(vec![position()]);
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: None,
        amount: Some(0.5),
    });
    assert!(h.requests.is_empty());
    assert_eq!(
        h.done[0].as_ref().unwrap_err(),
        "BingX changes only the trigger price of a stop-loss or take-profit order"
    );
}

#[test]
fn trigger_amendment_requires_its_reconciled_supported_and_valid_source_before_cancellation() {
    for (source, last, mark, missing_ticker) in [
        (None, 100.0, 100.0, false),
        (Some(StopTriggerType::IndexPrice), 100.0, 100.0, false),
        (Some(StopTriggerType::LastPrice), 0.0, 100.0, false),
        (Some(StopTriggerType::LastPrice), f64::NAN, 100.0, false),
        (
            Some(StopTriggerType::MarkPrice),
            100.0,
            f64::INFINITY,
            false,
        ),
        (Some(StopTriggerType::MarkPrice), 100.0, 0.0, false),
        (Some(StopTriggerType::MarkPrice), 100.0, 100.0, true),
    ] {
        let mut trigger = order();
        trigger.kind = OrderType::StopLoss;
        trigger.side = OrderSide::Sell;
        trigger.price = 80.0;
        trigger.trigger_type = source;
        let mut h = Harness::new(Some((trigger, "STOP_MARKET")));
        h.engine.store_mut().set_positions(vec![position()]);
        h.engine.store_mut().update_ticker("BTCUSDT", |t| {
            t.last = last;
            t.mark = mark;
        });
        if missing_ticker {
            h.engine.store_mut().set_tickers(Vec::new());
        }
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(90.0),
            amount: None,
        });
        if matches!(
            source,
            Some(StopTriggerType::LastPrice | StopTriggerType::MarkPrice)
        ) {
            assert_eq!(h.requests.len(), 1);
            assert_eq!(h.requests[0].method, safe_cex_engine::Method::Get);
            h.reply(r#"{"code":0,"data":[]}"#);
        }
        assert!(h.requests.is_empty());
        assert!(h.done[0].is_err());
    }
}

#[test]
fn attached_brackets_preserve_each_explicit_source_and_the_venue_default() {
    for (sl, tp, generic, expected_sl, expected_tp) in [
        (
            Some(StopTriggerType::LastPrice),
            Some(StopTriggerType::MarkPrice),
            None,
            "CONTRACT_PRICE",
            "MARK_PRICE",
        ),
        (
            Some(StopTriggerType::MarkPrice),
            Some(StopTriggerType::LastPrice),
            None,
            "MARK_PRICE",
            "CONTRACT_PRICE",
        ),
        (
            None,
            None,
            Some(StopTriggerType::LastPrice),
            "CONTRACT_PRICE",
            "CONTRACT_PRICE",
        ),
        (None, None, None, "MARK_PRICE", "MARK_PRICE"),
    ] {
        let mut h = Harness::new(None);
        h.place(vec![PlaceOrderOpts {
            stop_loss: Some(90.0),
            take_profit: Some(110.0),
            sl_trigger_type: sl,
            tp_trigger_type: tp,
            trigger_type: generic,
            ..opts()
        }]);
        h.reply(r#"{"code":0,"data":{"orderId":1}}"#);
        assert!(
            h.body()
                .contains(&format!("\"workingType\":\"{expected_sl}\""))
        );
        h.reply(r#"{"code":0,"data":{"orderId":2}}"#);
        assert!(
            h.body()
                .contains(&format!("\"workingType\":\"{expected_tp}\""))
        );
        h.reply(r#"{"code":0,"data":{"orderId":3}}"#);
        assert!(h.done[0].is_ok());
    }
}

#[test]
fn unsupported_attached_trigger_sources_reject_the_entire_batch_before_writes() {
    for (sl, tp, generic) in [
        (Some(StopTriggerType::IndexPrice), None, None),
        (None, Some(StopTriggerType::IndexPrice), None),
        (None, None, Some(StopTriggerType::IndexPrice)),
    ] {
        let mut h = Harness::new(None);
        h.place(vec![
            opts(),
            PlaceOrderOpts {
                stop_loss: Some(90.0),
                take_profit: Some(110.0),
                sl_trigger_type: sl,
                tp_trigger_type: tp,
                trigger_type: generic,
                ..opts()
            },
        ]);
        assert!(h.requests.is_empty());
        assert!(h.done[0].is_err());
    }
}

#[test]
fn attached_trigger_market_brackets_move_by_cancel_and_replacement() {
    // A stop bracket below mark, entry not yet filled: stays TRIGGER_MARKET.
    let mut stop = order();
    stop.kind = OrderType::StopLoss;
    stop.side = OrderSide::Sell;
    stop.price = 90.0;
    stop.reduce_only = true;
    stop.client_order_id = None;
    stop.trigger_type = Some(StopTriggerType::MarkPrice);
    let mut h = Harness::new(Some((stop, "TRIGGER_MARKET")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(91.0),
        amount: None,
    });
    assert!(h.requests.is_empty());
    assert!(
        h.done[0]
            .as_ref()
            .unwrap_err()
            .contains("protected position")
    );

    // A take-profit bracket above mark, with the entry filled: like TS, the
    // replacement takes the type placement picks for an open position.
    let mut take = order();
    take.kind = OrderType::TakeProfit;
    take.side = OrderSide::Sell;
    take.price = 110.0;
    take.reduce_only = true;
    take.client_order_id = None;
    take.trigger_type = Some(StopTriggerType::MarkPrice);
    let mut h = Harness::new(Some((take, "TRIGGER_MARKET")));
    h.engine.store_mut().set_positions(vec![position()]);
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(112.0),
        amount: None,
    });
    cancel_stop(&mut h);
    assert!(h.body().contains("\"type\":\"TAKE_PROFIT_MARKET\""));
    assert!(h.body().contains("\"stopPrice\":112"));
    assert!(h.body().contains("\"reduceOnly\":true"), "{}", h.body());
    h.reply(r#"{"code":0,"data":{"order":{"orderId":"5","status":"NEW"}}}"#);
    assert_eq!(h.done[0].as_deref(), Ok(r#"["5"]"#));
}

#[test]
fn cancellation_missing_from_store_errors_before_any_write() {
    let mut h = Harness::new(None);
    h.engine.store_mut().set_orders(vec![order()]);
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["404".into()],
    });
    assert!(h.requests.is_empty());
    assert!(h.done[0].as_ref().unwrap_err().contains("404"));
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn a_failed_bracket_replacement_says_the_original_was_cancelled() {
    let mut stop = order();
    stop.kind = OrderType::StopLoss;
    stop.side = OrderSide::Sell;
    stop.price = 90.0;
    stop.reduce_only = true;
    stop.client_order_id = None;
    stop.trigger_type = Some(StopTriggerType::MarkPrice);
    let mut h = Harness::new(Some((stop, "TRIGGER_MARKET")));
    h.engine.store_mut().set_positions(vec![position()]);
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(91.0),
        amount: None,
    });
    cancel_stop(&mut h);
    h.reply(r#"{"code":101204,"msg":"insufficient margin"}"#);
    // EK1: a definite refusal puts the original back once at its old trigger (was
    // none, #3828); refused too, the position is unprotected and nothing more is sent.
    let restore: serde_json::Value = serde_json::from_str(h.body()).unwrap();
    assert_eq!(restore["stopPrice"].as_f64(), Some(90.0));
    h.reply(r#"{"code":101204,"msg":"insufficient margin"}"#);
    assert!(h.requests.is_empty());
    let error = h.done[0].as_ref().unwrap_err();
    assert!(
        error.contains("position is unprotected") && error.contains("BingX 101204"),
        "{error}"
    );
    assert_eq!(
        h.failures[0].outcome, None,
        "the cancel already took effect"
    );

    // A failed cancellation is not reported as a cancelled bracket.
    let mut stop = order();
    stop.kind = OrderType::StopLoss;
    stop.side = OrderSide::Sell;
    stop.price = 90.0;
    stop.client_order_id = None;
    stop.trigger_type = Some(StopTriggerType::MarkPrice);
    let mut h = Harness::new(Some((stop, "TRIGGER_MARKET")));
    h.engine.store_mut().set_positions(vec![position()]);
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(91.0),
        amount: None,
    });
    h.reply(r#"{"code":109500,"msg":"busy"}"#);
    assert!(!h.done[0].as_ref().unwrap_err().contains("original bracket"));
}

/// A stop above today's market maximum is replaced in parts. One part put back would
/// protect less than the original while claiming it unchanged, so none is.
#[test]
fn a_refused_split_replacement_reports_unprotected_instead_of_a_partial_put_back() {
    let mut stop = order();
    stop.kind = OrderType::StopLoss;
    stop.side = OrderSide::Sell;
    stop.price = 90.0;
    stop.reduce_only = true;
    stop.client_order_id = None;
    stop.trigger_type = Some(StopTriggerType::MarkPrice);
    let mut native = market();
    native.limits.amount.max = stop.amount / 2.0;
    let mut h = Harness::new(Some((stop, "TRIGGER_MARKET")));
    h.engine.store_mut().set_markets(vec![native]);
    h.engine.store_mut().set_positions(vec![position()]);
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(91.0),
        amount: None,
    });
    cancel_stop(&mut h);
    h.reply(r#"{"code":101204,"msg":"insufficient margin"}"#);
    assert!(h.requests.is_empty(), "{}", h.body());
    let error = h.done[0].as_ref().unwrap_err();
    assert!(error.contains("position is unprotected"), "{error}");
}

/// Without BingX's own copy of the order, the put-back keeps its type, and the result names
/// a size the market's step changed instead of calling the stop unchanged.
#[test]
fn a_put_back_without_a_snapshot_keeps_its_type_and_names_a_changed_size() {
    for (amount, sent, change) in [
        (1.0, 1.0, "."),
        (1.0004, 1.0, " with size 1 instead of 1.0004"),
    ] {
        let mut stop = order();
        stop.kind = OrderType::StopLoss;
        stop.side = OrderSide::Sell;
        stop.price = 90.0;
        (stop.amount, stop.remaining) = (amount, amount);
        stop.reduce_only = true;
        stop.client_order_id = None;
        stop.trigger_type = Some(StopTriggerType::MarkPrice);
        let mut h = Harness::new(Some((stop, "TRIGGER_MARKET")));
        h.engine.store_mut().set_positions(vec![position()]);
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(91.0),
            amount: None,
        });
        cancel_stop(&mut h);
        h.reply(r#"{"code":101204,"msg":"insufficient margin"}"#);
        let body: serde_json::Value = serde_json::from_str(h.body()).unwrap();
        assert_eq!(body["type"], "TRIGGER_MARKET", "{body}");
        assert_eq!(body["quantity"].as_f64(), Some(sent), "{body}");
        assert_eq!(body["stopPrice"].as_f64(), Some(90.0), "{body}");
        assert_eq!(body["reduceOnly"], true, "{body}");
        placed_stop(&mut h);
        let error = h.done[0].as_ref().unwrap_err();
        assert!(!error.contains("unchanged"), "{error}");
        assert!(
            error.contains("the old stop was put back as a new order"),
            "{error}"
        );
        assert_eq!(error.contains("instead of"), change != ".", "{error}");
        assert!(change == "." || error.contains(change), "{error}");
    }
}

#[test]
fn write_failures_are_classified_without_changing_their_text() {
    use safe_cex_engine::{ErrorKind, Outcome};
    for (body, kind, outcome) in [
        (
            r#"{"code":101204,"msg":"Insufficient margin"}"#,
            Some(ErrorKind::Rejected),
            Some(Outcome::Rejected),
        ),
        (
            r#"{"code":100410,"msg":"rate limited"}"#,
            Some(ErrorKind::RateLimited),
            Some(Outcome::Unknown),
        ),
        (
            r#"{"code":80012,"msg":"service unavailable"}"#,
            Some(ErrorKind::VenueUnavailable),
            Some(Outcome::Unknown),
        ),
        (
            r#"{"code":0,"msg":"","data":{"order":{}}}"#,
            Some(ErrorKind::Internal),
            Some(Outcome::Unknown),
        ),
        (
            "not json",
            Some(ErrorKind::Internal),
            Some(Outcome::Unknown),
        ),
        (
            r#"{"code":109500,"msg":"system busy"}"#,
            None,
            Some(Outcome::Unknown),
        ),
    ] {
        let mut h = Harness::new(None);
        h.place(vec![opts()]);
        h.reply(body);
        let [error] = h.failures.as_slice() else {
            panic!("{body}: {:?}", h.failures);
        };
        assert_eq!((error.kind, error.outcome), (kind, outcome), "{body}");
        assert_eq!(h.done, [Err(error.message.clone())], "text is unchanged");
    }
    let mut h = Harness::new(None);
    h.place(vec![opts()]);
    h.failed();
    assert_eq!(h.failures[0].outcome, Some(Outcome::Unknown));
    assert_eq!(h.failures[0].kind, Some(ErrorKind::Network));
}

fn assert_prior_placements_survive_failure(failure: u8) {
    use safe_cex_engine::{ErrorKind, Outcome};
    for acknowledged in 0..=2 {
        let mut h = Harness::new(None);
        h.place(vec![opts(), opts(), opts()]);
        let mut ids: Vec<_> = (0..acknowledged).map(|i| format!("accepted-{i}")).collect();
        for id in &ids {
            h.reply(&format!(r#"{{"code":0,"data":{{"orderId":"{id}"}}}}"#));
        }
        let failed_request = h.requests[0].id;
        match failure {
            0 => h.reply(r#"{"code":100400,"msg":"bad quantity"}"#),
            1 => h.failed(),
            _ => h.reply(r#"{"code":0,"data":{}}"#),
        }
        if failure == 0 {
            for index in acknowledged + 1..3 {
                let id = format!("later-{index}");
                accept_parity_payload(&mut h, &id);
                ids.push(id);
            }
        }
        assert_eq!(h.done.len(), 1);
        assert_eq!(h.failures.len(), 1);
        assert!(h.requests.is_empty());
        let error = &h.failures[0];
        let expected_outcome = match failure {
            0 => None,
            _ => Some(Outcome::Unknown),
        };
        assert_eq!(error.outcome, expected_outcome);
        if failure == 0 {
            assert_eq!(error.kind, Some(ErrorKind::InvalidInput));
            assert_eq!(error.venue_code.as_deref(), Some("100400"));
            assert_eq!(error.venue_message.as_deref(), Some("bad quantity"));
        } else if failure == 1 {
            assert_eq!(error.kind, Some(ErrorKind::Network));
        }
        if ids.is_empty() {
            assert!(error.partial.is_none(), "no accepted ID may be invented");
        } else {
            let partial = error
                .partial
                .as_ref()
                .expect("prior native IDs must survive");
            assert_eq!(partial.order_ids, ids);
            let legacy: serde_json::Value =
                serde_json::from_str(h.done[0].as_ref().unwrap_err()).unwrap();
            assert_eq!(legacy["partialOrderIds"], serde_json::json!(ids));
        }
        // A duplicate late acknowledgement cannot turn this failure into success.
        h.engine.handle(
            1_002.0,
            Event::HttpResponse {
                request: failed_request,
                response: Response {
                    status: 200,
                    headers: "",
                    body: r#"{"code":0,"data":{"orderId":"late"}}"#,
                },
            },
        );
        h.collect();
        assert_eq!(h.done.len(), 1);
        assert!(h.requests.is_empty());
    }
}

#[test]
fn partial_placement_rejection_keeps_prior_native_ids() {
    assert_prior_placements_survive_failure(0);
}

#[test]
fn partial_placement_transport_loss_keeps_prior_native_ids() {
    assert_prior_placements_survive_failure(1);
}

#[test]
fn partial_placement_malformed_ack_keeps_prior_native_ids() {
    assert_prior_placements_survive_failure(2);
}

#[test]
fn app_protective_payload_with_matching_trigger_price_places_like_price_only() {
    let app = |kind: &str, price: f64, trigger: Option<f64>| {
        let mut o: PlaceOrderOpts = serde_json::from_value(serde_json::json!({"symbol":"BTCUSDT","side":"sell","type":kind,"notional":180,"timeInForce":"GoodTillCancel","reduceOnly":true,"price":price,"amount":1})).unwrap();
        o.trigger_price = trigger;
        o
    };
    for (kind, price) in [("stop_market", 90.0), ("take_profit_market", 110.0)] {
        let mut sent = vec![];
        for trigger in [Some(price), None] {
            let mut h = Harness::new(None);
            h.engine.store_mut().set_positions(vec![position()]);
            h.place(vec![app(kind, price, trigger)]);
            assert_eq!(h.requests.len(), 1, "{kind}");
            let mut body: serde_json::Value = serde_json::from_str(h.body()).unwrap();
            body.as_object_mut().unwrap().remove("clientOrderId");
            sent.push((h.requests[0].url.clone(), body));
        }
        assert_eq!(sent[0].1["stopPrice"], price, "{kind}");
        assert_eq!(sent[0], sent[1], "{kind}");
    }
    let mut h = Harness::new(None);
    h.engine.store_mut().set_positions(vec![position()]);
    h.place(vec![app("stop_market", 90.0, Some(89.0))]);
    assert!(h.requests.is_empty());
    assert!(h.done[0].is_err());
}

#[test]
fn replacement_ids_prevent_a_signature_resend_even_without_cancellation_proof() {
    for data in [
        r#"{"newOrderId":"replacement"}"#,
        r#"{"newOrderResponse":{"orderId":"replacement"}}"#,
    ] {
        let mut h = Harness::new(Some((order(), "LIMIT")));
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(96.),
            amount: None,
        });
        h.reply(&format!(
            r#"{{"code":100001,"msg":"Signature verification failed","data":{data}}}"#
        ));
        assert!(
            h.requests.is_empty(),
            "replacement evidence must prevent a resend"
        );
        assert_eq!(
            h.failures[0].outcome,
            Some(safe_cex_engine::Outcome::Unknown)
        );
        assert_eq!(
            h.failures[0].partial.as_ref().unwrap().order_ids,
            ["replacement"]
        );
        assert_eq!(
            h.engine.store().order(&order().id).unwrap().status,
            OrderStatus::Open
        );
    }
}

#[test]
fn duplicate_entry_cannot_run_native_freshness_effects_or_replace_the_live_job() {
    let mut h = Harness::new(None);
    h.place(vec![opts()]);
    assert_eq!(h.engine.venue().admitted_entries, 1);
    let request = h.requests[0].id;
    h.place(vec![opts()]);
    assert_eq!(h.engine.venue().admitted_entries, 1);
    assert_eq!(h.requests.len(), 1);
    assert_eq!(h.requests[0].id, request);
    h.reply(r#"{"code":0,"data":{"orderId":"original"}}"#);
    assert_eq!(h.done.iter().filter(|r| r.is_ok()).count(), 1);
}

#[test]
fn rejected_entry_cannot_run_native_freshness_effects_or_start_a_write() {
    let mut h = Harness::new(None);
    h.command(Command::FetchLeverage {
        command: 99,
        symbol: "BTCUSDT".into(),
    });
    h.place(vec![opts()]);
    assert_eq!(h.engine.venue().admitted_entries, 0);
    assert!(h.requests.is_empty());
    assert_eq!(h.failures.len(), 1);
    assert!(h.failures[0].message.contains("request queue is full"));
}

fn split_order(amount: f64) -> PlaceOrderOpts {
    serde_json::from_value(serde_json::json!({
        "symbol": "BTCUSDT", "type": "market", "side": "buy", "amount": amount
    }))
    .unwrap()
}

#[test]
fn native_maximum_split_streams_every_lot_and_returns_every_accepted_id() {
    // 10,000 lots of the market's 10.0 maximum: native `split()`'s exact bound.
    let mut h = Harness::new(None);
    h.place(vec![split_order(100_000.)]);
    for lot in 0..10_000 {
        assert_eq!(
            h.requests.len(),
            1,
            "lot {lot}: one native write at a time: {:?}",
            h.failures
        );
        let body: serde_json::Value = serde_json::from_str(h.body()).unwrap();
        assert_eq!(body["quantity"].as_f64(), Some(10.0), "lot {lot}");
        assert!(
            h.done.is_empty(),
            "lot {lot}: the command is still streaming"
        );
        h.reply(&format!(r#"{{"code":0,"data":{{"orderId":"{lot}"}}}}"#));
    }
    assert!(h.requests.is_empty());
    let ids: Vec<String> = serde_json::from_str(h.done[0].as_ref().unwrap()).unwrap();
    assert_eq!(
        ids,
        (0..10_000).map(|id| id.to_string()).collect::<Vec<_>>()
    );
}

#[test]
fn mid_split_signature_refusal_keeps_accepted_ids_without_resending() {
    use safe_cex_engine::ErrorKind;
    let mut h = Harness::new(None);
    h.place(vec![split_order(30.)]);
    h.reply(r#"{"code":0,"data":{"orderId":"lot-0"}}"#);
    h.reply(r#"{"code":100001,"msg":"Signature verification failed"}"#);
    assert_eq!(accept_parity_payload(&mut h, "lot-2")["quantity"], 10.);
    assert!(h.requests.is_empty());
    let [error] = h.failures.as_slice() else {
        panic!("{:?}", h.failures);
    };
    assert_eq!(
        (error.kind, error.outcome),
        (Some(ErrorKind::AuthInvalid), None)
    );
    assert_eq!(
        error.partial.as_ref().unwrap().order_ids,
        ["lot-0", "lot-2"]
    );
}

/// cancelReplace runs STOP_ON_FAILURE, so a refusal may follow the cancel: native
/// leaves its outcome unset, and no refusal on this path grants a resend.
fn assert_refused_replace_has_no_outcome(body: &str, kind: Option<safe_cex_engine::ErrorKind>) {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.),
        amount: None,
    });
    h.reply(body);
    assert!(
        h.requests.is_empty(),
        "{body}: no resend and no further call"
    );
    let [error] = h.failures.as_slice() else {
        panic!("{body}: {:?}", h.failures);
    };
    assert_eq!((error.kind, error.outcome), (kind, None), "{body}");
    assert!(
        error
            .partial
            .as_ref()
            .is_none_or(|p| p.order_ids.is_empty()),
        "{body}: no accepted ID may be invented"
    );
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Open,
        "{body}: the original stays until a read proves otherwise"
    );
}

#[test]
fn refused_cancel_replace_has_no_outcome() {
    assert_refused_replace_has_no_outcome(
        r#"{"code":100400,"msg":"invalid parameter"}"#,
        Some(safe_cex_engine::ErrorKind::InvalidInput),
    );
}

#[test]
fn signature_refused_cancel_replace_has_no_outcome_and_no_resend() {
    assert_refused_replace_has_no_outcome(
        r#"{"code":100001,"msg":"Signature verification failed"}"#,
        Some(safe_cex_engine::ErrorKind::AuthInvalid),
    );
}

fn cheap_limit(reduce_only: bool) -> PlaceOrderOpts {
    serde_json::from_value(serde_json::json!({
        "symbol": "BTCUSDT", "type": "limit", "side": "sell", "amount": 1.0, "price": 1.0, "reduceOnly": reduce_only
    }))
    .unwrap()
}

#[test]
fn an_order_below_the_venue_minimum_value_is_refused_here_but_a_close_is_not() {
    let mut h = Harness::new(None);
    h.place(vec![cheap_limit(false)]);
    assert!(h.requests.is_empty());
    assert!(
        format!("{:?}", (&h.failures, &h.done)).contains("below the BingX minimum of 2 USDT"),
        "{:?}",
        (&h.failures, &h.done)
    );

    let mut h = Harness::new(None);
    h.place(vec![cheap_limit(true)]);
    assert_eq!(h.requests.len(), 1, "{:?}", h.failures);
}

#[test]
fn a_limit_replace_that_cancels_and_refuses_says_the_order_is_gone() {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    h.reply(r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"FAILED"}}"#);
    let [error] = h.failures.as_slice() else {
        panic!("{:?}", h.failures);
    };
    // TEAL-32: the venue said exactly what happened; the generic Unknown text hid it.
    assert_eq!(
        error.message,
        "Your BTCUSDT order was cancelled and its replacement was declined"
    );
    assert_replacement_refused(&h);
}

/// BingX named both results: the cancel applied and nothing was placed. The command as a whole
/// is not `Rejected`, since the original is gone; its replacement leg is, and nothing is Unknown.
fn assert_replacement_refused(h: &Harness) {
    use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};
    let [error] = h.failures.as_slice() else {
        panic!("{:?}", h.failures);
    };
    assert_eq!(
        (error.kind, error.outcome),
        (Some(safe_cex_engine::ErrorKind::Rejected), None),
        "{error:?}"
    );
    // Hosts read any accepted ID as an effect that may still be live.
    assert!(
        error
            .partial
            .as_ref()
            .is_none_or(|p| p.order_ids.is_empty()),
        "{error:?}"
    );
    let rows = error.elements.as_ref().expect("both halves are reported");
    assert!(
        matches!(&rows[0].result, ElementResult::Applied { effect: AppliedEffect::Cancel, target_order_id: Some(id), .. } if *id == order().id),
        "{rows:?}"
    );
    assert!(
        matches!(&rows[1].result, ElementResult::NotSent { error: Some(error) } if error.outcome == Some(safe_cex_engine::Outcome::Rejected)),
        "{rows:?}"
    );
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Canceled
    );
    assert!(h.requests.is_empty(), "no resend and no put-back");
}

fn replaced_with(reply: serde_json::Value) -> Harness {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    h.reply(&reply.to_string());
    h
}

#[test]
fn a_limit_replace_bingx_declined_is_refused_with_its_own_reason() {
    const LIMIT: &str = "The number of your pending orders has reached the upper limit";
    let id: u64 = order().id.parse().unwrap();
    for reply in [
        serde_json::json!({"code":0,"data":{"cancelResult":"SUCCESS","cancelOrderId":id,"newOrderResult":"FAILED","newOrderId":0,"replaceMsg":LIMIT}}),
        serde_json::json!({"code":0,"data":{"cancelResult":"true","replaceResult":"false","replaceMsg":LIMIT}}),
        serde_json::json!({"code":101419,"msg":LIMIT,"data":{"cancelResult":"SUCCESS","newOrderResult":"FAILED"}}),
        // The new order's reason outranks the cancel's, and a refusing code's own text both.
        serde_json::json!({"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"FAILED","cancelMsg":LIMIT}}),
        serde_json::json!({"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"FAILED","cancelMsg":"other","replaceMsg":LIMIT}}),
        serde_json::json!({"code":101419,"msg":LIMIT,"data":{"cancelResult":"SUCCESS","newOrderResult":"FAILED","replaceMsg":"other"}}),
    ] {
        let h = replaced_with(reply.clone());
        assert_replacement_refused(&h);
        assert_eq!(
            h.failures[0].message,
            format!("Your BTCUSDT order was cancelled and its replacement was declined: {LIMIT}"),
            "{reply}"
        );
        assert_eq!(h.failures[0].venue_message.as_deref(), Some(LIMIT));
    }
}

/// Anything short of both results named without contradiction stays Unknown and never says declined.
#[test]
fn a_limit_replace_with_a_contradictory_or_unread_result_stays_unknown() {
    for data in [
        serde_json::json!({"cancelResult":"SUCCESS","newOrderResult":"PENDING"}),
        serde_json::json!({"cancelResult":"SUCCESS","newOrderResult":"FAILED","newOrderId":777}),
        serde_json::json!({"cancelResult":"SUCCESS","newOrderResult":"FAILED","newOrderResponse":{"orderId":777}}),
        serde_json::json!({"cancelResult":"SUCCESS","newOrderResult":"FAILED","replaceResult":"PENDING"}),
        serde_json::json!({"cancelResult":"SUCCESS","newOrderResult":"FAILED","cancelOrderId":777}),
        serde_json::json!({"cancelResult":"SUCCESS","newOrderResult":"FAILED","replaceMsg":"duplicate clientOrderId"}),
    ] {
        let h = replaced_with(serde_json::json!({"code":0,"data":data}));
        let [error] = h.failures.as_slice() else {
            panic!("{data}: {:?}", h.failures);
        };
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{data}"
        );
        assert_eq!(
            error.message,
            safe_cex_engine::error::order_gone_text("BTCUSDT", true),
            "{data}"
        );
    }
}

/// A busy, internal or unlisted code is no refusal, even beside a named failure.
#[test]
fn a_limit_replace_failed_under_an_unlisted_code_stays_unknown_and_rereads() {
    for code in [109500, 100500, 987654] {
        let h = replaced_with(
            serde_json::json!({"code":code,"msg":"system busy","data":{"cancelResult":"SUCCESS","newOrderResult":"FAILED"}}),
        );
        let [error] = h.failures.as_slice() else {
            panic!("{code}: {:?}", h.failures);
        };
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{code}"
        );
        assert_eq!(
            error.message,
            safe_cex_engine::error::order_gone_text("BTCUSDT", true),
            "{code}"
        );
        assert!(h.engine.venue().reconciles > 0, "{code}: no orders re-read");
        assert!(h.requests.is_empty(), "{code}: no resend and no put-back");
    }
}

/// Without a confirmed cancel the original may still rest, whatever became of the new order.
#[test]
fn a_limit_replace_without_a_confirmed_cancel_stays_unknown_and_keeps_the_original() {
    for data in [
        serde_json::json!({"cancelResult":"FAILED","newOrderResult":"FAILED"}),
        serde_json::json!({"cancelResult":"false","replaceResult":"false"}),
        serde_json::json!({"cancelResult":"","newOrderResult":"FAILED"}),
        serde_json::json!({"newOrderResult":"FAILED"}),
    ] {
        let h = replaced_with(serde_json::json!({"code":0,"data":data}));
        let [error] = h.failures.as_slice() else {
            panic!("{data}: {:?}", h.failures);
        };
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{data}"
        );
        assert!(!error.message.contains("declined"), "{data}: {error:?}");
        assert_eq!(
            h.engine.store().order(&order().id).unwrap().status,
            OrderStatus::Open,
            "{data}"
        );
        assert!(h.engine.venue().reconciles > 0, "{data}: no orders re-read");
        assert!(h.requests.is_empty(), "{data}: no resend and no put-back");
    }
}

#[test]
fn a_limit_replace_that_cancels_without_a_placement_result_says_the_order_is_gone() {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    h.reply(r#"{"code":0,"data":{"cancelResult":"SUCCESS"}}"#);
    let [error] = h.failures.as_slice() else {
        panic!("{:?}", h.failures);
    };
    assert_eq!(
        error.message,
        safe_cex_engine::error::order_gone_text("BTCUSDT", true)
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
}

/// TEAL-32: STOP_ON_FAILURE stops only on a failed cancel, so a backend refusal of the
/// whole request may follow the cancel. The user must hear the original may be gone.
#[test]
fn a_refused_limit_replace_says_the_original_may_have_been_cancelled() {
    for body in [
        r#"{"code":101211,"msg":"order price exceeds the allowed range"}"#,
        r#"{"code":101202,"msg":"order value below minimum"}"#,
        r#"{"code":101204,"msg":"insufficient margin"}"#,
        r#"{"code":109999,"msg":"unlisted"}"#,
    ] {
        let mut h = Harness::new(Some((order(), "LIMIT")));
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(96.0),
            amount: None,
        });
        h.reply(body);
        assert!(h.requests.is_empty(), "{body}: no resend and no put-back");
        let [error] = h.failures.as_slice() else {
            panic!("{body}: {:?}", h.failures);
        };
        assert!(
            error
                .message
                .starts_with("Your BTCUSDT order may have been cancelled")
                && error
                    .message
                    .ends_with("Check your open orders before trying again."),
            "{body}: {}",
            error.message
        );
    }
}

/// Review B #3926: a refusal that may follow the cancel is Unknown, and the orders are
/// re-read, whether or not the code table lists it as a definite refusal.
#[test]
fn a_refused_limit_replace_that_may_have_cancelled_is_unknown() {
    for body in [
        r#"{"code":101204,"msg":"insufficient margin"}"#,
        r#"{"code":101211,"msg":"order price exceeds the allowed range"}"#,
        r#"{"code":101212,"msg":"insufficient available balance"}"#,
        r#"{"code":101253,"msg":"insufficient margin"}"#,
        r#"{"code":109400,"msg":"invalid parameter"}"#,
    ] {
        let mut h = Harness::new(Some((order(), "LIMIT")));
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(96.0),
            amount: None,
        });
        h.reply(body);
        assert!(h.requests.is_empty(), "{body}: no resend and no put-back");
        let [error] = h.failures.as_slice() else {
            panic!("{body}: {:?}", h.failures)
        };
        assert!(
            error.message.contains("may have been cancelled"),
            "{body}: {error:?}"
        );
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{body}: {error:?}"
        );
        assert!(h.engine.venue().reconciles > 0, "{body}: no orders re-read");
    }
}

/// The live string-boolean reply names a refused replacement with `replaceResult`.
#[test]
fn a_string_boolean_declined_replacement_says_it_was_declined() {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    h.reply(r#"{"code":0,"data":{"cancelResult":"true","replaceResult":"false","replaceMsg":"price out of range"}}"#);
    let [error] = h.failures.as_slice() else {
        panic!("{:?}", h.failures);
    };
    assert_eq!(
        error.message,
        "Your BTCUSDT order was cancelled and its replacement was declined: price out of range"
    );
    assert_replacement_refused(&h);
}

/// A stale timestamp is refused before processing, so it claims no cancellation.
#[test]
fn a_timestamp_refused_limit_replace_does_not_claim_a_cancellation() {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    h.reply(r#"{"code":109400,"msg":"timestamp is invalid","data":{}}"#);
    let error = h
        .failures
        .first()
        .expect("a timestamp refusal fails the amend");
    assert!(
        !error.message.contains("may have been cancelled"),
        "{}",
        error.message
    );
    assert_ne!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
}

/// BingX's gateway answers its common codes before the backend runs the cancel.
#[test]
fn a_gateway_refused_limit_replace_does_not_claim_a_cancellation() {
    for body in [
        r#"{"code":100001,"msg":"Signature verification failed"}"#,
        r#"{"code":100419,"msg":"ip not in whitelist"}"#,
        r#"{"code":109421,"msg":"order not exist"}"#,
    ] {
        let mut h = Harness::new(Some((order(), "LIMIT")));
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(96.0),
            amount: None,
        });
        h.reply(body);
        let [error] = h.failures.as_slice() else {
            panic!("{body}: {:?}", h.failures);
        };
        assert!(
            !error.message.contains("may have been cancelled")
                && !error.message.contains("order was cancelled"),
            "{body}: {}",
            error.message
        );
    }
}

/// TEAL-32: a price move below tradeMinUSDT would cancel the original before BingX
/// refuses its replacement, so it is refused before anything is sent.
#[test]
fn a_limit_price_move_below_the_minimum_value_is_refused_before_cancelling() {
    let mut h = Harness::new(Some((order(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(1.9),
        amount: None,
    });
    assert!(h.requests.is_empty());
    let [error] = h.failures.as_slice() else {
        panic!("{:?}", h.failures);
    };
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert!(
        error.message.contains("below the BingX minimum of 2 USDT"),
        "{}",
        error.message
    );
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Open
    );

    let mut h = Harness::new(Some((order(), "LIMIT")));
    // Keep 2.0 inside the tradingRules band so only the minimum is under test.
    h.quote(Some(2.0), None);
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(2.0),
        amount: None,
    });
    assert_eq!(h.requests.len(), 1, "at the minimum it is sent");
}

#[test]
fn a_limit_price_move_outside_the_quantity_limits_is_refused_before_cancelling() {
    for amount in [20.0, 0.0005] {
        let mut o = order();
        o.amount = amount;
        o.remaining = amount;
        let mut h = Harness::new(Some((o, "LIMIT")));
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(96.0),
            amount: None,
        });
        assert!(h.requests.is_empty(), "{amount}");
        let [error] = h.failures.as_slice() else {
            panic!("{amount}: {:?}", h.failures);
        };
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
        assert!(
            error.message.contains("quantity"),
            "{amount}: {}",
            error.message
        );
    }
}

fn moved_stop() -> Harness {
    let mut stop = order();
    stop.kind = OrderType::StopLoss;
    stop.side = OrderSide::Sell;
    stop.price = 90.0;
    stop.reduce_only = true;
    stop.client_order_id = None;
    stop.trigger_type = Some(StopTriggerType::MarkPrice);
    let mut h = Harness::new(Some((stop, "TRIGGER_MARKET")));
    h.engine.store_mut().set_positions(vec![position()]);
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(91.0),
        amount: None,
    });
    cancel_stop(&mut h);
    h
}

#[test]
fn a_moved_stop_whose_replacement_is_lost_says_the_position_may_have_no_stop() {
    let mut h = moved_stop();
    h.failed();
    let error = h.done[0].as_ref().unwrap_err();
    assert!(
        error.contains("confirm") && error.to_ascii_lowercase().contains("open orders"),
        "{error}"
    );
}

#[test]
fn a_moved_stop_whose_replacement_answer_is_unclear_does_not_claim_no_stop() {
    for body in [r#"{"code":110500,"msg":"busy"}"#, "not json"] {
        let mut h = moved_stop();
        h.reply(body);
        let error = h.done[0].as_ref().unwrap_err();
        assert!(
            error.contains("confirm") && error.to_ascii_lowercase().contains("open orders"),
            "{body}: {error}"
        );
    }
}

#[test]
fn a_refused_bracket_says_the_entry_was_placed() {
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        stop_loss: Some(90.0),
        ..opts()
    }]);
    h.reply(r#"{"code":0,"data":{"order":{"orderId":9223372036854775806}}}"#);
    h.reply(r#"{"code":110411,"msg":"stop price on the wrong side"}"#);
    let error = format!("{:?}", (&h.failures, &h.done));
    assert!(error.contains("entry was placed"), "{error}");
    assert!(error.contains("BingX 110411"), "{error}");
}

#[test]
fn a_close_below_the_market_minimum_is_sent_but_an_open_is_not() {
    let dust = |reduce_only: bool| -> PlaceOrderOpts {
        serde_json::from_value(serde_json::json!({
            "symbol": "BTCUSDT", "type": "limit", "side": "sell", "amount": 0.005,
            "price": 100000.0, "reduceOnly": reduce_only,
        }))
        .unwrap()
    };
    let harness = || {
        let mut h = Harness::new(None);
        let mut market = market();
        market.limits.amount.min = 0.01;
        h.engine.store_mut().set_markets(vec![market]);
        h
    };
    let mut h = harness();
    h.place(vec![dust(false)]);
    assert!(h.requests.is_empty(), "{:?}", h.requests.len());
    let mut h = harness();
    h.place(vec![dust(true)]);
    assert_eq!(h.requests.len(), 1, "{:?}", (&h.failures, &h.done));
}

#[test]
fn a_price_move_on_a_working_order_sends_no_status_restriction() {
    for status in ["WORKING", "OPEN"] {
        let mut h = Harness::with_status(Some((order(), "LIMIT")), status);
        h.command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(96.0),
            amount: None,
        });
        assert!(
            !h.body().contains("cancelRestrictions"),
            "{status}: {}",
            h.body()
        );
    }
}

#[test]
fn a_duplicate_client_order_id_is_unknown_not_refused() {
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        client_order_id: Some("again".into()),
        ..opts()
    }]);
    h.reply(r#"{"code":101400,"msg":"duplicate clientOrderID"}"#);
    assert_ne!(
        h.failures[0].outcome,
        Some(safe_cex_engine::Outcome::Rejected),
        "{:?}",
        h.failures
    );
    let mut h = Harness::new(None);
    h.place(vec![opts()]);
    h.reply(r#"{"code":101400,"msg":"quantity is invalid"}"#);
    assert_eq!(
        h.failures[0].outcome,
        Some(safe_cex_engine::Outcome::Rejected),
        "{:?}",
        h.failures
    );
}

fn protected_limit() -> Order {
    let mut o = order();
    o.stop_loss = Some(90.0);
    o.take_profit = Some(110.0);
    o
}

/// As legacy: a size change on a limit with TP/SL is a native amend, which keeps them.
#[test]
fn a_size_change_on_a_limit_with_tp_sl_is_amended() {
    let mut h = Harness::new(Some((protected_limit(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: None,
        amount: Some(order().amount * 2.0),
    });
    assert_eq!(h.requests.len(), 1, "{:?}", (&h.failures, &h.done));
    assert!(
        h.requests[0].url.contains("/trade/amend"),
        "{}",
        h.requests[0].url
    );
}

/// As legacy: a price move would drop the TP/SL, so it is refused with what to do instead.
#[test]
fn a_price_move_on_a_limit_with_tp_sl_says_what_to_do() {
    let mut h = Harness::new(Some((protected_limit(), "LIMIT")));
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(96.0),
        amount: None,
    });
    assert!(h.requests.is_empty());
    let error = h.done[0].as_ref().unwrap_err();
    assert!(
        error.contains("without dropping its TP/SL") && error.contains("Cancel it"),
        "{error}"
    );
}

#[test]
fn an_edited_standalone_stop_preserves_its_original_closing_authority_on_the_wire() {
    for (kind, native, price) in [
        (OrderType::StopLoss, "STOP_MARKET", 91.0),
        (OrderType::TakeProfit, "TAKE_PROFIT_MARKET", 111.0),
    ] {
        for full in [false, true] {
            let mut original = order();
            original.kind = kind;
            original.side = OrderSide::Sell;
            original.price = if kind == OrderType::StopLoss {
                90.0
            } else {
                110.0
            };
            original.reduce_only = !full;
            original.close = Some(full);
            original.client_order_id = None;
            original.trigger_type = Some(StopTriggerType::MarkPrice);
            let mut h = Harness::new(Some((original.clone(), native)));
            h.engine.store_mut().set_positions(vec![position()]);
            h.command(Command::AmendOrder {
                command: 1,
                id: original.id.clone(),
                price: Some(price),
                amount: None,
            });
            assert_eq!(h.requests.len(), 1, "{native}: {:?}", h.done);
            h.reply(
                &serde_json::json!({"code":0,"data":{"orderId":original.id,"status":"CANCELED","executedQty":"0"}})
                    .to_string(),
            );
            let wire: serde_json::Value = serde_json::from_str(h.body()).unwrap();
            assert_eq!(wire["type"], native);
            if full {
                assert_eq!(wire["closePosition"], "true");
                assert!(wire.get("reduceOnly").is_none());
            } else {
                assert_eq!(
                    wire["reduceOnly"], true,
                    "{native} closing flag was lost: {wire}"
                );
            }
        }
    }
}

fn guarded_stop(native: bool) -> Harness {
    let mut stop = order();
    stop.kind = OrderType::StopLoss;
    stop.side = OrderSide::Sell;
    stop.price = 90.0;
    stop.reduce_only = true;
    stop.close = Some(false);
    stop.client_order_id = None;
    stop.trigger_type = Some(StopTriggerType::MarkPrice);
    let original = native.then(|| {
        serde_json::from_value::<trading::protection::Original>(serde_json::json!({
            "symbol":"BTC-USDT", "side":"SELL", "positionSide":"BOTH", "type":"STOP_MARKET",
            "quantity":stop.amount, "stopPrice":90, "workingType":"MARK_PRICE", "reduceOnly":true,
            "stopGuaranteed":false, "priceProtect":true,
        }))
        .unwrap()
    });
    let mut h = Harness::with_original(Some((stop, "STOP_MARKET")), "NEW", original);
    h.engine.store_mut().set_positions(vec![position()]);
    h
}
fn edit_stop(h: &mut Harness) {
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: Some(91.0),
        amount: None,
    });
}
fn cancel_stop(h: &mut Harness) {
    h.reply(&serde_json::json!({"code":0,"data":{"orderId":order().id,"status":"CANCELED","executedQty":"0"}}).to_string());
}

/// A guarded edit is cancel, confirm, place (#3828): never native cancelReplace.
fn assert_stop_cancel_request(h: &Harness) {
    assert_eq!(h.requests.len(), 1, "{:?}", h.done);
    assert_eq!(h.requests[0].method, safe_cex_engine::Method::Delete);
    assert!(
        h.requests[0].url.contains("/trade/order?"),
        "{}",
        h.requests[0].url
    );
    assert!(
        h.requests[0]
            .url
            .contains(&format!("orderId={}", order().id)),
        "{}",
        h.requests[0].url
    );
}
fn placed_stop(h: &mut Harness) {
    h.reply(r#"{"code":0,"data":{"order":{"orderId":"555","symbol":"BTC-USDT","side":"SELL","type":"STOP_MARKET","status":"NEW"}}}"#);
}

#[test]
fn proven_standalone_stops_cancel_confirm_then_place_preserving_the_closing_flags() {
    let mut h = guarded_stop(true);
    edit_stop(&mut h);
    assert_stop_cancel_request(&h);
    cancel_stop(&mut h);
    assert_eq!(h.requests.len(), 1, "{:?}", h.done);
    assert!(h.requests[0].url.ends_with("/trade/order"));
    let wire: serde_json::Value = serde_json::from_str(h.body()).unwrap();
    assert_eq!(wire["type"], "STOP_MARKET");
    assert_eq!(wire["reduceOnly"], true);
    assert_eq!(wire["stopPrice"], 91.0);
    assert_eq!(wire["workingType"], "MARK_PRICE");
    for absent in ["cancelOrderId", "cancelReplaceMode", "cancelRestrictions"] {
        assert!(wire.get(absent).is_none(), "{absent} in {wire}");
    }
    placed_stop(&mut h);
    assert!(h.requests.is_empty());
    assert!(
        h.done[0].as_ref().is_ok_and(|ids| ids.contains("555")),
        "{:?}",
        h.done
    );
}

#[test]
fn a_refused_stop_cancel_places_nothing_and_leaves_the_stop() {
    for body in [
        r#"{"code":109421,"msg":"order not exist"}"#,
        r#"{"code":110411,"msg":"order cannot be cancelled"}"#,
    ] {
        refused_stop_cancel(body);
    }
}
fn refused_stop_cancel(body: &str) {
    let mut h = guarded_stop(true);
    edit_stop(&mut h);
    assert_stop_cancel_request(&h);
    h.reply(body);
    assert!(h.requests.is_empty(), "a refused cancel must not place");
    assert!(h.done[0].is_err(), "{:?}", h.done);
    assert_ne!(
        h.failures[0].protection,
        Some(safe_cex_engine::error::Protection::Unprotected),
        "the stop was never cancelled: {:?}",
        h.failures
    );
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn an_unconfirmed_stop_cancel_is_unknown_and_places_nothing() {
    for (status, body) in [
        (200, r#"{"code":0,"data":{}}"#),
        (
            200,
            r#"{"code":0,"data":{"orderId":"another-order","status":"CANCELED","executedQty":"0"}}"#,
        ),
        (500, r#"{"msg":"upstream"}"#),
    ] {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        h.reply_status(status, body);
        assert!(
            h.requests.is_empty(),
            "{status}/{body}: no place, no resend"
        );
        assert_eq!(
            h.failures[0].outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{status}/{body}: {:?}",
            h.failures
        );
        assert!(
            h.failures[0]
                .message
                .to_ascii_lowercase()
                .contains("open orders")
                || h.failures[0].message.contains("check protection"),
            "{status}/{body}: {:?}",
            h.failures
        );
    }
}

#[test]
fn a_refused_placement_after_a_confirmed_cancel_reports_unprotected() {
    let mut h = guarded_stop(true);
    edit_stop(&mut h);
    cancel_stop(&mut h);
    h.reply(r#"{"code":110411,"msg":"would immediately trigger"}"#);
    // EK1: the original is put back once (was none, #3828); refused too, nothing more.
    assert_eq!(h.requests.len(), 1, "one put-back");
    assert_eq!(h.requests[0].method, safe_cex_engine::Method::Post);
    h.reply(r#"{"code":110411,"msg":"would immediately trigger"}"#);
    assert!(h.requests.is_empty(), "the put-back is never resent");
    assert!(
        h.failures[0].message.contains("putting it back failed too"),
        "{:?}",
        h.failures
    );
    let error = &h.failures[0];
    assert_eq!(
        error.protection,
        Some(safe_cex_engine::error::Protection::Unprotected),
        "{error:?}"
    );
    assert!(error.message.contains("is unprotected"), "{error:?}");
    assert!(error.message.contains("re-place protection"), "{error:?}");
}

#[test]
fn an_unknown_placement_after_a_confirmed_cancel_is_unknown_and_never_resent() {
    for (status, body) in [(500, r#"{"msg":"upstream"}"#), (408, "")] {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        cancel_stop(&mut h);
        h.reply_status(status, body);
        assert!(h.requests.is_empty(), "{status}: never resent or put back");
        assert_eq!(
            h.failures[0].outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{status}: {:?}",
            h.failures
        );
    }
}

/// A rate limit is no proof that BingX refused the replacement: nothing goes back.
#[test]
fn a_rate_limited_replacement_is_unknown_and_puts_nothing_back() {
    for (status, body) in [
        (429, r#"{"code":110411,"msg":"would immediately trigger"}"#),
        (429, ""),
        (200, r#"{"code":100410,"msg":"rate limited"}"#),
    ] {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        cancel_stop(&mut h);
        h.reply_status(status, body);
        assert!(h.requests.is_empty(), "{status}/{body}: no put-back");
        let error = &h.failures[0];
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{status}/{body}: {error:?}"
        );
        assert_eq!(error.protection, None, "{status}/{body}: {error:?}");
    }
}

/// "Not open" to the move's cancel never says cancelled with nothing filled (TEAL-1361): no
/// replacement goes out, so there is nothing to put back either.
#[test]
fn a_gone_answer_to_a_moves_cancel_places_and_puts_back_nothing() {
    for body in [
        r#"{"code":109425,"msg":"symbol not exist","data":{}}"#,
        r#"{"code":80016,"msg":"order does not exist"}"#,
        r#"{"code":109421,"msg":"order not exist"}"#,
    ] {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        h.reply(body);
        assert!(h.requests.is_empty(), "{body}: {:?}", h.requests);
        let error = &h.failures[0];
        assert_eq!(error.protection, None, "{body}: {error:?}");
        assert!(
            !error.message.contains("put back") && !error.message.contains("unprotected"),
            "{body}: {}",
            error.message
        );
    }
}

/// The put-back may be resting after an unclear answer: it is never resent, and the
/// result claims neither that it landed nor that the position is unprotected.
#[test]
fn an_unclear_put_back_is_unknown_and_never_resent() {
    for (status, body) in [
        (Some(500), r#"{"msg":"upstream"}"#),
        (Some(408), ""),
        (Some(429), ""),
        (Some(200), r#"{"code":0,"data":{}}"#),
        (None, ""),
    ] {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        cancel_stop(&mut h);
        h.reply(r#"{"code":110411,"msg":"would immediately trigger"}"#);
        assert_eq!(h.requests.len(), 1, "one put-back");
        assert!(h.body().contains("\"stopPrice\":90"), "{}", h.body());
        match status {
            Some(status) => h.reply_status(status, body),
            None => h.failed(),
        }
        assert!(h.requests.is_empty(), "{status:?}/{body}: never resent");
        let error = &h.failures[0];
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{status:?}/{body}: {error:?}"
        );
        assert_eq!(error.protection, None, "{status:?}/{body}: {error:?}");
        assert!(
            error.message.contains("check protection")
                && !error.message.contains("putting it back failed")
                && !error.message.contains("was put back"),
            "{status:?}/{body}: {error:?}"
        );
    }
}

/// The replacement's ACK must prove a NEW order on the edited symbol.
fn guarded_replacement_ack(h: &mut Harness, body: &str) {
    h.reply(body);
    assert!(h.requests.is_empty(), "{body}: nothing more is sent");
}

#[test]
fn a_replacement_ack_naming_the_cancelled_original_or_a_foreign_symbol_is_unknown() {
    let stale = format!(
        r#"{{"code":0,"data":{{"order":{{"orderId":"{}","symbol":"BTC-USDT","status":"NEW"}}}}}}"#,
        order().id
    );
    let foreign =
        r#"{"code":0,"data":{"order":{"orderId":"777","symbol":"ETH-USDT","status":"NEW"}}}"#;
    for body in [stale.as_str(), foreign] {
        for limit in [false, true] {
            let mut h = if limit {
                let mut h = closing_limit();
                cancel_limit(&mut h);
                h
            } else {
                let mut h = guarded_stop(true);
                edit_stop(&mut h);
                cancel_stop(&mut h);
                h
            };
            guarded_replacement_ack(&mut h, body);
            assert!(h.done[0].is_err(), "limit={limit} {body}: {:?}", h.done);
            assert_eq!(
                h.failures[0].outcome,
                Some(safe_cex_engine::Outcome::Unknown),
                "limit={limit} {body}: {:?}",
                h.failures
            );
        }
    }
}

#[test]
fn a_fresh_replacement_ack_on_the_edited_or_an_omitted_symbol_succeeds() {
    for body in [
        r#"{"code":0,"data":{"order":{"orderId":"777","symbol":"BTC-USDT","status":"FILLED"}}}"#,
        r#"{"code":0,"data":{"order":{"orderId":"777","status":"NEW"}}}"#,
    ] {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        cancel_stop(&mut h);
        guarded_replacement_ack(&mut h, body);
        assert_eq!(h.done[0].as_ref().unwrap(), "[\"777\"]", "{body}");
    }
}

#[test]
fn a_fill_learned_after_the_cancel_proof_vetoes_the_replacement_claim() {
    for limit in [false, true] {
        let mut h = if limit {
            closing_limit()
        } else {
            let mut h = guarded_stop(true);
            edit_stop(&mut h);
            h
        };
        // Handle the proven cancel, but learn of a fill before the replacement is claimed.
        let id = h.requests.remove(0).id;
        h.now += 1.;
        let proof = serde_json::json!({"code":0,"data":{"orderId":order().id,"status":"CANCELED","executedQty":"0"}}).to_string();
        h.engine.handle(
            h.now,
            Event::HttpResponse {
                request: id,
                response: Response {
                    status: 200,
                    headers: "",
                    body: &proof,
                },
            },
        );
        h.engine.store_mut().update_order(&order().id, |o| {
            o.filled = 0.25;
            o.remaining = o.amount - 0.25;
        });
        h.collect();
        assert!(
            h.requests.is_empty(),
            "limit={limit}: a filled original must not be re-placed at full size"
        );
        assert!(h.done[0].is_err(), "limit={limit}: {:?}", h.done);
    }
}

#[test]
fn guarded_rate_limits_are_unknown_without_changing_unrelated_gateway_classification() {
    for native in [false, true] {
        for (status, body) in [
            (200, r#"{"code":100410,"msg":"rate limit"}"#),
            (429, r#"{"code":101204,"msg":"refusal-shaped"}"#),
        ] {
            let mut h = guarded_stop(native);
            edit_stop(&mut h);
            if !native {
                cancel_stop(&mut h);
            }
            h.reply_status(status, body);
            assert!(h.requests.is_empty());
            assert_eq!(
                h.failures[0].outcome,
                Some(safe_cex_engine::Outcome::Unknown),
                "{:?}",
                h.failures
            );
            assert!(h.failures[0].protection.is_none());
            assert!(
                h.failures[0]
                    .message
                    .to_ascii_lowercase()
                    .contains("open orders"),
                "{:?}",
                h.failures
            );
        }
    }
}

#[test]
fn contradictory_cancel_acknowledgements_never_authorize_a_replacement() {
    for (native, data) in [
        (
            true,
            serde_json::json!({"cancelOrderId":order().id,"cancelResult":"SUCCESS","newOrderResult":"FAILED","executedQty":"0.25"}),
        ),
        (
            true,
            serde_json::json!({"cancelOrderId":order().id,"cancelResult":"SUCCESS","newOrderResult":"FAILED","replaceResult":"SUCCESS"}),
        ),
        (
            true,
            serde_json::json!({"cancelOrderId":order().id,"cancelResult":"SUCCESS","newOrderResult":"FAILED","failed":[{}]}),
        ),
        (
            false,
            serde_json::json!({"orderId":order().id,"status":"CANCELED","executedQty":"0.25","order":{"orderId":order().id,"status":"CANCELED","executedQty":"0"}}),
        ),
    ] {
        let mut h = guarded_stop(native);
        edit_stop(&mut h);
        h.reply(&serde_json::json!({"code":0,"data":data}).to_string());
        assert!(
            h.requests.is_empty(),
            "contradictory evidence caused a write"
        );
        assert_eq!(
            h.failures[0].outcome,
            Some(safe_cex_engine::Outcome::Unknown)
        );
        assert!(h.failures[0].protection.is_none());
    }
}

#[test]
fn ambiguous_or_filled_cancel_evidence_never_places_a_replacement() {
    for body in [r#"{"code":0,"data":{}}"#.to_string(),
        serde_json::json!({"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"FAILED"}}).to_string(),
        serde_json::json!({"code":0,"data":{"cancelOrderId":"other","cancelResult":"SUCCESS","newOrderResult":"FAILED"}}).to_string(),
        serde_json::json!({"code":0,"data":{"cancelOrderId":order().id,"cancelResult":"SUCCESS"}}).to_string()] {
        let mut h=guarded_stop(true); edit_stop(&mut h); h.reply(&body);
        assert!(h.requests.is_empty());
        assert_eq!(h.failures[0].outcome,Some(safe_cex_engine::Outcome::Unknown));
    }
    for (status, fill) in [
        ("CANCELED", None),
        ("CANCELED", Some("0.5")),
        ("FILLED", Some("1")),
    ] {
        let mut h = guarded_stop(false);
        edit_stop(&mut h);
        h.reply(&serde_json::json!({"code":0,"data":{"orderId":order().id,"status":status,"executedQty":fill}}).to_string());
        assert!(h.requests.is_empty());
        assert_eq!(
            h.failures[0].outcome,
            Some(safe_cex_engine::Outcome::Unknown)
        );
    }
}

#[test]
fn final_claim_refuses_stale_crossed_changed_or_unprotected_stops_and_unwinds() {
    for case in ["stale", "crossed", "filled", "gone-position"] {
        let mut h = guarded_stop(true);
        h.engine.handle(
            h.now,
            Event::Command(Command::AmendOrder {
                command: 1,
                id: order().id,
                price: Some(91.0),
                amount: None,
            }),
        );
        match case {
            "stale" => h.now += 5001.0,
            "crossed" => h.quote(None, Some(90.0)),
            "filled" => {
                let mut o = h.engine.store().order(&order().id).unwrap().clone();
                o.filled = 0.1;
                o.remaining -= 0.1;
                h.engine.store_mut().upsert_order(o);
            }
            _ => h.engine.store_mut().set_positions(Vec::new()),
        }
        h.collect();
        assert!(h.requests.is_empty(), "{case}");
        if case == "gone-position" {
            assert_eq!(
                h.failures[0].cause_code,
                Some(safe_cex_engine::ErrorCause::ProtectiveAmendRefused),
                "{case}: {:?}",
                h.failures[0]
            );
            assert!(
                h.failures[0]
                    .message
                    .contains("Refresh and check your positions")
            );
        }
        assert_eq!(
            h.failures[0].outcome,
            Some(safe_cex_engine::Outcome::NotSent),
            "{case}: {:?}",
            h.failures
        );
        assert_eq!(
            h.engine.store().order(&order().id).unwrap().status,
            OrderStatus::Open
        );
    }
    let mut h = guarded_stop(true);
    h.engine.handle(
        h.now,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: order().id,
            price: Some(91.0),
            amount: None,
        }),
    );
    h.quote(None, Some(90.0));
    h.collect();
    h.quote(None, Some(100.0));
    h.command(Command::AmendOrder {
        command: 2,
        id: order().id,
        price: Some(91.0),
        amount: None,
    });
    assert_eq!(
        h.requests.len(),
        1,
        "veto stranded the claim: {:?}",
        h.failures
    );
}

#[test]
fn genuine_reference_boundary_is_inclusive_and_signature_resend_rechecks_it() {
    for (age, allowed) in [(4999., true), (5000., true), (5001., false)] {
        let mut h = guarded_stop(true);
        h.now = 1_000.0 + age;
        edit_stop(&mut h);
        assert_eq!(
            h.requests
                .iter()
                .any(|r| r.method != safe_cex_engine::Method::Get),
            allowed,
            "{age}: {:?}",
            h.done
        );
        if !allowed {
            assert_eq!(h.requests.len(), 1);
            assert_eq!(h.requests[0].method, safe_cex_engine::Method::Get);
            h.reply(r#"{"code":0,"data":[]}"#);
            assert!(h.requests.is_empty());
            assert!(h.failures[0].message.contains("reference stale"));
        }
    }
    let mut h = guarded_stop(false);
    edit_stop(&mut h);
    let request = h.requests.remove(0);
    h.now += 1.;
    h.engine.handle(
        h.now,
        Event::HttpResponse {
            request: request.id,
            response: Response {
                status: 200,
                headers: "",
                body: r#"{"code":100001,"msg":"Signature verification failed"}"#,
            },
        },
    );
    h.now += 5001.;
    h.collect();
    assert!(
        h.requests.is_empty(),
        "signature retry skipped the final veto"
    );
    assert!(!h.failures.is_empty());
}

#[test]
fn native_404_does_not_fall_back_to_cancel() {
    let mut h = guarded_stop(true);
    edit_stop(&mut h);
    h.reply_status(404, r#"{"code":100400,"msg":"not found"}"#);
    assert!(h.requests.is_empty());
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn native_sl_tp_both_sides_sources_and_full_close_keep_the_original_size() {
    for (kind, native, side, old, new) in [
        (
            OrderType::StopLoss,
            "STOP_MARKET",
            OrderSide::Sell,
            90.,
            91.,
        ),
        (
            OrderType::TakeProfit,
            "TAKE_PROFIT_MARKET",
            OrderSide::Sell,
            110.,
            111.,
        ),
        (
            OrderType::StopLoss,
            "STOP_MARKET",
            OrderSide::Buy,
            110.,
            109.,
        ),
        (
            OrderType::TakeProfit,
            "TAKE_PROFIT_MARKET",
            OrderSide::Buy,
            90.,
            89.,
        ),
    ] {
        for (source, working) in [
            (StopTriggerType::MarkPrice, "MARK_PRICE"),
            (StopTriggerType::LastPrice, "CONTRACT_PRICE"),
        ] {
            for full in [false, true] {
                let mut o = order();
                o.kind = kind;
                o.side = side;
                o.price = old;
                o.amount = 2.;
                o.remaining = 2.;
                o.reduce_only = !full;
                o.close = Some(full);
                o.client_order_id = None;
                o.trigger_type = Some(source);
                let raw = serde_json::json!({"symbol":"BTC-USDT","type":native,"side":if side==OrderSide::Sell {"SELL"} else {"BUY"},"positionSide":"BOTH","quantity":2.,"stopPrice":old,"workingType":working,"closePosition":full,"reduceOnly":(!full).then_some(true)});
                let original = serde_json::from_value(raw).unwrap();
                let mut h = Harness::with_original(Some((o, native)), "PENDING", Some(original));
                let mut p = position();
                p.side = if side == OrderSide::Sell {
                    PositionSide::Long
                } else {
                    PositionSide::Short
                };
                p.contracts = 3.;
                h.engine.store_mut().set_positions(vec![p]);
                h.command(Command::AmendOrder {
                    command: 1,
                    id: order().id,
                    price: Some(new),
                    amount: None,
                });
                assert_stop_cancel_request(&h);
                cancel_stop(&mut h);
                let edit: serde_json::Value = serde_json::from_str(h.body()).unwrap();
                assert_eq!(edit["type"], native);
                assert_eq!(
                    edit["quantity"].as_f64(),
                    Some(2.),
                    "the edit must not substitute the 3-contract position"
                );
                assert_eq!(edit["stopPrice"].as_f64(), Some(new));
                assert_eq!(edit["workingType"], working);
                if full {
                    assert_eq!(edit["closePosition"], "true");
                    assert!(edit.get("reduceOnly").is_none());
                } else {
                    assert_eq!(edit["reduceOnly"], true);
                }
                h.reply(r#"{"code":110411,"msg":"would immediately trigger"}"#);
                // EK1: the original goes back once with its own size, not the
                // position's (was none, #3828); refused too, nothing more is sent.
                let restore: serde_json::Value = serde_json::from_str(h.body()).unwrap();
                assert_eq!(restore["quantity"].as_f64(), Some(2.));
                assert_ne!(restore["stopPrice"].as_f64(), Some(new));
                h.reply(r#"{"code":110411,"msg":"would immediately trigger"}"#);
                assert!(h.requests.is_empty(), "the put-back is sent once");
            }
        }
    }
}

#[test]
fn cancel_replies_with_foreign_symbols_or_ids_are_unknown_and_place_nothing() {
    for extra in [
        serde_json::json!({"newOrderId":"possibly-live"}),
        serde_json::json!({"symbol":"ETH-USDT"}),
    ] {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        let mut data = serde_json::json!({"cancelOrderId":order().id,"cancelResult":"SUCCESS","newOrderResult":"FAILED"});
        data.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        h.reply(&serde_json::json!({"code":0,"data":data}).to_string());
        assert!(h.requests.is_empty());
        assert_eq!(
            h.failures[0].outcome,
            Some(safe_cex_engine::Outcome::Unknown)
        );
        assert!(h.failures[0].protection.is_none());
    }
}

#[test]
fn stop_price_edit_without_a_position_on_its_closing_side_is_a_typed_refusal() {
    let mut h = guarded_stop(true);
    let mut short = position();
    short.side = PositionSide::Short;
    h.engine.store_mut().set_positions(vec![short]);

    edit_stop(&mut h);

    assert!(h.requests.is_empty());
    let error = &h.failures[0];
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::InvalidInput));
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::ErrorCause::ProtectiveAmendRefused)
    );
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn unsupported_stop_size_edit_never_cancels_the_original() {
    let mut h = guarded_stop(true);
    h.command(Command::AmendOrder {
        command: 1,
        id: order().id,
        price: None,
        amount: Some(3.),
    });
    assert!(h.requests.is_empty());
    assert_eq!(
        h.failures[0].outcome,
        Some(safe_cex_engine::Outcome::NotSent)
    );
    assert_eq!(
        h.engine.store().order(&order().id).unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn a_streamed_fill_wins_over_an_older_cancel_reply_and_never_creates() {
    for native in [false, true] {
        let mut h = guarded_stop(native);
        edit_stop(&mut h);
        let mut o = h.engine.store().order(&order().id).unwrap().clone();
        o.filled = 0.25;
        o.remaining -= 0.25;
        h.engine.store_mut().upsert_order(o);
        cancel_stop(&mut h);
        assert!(h.requests.is_empty());
        assert_eq!(
            h.failures[0].outcome,
            Some(safe_cex_engine::Outcome::Unknown)
        );
        assert_eq!(h.engine.store().order(&order().id).unwrap().filled, 0.25);
    }
}

#[test]
fn another_fresh_ticker_field_never_refreshes_a_stale_or_missing_trigger_reference() {
    for missing in [false, true] {
        let mut h = guarded_stop(true);
        h.now += 6000.;
        h.engine
            .handle(h.now, Event::PollScaleChanged { scale: 1.0 });
        h.engine
            .store_mut()
            .update_ticker("BTCUSDT", |t| t.last = 101.0);
        if missing {
            h.engine.store_mut().set_tickers(Vec::new());
        }
        edit_stop(&mut h);
        assert_eq!(h.requests.len(), 1);
        assert_eq!(h.requests[0].method, safe_cex_engine::Method::Get);
        h.reply(r#"{"code":0,"data":[]}"#);
        assert!(h.requests.is_empty());
        assert!(
            h.failures[0].message.contains("reference stale"),
            "{:?}",
            h.failures
        );
        assert_eq!(
            h.engine.store().order(&order().id).unwrap().status,
            OrderStatus::Open
        );
    }
}

#[test]
fn missing_order_edits_never_place_without_cancel_proof() {
    for (code, message) in [
        (109400, "order not exist"),
        (109421, "order does not exist"),
    ] {
        for shape in 0..4 {
            let mut h = if shape < 2 {
                Harness::new(Some((order(), "LIMIT")))
            } else {
                guarded_stop(shape == 3)
            };
            let original = h.engine.store().order(&order().id).unwrap().clone();
            h.command(Command::AmendOrder {
                command: 1,
                id: original.id.clone(),
                price: (shape != 0).then_some(if shape < 2 { 96. } else { 91. }),
                amount: (shape == 0).then_some(2.),
            });
            assert_eq!(h.requests.len(), 1, "shape {shape}: {:?}", h.done);
            h.reply(&serde_json::json!({"code":code,"msg":message}).to_string());
            assert!(
                h.requests.is_empty(),
                "no follow-up writes for shape {shape}"
            );
            let error = &h.failures[0];
            assert_eq!(
                error.message,
                "BingX order was already filled or cancelled; check Open Orders"
            );
            assert_ne!(error.kind, Some(safe_cex_engine::ErrorKind::InvalidInput));
            assert_eq!(error.protection, None);
            // Only a proven refusal is an expected one (TEALSTREET-NEXT-ENQ).
            assert_eq!(
                error.cause_code == Some(safe_cex_engine::error::ErrorCause::OrderGone),
                error.outcome == Some(safe_cex_engine::Outcome::Rejected),
                "shape {shape}: {error:?}"
            );
            assert_eq!(h.engine.store().order(&original.id), Some(&original));
        }
    }
}

#[test]
fn missing_order_text_on_placement_keeps_the_generic_parameter_classification() {
    let mut h = Harness::new(None);
    h.place(vec![opts()]);
    h.reply(r#"{"code":109400,"msg":"order not exist"}"#);
    assert_eq!(
        h.failures[0].kind,
        Some(safe_cex_engine::ErrorKind::InvalidInput)
    );
    assert_eq!(h.failures[0].cause_code, None);
    assert_eq!(
        h.failures[0].outcome,
        Some(safe_cex_engine::Outcome::Rejected)
    );
    assert!(h.requests.is_empty());
}

#[test]
fn a_rate_limited_or_server_failure_keeps_unknown_words_even_with_missing_order_text() {
    for status in [429, 500] {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        h.reply_status(status, r#"{"code":109400,"msg":"order not exist"}"#);
        assert!(h.requests.is_empty());
        assert!(
            h.failures[0].message.contains("confirm"),
            "{:?}",
            h.failures
        );
        assert!(!h.failures[0].message.contains("already filled"));
        assert_eq!(h.failures[0].protection, None);
    }
}

fn review_a_prove_cancel_without_collect(h: &mut Harness) {
    let id = h.requests.remove(0).id;
    h.now += 1.;
    let proof = serde_json::json!({"code":0,"data":{"orderId":order().id,"status":"CANCELED","executedQty":"0"}}).to_string();
    h.engine.handle(
        h.now,
        Event::HttpResponse {
            request: id,
            response: Response {
                status: 200,
                headers: "",
                body: &proof,
            },
        },
    );
}
fn review_a_harness(limit: bool) -> Harness {
    if limit {
        closing_limit()
    } else {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        h
    }
}
// R3 (kills M6)
#[test]
fn review_a_a_row_that_left_the_store_after_the_proof_still_places_once() {
    for limit in [false, true] {
        let mut h = review_a_harness(limit);
        review_a_prove_cancel_without_collect(&mut h);
        let id = order().id;
        h.engine.store_mut().remove_orders(&[id.as_str()]);
        h.collect();
        assert_eq!(
            h.requests.len(),
            1,
            "limit={limit}: {:?} {:?}",
            h.done,
            h.failures
        );
        assert_eq!(h.requests[0].method, safe_cex_engine::Method::Post);
    }
}
// R4 (kills M7)
#[test]
fn review_a_a_reopened_row_after_the_proof_vetoes_the_replacement() {
    for limit in [false, true] {
        let mut h = review_a_harness(limit);
        review_a_prove_cancel_without_collect(&mut h);
        h.engine
            .store_mut()
            .update_order(&order().id, |o| o.status = OrderStatus::Open);
        h.collect();
        assert!(h.requests.is_empty(), "limit={limit}");
        assert_eq!(
            h.failures[0].protection,
            Some(safe_cex_engine::error::Protection::Unprotected)
        );
    }
}

/// Review B @14af0276: a transport loss after the replacement POST may have
/// released it, so it must read as Unknown, never as a refused replacement.
#[test]
fn review_b_a_lost_replacement_post_is_unknown_and_never_claims_unprotected() {
    for limit in [false, true] {
        let mut h = if limit {
            let mut h = closing_limit();
            cancel_limit(&mut h);
            h
        } else {
            let mut h = guarded_stop(true);
            edit_stop(&mut h);
            cancel_stop(&mut h);
            h
        };
        assert_eq!(h.requests.len(), 1, "limit={limit}: the replacement POST");
        h.failed();
        assert!(h.requests.is_empty(), "limit={limit}: never resent");
        let error = &h.failures[0];
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "limit={limit}: {error:?}"
        );
        assert_eq!(
            error.protection, None,
            "limit={limit}: a possibly-resting replacement must not be typed Unprotected: {error:?}"
        );
        assert!(
            !error.message.contains("replacement was refused"),
            "limit={limit}: {error:?}"
        );
    }
}

// Review A R5: BingX refuses a 109400 timestamp before processing, so the placement is
// a definite refusal: Unprotected, never resent (pins LATER_WRITE_AUTH's 109400 row).
#[test]
fn review_a_a_timestamp_refused_placement_is_not_resent() {
    for limit in [false, true] {
        let mut h = review_a_harness(limit);
        if limit {
            cancel_limit(&mut h)
        } else {
            cancel_stop(&mut h)
        }
        h.reply(r#"{"code":109400,"msg":"timestamp is invalid","data":{}}"#);
        // EK1: a stop's original is put back once (a different order, not a resend);
        // refused too, it stays unprotected. A closing limit has no put-back.
        if !limit {
            assert_eq!(h.requests.len(), 1, "one put-back");
            h.reply(r#"{"code":109400,"msg":"timestamp is invalid","data":{}}"#);
        }
        assert!(
            h.requests.is_empty(),
            "limit={limit}: a placement is never resent"
        );
        assert_eq!(
            h.failures[0].protection,
            Some(safe_cex_engine::error::Protection::Unprotected)
        );
    }
}

#[test]
fn a_lost_guarded_cancel_is_unknown_and_says_check_protection() {
    for limit in [false, true] {
        let mut h = review_a_harness(limit);
        assert_eq!(h.requests[0].method, safe_cex_engine::Method::Delete);
        h.failed();
        assert!(
            h.requests.is_empty(),
            "limit={limit}: nothing placed or resent"
        );
        let error = &h.failures[0];
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "limit={limit}: {error:?}"
        );
        assert_eq!(error.protection, None, "limit={limit}: {error:?}");
        assert!(
            error.message.contains("check protection"),
            "limit={limit}: {error:?}"
        );
    }
}

/// BingX's linear-swap cancel acknowledgement (ccxt `bingx.ts` cancelOrder):
/// the order nested under `data.order`, a numeric int64 id, REST `CANCELLED`.
fn recorded_stop_cancel(executed: &str) -> String {
    let id: u64 = order().id.parse().unwrap();
    serde_json::json!({"code":0,"msg":"","data":{"order":{
        "symbol":"BTC-USDT","orderId":id,"side":"SELL","positionSide":"BOTH",
        "type":"STOP_MARKET","origQty":"1.0","price":"0.0000","executedQty":executed,
        "avgPrice":"0.0000","cumQuote":"0","stopPrice":"90.0000","profit":"",
        "commission":"","status":"CANCELLED","time":1669776330000u64,
        "updateTime":1669776330000u64}}})
    .to_string()
}

/// TEALSTREET-NEXT-EM6: the source's orders snapshot can drop the cancelled stop
/// before the cancel reply lands. Absence is not a contradiction; the reply still
/// has to prove the cancel on its own.
#[test]
fn a_stop_dropped_by_a_snapshot_before_the_cancel_reply_is_still_replaced() {
    for websocket_first in [false, true] {
        let mut h = guarded_stop(true);
        edit_stop(&mut h);
        assert_stop_cancel_request(&h);
        if websocket_first {
            h.engine
                .store_mut()
                .set_order_status(&order().id, OrderStatus::Canceled);
        }
        h.engine.store_mut().set_orders(vec![]);
        h.reply(&recorded_stop_cancel("0.0"));
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        assert_eq!(h.requests.len(), 1, "{:?}", h.done);
        assert!(h.requests[0].url.ends_with("/trade/order"));
        placed_stop(&mut h);
        assert!(
            h.done[0].as_ref().is_ok_and(|ids| ids.contains("555")),
            "{:?}",
            h.done
        );
    }
    let mut h = guarded_stop(true);
    edit_stop(&mut h);
    h.engine.store_mut().set_orders(vec![]);
    h.reply(&recorded_stop_cancel("0.5"));
    assert!(h.requests.is_empty(), "a filled cancel must not place");
    assert_eq!(
        h.failures[0].outcome,
        Some(safe_cex_engine::Outcome::Unknown)
    );
}

#[test]
fn a_stop_changed_locally_before_the_cancel_reply_is_never_replaced() {
    let mut h = guarded_stop(true);
    edit_stop(&mut h);
    h.engine
        .store_mut()
        .update_order(&order().id, |o| o.price = 89.0);
    h.reply(&recorded_stop_cancel("0.0"));
    assert!(h.requests.is_empty());
    assert_eq!(h.failures.len(), 1, "{:?}", h.failures);
    assert_eq!(
        h.failures[0].outcome,
        Some(safe_cex_engine::Outcome::Unknown)
    );
}

/// TEAL-1219: a long scaled order goes out one order at a time, inside the documented limit.
#[test]
fn a_long_scaled_order_stays_inside_the_order_limit() {
    for legs in [100, 340] {
        let mut h = Harness::new(None);
        let orders = (0..legs).map(|_| opts()).collect();
        let ladder =
            safe_cex_engine::test_support::ladder(&mut h.engine, 1_000., orders, |r, n| {
                r.url
                    .contains("/trade/order")
                    .then(|| format!(r#"{{"code":0,"data":{{"orderId":{}}}}}"#, n + 1))
            });
        assert_eq!(ladder.placed(), legs);
        assert_eq!(ladder.sent.len(), legs);
        assert!(ladder.most_in(1_000.) <= 10, "{}", ladder.most_in(1_000.));
    }
}

use safe_cex_engine::test_support::{LADDER, interrupted};
fn interrupted_ladder(
    command: safe_cex_engine::Command,
    between: bool,
) -> safe_cex_engine::test_support::Interrupted {
    let mut h = Harness::new(None);
    let orders = vec![opts(); 200];
    interrupted(
        &mut h.engine,
        1_000.,
        orders,
        vec![(50, command)],
        between,
        |r, n| {
            if r.method == safe_cex_engine::Method::Delete {
                return Some(r#"{"code":0,"data":{"success":[],"failed":[]}}"#.into());
            }
            (r.url.contains("/trade/order"))
                .then(|| format!(r#"{{"code":0,"data":{{"orderId":{}}}}}"#, n + 1))
        },
    )
}

/// TEAL-1219: a symbol's cancel ends a long scaled order at once; only its leg in flight goes first.
#[test]
fn a_symbol_cancel_ends_a_long_scaled_order_at_once() {
    for between in [false, true] {
        let cancel = safe_cex_engine::Command::CancelSymbolOrders {
            command: 2,
            symbol: "BTCUSDT".into(),
        };
        let run = interrupted_ladder(cancel, between);
        let (placed, words) = run.stopped(LADDER);
        assert_eq!(placed, 50, "{words}");
        assert!(
            words.contains("weren’t sent because you cancelled the orders"),
            "{words}"
        );
        let outcome = run.result(LADDER).as_ref().unwrap_err().outcome;
        assert_ne!(outcome, Some(safe_cex_engine::Outcome::Unknown));
        assert_eq!(run.count("Post"), 50);
        run.follows_at_once(50, "Delete");
        run.succeeded(2);
    }
}

/// TEAL-1219: closing positions never waits behind a long scaled order, which goes on after it.
#[test]
fn a_close_goes_ahead_of_a_long_scaled_order() {
    for between in [false, true] {
        let close = safe_cex_engine::Command::PlaceOrders {
            command: 2,
            orders: vec![
                PlaceOrderOpts {
                    kind: OrderType::Market,
                    ..opts()
                };
                2
            ],
        };
        let run = interrupted_ladder(close, between);
        run.close_goes_first(50, "MARKET");
        run.succeeded(2);
        run.succeeded(LADDER);
    }
}

#[test]
fn only_a_whole_open_orders_list_shows_an_order_is_not_open() {
    assert_eq!(trading::OPEN_ORDERS, "/openApi/swap/v2/trade/openOrders");
    let list = |rows: &str| format!(r#"{{"code":0,"data":{{"orders":[{rows}]}}}}"#);
    for (status, body, gone) in [
        (200, list(""), true),
        (200, r#"{"code":0,"data":[]}"#.to_owned(), true),
        (200, list(r#"{"orderId":8}"#), true),
        (200, list(r#"{"orderId":8},{"orderId":7}"#), false),
        (200, list(r#"{"orderId":8},{"symbol":"BTC-USDT"}"#), false),
        (200, r#"{"code":0}"#.to_owned(), false),
        (
            200,
            r#"{"code":109425,"msg":"symbol not exist","data":[]}"#.to_owned(),
            false,
        ),
        (500, list(""), false),
    ] {
        assert_eq!(trading::not_open(status, &body, "7"), gone, "{body}");
    }
}

#[test]
fn a_gone_order_ends_only_as_its_own_row_says() {
    use safe_cex_engine::gone_order::OrderEnd;
    let row = |id: &str, status: &str| {
        format!(r#"{{"code":0,"data":{{"order":{{"orderId":"{id}","status":"{status}"}}}}}}"#)
    };
    for (status, end) in [
        ("FILLED", Some(OrderEnd::Filled(None))),
        ("CANCELLED", Some(OrderEnd::Cancelled)),
        ("EXPIRED", Some(OrderEnd::Cancelled)),
        ("PARTIALLY_FILLED", None),
        ("NEW", None),
    ] {
        assert_eq!(trading::order_end(&row("7", status), "7"), end, "{status}");
        assert_eq!(trading::order_end(&row("8", status), "7"), None);
    }
    assert_eq!(
        trading::order_end(r#"{"code":80016,"msg":"order does not exist"}"#, "7"),
        None
    );
}

/// TEAL-1165: beside a sendable order, a size that rounds to 0 became `closePosition: true`.
#[test]
fn a_tiny_stop_in_a_batch_is_refused_whole_and_never_covers_the_position() {
    for (kind, name) in [
        (OrderType::StopLoss, "stop loss"),
        (OrderType::TakeProfit, "take profit"),
    ] {
        let batch = |amount| {
            let mut h = Harness::new(None);
            h.engine.store_mut().set_positions(vec![position()]);
            let stop = PlaceOrderOpts {
                kind,
                side: OrderSide::Sell,
                amount,
                price: Some(90.0),
                reduce_only: Some(true),
                ..opts()
            };
            h.place(vec![stop, opts()]);
            h
        };
        let h = batch(0.0001);
        assert!(h.requests.is_empty(), "{kind:?}: {}", h.body());
        assert_eq!(
            h.failures[0].message,
            format!(
                "Order size 0.0001 BTC is below the market's smallest order step of 0.001 BTC. \
                 That is the {} {name}, so none of the 2 orders were sent.",
                opts().symbol
            )
        );
        assert_eq!(
            h.failures[0].outcome,
            Some(safe_cex_engine::Outcome::NotSent)
        );
        assert!(
            batch(0.0).body().contains("\"closePosition\":\"true\""),
            "{kind:?}: an explicit 0 is still the whole position"
        );
        // One step, and the half step that rounds up to one, stay sized.
        for amount in [0.001, 0.0005] {
            let h = batch(amount);
            let body = h.body();
            assert!(!body.contains("closePosition\":\"true"), "{kind:?}: {body}");
            assert!(body.contains("\"quantity\":0.001"), "{kind:?}: {body}");
        }
    }
}
