//! BloFin perpetuals on the sans-I/O engine.
use safe_cex_engine::ControlFrame;
mod account;
mod candles;
mod closed;
#[path = "sign/dispatch.rs"]
pub mod dispatch_signing;
mod gone_order;
mod history;
mod socket_codec;
mod trading;
mod units;
mod unknown_telemetry;
mod wire;
use safe_cex_engine::Level;
use safe_cex_engine::book::{Book, BookSide};
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::log::code;
use safe_cex_engine::model::{Candle, Interval, Limits, Market, MinMax, Precision, Ticker};
use safe_cex_engine::request_context::{Context, Operation, Policy, RetryPolicy, Scope};
use safe_cex_engine::startup::{DiscoveryRead, PublicRetries};
use safe_cex_engine::{
    Command, CommandId, Cx, ErrorKind, Method, PublicFeedPolicy, Response, SocketId, TimerId,
    Venue, VenueError, num,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use wire::*;

#[derive(Clone, Default)]
pub struct Options {
    pub testnet: bool,
    /// TS enables payload attribution in production builds or with tealstreetProxy.
    pub broker_attribution: bool,
    /// The account's affiliate BrokerID for the payload `brokerId` (TEAL-634); one that is
    /// not 1-32 ASCII alphanumerics sends the default. Never the client order ID prefix.
    pub broker_id: Option<String>,
    pub public_data_only: bool,
    /// Lists the coin-margined (inverse) markets. Off, and not settable from account options, until
    /// balances, positions, orders and stops handle them.
    pub coin_margined: bool,
    /// Opaque refs from trusted setup; the provider holds the key material.
    pub identities: safe_cex_engine::signing::Identities,
}
safe_cex_crypto::redacted_debug!(Options);
pub enum Pending {
    Managed(Context, Box<Pending>),
    PublicTrades(history::PublicTradesRequest),
    History(history::Request),
    Closed(closed::Request),
    Trade(Box<trading::Request>),
    Account(
        safe_cex_engine::selected_read::AdmittedRead,
        account::Request,
    ),
    Leverage(account::Leverage),
    Markets {
        rows: Vec<Market>,
        malformed: HashSet<String>,
    },
    Tickers {
        rows: Vec<Ticker>,
        failed: bool,
    },
    Candles {
        rows: Vec<Candle>,
        failed: bool,
        dollars: Option<f64>,
    },
}
#[derive(Default)]
struct Connection {
    socket: Option<SocketId>,
    feed: Option<safe_cex_engine::socket_lifecycle::FeedId>,
    pending: Option<(u64, socket_codec::Change)>,
    queued: std::collections::VecDeque<socket_codec::Change>,
}
#[derive(Default)]
struct DepthState {
    book: Book,
    sequence: Option<u64>,
    subscribers: u32,
    resync: bool,
    /// When a new snapshot was last asked for.
    asked: Option<f64>,
}
/// A book that stays broken asks for a new snapshot at most this often.
const BOOK_RESYNC_MS: f64 = 5_000.;
pub struct Blofin {
    options: Options,
    account: account::Account,
    trading: trading::Trading,
    public: Connection,
    startup: PublicRetries,
    // Instrument ids rejected as malformed; owned exposure there holds the snapshot.
    malformed_markets: HashSet<String>,
    reread_stalls: u8,
    live_tickers: safe_cex_engine::startup::LiveTickers,
    books: HashMap<String, DepthState>,
    candles: candles::Candles,
}
#[derive(Serialize)]
struct Topic<'a> {
    channel: &'a str,
    #[serde(rename = "instId")]
    inst_id: &'a str,
}
fn interval(value: Interval) -> Option<&'static str> {
    use Interval::*;
    Some(match value {
        M1 => "1m",
        M3 => "3m",
        M5 => "5m",
        M15 => "15m",
        M30 => "30m",
        H1 => "1H",
        H2 => "2H",
        H4 => "4H",
        H6 => "6H",
        H12 => "12H",
        D1 => "1D",
        W1 => "1W",
        _ => return None,
    })
}
/// `dollars` is what one contract of a coin-margined market is worth. There BloFin's quote volume
/// counts coins, so the dollar volume every market shows comes from the contracts.
fn candle(row: &[Number], dollars: Option<f64>) -> Option<Candle> {
    if row.len() < 6 {
        return None;
    }
    Some(Candle {
        timestamp: row[0].0 / 1000.0,
        open: row[1].0,
        high: row[2].0,
        low: row[3].0,
        close: row[4].0,
        volume: match dollars {
            Some(dollars) => row[5].0 * dollars,
            None => row.get(7).unwrap_or(&row[5]).0,
        },
    })
}
fn round_usd(v: f64) -> f64 {
    num::adjust(v, 0.01)
}
fn discovery_error(response: &Response<'_>) -> VenueError {
    let envelope = serde_json::from_str::<wire::Envelope<'_>>(response.body).ok();
    let rejection = envelope.as_ref().filter(|e| e.code != "0");
    safe_cex_engine::startup::public_response_error(
        response.status,
        rejection.map(|e| e.code.as_ref()),
        rejection.map(|e| e.msg.as_ref()),
    )
}

impl Blofin {
    fn public_failed(&mut self, cx: &mut Cx<'_, Pending>, markets: bool, error: VenueError) {
        self.startup.failed_after(
            cx,
            if markets {
                DiscoveryRead::Markets
            } else {
                DiscoveryRead::Tickers
            },
            0.0,
            error,
        );
    }

    pub fn new(options: Options) -> Self {
        Self {
            options,
            account: account::Account::new(),
            trading: trading::Trading::default(),
            public: Connection::default(),
            startup: Default::default(),
            malformed_markets: HashSet::new(),
            reread_stalls: 0,
            live_tickers: Default::default(),
            books: HashMap::new(),
            candles: candles::Candles::default(),
        }
    }
    fn host(&self) -> &'static str {
        if self.options.testnet {
            "https://demo-trading-openapi.blofin.com"
        } else {
            "https://openapi.blofin.com"
        }
    }
    fn read_policy() -> Policy {
        Policy {
            operation: Operation::Read,
            credential: None,
            timeout_ms: 20_000,
            pacing: None,
            retry: RetryPolicy::Never,
        }
    }
    fn read(&mut self, cx: &mut Cx<'_, Pending>, path: &str, pending: Pending) {
        let issue = if matches!(&pending, Pending::Tickers { .. } | Pending::Candles { .. }) {
            Cx::http_live_context
        } else {
            Cx::http_context
        };
        let context = match issue(cx, Scope::Background, Self::read_policy()) {
            Ok(context) => context,
            Err(_) => {
                self.public_failed(
                    cx,
                    matches!(pending, Pending::Markets { .. }),
                    VenueError::new("BloFin read lifecycle is unavailable")
                        .kind(ErrorKind::Internal),
                );
                return;
            }
        };
        self.managed_read(cx, path, context, pending);
    }
    fn managed_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        path: &str,
        context: Context,
        pending: Pending,
    ) {
        if matches!(&pending, Pending::Tickers { .. }) {
            self.live_tickers.begin();
        }
        match cx.request_managed(
            context.clone(),
            None,
            Method::Get,
            format!("{}{path}", self.host()),
            None,
            Pending::Managed(context, Box::new(pending)),
        ) {
            Ok(request) => cx.stream_response(request, ArrayAt::EnvelopeField("data")),
            Err((pending, _)) => self.on_sign_error(
                cx,
                pending,
                VenueError::new("BloFin read preparation is unavailable").kind(ErrorKind::Internal),
            ),
        }
    }
    fn public_failure(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        context: Context,
        pending: Pending,
        error: VenueError,
    ) {
        if matches!(&pending, Pending::Candles { .. }) {
            let _ = cx.fail_context(&context, error);
        } else {
            let _ = cx.finish_http_context(&context);
            self.public_failed(cx, matches!(pending, Pending::Markets { .. }), error);
        }
    }
    fn public_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        context: Context,
        pending: Pending,
        response: Response<'_>,
    ) {
        if !matches!(&pending, Pending::Candles { .. }) {
            let _ = cx.finish_http_context(&context);
        }
        if let Err(error) = check(&response) {
            if matches!(pending, Pending::Markets { .. } | Pending::Tickers { .. }) {
                self.public_failed(
                    cx,
                    matches!(pending, Pending::Markets { .. }),
                    discovery_error(&response),
                );
                return;
            }
            self.public_failure(cx, context, pending, VenueError::new(error));
            return;
        }
        match pending {
            Pending::Markets { rows, malformed } if !rows.is_empty() => {
                let refresh = cx.store.loaded().markets;
                let rows = if refresh {
                    keep_listed(cx.store.markets(), rows)
                } else {
                    rows
                };
                cx.store.set_markets(rows);
                let before = self.malformed_markets.len();
                self.malformed_markets.extend(malformed);
                self.malformed_markets
                    .retain(|id| cx.store.market_by_id(id).is_none());
                let after = self.malformed_markets.len();
                // A partial catalogue commits so private reads start, then re-reads.
                if reread_partial(cx, &mut self.reread_stalls, refresh, before, after) {
                    self.public_failed(
                        cx,
                        true,
                        VenueError::new("Incomplete BloFin catalogue")
                            .kind(ErrorKind::VenueUnavailable),
                    );
                } else {
                    self.startup.succeeded(cx, DiscoveryRead::Markets);
                }
                // Frame-fed: tickers and the account arrive as frames.
                if refresh || cx.frame_fed() {
                    return;
                }
                if let Err(error) = self.connect_feed(cx, false) {
                    Self::socket_notice(cx, error);
                }
                self.read(
                    cx,
                    "/api/v1/market/tickers",
                    Pending::Tickers {
                        rows: vec![],
                        failed: false,
                    },
                );
                self.private_start(cx);
            }
            Pending::Tickers { mut rows, failed } if !failed || !rows.is_empty() => {
                self.live_tickers.finish(cx.store, &mut rows);
                cx.store.set_tickers(rows);
                self.startup.succeeded(cx, DiscoveryRead::Tickers);
            }
            Pending::Candles {
                mut rows,
                failed: false,
                ..
            } => {
                safe_cex_engine::model::sort_candles_by_time(&mut rows);
                let _ = cx.done_context(&context, serde_json::to_string(&rows).unwrap());
            }
            other @ (Pending::Markets { .. } | Pending::Tickers { .. }) => self.public_failed(
                cx,
                matches!(other, Pending::Markets { .. }),
                discovery_error(&response),
            ),
            other => self.public_failure(
                cx,
                context,
                other,
                VenueError::new("Malformed BloFin response"),
            ),
        }
    }
    fn ticker(&mut self, cx: &mut Cx<'_, Pending>, row: &Tick<'_>, funding: bool) {
        let Some(m) = cx.store.market_by_id(&row.inst_id) else {
            return;
        };
        let symbol = m.symbol.clone();
        let (volume, quote_volume) = row.volumes(m);
        if cx.store.loaded().tickers && cx.store.ticker(&symbol).is_none() {
            // A malformed initial row must be able to recover on its next
            // valid event; update_ticker alone cannot add a missing symbol.
            let mut tickers = cx.store.tickers().to_vec();
            tickers.push(Ticker {
                id: m.id.clone(),
                symbol: symbol.clone(),
                ..Ticker::default()
            });
            cx.store.set_tickers(tickers);
        }
        cx.store.update_ticker(&symbol, |t| {
            if funding {
                t.funding_rate = row.funding_rate.0;
                t.funding_time = row.funding_time.0;
            } else {
                t.bid = row.bid_price.0;
                t.ask = row.ask_price.0;
                t.last = row.last.0;
                t.mark = t.last;
                t.index = t.last;
                t.open_interest = 0.0;
                t.percentage = round_usd((t.last - row.open24h.0) / row.open24h.0 * 100.0);
                t.volume = volume;
                t.quote_volume = quote_volume;
            }
        });
        if !funding {
            // Every tickers row carries `last`, which is also mark and index: an unchanged
            // value was still observed, so a quiet price stays fresh for protective edits.
            cx.store
                .observe_ticker_fields(&symbol, (1 << 2) | (1 << 3) | (1 << 4));
        }
        let mask = if funding {
            (1 << 7) | (1 << 8)
        } else {
            ((1 << 7) - 1) | (1 << 9) | (1 << 10)
        };
        self.live_tickers.record(cx.store, &symbol, mask);
    }
    fn depth(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str, message: &Message<'_>, d: &Depth) {
        if message.arg.channel == "books5" {
            if let (Some(bid), Some(ask)) = (
                d.bids.first().and_then(|row| row.first()),
                d.asks.first().and_then(|row| row.first()),
            ) {
                self.candles.quote(cx, symbol, bid.0, ask.0, d.ts.0);
            }
            // It can stop for minutes while `books` goes on: a level left here would stay.
            return;
        }
        let Some(state) = self.books.get_mut(symbol) else {
            return;
        };
        if message.action == "update"
            && (state.sequence.is_none()
                || d.prev_seq_id.map(|n| n.0) != state.sequence
                || d.seq_id.is_none())
        {
            self.resync_book(cx, symbol);
            return;
        }
        if message.action == "snapshot" {
            state.book.clear();
            state.resync = false;
        }
        state.sequence = d.seq_id.map(|n| n.0);
        for (side, rows) in [(BookSide::Bids, &d.bids), (BookSide::Asks, &d.asks)] {
            for row in rows {
                if row.len() >= 2 {
                    state.book.apply(side, row[0].0, row[1].0);
                }
            }
        }
        let top = state.book.best_bid().zip(state.book.best_ask());
        if top.is_some_and(|(bid, ask)| bid >= ask) {
            self.resync_book(cx, symbol);
            return;
        }
        cx.book_changed(symbol);
        if let Some((bid, ask)) = top {
            self.candles.quote(cx, symbol, bid, ask, d.ts.0);
        }
    }
    /// Publishes the book empty and asks for a new snapshot. Asked too recently, it leaves the
    /// asking to the next update, which finds no sequence.
    fn resync_book(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str) {
        let Some(state) = self.books.get_mut(symbol) else {
            return;
        };
        state.book.clear();
        state.sequence = None;
        cx.book_changed(symbol);
        if state.resync || state.asked.is_some_and(|at| cx.now - at < BOOK_RESYNC_MS) {
            return;
        }
        state.resync = true;
        state.asked = Some(cx.now);
        self.repair_book_interest(cx, symbol);
    }
}
impl Blofin {
    fn lists(&self, contract_type: &str) -> bool {
        contract_type.eq_ignore_ascii_case("linear")
            || (self.options.coin_margined && contract_type.eq_ignore_ascii_case("inverse"))
    }
    /// A delivered error (a stream-shape or malformed body) carries a response,
    /// so a managed read validates its custody first, as `on_response` does: a
    /// stale or superseded leg only closes its Context and changes nothing.
    fn delivered_failure(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        match pending {
            Pending::Account(read, request) => {
                let current = cx
                    .validate_background_read_http_delivery(read.context())
                    .is_ok();
                let _ = cx.finish_http_context(read.context());
                if current {
                    self.account_failed(cx, request, error);
                }
            }
            Pending::History(mut request) => {
                if request.valid_delivery(cx) {
                    self.history_failed(cx, request, VenueError::new(error));
                } else {
                    request.release(cx);
                }
            }
            Pending::Closed(mut request) => {
                if request.valid_delivery(cx) {
                    Self::closed_failed(cx, request, VenueError::new(error));
                } else {
                    request.release(cx);
                }
            }
            other => self.on_request_failed(cx, other, error),
        }
    }
}

impl Venue for Blofin {
    /// Every command write is a managed request its command owns (TEAL-872).
    fn fences_command_writes() -> bool {
        true
    }

    fn splits_cancels() -> bool {
        true
    }
    fn cancel_group(
        &self,
        order: &safe_cex_engine::model::Order,
    ) -> safe_cex_engine::cancel_split::CancelGroup {
        self.shared_cancel(order)
    }
    // PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS goes on.
    fn unclear_cancel_stops_the_rest() -> bool {
        true
    }

    fn read_gone_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: safe_cex_engine::gone_order::GoneRead,
    ) {
        self.gone_order_get(cx, read);
    }

    fn unknown_outcome_telemetry() -> Option<safe_cex_engine::UnknownOutcomeTelemetry> {
        Some(unknown_telemetry::project)
    }

    fn trigger_entries(&self) -> safe_cex_engine::model::TriggerEntries {
        safe_cex_engine::model::TriggerEntries::Conditional {
            reduce_only: true,
            time_in_force: false,
        }
    }
    fn display_name(&self) -> Option<&str> {
        Some("BloFin")
    }
    // BloFin orders count contracts; `limits.amount.min` keeps the legacy `minSz * ctVal`.
    fn order_minimum(
        &self,
        market: &safe_cex_engine::model::Market,
        _kind: safe_cex_engine::model::OrderType,
    ) -> safe_cex_engine::order_minimum::OrderMinimum {
        safe_cex_engine::order_minimum::OrderMinimum::in_contracts(market)
    }
    fn observe_unproven_http_response(
        &mut self,
        _: f64,
        _: f64,
        pending: &Pending,
        _: Response<'_>,
    ) {
        if let Pending::Trade(request) = pending {
            self.observe_unproven_trade(request);
        }
    }
    fn unproven_http_evidence(
        &self,
        pending: &Pending,
        _: Response<'_>,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        if let Pending::Trade(request) = pending {
            self.capture_trade_write_plan(request, evidence);
        }
    }
    fn write_failure_text() -> Option<fn(&VenueError) -> String> {
        Some(trading::terminal_failure_text)
    }
    fn managed_sockets() -> bool {
        true
    }
    fn http_release_veto(
        &self,
        store: &safe_cex_engine::Store,
        pending: &Pending,
        release: &safe_cex_engine::request_context::HttpRelease,
    ) -> Result<(), VenueError> {
        self.stop_release_veto(store, pending, release)
    }
    fn socket_capabilities() -> safe_cex_engine::socket_lifecycle::SocketCapabilities {
        safe_cex_engine::socket_lifecycle::SocketCapabilities { handoff: false }
    }
    fn on_socket_event(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        event: safe_cex_engine::socket_lifecycle::LifecycleEvent,
    ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError> {
        self.socket_event(cx, event)
    }
    fn socket_control(
        &self,
        _: &safe_cex_engine::Store,
        feed: safe_cex_engine::socket_lifecycle::FeedId,
        _: bool,
        text: &str,
    ) -> safe_cex_engine::socket_lifecycle::Control {
        self.classify_control(feed, text)
    }
    fn subscription_interest(
        &self,
        store: &safe_cex_engine::Store,
        topic: &safe_cex_engine::SubscriptionTopic,
    ) -> Option<(safe_cex_engine::socket_lifecycle::FeedId, String)> {
        self.topic_interest(store, topic)
    }
    fn encode_socket_interests(
        &self,
        _: &safe_cex_engine::Store,
        feed: safe_cex_engine::socket_lifecycle::FeedId,
        subscribe: bool,
        interests: &[safe_cex_engine::socket_lifecycle::Interest],
        emit: &mut dyn FnMut(
            safe_cex_engine::socket_lifecycle::EncodedBatch,
        ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError>,
    ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError> {
        self.encode_interests(feed, subscribe, interests, emit)
    }
    fn fence_uncertain_placements(&self) -> bool {
        true
    }

    fn guard_pending_placements(&self) -> bool {
        true
    }
    fn guard_order_mutations(&self) -> bool {
        true
    }
    /// One `amend-tpsl` moves a standalone stop. Its mapped `reduce_only` is always set, so the proof
    /// that it only closes is the side it names, or in one-way mode BloFin's own flag.
    fn moves_stop_in_place(
        &self,
        _store: &safe_cex_engine::Store,
        order: &safe_cex_engine::model::Order,
        _amount: Option<f64>,
    ) -> bool {
        use safe_cex_engine::model::OrderSide;
        self.account.sources.get(&order.id).is_some_and(|source| {
            !source.tpsl_id.is_empty()
                && match source.position_side.as_str() {
                    "long" => order.side == OrderSide::Sell,
                    "short" => order.side == OrderSide::Buy,
                    "net" => source.reduce_only,
                    _ => false,
                }
        })
    }
    fn capture_http_reconciliation(
        &self,
        pending: &Pending,
    ) -> Result<
        safe_cex_engine::request_context::ReconciliationData,
        safe_cex_engine::request_context::Error,
    > {
        match pending {
            Pending::Trade(request) => trading::trade_reconciliation(request),
            _ => Err(safe_cex_engine::request_context::Error::Invalid),
        }
    }
    fn on_http_preflight_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        preflight: &safe_cex_engine::request_context::Preflight,
    ) {
        self.trading_preflight_ready(cx, preflight);
    }
    fn on_http_plan_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        plan: &safe_cex_engine::request_context::Plan,
    ) {
        self.trading_plan_ready(cx, plan);
    }
    fn on_http_owner_retired_preflight(
        &mut self,
        owner: &safe_cex_engine::request_context::HttpOwnerRetirement,
    ) -> Option<safe_cex_engine::request_context::Preflight> {
        self.trading_retired(owner)
    }
    /// An uncertain or absent-order seal: a fresh order snapshot reports
    /// through `orders_reconciled`.
    fn reconcile_uncertain(&mut self, cx: &mut Cx<'_, Pending>, _symbols: Option<&[String]>) {
        self.reconcile_retired_trade(cx);
        self.reconcile_uncertain_orders(cx);
    }
    fn refreshes_orders(&self) -> bool {
        true
    }

    type Pending = Pending;
    fn startup_reads(pending: &Pending) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match pending {
            Pending::Managed(_, pending) => Self::startup_reads(pending),
            Pending::Markets { .. } => S::MARKETS,
            Pending::Tickers { .. } => S::TICKERS,
            Pending::Account(_, request) => request.startup_sections(),
            _ => S::NONE,
        }
    }

    fn export_venue_state(&self) -> Option<Vec<u8>> {
        Some(self.account.export_venue_state())
    }
    fn apply_venue_state(&mut self, cx: &mut Cx<'_, Pending>, state: &[u8]) {
        let ours = self.account.margin;
        if self.account.apply_venue_state(state) {
            self.hold_margin_over_source(cx, ours);
        } else {
            cx.venue_state_unreadable("Unreadable BloFin venue state from the data source");
        }
    }
    fn on_frame_ingested(&mut self, cx: &mut Cx<'_, Pending>) {
        self.reapply_held_margin(cx);
    }
    fn refresh_settings(&mut self, cx: &mut Cx<'_, Pending>, _symbol: Option<&str>) {
        // The existing reads: margin and position mode, and positions (leverage).
        if cx.frame_fed() || !self.signed() {
            return;
        }
        self.read_setting(cx, account::StartupRead::Margin);
        self.read_setting(cx, account::StartupRead::Mode);
        self.refresh_account(cx);
    }
    /// It also cancels the accepted orders it has no row of.
    fn symbol_cancel_names_accepted(&self) -> bool {
        true
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities {
            reduce_only_market: true,
            position_history: safe_cex_engine::PositionHistory::Blofin,
            closed_position_format: safe_cex_engine::ClosedPositionFormat::Blofin,
            fill_history_time: safe_cex_engine::FillHistoryTime::SecondsOrMilliseconds,
            quantity_units: safe_cex_engine::QuantityUnits::NativePlacement,
            cancel_all: safe_cex_engine::CancelAll::EachPlacedSymbol,
            leverage_query: safe_cex_engine::LeverageQuery::OnRead,
            account_margin_type: true,
            closed_positions: true,
            fresh_positions: true,
            symbol_cancel_misses_unseen: true,
            // Every census commits its covers and answers a refresh ask.
            order_read_covers: true,
            attached_stop_starts_when_whole: true,
            ..safe_cex_engine::Capabilities::BASE
        }
    }
    fn start(&mut self, cx: &mut Cx<'_, Pending>) {
        // Trusted setup drops an empty effective passphrase, and a Secondary
        // inherits the Primary's, so a missing one refuses before discovery or
        // entropy, naming the slot that lacks it.
        let identities = &self.options.identities;
        let primary_lacks = !self.options.public_data_only
            && identities
                .primary
                .as_ref()
                .is_some_and(|primary| primary.passphrase.is_none());
        let secondary_lacks = identities
            .secondary
            .as_ref()
            .is_some_and(|read| read.passphrase.is_none());
        if primary_lacks || secondary_lacks {
            let error = if primary_lacks {
                "BloFin requires a passphrase"
            } else {
                "Secondary read credentials require a passphrase"
            };
            cx.notice(Level::Error, code::CONFIG_INVALID, error);
            self.account.startup_rejected = true;
            cx.startup_failed(VenueError::new(error).kind(ErrorKind::InvalidInput));
            return;
        }
        if let Err(error) = self.register_sockets(cx) {
            Self::socket_notice(cx, error);
            return;
        }
        self.read(
            cx,
            "/api/v1/market/instruments",
            Pending::Markets {
                rows: vec![],
                malformed: HashSet::new(),
            },
        );
    }
    fn on_open(&mut self, _: &mut Cx<'_, Pending>, _: SocketId) {}
    fn on_message(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId, text: &str) {
        if self.account.connection.socket == Some(socket) {
            self.private_message(cx, socket, text);
            return;
        }
        if self.public.socket != Some(socket) {
            return;
        }
        if text == "pong" {
            return;
        }
        if text == "ping" {
            cx.send(socket, ControlFrame::heartbeat("pong"));
            return;
        }
        let Ok(m) = serde_json::from_str::<Message<'_>>(text) else {
            return;
        };
        if !m.event.is_empty() {
            if m.event == "error" {
                cx.notice(
                    Level::Error,
                    code::SUBSCRIPTION_REJECTED,
                    format!("BloFin socket error {}", m.code),
                );
            }
            return;
        }
        cx.record_socket_topic(&[
            "{\"channel\":\"",
            &m.arg.channel,
            "\",\"instId\":\"",
            &m.arg.inst_id,
            "\"}",
        ]);
        match m.arg.channel.as_ref() {
            "tickers" | "funding-rate" => {
                if let Ok(rows) =
                    serde_json::from_str::<Data<Vec<&serde_json::value::RawValue>>>(text)
                {
                    for raw in rows.data {
                        match serde_json::from_str::<Tick<'_>>(raw.get()) {
                            Ok(row) => self.ticker(cx, &row, m.arg.channel == "funding-rate"),
                            Err(_) => cx.notice(
                                Level::Error,
                                code::ROW_SKIPPED,
                                "Malformed BloFin ticker row; retaining known ticker",
                            ),
                        }
                    }
                }
            }
            "books" | "books5" => {
                if let Ok(rows) = serde_json::from_str::<Data<OneOrMany<Depth>>>(text)
                    && let Some(d) = rows.data.first()
                    && let Some(market) = cx.store.market_by_id(&m.arg.inst_id)
                {
                    let symbol = market.symbol.clone();
                    self.depth(cx, &symbol, &m, d);
                }
            }
            channel if channel.starts_with("candle") => {
                if let Ok(rows) = serde_json::from_str::<Data<OneOrMany<CandleWire>>>(text)
                    && let Some(row) = rows.data.first()
                    && let Some(i) = Interval::ALL
                        .into_iter()
                        .find(|i| socket_codec::candle_channel(*i).as_deref() == Some(channel))
                    && let Some(market) = cx.store.market_by_id(&m.arg.inst_id)
                    && let Some(c) = row.candle(units::dollars_per_contract(market))
                {
                    let symbol = market.symbol.clone();
                    self.candles.native(cx, &symbol, i, c, row.closed());
                }
            }
            _ => {}
        }
    }
    fn on_close(&mut self, _: &mut Cx<'_, Pending>, _: SocketId, _: u16) {}
    fn on_item(&mut self, cx: &mut Cx<'_, Pending>, pending: &mut Pending, item: &str) {
        match pending {
            Pending::Managed(_, pending) => self.on_item(cx, pending, item),
            Pending::Trade(_) => {}
            Pending::PublicTrades(request) => self.public_trades_item(cx, request, item),
            Pending::History(request) => self.history_item(cx, request, item),
            Pending::Closed(request) => Self::closed_item(cx, request, item),
            Pending::Account(read, request) => {
                if cx
                    .validate_background_read_http_delivery(read.context())
                    .is_ok()
                {
                    self.account_item(cx, request, item);
                }
            }
            Pending::Leverage(_) => {}
            Pending::Markets { rows, malformed } => {
                match serde_json::from_str::<Instrument<'_>>(item) {
                    Ok(m)
                        if m.inst_type.eq_ignore_ascii_case("SWAP")
                            && self.lists(&m.contract_type) =>
                    {
                        if m.inst_id.is_empty()
                            || m.base_currency.is_empty()
                            || m.quote_currency.is_empty()
                            || [
                                m.contract_value.0,
                                m.min_size.0,
                                m.tick_size.0,
                                m.max_limit_size.0,
                                m.max_market_size.0,
                                m.max_leverage.0,
                            ]
                            .iter()
                            .any(|number| !number.is_finite() || *number <= 0.0)
                        {
                            safe_cex_engine::startup::skipped_row(cx);
                            if !m.inst_id.is_empty() {
                                malformed.insert(m.inst_id.into_owned());
                            }
                            return;
                        }
                        let is_inverse = m
                            .contract_type
                            .eq_ignore_ascii_case("inverse")
                            .then_some(true);
                        rows.push(Market {
                            id: m.inst_id.to_string(),
                            symbol: m.inst_id.trim_end_matches("-SWAP").replace('-', ""),
                            pretty_symbol: None,
                            base: m.base_currency.into_owned(),
                            quote: m.quote_currency.into_owned(),
                            active: m.state == "live",
                            precision: Precision {
                                amount: if m.lot_size.0 > 0.0 {
                                    m.lot_size.0
                                } else {
                                    m.min_size.0
                                },
                                price: m.tick_size.0,
                            },
                            limits: Limits {
                                amount: MinMax {
                                    min: m.min_size.0 * m.contract_value.0,
                                    max: m.max_limit_size.0.min(m.max_market_size.0),
                                },
                                leverage: MinMax {
                                    min: 1.0,
                                    max: m.max_leverage.0,
                                },
                                price: None,
                            },
                            contract_size: Some(m.contract_value.0),
                            is_expiring: None,
                            is_inverse,
                            is_spot: None,
                            is_perpetual: None,
                            is_read_only: None,
                            isolated_only: None,
                            reduce_only_market: true,
                            taker_fee: None,
                            maker_fee: None,
                        })
                    }
                    Ok(_) => {}
                    Err(_) => {
                        safe_cex_engine::startup::skipped_row(cx);
                        if let Ok(key) = serde_json::from_str::<InstrumentKey<'_>>(item)
                            && !key.inst_id.is_empty()
                            && key
                                .inst_type
                                .as_deref()
                                .is_none_or(|t| t.eq_ignore_ascii_case("SWAP"))
                            && key.contract_type.as_deref().is_none_or(|t| self.lists(t))
                        {
                            malformed.insert(key.inst_id.into_owned());
                        }
                    }
                }
            }
            Pending::Tickers { rows, failed } => match serde_json::from_str::<Tick<'_>>(item) {
                Ok(t) => {
                    if let Some(m) = cx.store.market_by_id(&t.inst_id) {
                        let (volume, quote_volume) = t.volumes(m);
                        rows.push(Ticker {
                            id: m.id.clone(),
                            symbol: m.symbol.clone(),
                            bid: t.bid_price.0,
                            ask: t.ask_price.0,
                            last: t.last.0,
                            mark: t.last.0,
                            index: t.last.0,
                            percentage: if t.open24h.0 > 0.0 {
                                round_usd((t.last.0 - t.open24h.0) / t.open24h.0 * 100.0)
                            } else {
                                0.0
                            },
                            volume,
                            quote_volume,
                            ..Ticker::default()
                        });
                    } else {
                        *failed = true;
                        safe_cex_engine::startup::skipped_row(cx);
                    }
                }
                Err(_) => {
                    *failed = true;
                    safe_cex_engine::startup::skipped_row(cx);
                    cx.notice(
                        Level::Error,
                        code::ROW_SKIPPED,
                        "Malformed BloFin ticker row; omitted from initial tickers",
                    );
                }
            },
            Pending::Candles {
                rows,
                failed,
                dollars,
            } => {
                match serde_json::from_str::<Vec<Number>>(item)
                    .ok()
                    .and_then(|r| candle(&r, *dollars))
                {
                    Some(c) => rows.push(c),
                    None => *failed = true,
                }
            }
        }
    }
    fn on_response(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, response: Response<'_>) {
        match pending {
            Pending::PublicTrades(request) => self.public_trades_response(cx, request, response),
            Pending::History(request) => {
                self.history_response(cx, request, response);
            }
            Pending::Closed(request) => {
                self.closed_response(cx, request, response);
            }
            Pending::Account(read, request) => {
                let current = cx
                    .validate_background_read_http_delivery(read.context())
                    .is_ok();
                // Every terminal finishes the leg: a stale delivery and an answer
                // the revision drops alike.
                let _ = cx.finish_http_context(read.context());
                if current {
                    self.account_response(cx, request, response);
                }
            }
            Pending::Leverage(leverage) => self.leverage_response(cx, leverage, response),
            Pending::Trade(request) => {
                self.settle_retired_trade(cx);
                self.trade_response(cx, *request, response);
            }
            Pending::Managed(context, pending) => {
                self.public_response(cx, context, *pending, response)
            }
            other => self.on_request_failed(cx, other, "Unmanaged BloFin public response"),
        }
    }
    fn on_stream_malformed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        status: u16,
        _headers: &str,
        error: &str,
    ) {
        match pending {
            Pending::Managed(context, pending) => {
                let error =
                    if matches!(&*pending, Pending::Markets { .. } | Pending::Tickers { .. }) {
                        safe_cex_engine::startup::public_response_error(status, None, None)
                    } else {
                        VenueError::new(error)
                    };
                self.public_failure(cx, context, *pending, error);
            }
            other => self.delivered_failure(cx, other, error),
        }
    }
    fn on_stream_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        response: Response<'_>,
    ) {
        match pending {
            Pending::Managed(context, pending) => {
                let error =
                    if matches!(&*pending, Pending::Markets { .. } | Pending::Tickers { .. }) {
                        discovery_error(&response)
                    } else {
                        VenueError::new(format!(
                            "response did not contain the expected list: {}",
                            response.body
                        ))
                    };
                self.public_failure(cx, context, *pending, error);
            }
            other => {
                let message = wire::stale_timestamp(response.body).map_or_else(
                    || {
                        format!(
                            "response did not contain the expected list: {}",
                            response.body
                        )
                    },
                    |error| error.message,
                );
                self.account.read_error = account::read_refusal(&response, &message);
                self.delivered_failure(cx, other, &message);
                self.account.read_error = None;
            }
        }
    }
    fn on_sign_error(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: VenueError) {
        cx.with_startup_request_failure(pending, error, |cx, pending, error| match pending {
            Pending::PublicTrades(request) => self.public_trades_failed(cx, request, error),
            Pending::Managed(context, pending) => self.public_failure(cx, context, *pending, error),
            Pending::Leverage(leverage) => self.leverage_failed(cx, leverage, error),
            Pending::Closed(request) => Self::closed_failed(cx, request, error),
            Pending::History(request) => self.history_refused(cx, request, error),
            Pending::Trade(request) => self.trade_call_failed(cx, *request, error, false),
            other => self.on_request_failed(cx, other, &error.message),
        });
    }
    /// A failed delivery has no body to validate. History and closed positions
    /// keep one leg in flight per query, so the failure belongs to that leg.
    fn on_http_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: VenueError) {
        match pending {
            Pending::PublicTrades(request) => self.public_trades_failed(cx, request, error),
            // The shared Network/Timeout kind stays; its text is the native message.
            Pending::Leverage(leverage) => self.leverage_failed(cx, leverage, error),
            Pending::Closed(request) => Self::closed_failed(cx, request, error),
            Pending::History(request) => self.history_failed(cx, request, error),
            Pending::Trade(request) => self.trade_call_failed(cx, *request, error, true),
            other => {
                self.account.read_error = Some(error.clone());
                self.on_request_failed(cx, other, &error.message);
                self.account.read_error = None;
            }
        }
    }
    fn on_request_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        let pending = match pending {
            Pending::PublicTrades(request) => {
                self.public_trades_failed(cx, request, VenueError::new(error));
                return;
            }
            Pending::Managed(context, pending) => {
                self.public_failure(
                    cx,
                    context,
                    *pending,
                    VenueError::new(error).kind(ErrorKind::Network),
                );
                return;
            }
            Pending::History(request) => {
                self.history_failed(cx, request, VenueError::new(error));
                return;
            }
            Pending::Closed(request) => {
                Self::closed_failed(cx, request, VenueError::new(error));
                return;
            }
            Pending::Leverage(leverage) => {
                self.leverage_failed(cx, leverage, VenueError::new(error));
                return;
            }
            other => other,
        };
        if let Pending::Account(read, request) = pending {
            let _ = cx.finish_http_context(read.context());
            self.account_failed(cx, request, error);
            return;
        }
        // Candle failures carry their Managed Context and return above.
        if matches!(pending, Pending::Markets { .. } | Pending::Tickers { .. }) {
            self.public_failed(
                cx,
                matches!(pending, Pending::Markets { .. }),
                VenueError::new(error).kind(ErrorKind::Network),
            );
        }
    }
    fn on_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        if let Some(read) = self.startup.on_timer(timer) {
            if read == DiscoveryRead::Markets {
                self.start(cx);
            } else {
                self.read(
                    cx,
                    "/api/v1/market/tickers",
                    Pending::Tickers {
                        rows: vec![],
                        failed: false,
                    },
                );
            }
            return;
        }
        self.settle_retired_trade(cx);
        self.account_timer(cx, timer);
    }

    fn read_root_retired(
        &mut self,
        owner: safe_cex_engine::request_context::Owner,
        _pending: Vec<Pending>,
    ) {
        self.account.fresh_positions.retired(owner);
    }
    fn on_venue_action(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        action: safe_cex_engine::VenueAction,
    ) {
        match action {
            safe_cex_engine::VenueAction::ReadPositions => self.read_positions(cx),
            safe_cex_engine::VenueAction::FetchClosedPnl {
                symbol,
                from_ms,
                to_ms,
                account,
            } => self.start_closed_pnl(cx, command, symbol, from_ms, to_ms, account),
            safe_cex_engine::VenueAction::FetchClosedPositions {
                symbol,
                from_ms,
                to_ms,
            } => self.start_closed_positions(cx, command, symbol, from_ms, to_ms),
            _ => safe_cex_engine::unsupported_venue_action(cx, command),
        }
    }
    fn on_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        match command {
            Command::SetTickerSymbols { .. } => {}
            Command::SubscribeOrderBook { symbol } => self.subscribe_book(cx, symbol),
            Command::UnsubscribeOrderBook { symbol } => self.unsubscribe_book(cx, symbol),
            Command::SubscribeCandles {
                symbol,
                interval: i,
            } => {
                if interval(i).is_none() {
                    cx.notice(
                        Level::Error,
                        code::COMMAND_UNSUPPORTED,
                        i.unsupported("BloFin"),
                    );
                } else {
                    self.subscribe_candles(cx, symbol, i);
                }
            }
            Command::UnsubscribeCandles {
                symbol,
                interval: i,
            } => self.unsubscribe_candles(cx, symbol, i),
            Command::FetchCandles {
                command: _,
                symbol,
                interval: i,
                limit,
                from_ms,
                to_ms,
            } => {
                let context = match cx.admit_http_command(Self::read_policy()) {
                    Ok(context) => context,
                    Err(_) => return,
                };
                if let Some(m) = cx.store.market(&symbol) {
                    let Some(bar) = interval(i) else {
                        let _ = cx.fail_context(
                            &context,
                            VenueError::new(i.unsupported("BloFin"))
                                .kind(ErrorKind::Unsupported)
                                .outcome(safe_cex_engine::Outcome::NotSent),
                        );
                        return;
                    };
                    let step = i.ms();
                    let end = to_ms.unwrap_or(cx.protocol_now());
                    let count = limit.filter(|n| *n > 0).unwrap_or(1440).min(1440);
                    let start = if limit.is_none() {
                        from_ms.unwrap_or(end - step * f64::from(count))
                    } else {
                        end - step * f64::from(count)
                    };
                    let path = format!(
                        "/api/v1/market/candles?instId={}&bar={}&before={}&after={}",
                        m.id,
                        bar,
                        num::format(start),
                        num::format(end)
                    );
                    let dollars = units::dollars_per_contract(m);
                    self.managed_read(
                        cx,
                        &path,
                        context,
                        Pending::Candles {
                            rows: vec![],
                            failed: false,
                            dollars,
                        },
                    );
                } else {
                    let _ = cx.fail_context(
                        &context,
                        VenueError::new(format!("Unknown market {symbol}"))
                            .kind(ErrorKind::InvalidInput)
                            .outcome(safe_cex_engine::Outcome::NotSent),
                    );
                }
            }
            Command::FetchLeverage { symbol, .. } => self.fetch_leverage(cx, symbol),
            Command::Query { command, query } => self.start_query(cx, command, query),
            other => self.trading_command(cx, other),
        }
    }
    fn book(&self, symbol: &str) -> Option<&Book> {
        self.books.get(symbol).map(|s| &s.book)
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(self.books.iter().map(|(s, b)| (s.as_str(), &b.book)))
    }
}

/// A refresh keeps every listed market the new catalogue omits or filters out, unchanged.
fn keep_listed(
    listed: &[safe_cex_engine::model::Market],
    rows: Vec<safe_cex_engine::model::Market>,
) -> Vec<safe_cex_engine::model::Market> {
    let mut fresh: Vec<_> = rows.into_iter().map(Some).collect();
    let mut index = std::collections::HashMap::new();
    for (i, market) in fresh.iter().enumerate() {
        if let Some(market) = market {
            index.entry(market.symbol.clone()).or_insert(i);
        }
    }
    let mut merged: Vec<_> = listed
        .iter()
        .map(|old| {
            index
                .get(&old.symbol)
                .and_then(|&i| fresh[i].take())
                .unwrap_or_else(|| old.clone())
        })
        .collect();
    merged.extend(fresh.into_iter().flatten());
    merged
}

/// Whether a partial catalogue re-reads; five refreshes in a row that leave its
/// malformed set no smaller end the retry.
fn reread_partial<P>(
    cx: &mut safe_cex_engine::Cx<'_, P>,
    stalls: &mut u8,
    refresh: bool,
    before: usize,
    after: usize,
) -> bool {
    if after == 0 {
        *stalls = 0;
        return false;
    }
    *stalls = if refresh && after >= before {
        stalls.saturating_add(1)
    } else {
        0
    };
    if *stalls == 5 {
        cx.notice(
            Level::Warn,
            code::REQUEST_FAILED,
            format!("BloFin stops re-reading a catalogue with {after} malformed markets"),
        );
    }
    *stalls < 5
}
